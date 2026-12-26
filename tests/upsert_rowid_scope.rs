//! Rowid alias names inside DO UPDATE expressions, differential against the
//! reference SQLite CLI.
//!
//! The `excluded` row of a DO UPDATE is reachable only through its
//! `excluded` qualifier; an unqualified rowid alias name (`rowid`,
//! `_rowid_`, `oid`) names the existing (conflicting) row.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

/// Runs SQL through the reference CLI, returning stdout even when a
/// statement fails (the CLI keeps going, like an interactive session).
fn sqlite3_stdin(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-upsert-rowid-scope-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs every statement, stopping at the first error like `execute_all`.
fn ours_script(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql).expect("script failed");
    render(&results)
}

fn assert_script(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let expected = sqlite3_stdin(&dir.join("ref.db"), sql);
    let actual = ours_script(&dir.join("ours.db"), sql);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "upsert rowid scope script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

// R1: a rowid alias name in a DO UPDATE SET expression resolves to the
// existing (conflicting) row's rowid, not to the excluded row's.
#[test]
fn do_update_set_b_rowid_alias() {
    assert_script(
        "do_update_set_b_rowid_alias",
        "CREATE TABLE t(a, b, UNIQUE(a));\
         INSERT INTO t(a,b) VALUES(1, 5);\
         INSERT INTO t(a,b) VALUES(1, 2) ON CONFLICT(a) DO UPDATE SET b=rowid;\
         SELECT * FROM t;\
         CREATE TABLE u(a, b, UNIQUE(a));\
         INSERT INTO u(a,b) VALUES(1, 5);\
         INSERT INTO u(a,b) VALUES(1, 2) ON CONFLICT(a) DO UPDATE SET b=_rowid_;\
         SELECT * FROM u;\
         CREATE TABLE v(a, b, UNIQUE(a));\
         INSERT INTO v(a,b) VALUES(1, 5);\
         INSERT INTO v(a,b) VALUES(1, 2) ON CONFLICT(a) DO UPDATE SET b=oid;\
         SELECT * FROM v;",
    );
}

// R2: a rowid alias name in the DO UPDATE WHERE clause compares against the
// existing row's rowid.
#[test]
fn do_update_where_rowid_alias() {
    assert_script(
        "do_update_where_rowid_alias",
        "CREATE TABLE t(a, b, UNIQUE(a));\
         INSERT INTO t(a,b) VALUES(1, 5);\
         INSERT INTO t(a,b) VALUES(1, 2) ON CONFLICT(a) DO UPDATE SET b=9 WHERE rowid=1;\
         SELECT * FROM t;\
         CREATE TABLE u(a, b, UNIQUE(a));\
         INSERT INTO u(a,b) VALUES(1, 5);\
         INSERT INTO u(a,b) VALUES(1, 2) ON CONFLICT(a) DO UPDATE SET b=9 WHERE rowid=99;\
         SELECT * FROM u;",
    );
}

// R3: the excluded row is still reachable through its `excluded.rowid`
// qualifier; only the unqualified rowid alias names the existing row.
#[test]
fn excluded_rowid_qualified() {
    assert_script(
        "excluded_rowid_qualified",
        "CREATE TABLE t(a, b, UNIQUE(a));\
         INSERT INTO t(a,b) VALUES(1, 5);\
         INSERT INTO t(a,b) VALUES(1, 2) ON CONFLICT(a) DO UPDATE SET b=excluded.rowid;\
         SELECT * FROM t;",
    );
}
