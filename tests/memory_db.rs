//! In-memory databases (`:memory:`): full read/write SQL, transactions,
//! savepoints and VACUUM without any file behind the pager.

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn integers(pager: &mut Pager, sql: &str) -> Vec<i64> {
    run(pager, sql)
        .rows
        .into_iter()
        .map(|row| match row.into_iter().next() {
            Some(Value::Integer(value)) => value,
            other => panic!("expected one integer, got {other:?}"),
        })
        .collect()
}

#[test]
fn memory_database_has_no_file() {
    let pager = memory();
    assert!(pager.is_memory());
    assert!(pager.path().is_none());
    assert!(pager.is_writable());
    assert_eq!(pager.db_size_pages(), 1);
    assert_eq!(pager.header().page_size, 4096);
    assert!(!pager.in_transaction());
}

#[test]
fn create_insert_select_update() {
    let mut pager = memory();
    run(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score REAL)",
    );
    run(
        &mut pager,
        "INSERT INTO t(name, score) VALUES ('a', 1.5), ('b', 2.5), ('c', NULL)",
    );

    let rows = run(&mut pager, "SELECT id, name FROM t ORDER BY id").rows;
    assert_eq!(
        rows,
        vec![
            vec![Value::Integer(1), Value::Text("a".to_owned())],
            vec![Value::Integer(2), Value::Text("b".to_owned())],
            vec![Value::Integer(3), Value::Text("c".to_owned())],
        ]
    );

    run(&mut pager, "UPDATE t SET name = 'bee' WHERE id = 2");
    assert_eq!(
        run(&mut pager, "SELECT name FROM t WHERE id = 2").rows,
        vec![vec![Value::Text("bee".to_owned())]]
    );

    run(&mut pager, "DELETE FROM t WHERE id = 3");
    assert_eq!(integers(&mut pager, "SELECT count(*) FROM t"), vec![2]);
}

#[test]
fn transaction_rollback_discards_data_and_schema() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INTEGER)");
    run(&mut pager, "INSERT INTO t VALUES (1)");

    run(&mut pager, "BEGIN");
    run(&mut pager, "INSERT INTO t VALUES (2)");
    run(&mut pager, "UPDATE t SET a = 10 WHERE a = 1");
    run(&mut pager, "CREATE TABLE extra(x INTEGER)");
    run(&mut pager, "ROLLBACK");

    assert_eq!(integers(&mut pager, "SELECT a FROM t ORDER BY a"), vec![1]);
    assert!(executor::execute(&mut pager, "SELECT * FROM extra").is_err());
    assert!(!pager.in_transaction());
}

#[test]
fn savepoint_rolls_back_and_keeps_earlier_work() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INTEGER)");
    run(&mut pager, "INSERT INTO t VALUES (1)");

    run(&mut pager, "BEGIN");
    run(&mut pager, "INSERT INTO t VALUES (2)");
    assert_eq!(pager.savepoint_count(), 0);

    run(&mut pager, "SAVEPOINT s");
    assert_eq!(pager.savepoint_count(), 1);
    run(&mut pager, "INSERT INTO t VALUES (3)");
    run(&mut pager, "UPDATE t SET a = 20 WHERE a = 2");
    run(&mut pager, "ROLLBACK TO s");

    assert_eq!(
        integers(&mut pager, "SELECT a FROM t ORDER BY a"),
        vec![1, 2]
    );
    run(&mut pager, "INSERT INTO t VALUES (4)");
    run(&mut pager, "RELEASE s");
    assert_eq!(pager.savepoint_count(), 0);
    run(&mut pager, "COMMIT");

    assert_eq!(
        integers(&mut pager, "SELECT a FROM t ORDER BY a"),
        vec![1, 2, 4]
    );
}

#[test]
fn savepoint_outside_a_transaction_commits_on_release() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INTEGER)");
    run(&mut pager, "SAVEPOINT s");
    run(&mut pager, "INSERT INTO t VALUES (1)");
    run(&mut pager, "INSERT INTO t VALUES (2)");
    run(&mut pager, "ROLLBACK TO s");
    run(&mut pager, "INSERT INTO t VALUES (3)");
    run(&mut pager, "RELEASE s");

    assert!(!pager.in_transaction());
    assert_eq!(integers(&mut pager, "SELECT a FROM t ORDER BY a"), vec![3]);
}

#[test]
fn vacuum_is_allowed_without_a_file() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INTEGER)");
    run(&mut pager, "INSERT INTO t VALUES (1)");

    // SQLite allows VACUUM on :memory:, and so does this engine.
    run(&mut pager, "VACUUM");
    assert_eq!(integers(&mut pager, "SELECT a FROM t ORDER BY a"), vec![1]);
    // The database is still usable afterwards.
    run(&mut pager, "INSERT INTO t VALUES (2)");
    assert_eq!(
        integers(&mut pager, "SELECT a FROM t ORDER BY a"),
        vec![1, 2]
    );
}

#[test]
fn two_memory_databases_are_independent() {
    let mut first = memory();
    let mut second = memory();
    run(&mut first, "CREATE TABLE t(a INTEGER)");
    run(&mut second, "CREATE TABLE t(a INTEGER)");
    run(&mut first, "INSERT INTO t VALUES (1), (2)");
    run(&mut second, "INSERT INTO t VALUES (99)");

    assert_eq!(integers(&mut first, "SELECT count(*) FROM t"), vec![2]);
    assert_eq!(integers(&mut second, "SELECT count(*) FROM t"), vec![1]);
    run(&mut second, "DELETE FROM t");
    assert_eq!(
        integers(&mut first, "SELECT a FROM t ORDER BY a"),
        vec![1, 2]
    );

    // A schema change in one database is invisible in the other.
    run(&mut first, "CREATE TABLE only_first(x TEXT)");
    assert!(executor::execute(&mut second, "SELECT * FROM only_first").is_err());
}
