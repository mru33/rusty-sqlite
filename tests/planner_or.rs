//! Differential tests for OR-by-union (multi-index OR).
//!
//! Each OR branch probes its own index and the rowids are unioned, so rows
//! come back in rowid order. Branches on one index collapse into a single
//! IN-style scan. Results and plan details are compared with the oracle.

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

fn details(text: &str, skip_first: bool) -> Vec<String> {
    text.lines()
        .skip(usize::from(skip_first))
        .filter_map(|line| {
            let position = ["SCAN ", "SEARCH ", "USE TEMP", "MULTI-INDEX"]
                .iter()
                .filter_map(|keyword| line.find(keyword))
                .min()?;
            Some(line[position..].trim_end().to_owned())
        })
        .collect()
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-planner-or-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("or.db");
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
        let expected_plan = details(&sqlite3(&db, &format!("EXPLAIN QUERY PLAN {query}")), true);
        let actual_plan = details(&ours(&db, &format!("EXPLAIN QUERY PLAN {query}")), false);
        if actual_plan != expected_plan {
            failures.push(format!(
                "plan: {query}\n  ours:   {actual_plan:?}\n  sqlite: {expected_plan:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "OR planner mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn seed() -> String {
    "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c);\
     INSERT INTO t SELECT value, value%100, value%50, value FROM generate_series(1,300);\
     CREATE INDEX ia ON t(a);\
     CREATE INDEX ib ON t(b);\
     ANALYZE;"
        .to_owned()
}

#[test]
fn multi_index_or_matches_the_oracle() {
    check(
        "multi",
        &seed(),
        &[
            "SELECT * FROM t WHERE a=1 OR b=2",
            "SELECT * FROM t WHERE b=2 OR a=1",
            "SELECT * FROM t WHERE a=1 OR b=2 OR a=3",
            "SELECT * FROM t WHERE id=3 OR a=1",
            "SELECT * FROM t WHERE a=1 OR b>250",
            "SELECT * FROM t WHERE a=1 OR (b=2 AND c>40)",
            "SELECT id FROM t WHERE a=1 OR b=2",
            "SELECT count(*) FROM t WHERE a=1 OR b=2",
            "SELECT * FROM t WHERE a=1 OR b=2 ORDER BY a, b, id",
        ],
    );
}

#[test]
fn same_index_or_collapses_to_one_scan() {
    check(
        "merge",
        &seed(),
        &[
            "SELECT * FROM t WHERE a=1 OR a=2",
            "SELECT * FROM t WHERE a=2 OR a=1",
            "SELECT * FROM t WHERE a=1 OR a=2 ORDER BY id",
            "SELECT id FROM t WHERE a=1 OR a=2",
        ],
    );
}
