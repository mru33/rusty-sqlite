//! Differential test: REGEXP must decode BLOB bytes using SQLite's UTF-8
//! rules (including overlong-sequence replacement as a single U+FFFD), not
//! Rust's UTF-8 lossy conversion.

use std::{path::Path, process::Command};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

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
        "rusty-sqlite-regexp-utf8-{}-{name}",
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
    let result = executor::execute(&mut pager, sql).expect("query failed");
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn assert_matches_oracle(name: &str, sql: &str) {
    assert!(oracle_available(), "reference sqlite3 not found");
    let oracle = sqlite3_query(sql);
    let ours = our_query(name, sql);
    assert_eq!(ours, oracle, "mismatch for {name}: {sql}");
}

#[test]
fn regexp_overlong_utf8_blob_matches_oracle() {
    // 0xC1 0xBF is an overlong encoding: SQLite's decoder consumes both bytes
    // and yields a single U+FFFD replacement, so the blob is one "character".
    assert_matches_oracle("overlong-dot", "SELECT X'C1BF' REGEXP '^.$';");
    assert_matches_oracle("overlong-two-dots", "SELECT X'C1BF' REGEXP '^..$';");
}

#[test]
fn regexp_invalid_utf8_blob_matches_oracle() {
    // Lone continuation bytes / invalid leads should follow SQLite's decoder.
    assert_matches_oracle("lone-continuation", "SELECT X'80' REGEXP '^.$';");
    assert_matches_oracle("invalid-lead-and-ascii", "SELECT X'41FF42' REGEXP '^A.B$';");
    assert_matches_oracle("truncated-two-byte", "SELECT X'C241' REGEXP '^.A$';");
}
