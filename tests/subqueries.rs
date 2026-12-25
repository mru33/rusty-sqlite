//! Subquery behaviour, differential against the reference SQLite CLI in
//! `no rust/` where one is available.
//!
//! The oracle-backed cases cover scalar, `IN`, row-value `IN`, correlated and
//! DML subqueries, `AND`/`OR` short-circuiting, and subqueries in a trigger
//! `WHEN` clause.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

const SETUP: &str = "\
CREATE TABLE t(a INTEGER, b TEXT);\
INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z');\
CREATE TABLE u(a INTEGER, b TEXT);\
INSERT INTO u VALUES (1, 'x'), (2, 'q');\
CREATE TABLE v(m INTEGER, n TEXT);\
INSERT INTO v VALUES (7, 'p'), (8, 'q');\
CREATE TABLE w(z INTEGER);\
INSERT INTO w VALUES (5);";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-subqueries-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

/// Runs SQL through the reference CLI on stdin, returning stdout and stderr.
/// The CLI keeps going after a failed statement, like an interactive session.
fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    (
        String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs a script through our engine, returning the rendered rows or the error.
fn ours_script(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).map_err(|error| error.to_string())?;
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|error| error.to_string())
}

/// Runs the same script through both engines and compares the outcome: both
/// must succeed with the same rows, or both must fail. Each call gets its own
/// pair of database files so cases never share state.
fn check_script(dir: &Path, name: &str, sql: &str, failures: &mut Vec<String>) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let case = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (expected, stderr) = sqlite3_stdin(&dir.join(format!("ref-{name}-{case}.db")), sql);
    let actual = ours_script(&dir.join(format!("ours-{name}-{case}.db")), sql);
    match (stderr.trim().is_empty(), actual) {
        (true, Ok(actual)) => {
            if actual.trim_end() != expected.trim_end() {
                failures.push(format!(
                    "{name}: {sql}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
                ));
            }
        }
        (false, Err(_)) => {}
        (true, Err(error)) => {
            failures.push(format!("{name}: {sql}\n  ours failed: {error}"));
        }
        (false, Ok(actual)) => {
            failures.push(format!(
                "{name}: {sql}\n  ours:   {actual:?}\n  sqlite error: {}",
                stderr.trim_end()
            ));
        }
    }
}

fn check_queries(name: &str, queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let mut failures = Vec::new();
    for query in queries {
        let sql = format!("{SETUP}{query};");
        check_script(&dir, name, &sql, &mut failures);
    }
    let _ = fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "subquery mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn scalar_and_correlated_subqueries_match_the_oracle() {
    check_queries(
        "scalar",
        &[
            "SELECT (SELECT max(a) FROM t)",
            "SELECT (SELECT a FROM t LIMIT 1) + 1",
            "SELECT (SELECT b FROM t WHERE a = 2)",
            "SELECT (SELECT a FROM t WHERE 0)",
            "SELECT (SELECT count(*) FROM t)",
            "SELECT (SELECT sum(a) FROM t)",
            "SELECT a, (SELECT count(*) FROM u WHERE u.a <= t.a) FROM t ORDER BY a",
            "SELECT a FROM t WHERE a = (SELECT min(a) FROM t)",
            "WITH c AS (SELECT a FROM t) SELECT (SELECT max(a) FROM c)",
        ],
    );
}

#[test]
fn in_and_exists_subqueries_match_the_oracle() {
    check_queries(
        "in",
        &[
            "SELECT a FROM t WHERE a IN (SELECT a FROM u) ORDER BY a",
            "SELECT a FROM t WHERE a NOT IN (SELECT a FROM u) ORDER BY a",
            "SELECT 1 IN (SELECT a FROM u)",
            "SELECT 1 NOT IN (SELECT a FROM u WHERE 0)",
            "SELECT (1, 2) IN (SELECT a, b FROM u)",
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a) ORDER BY a",
            "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.a = t.a) ORDER BY a",
            // EXISTS ignores the subquery's column count and only needs a row.
            "SELECT EXISTS (SELECT 1, 2)",
            "SELECT EXISTS (SELECT 1 FROM u WHERE 0)",
            "SELECT EXISTS (SELECT * FROM t, u)",
            "SELECT EXISTS (SELECT 1 FROM u ORDER BY t.a)",
            "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u ORDER BY t.a) ORDER BY a",
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u GROUP BY t.a) ORDER BY a",
            // Row-value IN over a compound subquery.
            "SELECT (1, 'x') IN (SELECT a, b FROM u UNION ALL SELECT 1, 'x')",
            "SELECT (1, 'x') IN (SELECT a, b FROM u UNION SELECT 1, 'x')",
        ],
    );
}

#[test]
fn dml_subqueries_match_the_oracle() {
    check_queries(
        "dml",
        &[
            "CREATE TABLE d(a, b);\
             INSERT INTO d SELECT (SELECT a FROM t LIMIT 1), (SELECT b FROM t LIMIT 1);\
             SELECT * FROM d",
            "CREATE TABLE d(a, b); INSERT INTO d VALUES (1, 'x');\
             UPDATE d SET a = (SELECT a FROM t WHERE b = 'y');\
             SELECT * FROM d",
            "CREATE TABLE d(a, b); INSERT INTO d VALUES (1, 'x');\
             UPDATE d SET b = (SELECT b FROM u WHERE u.a = d.a);\
             SELECT * FROM d",
            "CREATE TABLE d(a, b); INSERT INTO d VALUES (1, 'x');\
             INSERT INTO d VALUES (1, 'x') ON CONFLICT DO UPDATE \
                 SET b = (SELECT b FROM u WHERE u.a = excluded.a);\
             SELECT * FROM d",
            // Row-value comparisons in DML predicates.
            "CREATE TABLE d(a, b); INSERT INTO d VALUES (1, 'x'), (3, 'r');\
             UPDATE d SET b = 'hit' WHERE (a, b) = (SELECT a, b FROM u);\
             SELECT * FROM d",
            "CREATE TABLE d(a, b); INSERT INTO d VALUES (1, 'x'), (3, 'r');\
             DELETE FROM d WHERE (a, b) = (SELECT a, b FROM u);\
             SELECT * FROM d",
            // A correlated row-value subquery sees the row being changed.
            "CREATE TABLE d(a, b); INSERT INTO d VALUES (1, 'x'), (3, 'r');\
             UPDATE d SET b = (SELECT b FROM u WHERE (a, b) = (d.a, d.b));\
             SELECT * FROM d",
        ],
    );
}

/// `AND`/`OR` short-circuit at run time, so a multi-column subquery on the
/// unreachable side is never evaluated by our engine. SQLite accepts the same
/// cases when the deciding operand is a foldable integer constant; the cases
/// where it does not fold are kept as error-parity checks.
#[test]
fn and_or_subquery_short_circuit_matches_the_oracle() {
    check_queries(
        "folding",
        &[
            "SELECT 1 OR (SELECT 1, 2)",
            "SELECT 0 AND (SELECT 1, 2)",
            "SELECT 1 OR (SELECT 1, 2 FROM t)",
            "SELECT 0 OR (SELECT 1, 2)",
            "SELECT 'abc' OR (SELECT 1, 2)",
            "SELECT NULL OR (SELECT 1, 2)",
            // The subquery is on the left: a constant right operand still
            // decides the result before the subquery runs.
            "SELECT (SELECT 1, 2) OR 1",
            "SELECT (SELECT 1, 2) AND 0",
            "SELECT (SELECT 1, 2) OR 2",
            "SELECT (SELECT 1, 2) OR (1)",
            "SELECT (SELECT 1, 2) OR 0",
            "SELECT (SELECT 1, 2) AND 1",
        ],
    );
}

/// Subqueries in a trigger `WHEN` clause run through the eager resolver. It
/// must keep accepting single-column subqueries and reject multi-column ones
/// (including on a non-folded `AND`/`OR` side or an unchosen `CASE` branch).
#[test]
fn trigger_when_subqueries_match_the_oracle() {
    check_queries(
        "trigger_folding",
        &[
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN 1 OR (SELECT a FROM t LIMIT 1) BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');\
             SELECT * FROM lg",
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN new.a IN (SELECT a FROM u) BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');\
             SELECT * FROM lg",
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN 0 OR (SELECT 1, 2) BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');\
             SELECT * FROM lg",
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN new.a OR (SELECT 1, 2) BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');\
             SELECT * FROM lg",
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN CASE WHEN 1 THEN 1 ELSE (SELECT 1, 2) END BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');\
             SELECT * FROM lg",
        ],
    );
}

/// A multi-column subquery is an arity error even when it returns no rows,
/// and the message matches SQLite's.
#[test]
fn multi_column_subquery_arity_is_rejected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("arity");
    let cases: &[(&str, &str)] = &[
        (
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN CASE WHEN 1 THEN 1 ELSE (SELECT 1, 2) END BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');",
            "sub-select returns 2 columns - expected 1",
        ),
        (
            "CREATE TABLE lg(y);\
             CREATE TRIGGER tr AFTER INSERT ON t WHEN new.a IN (SELECT a, b FROM u) BEGIN \
                 INSERT INTO lg VALUES (new.a); END;\
             INSERT INTO t VALUES (9, 'q');",
            "sub-select returns 2 columns - expected 1",
        ),
        (
            "SELECT 1 IN (SELECT 1, 2 WHERE 0);",
            "sub-select returns 2 columns - expected 1",
        ),
        (
            "SELECT (SELECT 1, 2 WHERE 0);",
            "sub-select returns 2 columns - expected 1",
        ),
    ];
    for (index, (sql, expected)) in cases.iter().enumerate() {
        let db = dir.join(format!("arity-{index}.db"));
        let error = ours_script(&db, &format!("{SETUP}{sql}")).unwrap_err();
        assert!(
            error.contains(expected),
            "query: {sql}\n  expected: {expected}\n  got: {error}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Select-list aliases resolve inside subqueries in WHERE / GROUP BY /
/// HAVING / ORDER BY, unless the subquery's own scope defines the name.
#[test]
fn select_aliases_resolve_inside_subqueries() {
    check_queries(
        "alias_scope",
        &[
            "SELECT a AS z FROM t WHERE a IN (SELECT z FROM v)",
            "SELECT a AS z FROM t WHERE (SELECT z FROM v LIMIT 1) = a",
            "SELECT a AS z FROM t ORDER BY (SELECT z FROM v LIMIT 1) DESC",
            "SELECT a AS z FROM t GROUP BY (SELECT z FROM v LIMIT 1)",
            "SELECT a AS z, count(*) FROM t GROUP BY a HAVING (SELECT z FROM v LIMIT 1) = a",
            "SELECT a AS z FROM t WHERE (SELECT (SELECT z) FROM v)",
            "SELECT a AS z FROM t WHERE (SELECT c FROM (SELECT z AS c) LIMIT 1) = a",
            // `w` has its own `z`, which shadows the alias inside the subquery.
            "SELECT a AS z FROM t WHERE a IN (SELECT z FROM w)",
            "SELECT a AS z FROM t WHERE (SELECT z FROM w) = 5",
            // A subquery's select alias does not shadow in its select list...
            "SELECT a AS z FROM t WHERE (SELECT z AS z FROM u)",
            // ...but it does in its WHERE clause.
            "SELECT a AS z FROM t WHERE (SELECT b AS z FROM u WHERE z = 'x') = 'x'",
            // Outer aliases are not visible in a FROM subquery's siblings.
            "SELECT a AS z FROM t, (SELECT z) x",
        ],
    );
}

/// Row values compare component by component against a subquery, with
/// SQLite's affinity, collation and NULL rules.
#[test]
fn row_value_subquery_comparisons_match_the_oracle() {
    check_queries(
        "row_compare",
        &[
            "SELECT (1, 'x') = (SELECT a, b FROM u)",
            "SELECT (1, 2) = (SELECT a, b FROM u)",
            "SELECT (1, 2) <> (SELECT a, b FROM u)",
            "SELECT (1, 2) < (SELECT a, b FROM u ORDER BY a DESC)",
            "SELECT (1, 2) <= (SELECT 1, 2)",
            "SELECT (1, 3) > (SELECT 1, 2)",
            "SELECT (1, 3) >= (SELECT 1, 2)",
            "SELECT (1, NULL) = (SELECT a, b FROM u)",
            "SELECT (1, NULL) <> (SELECT a, b FROM u)",
            "SELECT (1, NULL) IS (SELECT a, b FROM u)",
            "SELECT (1, NULL) IS NOT (SELECT a, b FROM u)",
            "SELECT (2, NULL) < (SELECT a, b FROM u)",
            "SELECT (1, 2) = (SELECT a, b FROM u WHERE 0)",
            "SELECT (1, 2) IS (SELECT a, b FROM u WHERE 0)",
            "SELECT ('1', 2) = (SELECT a, b FROM u)",
            "SELECT (1, 'x' COLLATE NOCASE) = (SELECT a, b FROM u)",
            "SELECT (1, 'x') = (SELECT a, b COLLATE NOCASE FROM u)",
            "SELECT (SELECT a, b FROM u) = (1, 'x')",
        ],
    );
}

/// An unresolved column inside a subquery is an error even when the outer
/// query produces no rows (name resolution is up front).
#[test]
fn unresolved_subquery_column_is_reported_up_front() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("upfront");
    let mut failures = Vec::new();
    for sql in [
        "CREATE TABLE t1(a); CREATE TABLE t2(b); SELECT (SELECT nosuch FROM t2) FROM t1;",
        "CREATE TABLE t1(a); CREATE TABLE t2(b); INSERT INTO t1 VALUES(1); SELECT (SELECT nosuch FROM t2) FROM t1;",
        "CREATE TABLE t2(b); SELECT (SELECT nosuch FROM t2);",
    ] {
        check_script(&dir, "upfront", sql, &mut failures);
    }
    let _ = fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "subquery name-resolution mismatches:\n{}",
        failures.join("\n\n")
    );
}
