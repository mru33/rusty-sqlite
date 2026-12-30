//! Differential parity: the oracle build does not report a `RUSTY_SQLITE` marker.

use std::process::Command;

use rusty_sqlite::{
    exec::executor,
    storage::pager::Pager,
};

fn run_ours(sql: &str) -> String {
    let mut pager = Pager::open_memory().expect("open memory db");
    let rows = executor::execute(&mut pager, sql)
        .expect("execute")
        .rows;
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| v.to_cli_string())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn run_oracle(sql: &str) -> String {
    let output = Command::new("./no rust/sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("run oracle sqlite3");
    assert!(output.status.success(), "oracle failed: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn rusty_sqlite_marker_not_reported_like_oracle() {
    let sql = "SELECT sqlite_compileoption_used('RUSTY_SQLITE');";
    let oracle = run_oracle(sql);
    let ours = run_ours(sql);
    assert_eq!(oracle, "0");
    assert_eq!(ours, oracle, "RUSTY_SQLITE marker parity mismatch vs oracle");
}
