//! Differential test: trigger NEW/OLD unknown-column error text matches SQLite.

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

fn sqlite3_error(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-trigger-errtxt-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn core_message(stderr: &str) -> String {
    let first = stderr.lines().next().unwrap_or(stderr).trim();
    if let Some(pos) = first.find("no such column: ") {
        return first[pos..].trim().to_owned();
    }
    // Fallback: strip common CLI prefixes.
    for prefix in [
        "Parse error in 2nd command line argument: ",
        "Runtime error in 2nd command line argument: ",
    ] {
        if let Some(rest) = first.strip_prefix(prefix) {
            return rest.trim().to_owned();
        }
    }
    first.to_owned()
}

fn assert_trigger_error(name: &str, setup: &str, sql: &str) {
    let dir = temp_dir(name);
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    if !setup.is_empty() {
        executor::execute_all(&mut pager, setup).unwrap();
    }
    let err = executor::execute_all(&mut pager, sql).unwrap_err();
    let ours = err.to_string();
    drop(pager);

    if oracle_available() {
        let ref_db = dir.join("ref.db");
        if !setup.is_empty() {
            let mut ref_pager = Pager::open_or_create(&ref_db).unwrap();
            executor::execute_all(&mut ref_pager, setup).unwrap();
            drop(ref_pager);
        }
        let stderr = sqlite3_error(&ref_db, sql);
        let expected = core_message(&stderr);
        assert_eq!(
            ours, expected,
            "{name}: error text differs (oracle stderr was {stderr:?})"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn new_unknown_column_error_text() {
    assert_trigger_error(
        "new_missing",
        "CREATE TABLE t(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT new.y; END;",
        "INSERT INTO t VALUES(1);",
    );
}

#[test]
fn old_unknown_column_error_text() {
    assert_trigger_error(
        "old_missing",
        "CREATE TABLE t(x); CREATE TRIGGER tr AFTER DELETE ON t BEGIN SELECT old.y; END;",
        "INSERT INTO t VALUES(1); DELETE FROM t;",
    );
}
