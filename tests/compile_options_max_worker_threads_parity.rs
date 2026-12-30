//! Differential parity: `MAX_WORKER_THREADS` compile option must match oracle.

use std::process::Command;

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn run_ours(sql: &str) -> String {
    let mut pager = Pager::open_memory().expect("open memory db");
    let rows = executor::execute(&mut pager, sql).expect("execute").rows;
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
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn max_worker_threads_compile_option_matches_oracle() {
    let sql = "SELECT * FROM pragma_compile_options WHERE compile_options LIKE 'MAX_WORKER_THREADS=%';";
    let oracle = run_oracle(sql);
    let ours = run_ours(sql);
    assert_eq!(oracle, "MAX_WORKER_THREADS=8");
    assert_eq!(ours, oracle, "MAX_WORKER_THREADS parity mismatch vs oracle");
}
