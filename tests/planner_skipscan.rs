//! Differential tests for skip-scan on non-leading index columns.
//!
//! With `sqlite_stat1` showing few distinct values in a leading prefix,
//! SQLite probes a later column for each skipped value and labels the
//! skipped columns `ANY(...)` in the plan. Row counts, rows and plan text are
//! compared against the reference engine.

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

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Detail lines of the oracle's tree rendering, without the tree glyphs.
fn oracle_details(db: &Path, query: &str) -> Vec<String> {
    sqlite3(db, &format!("EXPLAIN QUERY PLAN {query}"))
        .lines()
        .skip(1)
        .filter_map(|line| {
            let position = ["SCAN ", "SEARCH ", "USE TEMP", "MULTI-INDEX"]
                .iter()
                .filter_map(|keyword| line.find(keyword))
                .min()?;
            Some(line[position..].trim_end().to_owned())
        })
        .collect()
}

fn our_details(db: &Path, query: &str) -> Vec<String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let plan = executor::execute(&mut pager, &format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap_or_else(|error| panic!("plan failed: {error}\nSQL: {query}"));
    plan.rows
        .iter()
        .filter_map(|row| match row.last() {
            Some(Value::Text(detail)) => Some(detail.clone()),
            _ => None,
        })
        .collect()
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-planner-skipscan-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("skip.db");
    let _ = fs::remove_file(&db);
    db
}

fn check(name: &str, seed: &str, queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup(name);
    sqlite3(&db, seed);
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(&db, query);
        let actual = ours(&db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
        let expected_plan = oracle_details(&db, query);
        let actual_plan = our_details(&db, query);
        if actual_plan != expected_plan {
            failures.push(format!(
                "plan: {query}\n  ours:   {actual_plan:?}\n  sqlite: {expected_plan:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "skip-scan mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn seed() -> String {
    "CREATE TABLE t(a,b,c,d);\
     INSERT INTO t SELECT value%3, value%7, value%50, value FROM generate_series(1,5000);\
     CREATE INDEX iabc ON t(a,b,c);\
     ANALYZE;"
        .to_owned()
}

#[test]
fn skip_scan_equalities_match_the_oracle() {
    check(
        "equalities",
        &seed(),
        &[
            // Only a non-leading column is fixed: walk the skipped prefix.
            "SELECT * FROM t WHERE c=5",
            "SELECT * FROM t WHERE b=2",
            // A leading equality exists, but the skip is far more selective.
            "SELECT * FROM t WHERE a=1 AND c=5",
            // Two leading equalities beat a one-column skip.
            "SELECT * FROM t WHERE a=1 AND b=2",
            // Skipping two columns gains a second equality.
            "SELECT * FROM t WHERE b=2 AND c=5",
            // The skipped prefix has too many distinct values: plain scan.
            "SELECT * FROM t WHERE d=100",
            // Counting rows goes through the same plan.
            "SELECT count(*) FROM t WHERE c=5",
            "SELECT count(*) FROM t WHERE a=1 AND c=5",
        ],
    );
}

#[test]
fn skip_scan_covering_index_matches_the_oracle() {
    check(
        "covering",
        &seed(),
        &[
            "SELECT a, b, c FROM t WHERE c=5 ORDER BY a, b, c",
            "SELECT b, c FROM t WHERE b=2 ORDER BY b, c",
            "SELECT c FROM t WHERE a=1 AND c=5 ORDER BY c",
        ],
    );
}
