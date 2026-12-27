//! Differential parity: ALTER TABLE RENAME must quote keyword identifiers.

use std::process::Command;

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn run_oracle(sql: &str) -> String {
    let output = Command::new("./no rust/sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("run oracle sqlite3");
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn rename_column_to_keyword_is_quoted_like_oracle() {
    let sql = r#"
CREATE TABLE t(a, b);
ALTER TABLE t RENAME a TO "select";
SELECT sql FROM sqlite_master WHERE type='table' AND name='t';
"#;
    let oracle = run_oracle(sql);

    let mut pager = Pager::open_memory().expect("open memory db");
    executor::execute(&mut pager, "CREATE TABLE t(a, b);").expect("create");
    executor::execute(&mut pager, r#"ALTER TABLE t RENAME a TO "select";"#)
        .expect("alter");
    let rows = executor::execute(
        &mut pager,
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='t';",
    )
    .expect("select")
    .rows;
    let ours = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| v.to_cli_string())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_eq!(oracle, r#"CREATE TABLE t("select", b)"#);
    assert_eq!(
        ours, oracle,
        "keyword identifier quoting mismatch vs oracle"
    );
}
