//! Differential parity tests for datetime end-of modifiers and timezone edge cases.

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
        "rusty-sqlite-datetime-parity-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dt.db");
    let _ = fs::remove_file(&db);
    // Initialize a valid DB file (oracle leaves a 0-byte file for pure SELECTs).
    sqlite3(&db, "CREATE TABLE t(x); DROP TABLE t;");
    db
}

const CASES: &[&str] = &[
    // end of modifiers (not covered by existing tests)
    "SELECT datetime('2024-05-17 13:45:12','end of day')",
    "SELECT datetime('2024-05-17 13:45:12','end of month')",
    "SELECT datetime('2024-05-17 13:45:12','end of year')",
    "SELECT datetime('2024-02-15 01:02:03','end of month')",
    "SELECT datetime('2023-02-15 01:02:03','end of month')",
    "SELECT date('2024-01-31','end of month')",
    "SELECT datetime('2024-01-01 00:00:00','end of day','subsec')",
    "SELECT datetime('2024-01-01 00:00:00','subsec','end of day')",
    "SELECT unixepoch('2024-01-01','end of day')",
    "SELECT strftime('%s','2024-01-01','end of day')",
    "SELECT unixepoch('2024-01-01','end of day','subsec')",
    "SELECT strftime('%f','2024-01-01 12:00:00','end of day')",
    "SELECT datetime('12:34:56','start of day')",
    "SELECT datetime('12:34:56','end of day')",
    "SELECT datetime('12:34:56','start of month')",
    "SELECT datetime('12:34:56','end of month')",
    // 24:00:00 with timezone
    "SELECT datetime('2024-01-01 24:00:00+05:00')",
    "SELECT datetime('2024-01-01 24:00:00Z')",
    "SELECT datetime('24:00:00+02:00')",
    "SELECT datetime('24:00:00Z')",
    "SELECT datetime('24:00:00-05:30')",
    "SELECT time('24:00:00+02:00')",
    // timezone on time-only
    "SELECT time('12:00:00+02:00')",
    "SELECT datetime('12:00:00+02:00')",
    "SELECT datetime('12:00:00Z')",
    "SELECT datetime('12:00:00-00:00')",
    // negative weekday
    "SELECT date('2024-01-07','weekday -0')",
    "SELECT date('2024-01-01','weekday -0')",
    "SELECT date('2024-01-01','weekday -2')",
    "SELECT date('2024-01-03','weekday -2')",
    // fractional modifiers
    "SELECT datetime('2024-01-01','+1.5 months')",
    "SELECT datetime('2024-01-01','+0.5 years')",
    "SELECT datetime('2024-01-01','+1.5 years')",
    // auto with boundary
    "SELECT datetime(5373484.5, 'auto')",
    "SELECT datetime(5373484.499999, 'auto')",
    "SELECT datetime(-1,'auto')",
    "SELECT datetime(-210866760000,'auto')",
    "SELECT quote(datetime(-210866760001,'auto'))",
    // subsecond string/time value
    "SELECT datetime('subsecond') IS NOT NULL",
    "SELECT datetime('subsec') IS NOT NULL",
    // julian day 0 boundary
    "SELECT julianday('-4713-11-24 12:00:00')",
    "SELECT strftime('%J','-4713-11-24 12:00:00')",
    "SELECT datetime(0)",
    "SELECT date('-4713-11-24')",
    "SELECT datetime('-4713-11-24 11:59:59')",
];

#[test]
fn datetime_endof_and_tz_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("endof");
    let mut failures = Vec::new();
    for &sql in CASES {
        let expected = sqlite3(&db, sql).trim_end().to_owned();
        let actual = ours(&db, sql);
        if actual != expected {
            failures.push(format!(
                "{sql}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "datetime end-of/tz parity mismatches:\n{}",
        failures.join("\n\n")
    );
}
