//! Differential test: plain VACUUM on an in-memory database.

use std::{path::Path, process::Command};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_memory(sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("sqlite3 output is not UTF-8")
        .trim()
        .to_owned()
}

fn rows_to_text(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn plain_vacuum_on_memory_db_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} not found");
        return;
    }

    let sql = "\
CREATE TABLE t(a TEXT);
INSERT INTO t VALUES('x');
INSERT INTO t VALUES('y');
INSERT INTO t VALUES('z');
DELETE FROM t WHERE rowid=2;
VACUUM;
SELECT rowid, a FROM t;
";
    let oracle = sqlite3_memory(sql);

    let mut pager = Pager::open_memory().expect("open_memory");
    executor::execute_all(
        &mut pager,
        "CREATE TABLE t(a TEXT);\
         INSERT INTO t VALUES('x');\
         INSERT INTO t VALUES('y');\
         INSERT INTO t VALUES('z');\
         DELETE FROM t WHERE rowid=2;\
         VACUUM;",
    )
    .expect("execute vacuum on memory db");
    let result = executor::execute(&mut pager, "SELECT rowid, a FROM t;").expect("select");
    let ours = rows_to_text(&result.rows);

    assert_eq!(ours, oracle, "plain VACUUM on :memory: must match oracle");
}

#[test]
fn plain_vacuum_on_memory_db_preserves_schema_and_data() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} not found");
        return;
    }

    let sql = "\
CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
CREATE INDEX t_v ON t(v);
INSERT INTO t VALUES(10,'b');
INSERT INTO t VALUES(20,'a');
VACUUM;
SELECT id, v FROM t ORDER BY id;
SELECT name FROM sqlite_schema WHERE type='index' ORDER BY name;
PRAGMA integrity_check;
";
    let oracle = sqlite3_memory(sql);

    let mut pager = Pager::open_memory().expect("open_memory");
    executor::execute_all(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\
         CREATE INDEX t_v ON t(v);\
         INSERT INTO t VALUES(10,'b');\
         INSERT INTO t VALUES(20,'a');\
         VACUUM;",
    )
    .expect("execute vacuum on memory db");

    let rows = executor::execute(&mut pager, "SELECT id, v FROM t ORDER BY id;")
        .expect("select rows")
        .rows;
    let index = executor::execute(
        &mut pager,
        "SELECT name FROM sqlite_schema WHERE type='index' ORDER BY name;",
    )
    .expect("select index")
    .rows;
    let integrity = executor::execute(&mut pager, "PRAGMA integrity_check;")
        .expect("integrity")
        .rows;

    let ours = [rows_to_text(&rows), rows_to_text(&index), rows_to_text(&integrity)]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    assert_eq!(ours, oracle, "VACUUM on :memory: must preserve schema/data");
}
