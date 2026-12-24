//! `sqlite_stmt` virtual table: schema, module registration and the active
//! statement registry.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn values(pager: &mut Pager, sql: &str) -> Vec<Value> {
    run(pager, sql)
        .rows
        .into_iter()
        .map(|row| row.into_iter().next().unwrap_or(Value::Null))
        .collect()
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn run_program(program: &str, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, sql: &str) -> (bool, String, String) {
    run_program(
        env!("CARGO_BIN_EXE_rusty-sqlite"),
        &[&db.to_string_lossy(), sql],
    )
}

fn run_oracle(db: &Path, sql: &str) -> (bool, String, String) {
    run_program("no rust/sqlite3", &[&db.to_string_lossy(), sql])
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-stmt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

#[test]
fn sqlite_stmt_is_registered_and_eponymous_only() {
    let mut pager = memory();
    let names = values(&mut pager, "PRAGMA module_list");
    assert!(names.contains(&text("sqlite_stmt")));
    let error = executor::execute(&mut pager, "CREATE VIRTUAL TABLE s USING sqlite_stmt")
        .expect_err("sqlite_stmt is eponymous-only");
    assert_eq!(error.to_string(), "no such module: sqlite_stmt");
}

#[test]
fn sqlite_stmt_reports_the_running_statement() {
    let mut pager = memory();
    let result = run(
        &mut pager,
        "SELECT sql, ncol, ro, busy, run FROM sqlite_stmt",
    );
    assert_eq!(result.columns, ["sql", "ncol", "ro", "busy", "run"]);
    assert_eq!(
        result.rows,
        vec![vec![
            text("SELECT sql, ncol, ro, busy, run FROM sqlite_stmt"),
            Value::Integer(5),
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(1),
        ]]
    );
    assert_eq!(
        values(&mut pager, "SELECT count(*) FROM sqlite_stmt"),
        vec![Value::Integer(1)]
    );
}

#[test]
fn sqlite_stmt_schema_matches_oracle() {
    let db = temp_db("schema");
    for query in [
        "PRAGMA table_info(sqlite_stmt);",
        "PRAGMA table_xinfo(sqlite_stmt);",
    ] {
        let (ours_ok, ours_out, ours_err) = run_cli(&db, query);
        let (oracle_ok, oracle_out, oracle_err) = run_oracle(&db, query);
        assert!(ours_ok, "{query}: {ours_err}");
        assert!(oracle_ok, "{query}: {oracle_err}");
        assert_eq!(ours_out, oracle_out, "{query}");
    }
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn sqlite_stmt_query_matches_oracle() {
    for query in [
        "SELECT sql, ncol, ro, busy, run FROM sqlite_stmt;",
        "SELECT typeof(sql), typeof(ncol), typeof(ro), typeof(busy), typeof(run) \
         FROM sqlite_stmt;",
        "SELECT sql FROM sqlite_stmt WHERE busy = 1;",
    ] {
        let db = Path::new(":memory:");
        let (ours_ok, ours_out, ours_err) = run_cli(db, query);
        let (oracle_ok, oracle_out, oracle_err) = run_oracle(db, query);
        assert!(ours_ok, "{query}: {ours_err}");
        assert!(oracle_ok, "{query}: {oracle_err}");
        assert_eq!(ours_out, oracle_out, "{query}");
    }
}
