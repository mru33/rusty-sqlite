//! Differential test: trim/ltrim/rtrim treat the removal-set argument as a
//! C string (NUL-terminated), matching oracle sqlite3.
//!
//! SQLite stops reading the chars argument at the first NUL byte, so a NUL
//! before any other character means "remove nothing", and characters after a
//! NUL are ignored. The value being trimmed is NOT truncated at NUL.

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
        Ok(String::from_utf8(output.stdout)
            .expect("sqlite3 output is not UTF-8")
            .trim_end_matches('\n')
            .to_owned())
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
        "rusty-sqlite-trim-chars-nul-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    // Empty DB is enough; queries are expression-only.
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x);")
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
fn trim_removal_set_is_cstring() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();
    // Use hex() to make embedded NULs visible and comparable.
    let cases = [
        // A NUL before the meaningful char makes the removal set empty.
        "SELECT hex(trim('abc', char(0) || 'a'));",
        "SELECT hex(ltrim('abc', char(0) || 'a'));",
        "SELECT hex(rtrim('abc', char(0) || 'a'));",
        // A removal set that is just NUL is empty => no trimming.
        "SELECT hex(trim(char(0) || 'abc' || char(0), char(0)));",
        "SELECT hex(ltrim(char(0) || 'abc' || char(0), char(0)));",
        "SELECT hex(rtrim(char(0) || 'abc' || char(0), char(0)));",
        // Chars after NUL are ignored: only 'a' is in the set, NUL is not.
        "SELECT hex(trim(char(0) || 'abc' || char(0), 'a' || char(0)));",
        "SELECT hex(ltrim(char(0) || 'abc' || char(0), 'a' || char(0)));",
        "SELECT hex(rtrim(char(0) || 'abc' || char(0), 'a' || char(0)));",
        // Normal case still works (sanity).
        "SELECT hex(trim('xxhelloxx', 'x'));",
    ];

    let mut failures = Vec::new();
    for sql in cases {
        let o = oracle(&db, sql);
        let r = ours(&db, sql);
        if o != r {
            failures.push(format!("{sql}\n  oracle: {o:?}\n  ours:   {r:?}"));
        }
    }

    // Clean up temp db.
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(db.with_extension("db-journal"));

    if !failures.is_empty() {
        panic!(
            "trim/ltrim/rtrim NUL-in-chars parity failures ({}):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}
