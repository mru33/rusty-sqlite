//! Guards for collation handling.
//!
//! The first tests pin *our* current behaviour for `DISTINCT`, `GROUP BY`,
//! compound selects and `count(DISTINCT)`: COMPAT.md documents that those
//! still compare as BINARY even when the column declares NOCASE or RTRIM.
//! Each assertion is non-differential (it asserts our exact output) and is
//! preceded by a `SQLite:` comment recording what the reference engine
//! returns for the same query, so a silent change in either direction shows
//! up in the diff.
//!
//! The later tests are differential coverage for the places where collations
//! already work: comparisons, `ORDER BY` and index equality probes.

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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-collation-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join("guard.db")
}

/// Creates a database with our own engine and runs `setup` in it.
fn create(name: &str, setup: &str) -> PathBuf {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    db
}

fn cleanup(db: &Path) {
    let _ = fs::remove_dir_all(db.parent().unwrap());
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
    let result = executor::execute(pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    render(&result.rows)
}

fn check(pager: &mut Pager, sql: &str, expected: &str) {
    assert_eq!(select(pager, sql), expected, "SQL: {sql}");
}

#[test]
fn nocase_is_ignored_by_distinct_group_by_and_compound_selects() {
    let db = create(
        "nocase-sets",
        "CREATE TABLE n(x TEXT COLLATE NOCASE);\
         INSERT INTO n VALUES ('a'), ('A'), ('b'), ('B');\
         CREATE TABLE m(x TEXT COLLATE NOCASE);\
         INSERT INTO m VALUES ('A'), ('c');",
    );

    {
        let mut pager = Pager::open(&db).unwrap();

        // SQLite: a / b
        check(
            &mut pager,
            "SELECT DISTINCT x FROM n ORDER BY x COLLATE BINARY;",
            "A\nB\na\nb",
        );

        // SQLite: a|2 / b|2
        check(
            &mut pager,
            "SELECT x, count(*) FROM n GROUP BY x ORDER BY x COLLATE BINARY;",
            "A|1\nB|1\na|1\nb|1",
        );

        // SQLite: A / b / c (A is the surviving representative of a/A)
        check(
            &mut pager,
            "SELECT x FROM (SELECT x FROM n UNION SELECT x FROM m) ORDER BY x COLLATE BINARY;",
            "A\nB\na\nb\nc",
        );

        // SQLite: a
        check(
            &mut pager,
            "SELECT x FROM (SELECT x FROM n INTERSECT SELECT x FROM m) ORDER BY x COLLATE BINARY;",
            "A",
        );

        // SQLite: b
        check(
            &mut pager,
            "SELECT x FROM (SELECT x FROM n EXCEPT SELECT x FROM m) ORDER BY x COLLATE BINARY;",
            "B\na\nb",
        );

        // SQLite: 2
        check(&mut pager, "SELECT count(DISTINCT x) FROM n;", "4");

        // ORDER BY already honours NOCASE: SQLite also returns a / A / b / B.
        check(
            &mut pager,
            "SELECT x FROM n ORDER BY x, rowid;",
            "a\nA\nb\nB",
        );
    }

    cleanup(&db);
}

#[test]
fn rtrim_is_ignored_by_distinct_group_by_and_compound_selects() {
    let db = create(
        "rtrim-sets",
        "CREATE TABLE r(y TEXT COLLATE RTRIM);\
         INSERT INTO r VALUES ('a'), ('a '), ('a  '), ('b');",
    );

    {
        let mut pager = Pager::open(&db).unwrap();

        // SQLite: a / b
        check(
            &mut pager,
            "SELECT DISTINCT y FROM r ORDER BY y COLLATE BINARY;",
            "a\na \na  \nb",
        );

        // SQLite: a|3 / b|1
        check(
            &mut pager,
            "SELECT y, count(*) FROM r GROUP BY y ORDER BY y COLLATE BINARY;",
            "a|1\na |1\na  |1\nb|1",
        );

        // SQLite: a / b
        check(
            &mut pager,
            "SELECT y FROM (SELECT y FROM r UNION SELECT y FROM r) ORDER BY y COLLATE BINARY;",
            "a\na \na  \nb",
        );

        // SQLite: a
        check(
            &mut pager,
            "SELECT y FROM (SELECT y FROM r INTERSECT SELECT y FROM r WHERE y = 'a') \
             ORDER BY y COLLATE BINARY;",
            "a\na \na  ",
        );

        // SQLite: b (this one already matches)
        check(
            &mut pager,
            "SELECT y FROM (SELECT y FROM r EXCEPT SELECT y FROM r WHERE y = 'a') \
             ORDER BY y COLLATE BINARY;",
            "b",
        );

        // SQLite: 2
        check(&mut pager, "SELECT count(DISTINCT y) FROM r;", "4");

        // ORDER BY already honours RTRIM: SQLite returns the same rows.
        check(
            &mut pager,
            "SELECT y FROM r ORDER BY y, rowid;",
            "a\na \na  \nb",
        );
    }

    cleanup(&db);
}

#[test]
fn binary_collation_matches_sqlite_for_sets() {
    let db = create(
        "binary-sets",
        "CREATE TABLE b(z TEXT COLLATE BINARY);\
         INSERT INTO b VALUES ('a'), ('A'), ('a '), ('b');",
    );

    {
        let mut pager = Pager::open(&db).unwrap();

        // SQLite: A / a / a(space) / b
        check(
            &mut pager,
            "SELECT DISTINCT z FROM b ORDER BY z;",
            "A\na\na \nb",
        );

        // SQLite: A|1 / a|1 / a(space)|1 / b|1
        check(
            &mut pager,
            "SELECT z, count(*) FROM b GROUP BY z ORDER BY z;",
            "A|1\na|1\na |1\nb|1",
        );

        // SQLite: A / a / a(space) / b
        check(
            &mut pager,
            "SELECT z FROM (SELECT z FROM b UNION SELECT z FROM b) ORDER BY z;",
            "A\na\na \nb",
        );

        // SQLite: a
        check(
            &mut pager,
            "SELECT z FROM (SELECT z FROM b INTERSECT SELECT z FROM b WHERE z = 'a') ORDER BY z;",
            "a",
        );

        // SQLite: A / a(space) / b
        check(
            &mut pager,
            "SELECT z FROM (SELECT z FROM b EXCEPT SELECT z FROM b WHERE z = 'a') ORDER BY z;",
            "A\na \nb",
        );

        // SQLite: 4
        check(&mut pager, "SELECT count(DISTINCT z) FROM b;", "4");

        // SQLite: A / a / a(space) / b
        check(
            &mut pager,
            "SELECT z FROM b ORDER BY z, rowid;",
            "A\na\na \nb",
        );
    }

    cleanup(&db);
}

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

/// Compares our result of `sql` with the reference engine's.
fn assert_matches_oracle(db: &Path, sql: &str) {
    let expected = sqlite3(db, sql);
    let actual = {
        let mut pager = Pager::open(db).unwrap();
        select(&mut pager, sql)
    };
    assert_eq!(actual, expected.trim_end(), "SQL: {sql}");
}

#[test]
fn comparisons_honour_collation_like_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("compare");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(x TEXT COLLATE NOCASE, y TEXT COLLATE RTRIM);\
         INSERT INTO t VALUES ('a', 'a'), ('A', 'a '), ('b', 'b');",
    );

    for sql in [
        "SELECT 'a' = 'A' COLLATE NOCASE, 'a' = 'A', 'a' = 'a ' COLLATE RTRIM, \
         'a ' = 'a' COLLATE RTRIM;",
        "SELECT 'a' < 'B' COLLATE NOCASE, 'a' < 'B', 'a' < 'A' COLLATE NOCASE;",
        "SELECT count(*) FROM t WHERE x = 'A';",
        "SELECT count(*) FROM t WHERE x = 'A' COLLATE BINARY;",
        "SELECT count(*) FROM t WHERE y = 'a';",
        "SELECT x, rowid FROM t WHERE x = 'A' ORDER BY rowid;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    cleanup(&db);
}

#[test]
fn order_by_honours_collation_like_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("order");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(x TEXT COLLATE NOCASE, y TEXT COLLATE RTRIM);\
         INSERT INTO t VALUES ('a', 'a'), ('A', 'a '), ('b', 'b'), ('B', 'b '), \
                              ('a ', 'a  ');",
    );

    for sql in [
        "SELECT x, rowid FROM t ORDER BY x, rowid;",
        "SELECT x, rowid FROM t ORDER BY x DESC, rowid;",
        "SELECT y, rowid FROM t ORDER BY y, rowid;",
        "SELECT y, rowid FROM t ORDER BY y COLLATE BINARY, rowid;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    cleanup(&db);
}

#[test]
fn nocase_index_probe_matches_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index-probe");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(x TEXT COLLATE NOCASE, marker TEXT);\
         INSERT INTO t VALUES ('a', 'one'), ('A', 'two'), ('b', 'three'), \
                              ('B', 'four'), ('a ', 'five');\
         CREATE INDEX ix ON t(x);",
    );

    for sql in [
        "SELECT x, marker, rowid FROM t WHERE x = 'A';",
        "SELECT x, marker, rowid FROM t WHERE x = 'a';",
        "SELECT x, marker, rowid FROM t WHERE x = 'B';",
    ] {
        assert_matches_oracle(&db, sql);
    }

    cleanup(&db);
}
