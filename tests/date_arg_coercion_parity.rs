//! Differential parity for date/time argument coercion against the reference
//! `no rust/sqlite3` (3.55.0).
//!
//! SQLite binds original typed values to date/time functions. BLOB arguments
//! are interpreted as text and, like TEXT, are truncated at an embedded NUL.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager, storage::record::Value};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn render_row(row: &[Value]) -> String {
    row.iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
        .rows
        .iter()
        .map(|row| render_row(row))
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-date-arg-coercion-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dt.db");
    sqlite3(&db, "CREATE TABLE t(x); DROP TABLE t;");
    db
}

fn assert_both(name: &str, sql: &str) {
    let oracle_db = setup(&format!("{name}-oracle"));
    let ours_db = setup(&format!("{name}-ours"));
    let oracle = sqlite3(&oracle_db, sql);
    let got = ours(&ours_db, sql);
    let _ = fs::remove_dir_all(oracle_db.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert_eq!(oracle.trim_end(), got.trim_end(), "sql: {sql}");
}

#[test]
fn blob_args_use_nul_truncated_text_like_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    for (i, sql) in [
        "SELECT date(CAST('2024-01-01' || char(0) || 'junk' AS BLOB));",
        "SELECT time(CAST('12:34:56' || char(0) || 'junk' AS BLOB));",
        "SELECT datetime(CAST('2024-01-01 12:34:56' || char(0) || 'junk' AS BLOB));",
        "SELECT julianday(CAST('2024-01-01' || char(0) || 'junk' AS BLOB));",
        "SELECT unixepoch(CAST('2024-01-01' || char(0) || 'junk' AS BLOB));",
        "SELECT strftime('%Y', CAST('2024-05-06' || char(0) || 'junk' AS BLOB));",
        "SELECT datetime('2024-01-01 00:00:00', CAST('utc' || char(0) || 'zzz' AS BLOB));",
        "SELECT strftime(CAST('%Y' || char(0) || '%m' AS BLOB), '2024-05-06');",
    ]
    .iter()
    .enumerate()
    {
        assert_both(&format!("blob-{i}"), sql);
    }
}

#[test]
fn numeric_and_null_args_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    for (i, sql) in [
        "SELECT date(2460400.5);",
        "SELECT datetime(2460400.5);",
        "SELECT julianday(2460400.5);",
        "SELECT unixepoch(2460400.5, 'julianday');",
        "SELECT datetime(0, 'unixepoch');",
        "SELECT datetime(0.0, 'unixepoch');",
        "SELECT strftime('%Y-%m-%d', 2460400.5);",
        "SELECT strftime(1.5, '2024-01-01');",
        "SELECT strftime('%Y', 2460400.5);",
        "SELECT date(NULL);",
        "SELECT time(NULL);",
        "SELECT datetime(NULL);",
        "SELECT julianday(NULL);",
        "SELECT unixepoch(NULL);",
        "SELECT strftime('%Y', NULL);",
        "SELECT strftime(NULL, '2024-01-01');",
        "SELECT datetime('2024-01-01', NULL);",
    ]
    .iter()
    .enumerate()
    {
        assert_both(&format!("num-{i}"), sql);
    }
}
