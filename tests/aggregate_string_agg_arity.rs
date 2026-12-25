//! Differential test: `string_agg()` arity must match oracle sqlite3.
//!
//! SQLite's `string_agg(X,Y)` requires exactly 2 arguments (unlike
//! `group_concat(X)` which allows 1 or 2). Both engines must agree.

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
        "rusty-sqlite-string-agg-arity-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); INSERT INTO t VALUES('a'),('b'),('c');")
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
fn string_agg_arity_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();
    let mut failures = Vec::new();

    // string_agg requires exactly 2 args (unlike group_concat).
    let queries = [
        "SELECT string_agg(x, ',') FROM t",
        "SELECT string_agg(x, '-') FROM t",
        "SELECT string_agg(x, '') FROM t",
        "SELECT group_concat(x) FROM t",
        "SELECT group_concat(x, ',') FROM t",
        // aggregate context with GROUP BY
        "SELECT typeof(x), string_agg(x, '|') FROM t GROUP BY typeof(x) ORDER BY 1",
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
        "SELECT string_agg(x) FROM t",
        "SELECT string_agg() FROM t",
        "SELECT string_agg(x, ',', '-') FROM t",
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
        "string_agg arity mismatches:\n{}",
        failures.join("\n\n")
    );
}
