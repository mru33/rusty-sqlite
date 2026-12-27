//! Differential test: the shell `completion` vtab must include temp-schema
//! object names, matching the reference sqlite3 shell.

use std::{path::Path, process::Command};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn run(bin: &str, args: &[&str]) -> String {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {bin}: {e}"));
    assert!(
        output.status.success(),
        "{bin} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("stdout not UTF-8")
}

#[test]
fn completion_includes_temp_schema_objects() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let sql = "CREATE TEMP TABLE mytemp(mycol INTEGER); \
               SELECT candidate FROM completion('myte') UNION ALL \
               SELECT candidate FROM completion('myco') ORDER BY 1;";
    let ours = env!("CARGO_BIN_EXE_rusty-sqlite");
    let oracle_out = run(SQLITE3, &[":memory:", sql]);
    let our_out = run(ours, &[":memory:", sql]);
    assert_eq!(
        our_out, oracle_out,
        "mismatch for completion temp-schema candidates\noracle: {oracle_out:?}\nours:   {our_out:?}"
    );
}
