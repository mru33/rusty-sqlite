//! Differential tests for index range scans and index-ordered results.
//!
//! Rows come back in index order (as the oracle returns them when it walks
//! an index), so queries without ORDER BY compare exact row order too.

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
        "rusty-sqlite-planner-range-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("range.db");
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
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "planner range differential mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

fn text_seed() -> String {
    let mut values = Vec::new();
    for i in 0..80 {
        let a = if i % 9 == 0 {
            "NULL".to_owned()
        } else {
            format!("'k{}'", i % 12)
        };
        values.push(format!("({a}, {i})"));
    }
    format!(
        "CREATE TABLE t(a TEXT, b INTEGER);\
         CREATE INDEX ia ON t(a);\
         INSERT INTO t VALUES {};",
        values.join(", ")
    )
}

#[test]
fn text_range_scans_match_the_oracle() {
    check(
        "text",
        &text_seed(),
        &[
            "SELECT a, b FROM t WHERE a > 'k4'",
            "SELECT a, b FROM t WHERE a >= 'k4'",
            "SELECT a, b FROM t WHERE a < 'k4'",
            "SELECT a, b FROM t WHERE a <= 'k4'",
            "SELECT a, b FROM t WHERE a BETWEEN 'k2' AND 'k6'",
            "SELECT a, b FROM t WHERE a > 'k2' AND a < 'k8'",
            "SELECT a, b FROM t WHERE a IS NULL",
            "SELECT a, b FROM t WHERE a IS NOT NULL AND a < 'k1'",
            // Index order satisfies these without a sort.
            "SELECT a, b FROM t ORDER BY a",
            "SELECT a, b FROM t ORDER BY a DESC",
            "SELECT a, b FROM t WHERE a > 'k2' ORDER BY a",
            "SELECT a, b FROM t WHERE a > 'k2' ORDER BY a DESC",
            "SELECT a, b FROM t ORDER BY a LIMIT 5",
            "SELECT a, b FROM t ORDER BY a DESC LIMIT 5 OFFSET 2",
            // Covering index reads: only indexed columns are projected.
            "SELECT a FROM t ORDER BY a",
            "SELECT a FROM t WHERE a > 'k4'",
            "SELECT a, b FROM t ORDER BY a, b",
            "SELECT b FROM t",
            "SELECT count(*) FROM t WHERE a >= 'k2'",
            "SELECT rowid FROM t WHERE a = 'k3'",
            // IN scans the index in key order, like SQLite's repeated seeks.
            "SELECT a, b FROM t WHERE a IN ('k2', 'k5')",
            "SELECT a, b FROM t WHERE a IN ('k5', 'k2')",
            "SELECT a, b FROM t WHERE a IN ('k2', 'k5') AND b > 10",
            "SELECT a, b FROM t WHERE a IN (SELECT a FROM t WHERE b < 20)",
        ],
    );
}

fn composite_seed() -> String {
    let mut values = Vec::new();
    for i in 0..90 {
        values.push(format!("('p{}', {}, 'c{i}')", i % 4, (i * 7) % 13));
    }
    format!(
        "CREATE TABLE ct(a TEXT, b INTEGER, c TEXT);\
         CREATE INDEX iab ON ct(a, b);\
         INSERT INTO ct VALUES {};",
        values.join(", ")
    )
}

#[test]
fn composite_prefix_ranges_match_the_oracle() {
    check(
        "composite",
        &composite_seed(),
        &[
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b > 5",
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b >= 5",
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b < 5",
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b BETWEEN 3 AND 8",
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b = 5",
            "SELECT a, b, c FROM ct WHERE a > 'p1' AND b = 5",
            // The index is a prefix of ORDER BY: the first two keys are free.
            "SELECT a, b, c FROM ct ORDER BY a, b",
            "SELECT a, b, c FROM ct ORDER BY a, b DESC",
            "SELECT a, b, c FROM ct ORDER BY a DESC, b DESC",
            "SELECT a, b, c FROM ct WHERE a = 'p2' ORDER BY b DESC",
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b IN (3, 5, 9)",
        ],
    );
}

fn numeric_seed() -> String {
    let mut values = Vec::new();
    for i in 0..60 {
        values.push(format!("({}, 'v{i}')", (i * 13) % 31 - 8));
    }
    values.push("(NULL, 'null')".to_owned());
    values.push("('12', 'text12')".to_owned());
    values.push("(12.5, 'real')".to_owned());
    format!(
        "CREATE TABLE n(i INTEGER, s TEXT);\
         CREATE INDEX ni ON n(i);\
         INSERT INTO n VALUES {};",
        values.join(", ")
    )
}

#[test]
fn numeric_affinity_ranges_match_the_oracle() {
    check(
        "numeric",
        &numeric_seed(),
        &[
            "SELECT i, s FROM n WHERE i > 5",
            "SELECT i, s FROM n WHERE i >= 5",
            "SELECT i, s FROM n WHERE i < 0",
            "SELECT i, s FROM n WHERE i <= 0",
            "SELECT i, s FROM n WHERE i BETWEEN -2 AND 7",
            "SELECT i, s FROM n WHERE i > '5'",
            "SELECT i, s FROM n WHERE i = 12",
            "SELECT i, s FROM n ORDER BY i",
            "SELECT i, s FROM n ORDER BY i DESC",
        ],
    );
}

fn nocase_seed() -> String {
    "CREATE TABLE s(id INTEGER, v TEXT COLLATE NOCASE);\
     CREATE INDEX sv ON s(v);\
     INSERT INTO s VALUES (1,'Abc'),(2,'abc'),(3,'ABD'),(4,'abd'),(5,NULL),\
         (6,'B'),(7,'a'),(8,'ABC '),(9,'zzz'),(10,'bcd');"
        .to_owned()
}

#[test]
fn collation_ranges_match_the_oracle() {
    check(
        "nocase",
        &nocase_seed(),
        &[
            "SELECT id, v FROM s WHERE v > 'abc'",
            "SELECT id, v FROM s WHERE v >= 'abc'",
            "SELECT id, v FROM s WHERE v < 'b'",
            "SELECT id, v FROM s WHERE v BETWEEN 'abc' AND 'b'",
            "SELECT id, v FROM s ORDER BY v",
            "SELECT id, v FROM s ORDER BY v DESC",
        ],
    );
}

fn desc_seed() -> String {
    let mut values = Vec::new();
    for i in 0..50 {
        let x = char::from(b'a' + (i % 15) as u8);
        values.push(format!("('{x}', {i})"));
    }
    format!(
        "CREATE TABLE dr(x TEXT, y INTEGER);\
         CREATE INDEX dri ON dr(x DESC);\
         INSERT INTO dr VALUES {};",
        values.join(", ")
    )
}

#[test]
fn descending_index_ranges_match_the_oracle() {
    check(
        "desc",
        &desc_seed(),
        &[
            // Without ORDER BY, SQLite walks the descending index; the range
            // is filtered after the walk, so the row order still matches.
            "SELECT x, y FROM dr WHERE x > 'e'",
            "SELECT x, y FROM dr WHERE x >= 'e'",
            "SELECT x, y FROM dr WHERE x < 'e'",
            "SELECT x, y FROM dr WHERE x BETWEEN 'c' AND 'h'",
            "SELECT x, y FROM dr WHERE x = 'e'",
            "SELECT x, y FROM dr ORDER BY x",
            "SELECT x, y FROM dr ORDER BY x DESC",
        ],
    );
}
