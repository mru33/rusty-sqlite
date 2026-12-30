//! Differential test: `rtreenode()` must accept TEXT node blobs like oracle.
//!
//! SQLite's `rtreenode()` reads its second argument via `sqlite3_value_blob()`,
//! which coerces non-NULL values. A TEXT value containing valid node bytes
//! must be accepted (not treated as NULL). `rtreedepth()` stays strict and
//! rejects non-BLOB typed values.

use std::{path::Path, process::Command};

use rusty_sqlite::{exec::executor, storage::pager::Pager, storage::record::Value};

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
        Ok(String::from_utf8(output.stdout)
            .expect("sqlite3 output is not UTF-8")
            .trim_end_matches('\n')
            .to_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_memory().expect("open in-memory database");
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
fn rtreenode_accepts_text_blob_coercion() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    // Empty node (depth=1, count=0) passed as TEXT instead of BLOB.
    let cases = [
        "SELECT rtreenode(2, CAST(X'00010000' AS TEXT)) IS NULL;",
        "SELECT quote(rtreenode(2, CAST(X'00010000' AS TEXT)));",
        "SELECT typeof(rtreenode(2, CAST(X'00010000' AS TEXT)));",
        // 1-dim, 1 cell: rowid=1, coords 0.0/2.0 (bytes are UTF-8-safe).
        "SELECT rtreenode(1, CAST(X'0001000100000000000000010000000040000000' AS TEXT));",
    ];

    let mut failures = Vec::new();
    for sql in cases {
        let o = oracle(sql);
        let r = ours(sql);
        if o != r {
            failures.push(format!("SQL: {sql}\n  oracle: {o:?}\n  ours:   {r:?}"));
        }
    }

    // rtreedepth remains strict: TEXT is not accepted (both must error).
    let depth_sql = "SELECT rtreedepth(CAST(X'00010000' AS TEXT));";
    let o = oracle(depth_sql);
    let r = ours(depth_sql);
    match (&o, &r) {
        (Err(o_msg), Err(r_msg)) => {
            // Also confirm the core message matches.
            if !o_msg.contains("Invalid argument to rtreedepth()")
                || !r_msg.contains("Invalid argument to rtreedepth()")
            {
                failures.push(format!(
                    "SQL: {depth_sql}\n  oracle error: {o_msg:?}\n  ours error:   {r_msg:?}"
                ));
            }
        }
        _ => {
            failures.push(format!(
                "SQL: {depth_sql}\n  oracle: {o:?}\n  ours:   {r:?}\n  expected: both error"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "rtreenode/rtreedepth TEXT coercion parity failures:\n{}",
        failures.join("\n\n")
    );
}
