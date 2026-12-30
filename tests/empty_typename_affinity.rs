//! Differential test: an explicitly empty declared type name has NUMERIC
//! affinity in SQLite (rule 5: "otherwise NUMERIC"), not BLOB affinity.
//! "No type specified" (None) is different from a type name that is the
//! empty string.

use std::{path::Path, process::Command};

use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_query(sql: &str) -> Vec<String> {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8");
    stdout.lines().map(std::borrow::ToOwned::to_owned).collect()
}

fn our_query(name: &str, sql: &str) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-empty-typename-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    let init = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE IF NOT EXISTS _init(x); DROP TABLE IF EXISTS _init;")
        .output()
        .expect("failed to init db with reference sqlite3");
    assert!(
        init.status.success(),
        "sqlite3 init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let mut pager = Pager::open_rw(&db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql).expect("query failed");
    let mut rows = Vec::new();
    for result in results {
        for row in result.rows {
            rows.push(
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
    }
    rows
}

fn assert_matches_oracle(name: &str, sql: &str) {
    assert!(oracle_available(), "reference sqlite3 not found");
    let oracle = sqlite3_query(sql);
    let ours = our_query(name, sql);
    assert_eq!(oracle, ours, "mismatch for case {name}\nsql: {sql}");
}

#[test]
fn empty_quoted_type_name_is_numeric_affinity() {
    // A quoted empty string is a type name that was specified, but it is not
    // INT/CHAR/CLOB/TEXT/BLOB/REAL/FLOA/DOUB and it is not "no type".
    // SQLite falls through to rule 5: NUMERIC affinity.
    assert_matches_oracle(
        "empty_dq",
        "CREATE TABLE t(a \"\"); \
         INSERT INTO t VALUES('5'); \
         INSERT INTO t VALUES('5.0'); \
         INSERT INTO t VALUES('hello'); \
         INSERT INTO t VALUES(5.0); \
         INSERT INTO t VALUES(x'41'); \
         SELECT typeof(a), a FROM t ORDER BY rowid;",
    );
}

#[test]
fn empty_quoted_type_name_single_quote() {
    assert_matches_oracle(
        "empty_sq",
        "CREATE TABLE t(a ''); \
         INSERT INTO t VALUES('5'); \
         INSERT INTO t VALUES(3.0); \
         SELECT typeof(a), a FROM t ORDER BY rowid;",
    );
}

#[test]
fn whitespace_only_type_name_is_numeric_affinity() {
    // A whitespace-only declared type is still an explicitly given type name,
    // not "no type specified"; SQLite gives it NUMERIC affinity.
    assert_matches_oracle(
        "ws_type",
        "CREATE TABLE t(a \"   \"); \
         INSERT INTO t VALUES('5'); \
         INSERT INTO t VALUES(5.0); \
         SELECT typeof(a), a FROM t ORDER BY rowid;",
    );
}

#[test]
fn no_type_name_is_blob_affinity() {
    // Contrast: when no type is specified at all, affinity is BLOB.
    assert_matches_oracle(
        "no_type",
        "CREATE TABLE t(a); \
         INSERT INTO t VALUES('5'); \
         INSERT INTO t VALUES('5.0'); \
         INSERT INTO t VALUES(5.0); \
         SELECT typeof(a), a FROM t ORDER BY rowid;",
    );
}
