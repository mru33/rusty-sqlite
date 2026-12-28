//! Regression tests for outer-scope projection and empty-projection decode.
//!
//! Correlated subqueries can carry outer-scope table markers (`\u{1}1:t`)
//! produced when select-list aliases are substituted into nested queries.
//! Projection must still recognise the referenced outer table. Separately,
//! projecting away every stored column must not skip record validation.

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
        "rusty-sqlite-from-outer-projection-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    dir.join("fixture.db")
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
fn correlated_outer_alias_projection_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("aliases");
    sqlite3(
        &db,
        "CREATE TABLE outer_t(id INTEGER PRIMARY KEY, k INTEGER, v TEXT, g INTEGER);\
         INSERT INTO outer_t VALUES\
            (1, 10, 'aa', 1), (2, 20, 'bb', 1), (3, 10, 'cc', 2), (4, NULL, 'dd', 2);\
         CREATE TABLE inner_t(id INTEGER PRIMARY KEY, k INTEGER, w TEXT);\
         INSERT INTO inner_t VALUES\
            (1, 10, 'aa'), (2, 20, 'bb'), (3, 10, 'cc'), (4, 30, 'dd');\
         CREATE TABLE same(id INTEGER PRIMARY KEY, k INTEGER, v TEXT);\
         INSERT INTO same VALUES\
            (1, 10, 'aa'), (2, 10, 'zz'), (3, 30, 'cc'), (4, 30, 'yy');",
    );

    check_queries(
        &db,
        &[
            // Qualified outer references from a correlated subquery.
            "SELECT id, (SELECT count(*) FROM inner_t WHERE inner_t.k = outer_t.k) FROM outer_t ORDER BY id",
            "SELECT id FROM outer_t WHERE EXISTS (SELECT 1 FROM inner_t WHERE inner_t.k = outer_t.k) ORDER BY id",
            // Select-list aliases substituted into nested subqueries carry
            // outer-scope markers on their table qualifier.
            "SELECT id, v AS vv FROM outer_t WHERE EXISTS (SELECT 1 FROM inner_t WHERE inner_t.k = outer_t.k AND inner_t.w <> vv) ORDER BY id",
            "SELECT id, k AS kk FROM outer_t WHERE id IN (SELECT id FROM inner_t WHERE inner_t.k = outer_t.k AND inner_t.id <> kk) ORDER BY id",
            "SELECT id, g AS gg FROM outer_t WHERE EXISTS (SELECT 1 FROM inner_t WHERE inner_t.id = outer_t.g + gg) ORDER BY id",
            // Correlated subquery in ORDER BY over multiple rows.
            "SELECT id, v AS vv FROM outer_t ORDER BY (SELECT count(*) FROM inner_t WHERE inner_t.w = vv), id",
            // Inner and outer scopes sharing the same table name.
            "SELECT o.id, o.v AS vv FROM same o WHERE EXISTS (SELECT 1 FROM same i WHERE i.k = o.k AND i.v <> vv) ORDER BY o.id",
            "SELECT id, v AS vv FROM same WHERE EXISTS (SELECT 1 FROM same AS s WHERE s.k = same.k AND s.v <> vv) ORDER BY id",
            "SELECT o.id, o.v AS vv FROM same o WHERE EXISTS (SELECT 1 FROM same i JOIN inner_t ii ON i.id = ii.id WHERE i.k = o.k AND ii.w <> vv) ORDER BY o.id",
        ],
    );
}

#[test]
fn corrupt_records_are_rejected_when_projection_is_empty() {
    let db = setup("corrupt");
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        for sql in [
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INTEGER)",
            "INSERT INTO t VALUES (1, 'hello', 7), (2, 'world', 8)",
            "CREATE TABLE l(id INTEGER PRIMARY KEY, k INTEGER)",
            "INSERT INTO l VALUES (1, 1), (2, 2)",
        ] {
            executor::execute(&mut pager, sql).unwrap();
        }
    }
    assert_eq!(ours(&db, "SELECT id FROM t ORDER BY id").unwrap(), "1\n2");

    let payload = rusty_sqlite::storage::record::encode(&[
        Value::Null,
        Value::Text("hello".to_owned()),
        Value::Integer(7),
    ]);
    let mut bytes = fs::read(&db).unwrap();
    let offset = bytes
        .windows(payload.len())
        .position(|window| window == payload)
        .expect("encoded record payload not found in database file");
    // Inflate the TEXT field's serial type so its declared body runs past the
    // end of the record payload, making the record body truncated.
    let header_offset = offset + 1;
    assert_eq!(bytes[header_offset + 1], 23, "expected 5-byte text serial type");
    bytes[header_offset + 1] = 25;
    fs::write(&db, &bytes).unwrap();

    // Plain scan projecting only the rowid alias: the stored-column mask is
    // all false, but the corrupt record body must still be rejected.
    let scan = ours(&db, "SELECT id FROM t ORDER BY id").unwrap_err();
    assert!(
        matches!(scan, Error::InvalidDatabase(_)),
        "expected InvalidDatabase from plain scan, got {scan}"
    );

    // Join probe projecting only the left column: the right table's mask is
    // all false (its join key is the rowid alias), but its record must still
    // be validated.
    let probe = ours(&db, "SELECT l.id FROM l JOIN t ON l.k = t.id ORDER BY l.id").unwrap_err();
    assert!(
        matches!(probe, Error::InvalidDatabase(_)),
        "expected InvalidDatabase from join probe, got {probe}"
    );
}
