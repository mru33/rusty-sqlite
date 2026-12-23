//! Join parity against the reference SQLite CLI in `no rust/`: every join
//! kind with ON and USING, multi-way chains, ON/WHERE precedence, NATURAL
//! merging, merged-column metadata, NULL-extended rowids and error text.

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
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-parity-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("parity.db");
    let _ = fs::remove_file(&db);
    db
}

fn check_queries(db: &Path, queries: &[String]) {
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

fn seed(db: &Path) {
    sqlite3(
        db,
        "CREATE TABLE a(id INTEGER, k TEXT COLLATE NOCASE, v TEXT);\
         CREATE TABLE b(id INTEGER, k INTEGER, w TEXT);\
         CREATE TABLE c(id INTEGER, k BLOB, z TEXT);\
         INSERT INTO a VALUES\
             (1, '10', 'a1'), (2, 'Abc', 'a2'), (3, NULL, 'a3'), (4, 'x', 'a4'), (2, 'Abc', 'a5');\
         INSERT INTO b VALUES\
             (10, 10, 'b10'), (11, 20, 'b11'), (12, NULL, 'b12'), (13, 30, 'b13');\
         INSERT INTO c VALUES\
             (20, '10', 'c20'), (21, 'abc', 'c21'), (22, X'3130', 'c22'),\
             (23, NULL, 'c23'), (24, 'y', 'c24');",
    );
}

/// Every join kind with ON and USING against the same pair of tables.
fn kind_matrix() -> Vec<String> {
    let kinds = [
        "JOIN",
        "INNER JOIN",
        "LEFT JOIN",
        "RIGHT JOIN",
        "FULL JOIN",
        "CROSS JOIN",
    ];
    let mut queries = Vec::new();
    for written in kinds {
        for constraint in ["ON a.k = b.k", "USING(k)"] {
            queries.push(format!(
                "SELECT * FROM a {written} b {constraint} ORDER BY a.id, b.id"
            ));
            let key = if constraint == "USING(k)" {
                "k"
            } else {
                "a.k, b.k"
            };
            queries.push(format!(
                "SELECT a.id, b.id, {key} FROM a {written} b {constraint} ORDER BY 1, 2"
            ));
        }
    }
    queries
}

#[test]
fn join_kind_matrix_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("kinds");
    seed(&db);
    let mut queries = kind_matrix();
    // Multi-way chains mixing kinds and constraints.
    for chain in [
        "a JOIN b USING(k) JOIN c USING(k)",
        "a LEFT JOIN b USING(k) LEFT JOIN c USING(k)",
        "a RIGHT JOIN b USING(k) RIGHT JOIN c USING(k)",
        "a FULL JOIN b USING(k) FULL JOIN c USING(k)",
        "a RIGHT JOIN b USING(k) FULL JOIN c USING(k)",
        "a FULL JOIN b USING(k) RIGHT JOIN c USING(k)",
        "a RIGHT JOIN b USING(k) LEFT JOIN c USING(k)",
        "a LEFT JOIN b USING(k) RIGHT JOIN c USING(k)",
        "a JOIN b ON a.k = b.k JOIN c ON b.k = c.k",
        "a LEFT JOIN b ON a.k = b.k FULL JOIN c ON b.k = c.k",
        "a RIGHT JOIN b ON a.k = b.k LEFT JOIN c ON b.k = c.k",
        "a CROSS JOIN b JOIN c ON b.k = c.k",
        "a, b, c WHERE a.k = b.k AND b.k = c.k",
    ] {
        queries.push(format!(
            "SELECT * FROM {chain} ORDER BY 1, 2, 3, 4, 5, 6, 7"
        ));
        queries.push(format!(
            "SELECT a.id, b.id, c.id FROM {chain} ORDER BY 1, 2, 3"
        ));
    }
    check_queries(&db, &queries);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn on_vs_where_precedence_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("precedence");
    seed(&db);
    let queries: Vec<String> = [
        // ON decides NULL extension; WHERE filters afterwards.
        "SELECT * FROM a LEFT JOIN b ON a.k = b.k",
        "SELECT * FROM a LEFT JOIN b ON a.k = b.k WHERE b.k IS NULL",
        "SELECT * FROM a LEFT JOIN b ON a.k = b.k WHERE b.k IS NOT NULL",
        "SELECT * FROM a LEFT JOIN b ON a.k = b.k WHERE b.id > 10",
        "SELECT * FROM a LEFT JOIN b ON a.k = b.k AND b.id > 10",
        "SELECT * FROM a RIGHT JOIN b ON a.k = b.k WHERE a.k IS NULL",
        "SELECT * FROM a RIGHT JOIN b ON a.k = b.k WHERE a.k IS NOT NULL",
        "SELECT * FROM a FULL JOIN b ON a.k = b.k WHERE a.k IS NULL",
        "SELECT * FROM a FULL JOIN b ON a.k = b.k WHERE b.k IS NULL",
        "SELECT * FROM a FULL JOIN b ON a.k = b.k WHERE a.k IS NULL OR b.k IS NULL",
        "SELECT * FROM a FULL JOIN b USING(k) WHERE a.id IS NULL",
        "SELECT * FROM a FULL JOIN b USING(k) WHERE b.id IS NULL",
        "SELECT * FROM a LEFT JOIN b USING(k) WHERE b.k IS NULL",
        "SELECT * FROM a RIGHT JOIN b USING(k) WHERE a.k IS NULL",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    check_queries(&db, &queries);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn natural_and_using_merging_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("merging");
    seed(&db);
    let queries: Vec<String> = [
        "SELECT * FROM a NATURAL JOIN b ORDER BY a.id, b.id",
        "SELECT * FROM a NATURAL LEFT JOIN b ORDER BY a.id, b.id",
        "SELECT * FROM a NATURAL RIGHT JOIN b ORDER BY b.id, a.id",
        "SELECT * FROM a NATURAL FULL JOIN b ORDER BY a.id, b.id",
        "SELECT k, a.k, b.k FROM a RIGHT JOIN b USING(k) ORDER BY b.id",
        "SELECT k, a.k, b.k FROM a FULL JOIN b USING(k) ORDER BY a.id, b.id",
        "SELECT k = 'abc', a.k = 'abc', b.k = 'abc' FROM a RIGHT JOIN b USING(k) ORDER BY b.id",
        "SELECT k = 'abc', a.k = 'abc', b.k = 'abc' FROM a FULL JOIN b USING(k) ORDER BY a.id, b.id",
        "SELECT k, typeof(k), typeof(a.k), typeof(b.k) FROM a RIGHT JOIN b USING(k) ORDER BY b.id",
        "SELECT * FROM a RIGHT JOIN b USING(k) NATURAL JOIN (SELECT k, z FROM c) cc ORDER BY b.id",
        "SELECT * FROM a RIGHT JOIN b USING(k) FULL JOIN c USING(k) ORDER BY a.id, b.id",
        "SELECT * FROM a RIGHT JOIN b USING(k) JOIN c USING(k) ORDER BY b.id",
        // Metadata of the merged column survives a later USING comparison,
        // which still uses the left column's declared rules.
        "SELECT a.id, b.id, c.id, c.k FROM a RIGHT JOIN b USING(k) LEFT JOIN c USING(k) ORDER BY b.id",
        "SELECT a.id, b.id, c.id, c.k FROM a RIGHT JOIN b USING(k) FULL JOIN c USING(k) ORDER BY a.id, b.id",
        "SELECT * FROM a FULL JOIN b USING(k) NATURAL JOIN (SELECT k, z FROM c) cc ORDER BY a.id, b.id",
        // ORDER BY through * and through the merged name.
        "SELECT * FROM a RIGHT JOIN b USING(k) ORDER BY 1, 2",
        "SELECT * FROM a RIGHT JOIN b USING(k) ORDER BY k",
        "SELECT * FROM a FULL JOIN b USING(k) ORDER BY 1",
        "SELECT * FROM a FULL JOIN b USING(k) ORDER BY 2 DESC",
        "SELECT k FROM a RIGHT JOIN b USING(k) ORDER BY k",
        "SELECT k, count(*) FROM a RIGHT JOIN b USING(k) GROUP BY k ORDER BY 1",
        "SELECT k, k IN ('10', 'abc') FROM a RIGHT JOIN b USING(k) ORDER BY b.id",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    check_queries(&db, &queries);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn rowid_parity_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("rowid");
    seed(&db);
    let queries: Vec<String> = [
        "SELECT a.rowid, b.rowid FROM a LEFT JOIN b ON a.k = b.k ORDER BY a.id",
        "SELECT a.rowid, b.rowid FROM a RIGHT JOIN b ON a.k = b.k ORDER BY b.id",
        "SELECT a.rowid, b.rowid FROM a FULL JOIN b ON a.k = b.k ORDER BY a.id, b.id",
        "SELECT a.rowid, b.rowid FROM a LEFT JOIN b USING(k) ORDER BY a.id",
        "SELECT a.rowid, b.rowid FROM a FULL JOIN b USING(k) ORDER BY a.id, b.id",
        "SELECT b._rowid_, b.oid, b.rowid IS NULL FROM a LEFT JOIN b ON a.k = b.k ORDER BY a.id",
        "SELECT a.rowid = 1, b.rowid = 10 FROM a FULL JOIN b ON a.k = b.k ORDER BY a.id, b.id",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    check_queries(&db, &queries);

    // A derived table and a WITHOUT ROWID table have no rowid column, and an
    // unqualified rowid over two sources is ambiguous.
    sqlite3(
        &db,
        "CREATE TABLE wr(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;\
         INSERT INTO wr VALUES ('a', 'w1');",
    );
    for query in [
        "SELECT d.rowid FROM (SELECT 1 AS x) d",
        "SELECT wr.rowid FROM wr",
        "SELECT rowid FROM a LEFT JOIN b ON a.k = b.k",
    ] {
        let oracle = Command::new(SQLITE3).arg(&db).arg(query).output().unwrap();
        assert!(!oracle.status.success(), "oracle accepted {query}");
        assert!(
            ours(&db, query).is_err(),
            "our engine accepted {query}: {:?}",
            ours(&db, query)
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn using_ambiguity_error_text_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("ambiguity");
    seed(&db);
    for query in [
        "SELECT * FROM a JOIN b ON 1 RIGHT JOIN c USING(id)",
        "SELECT * FROM a JOIN b ON 1 FULL JOIN c USING(id)",
        "SELECT * FROM a JOIN b ON 1 NATURAL RIGHT JOIN c",
        "SELECT * FROM a JOIN b ON 1 NATURAL FULL JOIN c",
        "SELECT * FROM a JOIN b ON 1 RIGHT JOIN c USING(k)",
        "SELECT * FROM a JOIN b ON 1 FULL JOIN c USING(k)",
    ] {
        let oracle = Command::new(SQLITE3).arg(&db).arg(query).output().unwrap();
        assert!(!oracle.status.success(), "oracle accepted {query}");
        let stderr = String::from_utf8_lossy(&oracle.stderr);
        let expected = stderr
            .lines()
            .next()
            .and_then(|line| line.split_once(": "))
            .map(|(_, message)| message.trim())
            .unwrap_or_default()
            .to_owned();
        assert!(
            expected.contains("in USING()"),
            "unexpected oracle error for {query}: {stderr}"
        );
        let actual = ours(&db, query).unwrap_err();
        assert_eq!(actual.to_string(), expected, "query: {query}");
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
