//! Database header payload fractions must be 64/32/32, like the reference engine.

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

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-header-payload-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn oracle_error(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(!output.status.success(), "oracle unexpectedly succeeded");
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn header_rejects_invalid_payload_fractions() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("fractions");
    let base = dir.join("base.db");
    sqlite3(&base, "CREATE TABLE t(x); INSERT INTO t VALUES(1);");

    // (offset, bad_value, label)
    for (offset, bad, label) in [(21usize, 63u8, "max"), (22, 31, "min"), (23, 31, "leaf")] {
        let mut bytes = fs::read(&base).unwrap();
        bytes[offset] = bad;
        let bad_db = dir.join(format!("{label}.db"));
        fs::write(&bad_db, &bytes).unwrap();

        let oracle = oracle_error(&bad_db, "SELECT * FROM sqlite_schema;");
        assert!(
            oracle.contains("file is not a database"),
            "{label}: oracle should reject bad payload fraction: {oracle}"
        );

        let err = match Pager::open(&bad_db) {
            Ok(mut pager) => executor::execute(&mut pager, "SELECT * FROM sqlite_schema;")
                .expect_err("our engine should reject bad payload fraction"),
            Err(err) => err,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("not a database")
                || msg.contains("malformed")
                || msg.contains("invalid payload fractions"),
            "{label}: our engine should reject bad payload fraction: {msg}"
        );
    }
}
