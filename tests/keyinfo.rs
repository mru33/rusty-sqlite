//! Differential tests for index key rules: DESC and non-BINARY collations.
//!
//! Each test creates a database with the reference `sqlite3`, then compares
//! our queries (and, for writes, the reference engine's integrity check).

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
        "rusty-sqlite-keyinfo-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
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

fn select(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).unwrap();
    render(&executor::execute(&mut pager, sql).unwrap().rows)
}

/// Compares our result of `sql` with the reference engine's.
fn assert_matches_oracle(db: &Path, sql: &str) {
    let expected = sqlite3(db, sql);
    assert_eq!(select(db, sql), expected.trim_end(), "query: {sql}");
}

#[test]
fn desc_and_nocase_explicit_index_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("explicit");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a TEXT, b TEXT);\
         CREATE INDEX i ON t(a DESC, b COLLATE NOCASE);\
         INSERT INTO t VALUES ('B', 'x'), ('a', 'Y'), ('A', 'y'), ('b', 'z'),\
                              ('a', 'y'), (NULL, 'n');",
    );

    for sql in [
        "SELECT a, b FROM t WHERE a = 'a' ORDER BY a, b;",
        "SELECT a, b FROM t WHERE a = 'A' ORDER BY a, b;",
        "SELECT a, b FROM t WHERE b = 'y' ORDER BY a, b;",
        "SELECT a, b FROM t WHERE a = 'a' COLLATE NOCASE ORDER BY a, b;",
        "SELECT a, b FROM t ORDER BY a DESC, b;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn without_rowid_desc_primary_key_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("wr-desc");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE w(a TEXT, b INTEGER, v TEXT, PRIMARY KEY(a DESC)) WITHOUT ROWID;\
         INSERT INTO w VALUES ('b', 1, 'x'), ('a', 2, 'y'), ('c', 3, 'z');",
    );

    for sql in [
        "SELECT a, b, v FROM w;",
        "SELECT a, b, v FROM w WHERE a = 'b';",
        "SELECT a, b, v FROM w ORDER BY a;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn without_rowid_nocase_composite_primary_key_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("wr-nocase");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE w(a TEXT, b TEXT, v TEXT,\
              PRIMARY KEY(a COLLATE NOCASE, b)) WITHOUT ROWID;\
         INSERT INTO w VALUES ('A', 'x', '1'), ('a', 'y', '2'), ('B', 'x', '3');",
    );

    for sql in [
        "SELECT a, b, v FROM w;",
        "SELECT a, b, v FROM w WHERE a = 'a';",
        "SELECT a, b, v FROM w WHERE a = 'A' COLLATE NOCASE AND b = 'x';",
        "SELECT a, b, v FROM w ORDER BY a, b;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn unique_nocase_autoindex_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("unique-nocase");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE u(a TEXT COLLATE NOCASE UNIQUE, v TEXT);\
         INSERT INTO u VALUES ('A', '1'), ('b', '2');",
    );

    for sql in [
        "SELECT a, v FROM u WHERE a = 'a';",
        "SELECT a, v FROM u WHERE a = 'A';",
        "SELECT a, v FROM u ORDER BY a;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    // The NOCASE autoindex also rejects a differently-cased duplicate.
    let mut pager = Pager::open_rw(&db).unwrap();
    assert!(executor::execute(&mut pager, "INSERT INTO u VALUES ('a', '3');").is_err());
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn our_desc_nocase_index_is_valid_for_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("write-desc-nocase");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a TEXT, b TEXT);\
             INSERT INTO t VALUES ('B', 'x'), ('a', 'Y'), ('A', 'y'), ('b', 'z'),\
                                  ('a', 'y');",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE INDEX i ON t(a DESC, b COLLATE NOCASE);").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE b = 'x';").unwrap();
        executor::execute(&mut pager, "UPDATE t SET a = 'zz' WHERE b = 'z';").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_matches_oracle(&db, "SELECT a, b FROM t ORDER BY a, b;");
    assert_matches_oracle(&db, "SELECT a, b FROM t WHERE a = 'a' ORDER BY a, b;");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
