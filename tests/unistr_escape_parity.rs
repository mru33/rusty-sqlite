//! Differential test: `unistr()` must accept \UXXXXXXXX (8-digit) escapes like
//! SQLite, not reject them as invalid Unicode escapes.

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
        "rusty-sqlite-unistr-esc-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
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
fn unistr_uppercase_u_eight_digit_escape() {
    // SQLite accepts \UXXXXXXXX (8 hex digits) in unistr().
    assert_matches_oracle(
        "basic",
        "SELECT unistr('\\U00000041'), unistr('\\U00000062'), unistr('\\U0001F600');",
    );
}

#[test]
fn unistr_mixed_escape_forms() {
    // \u (4), \U (8), \+ (6), and \\ should all work.
    assert_matches_oracle(
        "mixed",
        "SELECT unistr('\\U00000048\\u0065\\+00006C\\u006C\\U0000006F \\U0001F30D');",
    );
}
