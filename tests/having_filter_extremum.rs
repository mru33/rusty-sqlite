//! Differential test: filtered min/max extremum selects the bare-column row.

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
        "rusty-sqlite-having-filter-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg(
            "CREATE TABLE t(a, b, g);\
             INSERT INTO t VALUES(1, 10, 'x');\
             INSERT INTO t VALUES(5, 20, 'x');\
             INSERT INTO t VALUES(3, 30, 'x');\
             INSERT INTO t VALUES(2, 40, 'y');\
             INSERT INTO t VALUES(4, 50, 'y');",
        )
        .output()
        .expect("failed to create fixture");
    assert!(
        output.status.success(),
        "failed to create the fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    db
}

fn assert_same(db: &Path, sql: &str) {
    let expected = oracle(db, sql);
    let actual = ours(db, sql);
    match (&expected, &actual) {
        (Ok(expected), Ok(actual)) => assert_eq!(
            actual.trim_end(),
            expected.trim_end(),
            "mismatch for {sql}"
        ),
        (Err(_), Err(_)) => {}
        (Ok(_), Err(error)) => {
            panic!("oracle succeeded but ours failed for {sql}: {error}\nexpected:\n{expected:?}")
        }
        (Err(error), Ok(_)) => {
            panic!("oracle failed but ours succeeded for {sql}: {error}\nactual:\n{actual:?}")
        }
    }
}

#[test]
fn filtered_min_max_bare_column_and_having() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} is not available");
        return;
    }
    let db = setup("basic");
    let queries = [
        // Bare column follows the row of the FILTERed max/min.
        "SELECT max(a) FILTER (WHERE b != 20), b FROM t;",
        "SELECT min(a) FILTER (WHERE b != 10), b FROM t;",
        // The FILTERed extremum decides which bare row HAVING sees.
        "SELECT max(a) FILTER (WHERE b != 20), b FROM t HAVING b = 30;",
        "SELECT max(a) FILTER (WHERE b != 20), b FROM t HAVING b = 20;",
        // FILTERed extremum inside HAVING with an aggregate in the select.
        "SELECT count(*), b FROM t HAVING max(a) FILTER (WHERE b != 20) = 3;",
        "SELECT count(*), b FROM t HAVING min(a) FILTER (WHERE b != 10) = 2;",
        // Grouped case: bare column follows the filtered extremum per group.
        "SELECT g, max(a) FILTER (WHERE b >= 30), b FROM t GROUP BY g ORDER BY g;",
        "SELECT g, min(a) FILTER (WHERE b >= 30), b FROM t GROUP BY g ORDER BY g;",
    ];
    for sql in queries {
        assert_same(&db, sql);
    }
}
