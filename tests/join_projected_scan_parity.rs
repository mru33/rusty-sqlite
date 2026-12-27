//! Differential tests for projected row decoding under joins.
//!
//! A table scan may decode only the columns a query reads, but join
//! conditions (`ON`, `USING`, `NATURAL`) read columns that never appear in the
//! SELECT list. Decoding them away would turn join keys into NULL and silently
//! drop every match, so these queries must agree with the reference sqlite3.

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
        "sqlite3 failed for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> rusty_sqlite::Result<String> {
    let mut pager = Pager::open(db)?;
    let result = executor::execute(&mut pager, sql)?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-join-projection-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("join_projection.db");
    let _ = fs::remove_file(&db);
    db
}

fn check_queries(db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(db, query);
        let actual = match ours(db, query) {
            Ok(actual) => actual,
            Err(err) => {
                failures.push(format!("query: {query}\n  ours errored: {err}"));
                continue;
            }
        };
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn join_keys_outside_the_select_list_survive_projection() {
    if !oracle_available() {
        return;
    }
    let db = setup("keys");
    let mut pager = Pager::open_or_create(&db).unwrap();
    for sql in [
        "CREATE TABLE l(id INTEGER PRIMARY KEY, k INTEGER, pad TEXT)",
        "CREATE TABLE r(id INTEGER PRIMARY KEY, k INTEGER, pad TEXT)",
        "INSERT INTO l VALUES(1, 10, 'a'), (2, 11, 'b'), (3, 99, 'c')",
        "INSERT INTO r VALUES(10, 10, 'x'), (11, 11, 'y'), (12, 77, 'z')",
    ] {
        executor::execute(&mut pager, sql).unwrap();
    }
    drop(pager);

    check_queries(
        &db,
        &[
            // Join keys are absent from the SELECT list: only `id` is read.
            "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k ORDER BY 1, 2",
            "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k ORDER BY 1, 2",
            "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k ORDER BY 1, 2",
            "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k ORDER BY 1, 2",
            // ON columns with different names on each side.
            "SELECT l.id, r.id FROM l JOIN r ON l.k = r.id ORDER BY 1, 2",
            "SELECT count(*) FROM l JOIN r ON l.pad = r.pad",
            // USING and NATURAL joins read the key implicitly.
            "SELECT l.id, r.id FROM l JOIN r USING(k) ORDER BY 1, 2",
            "SELECT l.id, r.id FROM l LEFT JOIN r USING(k) ORDER BY 1, 2",
            "SELECT l.id, r.id FROM l RIGHT JOIN r USING(k) ORDER BY 1, 2",
            // Keys used by a filter or aggregate as well as the join.
            "SELECT count(*) FROM l JOIN r ON l.k = r.k WHERE r.k > 10",
            "SELECT sum(l.id) FROM l JOIN r ON l.k = r.k GROUP BY r.k ORDER BY r.k",
        ],
    );
}
