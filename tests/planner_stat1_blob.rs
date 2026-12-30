//! Differential test: planner reads `sqlite_stat1` even when stat is stored as
//! a BLOB (or non-TEXT) value.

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
        "rusty-sqlite-planner-stat1-blob-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("stat1.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn eqp_uses_stats_when_stat_values_are_blobs() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("blob");
    // a is constant (unselective), b is unique (selective). With stats the
    // planner should pick ib. Storing stat as a BLOB must not make the stats
    // invisible (SQLite accepts BLOB/INT stat values).
    sqlite3(
        &db,
        "CREATE TABLE t(a,b);\
         CREATE INDEX ib ON t(b);\
         CREATE INDEX ia ON t(a);\
         WITH RECURSIVE cnt(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM cnt WHERE x<1000)\
         INSERT INTO t SELECT 1, x FROM cnt;\
         ANALYZE;\
         UPDATE sqlite_stat1 SET stat=CAST(stat AS BLOB);",
    );
    let query = "SELECT * FROM t WHERE a=1 AND b=500";
    let expected = oracle_details(&db, query);
    let actual = our_details(&db, query);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(actual, expected, "query: {query}");
}
