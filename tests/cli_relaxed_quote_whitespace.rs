//! Differential test: `.mode --quote relaxed` must treat only ASCII
//! whitespace as requiring quoting, matching the reference sqlite3 shell.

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
fn relaxed_quote_ascii_whitespace_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    // NBSP (U+00A0, UTF-8 C2 A0) is Unicode whitespace but NOT ASCII
    // whitespace. The sqlite3 shell's relaxed quoting uses isspace()
    // (ASCII-only), so these values must NOT be quoted.
    let sql_nbsp_lead = "select CAST(X'C2A0' AS TEXT) || 'hi';";
    let sql_nbsp_trail = "select 'hi' || CAST(X'C2A0' AS TEXT);";
    let sql_nbsp_both = "select CAST(X'C2A0' AS TEXT) || 'hi' || CAST(X'C2A0' AS TEXT);";
    // Also confirm normal ASCII space is still quoted.
    let sql_ascii_space = "select ' hi', 'hi ';";

    let cases: &[(&str, &str)] = &[
        (".mode list --quote relaxed", sql_nbsp_lead),
        (".mode list --quote relaxed", sql_nbsp_trail),
        (".mode list --quote relaxed", sql_nbsp_both),
        (".mode list --quote relaxed", sql_ascii_space),
    ];

    let ours = env!("CARGO_BIN_EXE_rusty-sqlite");

    for &(mode, sql) in cases {
        let oracle_out = run(SQLITE3, &[":memory:", mode, sql]);
        let our_out = run(ours, &[":memory:", mode, sql]);
        assert_eq!(
            our_out, oracle_out,
            "mismatch for mode={mode:?} sql={sql:?}\noracle: {oracle_out:?}\nours:   {our_out:?}"
        );
    }
}
