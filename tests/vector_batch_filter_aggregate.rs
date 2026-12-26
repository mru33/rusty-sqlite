//! Differential test for vectorized batched execution against the reference
//! SQLite CLI.
//!
//! The query forces the scan/filter/project/aggregate path over more than one
//! 1024-row batch so selection vectors must preserve row identity across
//! batch boundaries.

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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-batch-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn filtered_aggregate_across_batch_boundaries_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} is not available");
        return;
    }
    let db = setup("agg");
    let create = "\
        CREATE TABLE t(id INTEGER, grp INTEGER, val INTEGER, note TEXT); \
        WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 2500) \
        INSERT INTO t \
        SELECT \
            n, \
            n % 7, \
            CASE WHEN n % 10 = 0 THEN NULL ELSE n END, \
            CASE WHEN n % 3 = 0 THEN 'fizz' WHEN n % 5 = 0 THEN 'buzz' ELSE NULL END \
        FROM c;";
    let out = Command::new(SQLITE3).arg(&db).arg(create).output().unwrap();
    assert!(out.status.success(), "oracle setup failed: {}", String::from_utf8_lossy(&out.stderr));

    let queries = [
        "SELECT count(*), sum(val), min(val), max(val) FROM t WHERE id > 1000",
        "SELECT grp, count(*), sum(val) FROM t WHERE val IS NOT NULL GROUP BY grp ORDER BY grp",
        "SELECT count(*) FROM t WHERE note = 'fizz' AND id BETWEEN 1020 AND 1030",
        "SELECT id, grp, val FROM t WHERE id IN (1, 1024, 1025, 2048, 2500) ORDER BY id",
        "SELECT sum(id) FROM t WHERE note IS NULL AND val IS NOT NULL",
    ];

    for sql in queries {
        let o = oracle(&db, sql).unwrap_or_else(|e| panic!("oracle failed for {sql}: {e}"));
        let m = ours(&db, sql).unwrap_or_else(|e| panic!("ours failed for {sql}: {e}"));
        assert_eq!(m.trim_end(), o.trim_end(), "mismatch for {sql}");
    }
}
