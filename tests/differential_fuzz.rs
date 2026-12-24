//! Seeded differential fuzzer against the reference SQLite CLI in `no rust/`.
//!
//! For each seed we build a random schema with the oracle, copy the database
//! into two identical files, and replay a random SQL program through both
//! engines. Every generated `SELECT` (and every introspective `PRAGMA`) is
//! executed on both sides and its result set compared; at the end the whole
//! database state is compared by having the oracle dump every table, the
//! `sqlite_schema` rows and `PRAGMA integrity_check`.
//!
//! The generator covers the SQL surface documented as done in `COMPAT.md`:
//! joins (comma/INNER/LEFT/RIGHT/FULL/NATURAL/USING/CROSS), CTEs (including
//! recursive ones), windows, upserts, triggers, views, savepoints, pragmas,
//! `WITHOUT ROWID` tables, collations and bound parameters. It also covers
//! the newer lanes: `TEMP` tables, `ATTACH`ed in-memory databases, UTF-16
//! databases, planner range/covering queries with `ANALYZE`, virtual tables
//! (`json_each`, `json_tree`, `generate_series`), `FILTER`/`ORDER BY`
//! aggregates, JSON arrow operators and extra `PRAGMA`s. It still avoids the
//! documented gaps (correlated subqueries in DML, non-BINARY collations in
//! `GROUP BY`/`DISTINCT`, bare columns next to `min`/`max`, `min`/`max` window
//! functions, upserts on `WITHOUT ROWID` tables) and known engine gaps that are
//! recorded in `tests/parity_engine_gaps.rs`.
//!
//! Real-to-text differences in the last significant digit are normalized
//! away, and rows of unordered queries are compared as multisets.
//!
//! On any mismatch the seed, the full statement log and the differing output
//! are printed, together with the environment variables that reproduce it.
//! Skipped cleanly when the reference `sqlite3` is absent.
//!
//! `FUZZ_SEED` (comma-separated integers, decimal or `0x` hex) replaces the
//! default seed list and `FUZZ_ROUNDS` replaces the statements per program,
//! so a run can be widened or narrowed without editing the file.

use std::{
    fmt::Write as _,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
};

use rusty_sqlite::{
    exec::{executor, params::Params},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

/// Programs to run. Each seed is an independent, reproducible run. A few
/// extra seeds widen the default sweep while keeping `cargo test` quick; a
/// long sweep can pass many more through `FUZZ_SEED`.
const SEEDS: &[u64] = &[0xd1ff_0001, 0xd1ff_0002, 0x1, 0x8, 0x18, 0x21, 0x40, 0x7f];
/// Statements per program.
const STATEMENTS: usize = 100;

const TYPES: &[&str] = &["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB"];
const TEXTS: &[&str] = &["'a'", "'b'", "'hello'", "''", "'x y'", "'it''s'", "'A'"];
const REALS: &[&str] = &["1.5", "-2.25", "0.0", "3.75", "2.0"];
const COLLATIONS: &[&str] = &["NOCASE", "RTRIM", "BINARY", "decimal", "uint"];
/// Simple parameter values: no quotes, so the CLI `.param set` line is easy.
const PARAM_TEXTS: &[&str] = &["a", "b", "hello", "A"];

/// A small xorshift64 PRNG: deterministic and dependency-free.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // xorshift64 is degenerate for a zero state.
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut state = self.0;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.0 = state;
        state
    }

    /// A number in `0..n` (`n` must be non-zero).
    fn below(&mut self, n: usize) -> usize {
        let span = u64::try_from(n).unwrap();
        usize::try_from(self.next_u64() % span).unwrap()
    }

    /// True with probability `1 / one_in`.
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// A number in `low..high`.
    fn range_i64(&mut self, low: i64, high: i64) -> i64 {
        let span = u64::try_from(high - low).unwrap();
        low + i64::try_from(self.next_u64() % span).unwrap()
    }
}

#[derive(Clone)]
struct Column {
    name: &'static str,
    ty: &'static str,
    not_null: bool,
    collation: Option<&'static str>,
}

#[derive(Clone)]
struct Table {
    name: String,
    columns: Vec<Column>,
    without_rowid: bool,
}

impl Table {
    fn has_rowid(&self) -> bool {
        !self.without_rowid
    }

    fn random_column(&self, rng: &mut Rng) -> &Column {
        &self.columns[rng.below(self.columns.len())]
    }
}

/// The starting database: its schema statements and the objects the
/// generator may query.
struct Schema {
    tables: Vec<Table>,
    views: Vec<String>,
    indexes: Vec<String>,
    /// Statements that build connection-scoped objects after both engines have
    /// opened their copy of the database (TEMP and attached in-memory tables).
    session_setup: Vec<String>,
    statements: Vec<String>,
    /// Whether the database is encoded as UTF-16le or UTF-16be.
    utf16: bool,
}

/// What a generated statement is, so the replay knows whether there is a
/// result set to compare and whether its row order is defined.
enum StepKind {
    Mutation,
    Query { ordered: bool },
}

/// One generated statement plus the parameters it references.
struct Step {
    sql: String,
    kind: StepKind,
    params: Vec<(String, Value)>,
}

/// Bindings for a single statement, keyed by the full spelling (`":p1"`).
type BoundParams = Vec<(String, Value)>;

#[allow(clippy::too_many_lines)]
fn generate_schema(rng: &mut Rng) -> Schema {
    let mut statements = Vec::new();
    let mut tables = Vec::new();
    let table_count = 2 + rng.below(2);
    for index in 0..table_count {
        let name = format!("t{index}");
        let primary_key = rng.chance(2);
        let mut columns = vec![Column {
            name: "id",
            ty: "INTEGER",
            not_null: true,
            collation: None,
        }];
        let mut definitions = if primary_key {
            vec!["id INTEGER PRIMARY KEY".to_string()]
        } else {
            vec!["id INTEGER UNIQUE".to_string()]
        };
        let extras = 1 + rng.below(3);
        for column_name in ["a", "b", "c"].iter().take(extras) {
            let column_name = *column_name;
            let ty = *rng.pick(TYPES);
            let not_null = rng.chance(3);
            let collation = if ty == "TEXT" && rng.chance(3) {
                Some(*rng.pick(COLLATIONS))
            } else {
                None
            };
            columns.push(Column {
                name: column_name,
                ty,
                not_null,
                collation,
            });
            let mut definition = format!("{column_name} {ty}");
            if let Some(collation) = collation {
                write!(definition, " COLLATE {collation}").unwrap();
            }
            if not_null {
                definition.push_str(" NOT NULL");
            }
            if rng.chance(4) {
                definition.push_str(" DEFAULT 0");
            }
            definitions.push(definition);
        }
        // WITHOUT ROWID needs a PRIMARY KEY, which only the first shape has.
        let without_rowid = primary_key && rng.chance(4);
        let mut sql = format!("CREATE TABLE {name}({})", definitions.join(", "));
        if without_rowid {
            sql.push_str(" WITHOUT ROWID");
        }
        statements.push(format!("{sql};"));
        tables.push(Table {
            name,
            columns,
            without_rowid,
        });
    }

    let mut indexes = Vec::new();
    for table in &tables {
        if rng.chance(2) {
            let column = &table.columns[1 + rng.below(table.columns.len() - 1)];
            let table_name = &table.name;
            let definition = match rng.below(4) {
                0 => column.name.to_string(),
                1 => format!("{} DESC", column.name),
                2 => format!("{} COLLATE NOCASE", column.name),
                _ => format!(
                    "{} COLLATE {}",
                    column.name,
                    column.collation.unwrap_or("BINARY")
                ),
            };
            let index_name = format!("i_{table_name}_{}", column.name);
            statements.push(format!(
                "CREATE INDEX {index_name} ON {table_name}({definition});"
            ));
            indexes.push(index_name);
        }
    }

    let mut views = Vec::new();
    let view_count = rng.below(3);
    for index in 0..view_count {
        let view = format!("v{index}");
        let table = &tables[rng.below(tables.len())];
        let column = table.random_column(rng).name;
        if rng.chance(2) {
            statements.push(format!(
                "CREATE VIEW {view} AS SELECT id, {column} FROM {} WHERE id >= 0;",
                table.name
            ));
        } else {
            let other = &tables[rng.below(tables.len())];
            let other_column = other.random_column(rng).name;
            statements.push(format!(
                "CREATE VIEW {view}(x, y) AS SELECT a.id, b.{other_column} \
                 FROM {} AS a JOIN {} AS b ON a.id = b.id;",
                table.name, other.name
            ));
        }
        views.push(view);
    }

    if rng.chance(2) {
        let table = &tables[rng.below(tables.len())];
        statements.push("CREATE TABLE audit(n INTEGER);".to_string());
        statements.push("INSERT INTO audit VALUES (0);".to_string());
        if table.has_rowid() {
            statements.push(format!(
                "CREATE TRIGGER trg_ins AFTER INSERT ON {} \
                 BEGIN UPDATE audit SET n = n + 1; END;",
                table.name
            ));
            if rng.chance(2) {
                statements.push(format!(
                    "CREATE TRIGGER trg_upd AFTER UPDATE ON {} WHEN NEW.id > 0 \
                     BEGIN UPDATE audit SET n = n + 2; END;",
                    table.name
                ));
            }
            if rng.chance(3) {
                statements.push(format!(
                    "CREATE TRIGGER trg_del BEFORE DELETE ON {} WHEN OLD.id >= 0 \
                     BEGIN INSERT INTO audit VALUES (OLD.id); END;",
                    table.name
                ));
            }
            if rng.chance(2) {
                let column = table.columns[1 + rng.below(table.columns.len() - 1)].name;
                statements.push(format!(
                    "CREATE TRIGGER trg_uof AFTER UPDATE OF {column} ON {} \
                     BEGIN INSERT INTO audit VALUES (NEW.{column}); END;",
                    table.name
                ));
            }
            if rng.chance(3) {
                statements.push(format!(
                    "CREATE TRIGGER trg_bi BEFORE INSERT ON {} WHEN NEW.id > 0 \
                     BEGIN UPDATE audit SET n = n + 10; END;",
                    table.name
                ));
            }
        }
    }

    // Connection-scoped objects are created separately on each engine after
    // the shared main database is opened: a TEMP table and an attached
    // in-memory database. Both are small and deterministic so queries can
    // join them against the main tables.
    let session_setup = vec![
        "ATTACH ':memory:' AS aux;".to_string(),
        "CREATE TABLE aux.t(id INTEGER PRIMARY KEY, v TEXT);".to_string(),
        "INSERT INTO aux.t VALUES (1, 'a'), (2, 'b'), (3, 'c');".to_string(),
        "CREATE TEMP TABLE temp_t(id INTEGER PRIMARY KEY, v TEXT);".to_string(),
        "INSERT INTO temp_t VALUES (1, 'x'), (2, 'y');".to_string(),
    ];

    Schema {
        tables,
        views,
        indexes,
        session_setup,
        statements,
        utf16: false,
    }
}

fn generate_step(
    rng: &mut Rng,
    schema: &Schema,
    next_id: &mut [i64],
    savepoint_counter: &mut u32,
) -> Step {
    match rng.below(100) {
        0..=22 => generate_insert(rng, schema, next_id),
        23..=37 => generate_update(rng, schema),
        38..=45 => generate_delete(rng, schema),
        46..=52 => generate_upsert(rng, schema, next_id),
        53..=58 => generate_savepoint(rng, schema, next_id, savepoint_counter),
        59..=63 => generate_pragma(rng, schema),
        64..=67 => generate_session_mutation(rng),
        68..=72 => generate_returning(rng, schema, next_id),
        _ => generate_select(rng, schema),
    }
}

/// Inserts, updates or deletes in the connection-scoped TEMP/attached tables.
/// `INSERT OR REPLACE` keeps the statement valid however often it is chosen.
fn generate_session_mutation(rng: &mut Rng) -> Step {
    let id = rng.range_i64(1, 20);
    let value = *rng.pick(PARAM_TEXTS);
    let sql = match rng.below(5) {
        0 => format!("INSERT OR REPLACE INTO temp_t VALUES ({id}, '{value}');"),
        1 => format!("INSERT OR REPLACE INTO aux.t VALUES ({id}, '{value}');"),
        2 => format!("UPDATE temp_t SET v = upper(v) WHERE id = {id};"),
        3 => format!("DELETE FROM temp_t WHERE id = {id};"),
        _ => format!("UPDATE aux.t SET v = coalesce(v, '') || '!' WHERE id >= {id};"),
    };
    Step {
        sql,
        kind: StepKind::Mutation,
        params: Vec::new(),
    }
}

/// A self-contained savepoint block: open one, insert a guaranteed-fresh row,
/// then either roll it back or release it, and select the row count so the
/// outcome is compared. Keeping the block balanced means a rejected statement
/// can never leave an open transaction behind (the oracle CLI rolls back on
/// exit, which would otherwise desynchronize the two engines).
fn generate_savepoint(
    rng: &mut Rng,
    schema: &Schema,
    next_id: &mut [i64],
    counter: &mut u32,
) -> Step {
    let index = rng.below(schema.tables.len());
    let table = &schema.tables[index];
    let id = next_id[index];
    next_id[index] += 1;
    let mut params = BoundParams::new();
    let mut values = vec![id.to_string()];
    for column in &table.columns[1..] {
        values.push(generate_value(rng, column, &mut params));
    }
    let names = table
        .columns
        .iter()
        .map(|column| column.name)
        .collect::<Vec<_>>()
        .join(", ");
    let name = format!("sp{}", *counter);
    *counter += 1;
    let insert = format!(
        "INSERT INTO {}({names}) VALUES ({});",
        table.name,
        values.join(", ")
    );
    let sql = if rng.chance(2) {
        format!(
            "SAVEPOINT {name}; {insert} ROLLBACK TO {name}; RELEASE {name}; \
             SELECT count(*) FROM {} WHERE id = {id};",
            table.name
        )
    } else {
        format!(
            "SAVEPOINT {name}; {insert} RELEASE {name}; \
             SELECT count(*) FROM {} WHERE id = {id};",
            table.name
        )
    };
    Step {
        sql,
        kind: StepKind::Query { ordered: true },
        params,
    }
}

fn value_for_column(rng: &mut Rng, column: &Column) -> Value {
    match column.ty {
        "TEXT" => Value::Text(rng.pick(PARAM_TEXTS).to_string()),
        "REAL" => Value::Real(f64::from(i32::try_from(rng.range_i64(-3, 4)).unwrap()) / 2.0),
        _ => Value::Integer(rng.range_i64(-20, 20)),
    }
}

fn bind(params: &mut BoundParams, value: Value) -> String {
    let name = format!(":p{}", params.len() + 1);
    params.push((name.clone(), value));
    name
}

fn generate_value(rng: &mut Rng, column: &Column, params: &mut BoundParams) -> String {
    if !column.not_null && rng.chance(8) {
        return "NULL".to_string();
    }
    if rng.chance(6) {
        let value = value_for_column(rng, column);
        return bind(params, value);
    }
    match column.ty {
        "TEXT" => rng.pick(TEXTS).to_string(),
        "REAL" => rng.pick(REALS).to_string(),
        _ => rng.range_i64(-20, 20).to_string(),
    }
}

fn generate_insert(rng: &mut Rng, schema: &Schema, next_id: &mut [i64]) -> Step {
    let index = rng.below(schema.tables.len());
    let table = &schema.tables[index];
    let rows = if rng.chance(4) { 2 } else { 1 };
    let mut params = BoundParams::new();
    let mut tuples = Vec::new();
    for _ in 0..rows {
        let id = next_id[index];
        next_id[index] += 1;
        let mut values = vec![id.to_string()];
        for column in &table.columns[1..] {
            values.push(generate_value(rng, column, &mut params));
        }
        tuples.push(format!("({})", values.join(", ")));
    }
    let names = table
        .columns
        .iter()
        .map(|column| column.name)
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!(
        "INSERT INTO {}({names}) VALUES {}",
        table.name,
        tuples.join(", ")
    );
    if rng.chance(5) {
        let target = rng.pick(&table.columns[1..]);
        let action = if rng.chance(2) {
            format!("DO UPDATE SET {0} = excluded.{0}", target.name)
        } else {
            "DO NOTHING".to_string()
        };
        // Upsert is only generated for rowid tables elsewhere; keep it out of
        // the plain insert so a WITHOUT ROWID table never sees one.
        if table.has_rowid() {
            write!(sql, " ON CONFLICT(id) {action}").unwrap();
        }
    }
    sql.push(';');
    Step {
        sql,
        kind: StepKind::Mutation,
        params,
    }
}

fn generate_update(rng: &mut Rng, schema: &Schema) -> Step {
    let table = rng.pick(&schema.tables);
    let column = rng.pick(&table.columns[1..]).name;
    let mut params = BoundParams::new();
    let expr = if rng.chance(5) {
        let source = rng.pick(&table.columns[1..]);
        let value = value_for_column(rng, source);
        bind(&mut params, value)
    } else {
        generate_expr(rng, table)
    };
    let mut sql = format!("UPDATE {} SET {column} = {expr}", table.name);
    if !rng.chance(4) {
        write!(sql, " WHERE {}", generate_condition(rng, table, 2)).unwrap();
    }
    sql.push(';');
    Step {
        sql,
        kind: StepKind::Mutation,
        params,
    }
}

fn generate_delete(rng: &mut Rng, schema: &Schema) -> Step {
    let table = rng.pick(&schema.tables);
    let mut sql = format!("DELETE FROM {}", table.name);
    if !rng.chance(3) {
        write!(sql, " WHERE {}", generate_condition(rng, table, 2)).unwrap();
    }
    sql.push(';');
    Step {
        sql,
        kind: StepKind::Mutation,
        params: Vec::new(),
    }
}

fn generate_upsert(rng: &mut Rng, schema: &Schema, next_id: &[i64]) -> Step {
    let rowid_tables: Vec<&Table> = schema
        .tables
        .iter()
        .filter(|table| table.has_rowid())
        .collect();
    if rowid_tables.is_empty() {
        let mut ids = next_id.to_vec();
        return generate_insert(rng, schema, &mut ids);
    }
    let index = rng.below(rowid_tables.len());
    let table = rowid_tables[index];
    let position = schema
        .tables
        .iter()
        .position(|candidate| candidate.name == table.name)
        .unwrap();
    let id = rng.range_i64(0, next_id[position].max(2) + 2);
    let column = rng.pick(&table.columns[1..]);
    let mut params = BoundParams::new();
    let value = generate_value(rng, column, &mut params);
    let name = column.name;
    let action = match rng.below(3) {
        0 => format!("DO UPDATE SET {name} = excluded.{name}"),
        1 => "DO NOTHING".to_string(),
        _ => format!("DO UPDATE SET {name} = excluded.{name} WHERE excluded.id > 0"),
    };
    Step {
        sql: format!(
            "INSERT INTO {}(id, {name}) VALUES ({id}, {value}) ON CONFLICT(id) {action};",
            table.name
        ),
        kind: StepKind::Mutation,
        params,
    }
}

/// An INSERT/UPDATE with a RETURNING clause, compared as a query so the
/// returned rows are checked against the oracle as well as the final state.
fn generate_returning(rng: &mut Rng, schema: &Schema, next_id: &mut [i64]) -> Step {
    // RETURNING currently produces no rows for WITHOUT ROWID tables (a known
    // engine gap captured in tests/parity_engine_gaps.rs), so stay on rowid
    // tables while there is one.
    let rowid_tables: Vec<usize> = schema
        .tables
        .iter()
        .enumerate()
        .filter(|(_, table)| table.has_rowid())
        .map(|(index, _)| index)
        .collect();
    let index = if rowid_tables.is_empty() {
        rng.below(schema.tables.len())
    } else {
        rowid_tables[rng.below(rowid_tables.len())]
    };
    let table = &schema.tables[index];
    let mut params = BoundParams::new();
    if rng.chance(2) {
        let id = next_id[index];
        next_id[index] += 1;
        let mut values = vec![id.to_string()];
        for column in &table.columns[1..] {
            values.push(generate_value(rng, column, &mut params));
        }
        let names = table
            .columns
            .iter()
            .map(|column| column.name)
            .collect::<Vec<_>>()
            .join(", ");
        let target = rng.pick(&table.columns[1..]).name;
        Step {
            sql: format!(
                "INSERT INTO {}({names}) VALUES ({}) RETURNING id, {target};",
                table.name,
                values.join(", ")
            ),
            kind: StepKind::Query { ordered: true },
            params,
        }
    } else {
        let column = rng.pick(&table.columns[1..]).name;
        let source = rng.pick(&table.columns[1..]);
        let value = generate_value(rng, source, &mut params);
        Step {
            sql: format!(
                "UPDATE {} SET {column} = {value} WHERE id >= 0 RETURNING id, {column};",
                table.name
            ),
            kind: StepKind::Query { ordered: false },
            params,
        }
    }
}

#[allow(clippy::too_many_lines)]
fn generate_pragma(rng: &mut Rng, schema: &Schema) -> Step {
    let table = rng.pick(&schema.tables);
    let choice = rng.below(24);
    let (sql, kind) = match choice {
        0 => (
            format!("PRAGMA table_info({});", table.name),
            StepKind::Query { ordered: true },
        ),
        1 => (
            format!("PRAGMA table_xinfo({});", table.name),
            StepKind::Query { ordered: true },
        ),
        2 => (
            format!("PRAGMA index_list({});", table.name),
            StepKind::Query { ordered: true },
        ),
        3 => (
            "PRAGMA integrity_check;".to_string(),
            StepKind::Query { ordered: true },
        ),
        4 => (
            "PRAGMA quick_check;".to_string(),
            StepKind::Query { ordered: true },
        ),
        5 => (
            "PRAGMA user_version;".to_string(),
            StepKind::Query { ordered: true },
        ),
        6 => (
            format!("PRAGMA user_version = {};", rng.range_i64(0, 100)),
            StepKind::Mutation,
        ),
        7 => (
            "PRAGMA application_id;".to_string(),
            StepKind::Query { ordered: true },
        ),
        8 => (
            format!("PRAGMA application_id = {};", rng.range_i64(0, 1000)),
            StepKind::Mutation,
        ),
        9 => (
            "PRAGMA encoding;".to_string(),
            StepKind::Query { ordered: true },
        ),
        10 => (
            format!("PRAGMA foreign_key_list({});", table.name),
            StepKind::Query { ordered: true },
        ),
        11 => (
            "PRAGMA collation_list;".to_string(),
            StepKind::Query { ordered: true },
        ),
        12 => (
            "PRAGMA foreign_keys;".to_string(),
            StepKind::Query { ordered: true },
        ),
        13 => (
            "PRAGMA recursive_triggers;".to_string(),
            StepKind::Query { ordered: true },
        ),
        14 => (
            "PRAGMA auto_vacuum;".to_string(),
            StepKind::Query { ordered: true },
        ),
        15 => ("VACUUM;".to_string(), StepKind::Mutation),
        16 | 17 => {
            if let Some(index) = schema.indexes.get(rng.below(schema.indexes.len().max(1))) {
                let pragma = if choice == 16 {
                    "index_info"
                } else {
                    "index_xinfo"
                };
                (
                    format!("PRAGMA {pragma}({index});"),
                    StepKind::Query { ordered: true },
                )
            } else {
                (
                    format!("PRAGMA table_info({});", table.name),
                    StepKind::Query { ordered: true },
                )
            }
        }
        18 => (
            "PRAGMA schema_version;".to_string(),
            StepKind::Query { ordered: true },
        ),
        19 => (
            "PRAGMA foreign_key_check;".to_string(),
            StepKind::Query { ordered: true },
        ),
        20 => (
            "PRAGMA temp_store;".to_string(),
            StepKind::Query { ordered: true },
        ),
        21 => (
            "PRAGMA synchronous;".to_string(),
            StepKind::Query { ordered: true },
        ),
        // ANALYZE on a UTF-16 database is a known engine gap recorded in
        // tests/parity_engine_gaps.rs; keep UTF-16 programs running.
        22 if !schema.utf16 => ("ANALYZE;".to_string(), StepKind::Mutation),
        _ => (
            "PRAGMA page_size;".to_string(),
            StepKind::Query { ordered: true },
        ),
    };
    Step {
        sql,
        kind,
        params: Vec::new(),
    }
}

fn generate_expr(rng: &mut Rng, table: &Table) -> String {
    let name = rng.pick(&table.columns).name;
    match rng.below(24) {
        0 => name.to_string(),
        1 => format!("{name} + 1"),
        2 => format!("{name} * 2"),
        3 => format!("abs({name})"),
        4 => format!("coalesce({name}, 0)"),
        5 => format!("length({name})"),
        6 => format!("CASE WHEN {name} IS NULL THEN 0 ELSE 1 END"),
        7 => format!("({name} + {})", rng.range_i64(-5, 5)),
        8 => format!("upper(cast({name} AS TEXT))"),
        9 => format!("lower(cast({name} AS TEXT))"),
        10 => format!("substr(cast({name} AS TEXT), 1, 2)"),
        11 => format!("typeof({name})"),
        12 => format!("nullif({name}, {})", rng.range_i64(-3, 3)),
        13 => format!("iif({name} IS NULL, -1, {name})"),
        14 => format!("max({name}, {})", rng.range_i64(-5, 5)),
        15 => format!("min({name}, {})", rng.range_i64(-5, 5)),
        16 => format!("hex(cast({name} AS TEXT))"),
        17 => format!("length(cast({name} AS BLOB))"),
        18 => "'{\"a\":1,\"b\":[2,3]}' -> '$.a'".to_string(),
        19 => "'{\"a\":1,\"b\":[2,3]}' ->> '$.b[1]'".to_string(),
        20 => "json_extract('{\"a\":\"x\",\"b\":[7,8]}', '$.b[0]')".to_string(),
        21 => "json_type('{\"a\":[1,2]}', '$.a')".to_string(),
        22 => "json_array_length('[1,2,3]')".to_string(),
        _ => format!("json_quote({name})"),
    }
}

fn generate_condition(rng: &mut Rng, table: &Table, depth: usize) -> String {
    if depth == 0 {
        return generate_predicate(rng, table);
    }
    match rng.below(4) {
        0 => format!(
            "({} AND {})",
            generate_condition(rng, table, depth - 1),
            generate_condition(rng, table, depth - 1)
        ),
        1 => format!(
            "({} OR {})",
            generate_condition(rng, table, depth - 1),
            generate_condition(rng, table, depth - 1)
        ),
        2 => format!("NOT ({})", generate_condition(rng, table, depth - 1)),
        _ => generate_predicate(rng, table),
    }
}

fn generate_predicate(rng: &mut Rng, table: &Table) -> String {
    let column = rng.pick(&table.columns);
    let name = column.name;
    let int = rng.range_i64(-20, 20);
    let other = rng.range_i64(-20, 20);
    match column.ty {
        "TEXT" => {
            let text = *rng.pick(TEXTS);
            match rng.below(10) {
                0 => format!("{name} = {text}"),
                1 => format!("{name} IS NULL"),
                2 => format!("{name} IS NOT NULL"),
                3 => format!("{name} LIKE 'a%'"),
                4 => format!("{name} IN ({text}, 'b')"),
                5 => format!("{name} > {text}"),
                6 => format!("{name} LIKE 'a%' ESCAPE '\\'"),
                7 => format!("{name} NOT LIKE '%a%'"),
                8 => format!("{name} = {text} COLLATE NOCASE"),
                _ => format!("{name} < {text} COLLATE RTRIM"),
            }
        }
        "REAL" => {
            let real = *rng.pick(REALS);
            match rng.below(5) {
                0 => format!("{name} = {real}"),
                1 => format!("{name} > {real}"),
                2 => format!("{name} BETWEEN {int} AND {other}"),
                3 => format!("{name} IS NULL"),
                _ => format!("{name} IS NOT NULL"),
            }
        }
        _ => match rng.below(11) {
            0 => format!("{name} = {int}"),
            1 => format!("{name} > {int}"),
            2 => format!("{name} <= {int}"),
            3 => format!("{name} IS NULL"),
            4 => format!("{name} IS NOT NULL"),
            5 => format!("{name} BETWEEN {int} AND {other}"),
            6 => format!("{name} IN ({int}, {other})"),
            7 => format!("{name} != {int}"),
            8 => format!("cast({name} AS TEXT) > '10' COLLATE decimal"),
            9 => format!("cast({name} AS TEXT) < '10' COLLATE uint"),
            _ => format!("cast({name} AS TEXT) = '{int}' COLLATE RTRIM"),
        },
    }
}

fn generate_select(rng: &mut Rng, schema: &Schema) -> Step {
    let (sql, ordered) = match rng.below(11) {
        0 | 1 => generate_simple_select(rng, schema),
        2 => generate_aggregate_select(rng, schema),
        3 => generate_join_select(rng, schema),
        4 => generate_cte_select(rng, schema),
        5 => generate_scalar_select(rng, schema),
        6 => generate_window_select(rng, schema),
        7 => generate_view_select(rng, schema),
        8 => generate_compound_select(rng, schema),
        9 => generate_vtab_select(rng, schema),
        _ => generate_session_select(rng, schema),
    };
    Step {
        sql,
        kind: StepKind::Query { ordered },
        params: Vec::new(),
    }
}

/// Queries over the eponymous virtual tables (`generate_series`, `json_each`
/// and `json_tree`), both standalone and joined against a main table.
fn generate_vtab_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = &schema.tables[rng.below(schema.tables.len())];
    match rng.below(8) {
        0 => (
            "SELECT value FROM generate_series(1, 5) ORDER BY value;".to_string(),
            true,
        ),
        1 => (
            format!(
                "SELECT value FROM generate_series({}, {}, {}) ORDER BY value;",
                rng.range_i64(-2, 3),
                rng.range_i64(4, 9),
                1 + rng.range_i64(0, 2)
            ),
            true,
        ),
        2 => (
            "SELECT key, value, type, atom, fullkey, path, id, parent \
             FROM json_each('{\"a\":[1,2],\"b\":\"x\"}') ORDER BY fullkey;"
                .to_string(),
            true,
        ),
        3 => (
            "SELECT fullkey, type, atom, id, parent FROM json_tree('{\"a\":[1,2],\"b\":\"x\"}') \
             ORDER BY id;"
                .to_string(),
            true,
        ),
        4 => (
            format!(
                "SELECT t.id, s.value FROM {} AS t JOIN generate_series(1, 3) AS s \
                 ON s.value = t.id ORDER BY t.id, s.value;",
                table.name
            ),
            true,
        ),
        // A constant JSON argument: correlated table-valued function
        // arguments are a known engine gap (tests/parity_engine_gaps.rs), and
        // the bare `key` column avoids the keyword-qualifier gap `j.key`.
        5 => (
            format!(
                "SELECT t.id, key, value FROM {} AS t, \
                 json_each('{{\"a\":1,\"b\":2}}') ORDER BY t.id, key;",
                table.name
            ),
            true,
        ),
        6 => (
            "SELECT key, value, type FROM json_each('[true,false,null,1.5,\"x\"]') \
             ORDER BY key;"
                .to_string(),
            true,
        ),
        _ => (
            "SELECT value FROM generate_series(5, 1, -2) ORDER BY value;".to_string(),
            true,
        ),
    }
}

/// Queries that read the connection-scoped TEMP table and attached in-memory
/// database, including joins with the main tables.
fn generate_session_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = &schema.tables[rng.below(schema.tables.len())];
    match rng.below(6) {
        0 => ("SELECT id, v FROM aux.t ORDER BY id;".to_string(), true),
        1 => ("SELECT id, v FROM temp_t ORDER BY id;".to_string(), true),
        2 => (
            format!(
                "SELECT t.id, t.a, a.v FROM {} AS t LEFT JOIN aux.t AS a \
                 ON a.id = t.id ORDER BY t.id, a.v;",
                table.name
            ),
            true,
        ),
        3 => (
            format!(
                "SELECT t.id, temp_t.v FROM {} AS t LEFT JOIN temp_t \
                 ON temp_t.id = t.id ORDER BY t.id;",
                table.name
            ),
            true,
        ),
        4 => (
            "SELECT id, v FROM temp_t WHERE id IN (SELECT id FROM aux.t) ORDER BY id;".to_string(),
            true,
        ),
        _ => (
            "SELECT (SELECT count(*) FROM temp_t), (SELECT count(*) FROM aux.t);".to_string(),
            true,
        ),
    }
}

fn generate_simple_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = rng.pick(&schema.tables);
    let mut sql = String::from("SELECT ");
    // DISTINCT still compares as BINARY in our engine, so only use it when
    // no column carries a non-BINARY collation (a documented gap).
    let distinct = rng.chance(4)
        && table
            .columns
            .iter()
            .all(|column| column.collation.is_none());
    if distinct {
        sql.push_str("DISTINCT ");
    }
    if rng.chance(3) {
        sql.push('*');
    } else {
        let items = (0..=rng.below(3))
            .map(|_| generate_expr(rng, table))
            .collect::<Vec<_>>();
        sql.push_str(&items.join(", "));
    }
    write!(sql, " FROM {}", table.name).unwrap();
    if rng.chance(2) {
        write!(sql, " WHERE {}", generate_condition(rng, table, 2)).unwrap();
    }
    // `ORDER BY column, id` is a total order because `id` is unique in every
    // generated table. DISTINCT only permits ordering by output columns and
    // can still tie, so it is compared as a multiset.
    let mut ordered = rng.chance(2);
    if ordered {
        if distinct {
            sql.push_str(" ORDER BY 1");
            ordered = false;
        } else {
            let column = rng.pick(&table.columns).name;
            if rng.chance(3) {
                write!(sql, " ORDER BY {column} COLLATE NOCASE, id").unwrap();
            } else {
                write!(sql, " ORDER BY {column}, id").unwrap();
            }
            if rng.chance(2) {
                sql.push_str(" DESC");
            }
        }
    }
    // A LIMIT over an unordered (or DISTINCT) query can return an arbitrary
    // subset of tied rows, so only limit with a total order available.
    if rng.chance(3) && !distinct {
        if !ordered {
            sql.push_str(" ORDER BY id");
            ordered = true;
        }
        write!(sql, " LIMIT {}", 1 + rng.below(5)).unwrap();
    }
    sql.push(';');
    (sql, ordered)
}

#[allow(clippy::too_many_lines)]
fn generate_aggregate_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = rng.pick(&schema.tables);
    // GROUP BY still compares as BINARY in our engine, so stay on columns
    // without a non-BINARY collation (a documented gap).
    let group = table
        .columns
        .iter()
        .filter(|column| column.collation.is_none())
        .map(|column| column.name)
        .collect::<Vec<_>>();
    let group = if group.is_empty() {
        table.columns[0].name
    } else {
        *rng.pick(&group)
    };
    let numeric = table
        .columns
        .iter()
        .find(|column| column.ty != "TEXT")
        .unwrap_or(&table.columns[0])
        .name;
    if rng.chance(3) {
        let condition = generate_condition(rng, table, 1);
        let order = rng.pick(&table.columns[1..]).name;
        let (sql, ordered) = match rng.below(6) {
            0 => (
                format!(
                    "SELECT count(*) FILTER (WHERE {condition}), \
                     sum({numeric}) FILTER (WHERE {condition}) FROM {};",
                    table.name
                ),
                false,
            ),
            1 => (
                format!(
                    "SELECT {group}, count(*) FILTER (WHERE {condition}) FROM {} \
                     GROUP BY {group} ORDER BY {group};",
                    table.name
                ),
                true,
            ),
            // Ordered aggregates read a materialized subquery: over a direct
            // table scan `group_concat`/`json_group_array` ignore ORDER BY
            // (known engine gap).
            2 => (
                format!(
                    "SELECT group_concat(cast({numeric} AS TEXT), '-' ORDER BY {order}), \
                     json_group_array({numeric} ORDER BY {order}) FROM (SELECT * FROM {});",
                    table.name
                ),
                false,
            ),
            3 => (
                format!(
                    "SELECT string_agg(cast({numeric} AS TEXT), ',' ORDER BY {order} DESC) \
                     FROM (SELECT * FROM {});",
                    table.name
                ),
                false,
            ),
            4 => (
                format!(
                    "SELECT median({numeric}), percentile({numeric}, 50), \
                     percentile_cont({numeric}, 0.5), percentile_disc({numeric}, 0.5) \
                     FROM {};",
                    table.name
                ),
                false,
            ),
            _ => (
                format!(
                    "SELECT group_concat(cast({numeric} AS TEXT), '-' ORDER BY {order}) \
                     FILTER (WHERE {numeric} IS NOT NULL) FROM (SELECT * FROM {});",
                    table.name
                ),
                false,
            ),
        };
        return (sql, ordered);
    }
    let mut sql = String::new();
    if rng.chance(3) {
        write!(
            sql,
            "SELECT count(*), sum({numeric}), avg({numeric}), min({numeric}), max({numeric}) \
             FROM {}",
            table.name
        )
        .unwrap();
        if rng.chance(2) {
            write!(sql, " WHERE {}", generate_condition(rng, table, 1)).unwrap();
        }
        sql.push(';');
        return (sql, false);
    }
    write!(
        sql,
        "SELECT {group}, count(*), sum({numeric}), min({numeric}), max({numeric}) FROM {}",
        table.name
    )
    .unwrap();
    if rng.chance(2) {
        write!(sql, " WHERE {}", generate_condition(rng, table, 1)).unwrap();
    }
    write!(sql, " GROUP BY {group}").unwrap();
    if rng.chance(3) {
        sql.push_str(" HAVING count(*) > 0");
    }
    let ordered = rng.chance(2);
    if ordered {
        write!(sql, " ORDER BY {group}").unwrap();
    }
    sql.push(';');
    (sql, ordered)
}

fn generate_join_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let left = &schema.tables[rng.below(schema.tables.len())];
    let right = &schema.tables[rng.below(schema.tables.len())];
    let left_column = left.random_column(rng).name;
    let right_column = right.random_column(rng).name;
    // `total_order` is false for `SELECT *` arms: ordering by two columns
    // would not pin down the remaining output columns.
    let (mut sql, total_order) = match rng.below(10) {
        0 => (
            format!(
                "SELECT x.{left_column}, y.{right_column} FROM {} AS x, {} AS y WHERE x.id = y.id",
                left.name, right.name
            ),
            true,
        ),
        1 => (
            format!(
                "SELECT x.{left_column}, y.{right_column} FROM {} AS x CROSS JOIN {} AS y",
                left.name, right.name
            ),
            true,
        ),
        2 => (
            format!("SELECT * FROM {} NATURAL JOIN {}", left.name, right.name),
            false,
        ),
        3 => (
            format!("SELECT * FROM {} JOIN {} USING (id)", left.name, right.name),
            false,
        ),
        4 => (
            format!(
                "SELECT x.{left_column}, y.{right_column} FROM {} AS x RIGHT JOIN {} AS y ON x.id = y.id",
                left.name, right.name
            ),
            true,
        ),
        5 => (
            format!(
                "SELECT x.{left_column}, y.{right_column} FROM {} AS x LEFT JOIN {} AS y ON x.id = y.id",
                left.name, right.name
            ),
            true,
        ),
        6 => (
            format!(
                "SELECT x.{left_column}, y.{right_column} FROM {} AS x FULL JOIN {} AS y ON x.id = y.id",
                left.name, right.name
            ),
            false,
        ),
        7 => (
            format!(
                "SELECT * FROM {} LEFT JOIN {} USING (id)",
                left.name, right.name
            ),
            false,
        ),
        8 => (
            format!(
                "SELECT * FROM {} RIGHT JOIN {} NATURAL JOIN {}",
                left.name, right.name, left.name
            ),
            false,
        ),
        _ => {
            let third = &schema.tables[rng.below(schema.tables.len())];
            (
                format!(
                    "SELECT {}.id, {}.id FROM {} JOIN {} ON {}.id = {}.id \
                     JOIN {} ON {}.id = {}.id",
                    left.name,
                    third.name,
                    left.name,
                    right.name,
                    left.name,
                    right.name,
                    third.name,
                    third.name,
                    right.name
                ),
                false,
            )
        }
    };
    let mut ordered = total_order && rng.chance(2);
    if ordered {
        sql.push_str(" ORDER BY 1, 2");
    }
    if total_order && rng.chance(3) {
        if !ordered {
            sql.push_str(" ORDER BY 1, 2");
            ordered = true;
        }
        sql.push_str(" LIMIT 6");
    }
    sql.push(';');
    (sql, ordered)
}

fn generate_cte_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = &schema.tables[rng.below(schema.tables.len())];
    let column = table.random_column(rng).name;
    match rng.below(3) {
        0 => (
            format!(
                "WITH RECURSIVE cnt(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM cnt WHERE n < 5) \
                 SELECT n, {column} FROM cnt, {} ORDER BY n, 2;",
                table.name
            ),
            true,
        ),
        1 => {
            let other = &schema.tables[rng.below(schema.tables.len())];
            let other_column = other.random_column(rng).name;
            (
                format!(
                    "WITH a AS (SELECT id, {column} FROM {}), \
                     b AS (SELECT id, {other_column} FROM {}) \
                     SELECT a.id, a.{column}, b.{other_column} FROM a JOIN b ON a.id = b.id \
                     ORDER BY 1, 2;",
                    table.name, other.name
                ),
                true,
            )
        }
        _ => {
            let mut sql = format!("WITH q AS (SELECT {column}, id AS e FROM {}", table.name);
            if rng.chance(2) {
                write!(sql, " WHERE {}", generate_condition(rng, table, 1)).unwrap();
            }
            sql.push_str(") SELECT * FROM q");
            let ordered = rng.chance(2);
            if ordered {
                sql.push_str(" ORDER BY 1, 2");
            }
            sql.push(';');
            (sql, ordered)
        }
    }
}

fn generate_scalar_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let outer = &schema.tables[rng.below(schema.tables.len())];
    let inner = &schema.tables[rng.below(schema.tables.len())];
    let function = *rng.pick(&["max", "min", "count", "sum"]);
    let inner_column = inner.random_column(rng).name;
    let outer_column = outer.random_column(rng).name;
    let sql = format!(
        "SELECT (SELECT {function}({inner_column}) FROM {}) AS m, {outer_column} FROM {};",
        inner.name, outer.name
    );
    (sql, false)
}

fn generate_window_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = &schema.tables[rng.below(schema.tables.len())];
    let column = table.random_column(rng).name;
    let other = table.random_column(rng).name;
    let id = table.columns[0].name;
    let expr = match rng.below(14) {
        0 => format!("row_number() OVER (ORDER BY {column})"),
        1 => format!("sum({id}) OVER (PARTITION BY {column} ORDER BY {id})"),
        2 => format!("count(*) OVER (ORDER BY {column})"),
        3 => format!("rank() OVER (ORDER BY {column}) + dense_rank() OVER (ORDER BY {column})"),
        4 => format!(
            "sum({id}) OVER (PARTITION BY {column} ORDER BY {id} \
             ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)"
        ),
        5 => format!("lag({other}) OVER (ORDER BY {id})"),
        6 => format!(
            "first_value({other}) OVER (PARTITION BY {column} ORDER BY {id} \
             ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)"
        ),
        7 => format!(
            "sum({id}) OVER (ORDER BY {id} RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)"
        ),
        8 => format!(
            "sum({id}) OVER (PARTITION BY {column} ORDER BY {id} \
             GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW)"
        ),
        9 => format!(
            "sum({id}) OVER (PARTITION BY {column} ORDER BY {id} \
             ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE GROUP)"
        ),
        10 => format!("ntile(2) OVER (PARTITION BY {column} ORDER BY {id})"),
        11 => format!("nth_value({other}, 2) OVER (ORDER BY {id})"),
        12 => {
            format!("sum({id}) FILTER (WHERE {id} > 0) OVER (PARTITION BY {column} ORDER BY {id})")
        }
        _ => format!(
            "group_concat(cast({other} AS TEXT), ',') FILTER (WHERE {other} IS NOT NULL) \
             OVER (PARTITION BY {column} ORDER BY {id})"
        ),
    };
    let mut sql = format!("SELECT {id}, {column}, {expr} AS w FROM {}", table.name);
    if rng.chance(3) {
        sql.push_str(" WHERE id IS NOT NULL");
    }
    // `id` is unique in every generated table, so ordering by it is total.
    write!(sql, " ORDER BY {id}, 2;").unwrap();
    (sql, true)
}

fn generate_view_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    if schema.views.is_empty() {
        return generate_simple_select(rng, schema);
    }
    let view = rng.pick(&schema.views);
    // Views may have one or two columns, so only order by the first; the
    // comparison treats the rows as a multiset, which is safe either way.
    (format!("SELECT * FROM {view} ORDER BY 1;"), false)
}

fn generate_compound_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let left = &schema.tables[rng.below(schema.tables.len())];
    let right = &schema.tables[rng.below(schema.tables.len())];
    // Compound set operations still compare as BINARY in our engine, so use
    // columns without a non-BINARY collation (a documented gap).
    let plain = |table: &Table| {
        table
            .columns
            .iter()
            .filter(|column| column.collation.is_none())
            .map(|column| column.name)
            .collect::<Vec<_>>()
    };
    let left_names = plain(left);
    let right_names = plain(right);
    let left_column = if left_names.is_empty() {
        "id"
    } else {
        *rng.pick(&left_names)
    };
    let right_column = if right_names.is_empty() {
        "id"
    } else {
        *rng.pick(&right_names)
    };
    let operator = *rng.pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]);
    let mut sql = format!(
        "SELECT {left_column} FROM {} {operator} SELECT {right_column} FROM {}",
        left.name, right.name
    );
    let mut ordered = rng.chance(2);
    if ordered {
        sql.push_str(" ORDER BY 1");
    }
    if rng.chance(3) {
        if !ordered {
            sql.push_str(" ORDER BY 1");
            ordered = true;
        }
        sql.push_str(" LIMIT 5");
    }
    sql.push(';');
    (sql, ordered)
}

/// A long-lived `sqlite3` CLI process fed one statement at a time.
///
/// Spawning the CLI for every statement dominates the runtime, so a single
/// process is kept per database. `.bail on` makes it exit after a rejected
/// statement; the process is then restarted on the same file (SQLite already
/// rolled the statement back).
struct Oracle {
    db: PathBuf,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: ChildStderr,
}

impl Oracle {
    fn spawn(db: &Path) -> Self {
        let mut child = Command::new(SQLITE3)
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to start the reference sqlite3");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let stderr = child.stderr.take().unwrap();
        let mut oracle = Self {
            db: db.to_path_buf(),
            child,
            stdin,
            stdout,
            stderr,
        };
        oracle.send(".bail on\n");
        oracle
    }

    fn send(&mut self, text: &str) {
        self.stdin.write_all(text.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    /// Runs one statement and returns its stdout, or the error text when the
    /// reference engine rejected it.
    fn run(&mut self, sql: &str) -> Result<String, String> {
        self.send(sql);
        self.send("\nSELECT '<<<END>>>';\n");
        let mut output = String::new();
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            if read == 0 {
                let mut error = String::new();
                let _ = self.stderr.read_to_string(&mut error);
                let _ = self.child.wait();
                let db = self.db.clone();
                *self = Self::spawn(&db);
                return Err(error);
            }
            if line == "<<<END>>>\n" {
                return Ok(output);
            }
            output.push_str(&line);
        }
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

/// A value rendered as a SQL literal, for the oracle side of a parameterized
/// statement (the reference CLI cannot bind parameters while `.bail on` is
/// active, so the literal is substituted instead).
fn sql_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(number) => number.to_string(),
        Value::Real(real) => format!("{real:?}"),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Blob(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                write!(hex, "{byte:02x}").unwrap();
            }
            format!("x'{hex}'")
        }
    }
}

/// Replaces every `:pN` parameter in `sql` with its bound literal.
fn substitute_params(sql: &str, params: &[(String, Value)]) -> String {
    let mut ordered = params.to_vec();
    // Longest names first so `:p10` is not clobbered by `:p1`.
    ordered.sort_by_key(|left| std::cmp::Reverse(left.0.len()));
    let mut output = sql.to_string();
    for (name, value) in ordered {
        output = output.replace(&name, &sql_literal(&value));
    }
    output
}

fn run_oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn oracle_ok(db: &Path, sql: &str) -> String {
    match run_oracle(db, sql) {
        Ok(output) => output,
        Err(error) => panic!("reference sqlite3 failed on {sql:?}: {error}"),
    }
}

fn render_rows(rows: &[Vec<Value>]) -> String {
    let mut output = String::new();
    for row in rows {
        let fields = row
            .iter()
            .map(Value::to_cli_string)
            .collect::<Vec<_>>()
            .join("|");
        output.push_str(&fields);
        output.push('\n');
    }
    output
}

fn render_results(results: &[rusty_sqlite::exec::executor::QueryResult]) -> String {
    results
        .last()
        .map_or_else(String::new, |result| render_rows(&result.rows))
}

/// Splits CLI list-mode output into rows. An empty output has no rows, while a
/// single blank line is one row whose only field is NULL.
fn output_rows(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    // Drop only the final line terminator: a trailing NULL-only row renders as
    // an empty line and must not be trimmed away.
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.split('\n').map(str::to_string).collect()
}

fn field_equal(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    // COMPAT.md documents that real-to-text output can differ in the last
    // digit; compare numbers with a tolerance instead of as strings.
    match (left.parse::<f64>(), right.parse::<f64>()) {
        (Ok(a), Ok(b)) => (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0),
        _ => false,
    }
}

fn rows_equal(left: &str, right: &str) -> bool {
    let left = left.split('|').collect::<Vec<_>>();
    let right = right.split('|').collect::<Vec<_>>();
    left.len() == right.len() && left.iter().zip(&right).all(|(a, b)| field_equal(a, b))
}

fn equivalent(left: &str, right: &str, ordered: bool) -> bool {
    let mut left = output_rows(left);
    let mut right = output_rows(right);
    if !ordered {
        left.sort();
        right.sort();
    }
    left.len() == right.len() && left.iter().zip(&right).all(|(a, b)| rows_equal(a, b))
}

fn fail(seed: u64, statements: usize, log: &[String], detail: &str) -> ! {
    let mut message = format!(
        "differential fuzz mismatch for seed {seed:#x}\n\
         reproduce: FUZZ_SEED={seed:#x} FUZZ_ROUNDS={statements} \
         cargo test --test differential_fuzz\n\nstatements:\n"
    );
    for (index, sql) in log.iter().enumerate() {
        writeln!(message, "{index:3}: {sql}").unwrap();
    }
    message.push('\n');
    message.push_str(detail);
    panic!("{message}");
}

/// Whether the table is a rowid table (not `WITHOUT ROWID`).
fn table_has_rowid(db: &Path, table: &str) -> bool {
    let list = oracle_ok(db, "PRAGMA table_list");
    for line in list.lines() {
        let fields: Vec<&str> = line.split('|').collect();
        // schema|name|type|ncol|wr|strict
        if fields.len() >= 6 && fields[1] == table && fields[2] == "table" {
            return fields[4] == "0";
        }
    }
    true
}

fn dump_table(db: &Path, table: &str) -> String {
    let info = oracle_ok(db, &format!("PRAGMA table_info({table})"));
    let columns = info
        .lines()
        .filter_map(|line| line.split('|').nth(1))
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut projection = Vec::new();
    let mut order = Vec::new();
    if table_has_rowid(db, table) {
        projection.push("quote(rowid)".to_string());
        order.push("rowid".to_string());
    }
    for column in &columns {
        projection.push(format!("quote({column})"));
        order.push(column.clone());
    }
    oracle_ok(
        db,
        &format!(
            "SELECT {} FROM {table} ORDER BY {}",
            projection.join(", "),
            order.join(", ")
        ),
    )
}

fn compare_final(seed: u64, statements: usize, log: &[String], oracle_db: &Path, ours_db: &Path) {
    let schema_sql =
        "SELECT type, name, tbl_name, coalesce(sql, '') FROM sqlite_schema ORDER BY type, name";
    let oracle_schema = oracle_ok(oracle_db, schema_sql);
    let ours_schema = oracle_ok(ours_db, schema_sql);
    if oracle_schema != ours_schema {
        fail(
            seed,
            statements,
            log,
            &format!(
                "sqlite_schema differs\n--- oracle ---\n{oracle_schema}\n--- ours ---\n{ours_schema}\n"
            ),
        );
    }

    let oracle_check = oracle_ok(oracle_db, "PRAGMA integrity_check");
    let ours_check = oracle_ok(ours_db, "PRAGMA integrity_check");
    if oracle_check != ours_check {
        fail(
            seed,
            statements,
            log,
            &format!(
                "integrity_check differs\n--- oracle ---\n{oracle_check}\n--- ours ---\n{ours_check}\n"
            ),
        );
    }

    let names = oracle_ok(
        oracle_db,
        "SELECT name FROM sqlite_schema WHERE type = 'table' \
         AND name NOT LIKE 'sqlite_%' ORDER BY name",
    );
    for name in names.lines() {
        let oracle_rows = dump_table(oracle_db, name);
        let ours_rows = dump_table(ours_db, name);
        if oracle_rows != ours_rows {
            fail(
                seed,
                statements,
                log,
                &format!(
                    "table {name} differs\n--- oracle ---\n{oracle_rows}\n--- ours ---\n{ours_rows}\n"
                ),
            );
        }
    }
}

fn parse_seed(text: &str) -> u64 {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.unwrap_or_else(|_| panic!("invalid seed {text:?}; FUZZ_SEED takes integers"))
}

/// Reads a comma-separated seed list from `variable`, or the default.
fn env_seeds(variable: &str, default: &[u64]) -> Vec<u64> {
    let Ok(text) = std::env::var(variable) else {
        return default.to_vec();
    };
    let seeds = text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(parse_seed)
        .collect::<Vec<_>>();
    if seeds.is_empty() {
        default.to_vec()
    } else {
        seeds
    }
}

/// Reads a round count from `variable`, or the default.
fn env_rounds(variable: &str, default: usize) -> usize {
    match std::env::var(variable) {
        Ok(text) => text
            .parse()
            .unwrap_or_else(|_| panic!("invalid round count {text:?} in {variable}")),
        Err(_) => default,
    }
}

#[allow(clippy::too_many_lines)]
fn run_seed(seed: u64, statements: usize) {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-difffuzz-{}-{seed:x}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    for name in ["base.db", "oracle.db", "ours.db"] {
        let _ = fs::remove_file(dir.join(name));
    }
    let base_db = dir.join("base.db");
    let oracle_db = dir.join("oracle.db");
    let ours_db = dir.join("ours.db");

    let mut rng = Rng::new(seed);
    let mut schema = generate_schema(&mut rng);

    // Occasionally build the database as UTF-16le or UTF-16be, exercising
    // encoding detection, text transcoding and byte-level functions.
    let mut setup = String::new();
    let encoding_sql = match rng.below(4) {
        0 => Some("PRAGMA encoding = 'UTF-16le';"),
        1 => Some("PRAGMA encoding = 'UTF-16be';"),
        _ => None,
    };
    if let Some(sql) = encoding_sql {
        setup.push_str(sql);
        setup.push('\n');
        schema.utf16 = true;
    }
    setup.push_str(&schema.statements.join("\n"));
    let output = Command::new(SQLITE3)
        .arg(&base_db)
        .arg(&setup)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "reference sqlite3 failed to build the schema for seed {seed:#x}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::copy(&base_db, &oracle_db).unwrap();
    fs::copy(&base_db, &ours_db).unwrap();

    let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database");
    let mut oracle = Oracle::spawn(&oracle_db);
    let mut next_id = vec![1_i64; schema.tables.len()];
    let mut savepoint_counter = 0_u32;
    // The log starts with the schema so a printed failure is a full repro.
    let mut log = vec!["-- schema:".to_string()];
    if let Some(sql) = encoding_sql {
        log.push(sql.to_string());
    }
    log.extend(schema.statements.iter().cloned());
    log.push("-- session:".to_string());
    for sql in &schema.session_setup {
        log.push(sql.clone());
        if let Err(error) = oracle.run(sql) {
            panic!("reference sqlite3 rejected session setup {sql:?}: {error}");
        }
        executor::execute_all(&mut pager, sql)
            .unwrap_or_else(|error| panic!("our engine rejected session setup {sql:?}: {error}"));
    }
    log.push("-- program:".to_string());
    let mut skipped = 0_usize;
    let mut queries = 0_usize;

    for _ in 0..statements {
        let step = generate_step(&mut rng, &schema, &mut next_id, &mut savepoint_counter);
        log.push(step.sql.clone());
        // The oracle gets the parameter values substituted as literals; our
        // engine binds them through the library API.
        let oracle_sql = substitute_params(&step.sql, &step.params);
        if oracle_sql != step.sql {
            log.push(format!("-- oracle: {oracle_sql}"));
        }
        // A constraint violation on random data: SQLite rolled the statement
        // back, so leave our copy untouched too.
        let Ok(oracle_output) = oracle.run(&oracle_sql) else {
            log.push("-- skipped: reference sqlite3 rejected it".to_string());
            skipped += 1;
            continue;
        };
        let mut bound = Params::new();
        for (name, value) in &step.params {
            bound.bind(name.clone(), value.clone());
        }
        match step.kind {
            StepKind::Mutation => {
                if let Err(error) = executor::execute_all_with_params(&mut pager, &step.sql, &bound)
                {
                    fail(
                        seed,
                        statements,
                        &log,
                        &format!("our engine rejected a statement the oracle accepted: {error}\n"),
                    );
                }
            }
            StepKind::Query { ordered } => {
                queries += 1;
                match executor::execute_all_with_params(&mut pager, &step.sql, &bound) {
                    Err(error) => fail(
                        seed,
                        statements,
                        &log,
                        &format!("our engine rejected a query the oracle accepted: {error}\n"),
                    ),
                    Ok(results) => {
                        let ours = render_results(&results);
                        if !equivalent(&oracle_output, &ours, ordered) {
                            fail(
                                seed,
                                statements,
                                &log,
                                &format!(
                                    "SELECT result differs\n--- oracle ---\n{oracle_output}\n--- ours ---\n{ours}\n"
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    drop(pager);
    oracle.shutdown();
    assert!(
        skipped <= statements / 4,
        "seed {seed:#x}: {skipped} of {statements} statements were rejected by the oracle"
    );
    assert!(
        queries >= 10,
        "seed {seed:#x}: only {queries} queries were compared"
    );
    compare_final(seed, statements, &log, &oracle_db, &ours_db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn differential_fuzz() {
    if !Path::new(SQLITE3).exists() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let statements = env_rounds("FUZZ_ROUNDS", STATEMENTS);
    for seed in env_seeds("FUZZ_SEED", SEEDS) {
        run_seed(seed, statements);
    }
}
