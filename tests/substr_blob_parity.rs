//! Differential test: `substr()`/`substring()` on BLOBs must match oracle sqlite3.
//!
//! SQLite's `substr(X,Y,...)` is byte-indexed and returns a BLOB when X is a
//! BLOB. The Rust port previously coerced BLOBs to text, returning TEXT.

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
        "rusty-sqlite-substr-blob-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x BLOB); INSERT INTO t VALUES(x'414243'),(x'00FF8042');")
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
fn substr_blob_type_and_bytes_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();
    let mut failures = Vec::new();

    let queries = [
        // Type must remain BLOB.
        "SELECT typeof(substr(x'414243',2,2))",
        "SELECT typeof(substr(x'414243',2))",
        "SELECT typeof(substr(x'414243',5,1))",
        "SELECT typeof(substring(x'414243',2,2))",
        // Byte-indexed extraction (including non-UTF8 bytes).
        "SELECT hex(substr(x'414243',2,2))",
        "SELECT hex(substr(x'414243',2))",
        "SELECT hex(substr(x'414243',-2,2))",
        "SELECT hex(substr(x'414243',0,2))",
        "SELECT hex(substr(x'414243',2,-1))",
        "SELECT hex(substr(x'00FF8042',2,2))",
        "SELECT hex(substr(x'00FF8042',3))",
        "SELECT hex(substring(x'00FF8042',2,3))",
        // From table values too.
        "SELECT typeof(substr(x,2,1)), hex(substr(x,2,1)) FROM t ORDER BY rowid",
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
        "substr BLOB parity mismatches:\n{}",
        failures.join("\n")
    );
}
