//! Differential tests for recursive common table expressions.
//!
//! Every query runs in our engine and in the reference `sqlite3` CLI from
//! `no rust/`, and the list-mode output (or the error message) must match.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager, storage::record::Value};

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

fn sqlite3_error(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        !output.status.success(),
        "sqlite3 unexpectedly accepted {sql:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.lines().next().unwrap_or_default().trim();
    stderr
        .split_once("argument: ")
        .map_or_else(|| stderr.to_owned(), |(_, message)| message.to_owned())
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    render(&result.rows)
}

fn ours_error(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(_) => panic!("our engine unexpectedly accepted {sql:?}"),
        Err(error) => error.to_string(),
    }
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A fresh database holding a small tree, created by the reference engine.
fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-recursive-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("rec.db");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, parent INT, label TEXT);\
         INSERT INTO t VALUES (1, NULL, 'root'), (2, 1, 'a'), (3, 1, 'b'),\
                              (4, 2, 'aa'), (5, 2, 'ab'), (6, 3, 'ba');",
    );
    db
}

const QUERIES: &[&str] = &[
    // Factorial.
    "WITH RECURSIVE fact(n, f) AS (SELECT 1, 1 UNION ALL SELECT n + 1, f * (n + 1) FROM fact WHERE n < 10) SELECT n, f FROM fact",
    // A tree walk joining the recursive table with a stored table.
    "WITH RECURSIVE tree(id, depth, path) AS (SELECT id, 0, label FROM t WHERE parent IS NULL UNION ALL SELECT t.id, tree.depth + 1, tree.path || '/' || t.label FROM t JOIN tree ON t.parent = tree.id) SELECT id, depth, path FROM tree ORDER BY id",
    // UNION terminates a cycle.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION SELECT (x + 1) % 3 FROM c) SELECT x FROM c",
    // UNION ALL with a LIMIT.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c LIMIT 6",
    // Multi-column rows.
    "WITH RECURSIVE c(x, y) AS (SELECT 1, 'a' UNION ALL SELECT x + 1, y || 'b' FROM c WHERE x < 4) SELECT x, y FROM c",
    // NULL propagates through the recursive row.
    "WITH RECURSIVE c(x) AS (SELECT NULL UNION ALL SELECT x FROM c WHERE x IS NULL LIMIT 3) SELECT x IS NULL FROM c",
    // Multiple setup arms.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION SELECT 2 UNION ALL SELECT x + 10 FROM c WHERE x < 30) SELECT x FROM c",
    // ORDER BY orders the queue, not the result.
    "WITH RECURSIVE c(x) AS (SELECT 1 AS x UNION ALL SELECT x * 2 FROM c WHERE x < 20 UNION ALL SELECT x + 1 FROM c WHERE x < 20 ORDER BY x DESC LIMIT 10) SELECT x FROM c",
    // UNION removes duplicate setup rows.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) SELECT x FROM c",
    // CTE-level LIMIT and OFFSET.
    "WITH RECURSIVE c(x) AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM c WHERE x < 10 LIMIT 3 OFFSET 2) SELECT x FROM c",
    // CTE-level ORDER BY plus LIMIT.
    "WITH RECURSIVE c(x) AS (SELECT 10 AS x UNION ALL SELECT x - 1 FROM c WHERE x > 0 ORDER BY x LIMIT 4) SELECT x FROM c",
    // The outer LIMIT stops an unbounded recursion.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c LIMIT 5",
    // The outer LIMIT with an offset.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c LIMIT 3 OFFSET 2",
    // UNION deduplicates numbers by value.
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION SELECT 1.0 FROM c WHERE x = 1) SELECT typeof(x), x FROM c",
    // UNION deduplicates text with the column collation.
    "WITH RECURSIVE c(x) AS (SELECT 'a' COLLATE NOCASE UNION SELECT 'A' FROM c WHERE x = 'a') SELECT x FROM c",
    // The RECURSIVE keyword is optional, like in SQLite.
    "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 4) SELECT x FROM c",
    // Recursive expressions still use the ordinary scalar-function and collation paths.
    "WITH RECURSIVE c(x) AS (SELECT 'a' UNION ALL SELECT upper(x) || 'a' FROM c WHERE x COLLATE NOCASE < 'AAA' LIMIT 4) SELECT x FROM c",
    // Recursive expansion can read a correlated outer scope.
    "SELECT id, (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < t.id) SELECT sum(x) FROM c) FROM t WHERE id <= 3 ORDER BY id",
    // Qualified names and nullable values use the recursive table's scope.
    "WITH RECURSIVE c(x, y) AS (VALUES(1, NULL) UNION ALL SELECT q.x + 1, coalesce(q.y, 'a') || q.x FROM c AS q WHERE q.x < 5) SELECT x, y FROM c",
    // Correlated scalar subqueries inside the recursive term see its current row.
    "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT (SELECT c.x + 1) FROM c WHERE c.x < 5) SELECT x FROM c",
    // Integer overflow follows SQLite's numeric promotion rules.
    "WITH RECURSIVE c(x) AS (VALUES(9223372036854775807) UNION ALL SELECT x + 1 FROM c LIMIT 2) SELECT typeof(x), x FROM c",
    // Queue rows containing owned values survive subsequent recursive expansions.
    "WITH RECURSIVE c(x, s) AS (VALUES(1, 'a') UNION ALL SELECT x+1, s||x FROM c WHERE x<7 LIMIT 4 OFFSET 2) SELECT x, s FROM c",
    // Deduplication retains values after the queued row is moved to output.
    "WITH RECURSIVE c(x) AS (VALUES('a') UNION SELECT x||'a' FROM c WHERE length(x)<5) SELECT x FROM c",
    // The row reaching the limit must not evaluate the recursive arm.
    "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT CASE WHEN x=3 THEN abs(-9223372036854775808) ELSE x+1 END FROM c LIMIT 3) SELECT x FROM c",
];

#[test]
fn recursive_queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("queries");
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

const ERROR_QUERIES: &[&str] = &[
    "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT CASE WHEN x=3 THEN abs(-9223372036854775808) ELSE x+1 END FROM c LIMIT 4) SELECT x FROM c",
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT no_such_function(x) FROM c WHERE 0) SELECT x FROM c",
    "WITH RECURSIVE c(x) AS (SELECT x + 1 FROM c) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x FROM c, c) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT (SELECT x FROM c)) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (\
         SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < (SELECT max(x) FROM c)\
     ) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT sum(x) FROM c) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (\
         SELECT 1 UNION ALL SELECT x + 1 FROM c GROUP BY x\
     ) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (\
         SELECT 1 UNION ALL SELECT row_number() OVER () FROM c\
     ) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (SELECT 1 INTERSECT SELECT x FROM c) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (SELECT 1 EXCEPT SELECT x FROM c) SELECT * FROM c",
    "WITH RECURSIVE c(x) AS (\
         SELECT 1 UNION ALL SELECT x + 1 FROM c UNION SELECT x + 2 FROM c\
     ) SELECT * FROM c",
    "WITH RECURSIVE c(a, b) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT * FROM c",
    "WITH RECURSIVE c(a) AS (SELECT 1, 2) SELECT * FROM c",
    "WITH c(x) AS (SELECT x FROM c) SELECT * FROM c",
];

#[test]
fn recursive_query_errors_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("errors");
    let mut failures = Vec::new();
    for query in ERROR_QUERIES {
        let expected = sqlite3_error(&db, query);
        let actual = ours_error(&db, query);
        if actual != expected {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential error mismatches:\n{}",
        failures.join("\n\n")
    );
}
