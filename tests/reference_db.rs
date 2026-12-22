//! Differential tests against the reference SQLite CLI in `no rust/`.
//!
//! Each test creates a database with the official `sqlite3`, reads it with
//! our engine, and compares the rendered rows with SQLite's own output.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::storage::{pager::Pager, record::Value, schema, table};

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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn render(values: &[Value]) -> String {
    values
        .iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

#[test]
fn reads_rows_written_by_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("rows");
    let _ = fs::remove_file(&db);

    // A long text value forces overflow pages; 500 rows force interior pages.
    let long = "x".repeat(5000);
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE t(a INTEGER, b TEXT, c REAL, d TEXT);\
             CREATE INDEX i_b ON t(b);\
             INSERT INTO t VALUES (1, 'hello', 1.5, '{long}'),\
                                (2, 'world', -2.25, NULL),\
                                (3, NULL, 2.5, 'tail');\
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)\
             INSERT INTO t(b) SELECT 'row ' || i FROM n;"
        ),
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == "index" && entry.name == "i_b")
    );

    let entry = entries.iter().find(|entry| entry.name == "t").unwrap();
    assert_eq!(entry.kind, "table");
    assert!(entry.root_page > 1);

    let rows = table::scan(&mut pager, entry.root_page).unwrap();
    let ours = rows
        .iter()
        .map(|(_rowid, values)| render(values))
        .collect::<Vec<_>>()
        .join("\n");
    let expected = sqlite3(&db, "SELECT * FROM t ORDER BY rowid");
    assert_eq!(ours.trim_end(), expected.trim_end());

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn integer_primary_key_is_stored_as_null_in_the_record() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("rowid_alias");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE u(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO u(v) VALUES ('a'), ('b'), ('c');",
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "u").unwrap();
    let rows = table::scan(&mut pager, entry.root_page).unwrap();

    // The rowid carries the primary key; the column value is stored as NULL.
    assert_eq!(
        rows.iter().map(|(rowid, _)| *rowid).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(rows.iter().all(|(_, values)| values[0] == Value::Null));

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn integral_reals_are_stored_as_integers() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("real_affinity");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE r(x REAL); INSERT INTO r VALUES (2.0), (2.5);",
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "r").unwrap();
    let rows = table::scan(&mut pager, entry.root_page).unwrap();

    // SQLite stores 2.0 as an integer; REAL affinity is applied at query
    // time, which our engine does not model yet.
    assert_eq!(rows[0].1[0], Value::Integer(2));
    assert_eq!(rows[1].1[0], Value::Real(2.5));

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
