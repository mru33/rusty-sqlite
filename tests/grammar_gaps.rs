//! Differential grammar tests against the reference SQLite CLI in `no rust/`.
//!
//! Three groups:
//! - `SUPPORTED`: both engines run the script and render identical rows.
//! - `DEFERRED`: the reference accepts the grammar; ours must at least parse it
//!   and fail with a non-syntax error while the feature is not implemented.
//! - `REJECTED`: both engines reject the script.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> (bool, String) {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

fn ours(db: &Path, sql: &str) -> Result<String, Error> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql)?;
    Ok(results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-grammar-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let oracle_db = dir.join("oracle.db");
    let ours_db = dir.join("ours.db");
    for db in [&oracle_db, &ours_db] {
        let _ = fs::remove_file(db);
        // Make a valid, empty database file so both engines can open it.
        let _ = Command::new(SQLITE3)
            .arg(db)
            .arg("CREATE TABLE _seed(x); DROP TABLE _seed;")
            .output();
    }
    (oracle_db, ours_db)
}

/// Scripts both engines run, whose rendered rows must match.
const SUPPORTED: &[&str] = &[
    "CREATE TABLE t AS SELECT 1 AS a, 'x' AS b; SELECT * FROM t; \
     SELECT sql FROM sqlite_schema WHERE name='t';",
    "VALUES (1,2),(3,4);",
    "SELECT 1 UNION VALUES (2);",
    "WITH c AS (VALUES (1)) SELECT * FROM c;",
    "CREATE VIEW v AS SELECT 1 UNION SELECT 2; SELECT * FROM v ORDER BY 1;",
    "CREATE TABLE t(a); CREATE INDEX i ON t(a) WHERE a>0; \
     SELECT name FROM sqlite_schema WHERE type='index' AND name='i';",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1); \
     WITH c AS (SELECT 2) INSERT INTO t SELECT * FROM c; \
     SELECT * FROM t ORDER BY a;",
    "CREATE TABLE a(x); INSERT INTO a VALUES(0); \
     CREATE TABLE b(y); INSERT INTO b VALUES(1),(2); \
     UPDATE a SET x=b.y FROM b; SELECT x FROM a;",
    "CREATE TABLE t(x,y); INSERT INTO t VALUES(0,0); \
     UPDATE t SET (x,y)=(SELECT 2,3); SELECT x,y FROM t;",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2); \
     SELECT 1 IN t; SELECT 3 IN t;",
    "SELECT (1,2) IN ((1,2),(3,4)), (1,5) IN ((1,2),(3,4));",
    "SELECT * FROM generate_series(1,3); SELECT * FROM generate_series(1,5,2);",
    "SELECT 'abc' GLOB 'a*', 'abc' GLOB 'A*', 'abc' GLOB '[a-c]bc';",
    "SELECT count(*) FILTER (WHERE a>0) FROM (SELECT 1 a UNION ALL SELECT -1);",
    "SELECT group_concat(a ORDER BY a) FROM (SELECT 2 a UNION ALL SELECT 1);",
    "SELECT 1 & 3, 1 | 3, 1 << 2, 8 >> 2, ~5;",
    "SELECT x FROM (SELECT NULL x UNION ALL SELECT 1) \
     ORDER BY x DESC NULLS FIRST;",
    "SELECT t.* FROM (SELECT 1 a, 2 b) t;",
    "SELECT 1 AS 'x';",
    "CREATE TABLE t1(a); CREATE TABLE t2(a); \
     SELECT count(*) FROM (t1 JOIN t2 ON 1);",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1); \
     REPLACE INTO t VALUES(2); SELECT * FROM t ORDER BY a;",
    "BEGIN IMMEDIATE; SELECT 1; END;",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1); \
     CREATE TRIGGER tr AFTER INSERT ON t BEGIN REPLACE INTO t VALUES(9); END; \
     INSERT INTO t VALUES(3); SELECT * FROM t ORDER BY a;",
    "CREATE TABLE t(a); CREATE INDEX i ON t(a); SELECT * FROM t INDEXED BY i;",
    "REINDEX;",
    "CREATE TABLE t(a); CREATE INDEX i ON t(a); REINDEX t; REINDEX i; REINDEX main.i;",
    "WITH c AS MATERIALIZED (SELECT 1) SELECT * FROM c;",
    "WITH c AS NOT MATERIALIZED (SELECT 1) SELECT * FROM c;",
    "CREATE TABLE t(a); INSERT INTO t AS x VALUES(1); SELECT * FROM t;",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1); \
     UPDATE t AS x SET a=x.a+1; SELECT * FROM t;",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1); \
     DELETE FROM t AS x WHERE x.a=1; SELECT count(*) FROM t;",
    "CREATE VIEW v AS VALUES(1),(2); SELECT * FROM v;",
    "WITH RECURSIVE c(n) AS (VALUES(1) UNION ALL SELECT n*2 FROM c WHERE n < 10) \
     SELECT * FROM c;",
    "SELECT group_concat(DISTINCT a ORDER BY a DESC) \
     FROM (SELECT 1 a UNION ALL SELECT 2 UNION ALL SELECT 1);",
    "SELECT x, rank() OVER (ORDER BY x NULLS FIRST) \
     FROM (SELECT NULL x UNION ALL SELECT 1);",
];

/// The reference accepts these; ours must parse them and report a clear
/// non-syntax error until the feature lands.
const DEFERRED: &[&str] = &[
    "CREATE TEMP TABLE t(a);",
    "CREATE TEMP VIEW v AS SELECT 1;",
    "EXPLAIN SELECT 1;",
    "EXPLAIN QUERY PLAN SELECT 1;",
    "ANALYZE;",
    "SELECT '{\"a\":1}' -> 'a';",
    "SELECT '{\"a\":1}' ->> 'a';",
    "SELECT 'a' REGEXP 'a';",
    "CREATE VIRTUAL TABLE v USING fts5(a);",
];

/// Both engines reject these.
const REJECTED: &[&str] = &[
    "CREATE TABLE t(a); SELECT * FROM t ON 1;",
    "CREATE TABLE t(a); SELECT * FROM t USING(a);",
    "PRAGMA foo=x'00';",
    "CREATE TABLE t(a); SELECT * FROM t INDEXED BY nope;",
    "REINDEX nope;",
    "CREATE TABLE t(a); INSERT INTO t VALUES(1) RETURNING t.*;",
];

#[test]
fn supported_grammar_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut failures = Vec::new();
    for (index, script) in SUPPORTED.iter().enumerate() {
        let (oracle_db, ours_db) = setup(&format!("supported-{index}"));
        let (ok, expected) = oracle(&oracle_db, script);
        assert!(ok, "reference rejected supported script: {script}");
        match ours(&ours_db, script) {
            Ok(actual) if actual.trim_end() == expected.trim_end() => {}
            Ok(actual) => failures.push(format!(
                "script: {script}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            )),
            Err(error) => failures.push(format!("script: {script}\n  ours: error: {error}")),
        }
        let _ = fs::remove_dir_all(oracle_db.parent().unwrap());
    }
    assert!(
        failures.is_empty(),
        "grammar mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn deferred_grammar_parses() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut failures = Vec::new();
    for (index, script) in DEFERRED.iter().enumerate() {
        let (oracle_db, ours_db) = setup(&format!("deferred-{index}"));
        let (ok, _) = oracle(&oracle_db, script);
        assert!(ok, "reference rejected deferred script: {script}");
        if let Err(Error::Syntax { message, .. }) = ours(&ours_db, script) {
            failures.push(format!(
                "script: {script}\n  parsed as a syntax error: {message}"
            ));
        }
        let _ = fs::remove_dir_all(oracle_db.parent().unwrap());
    }
    assert!(
        failures.is_empty(),
        "deferred grammar not parsed:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn rejected_grammar_is_rejected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut failures = Vec::new();
    for (index, script) in REJECTED.iter().enumerate() {
        let (oracle_db, ours_db) = setup(&format!("rejected-{index}"));
        let (ok, _) = oracle(&oracle_db, script);
        assert!(!ok, "reference accepted rejected script: {script}");
        if ours(&ours_db, script).is_ok() {
            failures.push(format!("script: {script}\n  ours accepted it"));
        }
        let _ = fs::remove_dir_all(oracle_db.parent().unwrap());
    }
    assert!(
        failures.is_empty(),
        "grammar not rejected:\n{}",
        failures.join("\n\n")
    );
}

/// Statements whose engine error message must match the reference exactly.
const MESSAGES: &[&str] = &[
    "BEGIN; BEGIN;",
    "COMMIT;",
    "ROLLBACK;",
    "ROLLBACK TO nope;",
    "CREATE TABLE t(a) WITHOUT ROWID;",
    "CREATE TABLE t(a PRIMARY KEY AUTOINCREMENT);",
    "CREATE TABLE t(a CHECK (b > 0));",
    "CREATE TABLE t(a); CREATE TRIGGER tr AFTER INSERT ON t BEGIN END;",
];

/// The engine message inside the reference CLI's error output.
fn oracle_error(db: &Path, sql: &str) -> Option<String> {
    let output = Command::new(SQLITE3).arg(db).arg(sql).output().unwrap();
    if output.status.success() {
        return None;
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .find_map(|line| {
            line.split_once("argument: ")
                .map(|(_, rest)| rest.trim().to_owned())
        })
        .or_else(|| Some(text.trim().to_owned()))
}

#[test]
fn error_messages_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut failures = Vec::new();
    for (index, sql) in MESSAGES.iter().enumerate() {
        let (oracle_db, ours_db) = setup(&format!("messages-{index}"));
        let expected = oracle_error(&oracle_db, sql).expect("reference accepted the statement");
        let actual = ours(&ours_db, sql)
            .expect_err("ours accepted the statement")
            .to_string();
        if actual != expected {
            failures.push(format!(
                "sql: {sql}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
        let _ = fs::remove_dir_all(oracle_db.parent().unwrap());
    }
    assert!(
        failures.is_empty(),
        "message mismatches:\n{}",
        failures.join("\n\n")
    );
}
