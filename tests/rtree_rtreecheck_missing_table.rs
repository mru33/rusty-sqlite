//! Differential parity: `rtreecheck()` on a missing table.

use std::{path::Path, process::Command};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn oracle_error_message(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find(|line| {
            line.starts_with("Error") || line.starts_with("Parse error") || line.contains("error")
        })
        .unwrap_or(stderr)
        .trim();
    line.find(": ").map_or_else(
        || line.to_owned(),
        |colon| line[colon + 2..].trim().to_owned(),
    )
}

#[test]
fn rtreecheck_missing_table_matches_oracle_error() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} is not available");
        return;
    }

    let ours = {
        let mut pager = Pager::open_memory().expect("open in-memory database");
        executor::execute(&mut pager, "SELECT rtreecheck('nosuch')")
            .expect_err("missing table should error")
            .to_string()
    };

    let reference = oracle_error_message(&oracle(Path::new(":memory:"), "SELECT rtreecheck('nosuch');")
        .expect_err("oracle should error"));

    assert_eq!(ours, reference);
}
