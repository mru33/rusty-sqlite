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
//! `WITHOUT ROWID` tables, collations and bound parameters. It still avoids
//! the documented gaps (correlated subqueries in DML, non-BINARY collations in
//! `GROUP BY`/`DISTINCT`, bare columns next to `min`/`max`, `min`/`max` window
//! functions, upserts on `WITHOUT ROWID` tables).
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

/// Programs to run. Each seed is an independent, reproducible run.
const SEEDS: &[u64] = &[0xd1ff_0001, 0xd1ff_0002];
/// Statements per program.
const STATEMENTS: usize = 100;

const TYPES: &[&str] = &["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB"];
const TEXTS: &[&str] = &["'a'", "'b'", "'hello'", "''", "'x y'", "'it''s'", "'A'"];
const REALS: &[&str] = &["1.5", "-2.25", "0.0", "3.75", "2.0"];
const COLLATIONS: &[&str] = &["NOCASE", "RTRIM", "BINARY"];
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
    statements: Vec<String>,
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
            statements.push(format!(
                "CREATE INDEX i_{table_name}_{} ON {table_name}({definition});",
                column.name
            ));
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
        }
    }

    Schema {
        tables,
        views,
        statements,
    }
}

fn generate_step(
    rng: &mut Rng,
    schema: &Schema,
    next_id: &mut [i64],
    savepoint_counter: &mut u32,
) -> Step {
    match rng.below(100) {
        0..=23 => generate_insert(rng, schema, next_id),
        24..=39 => generate_update(rng, schema),
        40..=48 => generate_delete(rng, schema),
        49..=56 => generate_upsert(rng, schema, next_id),
        57..=62 => generate_savepoint(rng, schema, next_id, savepoint_counter),
        63..=69 => generate_pragma(rng, schema),
        _ => generate_select(rng, schema),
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

fn generate_pragma(rng: &mut Rng, schema: &Schema) -> Step {
    let table = rng.pick(&schema.tables);
    let (sql, kind) = match rng.below(10) {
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
        _ => (
            "PRAGMA encoding;".to_string(),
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
    match rng.below(8) {
        0 => name.to_string(),
        1 => format!("{name} + 1"),
        2 => format!("{name} * 2"),
        3 => format!("abs({name})"),
        4 => format!("coalesce({name}, 0)"),
        5 => format!("length({name})"),
        6 => format!("CASE WHEN {name} IS NULL THEN 0 ELSE 1 END"),
        _ => format!("({name} + {})", rng.range_i64(-5, 5)),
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
            match rng.below(8) {
                0 => format!("{name} = {text}"),
                1 => format!("{name} IS NULL"),
                2 => format!("{name} IS NOT NULL"),
                3 => format!("{name} LIKE 'a%'"),
                4 => format!("{name} IN ({text}, 'b')"),
                5 => format!("{name} > {text}"),
                6 => format!("{name} LIKE 'a%' ESCAPE '\\'"),
                _ => format!("{name} NOT LIKE '%a%'"),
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
        _ => match rng.below(8) {
            0 => format!("{name} = {int}"),
            1 => format!("{name} > {int}"),
            2 => format!("{name} <= {int}"),
            3 => format!("{name} IS NULL"),
            4 => format!("{name} IS NOT NULL"),
            5 => format!("{name} BETWEEN {int} AND {other}"),
            6 => format!("{name} IN ({int}, {other})"),
            _ => format!("{name} != {int}"),
        },
    }
}

fn generate_select(rng: &mut Rng, schema: &Schema) -> Step {
    let (sql, ordered) = match rng.below(9) {
        0 | 1 => generate_simple_select(rng, schema),
        2 => generate_aggregate_select(rng, schema),
        3 => generate_join_select(rng, schema),
        4 => generate_cte_select(rng, schema),
        5 => generate_scalar_select(rng, schema),
        6 => generate_window_select(rng, schema),
        7 => generate_view_select(rng, schema),
        _ => generate_compound_select(rng, schema),
    };
    Step {
        sql,
        kind: StepKind::Query { ordered },
        params: Vec::new(),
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
            write!(sql, " ORDER BY {column}, id").unwrap();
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
    let (mut sql, total_order) = match rng.below(6) {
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
        _ => (
            format!(
                "SELECT x.{left_column}, y.{right_column} FROM {} AS x LEFT JOIN {} AS y ON x.id = y.id",
                left.name, right.name
            ),
            true,
        ),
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
    let expr = match rng.below(6) {
        0 => format!("row_number() OVER (ORDER BY {column})"),
        1 => format!("sum({id}) OVER (PARTITION BY {column} ORDER BY {id})"),
        2 => format!("count(*) OVER (ORDER BY {column})"),
        3 => format!("rank() OVER (ORDER BY {column}) + dense_rank() OVER (ORDER BY {column})"),
        4 => format!(
            "sum({id}) OVER (PARTITION BY {column} ORDER BY {id} \
             ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)"
        ),
        _ => format!("lag({other}) OVER (ORDER BY {id})"),
    };
    let mut sql = format!("SELECT {column}, {expr} AS w FROM {}", table.name);
    if rng.chance(3) {
        sql.push_str(" WHERE id IS NOT NULL");
    }
    sql.push_str(" ORDER BY 1, 2;");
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
    let schema = generate_schema(&mut rng);

    let setup = schema.statements.join("\n");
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
    log.extend(schema.statements.iter().cloned());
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
