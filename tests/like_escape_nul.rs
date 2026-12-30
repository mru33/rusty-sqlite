//! Differential test: LIKE ESCAPE must use the C-string view of the escape
//! argument (truncate at the first NUL), matching sqlite3.

use std::{path::Path, process::Command};

use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_query(sql: &str) -> Result<Vec<String>, String> {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    let stdout = String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("sqlite3 stderr is not UTF-8");
    if output.status.success() {
        Ok(stdout.lines().map(std::borrow::ToOwned::to_owned).collect())
    } else {
        Err(stderr)
    }
}

fn our_query(name: &str, sql: &str) -> Result<Vec<String>, String> {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-like-esc-nul-{}-{name}",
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
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()),
        Err(e) => Err(e.to_string()),
    }
}

fn assert_matches_oracle(name: &str, sql: &str) {
    assert!(oracle_available(), "reference sqlite3 not found");
    let oracle = sqlite3_query(sql);
    let ours = our_query(name, sql);
    match (&oracle, &ours) {
        (Ok(o), Ok(u)) => assert_eq!(o, u, "mismatch for {name}: {sql}"),
        (Err(_), Err(_)) => {} // both errored: parity on error-vs-error
        _ => panic!("oracle/ours error mismatch for {name}: {sql}\noracle={oracle:?}\nours={ours:?}"),
    }
}

#[test]
fn like_escape_nul_char_is_error() {
    // char(0) has C-string length 0, so it is not a valid single-char escape.
    assert_matches_oracle("nul_char", "SELECT 'a' LIKE 'a' ESCAPE char(0);");
}

#[test]
fn like_escape_nul_blob_is_error() {
    assert_matches_oracle("nul_blob", "SELECT 'a' LIKE 'a' ESCAPE x'00';");
}

#[test]
fn like_escape_char_then_nul_uses_char() {
    // C-string view of 'X' || char(0) is 'X'.
    assert_matches_oracle(
        "char_then_nul",
        "SELECT 'a%b' LIKE 'aX%b' ESCAPE (char(88) || char(0));",
    );
}

#[test]
fn like_escape_nul_then_char_is_error() {
    // C-string view of char(0) || 'X' is empty.
    assert_matches_oracle(
        "nul_then_char",
        "SELECT 'a' LIKE 'a' ESCAPE (char(0) || char(88));",
    );
}

#[test]
fn like_function_escape_nul_is_error() {
    assert_matches_oracle(
        "fn_nul",
        "SELECT like('aX%b', 'a%b', char(0));",
    );
}

#[test]
fn like_function_escape_char_then_nul_uses_char() {
    assert_matches_oracle(
        "fn_char_then_nul",
        "SELECT like('aX%b', 'a%b', char(88) || char(0));",
    );
}
