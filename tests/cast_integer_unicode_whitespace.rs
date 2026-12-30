//! Differential test: CAST to INTEGER must only trim ASCII whitespace, not
//! Unicode whitespace (SQLite uses sqlite3Isspace).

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
        "rusty-sqlite-cast-int-ws-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    // Create a valid empty database file via the oracle.
    let init = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE IF NOT EXISTS _init(x); DROP TABLE IF EXISTS _init;")
        .output()
        .expect("failed to init db with reference sqlite3");
    assert!(init.status.success(), "sqlite3 init failed: {}", String::from_utf8_lossy(&init.stderr));
    let mut pager = Pager::open_rw(&db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn assert_matches_oracle(name: &str, sql: &str) {
    assert!(oracle_available(), "reference sqlite3 not found");
    let oracle = sqlite3_query(sql);
    let ours = our_query(name, sql);
    assert_eq!(ours, oracle, "mismatch for: {sql}");
}

#[test]
fn cast_integer_trims_only_ascii_whitespace() {
    // char(160) is U+00A0 NO-BREAK SPACE: Unicode whitespace, but NOT SQLite whitespace.
    // ASCII whitespace (space, tab) must still be trimmed.
    assert_matches_oracle(
        "nbsp",
        "SELECT CAST(char(160)||'123' AS INTEGER), CAST(char(9)||'42' AS INTEGER), CAST(' 7' AS INTEGER);",
    );
}

#[test]
fn cast_integer_unicode_whitespace_variants() {
    // U+2003 EM SPACE (char not directly available via char() in same way across builds?),
    // Use char(8195) which is U+2003 EM SPACE on SQLite's char() (unicode codepoint).
    // Also U+3000 ideographic space is 12288.
    assert_matches_oracle(
        "unicode-spaces",
        "SELECT CAST(char(8195)||'5' AS INTEGER), CAST(char(12288)||'9' AS INTEGER), CAST(char(160)||'-3' AS INTEGER);",
    );
}
