//! Differential ORDER BY ordinal edge cases against the reference SQLite CLI.
//!
//! SQLite treats any integer literal in ORDER BY as a 1-based result-column
//! ordinal. Negative (and zero) ordinals are out of range and must error,
//! not be treated as constant sort expressions.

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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-order-ord-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

const SCHEMA: &str = "\
    CREATE TABLE t(a, b);\
    INSERT INTO t VALUES(1, 2);\
    INSERT INTO t VALUES(3, 1);\
    INSERT INTO t VALUES(2, 3);";

fn setup_db() -> PathBuf {
    let db = setup("neg-ordinal");
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg(SCHEMA)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "failed to create the fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    db
}

const QUERIES: &[&str] = &[
    // Negative integer literal ordinals must be out of range errors.
    "SELECT a,b FROM t ORDER BY -1",
    "SELECT a,b FROM t ORDER BY -2",
    // Zero is also out of range.
    "SELECT a,b FROM t ORDER BY 0",
    // Positive out of range.
    "SELECT a,b FROM t ORDER BY 3",
    "SELECT a,b FROM t ORDER BY 99",
    // Mixed with a valid ordinal.
    "SELECT a,b FROM t ORDER BY 1, -1",
    // With LIMIT/OFFSET present.
    "SELECT a,b FROM t ORDER BY -1 LIMIT 2",
    "SELECT a,b FROM t ORDER BY -1 LIMIT 2 OFFSET 1",
    // A constant non-integer expression is NOT an ordinal (sorts by constant).
    "SELECT a,b FROM t ORDER BY 1+0",
    "SELECT a,b FROM t ORDER BY 1-2",
];

#[test]
fn order_by_negative_integer_ordinals_match_oracle() {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let db = setup_db();
    for &query in QUERIES {
        let oracle = oracle(&db, query);
        let ours = ours(&db, query);
        match (&oracle, &ours) {
            (Ok(o), Ok(r)) => assert_eq!(o.trim_end(), r.trim_end(), "query: {query}"),
            (Err(_), Err(_)) => {}
            _ => panic!("oracle and engine disagreed for {query}\noracle: {oracle:?}\nours:   {ours:?}"),
        }
    }
}
