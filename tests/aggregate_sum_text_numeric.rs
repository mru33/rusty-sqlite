//! Differential test: sum/total must follow `sqlite3_value_numeric_type()`
//! for TEXT inputs (literal form decides REAL vs INTEGER), not NUMERIC
//! column affinity normalization.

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
        "rusty-sqlite-sum-text-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

const SCHEMA: &str = "\
    CREATE TABLE t(v);\
    INSERT INTO t VALUES ('1e5');\
    INSERT INTO t VALUES ('1.0');\
    INSERT INTO t VALUES ('  5  ');\
    INSERT INTO t VALUES ('100000');\
    INSERT INTO t VALUES ('2.5e2');\
    INSERT INTO t VALUES ('-3.0');\
    INSERT INTO t VALUES (NULL);\
    INSERT INTO t VALUES ('abc');\
    INSERT INTO t VALUES ('9');";

fn setup_db() -> PathBuf {
    let db = setup("numeric");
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
    "SELECT sum('1e5'), typeof(sum('1e5'))",
    "SELECT sum('1.0'), typeof(sum('1.0'))",
    "SELECT sum('  5  '), typeof(sum('  5  '))",
    "SELECT sum('100000'), typeof(sum('100000'))",
    "SELECT total('1e5'), typeof(total('1e5'))",
    "SELECT total('1.0'), typeof(total('1.0'))",
    "SELECT sum(v), typeof(sum(v)) FROM t",
    "SELECT total(v), typeof(total(v)) FROM t",
    "SELECT avg(v), typeof(avg(v)) FROM t",
    "SELECT sum(v), typeof(sum(v)) FROM (SELECT '2.0' AS v UNION ALL SELECT 3)",
    "SELECT sum(v), typeof(sum(v)) FROM (SELECT '2.0' AS v UNION ALL SELECT '3')",
    // Non-fully-numeric text uses prefix conversion and the real path.
    "SELECT sum('123abc'), typeof(sum('123abc'))",
    "SELECT sum('inf'), typeof(sum('inf'))",
    "SELECT sum('-inf'), typeof(sum('-inf'))",
];

#[test]
fn sum_text_numeric_type_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_db();
    for &sql in QUERIES {
        let oracle = oracle(&db, sql);
        let ours = ours(&db, sql);
        match (&oracle, &ours) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(
                    actual.trim_end(),
                    expected.trim_end(),
                    "aggregate numeric mismatch for {sql}\n  oracle: {expected:?}\n  ours:   {actual:?}"
                );
            }
            (Err(expected_err), Err(actual_err)) => {
                assert!(
                    !actual_err.trim().is_empty(),
                    "our engine failed silently for {sql} (oracle error: {expected_err})"
                );
            }
            (Ok(expected), Err(actual_err)) => {
                panic!("oracle accepted but our engine rejected {sql}\n  oracle: {expected:?}\n  ours error: {actual_err}");
            }
            (Err(expected_err), Ok(actual)) => {
                panic!("oracle rejected but our engine accepted {sql}\n  oracle error: {expected_err}\n  ours: {actual:?}");
            }
        }
    }
}
