//! Differential test: `MAX_WORKER_THREADS` must be reported by
//! `sqlite_compileoption_used()`, matching the oracle build.

use std::{
    path::Path,
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_memory().expect("failed to open in-memory db");
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

#[test]
fn compileoption_max_worker_threads_used_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let sql = "SELECT sqlite_compileoption_used('MAX_WORKER_THREADS');";
    let expected = oracle(sql).unwrap();
    let actual = ours(sql).unwrap();
    assert_eq!(actual.trim_end(), expected.trim_end());
}
