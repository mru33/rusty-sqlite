//! Differential test: CREATE TABLE DEFAULT expressions must be constant.
//!
//! SQLite rejects subqueries and parameters in column defaults.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-default-const-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn cleanup(db: &Path) {
    let _ = fs::remove_file(db);
    let _ = fs::remove_file(format!("{}-journal", db.display()));
    let _ = fs::remove_file(format!("{}-wal", db.display()));
    let _ = fs::remove_file(format!("{}-shm", db.display()));
}

fn oracle_err(sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(!output.status.success(), "oracle unexpectedly succeeded for: {sql}");
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

fn our_err(sql: &str) -> String {
    let db = temp_db("case");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).expect("open db");
    let err = executor::execute(&mut pager, sql).expect_err("expected error");
    cleanup(&db);
    err.to_string()
}

fn our_ok(sql: &str) {
    let db = temp_db("ok");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).expect("open db");
    executor::execute(&mut pager, sql).unwrap_or_else(|e| panic!("unexpected error: {e}"));
    cleanup(&db);
}

#[test]
fn create_table_default_rejects_subqueries() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let cases = [
        "CREATE TABLE t(a DEFAULT ((SELECT 1)));",
        "CREATE TABLE t(a DEFAULT (1 IN (SELECT 1)));",
        "CREATE TABLE t(a DEFAULT (EXISTS(SELECT 1)));",
    ];

    for sql in cases {
        let oracle = oracle_err(sql);
        let ours = our_err(sql);
        assert!(
            oracle.contains("default value of column [a] is not constant"),
            "oracle mismatch for {sql}: {oracle}"
        );
        assert!(
            ours.contains("default value of column [a] is not constant"),
            "our mismatch for {sql}: {ours}"
        );
    }
}

#[test]
fn create_table_default_allows_constant_expressions() {
    // These are accepted by SQLite (functions are allowed in defaults).
    our_ok("CREATE TABLE t1(a DEFAULT (abs(-5)));");
    our_ok("CREATE TABLE t2(a DEFAULT (1 + 2 * 3));");
    our_ok("CREATE TABLE t3(a DEFAULT 'hello');");
    our_ok("CREATE TABLE t4(a DEFAULT NULL);");
    our_ok("CREATE TABLE t5(a DEFAULT (CURRENT_TIMESTAMP));");
}
