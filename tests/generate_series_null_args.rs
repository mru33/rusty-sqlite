//! Differential test: `generate_series` NULL/missing-argument parity with SQLite.
//!
//! Oracle behavior (SQLite 3.55.0):
//! - `generate_series()` with no args is an error ("missing or unusable").
//! - Any NULL argument makes the series produce no rows.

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
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-generate-series-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    // Need a real db file for Pager::open path expectations in this harness.
    // Create via oracle so both sides can open it.
    let out = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x);")
        .output()
        .expect("failed to init db");
    assert!(out.status.success(), "failed to create temp db: {}", String::from_utf8_lossy(&out.stderr));
    db
}

fn assert_both(db: &Path, sql: &str) {
    let o = oracle(db, sql);
    let r = ours(db, sql);
    match (&o, &r) {
        (Ok(o), Ok(r)) => assert_eq!(o, r, "mismatch for: {sql}"),
        (Err(_), Err(_)) => {} // both rejected is fine for this case
        _ => panic!("oracle/ours disagreement for: {sql}\noracle: {o:?}\nours: {r:?}"),
    }
}

#[test]
fn generate_series_null_and_missing_args_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("nulls");
    let cases = [
        "SELECT * FROM generate_series();",
        "SELECT * FROM generate_series(NULL);",
        "SELECT * FROM generate_series(NULL, 5);",
        "SELECT * FROM generate_series(1, NULL);",
        "SELECT * FROM generate_series(1, 5, NULL);",
        "SELECT * FROM generate_series(1, 3);",
        "SELECT * FROM generate_series(1, 5, 2);",
    ];
    for sql in cases {
        assert_both(&db, sql);
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
