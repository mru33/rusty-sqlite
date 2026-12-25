//! Differential test: result-column naming for expression projections.
//!
//! SQLite names an unnamed expression column from the expression text as it was
//! written, with no spaces around symbolic operators and spaces around word
//! operators. We compare our column names to the reference SQLite shell.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-projname-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Oracle column names for a query.
fn oracle_names(db: &Path, sql: &str) -> Vec<String> {
    let output = Command::new(SQLITE3)
        .arg("-json")
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8");
    let json = json.trim();
    if json.is_empty() || json == "[]" {
        return Vec::new();
    }
    let py = Command::new("python3")
        .arg("-c")
        .arg("import sys,json; d=json.loads(sys.argv[1]); print('\\0'.join(d[0].keys()) if d else '')")
        .arg(json)
        .output()
        .expect("failed to run python3");
    assert!(py.status.success(), "python parse failed");
    let out = String::from_utf8(py.stdout).unwrap();
    let out = out.trim_end_matches('\n');
    if out.is_empty() {
        return Vec::new();
    }
    out.split('\0').map(str::to_owned).collect()
}

fn our_names(db: &Path, sql: &str) -> Vec<String> {
    let mut pager = Pager::open(db).expect("open db");
    let results = executor::execute_all(&mut pager, sql).expect("execute sql");
    results
        .into_iter()
        .last()
        .map(|r| r.columns)
        .unwrap_or_default()
}

#[test]
fn binary_expression_column_names_match_oracle() {
    assert!(oracle_available(), "reference sqlite3 not found");

    let dir = temp_dir("binary");
    let oracle_db = dir.join("oracle.db");
    let our_db = dir.join("ours.db");
    let setup = "CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2);";

    let status = Command::new(SQLITE3)
        .arg(&oracle_db)
        .arg(setup)
        .status()
        .expect("failed to run the reference sqlite3");
    assert!(status.success(), "oracle setup failed");

    {
        let mut pager = Pager::open_or_create(&our_db).expect("open db");
        executor::execute_all(&mut pager, setup).expect("setup");
    }

    let cases = [
        "SELECT a+b, a-b, a*b, a/b, a||b FROM t;",
        "SELECT a=b, a!=b, a<b, a<=b, a>b, a>=b FROM t;",
        "SELECT a&b, a|b FROM t;",
        "SELECT a AND b, a OR b FROM t;",
        "SELECT a IS b, a IS NOT b FROM t;",
    ];

    for sql in cases {
        let oracle = oracle_names(&oracle_db, sql);
        let ours = our_names(&our_db, sql);
        assert_eq!(ours, oracle, "column name mismatch for: {sql}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
