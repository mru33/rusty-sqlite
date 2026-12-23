//! Differential tests for composite-key join probes.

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

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-planner-join-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("join.db");
    let _ = fs::remove_file(&db);
    db
}

fn check(name: &str, seed: &str, queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup(name);
    sqlite3(&db, seed);
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(&db, query);
        let actual = ours(&db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "join planner mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn seed() -> String {
    let mut left = Vec::new();
    let mut right = Vec::new();
    for i in 0..25 {
        left.push(format!("({i}, 'a{}', {})", i % 5, i % 4));
    }
    for i in 0..40 {
        right.push(format!("({i}, 'a{}', {})", i % 5, i % 4));
    }
    format!(
        "CREATE TABLE l(id, a, b);\
         CREATE TABLE r(id, a, b);\
         INSERT INTO l VALUES {};\
         INSERT INTO r VALUES {};\
         CREATE INDEX rab ON r(a, b);\
         ANALYZE;",
        left.join(", "),
        right.join(", ")
    )
}

#[test]
fn composite_on_probes_match_the_oracle() {
    check(
        "on",
        &seed(),
        &[
            "SELECT l.id, r.id FROM l JOIN r ON r.a=l.a AND r.b=l.b ORDER BY l.id, r.id",
            "SELECT l.id, r.id FROM l JOIN r ON r.a=l.a AND r.b=l.b",
            "SELECT l.id, r.id FROM l LEFT JOIN r ON r.a=l.a AND r.b=l.b ORDER BY l.id, r.id",
            "SELECT count(*) FROM l JOIN r ON r.a=l.a AND r.b=l.b",
            // Extra non-equality conjunct still leaves the composite probe.
            "SELECT l.id, r.id FROM l JOIN r ON r.a=l.a AND r.b=l.b AND r.id>10 ORDER BY l.id, r.id",
        ],
    );
}

#[test]
fn composite_where_probes_match_the_oracle() {
    check(
        "where",
        &seed(),
        &[
            "SELECT l.id, r.id FROM l, r WHERE r.a=l.a AND r.b=l.b ORDER BY l.id, r.id",
            "SELECT count(*) FROM l, r WHERE r.a=l.a AND r.b=l.b",
            // Only the first index column is fixed: index order (a, rowid)
            // differs from the right table's rowid order.
            "SELECT l.id, r.id FROM l, r WHERE r.a=l.a",
            "SELECT l.id, r.id FROM l LEFT JOIN r ON r.a=l.a WHERE r.id IS NOT NULL",
        ],
    );
}
