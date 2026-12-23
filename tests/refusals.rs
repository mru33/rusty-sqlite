//! Refusal tests: features we deliberately do not support must fail cleanly,
//! leave `sqlite_schema` untouched, and never corrupt the database.
//!
//! The reference SQLite is only used to create the initial database file and
//! to run `PRAGMA integrity_check` after every refusal.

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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-refusals-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

/// Creates an empty database through the reference shell.
fn fresh_db(name: &str) -> PathBuf {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");
    db
}

fn assert_integrity(db: &Path) {
    if oracle_available() {
        assert_eq!(
            sqlite3(db, "PRAGMA integrity_check;").trim(),
            "ok",
            "database is corrupted after a refusal"
        );
    }
}

/// Flattens the schema table so it can be compared before and after a refusal.
fn schema_signature(pager: &mut Pager) -> Vec<String> {
    let result = executor::execute(
        pager,
        "SELECT type, name, tbl_name FROM sqlite_schema ORDER BY name",
    )
    .expect("reading sqlite_schema failed");
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// Runs `setup` (when non-empty), then `sql`, which must fail. Asserts that the
/// schema is unchanged and that the database still passes the oracle's
/// integrity check. Returns the database path and the error for the caller.
fn refusal(name: &str, setup: &str, sql: &str) -> (PathBuf, Error) {
    let db = fresh_db(name);
    let err = {
        let mut pager = Pager::open_rw(&db).expect("failed to open the database");
        if !setup.is_empty() {
            executor::execute_all(&mut pager, setup).expect("setup statement failed");
        }
        let before = schema_signature(&mut pager);
        let err = executor::execute(&mut pager, sql).expect_err("statement unexpectedly succeeded");
        let after = schema_signature(&mut pager);
        assert_eq!(before, after, "sqlite_schema changed after refusing: {sql}");
        err
    };
    assert_integrity(&db);
    (db, err)
}

/// Reopens a database and checks it is still usable: a write and a read work.
fn assert_table_usable(db: &Path, insert: &str, query: &str, expected: &str) {
    let mut pager = Pager::open_rw(db).expect("failed to reopen the database");
    executor::execute(&mut pager, insert).expect("table is not usable for writes");
    let result = executor::execute(&mut pager, query).expect("table is not usable for reads");
    let text: Vec<String> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    assert_eq!(text.join("\n"), expected);
}

#[test]
fn create_temp_table_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (_, err) = refusal("temp-table", "", "CREATE TEMP TABLE tt(a)");
    assert!(
        matches!(err, Error::Unsupported(_)),
        "expected Unsupported, got {err:?}"
    );
}

#[test]
fn create_temp_view_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (_, err) = refusal("temp-view", "", "CREATE TEMP VIEW tv AS SELECT 1");
    assert!(
        matches!(err, Error::Unsupported(_)),
        "expected Unsupported, got {err:?}"
    );
}

#[test]
fn create_temp_trigger_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (_, err) = refusal(
        "temp-trigger",
        "CREATE TABLE t(a)",
        "CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::Unsupported(_)),
        "expected Unsupported, got {err:?}"
    );
}

#[test]
fn partial_index_is_refused_and_table_stays_usable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, err) = refusal(
        "partial-index",
        "CREATE TABLE p(a, b)",
        "CREATE INDEX pi ON p(a) WHERE b > 0",
    );
    match &err {
        Error::Syntax { message, .. } => {
            assert!(
                message.contains("partial indexes are not supported"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected Syntax, got {other:?}"),
    }
    assert_table_usable(
        &db,
        "INSERT INTO p VALUES (1, 2), (3, 0)",
        "SELECT a, b FROM p ORDER BY a",
        "1|2\n3|0",
    );
}

#[test]
fn expression_index_is_refused_and_table_stays_usable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, err) = refusal(
        "expression-index",
        "CREATE TABLE e(a)",
        "CREATE INDEX ei ON e(a + 1)",
    );
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
    assert_table_usable(
        &db,
        "INSERT INTO e VALUES (3), (7)",
        "SELECT a FROM e ORDER BY a",
        "3\n7",
    );
}

#[test]
fn unique_index_is_refused_and_table_stays_usable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, err) = refusal(
        "unique-index",
        "CREATE TABLE u(a)",
        "CREATE UNIQUE INDEX ui ON u(a)",
    );
    assert!(
        matches!(err, Error::Unsupported(_)),
        "expected Unsupported, got {err:?}"
    );
    assert_table_usable(
        &db,
        "INSERT INTO u VALUES (1), (1)",
        "SELECT count(*) FROM u",
        "2",
    );
}

#[test]
fn create_table_as_select_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, err) = refusal("ctas", "", "CREATE TABLE c AS SELECT 1 AS x");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
    // The refused statement must not have created the table.
    let mut pager = Pager::open_rw(&db).expect("failed to reopen the database");
    let err = executor::execute(&mut pager, "SELECT * FROM c").expect_err("table c exists");
    assert!(
        matches!(err, Error::TableNotFound(_)),
        "expected TableNotFound, got {err:?}"
    );
}

#[test]
fn attach_and_detach_are_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (_, err) = refusal("attach", "", "ATTACH DATABASE 'other.db' AS o");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
    let (_, err) = refusal("detach", "", "DETACH DATABASE o");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
}

#[test]
fn recursive_cte_works() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = fresh_db("recursive-cte");
    {
        let mut pager = Pager::open_rw(&db).expect("failed to open the database");
        let result = executor::execute(
            &mut pager,
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 5) \
             SELECT x FROM n ORDER BY x",
        )
        .expect("recursive CTE failed");
        let values: Vec<i64> = result
            .rows
            .iter()
            .map(|row| match row[0] {
                Value::Integer(value) => value,
                ref other => panic!("expected an integer, got {other:?}"),
            })
            .collect();
        assert_eq!(values, vec![1, 2, 3, 4, 5]);
    }
    assert_integrity(&db);
}

#[test]
fn window_function_in_update_set_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, err) = refusal(
        "window-update-set",
        "CREATE TABLE w(a); INSERT INTO w VALUES (1), (2)",
        "UPDATE w SET a = row_number() OVER (ORDER BY a)",
    );
    match &err {
        Error::Message(message) => assert!(
            message.contains("misuse of window function"),
            "unexpected message: {message}"
        ),
        other => panic!("expected Message, got {other:?}"),
    }
    // The failed UPDATE must not have changed any row.
    assert_table_usable(
        &db,
        "INSERT INTO w VALUES (3)",
        "SELECT a FROM w ORDER BY a",
        "1\n2\n3",
    );
}

#[test]
fn window_function_in_where_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, err) = refusal(
        "window-where",
        "CREATE TABLE w(a); INSERT INTO w VALUES (1), (2)",
        "SELECT * FROM w WHERE row_number() OVER (ORDER BY a) = 1",
    );
    match &err {
        Error::Message(message) => assert!(
            message.contains("misuse of window function"),
            "unexpected message: {message}"
        ),
        other => panic!("expected Message, got {other:?}"),
    }
    assert_table_usable(
        &db,
        "INSERT INTO w VALUES (3)",
        "SELECT a FROM w ORDER BY a",
        "1\n2\n3",
    );
}
