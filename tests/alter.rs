//! ALTER TABLE: schema-text rewrites and row transforms.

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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-alter-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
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

fn select(pager: &mut Pager, sql: &str) -> String {
    render(&executor::execute(pager, sql).unwrap().rows)
}

fn run(pager: &mut Pager, sql: &str) {
    executor::execute(pager, sql).unwrap();
}

fn schema_sql(pager: &mut Pager, name: &str) -> String {
    let result = executor::execute(
        pager,
        &format!("SELECT sql FROM sqlite_schema WHERE name = '{name}'"),
    )
    .unwrap();
    result.rows[0][0].to_cli_string()
}

#[test]
fn add_column_default_is_visible_on_old_rows() {
    let db = temp_db("add_default");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        run(&mut pager, "CREATE TABLE t(a)");
        run(&mut pager, "INSERT INTO t VALUES (1), (2)");
        run(&mut pager, "ALTER TABLE t ADD COLUMN b TEXT DEFAULT 'x'");
        assert_eq!(
            select(&mut pager, "SELECT a, b FROM t ORDER BY a"),
            "1|x\n2|x"
        );
        assert_eq!(
            select(&mut pager, "SELECT typeof(b), b FROM t LIMIT 1"),
            "text|x"
        );
        run(&mut pager, "INSERT INTO t(a) VALUES (3)");
        assert_eq!(
            select(&mut pager, "SELECT a, b FROM t ORDER BY a"),
            "1|x\n2|x\n3|x"
        );
        assert_eq!(
            schema_sql(&mut pager, "t"),
            "CREATE TABLE t(a, b TEXT DEFAULT 'x')"
        );
    }
    let mut pager = Pager::open(&db).unwrap();
    assert_eq!(
        select(&mut pager, "SELECT a, b FROM t ORDER BY a"),
        "1|x\n2|x\n3|x"
    );
    cleanup(&db);
}

#[test]
fn add_column_integer_default_gets_affinity() {
    let db = temp_db("add_affinity");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a)");
    run(&mut pager, "INSERT INTO t VALUES (1)");
    run(
        &mut pager,
        "ALTER TABLE t ADD COLUMN b INTEGER DEFAULT '42'",
    );
    assert_eq!(
        select(&mut pager, "SELECT typeof(b), b FROM t"),
        "integer|42"
    );
    cleanup(&db);
}

#[test]
fn add_column_goes_before_table_constraints() {
    let db = temp_db("add_constraint");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a, PRIMARY KEY(a))");
    run(&mut pager, "ALTER TABLE t ADD COLUMN b TEXT");
    assert_eq!(
        schema_sql(&mut pager, "t"),
        "CREATE TABLE t(a, b TEXT, PRIMARY KEY(a))"
    );
    cleanup(&db);
}

#[test]
fn add_column_rejections() {
    let db = temp_db("add_reject");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a)");
    run(&mut pager, "INSERT INTO t VALUES (1)");
    assert!(executor::execute(&mut pager, "ALTER TABLE t ADD COLUMN a").is_err());
    assert!(executor::execute(&mut pager, "ALTER TABLE t ADD COLUMN b PRIMARY KEY").is_err());
    assert!(executor::execute(&mut pager, "ALTER TABLE t ADD COLUMN b UNIQUE").is_err());
    assert!(executor::execute(&mut pager, "ALTER TABLE t ADD COLUMN b NOT NULL").is_err());
    assert!(
        executor::execute(
            &mut pager,
            "ALTER TABLE t ADD COLUMN b DEFAULT CURRENT_TIMESTAMP"
        )
        .is_err()
    );
    // NOT NULL with a non-NULL default is allowed.
    run(&mut pager, "ALTER TABLE t ADD COLUMN b NOT NULL DEFAULT 5");
    assert_eq!(select(&mut pager, "SELECT a, b FROM t"), "1|5");
    cleanup(&db);
}

#[test]
fn drop_column_rewrites_rows_and_keeps_rowids() {
    let db = temp_db("drop_rows");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c)",
    );
    run(
        &mut pager,
        "INSERT INTO t(id, a, b, c) VALUES (10, 1, 'x', 2.5), (20, 3, 'y', 4.5), (30, 5, NULL, 6.5)",
    );
    run(&mut pager, "ALTER TABLE t DROP COLUMN b");
    assert_eq!(
        select(&mut pager, "SELECT id, a, c FROM t ORDER BY id"),
        "10|1|2.5\n20|3|4.5\n30|5|6.5"
    );
    assert_eq!(
        schema_sql(&mut pager, "t"),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, c)"
    );
    run(&mut pager, "INSERT INTO t(a, c) VALUES (7, 8.5)");
    assert_eq!(
        select(&mut pager, "SELECT id, a, c FROM t ORDER BY id"),
        "10|1|2.5\n20|3|4.5\n30|5|6.5\n31|7|8.5"
    );
    cleanup(&db);
}

#[test]
fn drop_last_column_removes_adjacent_separator() {
    let db = temp_db("drop_last");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a, b, c, PRIMARY KEY(a))");
    run(&mut pager, "INSERT INTO t VALUES (1, 2, 3)");
    run(&mut pager, "ALTER TABLE t DROP COLUMN c");
    assert_eq!(
        schema_sql(&mut pager, "t"),
        "CREATE TABLE t(a, b, PRIMARY KEY(a))"
    );
    assert_eq!(select(&mut pager, "SELECT a, b FROM t"), "1|2");
    cleanup(&db);
}

#[test]
fn drop_column_rejections() {
    let db = temp_db("drop_reject");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(
        &mut pager,
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE, c)",
    );
    assert!(executor::execute(&mut pager, "ALTER TABLE t DROP COLUMN a").is_err());
    assert!(executor::execute(&mut pager, "ALTER TABLE t DROP COLUMN b").is_err());
    assert!(executor::execute(&mut pager, "ALTER TABLE t DROP COLUMN zz").is_err());
    run(&mut pager, "CREATE INDEX i ON t(c)");
    assert!(executor::execute(&mut pager, "ALTER TABLE t DROP COLUMN c").is_err());
    run(&mut pager, "CREATE TABLE u(a)");
    assert!(executor::execute(&mut pager, "ALTER TABLE u DROP COLUMN a").is_err());
    cleanup(&db);
}

#[test]
fn rename_table_updates_index_view_and_trigger_sql() {
    let db = temp_db("rename_table");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a, b)");
    run(&mut pager, "INSERT INTO t VALUES (1, 2)");
    run(&mut pager, "CREATE INDEX i ON t(a)");
    run(&mut pager, "CREATE VIEW v AS SELECT a FROM t");
    run(
        &mut pager,
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET b = new.b; END",
    );
    run(&mut pager, "ALTER TABLE t RENAME TO u");
    assert_eq!(schema_sql(&mut pager, "u"), "CREATE TABLE \"u\"(a, b)");
    assert_eq!(schema_sql(&mut pager, "i"), "CREATE INDEX i ON \"u\"(a)");
    assert_eq!(
        schema_sql(&mut pager, "v"),
        "CREATE VIEW v AS SELECT a FROM \"u\""
    );
    assert_eq!(
        schema_sql(&mut pager, "tr"),
        "CREATE TRIGGER tr AFTER INSERT ON \"u\" BEGIN UPDATE \"u\" SET b = new.b; END"
    );
    assert_eq!(select(&mut pager, "SELECT * FROM u"), "1|2");
    assert_eq!(select(&mut pager, "SELECT * FROM v"), "1");
    run(&mut pager, "INSERT INTO u VALUES (3, 4)");
    assert_eq!(select(&mut pager, "SELECT * FROM u ORDER BY a"), "1|4\n3|4");
    assert!(executor::execute(&mut pager, "ALTER TABLE u RENAME TO v").is_err());
    cleanup(&db);
}

#[test]
fn rename_column_updates_index_and_view_sql() {
    let db = temp_db("rename_column");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a, b)");
    run(&mut pager, "INSERT INTO t VALUES (1, 2)");
    run(&mut pager, "CREATE INDEX i ON t(a)");
    run(&mut pager, "CREATE VIEW v AS SELECT a FROM t");
    run(&mut pager, "ALTER TABLE t RENAME COLUMN a TO z");
    assert_eq!(schema_sql(&mut pager, "t"), "CREATE TABLE t(z, b)");
    assert_eq!(schema_sql(&mut pager, "i"), "CREATE INDEX i ON t(z)");
    assert_eq!(
        schema_sql(&mut pager, "v"),
        "CREATE VIEW v AS SELECT z FROM t"
    );
    assert_eq!(select(&mut pager, "SELECT z, b FROM t"), "1|2");
    assert_eq!(select(&mut pager, "SELECT z FROM v"), "1");
    assert!(executor::execute(&mut pager, "ALTER TABLE t RENAME COLUMN z TO b").is_err());
    assert!(executor::execute(&mut pager, "ALTER TABLE t RENAME COLUMN nope TO q").is_err());
    cleanup(&db);
}

#[test]
fn operations_persist_across_reopen() {
    let db = temp_db("persist");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        run(&mut pager, "CREATE TABLE t(a, b, c)");
        run(&mut pager, "INSERT INTO t VALUES (1, 2, 3), (4, 5, 6)");
        run(&mut pager, "ALTER TABLE t ADD COLUMN d TEXT DEFAULT 'x'");
        run(&mut pager, "ALTER TABLE t DROP COLUMN b");
        run(&mut pager, "ALTER TABLE t RENAME COLUMN c TO cc");
        run(&mut pager, "ALTER TABLE t RENAME TO u");
    }
    let mut pager = Pager::open(&db).unwrap();
    assert_eq!(
        select(&mut pager, "SELECT rowid, a, cc, d FROM u ORDER BY rowid"),
        "1|1|3|x\n2|4|6|x"
    );
    assert_eq!(
        schema_sql(&mut pager, "u"),
        "CREATE TABLE \"u\"(a, cc, d TEXT DEFAULT 'x')"
    );
    cleanup(&db);
}

#[test]
fn drop_column_reports_dependent_objects() {
    let db = temp_db("drop_deps");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t(a, b, c)");
    run(&mut pager, "CREATE VIEW v AS SELECT b FROM t");
    let error = executor::execute(&mut pager, "ALTER TABLE t DROP COLUMN b").unwrap_err();
    assert!(
        matches!(error, Error::Message(message) if message.contains("error in view v after drop column"))
    );
    cleanup(&db);
}

#[test]
fn alter_matches_reference_sqlite() {
    const SQLITE3: &str = "no rust/sqlite3";
    if !Path::new(SQLITE3).exists() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let script = "CREATE TABLE t(a, b, c, PRIMARY KEY(a));\
                  INSERT INTO t VALUES(1,2,3),(4,5,6);\
                  ALTER TABLE t ADD COLUMN d TEXT DEFAULT 'x';\
                  ALTER TABLE t DROP COLUMN b;\
                  CREATE INDEX i ON t(c);\
                  CREATE VIEW v AS SELECT c, d FROM t;\
                  CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET c = new.c; END;\
                  ALTER TABLE t RENAME COLUMN c TO cc;\
                  ALTER TABLE t RENAME TO u;\
                  INSERT INTO u VALUES(7,8,9);";
    let ref_db = temp_db("oracle_ref");
    let our_db = temp_db("oracle_our");
    let _ = fs::remove_file(&ref_db);
    let _ = fs::remove_file(&our_db);
    let output = Command::new(SQLITE3)
        .arg(&ref_db)
        .arg(script)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut our = Pager::open_or_create(&our_db).unwrap();
    executor::execute_all(&mut our, script).unwrap();
    let mut reference = Pager::open(&ref_db).unwrap();
    for query in [
        "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name",
        "SELECT rowid, a, cc, d FROM u ORDER BY rowid",
        "SELECT cc, d FROM v ORDER BY cc",
    ] {
        assert_eq!(
            select(&mut our, query),
            select(&mut reference, query),
            "{query}"
        );
    }
    drop(our);
    drop(reference);
    cleanup(&ref_db);
    cleanup(&our_db);
}
