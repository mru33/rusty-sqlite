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
fn partial_index_is_created_and_table_stays_usable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = fresh_db("partial-index");
    {
        let mut pager = Pager::open_rw(&db).expect("failed to open the database");
        executor::execute_all(
            &mut pager,
            "CREATE TABLE p(a, b); CREATE INDEX pi ON p(a) WHERE b > 0",
        )
        .expect("partial index rejected");
        let index = executor::execute(
            &mut pager,
            "SELECT name FROM sqlite_schema WHERE type='index' AND name='pi'",
        )
        .expect("reading the schema failed");
        assert_eq!(
            index.rows.len(),
            1,
            "partial index is missing from the schema"
        );
    }
    assert_integrity(&db);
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
fn create_table_as_select_creates_and_fills_the_table() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = fresh_db("ctas");
    {
        let mut pager = Pager::open_rw(&db).expect("failed to open the database");
        executor::execute(&mut pager, "CREATE TABLE c AS SELECT 1 AS x")
            .expect("CREATE TABLE AS was rejected");
        let result =
            executor::execute(&mut pager, "SELECT * FROM c").expect("table c was not created");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0], vec![Value::Integer(1)]);
    }
    assert_integrity(&db);
}

#[test]
fn attach_is_read_only() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let main = fresh_db("attach-main");
    let aux = temp_db("attach-aux");
    let _ = fs::remove_file(&aux);
    sqlite3(
        &aux,
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2); \
         CREATE TABLE only_aux(b); INSERT INTO only_aux VALUES (99);",
    );
    let mut pager = Pager::open_rw(&main).expect("failed to open the database");
    executor::execute(
        &mut pager,
        &format!("ATTACH DATABASE '{}' AS aux", aux.display()),
    )
    .expect("attach failed");

    let result =
        executor::execute(&mut pager, "SELECT a FROM aux.t ORDER BY a").expect("qualified read");
    let values: Vec<String> = result
        .rows
        .iter()
        .map(|row| row[0].to_cli_string())
        .collect();
    assert_eq!(values, ["1", "2"]);
    let result = executor::execute(&mut pager, "SELECT b FROM only_aux").expect("unqualified read");
    assert_eq!(result.rows[0][0].to_cli_string(), "99");

    for sql in [
        "INSERT INTO aux.t VALUES (3)",
        "INSERT INTO only_aux VALUES (7)",
    ] {
        let err = executor::execute(&mut pager, sql).expect_err("write to an attached database");
        assert!(
            matches!(err, Error::Message(ref message) if message.contains("readonly")),
            "expected a readonly error for {sql}, got {err:?}"
        );
    }

    executor::execute(&mut pager, "DETACH DATABASE aux").expect("detach failed");
    let err = executor::execute(&mut pager, "SELECT * FROM aux.t").expect_err("aux still attached");
    assert!(
        matches!(err, Error::TableNotFound(_)),
        "expected TableNotFound, got {err:?}"
    );
    let err = executor::execute(&mut pager, "DETACH DATABASE main").expect_err("detached main");
    assert!(
        matches!(err, Error::Message(ref message) if message.contains("cannot detach")),
        "expected a cannot-detach error, got {err:?}"
    );

    // The refused writes never reached the attached file.
    assert_eq!(sqlite3(&aux, "SELECT count(*) FROM t;").trim(), "2");
    assert_integrity(&main);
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
