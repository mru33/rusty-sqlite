//! Differential aggregate edge cases against the reference SQLite CLI.
//!
//! The schema mixes integers, reals, text, blobs and NULLs across typed and
//! typeless columns, so every aggregate sees a spread of storage classes.
//! Each query runs in our engine and in the official `sqlite3`; when both
//! sides fail the case only asserts that both failed.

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

/// The oracle's output, or its error message when the CLI exits non-zero.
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

/// Our engine's rendered rows, or the error message when it rejects the SQL.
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-agg-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

const SCHEMA: &str = "\
    CREATE TABLE a(i INTEGER, r REAL, t TEXT, b BLOB, n);\
    INSERT INTO a VALUES\
        (1, 1.5, 'apple', x'41', 1),\
        (2, 2.5, 'banana', x'42', 2.0),\
        (-3, -0.5, '12', x'7a', '12'),\
        (NULL, NULL, 'abc', NULL, 'abc'),\
        (4, 4.0, NULL, x'7f', x'5a'),\
        (2, 2.0, 'Apple', x'', NULL),\
        (NULL, 0.0, '', NULL, 0);\
    CREATE TABLE ov(x INTEGER);\
    INSERT INTO ov VALUES (9223372036854775807), (1);\
    CREATE TABLE ovr(x);\
    INSERT INTO ovr VALUES (9223372036854775807), (1), (1.0);\
    CREATE TABLE big(x INTEGER);\
    INSERT INTO big VALUES (9007199254740993), (1);\
    CREATE TABLE prec(x REAL);\
    INSERT INTO prec VALUES (1e16), (3.0), (-1e16);\
    CREATE TABLE c(v TEXT);\
    INSERT INTO c VALUES ('B'), ('a'), ('a '), (NULL), ('A');\
    CREATE TABLE nc(v TEXT COLLATE NOCASE);\
    INSERT INTO nc VALUES ('B'), ('a'), ('A');\
    CREATE TABLE empty(i INTEGER, t TEXT);\
    CREATE TABLE allnull(v);\
    INSERT INTO allnull VALUES (NULL), (NULL);";

fn setup_aggregate() -> PathBuf {
    let db = setup("aggregate");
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
    // count: star vs column vs DISTINCT, NULLs and mixed types.
    "SELECT count(*), count(n), count(DISTINCT n) FROM a",
    "SELECT count(i), count(r), count(t), count(b) FROM a",
    "SELECT count(DISTINCT i), count(DISTINCT t), count(DISTINCT b) FROM a",
    "SELECT count(*) FROM a WHERE 0",
    "SELECT count(n), count(DISTINCT n) FROM a WHERE 0",
    // sum: mixed int/real, text, DISTINCT, empty and all-NULL inputs.
    "SELECT sum(i), typeof(sum(i)) FROM a",
    "SELECT sum(n), typeof(sum(n)) FROM a",
    "SELECT sum(DISTINCT n), typeof(sum(DISTINCT n)) FROM a",
    "SELECT sum(DISTINCT i), typeof(sum(DISTINCT i)) FROM a",
    "SELECT sum(i) FROM a WHERE 0",
    "SELECT sum(i), typeof(sum(i)) FROM empty",
    "SELECT sum(v), typeof(sum(v)) FROM allnull",
    "SELECT sum('abc'), typeof(sum('abc'))",
    "SELECT sum('12'), typeof(sum('12'))",
    "SELECT sum(t), typeof(sum(t)) FROM a",
    "SELECT sum(r), typeof(sum(r)) FROM a",
    // total: always REAL, 0.0 on empty, overflow-safe.
    "SELECT total(n), typeof(total(n)) FROM a",
    "SELECT total(i), typeof(total(i)) FROM a",
    "SELECT total(DISTINCT n), typeof(total(DISTINCT n)) FROM a",
    "SELECT total(i) FROM empty",
    "SELECT total(v), typeof(total(v)) FROM allnull",
    "SELECT total(x) FROM ov",
    "SELECT total('abc'), typeof(total('abc'))",
    "SELECT total(t), typeof(total(t)) FROM a",
    // avg: always REAL, NULL on empty, text values.
    "SELECT avg(i), typeof(avg(i)) FROM a",
    "SELECT avg(n), typeof(avg(n)) FROM a",
    "SELECT avg(DISTINCT n), typeof(avg(DISTINCT n)) FROM a",
    "SELECT avg(i) FROM empty",
    "SELECT avg(v), typeof(avg(v)) FROM allnull",
    "SELECT avg('abc'), typeof(avg('abc'))",
    "SELECT avg('12'), typeof(avg('12'))",
    "SELECT avg(t), typeof(avg(t)) FROM a",
    // min/max: storage-class order, NULLs ignored, empty and DISTINCT.
    "SELECT min(n), max(n) FROM a",
    "SELECT min(i), max(i), min(t), max(t), min(b), max(b) FROM a",
    "SELECT min(n), max(n) FROM a WHERE 0",
    "SELECT min(v), max(v) FROM allnull",
    "SELECT min(DISTINCT n), max(DISTINCT n) FROM a",
    // group_concat: separators, NULLs, empty input and ordering.
    "SELECT group_concat(t) FROM a",
    "SELECT group_concat(t, ' | ') FROM a",
    "SELECT group_concat(t, '') FROM a",
    "SELECT group_concat(n) FROM a",
    "SELECT group_concat(n, '-') FROM a",
    "SELECT group_concat(DISTINCT t) FROM a",
    "SELECT group_concat(t) FROM a WHERE 0",
    "SELECT group_concat(v) FROM allnull",
    "SELECT group_concat(i), group_concat(t, '-') FROM empty",
    "SELECT group_concat(i) FROM (SELECT i FROM a WHERE i IS NOT NULL ORDER BY i DESC)",
    "SELECT group_concat(t) FROM (SELECT t FROM a WHERE t IS NOT NULL ORDER BY t)",
    // group_concat: the separator is the second argument of each row, and a
    // NULL separator adds nothing. Subqueries keep these on the scalar path.
    "SELECT group_concat(t, i) FROM (SELECT * FROM a)",
    "SELECT group_concat(t, i) FROM a",
    "SELECT group_concat(t, n) FROM (SELECT * FROM a)",
    "SELECT group_concat(x, s) FROM (SELECT 'a' AS x, '-' AS s UNION ALL SELECT 'b', NULL UNION ALL SELECT 'c', '+')",
    "SELECT group_concat(x, s) FROM (SELECT NULL AS x, '-' AS s UNION ALL SELECT 'b', '+')",
    "SELECT group_concat(t, ' | ') FROM (SELECT * FROM a)",
    // sum: overflow only errors while no REAL has arrived, and an integral
    // REAL keeps sum() REAL.
    "SELECT sum(x), typeof(sum(x)) FROM ovr",
    "SELECT sum(x), typeof(sum(x)) FROM (SELECT 9223372036854775807 AS x UNION ALL SELECT 1 UNION ALL SELECT 1.0)",
    "SELECT sum(x), typeof(sum(x)) FROM (SELECT 1.0 AS x UNION ALL SELECT 9223372036854775807 UNION ALL SELECT 1)",
    "SELECT sum(x), typeof(sum(x)) FROM (SELECT 2.0 AS x)",
    // avg/total: compensated summation and an exact integer total before the
    // division, and no overflow error.
    "SELECT sum(x), avg(x), total(x) FROM prec",
    "SELECT avg(x), total(x) FROM (SELECT 1e16 AS x UNION ALL SELECT 3.0 UNION ALL SELECT -1e16)",
    "SELECT sum(x), avg(x), total(x) FROM (SELECT 0.1 AS x UNION ALL SELECT 0.2 UNION ALL SELECT 0.3)",
    "SELECT avg(x), total(x) FROM big",
    "SELECT avg(x), total(x), typeof(total(x)) FROM ov",
    // min/max: the argument collation (explicit or declared) decides text order.
    "SELECT min(v), max(v) FROM (SELECT * FROM c)",
    "SELECT min(v COLLATE NOCASE), max(v COLLATE NOCASE) FROM (SELECT * FROM c)",
    "SELECT min(v COLLATE RTRIM), max(v COLLATE RTRIM) FROM (SELECT * FROM c)",
    "SELECT min(v), max(v) FROM nc ORDER BY 1",
    "SELECT min(v COLLATE NOCASE), max(v) FROM (SELECT * FROM c)",
    // GROUP BY: groups come out in key order, not first-seen order.
    "SELECT n, count(*) FROM (SELECT * FROM a) GROUP BY n",
    "SELECT t, count(*) FROM (SELECT * FROM a) GROUP BY t",
    "SELECT i % 2, count(*) FROM (SELECT * FROM a) GROUP BY i % 2",
    "SELECT i, count(*), sum(r) FROM (SELECT * FROM a) GROUP BY i",
    // Bare columns beside a single min/max follow the extremum row.
    "SELECT i, min(r) || t FROM a GROUP BY i ORDER BY i",
    "SELECT i, t || min(r) FROM a GROUP BY i ORDER BY i",
    "SELECT i, max(r) || t || count(*) FROM a GROUP BY i ORDER BY i",
    // GROUP BY on expressions, HAVING, and grouping keys.
    "SELECT i, count(*) FROM a GROUP BY i ORDER BY i",
    "SELECT n, count(*), sum(i) FROM a GROUP BY n ORDER BY n",
    "SELECT i % 2, count(*), sum(i) FROM a GROUP BY i % 2 ORDER BY 1",
    "SELECT t, count(*) FROM a GROUP BY t HAVING count(*) > 1 ORDER BY t",
    "SELECT i, count(*) AS c FROM a GROUP BY i HAVING c > 1 ORDER BY i",
    "SELECT typeof(n), count(*) FROM a GROUP BY typeof(n) ORDER BY 1",
    // Bare columns next to min/max: SQLite picks the row of the extremum.
    "SELECT i, min(r) FROM a GROUP BY i ORDER BY i",
    "SELECT i, max(n), t FROM a GROUP BY i ORDER BY i",
    // Empty group with GROUP BY (no rows) vs without (one row).
    "SELECT t, count(*) FROM a WHERE 0 GROUP BY t",
    "SELECT count(*), sum(i), avg(i), total(i), min(i), max(i) FROM a WHERE 0",
    // Aggregates inside expressions.
    "SELECT sum(i) + count(*) FROM a",
    "SELECT sum(i) * 2 - count(n) FROM a",
    "SELECT count(*) + 1, sum(i) / count(*) FROM a",
    "SELECT abs(sum(i)), typeof(sum(i) + 0.0) FROM a",
    "SELECT coalesce(sum(i), -1) FROM empty",
    "SELECT max(i) - min(i) FROM a",
];

/// Statements the reference rejects; both engines must fail on each.
const ERROR_QUERIES: &[&str] = &[
    // Integer overflow in sum().
    "SELECT sum(x), typeof(sum(x)) FROM ov",
    // Aggregates in WHERE.
    "SELECT i FROM a WHERE count(*) > 0",
    "SELECT i FROM a WHERE sum(i) > 0",
    // Nested aggregates.
    "SELECT count(count(*)) FROM a",
    "SELECT sum(max(i)) FROM a",
];

#[test]
fn aggregate_queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_aggregate();
    let mut failures = Vec::new();

    for query in QUERIES {
        let expected = oracle(&db, query);
        let actual = ours(&db, query);
        let mismatch = match (&actual, &expected) {
            (Ok(actual), Ok(expected)) => actual.trim_end() != expected.trim_end(),
            (Err(_), Err(_)) => false,
            _ => true,
        };
        if mismatch {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    for query in ERROR_QUERIES {
        let expected = oracle(&db, query);
        let actual = ours(&db, query);
        assert!(
            expected.is_err(),
            "reference accepted {query}: {expected:?}"
        );
        assert!(actual.is_err(), "our engine accepted {query}: {actual:?}");
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}
