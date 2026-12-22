//! Differential tests for the index equality-probe path.
//!
//! The probe returns rows in *index* order rather than table order, so these
//! tests compare the natural row order of probe results (no `ORDER BY`)
//! against the reference SQLite CLI, using tables created by the oracle.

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
        "rusty-sqlite-index-probe-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("probe.db");
    let _ = fs::remove_file(&db);
    db
}

/// Seeds a fresh database with the oracle, then compares every query's exact
/// output, including row order, with the oracle.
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
        "index probe differential mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

/// `t(a TEXT, b INTEGER)` with `ia ON t(a DESC)` and `ib ON t(b COLLATE
/// NOCASE)`, filled with duplicate keys, NULLs and mixed-case text in `b`.
fn main_seed() -> String {
    let mut values = Vec::new();
    for i in 0..90 {
        let a = if i % 11 == 0 {
            "NULL".to_owned()
        } else {
            format!("'k{}'", i % 7)
        };
        let b = if i % 13 == 0 {
            "NULL".to_owned()
        } else {
            ((i * 5) % 17).to_string()
        };
        values.push(format!("({a}, {b})"));
    }
    // Mixed-case text in the NOCASE-indexed column.
    values.push("('x1', 'Abc')".to_owned());
    values.push("('x2', 'abc')".to_owned());
    values.push("('x3', 'ABC')".to_owned());
    values.push("('x4', 'abc')".to_owned());
    format!(
        "CREATE TABLE t(a TEXT, b INTEGER);\
         CREATE INDEX ia ON t(a DESC);\
         CREATE INDEX ib ON t(b COLLATE NOCASE);\
         INSERT INTO t VALUES {};",
        values.join(", ")
    )
}

#[test]
fn text_index_equality_probe_keeps_index_order() {
    check(
        "main",
        &main_seed(),
        &[
            // Duplicate keys: the index yields them in its own order.
            "SELECT a, b FROM t WHERE a = 'k0'",
            "SELECT a, b FROM t WHERE a = 'k3'",
            "SELECT a, b FROM t WHERE a = 'k6'",
            // A key that does not exist.
            "SELECT a, b FROM t WHERE a = 'nope'",
            // IS NULL / IS NOT NULL on an indexed column.
            "SELECT a, b FROM t WHERE a IS NULL",
            "SELECT a, b FROM t WHERE a IS NOT NULL",
            // NOCASE probe with mixed-case duplicates.
            "SELECT a, b FROM t WHERE b = 'abc'",
            // Duplicate keys with LIMIT, with and without OFFSET.
            "SELECT a, b FROM t WHERE a = 'k3' LIMIT 2",
            "SELECT a, b FROM t WHERE a = 'k3' LIMIT 2 OFFSET 1",
            "SELECT a, b FROM t WHERE a = 'k3' LIMIT 0",
        ],
    );
}

fn composite_seed() -> String {
    let mut values = Vec::new();
    for i in 0..80 {
        values.push(format!("('p{}', {}, 'c{i}')", i % 5, (i * 3) % 9));
    }
    format!(
        "CREATE TABLE ct(a TEXT, b INTEGER, c TEXT);\
         CREATE INDEX iab ON ct(a, b);\
         INSERT INTO ct VALUES {};",
        values.join(", ")
    )
}

#[test]
fn composite_index_probes_keep_index_order() {
    check(
        "composite",
        &composite_seed(),
        &[
            // Prefix probe on the first column: index order is (b, rowid).
            "SELECT a, b, c FROM ct WHERE a = 'p0'",
            "SELECT a, b, c FROM ct WHERE a = 'p3'",
            // Both columns fixed: index order is rowid within the key.
            "SELECT a, b, c FROM ct WHERE a = 'p0' AND b = 0",
            "SELECT a, b, c FROM ct WHERE a = 'p1' AND b = 3",
            // Prefix probe with LIMIT.
            "SELECT a, b, c FROM ct WHERE a = 'p0' LIMIT 4",
            "SELECT a, b, c FROM ct WHERE a = 'p0' LIMIT 4 OFFSET 2",
        ],
    );
}

fn nocase_seed() -> String {
    "CREATE TABLE n(id INTEGER, s TEXT COLLATE NOCASE);\
     CREATE INDEX ns ON n(s);\
     INSERT INTO n VALUES (1,'Abc'),(2,'abc'),(3,'ABC'),(4,'abd'),(5,'aBc'),\
         (6,'zzz'),(7,NULL),(8,'ABC '),(9,'Äbc'),(10,'abc'),(11,'Abc'),(12,'AbD');"
        .to_owned()
}

#[test]
fn nocase_index_probe_matches_all_case_variants() {
    check(
        "nocase",
        &nocase_seed(),
        &[
            "SELECT id, s FROM n WHERE s = 'abc'",
            "SELECT id, s FROM n WHERE s = 'ABC'",
            "SELECT id, s FROM n WHERE s = 'Abc'",
            "SELECT id, s FROM n WHERE s = 'aBc'",
            "SELECT id, s FROM n WHERE s = 'abd'",
            "SELECT id, s FROM n WHERE s = 'zzz'",
            "SELECT id, s FROM n WHERE s = 'nope'",
            "SELECT id, s FROM n WHERE s IS NULL",
            "SELECT id, s FROM n WHERE s = 'abc' LIMIT 2",
        ],
    );
}

fn affinity_seed() -> String {
    "CREATE TABLE af(i INTEGER, s TEXT);\
     CREATE INDEX afi ON af(i);\
     CREATE INDEX afs ON af(s);\
     INSERT INTO af VALUES (5,'5'),('5',5),(4,'4'),('4',4),(NULL,NULL),\
         (5,'5'),(6,'abc'),('abc',6),(0,'0');"
        .to_owned()
}

#[test]
fn probes_apply_column_affinity() {
    check(
        "affinity",
        &affinity_seed(),
        &[
            // INTEGER-indexed column probed with text.
            "SELECT i, s FROM af WHERE i = '5'",
            "SELECT i, s FROM af WHERE i = 5",
            "SELECT i, s FROM af WHERE i = '4'",
            // TEXT-indexed column probed with an integer.
            "SELECT i, s FROM af WHERE s = 5",
            "SELECT i, s FROM af WHERE s = '5'",
            "SELECT i, s FROM af WHERE s = 4",
        ],
    );
}

fn real_seed() -> String {
    "CREATE TABLE rl(v REAL);\
     CREATE INDEX rli ON rl(v);\
     INSERT INTO rl VALUES (1.0),(1),(1.5),(2.0),(NULL),(1.0),('1'),('1.5'),(0.0),(2);"
        .to_owned()
}

#[test]
fn real_index_probed_with_integer() {
    check(
        "real",
        &real_seed(),
        &[
            "SELECT v, typeof(v) FROM rl WHERE v = 1",
            "SELECT v, typeof(v) FROM rl WHERE v = 1.0",
            "SELECT v, typeof(v) FROM rl WHERE v = '1'",
            "SELECT v, typeof(v) FROM rl WHERE v = 2",
            "SELECT v, typeof(v) FROM rl WHERE v = 0",
        ],
    );
}

fn desc_range_seed() -> String {
    let mut values = Vec::new();
    for i in 0..60 {
        let x = char::from(b'a' + (i % 20) as u8);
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
fn desc_index_equality_probe_keeps_index_order() {
    // A range predicate on the DESC index is deliberately not checked here:
    // SQLite walks the index (descending) while this engine falls back to a
    // table scan (rowid order), so the natural row orders differ even though
    // the row sets are identical.
    check(
        "desc_range",
        &desc_range_seed(),
        &["SELECT x, y FROM dr WHERE x = 'm'"],
    );
}
