//! Differential tests for row values (`Expr::Row`) against the reference
//! SQLite CLI in `no rust/`.
//!
//! Every case runs in our engine and in the official `sqlite3`. Successful
//! runs must render identical list-mode output, and statements the oracle
//! rejects must be rejected here too.
//!
//! Row comparisons (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IS`, `IS NOT`),
//! row values in `IN (list)` and `BETWEEN` are expanded into scalar
//! comparisons by `params::bind_parameters`, so they are asserted here too.
//! A row value on the left of `IN (SELECT ...)` is evaluated directly.
//! Comparing a row value with a multi-column subquery (for example
//! `(1,2) = (SELECT 1,2)`) is still unsupported: the scalar subquery
//! evaluator only returns one column.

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

/// Runs one statement through the reference CLI, returning rendered rows or
/// the CLI's error message.
fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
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

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).map_err(|error| error.to_string())?;
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(render(&result.rows)),
        Err(error) => Err(error.to_string()),
    }
}

fn ours_rw(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).map_err(|error| error.to_string())?;
    match executor::execute_all(&mut pager, sql) {
        Ok(results) => {
            let rows = results
                .iter()
                .flat_map(|result| result.rows.iter().cloned())
                .collect::<Vec<_>>();
            Ok(render(&rows))
        }
        Err(error) => Err(error.to_string()),
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-row-values-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("row.db");
    let _ = fs::remove_file(&db);
    db
}

fn seed(db: &Path) {
    oracle(
        db,
        "CREATE TABLE t(a,b);\
         INSERT INTO t VALUES\
             (1,2),(3,4),(1,NULL),(NULL,2),(2,1),(1,'x'),('10',2),(2,'1');\
         CREATE INDEX t_a ON t(a);\
         CREATE TABLE u(id,v);\
         INSERT INTO u VALUES (1,2),(3,4),(5,NULL);",
    )
    .expect("failed to seed the reference database");
}

fn seed_mutation(db: &Path) {
    oracle(
        db,
        "CREATE TABLE t(a,b);\
         INSERT INTO t VALUES (1,2),(3,4),(2,1),(5,NULL),(NULL,7);\
         CREATE INDEX t_a ON t(a);\
         CREATE TABLE u(id,v);\
         INSERT INTO u VALUES (1,2),(3,4),(5,NULL);",
    )
    .expect("failed to seed the mutation database");
}

/// Compares one case: success must mean equal output, failure must fail on
/// both sides.
fn compare(
    label: &str,
    expected: &Result<String, String>,
    actual: &Result<String, String>,
    failures: &mut Vec<String>,
) {
    let matches = match (expected, actual) {
        (Ok(expected), Ok(actual)) => expected == actual,
        (Err(_), Err(_)) => true,
        _ => false,
    };
    if !matches {
        failures.push(format!(
            "case: {label}\n  sqlite: {expected:?}\n  ours:   {actual:?}"
        ));
    }
}

fn run_queries(db: &Path, queries: &[&str], failures: &mut Vec<String>) {
    for &query in queries {
        let expected = oracle(db, query);
        let actual = ours(db, query);
        compare(query, &expected, &actual, failures);
    }
}

/// Every statement must be rejected by both engines.
fn run_error_cases(db: &Path, queries: &[&str], failures: &mut Vec<String>) {
    for &query in queries {
        let expected = oracle(db, query);
        let actual = ours(db, query);
        if expected.is_ok() {
            failures.push(format!(
                "sqlite accepted an error case: {query}\n  sqlite: {expected:?}"
            ));
        }
        if actual.is_ok() {
            failures.push(format!(
                "our engine accepted an error case: {query}\n  ours: {actual:?}"
            ));
        }
    }
}

/// Row values on the left of `IN (SELECT ...)`, with NULLs in the subquery,
/// an empty subquery, a filtered subquery and an indexed outer filter.
const MEMBERSHIP_QUERIES: &[&str] = &[
    "SELECT (a,b) IN (SELECT id,v FROM u) FROM t ORDER BY rowid",
    "SELECT (a,b) NOT IN (SELECT id,v FROM u) FROM t ORDER BY rowid",
    "SELECT (a,b) IN (SELECT id,v FROM u WHERE id > 1) FROM t ORDER BY rowid",
    "SELECT (a,b) NOT IN (SELECT id,v FROM u WHERE id > 1) FROM t ORDER BY rowid",
    "SELECT (a,b) IN (SELECT id,v FROM u WHERE 0) FROM t ORDER BY rowid",
    "SELECT (a,b) NOT IN (SELECT id,v FROM u WHERE 0) FROM t ORDER BY rowid",
    "SELECT a, b FROM t WHERE (a,b) IN (SELECT id,v FROM u) AND a = 1 ORDER BY rowid",
    "SELECT a, b FROM t WHERE (a,b) NOT IN (SELECT id,v FROM u) ORDER BY rowid",
];

/// Row comparisons, row `IN` lists and row `BETWEEN`. The parser accepts
/// them and `params::bind_parameters` expands them into scalar comparisons
/// before the evaluator runs.
const COMPARISON_QUERIES: &[&str] = &[
    "SELECT (1,2) = (1,2)",
    "SELECT (1,2) = (1,3)",
    "SELECT (1,NULL) = (1,2)",
    "SELECT (1,NULL) = (2,2)",
    "SELECT (1,2) <> (1,3)",
    "SELECT (1,NULL) <> (1,2)",
    "SELECT (1,NULL) <> (2,2)",
    "SELECT (1,2) < (1,3)",
    "SELECT (1,2) < (2,0)",
    "SELECT (1,NULL) < (1,2)",
    "SELECT (1,NULL) < (2,0)",
    "SELECT (NULL,1) < (2,0)",
    "SELECT (1,2) <= (1,2)",
    "SELECT (1,2) <= (1,1)",
    "SELECT (1,2) <= (0,9)",
    "SELECT (1,NULL) <= (1,2)",
    "SELECT (1,NULL) <= (2,2)",
    "SELECT (1,2) >= (1,2)",
    "SELECT (1,2) >= (1,3)",
    "SELECT (1,2) >= (2,0)",
    "SELECT (1,2) >= (1,NULL)",
    "SELECT (1,2) > (1,1)",
    "SELECT (1,2,3) = (1,2,3)",
    "SELECT (1,2,3) < (1,3,0)",
    "SELECT (1,2,3) IN ((1,2,3),(4,5,6))",
    "SELECT (1,2,3) NOT IN ((1,2,3),(4,5,6))",
    "SELECT (1,2) IS (1,2)",
    "SELECT (1,NULL) IS (1,NULL)",
    "SELECT (1,NULL) IS (1,2)",
    "SELECT (1,NULL) IS NOT (1,2)",
    "SELECT (1,2) IN ((1,2),(3,4))",
    "SELECT (1,2) IN ((3,4),(1,2))",
    "SELECT (1,NULL) IN ((1,2),(3,4))",
    "SELECT (1,NULL) IN ((3,4),(1,2))",
    "SELECT (1,2) NOT IN ((1,2),(3,4))",
    "SELECT (1,NULL) NOT IN ((1,2),(3,4))",
    "SELECT (1,2) BETWEEN (1,1) AND (1,3)",
    "SELECT (1,2) NOT BETWEEN (1,1) AND (1,3)",
    "SELECT (a,b) = (1,2) FROM t ORDER BY rowid",
    "SELECT (a,b) < (b,a) FROM t ORDER BY rowid",
    "SELECT (a,b) IN ((1,2),(3,4)) FROM t ORDER BY rowid",
    "SELECT (a,b) NOT IN ((1,2),(3,4)) FROM t ORDER BY rowid",
    "SELECT (a,b) BETWEEN (1,1) AND (2,2) FROM t ORDER BY rowid",
    "SELECT (a,b) IS (1,2) FROM t ORDER BY rowid",
    "SELECT (a,b) = ('1',2) FROM t ORDER BY rowid",
];

/// Cases the oracle rejects and our engine must reject too.
const ERROR_QUERIES: &[&str] = &[
    // A row value compared with a scalar.
    "SELECT (a,b) = 1 FROM t",
    "SELECT 1 = (a,b) FROM t",
    // Mismatched row widths.
    "SELECT (a,b) = (1,2,3) FROM t",
    "SELECT (a,b) IN ((1,2),3) FROM t",
    // Nested row values.
    "SELECT ((1,2),(3,4)) = ((1,2),(3,4))",
    "SELECT ((1,2),(3,4)) < ((1,2),(3,5))",
    "SELECT ((1,2),(3,4)) IN (((1,2),(3,4)))",
    // A bare row value is not an expression.
    "SELECT (1,2)",
    // Subqueries with the wrong number of columns.
    "SELECT (a,b) IN (SELECT id FROM u) FROM t",
    "SELECT (a,b) NOT IN (SELECT id FROM u) FROM t",
    "SELECT (a,b) IN (SELECT 1,2,3) FROM t",
];

#[test]
fn row_membership_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("membership");
    seed(&db);

    let mut failures = Vec::new();
    run_queries(&db, MEMBERSHIP_QUERIES, &mut failures);

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "row value membership mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn row_comparisons_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("comparisons");
    seed(&db);

    let mut failures = Vec::new();
    run_queries(&db, COMPARISON_QUERIES, &mut failures);

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "row comparison mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn malformed_row_values_are_rejected_like_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("errors");
    seed(&db);

    let mut failures = Vec::new();
    run_error_cases(&db, ERROR_QUERIES, &mut failures);

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "row value rejection mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn row_values_in_mutations_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("mutation_ref");
    let ours_db = setup("mutation_ours");
    seed_mutation(&reference);
    seed_mutation(&ours_db);

    let script = [
        "DELETE FROM t WHERE (a,b) IN (SELECT id,v FROM u)",
        "SELECT * FROM t ORDER BY rowid",
        "UPDATE t SET b = 100 WHERE (a,b) NOT IN (SELECT id,v FROM u)",
        "SELECT * FROM t ORDER BY rowid",
        "UPDATE t SET b = 7 WHERE (a,b) IN (SELECT id,v FROM u) AND a > 0",
        "SELECT * FROM t ORDER BY rowid",
    ];

    let mut failures = Vec::new();
    for statement in script {
        let expected = oracle(&reference, statement);
        let actual = ours_rw(&ours_db, statement);
        compare(statement, &expected, &actual, &mut failures);
    }

    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "row value mutation mismatches:\n{}",
        failures.join("\n\n")
    );
}
