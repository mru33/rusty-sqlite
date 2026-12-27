//! Targeted differential test for ORDER BY + LIMIT/OFFSET top-N behavior.

use std::{fs, path::{Path, PathBuf}, process::Command};
use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool { Path::new(SQLITE3).exists() }

#[derive(Debug)]
struct Outcome { success: bool, stdout: String, stderr: String }

fn oracle_run(db: &Path, sql: &str) -> Outcome {
    let output = Command::new(SQLITE3).arg(db).arg(sql).output().expect("run oracle");
    Outcome { success: output.status.success(), stdout: String::from_utf8_lossy(&output.stdout).into_owned(), stderr: String::from_utf8_lossy(&output.stderr).into_owned() }
}

fn render(results: &[executor::QueryResult]) -> String {
    results.iter().flat_map(|r| r.rows.iter()).map(|row| row.iter().map(Value::to_cli_string).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join("\n")
}

fn ours_run(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open(db).expect("open db");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Outcome { success: true, stdout: render(std::slice::from_ref(&result)), stderr: String::new() },
        Err(error) => Outcome { success: false, stdout: String::new(), stderr: error.to_string() },
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-order-topn-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(name: &str) -> PathBuf {
    let dir = temp_dir(name);
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn diff(name: &str, db: &Path, sql: &str) {
    let expected = oracle_run(db, sql);
    let actual = ours_run(db, sql);
    assert_eq!(expected.success, actual.success, "{name}: success mismatch\nsql: {sql}\nours stderr: {}\nref stderr: {}", actual.stderr, expected.stderr);
    if expected.success {
        assert_eq!(expected.stdout.trim_end(), actual.stdout.trim_end(), "{name}: output mismatch\nsql: {sql}");
    }
}

#[test]
fn order_by_limit_offset_text_and_numeric() {
    if !oracle_available() { eprintln!("skipping: oracle missing"); return; }
    let db = setup("basic");
    let seed = oracle_run(&db, "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, s TEXT);
        INSERT INTO t(v,s) VALUES(5,'row 5');
        INSERT INTO t(v,s) VALUES(2,'row 2');
        INSERT INTO t(v,s) VALUES(10,'row 10');
        INSERT INTO t(v,s) VALUES(1,'row 1');
        INSERT INTO t(v,s) VALUES(3,'row 3');
        INSERT INTO t(v,s) VALUES(8,'row 8');
        INSERT INTO t(v,s) VALUES(7,'row 7');
        INSERT INTO t(v,s) VALUES(6,'row 6');
        INSERT INTO t(v,s) VALUES(4,'row 4');
        INSERT INTO t(v,s) VALUES(9,'row 9');");
    assert!(seed.success, "{}", seed.stderr);

    for sql in [
        "SELECT s FROM t ORDER BY s LIMIT 3;",
        "SELECT s FROM t ORDER BY s LIMIT 10 OFFSET 3;",
        "SELECT s FROM t ORDER BY s DESC LIMIT 4;",
        "SELECT id FROM t ORDER BY v DESC LIMIT 3 OFFSET 2;",
        "SELECT id, v FROM t ORDER BY v ASC LIMIT 5;",
        "SELECT id, v FROM t ORDER BY v ASC LIMIT 0;",
        "SELECT id, v FROM t ORDER BY v ASC LIMIT -1 OFFSET 5;",
        "SELECT s FROM t ORDER BY s LIMIT 2 OFFSET 100;",
    ] {
        diff("basic", &db, sql);
    }
}

#[test]
fn order_by_limit_offset_ties_stable() {
    if !oracle_available() { eprintln!("skipping: oracle missing"); return; }
    let db = setup("ties");
    let seed = oracle_run(&db, "CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, payload TEXT);
        INSERT INTO t(g,payload) VALUES(1,'a');
        INSERT INTO t(g,payload) VALUES(2,'b');
        INSERT INTO t(g,payload) VALUES(1,'c');
        INSERT INTO t(g,payload) VALUES(2,'d');
        INSERT INTO t(g,payload) VALUES(1,'e');
        INSERT INTO t(g,payload) VALUES(2,'f');
        INSERT INTO t(g,payload) VALUES(1,'g');");
    assert!(seed.success, "{}", seed.stderr);

    // Ties on ORDER BY key: SQLite keeps rowid/input order for ties; LIMIT must
    // respect that same ordering.
    for sql in [
        "SELECT id, g, payload FROM t ORDER BY g LIMIT 4;",
        "SELECT id, g, payload FROM t ORDER BY g LIMIT 3 OFFSET 2;",
        "SELECT id, payload FROM t ORDER BY g DESC LIMIT 4 OFFSET 1;",
    ] {
        diff("ties", &db, sql);
    }
}
