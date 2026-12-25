//! Differential test: CHECK constraint failures report the failing
//! constraint (expression or name) like SQLite.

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
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-check-msg-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn oracle_error_text(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(!output.status.success(), "oracle unexpectedly succeeded: {sql}");
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn our_error_message(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(_) => panic!("expected an error from: {sql}"),
        Err(err) => err.to_string(),
    }
}

fn run_ours(db: &Path, sql: &str) {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    executor::execute(&mut pager, sql).unwrap();
}

fn setup(name: &str) -> PathBuf {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    db
}

fn cleanup(db: &Path) {
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn check_constraint_error_includes_expression() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("expr");
    run_ours(&db, "CREATE TABLE t(a INT CHECK(a > 0));");
    // oracle sees the same DB state
    let oracle = oracle_error_text(&db, "INSERT INTO t VALUES(-1);");
    let ours = our_error_message(&db, "INSERT INTO t VALUES(-1);");
    cleanup(&db);
    assert!(oracle.contains("CHECK constraint failed: a > 0"), "oracle: {oracle}");
    assert!(ours.contains("CHECK constraint failed: a > 0"), "ours: {ours}");
}

#[test]
fn check_constraint_error_includes_table_level_expression() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("table");
    run_ours(&db, "CREATE TABLE t(a INT, b INT, CHECK(a < b));");
    let oracle = oracle_error_text(&db, "INSERT INTO t VALUES(2,1);");
    let ours = our_error_message(&db, "INSERT INTO t VALUES(2,1);");
    cleanup(&db);
    assert!(oracle.contains("CHECK constraint failed: a < b"), "oracle: {oracle}");
    assert!(ours.contains("CHECK constraint failed: a < b"), "ours: {ours}");
}

#[test]
fn check_constraint_error_on_update_includes_expression() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("update");
    run_ours(&db, "CREATE TABLE t(a INT CHECK(a > 0));");
    run_ours(&db, "INSERT INTO t VALUES(1);");
    let oracle = oracle_error_text(&db, "UPDATE t SET a = -5;");
    let ours = our_error_message(&db, "UPDATE t SET a = -5;");
    cleanup(&db);
    assert!(oracle.contains("CHECK constraint failed: a > 0"), "oracle: {oracle}");
    assert!(ours.contains("CHECK constraint failed: a > 0"), "ours: {ours}");
}
