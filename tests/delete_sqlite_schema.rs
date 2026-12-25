//! DELETE must refuse to modify sqlite_schema / sqlite_master.

use std::{
    fs,
    path::PathBuf,
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    std::path::Path::new(SQLITE3).exists()
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-delete-schema-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn oracle_err(db: &PathBuf, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(!output.status.success(), "oracle unexpectedly succeeded for: {sql}");
    let err = String::from_utf8_lossy(&output.stderr).to_string();
    let line = err.lines().next().unwrap_or("").trim();
    if let Some((_, msg)) = line.rsplit_once(": ") {
        if line.starts_with("Parse error") || line.starts_with("Runtime error") {
            return msg.to_string();
        }
    }
    if let Some(msg) = line.strip_prefix("Error: ") {
        return msg.to_string();
    }
    line.to_string()
}

#[test]
fn delete_sqlite_schema_is_rejected_like_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("main");
    let _ = fs::remove_file(&db);
    let init = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x);")
        .output()
        .expect("failed to init db with oracle");
    assert!(init.status.success(), "oracle init failed: {}", String::from_utf8_lossy(&init.stderr));

    let cases = [
        "DELETE FROM sqlite_schema;",
        "DELETE FROM sqlite_master;",
        "DELETE FROM main.sqlite_schema;",
        "DELETE FROM main.sqlite_master;",
        "DELETE FROM sqlite_temp_master;",
        "DELETE FROM sqlite_temp_schema;",
    ];

    let mut oracle_results = Vec::new();
    for sql in cases {
        oracle_results.push((sql, oracle_err(&db, sql)));
    }

    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(&mut pager, "SELECT count(*) FROM t").unwrap();
    for (sql, oracle) in oracle_results {
        let ours = executor::execute(&mut pager, sql).unwrap_err().to_string();
        assert_eq!(ours, oracle, "delete error mismatch for: {sql}");
    }
}
