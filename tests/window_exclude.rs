//! Window `EXCLUDE` coverage, differential against the reference SQLite CLI in
//! `no rust/` where one is available.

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
    let text = String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8");
    text.strip_suffix('\n').unwrap_or(&text).to_owned()
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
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
        "rusty-sqlite-window-exclude-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("window_exclude.db");
    let _ = fs::remove_file(&db);
    db
}

const SETUP: &str = "\
CREATE TABLE t(a INTEGER, b TEXT, c REAL);\
INSERT INTO t VALUES\
    (1, 'x', 1.5), (2, 'y', 2.5), (2, 'y', 2.5), (3, NULL, NULL),\
    (4, 'z', 4.0), (5, 'X', 5.0);\
CREATE TABLE mix(n);\
INSERT INTO mix VALUES (1), (1.0), ('1'), (2), (2.0), (NULL), (NULL);\
CREATE TABLE nums(n INTEGER);\
INSERT INTO nums VALUES (1), (2), (2), (3), (4), (5), (5), (5), (6);\
CREATE TABLE pe(k TEXT, v INTEGER);\
INSERT INTO pe VALUES ('a', 1), ('a', 1), ('b', 1), ('b', 2), ('b', 2), ('c', 2), (NULL, 1), (NULL, 2);";

const QUERIES: &[&str] = &[
    // EXCLUDE modes combined with PARTITION BY. Peers with the same order key
    // exist across partition edges in `pe`, so a leaking peer would show up.
    "SELECT rowid, k, v, group_concat(v) OVER (PARTITION BY k ORDER BY v ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE NO OTHERS) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, group_concat(v) OVER (PARTITION BY k ORDER BY v ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, group_concat(v) OVER (PARTITION BY k ORDER BY v ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE GROUP) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, group_concat(v) OVER (PARTITION BY k ORDER BY v ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, count(*) OVER (PARTITION BY k ORDER BY v RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, sum(v) OVER (PARTITION BY k ORDER BY v RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, count(*) OVER (PARTITION BY k ORDER BY v GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM pe ORDER BY rowid",
    "SELECT rowid, k, v, group_concat(v) OVER (PARTITION BY k ORDER BY v GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM pe ORDER BY rowid",
    "SELECT rowid, b, a, group_concat(a) OVER (PARTITION BY b ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, b, a, count(*) OVER (PARTITION BY b ORDER BY a RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    // Ranking functions: they ignore frames, but the EXCLUDE clause must parse
    // and must not change the result.
    "SELECT rowid, a, row_number() OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, rank() OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, dense_rank() OVER (ORDER BY a RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, percent_rank() OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, cume_dist() OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, ntile(3) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE NO OTHERS) FROM t ORDER BY rowid",
    "SELECT rowid, a, rank() OVER (PARTITION BY b ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, row_number() OVER (PARTITION BY b ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    // first_value / last_value / nth_value with each EXCLUDE mode.
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, last_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) FROM t ORDER BY rowid",
    "SELECT rowid, a, last_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, last_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, last_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 2) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 2) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 2) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 2) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (PARTITION BY b ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP), last_value(a) OVER (PARTITION BY b ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES), nth_value(a, 2) OVER (PARTITION BY b ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, n, first_value(n) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP), last_value(n) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES), nth_value(n, 2) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM nums ORDER BY rowid",
    // The same frame bounds under ROWS, RANGE and GROUPS, each with EXCLUDE.
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM nums ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM nums ORDER BY rowid",
    // EXCLUDE via a named window, and a frame override on a named window.
    // A named window that carries a frame may be used directly with `OVER w`.
    "SELECT rowid, a, group_concat(a) OVER w FROM t WINDOW w AS (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (w ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t WINDOW w AS (PARTITION BY b ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (w RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (w GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t WINDOW w AS (PARTITION BY b ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (w ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE NO OTHERS) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    // DESC ordering and NULL order keys.
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a DESC ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a DESC RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a DESC GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, b, a, group_concat(a) OVER (ORDER BY b ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, b, a, group_concat(a) OVER (ORDER BY b RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM mix ORDER BY rowid",
    "SELECT rowid, n, group_concat(n) OVER (ORDER BY n DESC RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM mix ORDER BY rowid",
    "SELECT rowid, n, count(*) OVER (PARTITION BY n ORDER BY n ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM mix ORDER BY rowid",
    // Frames that collapse to empty.
    "SELECT rowid, a, count(*) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW), sum(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW), total(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW), group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE GROUP), group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (ORDER BY a RANGE BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE GROUP), group_concat(a) OVER (ORDER BY a RANGE BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (ORDER BY a GROUPS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE TIES), group_concat(a) OVER (ORDER BY a GROUPS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (ORDER BY a ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING EXCLUDE CURRENT ROW), group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING EXCLUDE TIES), group_concat(a) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING EXCLUDE GROUP) FROM t ORDER BY rowid",
    // FILTER together with EXCLUDE.
    "SELECT rowid, a, count(*) FILTER (WHERE a > 1) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) FILTER (WHERE b IS NOT NULL) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(b, ',') FILTER (WHERE b IS NOT NULL) OVER (PARTITION BY a ORDER BY b ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, n, count(*) FILTER (WHERE n >= 2) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM nums ORDER BY rowid",
    // Aggregate windows: group_concat, sum, count with EXCLUDE.
    "SELECT rowid, a, sum(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP), count(*) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP), group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES), count(*) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES), group_concat(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW), count(*) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW), group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, avg(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES), min(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES), max(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, n, sum(n) OVER (ORDER BY n GROUPS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP), count(n) OVER (ORDER BY n GROUPS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP), group_concat(n) OVER (ORDER BY n GROUPS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP) FROM nums ORDER BY rowid",
];

#[test]
fn matches_the_oracle() {
    if !oracle_available() {
        return;
    }
    let db = setup("queries");
    sqlite3(&db, SETUP);
    for query in QUERIES {
        assert_eq!(ours(&db, query), sqlite3(&db, query), "query: {query}");
    }
}
