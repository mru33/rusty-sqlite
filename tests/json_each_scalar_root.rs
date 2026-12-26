//! Differential test: `json_each` must visit a scalar root, matching oracle.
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

fn ours(sql: &str) -> String {
    let mut pager = memory();
    let result = executor::execute(&mut pager, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    render(&result.rows)
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle(sql: &str) -> String {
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
        .trim_end_matches('\n')
        .to_owned()
}

fn assert_matches_oracle(sql: &str) {
    let ours = ours(sql);
    let oracle = oracle(sql);
    assert_eq!(ours, oracle, "mismatch for: {sql}");
}

#[test]
fn json_each_scalar_root_matches_oracle() {
    // A bare scalar is the only row json_each visits.
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path FROM json_each('1');",
    );
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path FROM json_each('\"hello\"');",
    );
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path FROM json_each('null');",
    );
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path FROM json_each('true');",
    );
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path FROM json_each('3.14');",
    );
}

#[test]
fn json_each_scalar_selected_by_path_matches_oracle() {
    // When the root path selects a scalar, json_each returns that scalar row.
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path \
         FROM json_each('{\"a\":1}', '$.a');",
    );
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path \
         FROM json_each('{\"a\":[10,20]}', '$.a[1]');",
    );
    assert_matches_oracle(
        "SELECT key, value, type, atom, id, parent, fullkey, path \
         FROM json_each('{\"a\":{\"b\":\"x\"}}', '$.a.b');",
    );
}
