//! Generated columns: `VIRTUAL`/`STORED` values, restrictions, metadata and
//! `ALTER TABLE` handling.

use std::{
    fs,
    path::{Path, PathBuf},
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-generated-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn with_db(name: &str, body: impl FnOnce(&mut Pager)) {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        body(&mut pager);
    }
    let _ = fs::remove_dir_all(Path::new(&db).parent().unwrap());
}

fn error(pager: &mut Pager, sql: &str) -> String {
    match executor::execute(pager, sql) {
        Ok(_) => panic!("expected an error from: {sql}"),
        Err(err) => err.to_string(),
    }
}

fn run(pager: &mut Pager, sql: &str) {
    executor::execute(pager, sql).unwrap();
}

fn select(pager: &mut Pager, sql: &str) -> String {
    executor::execute(pager, sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn virtual_and_stored_values_follow_insert_update_and_delete() {
    with_db("values", |pager| {
        run(
            pager,
            "CREATE TABLE t(a INT, b AS (a + 1), c INT AS (b * 2) STORED)",
        );
        run(pager, "INSERT INTO t(a) VALUES (1)");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2|4");
        assert_eq!(select(pager, "SELECT b, c FROM t"), "2|4");

        run(pager, "UPDATE t SET a = 10");
        assert_eq!(select(pager, "SELECT * FROM t"), "10|11|22");

        run(pager, "DELETE FROM t");
        assert_eq!(select(pager, "SELECT count(*) FROM t"), "0");
    });
}

#[test]
fn forward_references_are_computed_in_dependency_order() {
    with_db("forward", |pager| {
        run(pager, "CREATE TABLE t(a INT, b AS (later + 1), later INT)");
        run(pager, "INSERT INTO t(later) VALUES (5)");
        assert_eq!(select(pager, "SELECT * FROM t"), "|6|5");

        // A chain declared backwards still resolves in order.
        run(pager, "CREATE TABLE c(x INT, p AS (q + 1), q AS (x * 2))");
        run(pager, "INSERT INTO c(x) VALUES (3)");
        assert_eq!(select(pager, "SELECT * FROM c"), "3|7|6");
    });
}

#[test]
fn dependency_loops_are_rejected() {
    with_db("loops", |pager| {
        assert_eq!(
            error(pager, "CREATE TABLE t(x INT, a AS (b), b AS (a))"),
            "generated column loop on \"b\""
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(x INT, a AS (a + 1))"),
            "generated column loop on \"a\""
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(x INT, a AS (b), b AS (c), c AS (a))"),
            "generated column loop on \"c\""
        );
    });
}

#[test]
fn prohibited_constructs_are_rejected() {
    with_db("restrictions", |pager| {
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS ((SELECT 1)))"),
            "subqueries prohibited in generated columns"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (sum(a)))"),
            "misuse of aggregate function sum()"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (row_number() OVER ()))"),
            "misuse of window function row_number()"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (?1))"),
            "parameters prohibited in generated columns"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (t.a))"),
            "the \".\" operator prohibited in generated columns"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (zzz))"),
            "no such column: zzz"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (random()))"),
            "non-deterministic functions prohibited in generated columns"
        );
        // date('now') is allowed at create time.
        run(pager, "CREATE TABLE t(a INT, b AS (date('now')))");
    });
}

#[test]
fn primary_key_default_and_all_generated_are_rejected() {
    with_db("table-level", |pager| {
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (a * 2), PRIMARY KEY(b))"),
            "generated columns cannot be part of the PRIMARY KEY"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b AS (a) DEFAULT 5)"),
            "cannot use DEFAULT on a generated column"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a AS (1))"),
            "must have at least one non-generated column"
        );
    });
}

#[test]
fn writes_cannot_target_generated_columns() {
    with_db("targets", |pager| {
        run(pager, "CREATE TABLE t(a INT, b AS (a * 2))");
        // VALUES counts only the non-generated columns.
        assert_eq!(
            error(pager, "INSERT INTO t VALUES (1, 2)"),
            "table t has 1 columns but 2 values were supplied"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(a, b) VALUES (1, 2)"),
            "cannot INSERT into generated column \"b\""
        );
        run(pager, "INSERT INTO t(a) VALUES (1)");
        assert_eq!(
            error(pager, "UPDATE t SET b = 3"),
            "cannot UPDATE generated column \"b\""
        );
        run(
            pager,
            "CREATE TABLE u(a INT PRIMARY KEY, b AS (a * 2) UNIQUE)",
        );
        run(pager, "INSERT INTO u(a) VALUES (1)");
        assert_eq!(
            error(
                pager,
                "INSERT INTO u(a) VALUES (1) ON CONFLICT(a) DO UPDATE SET b = 9"
            ),
            "cannot UPDATE generated column \"b\""
        );
    });
}

#[test]
fn table_info_hides_generated_columns_but_table_xinfo_does_not() {
    with_db("metadata", |pager| {
        run(
            pager,
            "CREATE TABLE t(b AS (1), a INT, c AS (2) STORED, d TEXT)",
        );
        assert_eq!(
            select(pager, "PRAGMA table_info(t)"),
            "0|a|INT|0||0\n1|d|TEXT|0||0"
        );
        assert_eq!(
            select(pager, "PRAGMA table_xinfo(t)"),
            "0|b||0||0|2\n1|a|INT|0||0|0\n2|c||0||0|3\n3|d|TEXT|0||0|0"
        );
    });
}

#[test]
fn unique_index_check_and_not_null_apply_to_generated_columns() {
    with_db("constraints", |pager| {
        run(pager, "CREATE TABLE t(a INT, b AS (a * 2) UNIQUE)");
        run(pager, "INSERT INTO t(a) VALUES (1)");
        assert_eq!(
            error(pager, "INSERT INTO t(a) VALUES (1)"),
            "constraint failed: UNIQUE constraint failed: t.b"
        );

        run(pager, "CREATE INDEX ib ON t(b)");
        assert_eq!(select(pager, "SELECT a FROM t WHERE b = 2"), "1");

        run(pager, "CREATE TABLE c(a INT, b AS (a * 2) CHECK (b < 10))");
        assert_eq!(
            error(pager, "INSERT INTO c(a) VALUES (100)"),
            "constraint failed: CHECK constraint failed: b < 10"
        );

        run(pager, "CREATE TABLE n(a INT, b AS (a) NOT NULL)");
        assert_eq!(
            error(pager, "INSERT INTO n(a) VALUES (NULL)"),
            "constraint failed: NOT NULL constraint failed: n.b"
        );
    });
}

#[test]
fn without_rowid_tables_store_and_compute_generated_columns() {
    with_db("without-rowid", |pager| {
        run(
            pager,
            "CREATE TABLE t(a INT PRIMARY KEY, b AS (a * 2), c INT AS (a * 3) STORED, d TEXT) WITHOUT ROWID",
        );
        run(pager, "INSERT INTO t(a, d) VALUES (1, 'x'), (2, 'y')");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2|3|x\n2|4|6|y");

        run(pager, "UPDATE t SET d = 'z' WHERE a = 1");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2|3|z\n2|4|6|y");

        run(pager, "UPDATE t SET a = 5 WHERE a = 2");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2|3|z\n5|10|15|y");

        run(pager, "DELETE FROM t WHERE a = 5");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2|3|z");
        assert_eq!(select(pager, "PRAGMA integrity_check"), "ok");
    });
}

#[test]
fn triggers_see_generated_values_in_new_and_old() {
    with_db("triggers", |pager| {
        run(pager, "CREATE TABLE t(a INT, b AS (a * 2))");
        run(pager, "CREATE TABLE log(op TEXT, value INT)");
        run(
            pager,
            "CREATE TRIGGER ti BEFORE INSERT ON t BEGIN INSERT INTO log VALUES ('ins', new.b); END",
        );
        run(
            pager,
            "CREATE TRIGGER tu BEFORE UPDATE ON t BEGIN INSERT INTO log VALUES ('upd', new.b); END",
        );
        run(
            pager,
            "CREATE TRIGGER td BEFORE DELETE ON t BEGIN INSERT INTO log VALUES ('del', old.b); END",
        );
        run(pager, "INSERT INTO t(a) VALUES (1)");
        run(pager, "UPDATE t SET a = 5");
        run(pager, "DELETE FROM t");
        assert_eq!(select(pager, "SELECT * FROM log"), "ins|2\nupd|10\ndel|10");
    });
}

#[test]
fn alter_table_add_rename_and_drop() {
    with_db("alter", |pager| {
        run(pager, "CREATE TABLE t(a INT)");
        run(pager, "ALTER TABLE t ADD COLUMN b AS (a + 1)");
        run(pager, "INSERT INTO t(a) VALUES (1)");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2");

        // VIRTUAL is always allowed; STORED only on an empty table.
        run(pager, "ALTER TABLE t ADD COLUMN c AS (a + 2)");
        assert_eq!(select(pager, "SELECT * FROM t"), "1|2|3");
        assert_eq!(
            error(pager, "ALTER TABLE t ADD COLUMN d AS (a + 3) STORED"),
            "cannot add a STORED column"
        );

        run(pager, "CREATE TABLE e(a INT)");
        run(pager, "ALTER TABLE e ADD COLUMN b AS (a + 1) STORED");
        run(pager, "INSERT INTO e(a) VALUES (3)");
        assert_eq!(select(pager, "SELECT * FROM e"), "3|4");

        // Renaming a referenced column rewrites the expression.
        run(pager, "CREATE TABLE r(a INT, b AS (a + 1))");
        run(pager, "ALTER TABLE r RENAME COLUMN a TO z");
        run(pager, "INSERT INTO r(z) VALUES (2)");
        assert_eq!(select(pager, "SELECT * FROM r"), "2|3");

        // Dropping a generated column works; dropping one it references
        // fails while the expression is being revalidated.
        run(pager, "CREATE TABLE d2(a INT, b INT, c AS (b + 1))");
        run(pager, "ALTER TABLE d2 DROP COLUMN c");
        assert_eq!(
            select(pager, "PRAGMA table_info(d2)"),
            "0|a|INT|0||0\n1|b|INT|0||0"
        );
        run(pager, "CREATE TABLE d3(a INT, b INT, c AS (b + 1))");
        assert_eq!(
            error(pager, "ALTER TABLE d3 DROP COLUMN b"),
            "error in table d3 after drop column: no such column: b"
        );
    });
}
