//! Differential test: `unhex(X, Y)` ignore-chars argument must match oracle.
//!
//! SQLite's `unhex(X,Y)` ignores characters in Y when decoding X, but only at
//! hex-digit byte boundaries. This test compares the engine against the pinned
//! oracle sqlite3 for the two-argument form and its edge cases.

use std::{
    fs,
    path::{Path, PathBuf},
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

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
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

fn setup() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-unhex-ignore-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "failed to create fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    db
}

#[test]
fn unhex_ignore_arg_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();
    let mut failures = Vec::new();

    let queries = [
        // Basic two-arg form.
        "SELECT hex(unhex('414243', ''))",
        "SELECT hex(unhex('41 42 43', ' '))",
        "SELECT hex(unhex('41-42-43', '-'))",
        "SELECT hex(unhex('41:42:43', ':'))",
        "SELECT hex(unhex('41-42:43', '-:'))",
        // Ignore chars only allowed at byte boundaries.
        "SELECT quote(unhex('41-4-2','-'))",
        "SELECT quote(unhex('4 1 4 2',' '))",
        "SELECT quote(unhex('41 4 2',' '))",
        "SELECT hex(unhex(' 41 42 ', ' '))",
        "SELECT hex(unhex('41  42', ' '))",
        // NULL handling.
        "SELECT typeof(unhex(NULL, ' '))",
        "SELECT typeof(unhex('4142', NULL))",
        "SELECT typeof(unhex(NULL, NULL))",
        // Invalid / odd.
        "SELECT quote(unhex('41ZZ42','ZZ'))",
        "SELECT quote(unhex('414',''))",
        "SELECT quote(unhex('GG','G'))",
        // A hex digit in Y is not treated as an ignore char (hex wins).
        "SELECT hex(unhex('41A2','A'))",
        "SELECT hex(unhex('4A12','A'))",
        "SELECT quote(unhex('4A142','A'))",
        // One-arg form still works.
        "SELECT hex(unhex('48656c6c6f'))",
        "SELECT quote(unhex('ZZ'))",
        "SELECT typeof(unhex(''))",
    ];
    for query in queries {
        let expected = oracle(&db, query);
        let actual = ours(&db, query);
        let mismatch = match (&actual, &expected) {
            (Ok(actual), Ok(expected)) => actual.trim_end() != expected.trim_end(),
            (Err(_), Err(_)) => false,
            _ => true,
        };
        if mismatch {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    // Error cases: wrong arity must be rejected by both.
    let error_queries = [
        "SELECT unhex()",
        "SELECT unhex('41',' ','x')",
    ];
    for query in error_queries {
        let expected = oracle(&db, query);
        let actual = ours(&db, query);
        assert!(
            expected.is_err(),
            "reference accepted {query}: {expected:?}"
        );
        if actual.is_ok() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   (error, as expected)"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "unhex ignore-arg parity failures ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
