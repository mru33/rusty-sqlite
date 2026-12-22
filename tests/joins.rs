//! Differential tests for RIGHT, FULL, NATURAL and USING joins against the
//! reference SQLite CLI in `no rust/`.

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
        std::env::temp_dir().join(format!("rusty-sqlite-joins-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("joins.db");
    let _ = fs::remove_file(&db);
    db
}

fn seed(db: &Path) {
    sqlite3(
        db,
        "CREATE TABLE l(id INTEGER, k TEXT, v TEXT);\
         CREATE TABLE r(id INTEGER, k TEXT, w TEXT);\
         INSERT INTO l VALUES\
             (1, 'a', 'l1'), (2, 'b', 'l2'), (2, 'b', 'l2b'), (3, NULL, 'l3'), (4, 'd', 'l4');\
         INSERT INTO r VALUES\
             (10, 'b', 'r10'), (11, 'b', 'r11'), (12, 'c', 'r12'), (13, NULL, 'r13'), (14, 'e', 'r14');\
         CREATE TABLE ln(id INTEGER, k TEXT COLLATE NOCASE, v TEXT);\
         CREATE TABLE rn(id INTEGER, k TEXT, w TEXT);\
         INSERT INTO ln VALUES (1, 'Abc', 'n1'), (2, 'x', 'n2');\
         INSERT INTO rn VALUES (10, 'aBC', 'm1'), (11, 'X', 'm2'), (12, 'Qqq', 'm3');\
         CREATE TABLE t(id INTEGER, k TEXT, z TEXT);\
         INSERT INTO t VALUES (100, 'b', 't1'), (101, 'c', 't2'), (102, 'q', 't3');\
         CREATE TABLE dl(id INTEGER, k TEXT);\
         CREATE TABLE dr(id INTEGER, k TEXT);\
         INSERT INTO dl VALUES (1, 'z');\
         INSERT INTO dr VALUES (30, 'q'), (31, 'q'), (32, 'z');",
    );
}

#[test]
fn joins_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("queries");
    seed(&db);
    let mut failures = Vec::new();

    for query in QUERIES {
        let expected = sqlite3(&db, query);
        let actual = match ours(&db, query) {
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

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn join_errors_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("errors");
    seed(&db);

    for query in ERROR_QUERIES {
        let oracle = Command::new(SQLITE3).arg(&db).arg(query).output().unwrap();
        assert!(
            !oracle.status.success(),
            "oracle unexpectedly accepted {query}: {}",
            String::from_utf8_lossy(&oracle.stdout)
        );
        let ours = ours(&db, query);
        assert!(
            ours.is_err(),
            "our engine unexpectedly accepted {query}: {ours:?}"
        );
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[allow(clippy::too_many_lines)]
const QUERIES: &[&str] = &[
    // RIGHT JOIN ON: matched pairs in written order, then unmatched right rows.
    "SELECT * FROM l RIGHT JOIN r ON l.k = r.k",
    "SELECT * FROM l RIGHT OUTER JOIN r ON l.k = r.k ORDER BY r.id, l.id",
    "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k ORDER BY 2, 1",
    // FULL JOIN ON: left-major pairs, NULL-extended left rows in place, then
    // unmatched right rows.
    "SELECT * FROM l FULL JOIN r ON l.k = r.k",
    "SELECT * FROM l FULL OUTER JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k ORDER BY 2, 1",
    // ON controls NULL extension; WHERE can remove those rows.
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k WHERE r.id IS NULL",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k WHERE r.id IS NULL",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k WHERE l.id IS NULL",
    // NATURAL variants.
    "SELECT * FROM l NATURAL JOIN r",
    "SELECT * FROM l NATURAL LEFT JOIN r ORDER BY l.id, r.id",
    "SELECT * FROM l NATURAL RIGHT JOIN r ORDER BY r.id, l.id",
    "SELECT * FROM l NATURAL FULL JOIN r ORDER BY l.id, r.id",
    "SELECT * FROM l NATURAL CROSS JOIN r ORDER BY l.id, r.id",
    // USING merged value vs qualified columns.
    "SELECT * FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT k, l.k, r.k, l.id, r.id FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT * FROM l RIGHT JOIN r USING(k) ORDER BY r.id, l.id",
    "SELECT * FROM l FULL JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT k, l.k, r.k FROM l FULL JOIN r USING(k) ORDER BY l.id, r.id",
    // Chained USING with FULL coalesce.
    "SELECT * FROM l FULL JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    "SELECT k, l.k, r.k, t.k FROM l FULL JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    // Chained RIGHT keeps the newest right column.
    "SELECT * FROM l RIGHT JOIN r USING(k) RIGHT JOIN t USING(k) ORDER BY t.id, r.id, l.id",
    // Hidden columns stay out of * and unqualified lookup, qualified works.
    "SELECT r.k, k FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    // NOCASE merges use the left column's collation.
    "SELECT * FROM ln JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k, ln.k, rn.k FROM ln JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k FROM ln NATURAL JOIN rn",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k, ln.k, rn.k FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k = 'abc' FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k = 'abc' FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k = 'qqq' FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    // Duplicate unmatched right rows each appear once in the anti-pass.
    "SELECT * FROM dl RIGHT JOIN dr USING(k) ORDER BY dr.id",
    "SELECT * FROM dl FULL JOIN dr USING(k) ORDER BY dl.id, dr.id",
    "SELECT * FROM dl FULL JOIN dr ON dl.k = dr.k ORDER BY dl.id, dr.id",
    // Chained joins mix kinds without swapping the written table order.
    "SELECT * FROM l FULL JOIN r USING(k) LEFT JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l LEFT JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    // ORDER BY ordinals map through visible columns.
    "SELECT * FROM l FULL JOIN r USING(k) ORDER BY 1, 2, 3, 4",
    "SELECT * FROM l JOIN r USING(k) ORDER BY 2, 1",
    // Left-deep association.
    "SELECT l.id, r.id, t.id FROM l JOIN r USING(k) JOIN t USING(k) ORDER BY 1, 2, 3",
    "SELECT l.id, r.id, t.id FROM l LEFT JOIN r USING(k) LEFT JOIN t USING(k) ORDER BY 1, 2, 3",
    // CROSS and comma joins with ON behave like INNER.
    "SELECT * FROM l CROSS JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l, r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l CROSS JOIN r ORDER BY l.id, r.id LIMIT 5",
    // Plain and mixed joins.
    "SELECT * FROM l JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k RIGHT JOIN t ON r.k = t.k ORDER BY l.id, r.id, t.id",
];

const ERROR_QUERIES: &[&str] = &[
    "SELECT * FROM l JOIN r USING(q)",
    "SELECT * FROM l NATURAL JOIN r ON l.k = r.k",
    "SELECT * FROM l NATURAL JOIN r USING(k)",
    "SELECT * FROM l JOIN r USING()",
    "SELECT * FROM l JOIN r USING(k) ON l.k = r.k",
];
