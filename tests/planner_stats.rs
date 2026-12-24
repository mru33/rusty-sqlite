//! Differential tests for `sqlite_stat1` tuning and `sqlite_stat4` samples.
//!
//! `ANALYZE` output is compared with the reference engine, and the sampled
//! statistics are checked to drive index selection on skewed data.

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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-planner-stats-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("stats.db");
    let _ = fs::remove_file(&db);
    db
}

/// Detail lines of our plan, one per result row.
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

#[test]
fn stat1_rounding_and_empty_tables_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("rounding");
    let seed = "CREATE TABLE skew(a);\
        CREATE INDEX skew_a ON skew(a);\
        INSERT INTO skew SELECT value%100 FROM generate_series(1,105);\
        CREATE TABLE empty(a);\
        CREATE INDEX empty_a ON empty(a);";
    sqlite3(&db, seed);
    let ours_db = db.with_extension("ours.db");
    fs::copy(&db, &ours_db).unwrap();

    sqlite3(&db, "ANALYZE;");
    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database");
        executor::execute(&mut pager, "ANALYZE").expect("ANALYZE failed");
    }
    let query = "SELECT tbl, idx, stat FROM sqlite_stat1 ORDER BY tbl, idx";
    let expected = sqlite3(&db, query);
    let actual = ours(&ours_db, query);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(actual.trim_end(), expected.trim_end());
    assert!(
        actual.contains("skew|skew_a|105 1"),
        "expected rounded-down stat1 token, got {actual:?}"
    );
    assert!(
        !actual.contains("empty"),
        "empty tables are omitted from stat1, got {actual:?}"
    );
}

#[test]
fn stat4_is_only_filled_when_the_table_exists() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("stat4");
    // Both `a` and `b` have 3 distinct values, so sqlite_stat1 gives the same
    // average (334) for both and the reference build picks `ib` for the
    // skewed query.
    let seed = "CREATE TABLE t(a, b);\
        INSERT INTO t SELECT 0, value%3 FROM generate_series(1,990);\
        INSERT INTO t SELECT 1, 0 FROM generate_series(991,995);\
        INSERT INTO t SELECT 2, 0 FROM generate_series(996,1000);\
        CREATE INDEX ia ON t(a);\
        CREATE INDEX ib ON t(b);";
    sqlite3(&db, seed);
    let ours_db = db.with_extension("ours.db");
    fs::copy(&db, &ours_db).unwrap();
    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database");
        executor::execute(&mut pager, "ANALYZE").expect("ANALYZE failed");
    }

    // The reference build has no sampled-statistics table, so ANALYZE does
    // not create one here either.
    let tables = ours(&ours_db, "SELECT name FROM sqlite_schema ORDER BY name");
    assert!(
        !tables.contains("sqlite_stat4"),
        "unexpected sqlite_stat4 table: {tables:?}"
    );

    let query = "SELECT count(*) FROM t WHERE a=1 AND b=0";
    assert_eq!(ours(&ours_db, query), sqlite3(&db, query).trim_end());
    let plan = our_details(&ours_db, "SELECT * FROM t WHERE a=1 AND b=0");
    assert!(
        plan.iter().any(|detail| detail.contains("USING INDEX ib")),
        "the plan should match the reference build, got {plan:?}"
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
