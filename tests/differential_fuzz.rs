//! Seeded differential fuzzer against the reference SQLite CLI in `no rust/`.
//!
//! For each seed we build a random schema with the oracle, copy the database
//! into two identical files, and replay a random SQL program through both
//! engines. Every generated `SELECT` is executed on both sides and its result
//! set compared; at the end the whole database state is compared by having the
//! oracle dump every table (`SELECT rowid, quote(...) ... ORDER BY rowid`), the
//! `sqlite_schema` rows and `PRAGMA integrity_check`.
//!
//! The generator deliberately stays inside the feature set documented in
//! `COMPAT.md`: it avoids correlated subqueries, non-BINARY collations in
//! GROUP BY, bare columns next to `min`/`max`, and `min`/`max` window
//! functions. Real-to-text differences in the last significant digit are
//! normalized away, and rows of unordered queries are compared as multisets.
//!
//! On any mismatch the seed, the full statement log and the differing output
//! are printed. Skipped cleanly when the reference `sqlite3` is absent.

use std::{
    fmt::Write as _,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

/// Programs to run. Each seed is an independent, reproducible run.
const SEEDS: &[u64] = &[0xd1ff_0001, 0xd1ff_0002];
/// Statements per program.
const STATEMENTS: usize = 100;

const TYPES: &[&str] = &["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB"];
const TEXTS: &[&str] = &["'a'", "'b'", "'hello'", "''", "'x y'", "'it''s'"];
const REALS: &[&str] = &["1.5", "-2.25", "0.0", "3.75", "2.0"];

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
}

#[derive(Clone)]
struct Table {
    name: String,
    columns: Vec<Column>,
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

fn generate_schema(rng: &mut Rng) -> Schema {
    let mut statements = Vec::new();
    let mut tables = Vec::new();
    let table_count = 2 + rng.below(2);
    for index in 0..table_count {
        let name = format!("t{index}");
        let mut columns = vec![Column {
            name: "id",
            ty: "INTEGER",
            not_null: true,
        }];
        let mut definitions = if rng.chance(2) {
            vec!["id INTEGER PRIMARY KEY".to_string()]
        } else {
            vec!["id INTEGER UNIQUE".to_string()]
        };
        let extras = 1 + rng.below(3);
        for column_name in ["a", "b", "c"].iter().take(extras) {
            let column_name = *column_name;
            let ty = *rng.pick(TYPES);
            let not_null = rng.chance(3);
            columns.push(Column {
                name: column_name,
                ty,
                not_null,
            });
            let mut definition = format!("{column_name} {ty}");
            if not_null {
                definition.push_str(" NOT NULL");
            }
            if rng.chance(4) {
                definition.push_str(" DEFAULT 0");
            }
            definitions.push(definition);
        }
        statements.push(format!("CREATE TABLE {name}({});", definitions.join(", ")));
        tables.push(Table { name, columns });
    }

    for table in &tables {
        if rng.chance(2) {
            let table_name = &table.name;
            let column = table.columns[1].name;
            statements.push(format!(
                "CREATE INDEX i_{table_name}_{column} ON {table_name}({column});"
            ));
        }
    }

    let mut views = Vec::new();
    if rng.chance(2) {
        let table = &tables[rng.below(tables.len())];
        let view = format!("v{}", views.len());
        let column = table.columns[1].name;
        statements.push(format!(
            "CREATE VIEW {view} AS SELECT id, {column} FROM {};",
            table.name
        ));
        views.push(view);
    }

    if rng.chance(2) {
        let table_name = &tables[0].name;
        statements.push("CREATE TABLE audit(n INTEGER);".to_string());
        statements.push("INSERT INTO audit VALUES (0);".to_string());
        statements.push(format!(
            "CREATE TRIGGER trg_audit AFTER INSERT ON {table_name} \
             BEGIN UPDATE audit SET n = n + 1; END;"
        ));
    }

    Schema {
        tables,
        views,
        statements,
    }
}

fn generate_step(rng: &mut Rng, schema: &Schema, next_id: &mut [i64]) -> (String, StepKind) {
    match rng.below(100) {
        0..=27 => (generate_insert(rng, schema, next_id), StepKind::Mutation),
        28..=45 => (generate_update(rng, schema), StepKind::Mutation),
        46..=55 => (generate_delete(rng, schema), StepKind::Mutation),
        56..=63 => (generate_upsert(rng, schema, next_id), StepKind::Mutation),
        _ => {
            let (sql, ordered) = generate_select(rng, schema);
            (sql, StepKind::Query { ordered })
        }
    }
}

fn generate_value(rng: &mut Rng, column: &Column) -> String {
    if !column.not_null && rng.chance(8) {
        return "NULL".to_string();
    }
    match column.ty {
        "TEXT" => rng.pick(TEXTS).to_string(),
        "REAL" => rng.pick(REALS).to_string(),
        _ => rng.range_i64(-20, 20).to_string(),
    }
}

fn generate_insert(rng: &mut Rng, schema: &Schema, next_id: &mut [i64]) -> String {
    let index = rng.below(schema.tables.len());
    let table = &schema.tables[index];
    let rows = if rng.chance(4) { 2 } else { 1 };
    let mut tuples = Vec::new();
    for _ in 0..rows {
        let id = next_id[index];
        next_id[index] += 1;
        let mut values = vec![id.to_string()];
        for column in &table.columns[1..] {
            values.push(generate_value(rng, column));
        }
        tuples.push(format!("({})", values.join(", ")));
    }
    let names = table
        .columns
        .iter()
        .map(|column| column.name)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "INSERT INTO {}({names}) VALUES {};",
        table.name,
        tuples.join(", ")
    )
}

fn generate_update(rng: &mut Rng, schema: &Schema) -> String {
    let table = rng.pick(&schema.tables);
    let column = rng.pick(&table.columns[1..]).name;
    let expr = generate_expr(rng, table);
    let mut sql = format!("UPDATE {} SET {column} = {expr}", table.name);
    if !rng.chance(4) {
        write!(sql, " WHERE {}", generate_condition(rng, table, 2)).unwrap();
    }
    sql.push(';');
    sql
}

fn generate_delete(rng: &mut Rng, schema: &Schema) -> String {
    let table = rng.pick(&schema.tables);
    let mut sql = format!("DELETE FROM {}", table.name);
    if !rng.chance(3) {
        write!(sql, " WHERE {}", generate_condition(rng, table, 2)).unwrap();
    }
    sql.push(';');
    sql
}

fn generate_upsert(rng: &mut Rng, schema: &Schema, next_id: &[i64]) -> String {
    let index = rng.below(schema.tables.len());
    let table = &schema.tables[index];
    let id = rng.range_i64(0, next_id[index].max(2) + 2);
    let column = rng.pick(&table.columns[1..]);
    let value = generate_value(rng, column);
    let name = column.name;
    format!(
        "INSERT INTO {}(id, {name}) VALUES ({id}, {value}) \
         ON CONFLICT(id) DO UPDATE SET {name} = excluded.{name};",
        table.name
    )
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
            match rng.below(6) {
                0 => format!("{name} = {text}"),
                1 => format!("{name} IS NULL"),
                2 => format!("{name} IS NOT NULL"),
                3 => format!("{name} LIKE 'a%'"),
                4 => format!("{name} IN ({text}, 'b')"),
                _ => format!("{name} > {text}"),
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

fn generate_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    match rng.below(8) {
        0 | 1 => generate_simple_select(rng, schema),
        2 => generate_aggregate_select(rng, schema),
        3 => generate_join_select(rng, schema),
        4 => generate_cte_select(rng, schema),
        5 => generate_scalar_select(rng, schema),
        6 => generate_window_select(rng, schema),
        _ => generate_view_select(rng, schema),
    }
}

fn generate_simple_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = rng.pick(&schema.tables);
    let mut sql = String::from("SELECT ");
    if rng.chance(4) {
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
    let ordered = rng.chance(2);
    if ordered {
        let column = rng.pick(&table.columns).name;
        write!(sql, " ORDER BY {column}").unwrap();
        if rng.chance(2) {
            sql.push_str(" DESC");
        }
    }
    if rng.chance(3) {
        write!(sql, " LIMIT {}", 1 + rng.below(5)).unwrap();
    }
    sql.push(';');
    (sql, ordered)
}

fn generate_aggregate_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = rng.pick(&schema.tables);
    let group = rng.pick(&table.columns).name;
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
    let left = &schema.tables[0];
    let right = &schema.tables[1 + rng.below(schema.tables.len() - 1)];
    let kind = if rng.chance(2) { "JOIN" } else { "LEFT JOIN" };
    let left_column = rng.pick(&left.columns).name;
    let right_column = rng.pick(&right.columns).name;
    let mut sql = format!(
        "SELECT x.{left_column}, y.{right_column} FROM {} AS x {kind} {} AS y ON x.id = y.id",
        left.name, right.name
    );
    let ordered = rng.chance(2);
    if ordered {
        sql.push_str(" ORDER BY 1, 2");
    }
    sql.push(';');
    (sql, ordered)
}

fn generate_cte_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = rng.pick(&schema.tables);
    let column = rng.pick(&table.columns).name;
    let expr = generate_expr(rng, table);
    let mut sql = format!(
        "WITH q AS (SELECT {column}, {expr} AS e FROM {}",
        table.name
    );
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

fn generate_scalar_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let outer = &schema.tables[0];
    let inner = &schema.tables[1 + rng.below(schema.tables.len() - 1)];
    let function = *rng.pick(&["max", "min", "count", "sum"]);
    let inner_column = rng.pick(&inner.columns).name;
    let outer_column = rng.pick(&outer.columns).name;
    let sql = format!(
        "SELECT (SELECT {function}({inner_column}) FROM {}) AS m, {outer_column} FROM {};",
        inner.name, outer.name
    );
    (sql, false)
}

fn generate_window_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    let table = rng.pick(&schema.tables);
    let column = rng.pick(&table.columns).name;
    let id = table.columns[0].name;
    let expr = match rng.below(3) {
        0 => format!("row_number() OVER (ORDER BY {column})"),
        1 => format!("sum({id}) OVER (PARTITION BY {column} ORDER BY {id})"),
        _ => format!("count(*) OVER (ORDER BY {column})"),
    };
    let sql = format!(
        "SELECT {column}, {expr} AS w FROM {} ORDER BY 1, 2;",
        table.name
    );
    (sql, true)
}

fn generate_view_select(rng: &mut Rng, schema: &Schema) -> (String, bool) {
    if schema.views.is_empty() {
        return generate_simple_select(rng, schema);
    }
    let view = rng.pick(&schema.views);
    (format!("SELECT * FROM {view} ORDER BY 1, 2;"), true)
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
    text.trim_end_matches('\n')
        .split('\n')
        .map(str::to_string)
        .collect()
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

fn fail(seed: u64, log: &[String], detail: &str) -> ! {
    let mut message = format!("differential fuzz mismatch for seed {seed:#x}\n\nstatements:\n");
    for (index, sql) in log.iter().enumerate() {
        writeln!(message, "{index:3}: {sql}").unwrap();
    }
    message.push('\n');
    message.push_str(detail);
    panic!("{message}");
}

fn dump_table(db: &Path, table: &str) -> String {
    let info = oracle_ok(db, &format!("PRAGMA table_info({table})"));
    let columns = info
        .lines()
        .filter_map(|line| line.split('|').nth(1))
        .map(|name| format!("quote({name})"))
        .collect::<Vec<_>>()
        .join(", ");
    oracle_ok(
        db,
        &format!("SELECT quote(rowid), {columns} FROM {table} ORDER BY rowid"),
    )
}

fn compare_final(seed: u64, log: &[String], oracle_db: &Path, ours_db: &Path) {
    let schema_sql =
        "SELECT type, name, tbl_name, coalesce(sql, '') FROM sqlite_schema ORDER BY type, name";
    let oracle_schema = oracle_ok(oracle_db, schema_sql);
    let ours_schema = oracle_ok(ours_db, schema_sql);
    if oracle_schema != ours_schema {
        fail(
            seed,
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
                log,
                &format!(
                    "table {name} differs\n--- oracle ---\n{oracle_rows}\n--- ours ---\n{ours_rows}\n"
                ),
            );
        }
    }
}

fn run_seed(seed: u64) {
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
    let mut log = Vec::new();
    let mut skipped = 0_usize;
    let mut queries = 0_usize;

    for _ in 0..STATEMENTS {
        let (sql, kind) = generate_step(&mut rng, &schema, &mut next_id);
        log.push(sql.clone());
        // A constraint violation on random data: SQLite rolled the statement
        // back, so leave our copy untouched too.
        let Ok(oracle_output) = oracle.run(&sql) else {
            log.push("-- skipped: reference sqlite3 rejected it".to_string());
            skipped += 1;
            continue;
        };
        match kind {
            StepKind::Mutation => {
                if let Err(error) = executor::execute_all(&mut pager, &sql) {
                    fail(
                        seed,
                        &log,
                        &format!("our engine rejected a statement the oracle accepted: {error}\n"),
                    );
                }
            }
            StepKind::Query { ordered } => {
                queries += 1;
                match executor::execute_all(&mut pager, &sql) {
                    Err(error) => fail(
                        seed,
                        &log,
                        &format!("our engine rejected a query the oracle accepted: {error}\n"),
                    ),
                    Ok(results) => {
                        let ours = render_results(&results);
                        if !equivalent(&oracle_output, &ours, ordered) {
                            fail(
                                seed,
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
        skipped <= STATEMENTS / 4,
        "seed {seed:#x}: {skipped} of {STATEMENTS} statements were rejected by the oracle"
    );
    assert!(
        queries >= 10,
        "seed {seed:#x}: only {queries} queries were compared"
    );
    compare_final(seed, &log, &oracle_db, &ours_db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn differential_fuzz() {
    if !Path::new(SQLITE3).exists() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for &seed in SEEDS {
        run_seed(seed);
    }
}
