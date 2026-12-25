//! Differential test: overflow IEEE doubles are NULL as `decimal()` values but
//! act as 0 in decimal arithmetic/comparison, matching oracle decimal.c.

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
        "rusty-sqlite-decimal-overflow-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    // Create a valid empty database for our pager.
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); DROP TABLE t;")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(output.status.success(), "setup failed: {}", String::from_utf8_lossy(&output.stderr));
    db
}

#[test]
fn decimal_overflow_double_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();
    let mut failures = Vec::new();

    let queries = [
        // decimal()/decimal_exp() surface overflow as NULL.
        "SELECT typeof(decimal(1e999)), decimal(1e999) IS NULL",
        "SELECT typeof(decimal_exp(1e999)), decimal_exp(1e999) IS NULL",
        // But arithmetic/comparison treat the overflow double as 0.
        "SELECT decimal_add(1e999, 1)",
        "SELECT decimal_add(1, 1e999)",
        "SELECT decimal_sub(1e999, 1)",
        "SELECT decimal_sub(1, 1e999)",
        "SELECT decimal_mul(1e999, 2)",
        "SELECT decimal_mul(2, 1e999)",
        "SELECT decimal_cmp(1e999, 1)",
        "SELECT decimal_cmp(1, 1e999)",
        "SELECT decimal_add(1e999, 1e999)",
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

    assert!(
        failures.is_empty(),
        "decimal overflow/null parity failures:\n{}",
        failures.join("\n")
    );
}
