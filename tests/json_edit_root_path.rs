//! Differential test: a bare `$` path in the `json_set`/`json_insert`/
//! `json_replace` and `json_remove` families, plus their JSONB
//! equivalents.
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
fn set_replace_with_bare_root_path() {
    let mut pager = memory();
    assert_matches_oracle(&mut pager, "SELECT json_set('{\"a\":1}','$',5)");
    assert_matches_oracle(&mut pager, "SELECT json_set('{\"a\":1}','$',NULL)");
    assert_matches_oracle(&mut pager, "SELECT json_set('{\"a\":1}','$','{\"x\":2}')");
    assert_matches_oracle(
        &mut pager,
        "SELECT json_replace('{\"a\":1}','$','{\"x\":2}')",
    );
    assert_matches_oracle(&mut pager, "SELECT json_set('[1,2]','$',5)");
}

#[test]
fn insert_with_bare_root_path_is_a_no_op() {
    let mut pager = memory();
    assert_matches_oracle(&mut pager, "SELECT json_insert('{\"a\":1}','$',5)");
    assert_matches_oracle(&mut pager, "SELECT json_insert('{\"a\":1}','$',5,'$.b',1)");
}

#[test]
fn remove_with_bare_root_path_yields_null() {
    let mut pager = memory();
    assert_matches_oracle(&mut pager, "SELECT json_remove('{\"a\":1}','$')");
    assert_matches_oracle(&mut pager, "SELECT json_remove('{\"a\":1}','$','$.b')");
    assert_matches_oracle(&mut pager, "SELECT json_remove('{\"a\":1}','$.b','$')");
    // A bad path after the root is not validated: the root removal
    // short-circuits to NULL.
    assert_matches_oracle(&mut pager, "SELECT json_remove('{\"a\":1}','$','x')");
}

#[test]
fn later_paths_still_apply_after_a_root_edit() {
    let mut pager = memory();
    // After the root is replaced, the following path edits the new document.
    assert_matches_oracle(&mut pager, "SELECT json_set('{\"a\":1}','$',5,'$.b',1)");
    // An insert at the root leaves the document alone, so later paths
    // edit the original document.
    assert_matches_oracle(&mut pager, "SELECT json_insert('{\"a\":1}','$',5,'$.b',1)");
}

#[test]
fn jsonb_edit_and_remove_with_bare_root_path() {
    let mut pager = memory();
    assert_matches_oracle(
        &mut pager,
        "SELECT json(jsonb_set(jsonb('{\"a\":1}'),'$',5))",
    );
    assert_matches_oracle(
        &mut pager,
        "SELECT json(jsonb_replace(jsonb('{\"a\":1}'),'$','{\"x\":2}'))",
    );
    assert_matches_oracle(
        &mut pager,
        "SELECT json(jsonb_insert(jsonb('{\"a\":1}'),'$',5))",
    );
    assert_matches_oracle(
        &mut pager,
        "SELECT json(jsonb_remove(jsonb('{\"a\":1}'),'$'))",
    );
    assert_matches_oracle(
        &mut pager,
        "SELECT json(jsonb_remove(jsonb('{\"a\":1}'),'$','$.b'))",
    );
}
