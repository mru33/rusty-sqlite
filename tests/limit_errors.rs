//! Differential tests for LIMIT/OFFSET and compound-select corners, plus
//! RETURNING atomicity on constraint failures.
//!
//! Every case runs in our engine and in the reference SQLite CLI in `no rust/`.
//! Successful statements must render identical list-mode output; when the
//! reference rejects a statement, ours must reject it too.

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

/// Result of one statement: rendered rows on success, or the error text.
#[derive(Debug)]
struct Outcome {
    success: bool,
    stdout: String,
    stderr: String,
}

fn oracle_run(db: &Path, sql: &str) -> Outcome {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    Outcome {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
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

fn ours_run(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Outcome {
            success: true,
            stdout: render(std::slice::from_ref(&result)),
            stderr: String::new(),
        },
        Err(error) => Outcome {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

fn ours_rw(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open_rw(db).expect("failed to open the database for writing");
    match executor::execute_all(&mut pager, sql) {
        Ok(results) => Outcome {
            success: true,
            stdout: render(&results),
            stderr: String::new(),
        },
        Err(error) => Outcome {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-limit-errors-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(name: &str) -> PathBuf {
    let dir = temp_dir(name);
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn seed(db: &Path, sql: &str) {
    let outcome = oracle_run(db, sql);
    assert!(
        outcome.success,
        "seeding failed: {}\nSQL: {sql}",
        outcome.stderr
    );
}

/// Compares both engines: same rows on success, both fail otherwise.
fn diff(name: &str, db: &Path, sql: &str) -> Option<String> {
    let expected = oracle_run(db, sql);
    let actual = ours_run(db, sql);
    match (expected.success, actual.success) {
        (true, true) if actual.stdout.trim_end() == expected.stdout.trim_end() => None,
        (true, true) => Some(format!(
            "{name}: output mismatch for {sql}\n  ours:   {:?}\n  sqlite: {:?}",
            actual.stdout, expected.stdout
        )),
        (false, false) => None,
        (true, false) => Some(format!(
            "{name}: reference accepted {sql}, ours failed: {}",
            actual.stderr
        )),
        (false, true) => Some(format!(
            "{name}: reference rejected {sql} ({}), ours returned {:?}",
            expected.stderr, actual.stdout
        )),
    }
}

fn setup_select() -> PathBuf {
    let db = setup("select");
    seed(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT, c REAL);\
         INSERT INTO t VALUES (1, 'x', 1.5), (2, 'y', NULL), (3, 'z', 2.5), (4, 'w', 3.5);\
         CREATE TABLE u(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO u(v) VALUES ('a'), ('b'), ('c');\
         CREATE TABLE dup(x);\
         INSERT INTO dup VALUES (1), (1), (2), (2), (3);",
    );
    db
}

const LIMIT_CASES: &[&str] = &[
    // LIMIT value coercion.
    "SELECT a FROM t LIMIT NULL",
    "SELECT a FROM t LIMIT -1",
    "SELECT a FROM t LIMIT 0",
    "SELECT a FROM t LIMIT '5'",
    "SELECT a FROM t LIMIT 5.0",
    "SELECT a FROM t LIMIT 5.5",
    "SELECT a FROM t LIMIT 'abc'",
    "SELECT a FROM t LIMIT '5x'",
    // OFFSET value coercion.
    "SELECT a FROM t LIMIT 2 OFFSET -1",
    "SELECT a FROM t LIMIT 2 OFFSET NULL",
    "SELECT a FROM t LIMIT 2 OFFSET '1'",
    "SELECT a FROM t LIMIT 2 OFFSET 1.0",
    "SELECT a FROM t LIMIT 2 OFFSET 1.5",
    "SELECT a FROM t LIMIT 1 OFFSET 100",
    // Two-argument form is OFFSET, LIMIT.
    "SELECT a FROM t LIMIT 2,3",
    "SELECT a FROM t LIMIT 2, 2",
    // LIMIT composed with ORDER BY and aggregates.
    "SELECT a FROM t ORDER BY a DESC LIMIT 2",
    "SELECT a FROM t ORDER BY a DESC LIMIT 2 OFFSET 1",
    "SELECT a, b FROM t ORDER BY a LIMIT '2' OFFSET '1'",
    "SELECT count(*) FROM t LIMIT 1",
    "SELECT count(*) FROM t LIMIT 0",
    "SELECT sum(a) FROM t LIMIT -1",
    "SELECT b, count(*) FROM t GROUP BY b ORDER BY b LIMIT 2",
    "SELECT b, count(*) FROM t GROUP BY b ORDER BY b LIMIT 1 OFFSET 1",
];

const COMPOUND_CASES: &[&str] = &[
    // Matching shapes.
    "SELECT a, b FROM t UNION SELECT id, v FROM u ORDER BY 1, 2",
    "SELECT a FROM t UNION SELECT id FROM u ORDER BY 1",
    // Mismatched column counts.
    "SELECT a, b FROM t UNION SELECT id FROM u",
    "SELECT a FROM t UNION ALL SELECT id, v FROM u",
    "SELECT 1 INTERSECT SELECT 2, 3",
    "SELECT 1 EXCEPT SELECT 2, 3",
    "SELECT 1 UNION SELECT 2 UNION SELECT 3, 4",
    // ORDER BY a compound: output name, ordinal, and rejected terms.
    "SELECT a AS x FROM t UNION SELECT id FROM u ORDER BY x",
    "SELECT a AS x FROM t UNION SELECT id FROM u ORDER BY 1",
    "SELECT a AS x FROM t UNION SELECT id FROM u ORDER BY x DESC",
    "SELECT a AS x FROM t UNION SELECT id FROM u ORDER BY a + 1",
    "SELECT a AS x FROM t UNION SELECT id FROM u ORDER BY b",
    "SELECT a FROM t UNION ALL SELECT id FROM u ORDER BY 2",
    // LIMIT/OFFSET apply to the whole compound.
    "SELECT a FROM t UNION ALL SELECT id FROM u ORDER BY 1 LIMIT 2 OFFSET 1",
    "SELECT a FROM t UNION SELECT id FROM u ORDER BY 1 DESC LIMIT 3",
    "SELECT x FROM dup UNION SELECT x FROM dup ORDER BY 1 LIMIT 2",
    "SELECT x FROM dup UNION ALL SELECT x FROM dup ORDER BY 1 LIMIT 3 OFFSET 2",
    "SELECT a FROM t UNION ALL SELECT id FROM u LIMIT 2, 3",
    // UNION ALL keeps duplicates, UNION removes them, ordering is shared.
    "SELECT x FROM dup UNION ALL SELECT x FROM dup ORDER BY 1",
    "SELECT x FROM dup UNION SELECT x FROM dup ORDER BY 1",
    "SELECT x FROM dup UNION ALL SELECT x FROM dup WHERE x > 1 ORDER BY 1",
    "SELECT x FROM dup UNION SELECT x FROM dup WHERE x > 1 ORDER BY 1",
    // INTERSECT and EXCEPT are set operations: duplicates collapse.
    "SELECT x FROM dup INTERSECT SELECT x FROM dup ORDER BY 1",
    "SELECT x FROM dup INTERSECT SELECT 2 ORDER BY 1",
    "SELECT 2 INTERSECT SELECT x FROM dup ORDER BY 1",
    "SELECT x FROM dup INTERSECT SELECT x FROM dup WHERE x > 1 ORDER BY 1",
    "SELECT x FROM dup EXCEPT SELECT 2 ORDER BY 1",
    "SELECT x FROM dup EXCEPT SELECT x FROM dup ORDER BY 1",
    "SELECT x FROM dup EXCEPT SELECT x FROM dup WHERE x > 1 ORDER BY 1",
    "SELECT x FROM dup EXCEPT SELECT 1 UNION SELECT 3 ORDER BY 1",
    "SELECT 1 UNION ALL SELECT 1 INTERSECT SELECT 1 ORDER BY 1",
];

#[test]
fn limit_and_compound_queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_select();
    let mut failures = Vec::new();
    for query in LIMIT_CASES {
        failures.extend(diff("limit", &db, query));
    }
    for query in COMPOUND_CASES {
        failures.extend(diff("compound", &db, query));
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// A failing RETURNING statement must emit no rows and leave the table
/// unchanged, matching the reference exactly.
fn assert_returning_atomic(name: &str, seed_sql: &str, statement: &str, state_query: &str) {
    let dir = temp_dir(name);
    let reference = dir.join("ref.db");
    let ours_db = dir.join("ours.db");
    for db in [&reference, &ours_db] {
        let _ = fs::remove_file(db);
        seed(db, seed_sql);
    }

    let expected = oracle_run(&reference, statement);
    let actual = ours_rw(&ours_db, statement);
    match (expected.success, actual.success) {
        (false, false) => {
            assert!(
                expected.stdout.is_empty(),
                "{name}: reference printed partial rows {:?}",
                expected.stdout
            );
            assert!(
                actual.stdout.is_empty(),
                "{name}: ours printed partial rows {:?}",
                actual.stdout
            );
        }
        (true, true) => assert_eq!(
            actual.stdout.trim_end(),
            expected.stdout.trim_end(),
            "{name}: RETURNING output mismatch"
        ),
        (true, false) => panic!(
            "{name}: reference accepted {statement}, ours failed: {}",
            actual.stderr
        ),
        (false, true) => panic!(
            "{name}: reference rejected {statement} ({}), ours returned {:?}",
            expected.stderr, actual.stdout
        ),
    }

    assert_eq!(
        oracle_run(&ours_db, state_query).stdout.trim_end(),
        oracle_run(&reference, state_query).stdout.trim_end(),
        "{name}: table state diverged after {statement}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn returning_is_atomic_on_constraint_failure() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    // The second inserted row conflicts with the first: nothing is kept.
    assert_returning_atomic(
        "insert_duplicate",
        "CREATE TABLE t(a INTEGER UNIQUE); INSERT INTO t VALUES (1);",
        "INSERT INTO t VALUES(2),(2) RETURNING a;",
        "SELECT a FROM t ORDER BY a",
    );

    // The first update (1 -> 2) succeeds, the second (3 -> 4) conflicts with
    // the existing 4, so the whole statement rolls back.
    assert_returning_atomic(
        "update_conflict",
        "CREATE TABLE t(a INTEGER UNIQUE); INSERT INTO t VALUES (1), (3), (4);",
        "UPDATE t SET a=a+1 RETURNING a;",
        "SELECT a FROM t ORDER BY a",
    );

    // The first row of a multi-row INSERT succeeds before the second one
    // conflicts: no partial RETURNING output may leak.
    assert_returning_atomic(
        "insert_partial",
        "CREATE TABLE t(a INTEGER UNIQUE); INSERT INTO t VALUES (1), (10);",
        "INSERT INTO t VALUES (5),(1) RETURNING a;",
        "SELECT a FROM t ORDER BY a",
    );
}

/// The engine-level part of the reference CLI's parse error, without the
/// `Parse error in 2nd command line argument:` framing or the caret lines.
fn oracle_core_message(stderr: &str) -> Option<String> {
    let line = stderr.lines().next()?;
    line.split_once("argument: ")
        .map(|(_, rest)| rest.trim().to_owned())
}

#[test]
fn expression_and_token_vocabulary_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("expression-vocabulary");
    seed(&db, "CREATE TABLE t(a);");

    let cases = [
        // Numeric literal digit separators (G2-15).
        "SELECT 1_000",
        "SELECT 0x1_f",
        "SELECT 1_0.5",
        // Postfix null tests (G2-10).
        "SELECT NULL ISNULL",
        "SELECT NULL NOTNULL",
        "SELECT 1 NOT NULL",
        "SELECT 1 ISNULL + 1",
        "SELECT 1 + 2 ISNULL",
        // IS [NOT] DISTINCT FROM (G2-5).
        "SELECT 1 IS DISTINCT FROM 2",
        "SELECT 1 IS NOT DISTINCT FROM 1",
        "SELECT NULL IS DISTINCT FROM NULL",
        // Malformed literals report `unrecognized token` (G3-3).
        "SELECT 'abc",
        "SELECT x'0'",
        "SELECT x'zz'",
        "SELECT 0x",
        "SELECT 1e",
        "SELECT 1_",
        // End of input reports `incomplete input` (G3-2).
        "SELECT 1 +",
        "SELECT (1",
        // Token-level `near "X": syntax error` (G3-1).
        "SELEC 1",
        "SELECT FROM (SELECT 1)",
        "SELECT count(DISTINCT *)",
        // An unterminated block comment runs to end of input (G3-4).
        "SELECT 1 /* x",
        "SELECT /* x",
    ];

    let mut failures = Vec::new();
    for sql in cases {
        let expected = oracle_run(&db, sql);
        let actual = ours_run(&db, sql);
        match (expected.success, actual.success) {
            (true, true) if actual.stdout.trim_end() == expected.stdout.trim_end() => {}
            (true, true) => failures.push(format!(
                "{sql}: output mismatch, ours {:?}, sqlite {:?}",
                actual.stdout, expected.stdout
            )),
            (false, false) => {
                if let Some(core) = oracle_core_message(&expected.stderr)
                    && !actual.stderr.contains(&core)
                {
                    failures.push(format!(
                        "{sql}: expected error containing {core:?}, got {:?}",
                        actual.stderr
                    ));
                }
            }
            (true, false) => failures.push(format!(
                "{sql}: reference accepted, ours failed: {}",
                actual.stderr
            )),
            (false, true) => failures.push(format!(
                "{sql}: reference rejected ({}), ours returned {:?}",
                expected.stderr, actual.stdout
            )),
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "vocabulary mismatches:\n{}",
        failures.join("\n")
    );
}
