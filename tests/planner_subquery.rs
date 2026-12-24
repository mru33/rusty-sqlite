//! Differential tests for subquery flattening, materialization and compound
//! plan shapes.
//!
//! Both the rows and the `EXPLAIN QUERY PLAN` detail lines are compared with
//! the reference engine.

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
        .map(|line| {
            line.trim_start_matches(['|', '`', '-', ' '])
                .trim_end()
                .to_owned()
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
        "rusty-sqlite-planner-subquery-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("subquery.db");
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
        "subquery planner mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn seed() -> String {
    "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c);\
     INSERT INTO t SELECT value, value%100, value%50, value FROM generate_series(1,300);\
     CREATE INDEX ia ON t(a);\
     CREATE INDEX ib ON t(b);\
     CREATE INDEX iab ON t(a,b);\
     CREATE TABLE p(id INTEGER PRIMARY KEY, v);\
     INSERT INTO p VALUES(1,'x'),(2,'y');\
     ANALYZE;"
        .to_owned()
}

#[test]
fn simple_derived_tables_flatten_like_the_oracle() {
    check(
        "flatten",
        &seed(),
        &[
            "SELECT * FROM (SELECT * FROM t WHERE a=1)",
            "SELECT * FROM (SELECT * FROM t) WHERE b=2",
            "SELECT * FROM (SELECT * FROM t ORDER BY a)",
            "SELECT * FROM (SELECT * FROM t LIMIT 5)",
            "SELECT * FROM (SELECT a AS x, b AS y FROM t) WHERE x=1",
            "SELECT s.a FROM (SELECT a FROM t WHERE b=1) AS s",
            "SELECT count(*) FROM (SELECT a FROM t WHERE b=1)",
            "SELECT * FROM (SELECT * FROM (SELECT * FROM t WHERE a=1) WHERE b=2) WHERE c=3",
            "SELECT * FROM (SELECT * FROM t) AS s WHERE s.a=1",
        ],
    );
}

#[test]
fn materialized_derived_tables_use_co_routines_like_the_oracle() {
    check(
        "materialize",
        &seed(),
        &[
            "SELECT * FROM (SELECT DISTINCT a FROM t)",
            "SELECT * FROM (SELECT DISTINCT a FROM t) AS s",
            "SELECT * FROM (SELECT a, count(*) AS n FROM t GROUP BY a)",
            "SELECT * FROM (SELECT a, count(*) AS n FROM t GROUP BY a) WHERE n>1",
            "SELECT * FROM (SELECT * FROM t ORDER BY a LIMIT 5) WHERE b=2",
            "SELECT * FROM (SELECT a FROM t UNION SELECT a FROM t) AS s",
            "SELECT * FROM (SELECT a, b FROM t UNION ALL SELECT a, b FROM t)",
        ],
    );
}

#[test]
fn compound_query_plan_shapes_match_the_oracle() {
    check(
        "compound",
        &seed(),
        &[
            "SELECT * FROM t WHERE a=1 UNION ALL SELECT * FROM t WHERE a=2",
            "SELECT * FROM t WHERE a=1 UNION SELECT * FROM t WHERE a=2",
            "SELECT * FROM t WHERE a=1 INTERSECT SELECT * FROM t WHERE a=2",
            "SELECT * FROM t WHERE a=1 EXCEPT SELECT * FROM t WHERE a=2",
            "SELECT * FROM t WHERE a=1 UNION ALL SELECT * FROM t WHERE a=2 UNION ALL SELECT * FROM t WHERE a=3",
            "SELECT * FROM t WHERE a=1 UNION SELECT * FROM t WHERE a=2 UNION SELECT * FROM t WHERE a=3",
            "SELECT * FROM t WHERE a=1 UNION ALL SELECT * FROM t WHERE a=2 ORDER BY id LIMIT 5",
            "SELECT a FROM t UNION ALL SELECT b FROM t",
            "SELECT a FROM t UNION SELECT b FROM t",
        ],
    );
}

#[test]
fn expression_subqueries_label_and_plan_like_the_oracle() {
    check(
        "expressions",
        &seed(),
        &[
            "SELECT * FROM t WHERE a IN (SELECT a FROM t WHERE b=1)",
            "SELECT * FROM t WHERE a IN (SELECT a FROM t AS x WHERE x.b=1)",
            "SELECT * FROM t WHERE NOT EXISTS (SELECT 1 FROM t AS x WHERE x.a=1)",
            "SELECT (SELECT max(a) FROM t) FROM t",
            "SELECT (SELECT max(a) FROM t), b FROM t WHERE b=1",
            "SELECT * FROM (SELECT a FROM t WHERE a IN (SELECT a FROM t))",
        ],
    );
}
