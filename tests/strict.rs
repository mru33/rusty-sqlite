//! `STRICT` tables: datatype validation, storage-class enforcement and the
//! strict-only `ANY` affinity.

use std::{
    fs,
    path::{Path, PathBuf},
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-strict-{}-{name}", std::process::id()));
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
fn type_names_are_validated_at_create_time() {
    with_db("types", |pager| {
        assert_eq!(
            error(pager, "CREATE TABLE t(a) STRICT"),
            "missing datatype for t.a"
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a VARCHAR(10)) STRICT"),
            "unknown datatype for t.a: \"VARCHAR(10)\""
        );
        assert_eq!(
            error(pager, "CREATE TABLE t(a INT, b) STRICT"),
            "missing datatype for t.b"
        );
        // INT/INTEGER/REAL/TEXT/BLOB/ANY, ASCII case-insensitive, and quoted
        // type names count after unquoting.
        run(
            pager,
            "CREATE TABLE t(a int, b INTEGER, c real, d text, e BlOb, f any, g \"INT\") STRICT",
        );
        // Generated columns need a type too.
        assert_eq!(
            error(pager, "CREATE TABLE g(a INT, b AS (a + 1)) STRICT"),
            "missing datatype for g.b"
        );
        // Types are exact: no trimming and no arguments.
        assert_eq!(
            error(pager, "CREATE TABLE h(a \"INT \") STRICT"),
            "unknown datatype for h.a: \"INT \""
        );
    });
}

#[test]
fn each_storage_class_is_enforced() {
    with_db("classes", |pager| {
        run(
            pager,
            "CREATE TABLE t(a INT, b TEXT, c REAL, d BLOB) STRICT",
        );

        run(pager, "INSERT INTO t VALUES ('1', 2, 3, x'41')");
        assert_eq!(
            select(
                pager,
                "SELECT typeof(a), a, typeof(b), b, typeof(c), c FROM t"
            ),
            "integer|1|text|2|real|3.0"
        );

        assert_eq!(
            error(pager, "INSERT INTO t(a) VALUES (1.5)"),
            "cannot store REAL value in INT column t.a"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(a) VALUES ('abc')"),
            "cannot store TEXT value in INT column t.a"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(a) VALUES (x'41')"),
            "cannot store BLOB value in INT column t.a"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(d) VALUES (1)"),
            "cannot store INT value in BLOB column t.d"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(d) VALUES ('abc')"),
            "cannot store TEXT value in BLOB column t.d"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(d) VALUES (1.0)"),
            "cannot store REAL value in BLOB column t.d"
        );
        assert_eq!(
            error(pager, "INSERT INTO t(c) VALUES ('abc')"),
            "cannot store TEXT value in REAL column t.c"
        );

        // NULL always passes.
        run(pager, "INSERT INTO t VALUES (NULL, NULL, NULL, NULL)");
        assert_eq!(select(pager, "SELECT count(*) FROM t"), "2");
    });
}

#[test]
fn any_has_no_affinity_only_in_strict_tables() {
    with_db("any", |pager| {
        run(pager, "CREATE TABLE strict_any(a ANY) STRICT");
        run(pager, "CREATE TABLE loose_any(a ANY)");
        run(pager, "INSERT INTO strict_any VALUES ('12')");
        run(pager, "INSERT INTO loose_any VALUES ('12')");
        assert_eq!(
            select(pager, "SELECT typeof(a), a FROM strict_any"),
            "text|12"
        );
        assert_eq!(
            select(pager, "SELECT typeof(a), a FROM loose_any"),
            "integer|12"
        );

        // Anything at all is accepted, including blobs and reals.
        run(
            pager,
            "INSERT INTO strict_any VALUES (1), (1.5), (x'41'), (NULL)",
        );
        assert_eq!(
            select(pager, "SELECT typeof(a) FROM strict_any"),
            "text\ninteger\nreal\nblob\nnull"
        );
    });
}

#[test]
fn primary_key_columns_are_implicitly_not_null() {
    with_db("pk", |pager| {
        run(pager, "CREATE TABLE t(a INT PRIMARY KEY, b TEXT) STRICT");
        assert_eq!(
            error(pager, "INSERT INTO t(b) VALUES ('x')"),
            "constraint failed: NOT NULL constraint failed: t.a"
        );
        assert_eq!(
            select(pager, "PRAGMA table_info(t)"),
            "0|a|INT|1||1\n1|b|TEXT|0||0"
        );

        // The exact INTEGER PRIMARY KEY rowid alias is exempt.
        run(
            pager,
            "CREATE TABLE r(a INTEGER PRIMARY KEY, b TEXT) STRICT",
        );
        run(pager, "INSERT INTO r(b) VALUES ('x')");
        assert_eq!(select(pager, "SELECT a, b FROM r"), "1|x");
    });
}

#[test]
fn generated_values_are_affinity_converted_and_checked() {
    with_db("generated", |pager| {
        run(
            pager,
            "CREATE TABLE t(a TEXT, b INT AS (a) STORED, c TEXT AS (a + 1)) STRICT",
        );
        assert_eq!(
            error(pager, "INSERT INTO t(a) VALUES ('x')"),
            "cannot store TEXT value in INT column t.b"
        );
        run(pager, "INSERT INTO t(a) VALUES ('2')");
        assert_eq!(
            select(pager, "SELECT typeof(b), b, typeof(c), c FROM t"),
            "integer|2|text|3"
        );
    });
}

#[test]
fn defaults_are_materialized_and_checked() {
    with_db("defaults", |pager| {
        run(pager, "CREATE TABLE t(a INT DEFAULT 'x') STRICT");
        assert_eq!(
            error(pager, "INSERT INTO t DEFAULT VALUES"),
            "cannot store TEXT value in INT column t.a"
        );

        run(
            pager,
            "CREATE TABLE u(a INT DEFAULT '5', b TEXT DEFAULT 7) STRICT",
        );
        run(pager, "INSERT INTO u DEFAULT VALUES");
        assert_eq!(
            select(pager, "SELECT typeof(a), a, typeof(b), b FROM u"),
            "integer|5|text|7"
        );

        run(pager, "CREATE TABLE v(a INT, b INT DEFAULT 2.5) STRICT");
        assert_eq!(
            error(pager, "INSERT INTO v(a) VALUES (1)"),
            "cannot store REAL value in INT column v.b"
        );
    });
}

#[test]
fn blob_columns_accept_only_blobs() {
    with_db("blob", |pager| {
        run(pager, "CREATE TABLE t(a BLOB) STRICT");
        run(pager, "INSERT INTO t VALUES (x'00ff'), (NULL)");
        assert_eq!(
            select(pager, "SELECT typeof(a), hex(a) FROM t"),
            "blob|00FF\nnull|"
        );
        for (sql, message) in [
            (
                "INSERT INTO t VALUES (1)",
                "cannot store INT value in BLOB column t.a",
            ),
            (
                "INSERT INTO t VALUES ('x')",
                "cannot store TEXT value in BLOB column t.a",
            ),
            (
                "INSERT INTO t VALUES (1.5)",
                "cannot store REAL value in BLOB column t.a",
            ),
        ] {
            assert_eq!(error(pager, sql), message);
        }
    });
}

#[test]
fn the_check_runs_before_before_triggers_and_ignores_conflict_actions() {
    with_db("trigger", |pager| {
        run(pager, "CREATE TABLE t(a INT) STRICT");
        run(pager, "CREATE TABLE log(x)");
        run(
            pager,
            "CREATE TRIGGER ts BEFORE INSERT ON t BEGIN INSERT INTO log VALUES (999); END",
        );
        assert_eq!(
            error(pager, "INSERT INTO t VALUES ('x')"),
            "cannot store TEXT value in INT column t.a"
        );
        assert_eq!(
            error(pager, "INSERT OR IGNORE INTO t VALUES ('y')"),
            "cannot store TEXT value in INT column t.a"
        );
        assert_eq!(
            error(pager, "INSERT OR REPLACE INTO t VALUES ('z')"),
            "cannot store TEXT value in INT column t.a"
        );
        assert_eq!(select(pager, "SELECT count(*) FROM log"), "0");

        // UPDATE follows the same rules.
        run(
            pager,
            "CREATE TRIGGER tu BEFORE UPDATE ON t BEGIN INSERT INTO log VALUES (777); END",
        );
        run(pager, "INSERT INTO t VALUES (1)");
        run(pager, "DELETE FROM log");
        assert_eq!(
            error(pager, "UPDATE OR IGNORE t SET a = 'x'"),
            "cannot store TEXT value in INT column t.a"
        );
        assert_eq!(select(pager, "SELECT count(*) FROM log"), "0");
        assert_eq!(select(pager, "SELECT a FROM t"), "1");
    });
}

#[test]
fn integral_reals_at_the_integer_boundary_keep_their_type() {
    with_db("boundary", |pager| {
        run(pager, "CREATE TABLE t(a NUMERIC)");
        run(
            pager,
            "INSERT INTO t VALUES (9223372036854775808.0), (-9223372036854775808.0), (9223372036854775807.0)",
        );
        assert_eq!(
            select(pager, "SELECT typeof(a), a FROM t"),
            "real|9.2233720368547758e+18\ninteger|-9223372036854775808\nreal|9.2233720368547758e+18"
        );
    });
}
