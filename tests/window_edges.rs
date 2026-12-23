//! Window edge cases and regressions, differential against the reference
//! SQLite CLI in `no rust/` where one is available.
//!
//! Each documented window gap has at least one query or error case here.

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
        "rusty-sqlite-window-edges-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("window.db");
    let _ = fs::remove_file(&db);
    db
}

const SETUP: &str = "\
CREATE TABLE t(a INTEGER, b TEXT, c REAL);\
INSERT INTO t VALUES\
    (1, 'x', 1.5), (2, 'y', 2.5), (2, 'y', 2.5), (3, NULL, NULL),\
    (4, 'z', 4.0), (5, 'X', 5.0);\
CREATE TABLE g(k TEXT, v INTEGER);\
INSERT INTO g VALUES ('a', 1), ('a', 2), ('b', 3), ('b', 4), ('b', 5), (NULL, 6);\
CREATE TABLE cn(x TEXT COLLATE NOCASE);\
INSERT INTO cn VALUES ('a'), ('A'), ('b'), ('B'), ('c');\
CREATE TABLE mix(n);\
INSERT INTO mix VALUES (1), (1.0), ('1'), (2), (2.0), (NULL), (NULL);";

const QUERIES: &[&str] = &[
    // A framed named window can be used directly with OVER name.
    "SELECT rowid,a,sum(a) OVER w FROM t WINDOW w AS (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER w FROM t WINDOW w AS (PARTITION BY b ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY rowid",
    "SELECT rowid FROM t WINDOW w AS (ORDER BY a ROWS 1 PRECEDING) ORDER BY sum(a) OVER w, rowid",
    // A derived named window may add a frame when the base has an implicit one.
    "SELECT rowid,a,sum(a) OVER w2 FROM t WINDOW w AS (ORDER BY a), w2 AS (w ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER w2 FROM t WINDOW w AS (PARTITION BY b), w2 AS (w ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER (w ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER (w RANGE BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER (w GROUPS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    // group_concat(x, sep) uses the separator of the row being appended.
    "SELECT rowid,a,group_concat(b, CAST(a AS TEXT)) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(b, b) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(b, NULL) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(b, a) FILTER (WHERE b IS NOT NULL) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    // GROUP BY emits groups in key order, whatever the insertion order.
    "SELECT k, count(*), group_concat(v) FROM g GROUP BY k",
    "SELECT k, v FROM g GROUP BY k",
    "SELECT k%2, group_concat(v) FROM g GROUP BY k%2",
    // Bare columns follow the row of the query's min()/max() extremum.
    "SELECT k, v, max(v) FROM g GROUP BY k",
    "SELECT k, v, min(v) FROM g GROUP BY k",
    "SELECT k, v, min(v), max(v) FROM g GROUP BY k",
    "SELECT k, v, max(v), count(*) FROM g GROUP BY k",
    "SELECT k, v, count(*), max(v) FROM g GROUP BY k",
    "SELECT b, max(a), min(a) FROM t GROUP BY b ORDER BY b",
    // min()/max() window aggregates use the argument's collation.
    "SELECT rowid, x, min(x) OVER (ORDER BY rowid) FROM cn ORDER BY rowid",
    "SELECT rowid, x, max(x) OVER (ORDER BY rowid) FROM cn ORDER BY rowid",
    "SELECT rowid, x, min(x) OVER (ORDER BY x COLLATE NOCASE), max(x) OVER (ORDER BY x COLLATE NOCASE) FROM cn ORDER BY rowid",
    "SELECT rowid, x, min(x COLLATE NOCASE) OVER (ORDER BY rowid), max(x COLLATE NOCASE) OVER (ORDER BY rowid) FROM cn ORDER BY rowid",
    // Frame offsets are constant expressions; errors only appear with rows.
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1+1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS BETWEEN CAST(1 AS INTEGER) PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT a, sum(a) OVER (ORDER BY a ROWS BETWEEN -1 PRECEDING AND CURRENT ROW) FROM t WHERE 0",
    "SELECT a, sum(a) OVER (ORDER BY a ROWS BETWEEN abs(-1) PRECEDING AND CURRENT ROW) FROM t WHERE 0",
    "SELECT a, sum(a) OVER (ORDER BY a ROWS BETWEEN 1.5 PRECEDING AND CURRENT ROW) FROM t WHERE 0",
    // ORDER BY aliases are visible inside a window in ORDER BY.
    "SELECT a AS x FROM t ORDER BY row_number() OVER (ORDER BY x)",
    "SELECT a AS x FROM t ORDER BY row_number() OVER (PARTITION BY x)",
    "SELECT a AS x FROM t ORDER BY abs(x)",
    // Empty frames, start after end and EXCLUDE modes.
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,a,count(*) OVER (ORDER BY a ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER (ORDER BY a ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,a,total(a) OVER (ORDER BY a ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a RANGE BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a ROWS UNBOUNDED PRECEDING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid,a,group_concat(a) OVER (ORDER BY a RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE GROUP) FROM t ORDER BY rowid",
    // RANGE over text, reals, NULLs and DESC.
    "SELECT rowid,b,group_concat(a) OVER (ORDER BY b RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,b,group_concat(a) OVER (ORDER BY b RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,b,group_concat(a) OVER (ORDER BY b DESC RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid,n,group_concat(rowid) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM mix ORDER BY rowid",
    "SELECT rowid,n,group_concat(rowid) OVER (ORDER BY n DESC RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM mix ORDER BY rowid",
    // ntile, value functions and lag/lead edges.
    "SELECT rowid,a,ntile(100) OVER (ORDER BY a), ntile(1) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid,a,nth_value(a,2) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,first_value(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,last_value(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid,a,lag(a,-1) OVER (ORDER BY a), lead(a,-1) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid,a,lag(a,1,rowid) OVER (ORDER BY a), lead(a,1,rowid) OVER (ORDER BY a) FROM t ORDER BY rowid",
    // Multiple windows in one row, over grouped rows, and over no rows.
    "SELECT rowid,a,sum(a) OVER (), count(*) OVER (), row_number() OVER () FROM t ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER (ORDER BY a), sum(a) OVER (ORDER BY a DESC), sum(a) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid,a,sum(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), sum(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING), sum(a) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT b,sum(a),row_number() OVER (ORDER BY sum(a)) FROM t GROUP BY b ORDER BY b",
    "SELECT a, count(*) OVER (ORDER BY a) FROM t GROUP BY a ORDER BY a",
    "SELECT a, count(*) OVER () FROM t GROUP BY a ORDER BY a",
    "SELECT a, count(*) OVER (PARTITION BY a%2) FROM t GROUP BY a ORDER BY a",
    "SELECT a, rank() OVER (ORDER BY count(*)) FROM t GROUP BY a ORDER BY a",
    "SELECT rowid FROM t ORDER BY row_number() OVER (PARTITION BY b ORDER BY a), rowid",
    "SELECT row_number() OVER (), count(*) OVER () FROM t WHERE 0",
    "SELECT row_number() OVER (ORDER BY a), sum(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t WHERE 0",
    "SELECT rowid, avg(a) OVER (), total(a) OVER (), sum(a) OVER () FROM t WHERE a > 100",
];

#[test]
fn matches_the_oracle_on_edges() {
    if !oracle_available() {
        return;
    }
    let db = setup("queries");
    sqlite3(&db, SETUP);
    for query in QUERIES {
        assert_eq!(ours(&db, query), sqlite3(&db, query), "query: {query}");
    }
}

fn error(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => panic!(
            "expected an error for {sql}, got {} rows",
            result.rows.len()
        ),
        Err(err) => err.to_string(),
    }
}

#[test]
fn reports_edge_errors() {
    if !oracle_available() {
        return;
    }
    let db = setup("errors");
    sqlite3(&db, SETUP);
    let cases: &[(&str, &str)] = &[
        (
            "SELECT a FROM t ORDER BY count(*)",
            "misuse of aggregate: count()",
        ),
        (
            "SELECT a FROM t ORDER BY sum(a)",
            "misuse of aggregate: sum()",
        ),
        (
            "SELECT sum(a) OVER w2 FROM t WINDOW w AS (ORDER BY a ROWS 1 PRECEDING), w2 AS (w)",
            "cannot override frame specification of window: w",
        ),
        (
            "SELECT rowid,a,ntile(0.5) OVER (ORDER BY a) FROM t",
            "argument of ntile must be a positive integer",
        ),
        (
            "SELECT rowid,a,ntile(-1) OVER (ORDER BY a) FROM t",
            "argument of ntile must be a positive integer",
        ),
        (
            "SELECT a,count(*) FROM t GROUP BY a HAVING count(*) OVER () > 1",
            "misuse of window function count()",
        ),
    ];
    for (sql, expected) in cases {
        let message = error(&db, sql);
        assert!(
            message.contains(expected),
            "query: {sql}\n  expected: {expected}\n  got: {message}"
        );
    }
}
