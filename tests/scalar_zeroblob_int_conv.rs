//! Differential test: `zeroblob()` / `randomblob()` must use SQLite integer
//! conversion (sqlite3Atoi64-style), not numeric/float parsing.
//!
//! For example `zeroblob('1e2')` is 1 byte because CAST('1e2' AS INTEGER) is 1
//! in SQLite, not 100.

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
        "rusty-sqlite-zeroblob-intconv-{}",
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
fn zeroblob_randomblob_use_integer_conversion() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();
    let mut failures = Vec::new();

    // zeroblob: text-to-int uses integer prefix parsing (like CAST to INTEGER),
    // not float/numeric parsing.
    let queries = [
        "SELECT length(zeroblob('1e2'))",
        "SELECT hex(zeroblob('1e2'))",
        "SELECT length(zeroblob('1.9'))",
        "SELECT length(zeroblob('  12abc'))",
        "SELECT length(zeroblob('-1'))",
        "SELECT length(zeroblob('abc'))",
        "SELECT length(zeroblob('+3'))",
        "SELECT length(zeroblob('9.0e+999'))",
        "SELECT length(zeroblob('0005'))",
        "SELECT length(zeroblob('  -2'))",
        "SELECT length(zeroblob(''))",
        "SELECT length(zeroblob('1e5'))",
        "SELECT length(zeroblob('3.14'))",
        "SELECT typeof(zeroblob('1e2'))",
        // randomblob: same integer conversion for the size argument.
        "SELECT length(randomblob('1e2'))",
        "SELECT typeof(randomblob('1e2'))",
        "SELECT length(randomblob('abc'))",
        "SELECT length(randomblob('2.9'))",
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
        "zeroblob/randomblob integer-conversion parity failures ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
