//! Differential test: a rowid range/lookup satisfies ORDER BY rowid.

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
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn oracle_details(db: &Path, query: &str) -> Vec<String> {
    let output = sqlite3(db, &format!("EXPLAIN QUERY PLAN {query}"));
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            const KEYWORDS: [&str; 8] = [
                "SCAN ",
                "SEARCH ",
                "USE TEMP",
                "LIST SUBQUERY",
                "SCALAR SUBQUERY",
                "CORRELATED ",
                "COMPOUND QUERY",
                "MATERIALIZE",
            ];
            KEYWORDS
                .iter()
                .filter_map(|keyword| line.find(keyword))
                .min()
                .map(|position| line[position..].trim_end().to_owned())
        })
        .collect()
}

fn our_details(db: &Path, query: &str) -> Vec<String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let plan = executor::execute(&mut pager, &format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap_or_else(|error| panic!("plan failed: {error}\nSQL: {query}"));
    plan.rows
        .iter()
        .filter_map(|row| match row.last() {
            Some(Value::Text(detail)) => Some(detail.clone()),
            _ => None,
        })
        .collect()
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-rowid-order-eqp-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("eqp.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn rowid_range_search_satisfies_order_by_rowid() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("rowid");
    sqlite3(
        &db,
        "CREATE TABLE t(x); INSERT INTO t VALUES(1),(2),(3),(4),(5),(6),(7),(8),(9),(10);",
    );
    let queries = [
        "SELECT * FROM t WHERE rowid > 5 ORDER BY rowid",
        "SELECT * FROM t WHERE rowid >= 5 ORDER BY rowid DESC",
        "SELECT * FROM t WHERE rowid BETWEEN 2 AND 8 ORDER BY rowid",
        "SELECT * FROM t WHERE rowid = 3 ORDER BY rowid",
        "SELECT * FROM t WHERE rowid < 5 ORDER BY rowid",
    ];
    let mut failures = Vec::new();
    for query in queries {
        let expected = oracle_details(&db, query);
        let actual = our_details(&db, query);
        if actual != expected {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "query plan mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn rowid_alias_range_search_satisfies_order_by_alias() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("alias");
    sqlite3(
        &db,
        "CREATE TABLE p(id INTEGER PRIMARY KEY, v); \
         INSERT INTO p VALUES(1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e');",
    );
    let queries = [
        "SELECT * FROM p WHERE id > 2 ORDER BY id",
        "SELECT * FROM p WHERE id >= 2 ORDER BY id DESC",
        "SELECT * FROM p WHERE id BETWEEN 2 AND 4 ORDER BY id",
        "SELECT * FROM p WHERE id = 3 ORDER BY id",
    ];
    let mut failures = Vec::new();
    for query in queries {
        let expected = oracle_details(&db, query);
        let actual = our_details(&db, query);
        if actual != expected {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "query plan mismatches:\n{}",
        failures.join("\n\n")
    );
}
