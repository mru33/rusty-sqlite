//! `bytecode()` table-valued function: schema, opcode-shaped plan rows and
//! argument errors.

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
    let db_text = db.to_string_lossy().into_owned();
    run_program(env!("CARGO_BIN_EXE_rusty-sqlite"), &[&db_text, sql])
}

fn run_oracle(db: &Path, sql: &str) -> (bool, String, String) {
    let db_text = db.to_string_lossy().into_owned();
    run_program("no rust/sqlite3", &[&db_text, sql])
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-bytecode-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

#[test]
fn bytecode_is_registered_and_eponymous_only() {
    let mut pager = memory();
    let names = values(&mut pager, "PRAGMA module_list");
    assert!(names.contains(&text("bytecode")));
    let error = executor::execute(&mut pager, "CREATE VIRTUAL TABLE b USING bytecode")
        .expect_err("bytecode is eponymous-only");
    assert_eq!(error.to_string(), "no such module: bytecode");
}

#[test]
fn bytecode_describes_a_constant_select() {
    let mut pager = memory();
    let result = run(
        &mut pager,
        "SELECT addr, opcode, p1, p2, p3, p4, p5, comment, subprog, nexec, ncycle \
         FROM bytecode('SELECT 1')",
    );
    assert_eq!(
        result.columns,
        [
            "addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment", "subprog", "nexec", "ncycle"
        ]
    );
    assert_eq!(
        result.rows,
        vec![
            vec![
                Value::Integer(0),
                text("Init"),
                Value::Integer(0),
                Value::Integer(4),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
                text("Start at 4"),
                Value::Null,
                Value::Integer(0),
                Value::Integer(0),
            ],
            vec![
                Value::Integer(1),
                text("Integer"),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
                text("r[1]=1"),
                Value::Null,
                Value::Integer(0),
                Value::Integer(0),
            ],
            vec![
                Value::Integer(2),
                text("ResultRow"),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
                text("output=r[1]"),
                Value::Null,
                Value::Integer(0),
                Value::Integer(0),
            ],
            vec![
                Value::Integer(3),
                text("Halt"),
                Value::Integer(0),
                Value::Integer(0),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
                Value::Null,
                Value::Null,
                Value::Integer(0),
                Value::Integer(0),
            ],
            vec![
                Value::Integer(4),
                text("Goto"),
                Value::Integer(0),
                Value::Integer(1),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
                Value::Null,
                Value::Null,
                Value::Integer(0),
                Value::Integer(0),
            ],
        ]
    );
    // The hidden stmt column echoes the compiled SQL.
    let statements = values(&mut pager, "SELECT DISTINCT stmt FROM bytecode('SELECT 1')");
    assert_eq!(statements, vec![text("SELECT 1")]);
}

#[test]
fn bytecode_describes_a_table_scan() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a)");
    let result = run(
        &mut pager,
        "SELECT opcode, p4, comment FROM bytecode('SELECT a FROM t')",
    );
    let opcodes: Vec<String> = result
        .rows
        .iter()
        .filter_map(|row| match row.first() {
            Some(Value::Text(text)) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(opcodes.first().map(String::as_str), Some("Init"));
    assert!(opcodes.contains(&"OpenRead".to_owned()));
    assert_eq!(opcodes.last().map(String::as_str), Some("Halt"));
    assert!(
        result
            .rows
            .iter()
            .any(|row| row.get(1) == Some(&text("t")) && row.get(2) == Some(&text("SCAN t")))
    );
    let stmts = values(
        &mut pager,
        "SELECT DISTINCT stmt FROM bytecode('SELECT a FROM t')",
    );
    assert_eq!(stmts, vec![text("SELECT a FROM t")]);
}

#[test]
fn bytecode_rejects_invalid_arguments() {
    let mut pager = memory();
    for sql in [
        "SELECT * FROM bytecode(NULL)",
        "SELECT * FROM bytecode(1)",
        "SELECT * FROM bytecode('')",
        "SELECT * FROM bytecode('SELECT FROM')",
    ] {
        let error = executor::execute(&mut pager, sql).expect_err(sql);
        assert_eq!(
            error.to_string(),
            "argument to bytecode() is not a valid SQL statement",
            "{sql}"
        );
    }
    let error =
        executor::execute(&mut pager, "SELECT * FROM bytecode").expect_err("stmt is required");
    assert_eq!(error.to_string(), "no query solution");
}

#[test]
fn bytecode_prepares_only_the_first_statement() {
    let mut pager = memory();
    let first = run(&mut pager, "SELECT opcode FROM bytecode('SELECT 1')").rows;
    let both = run(
        &mut pager,
        "SELECT opcode FROM bytecode('SELECT 1; SELECT 2')",
    )
    .rows;
    assert_eq!(first, both);
}

#[test]
fn bytecode_schema_matches_oracle() {
    let db = temp_db("schema");
    for query in [
        "PRAGMA table_info(bytecode);",
        "PRAGMA table_xinfo(bytecode);",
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
fn bytecode_query_matches_oracle_for_constant_select() {
    for query in [
        "SELECT * FROM bytecode('SELECT 1');",
        "SELECT * FROM bytecode('SELECT 1, 2');",
        "SELECT * FROM bytecode('SELECT NULL');",
        "SELECT * FROM bytecode('SELECT ''abc''');",
    ] {
        let db = Path::new(":memory:");
        let (ours_ok, ours_out, ours_err) = run_cli(db, query);
        let (oracle_ok, oracle_out, oracle_err) = run_oracle(db, query);
        assert!(ours_ok, "{query}: {ours_err}");
        assert!(oracle_ok, "{query}: {oracle_err}");
        assert_eq!(ours_out, oracle_out, "{query}");
    }
}

#[test]
fn bytecode_error_messages_match_oracle() {
    let db = Path::new(":memory:");
    for query in [
        "SELECT * FROM bytecode('SELECT FROM');",
        "SELECT * FROM bytecode(NULL);",
    ] {
        let (ours_ok, _, ours_err) = run_cli(db, query);
        let (oracle_ok, _, oracle_err) = run_oracle(db, query);
        assert!(!ours_ok);
        assert!(!oracle_ok);
        assert!(ours_err.contains("argument to bytecode() is not a valid SQL statement"));
        assert!(oracle_err.contains("argument to bytecode() is not a valid SQL statement"));
        assert_eq!(
            ours_err.trim().rsplit(": ").next().unwrap_or_default(),
            oracle_err.trim().rsplit(": ").next().unwrap_or_default(),
            "{query}"
        );
    }
}
