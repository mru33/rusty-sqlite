//! Differential tests for `EXPLAIN QUERY PLAN` on common single-table plans.
//!
//! The engine's plan describer is the function the grammar's EXPLAIN
//! dispatch will call, so comparing its detail lines against the oracle's
//! tree rendering covers the plan text directly.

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

/// Detail lines of the oracle's tree rendering, without the tree glyphs.
fn oracle_details(db: &Path, query: &str) -> Vec<String> {
    let output = sqlite3(db, &format!("EXPLAIN QUERY PLAN {query}"));
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            const KEYWORDS: [&str; 8] = [
                "SCAN ",
                "SEARCH ",
                "USE TEMP",
                "LIST SUBQUERY",
                "SCALAR SUBQUERY",
                "CORRELATED ",
                "COMPOUND QUERY",
                "MATERIALIZE",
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
        "rusty-sqlite-planner-eqp-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("eqp.db");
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
        let expected = oracle_details(&db, query);
        let actual = our_details(&db, query);
        if actual != expected {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "query plan mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn seed() -> String {
    "CREATE TABLE t(a,b,c);\
     CREATE INDEX ia ON t(a);\
     CREATE INDEX iab ON t(a,b);\
     INSERT INTO t VALUES (1,2,3),(1,5,6),(2,2,7),(NULL,1,8);\
     CREATE TABLE p(id INTEGER PRIMARY KEY, v);\
     INSERT INTO p VALUES (1,'x'),(2,'y');"
        .to_owned()
}

#[test]
fn single_table_plan_details_match_the_oracle() {
    check(
        "single",
        &seed(),
        &[
            "SELECT * FROM t WHERE a=1",
            "SELECT * FROM t WHERE a=1 AND b=2",
            "SELECT * FROM t WHERE a>1",
            "SELECT * FROM t WHERE a>=1 AND a<3",
            "SELECT * FROM t WHERE a BETWEEN 1 AND 2",
            "SELECT * FROM t WHERE a IS NULL",
            "SELECT * FROM t WHERE a IN (1, 2)",
            "SELECT * FROM t INDEXED BY ia WHERE b=1",
            "SELECT * FROM t INDEXED BY iab WHERE a=1",
            "SELECT * FROM t NOT INDEXED WHERE a=1",
            "SELECT * FROM t WHERE a=1 AND b>2",
            "SELECT * FROM t ORDER BY a",
            "SELECT * FROM t ORDER BY a DESC",
            "SELECT * FROM t ORDER BY b",
            "SELECT * FROM t WHERE a=1 ORDER BY b",
            "SELECT * FROM t WHERE a=1 ORDER BY b DESC",
            "SELECT * FROM t WHERE rowid=1",
            "SELECT * FROM t WHERE rowid>1",
            "SELECT * FROM p WHERE id=1",
            "SELECT * FROM p WHERE id>1",
        ],
    );
}

#[test]
fn grouped_and_distinct_plans_match_the_oracle() {
    check(
        "grouped",
        &seed(),
        &[
            "SELECT b, count(*) FROM t GROUP BY b",
            "SELECT DISTINCT b FROM t",
            "SELECT b, count(*) FROM t GROUP BY b ORDER BY b",
        ],
    );
}

#[test]
fn statistics_choose_the_more_selective_index() {
    check(
        "stats",
        "CREATE TABLE st(a,b);\
         INSERT INTO st SELECT value%2, value FROM generate_series(1,1000);\
         CREATE INDEX sa ON st(a);\
         CREATE INDEX sb ON st(b);\
         ANALYZE;",
        &[
            "SELECT * FROM st WHERE a=1 AND b=1",
            "SELECT * FROM st WHERE b=1 AND a=1",
            "SELECT * FROM st WHERE a=1",
            "SELECT * FROM st WHERE b=1",
        ],
    );
}
