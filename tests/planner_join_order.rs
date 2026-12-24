//! Differential tests for statistics-driven join reordering.
//!
//! The chosen join order changes both the plan and the natural row order, so
//! rows and plan details are both compared against the reference engine.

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

fn oracle_details(db: &Path, query: &str) -> Vec<String> {
    sqlite3(db, &format!("EXPLAIN QUERY PLAN {query}"))
        .lines()
        .skip(1)
        .filter_map(|line| {
            const KEYWORDS: [&str; 10] = [
                "SCAN ",
                "SEARCH ",
                "USE TEMP",
                "LIST SUBQUERY",
                "SCALAR SUBQUERY",
                "CORRELATED ",
                "COMPOUND QUERY",
                "MATERIALIZE",
                "CO-ROUTINE",
                "MULTI-INDEX",
            ];
            KEYWORDS
                .iter()
                .filter_map(|keyword| line.find(keyword))
                .min()
                .map(|position| line[position..].trim_end().to_owned())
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
        "rusty-sqlite-planner-join-order-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("order.db");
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
        "join-order mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn seed() -> String {
    "CREATE TABLE small(id INTEGER PRIMARY KEY, k INTEGER, v TEXT);\
     CREATE TABLE medium(id INTEGER PRIMARY KEY, k INTEGER, v TEXT);\
     CREATE TABLE big(id INTEGER PRIMARY KEY, k INTEGER, v TEXT);\
     INSERT INTO small SELECT value, value%10, 's'||value FROM generate_series(1,10);\
     INSERT INTO medium SELECT value, value%50, 'm'||value FROM generate_series(1,100);\
     INSERT INTO big SELECT value, value%100, 'b'||value FROM generate_series(1,1000);\
     CREATE INDEX small_k ON small(k);\
     CREATE INDEX medium_k ON medium(k);\
     CREATE INDEX big_k ON big(k);\
     ANALYZE;"
        .to_owned()
}

#[test]
fn joins_start_from_the_smallest_table() {
    check(
        "smallest",
        &seed(),
        &[
            "SELECT count(*) FROM big JOIN small ON small.k=big.k",
            "SELECT count(*) FROM big JOIN small ON small.id=big.k",
            "SELECT count(*) FROM big, small WHERE big.k=small.k",
            "SELECT count(*) FROM small JOIN big ON big.k=small.k",
            "SELECT big.id, small.id FROM big JOIN small ON small.k=big.k LIMIT 10",
            "SELECT big.id, small.id FROM big JOIN small ON small.k=big.k",
            "SELECT * FROM big JOIN small ON small.k=big.k LIMIT 5",
        ],
    );
}

#[test]
fn three_way_and_left_joins_follow_statistics() {
    check(
        "three-way",
        &seed(),
        &[
            "SELECT count(*) FROM big JOIN medium ON medium.k=big.k JOIN small ON small.k=big.k",
            "SELECT big.id, medium.id, small.id FROM big JOIN medium ON medium.k=big.k JOIN small ON small.k=big.k LIMIT 20",
            "SELECT count(*) FROM big JOIN small ON small.k=big.k LEFT JOIN medium ON medium.k=big.k",
            "SELECT count(*) FROM big LEFT JOIN small ON small.k=big.k LEFT JOIN medium ON medium.k=big.k",
            "SELECT big.id, small.id, medium.id FROM big JOIN small ON small.k=big.k LEFT JOIN medium ON medium.k=big.k LIMIT 10",
        ],
    );
}

#[test]
fn where_constants_reach_the_chosen_probe() {
    check(
        "constants",
        &seed(),
        &[
            "SELECT count(*) FROM big JOIN small ON small.k=big.k WHERE small.id=3",
            "SELECT count(*) FROM big JOIN small ON small.k=big.k WHERE big.id=3",
            "SELECT count(*) FROM big JOIN medium ON medium.k=big.k WHERE big.k=3",
            "SELECT count(*) FROM big JOIN medium ON medium.k=big.k WHERE medium.id=3",
            "SELECT big.id, medium.id FROM big JOIN medium ON medium.k=big.k WHERE big.k=3",
        ],
    );
}
