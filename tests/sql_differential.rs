//! Differential SQL tests against the reference SQLite CLI in `no rust/`.
//!
//! Each query runs in our engine and in the official `sqlite3`, and the
//! rendered list-mode output must match exactly.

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
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-sql-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn setup_select() -> PathBuf {
    let db = setup("select");
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT, c REAL, d TEXT);\
         INSERT INTO t VALUES\
             (1, 'hello', 1.5, NULL),\
             (2, 'world', -2.25, 'x'),\
             (3, NULL, NULL, 'tail'),\
             (4, 'Hello', 3.75, '');\
         CREATE TABLE u(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO u(v) VALUES ('a'), ('b'), ('c');",
    );
    db
}

const QUERIES: &[&str] = &[
    "SELECT * FROM t ORDER BY rowid",
    "SELECT a, b FROM t ORDER BY a",
    "SELECT a FROM t WHERE a > 1 ORDER BY a",
    "SELECT b FROM t WHERE b = 'hello'",
    "SELECT a + 1 FROM t ORDER BY a",
    "SELECT a * 2 - 1 FROM t ORDER BY a",
    "SELECT b || '!' FROM t ORDER BY a",
    "SELECT * FROM t WHERE c IS NULL ORDER BY rowid",
    "SELECT * FROM t WHERE c IS NOT NULL ORDER BY rowid",
    "SELECT a FROM t WHERE a BETWEEN 2 AND 3 ORDER BY a",
    "SELECT a FROM t WHERE a IN (1, 3) ORDER BY a",
    "SELECT b FROM t WHERE b LIKE 'h%' ORDER BY b",
    "SELECT b FROM t WHERE b NOT LIKE 'h%' ORDER BY rowid",
    "SELECT * FROM t ORDER BY b",
    "SELECT * FROM t ORDER BY c DESC, a",
    "SELECT * FROM t ORDER BY b LIMIT 2 OFFSET 1",
    "SELECT a FROM t LIMIT 2",
    "SELECT 1 + 2 * 3",
    "SELECT NULL = NULL, 1 = NULL, 1 IS NULL, NULL IS NULL, 1 IS 1.0",
    "SELECT 'a' < 'b', 2 < 'x', 1 = 1.0",
    "SELECT 7 / 2, 7 % 2, 7 / 2.0",
    "SELECT NOT 0, NOT NULL, 1 AND 0, 1 OR NULL, 0 AND NULL",
    "SELECT -2, +3, -'5'",
    "SELECT 1 + NULL",
    "SELECT * FROM u ORDER BY id",
    "SELECT v FROM u WHERE id = 2",
    "SELECT rowid FROM u ORDER BY rowid",
    "SELECT a AS x FROM t ORDER BY x DESC",
    "SELECT a, b FROM t ORDER BY 2, 1",
    "SELECT a, a * 2 FROM t ORDER BY a DESC LIMIT 2",
    "SELECT * FROM t WHERE b IS NOT NULL AND a > 1 ORDER BY a",
    "SELECT a FROM t WHERE NOT (a = 1) ORDER BY a",
    "SELECT 1 WHERE 1 = 1",
    "SELECT 0 WHERE 0",
    "SELECT NULL WHERE NULL",
];

#[test]
fn queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_select();
    let mut failures = Vec::new();

    for query in QUERIES {
        let expected = sqlite3(&db, query);
        let actual = ours(&db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn indexed_queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("indexed");
    let values: Vec<String> = (0..300)
        .map(|i| format!("({i}, 'name {i}', {i}.5)"))
        .collect();
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE t(a INTEGER, b TEXT, c REAL);\
             CREATE INDEX i_a ON t(a);\
             CREATE INDEX i_b ON t(b);\
             INSERT INTO t VALUES {};",
            values.join(", ")
        ),
    );

    let queries = [
        "SELECT * FROM t WHERE a = 5 ORDER BY rowid",
        "SELECT b FROM t WHERE b = 'name 7'",
        "SELECT a + 1 FROM t WHERE a = 42",
        "SELECT * FROM t WHERE a = 9999",
        "SELECT * FROM t WHERE a = 5 AND b LIKE 'name%' ORDER BY rowid",
        "SELECT * FROM t WHERE b = 'name 10' ORDER BY a",
        "SELECT * FROM t WHERE a IN (1, 2) ORDER BY a",
        "SELECT * FROM t WHERE a > 295 ORDER BY a",
    ];

    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(&db, query);
        let actual = ours(&db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "indexed differential mismatches:\n{}",
        failures.join("\n\n")
    );
}
