//! Differential test: `json_valid(X, Y)` flag semantics must match oracle.
//!
//! Oracle: `./no rust/sqlite3` (SQLite 3.55.0)

use std::process::Command;

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn scalar(pager: &mut Pager, sql: &str) -> Value {
    let result = executor::execute(pager, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result
        .rows
        .into_iter()
        .next()
        .and_then(|mut row| row.pop())
        .unwrap_or(Value::Null)
}

fn oracle_scalar(sql: &str) -> String {
    let out = Command::new("./no rust/sqlite3")
        .args([":memory:", sql])
        .output()
        .unwrap_or_else(|e| panic!("run oracle: {e}"));
    assert!(
        out.status.success(),
        "oracle failed: {}\n{}",
        sql,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn assert_matches_oracle(pager: &mut Pager, sql: &str) {
    let ours = scalar(pager, sql).to_cli_string();
    let oracle = oracle_scalar(sql);
    assert_eq!(ours, oracle, "mismatch for: {sql}");
}

#[test]
fn json_valid_flags_distinguish_text_and_jsonb() {
    let mut pager = memory();

    // flag 1/2: JSON text validation
    assert_matches_oracle(&mut pager, "SELECT json_valid('{\"a\":1}', 1);");
    assert_matches_oracle(&mut pager, "SELECT json_valid('{\"a\":1}', 2);");
    assert_matches_oracle(&mut pager, "SELECT json_valid('{\"a\":1}', 4);");
    assert_matches_oracle(&mut pager, "SELECT json_valid('{\"a\":1}', 8);");

    // flag 4/8: JSONB blob validation
    assert_matches_oracle(&mut pager, "SELECT json_valid(jsonb('{\"a\":1}'), 1);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(jsonb('{\"a\":1}'), 2);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(jsonb('{\"a\":1}'), 4);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(jsonb('{\"a\":1}'), 8);");

    // combined flags
    assert_matches_oracle(&mut pager, "SELECT json_valid('{\"a\":1}', 6);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(jsonb('{\"a\":1}'), 5);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(jsonb('{\"a\":1}'), 9);");
    assert_matches_oracle(&mut pager, "SELECT json_valid('1', 5);");

    // invalid JSONB / invalid text
    assert_matches_oracle(&mut pager, "SELECT json_valid(X'', 4);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(X'', 8);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(X'00', 4);");
    assert_matches_oracle(&mut pager, "SELECT json_valid('not json', 1);");
    assert_matches_oracle(&mut pager, "SELECT json_valid('not json', 4);");

    // blob containing JSON text is valid as text, not as JSONB
    assert_matches_oracle(&mut pager, "SELECT json_valid(CAST('{\"a\":1}' AS BLOB), 1);");
    assert_matches_oracle(&mut pager, "SELECT json_valid(CAST('{\"a\":1}' AS BLOB), 4);");

    // NULL propagates
    assert_matches_oracle(&mut pager, "SELECT json_valid(NULL, 1);");
}
