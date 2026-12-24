//! Differential tests for COLLATE-aware index selection, descending index
//! ranges, grouping/distinct plan details and partial indexes.
//!
//! Rows and plan detail lines are compared with the reference engine.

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
        "rusty-sqlite-planner-advanced-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("advanced.db");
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
        "advanced planner mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn explicit_collations_choose_the_matching_index() {
    let seed = "CREATE TABLE t(a TEXT, b TEXT COLLATE NOCASE, id INTEGER PRIMARY KEY);\
        INSERT INTO t VALUES ('Abc','Abc',1),('abc','abc',2),('ABC','ABC',3),\
            ('B','b',4),('b','B',5),('c','c',6);\
        CREATE INDEX ia ON t(a);\
        CREATE INDEX ian ON t(a COLLATE NOCASE);\
        CREATE INDEX ib ON t(b);\
        CREATE INDEX ibn ON t(b COLLATE BINARY);\
        ANALYZE;";
    check(
        "collate",
        seed,
        &[
            "SELECT id FROM t WHERE a='abc'",
            "SELECT id FROM t WHERE a='abc' COLLATE NOCASE",
            "SELECT id FROM t WHERE a COLLATE NOCASE='abc'",
            "SELECT id FROM t WHERE b='abc'",
            "SELECT id FROM t WHERE b='abc' COLLATE BINARY",
            "SELECT id FROM t WHERE b='abc' COLLATE NOCASE",
            "SELECT id FROM t WHERE b > 'a'",
            "SELECT id FROM t WHERE a > 'a' COLLATE NOCASE",
            "SELECT id FROM t ORDER BY a",
            "SELECT id FROM t ORDER BY a COLLATE NOCASE",
            "SELECT id FROM t ORDER BY b",
            "SELECT id FROM t ORDER BY b COLLATE NOCASE",
            "SELECT id FROM t ORDER BY b COLLATE BINARY",
        ],
    );
}

#[test]
fn descending_index_ranges_match_the_oracle() {
    let seed = "CREATE TABLE d(id INTEGER PRIMARY KEY, x TEXT, y INTEGER);\
        INSERT INTO d SELECT value, char(97+value%15), value FROM generate_series(1,300);\
        CREATE INDEX dx ON d(x);\
        CREATE INDEX dxd ON d(x DESC);\
        CREATE INDEX dxy ON d(x DESC, y);\
        ANALYZE;";
    check(
        "desc",
        seed,
        &[
            "SELECT * FROM d WHERE x > 'e'",
            "SELECT * FROM d WHERE x >= 'e'",
            "SELECT * FROM d WHERE x < 'e'",
            "SELECT * FROM d WHERE x BETWEEN 'c' AND 'h'",
            "SELECT * FROM d WHERE x = 'e'",
            "SELECT * FROM d ORDER BY x",
            "SELECT * FROM d ORDER BY x DESC",
            "SELECT * FROM d WHERE x > 'e' ORDER BY x",
            "SELECT * FROM d WHERE x > 'e' ORDER BY x DESC",
            "SELECT x, y FROM d WHERE x > 'e'",
            "SELECT x, y FROM d WHERE x > 'e' ORDER BY x DESC",
            "SELECT * FROM d ORDER BY x DESC, y",
            "SELECT * FROM d WHERE x = 'e' ORDER BY y DESC",
        ],
    );
}

#[test]
fn grouping_distinct_and_partial_order_prefix_plans_match_the_oracle() {
    let seed = "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c);\
        INSERT INTO t SELECT value, value%100, value%50, value FROM generate_series(1,300);\
        CREATE INDEX ia ON t(a);\
        CREATE INDEX ib ON t(b);\
        CREATE INDEX iab ON t(a, b);\
        ANALYZE;";
    check(
        "grouping",
        seed,
        &[
            "SELECT DISTINCT b FROM t ORDER BY b",
            "SELECT DISTINCT a FROM t",
            "SELECT DISTINCT a, b FROM t",
            "SELECT b, count(*) FROM t GROUP BY b",
            "SELECT b, count(*) FROM t GROUP BY b ORDER BY b",
            "SELECT a, b, count(*) FROM t GROUP BY a, b",
            "SELECT * FROM t WHERE a=1 ORDER BY b DESC, c",
            "SELECT * FROM t WHERE b=1 ORDER BY a",
            "SELECT * FROM t ORDER BY b, a",
            "SELECT * FROM t ORDER BY b DESC",
            "SELECT a FROM t",
            "SELECT * FROM t WHERE a=1",
        ],
    );
}

#[test]
fn partial_indexes_are_used_only_when_the_filter_matches() {
    let seed = "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
        INSERT INTO t SELECT value, value%100, value%10 FROM generate_series(1,300);\
        CREATE INDEX ia_pos ON t(a) WHERE a > 50;\
        CREATE INDEX ib_eq ON t(b) WHERE b = 1;\
        ANALYZE;";
    check(
        "partial",
        seed,
        &[
            "SELECT * FROM t WHERE a=60",
            "SELECT * FROM t WHERE a>60",
            "SELECT * FROM t WHERE a>50",
            "SELECT * FROM t WHERE a>50 AND a>60",
            "SELECT * FROM t WHERE a=60 AND a>50",
            "SELECT * FROM t WHERE a=10",
            "SELECT * FROM t WHERE a>60 AND b=2",
            "SELECT * FROM t WHERE b=1",
            "SELECT * FROM t WHERE b=2",
            "SELECT * FROM t WHERE b=1 AND a=2",
            "SELECT a FROM t WHERE a>50 ORDER BY a",
            "SELECT count(*) FROM t WHERE a>50",
        ],
    );
}

#[test]
fn partial_indexes_are_maintained_by_dml() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("partial-dml");
    let oracle_db = db.with_extension("oracle.db");
    sqlite3(&db, "PRAGMA user_version=0;");
    let statements = [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b)",
        "INSERT INTO t SELECT value, value%100, value%10 FROM generate_series(1,50)",
        "CREATE INDEX ia_pos ON t(a) WHERE a>25",
        "INSERT INTO t VALUES (51,30,1),(52,10,2)",
        "UPDATE t SET a=40 WHERE id=1",
        "DELETE FROM t WHERE id=2",
        "ANALYZE",
    ];
    {
        let mut pager = Pager::open_rw(&db).expect("failed to open the database");
        for statement in statements {
            executor::execute(&mut pager, statement)
                .unwrap_or_else(|error| panic!("statement failed: {error}\nSQL: {statement}"));
        }
    }
    sqlite3(&oracle_db, &format!("{};", statements.join(";")));

    for query in [
        "SELECT * FROM t WHERE a>25",
        "SELECT count(*) FROM t WHERE a>25",
        "SELECT * FROM t WHERE a>25 AND b=1",
        "SELECT * FROM t WHERE a=30",
        "SELECT id, a FROM t ORDER BY id",
    ] {
        assert_eq!(
            ours(&db, query),
            sqlite3(&oracle_db, query).trim_end(),
            "query: {query}"
        );
        assert_eq!(
            our_details(&db, query),
            oracle_details(&oracle_db, query),
            "plan: {query}"
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
