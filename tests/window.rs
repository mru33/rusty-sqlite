//! Window function tests, differential against the reference SQLite CLI in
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
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-window-{}-{name}", std::process::id()));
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
INSERT INTO mix VALUES (1), (1.0), ('1'), (2), (2.0), (NULL), (NULL);\
CREATE TABLE nums(n INTEGER);\
INSERT INTO nums VALUES (1), (2), (2), (3), (4), (5), (5), (5), (6);";

const QUERIES: &[&str] = &[
    // Ranking functions.
    "SELECT rowid, a, row_number() OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, rank() OVER (ORDER BY a), dense_rank() OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, percent_rank() OVER (ORDER BY a), cume_dist() OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, row_number() OVER () FROM t ORDER BY rowid",
    "SELECT rowid, b, row_number() OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, ntile(3) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, b, ntile(2) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT n, ntile(4) OVER (ORDER BY n) FROM nums ORDER BY rowid",
    "SELECT n, ntile(2) OVER (ORDER BY n) FROM nums ORDER BY rowid",
    "SELECT n, ntile(20) OVER (ORDER BY n) FROM nums ORDER BY rowid",
    // lag / lead.
    "SELECT rowid, lag(a) OVER (), lead(a) OVER (), lag(a, 2) OVER (), lead(a, 2) OVER (), lag(a, -1) OVER (), lag(a, 1, 99) OVER (), lead(a, 1.5, 77) OVER (), lag(a, NULL, 55) OVER (), lag(a, 2.0, 77) OVER (), lag(a, '2', 77) OVER () FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a) OVER (ORDER BY a), lead(a) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 1, -1) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    // Value functions.
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a), last_value(a) OVER (ORDER BY a), nth_value(a, 2) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (), last_value(a) OVER (), nth_value(a, 3) OVER () FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), last_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    // Aggregate windows.
    "SELECT sum(a) OVER (), count(*) OVER (), avg(c) OVER (), min(a) OVER (), max(a) OVER (), total(c) OVER (), group_concat(b) OVER () FROM t",
    "SELECT rowid, a, sum(a) OVER (ORDER BY a), count(*) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, b, sum(a) OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(b, '-') OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(b) OVER (ORDER BY a) FROM t ORDER BY rowid",
    // Frames: ROWS.
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS UNBOUNDED PRECEDING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (ORDER BY a ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a DESC ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 5 PRECEDING AND 5 FOLLOWING) FROM t ORDER BY rowid",
    // Frames: RANGE.
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a DESC RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, c, group_concat(a) OVER (ORDER BY c RANGE BETWEEN 1.5 PRECEDING AND 1.5 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, b, group_concat(a) OVER (ORDER BY b RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 2 PRECEDING AND 1 PRECEDING) FROM t ORDER BY rowid",
    // Frames: GROUPS.
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS UNBOUNDED PRECEDING) FROM t ORDER BY rowid",
    // EXCLUDE.
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE NO OTHERS) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (ORDER BY a RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    // FILTER.
    "SELECT rowid, a, count(*) FILTER (WHERE a > 1) OVER () FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) FILTER (WHERE b IS NOT NULL) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) FILTER (WHERE a > 3) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    // Named windows.
    "SELECT rowid, a, sum(a) OVER w FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w2 FROM t WINDOW w AS (PARTITION BY b), w2 AS (w ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w FROM t WINDOW w AS (ORDER BY a), w AS (ORDER BY a DESC) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w FROM t WINDOW w AS (w ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w FROM t WINDOW w AS (w2 ORDER BY a), w2 AS (PARTITION BY b) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (w ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    // A named window that carries a frame can be used directly, and a derived
    // window may add a frame when the base only has an implicit one.
    "SELECT rowid, a, sum(a) OVER w FROM t WINDOW w AS (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w2 FROM t WINDOW w AS (ORDER BY a), w2 AS (w ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY rowid",
    // Frame offsets are constant expressions, folded at prepare time.
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1+1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN CAST(1 AS INTEGER) PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    // Frame offset errors are runtime errors: no rows means no error.
    "SELECT a, sum(a) OVER (ORDER BY a ROWS BETWEEN -1 PRECEDING AND CURRENT ROW) FROM t WHERE 0",
    "SELECT a, sum(a) OVER (ORDER BY a ROWS BETWEEN abs(-1) PRECEDING AND CURRENT ROW) FROM t WHERE 0",
    // Grouped queries.
    "SELECT b, count(*), sum(count(*)) OVER () FROM t GROUP BY b ORDER BY b",
    "SELECT b, count(*) OVER () FROM t GROUP BY b ORDER BY b",
    "SELECT b, row_number() OVER (ORDER BY b), sum(a) OVER () FROM t GROUP BY b ORDER BY b",
    "SELECT b, sum(a) OVER (PARTITION BY b) FROM t GROUP BY b ORDER BY b",
    "SELECT a % 2, count(*), rank() OVER (ORDER BY count(*)) FROM t GROUP BY a % 2 ORDER BY 1",
    "SELECT b, sum(count(*)) OVER (ORDER BY b) FROM t GROUP BY b ORDER BY b",
    "SELECT b, count(*) OVER (ORDER BY b) FROM t GROUP BY b HAVING count(*) > 1 ORDER BY b",
    // DISTINCT and ORDER BY windows.
    "SELECT DISTINCT a % 2, sum(a) OVER () FROM t ORDER BY 1",
    "SELECT a FROM t ORDER BY row_number() OVER (ORDER BY a)",
    "SELECT a, row_number() OVER (ORDER BY a DESC) AS rn FROM t ORDER BY rn",
    "SELECT rowid, a FROM t ORDER BY sum(a) OVER () DESC, rowid",
    // Empty input and empty frames.
    "SELECT a, row_number() OVER (), sum(a) OVER () FROM t WHERE 0",
    "SELECT rowid, count(*) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), sum(a) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), total(a) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), avg(a) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), min(a) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), max(a) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), group_concat(a) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM t ORDER BY rowid",
    // NULLs, collations and numeric equality.
    "SELECT rowid, b, count(*) OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, x, count(*) OVER (PARTITION BY x), row_number() OVER (ORDER BY x) FROM cn ORDER BY rowid",
    "SELECT rowid, typeof(n), count(*) OVER (PARTITION BY n), row_number() OVER (ORDER BY n) FROM mix ORDER BY rowid",
    // Aggregates inside window arguments.
    "SELECT a, sum(count(*)) OVER () FROM t",
    "SELECT b, sum(count(*)) OVER (ORDER BY b) FROM t GROUP BY b ORDER BY b",
    "SELECT count(*) OVER (ORDER BY a), a FROM t ORDER BY a, rowid",
    // A window in a scalar subquery.
    "SELECT (SELECT row_number() OVER (ORDER BY 1))",
    // More frames, exclusions and collations.
    "SELECT rowid, a, b, group_concat(a) OVER (ORDER BY a, b RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, c, group_concat(a) OVER (ORDER BY c RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(b) FILTER (WHERE b IS NOT NULL) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT count(*), sum(count(*)) OVER () FROM t WHERE 0",
    "SELECT b, group_concat(a) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, x, sum(rowid) OVER (ORDER BY x COLLATE NOCASE) FROM cn ORDER BY rowid",
    "SELECT rowid, x, rank() OVER (ORDER BY x COLLATE NOCASE) FROM cn ORDER BY rowid",
    "SELECT rowid, b, nth_value(b, 2) OVER (ORDER BY b COLLATE NOCASE) FROM t ORDER BY rowid",
    "SELECT rowid, a, ntile(2.9) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 2.0) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 2.9) OVER (ORDER BY a), lag(a, '2') OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT a, sum(a) OVER (ORDER BY a) FROM t GROUP BY a ORDER BY a",
    "SELECT rowid, a, percent_rank() OVER (PARTITION BY b), cume_dist() OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, a, dense_rank() OVER (), rank() OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (w) FROM t WINDOW w AS (ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (w ORDER BY a) FROM t WINDOW w AS (PARTITION BY b) ORDER BY rowid",
    "SELECT b, count(*) FROM t GROUP BY b ORDER BY row_number() OVER (ORDER BY b)",
    "SELECT DISTINCT row_number() OVER (ORDER BY a % 2) FROM t ORDER BY 1",
    // `window` stays usable as an identifier or alias.
    "SELECT 1 window",
    "SELECT 1 AS window",
    "SELECT * FROM t window LIMIT 1",
    "SELECT sum(1) OVER w WINDOW w AS (ORDER BY 1)",
    // Mixed types, per-row arguments and more grouping mixes.
    "SELECT rowid, n, group_concat(rowid) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM mix ORDER BY rowid",
    "SELECT rowid, x, count(*) OVER (PARTITION BY x) FROM cn ORDER BY rowid",
    "SELECT rowid, x, count(*) OVER (PARTITION BY x COLLATE BINARY) FROM cn ORDER BY rowid",
    "SELECT rowid, a, ntile(a) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 1, rowid) OVER (ORDER BY a), nth_value(a, (a % 3) + 1) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, c, group_concat(a) OVER (ORDER BY c DESC RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(b, '|') OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT b, max(a) OVER () FROM t GROUP BY b ORDER BY b",
    "SELECT b, sum(count(*)) OVER (ORDER BY b ROWS 2 PRECEDING) FROM t GROUP BY b ORDER BY b",
    "SELECT b FROM t GROUP BY b ORDER BY count(*) OVER () DESC, b",
    "SELECT rowid, a, row_number() OVER (PARTITION BY a ORDER BY b COLLATE NOCASE), rank() OVER (ORDER BY b COLLATE NOCASE DESC) FROM t ORDER BY rowid",
    "SELECT rowid, a FROM t WINDOW w AS (ORDER BY a) ORDER BY sum(a) OVER w, rowid",
    "SELECT rowid, a, row_number() OVER (ORDER BY a) FROM t ORDER BY a LIMIT 2",
    "SELECT b, row_number() OVER (ORDER BY count(*), b) FROM t GROUP BY b ORDER BY b",
    "SELECT abs(row_number() OVER (ORDER BY a)) FROM t ORDER BY rowid",
    "SELECT count(*), row_number() OVER ()",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1.0 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN '1' PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 1.5 PRECEDING AND 1.5 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rn, a FROM (SELECT a, row_number() OVER (ORDER BY a) rn FROM t) ORDER BY rn",
    "WITH c AS (SELECT a, row_number() OVER (ORDER BY a) rn FROM t) SELECT * FROM c ORDER BY rn",
    "SELECT row_number() OVER () FROM t UNION ALL SELECT row_number() OVER () FROM t",
    "SELECT rowid FROM t WHERE a IN (SELECT a FROM (SELECT a, row_number() OVER () rn FROM t) WHERE rn <= 2) ORDER BY rowid",
    "SELECT rowid, a, row_number() OVER (ORDER BY (SELECT 1), a) FROM t ORDER BY rowid",
    "SELECT rowid, sum(a + (SELECT 1)) OVER () FROM t ORDER BY rowid",
    // Extended coverage: frames, EXCLUDE modes, FILTER, named windows, grouping, subqueries and mixed types.
    "SELECT * FROM (SELECT a, rank() OVER (ORDER BY a) r FROM t) WHERE r <= 2 ORDER BY a",
    "SELECT * FROM (SELECT a, sum(a) OVER () s FROM t) ORDER BY a, s",
    "SELECT a % 2, sum(a), row_number() OVER (PARTITION BY a % 2 ORDER BY sum(a)) FROM t GROUP BY a % 2 ORDER BY 1",
    "SELECT a, row_number() OVER (ORDER BY a) FROM t UNION ALL SELECT a, row_number() OVER (ORDER BY a) FROM t",
    "SELECT a, row_number() OVER (ORDER BY a), rank() OVER (), ntile(2) OVER (), lag(a) OVER (), first_value(a) OVER (), sum(a) OVER (), group_concat(a) OVER () FROM t WHERE 0",
    "SELECT b, count(*), avg(count(*)) OVER () FROM t GROUP BY b ORDER BY b",
    "SELECT b, count(*), row_number() OVER (ORDER BY count(*), b), sum(count(*)) OVER (PARTITION BY b) FROM t GROUP BY b ORDER BY b",
    "SELECT b, sum(a) OVER () FROM t UNION ALL SELECT b, count(*) OVER () FROM t ORDER BY 1, 2",
    "SELECT b, sum(a), rank() OVER (ORDER BY sum(a)) FROM t GROUP BY b ORDER BY b",
    "SELECT b, sum(a), sum(sum(a)) OVER (ORDER BY b) FROM t GROUP BY b ORDER BY b",
    "SELECT count(*), sum(count(*)) OVER (), row_number() OVER () FROM t WHERE 0",
    "SELECT rowid, a, avg(a) FILTER (WHERE c IS NOT NULL) OVER () FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) FILTER (WHERE a % 2 = 0) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, count(*) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, cume_dist() OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, dense_rank() OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (PARTITION BY a), last_value(a) OVER (PARTITION BY a), nth_value(a, 1) OVER (PARTITION BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, first_value(a) OVER (PARTITION BY b ORDER BY a), last_value(a) OVER (PARTITION BY b ORDER BY a), nth_value(a, 2) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a DESC ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS 1 PRECEDING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN 2 PRECEDING AND 2 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN CURRENT ROW AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a GROUPS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE 1 PRECEDING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 0 PRECEDING AND 0 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN 2 PRECEDING AND 2 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN CURRENT ROW AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a RANGE BETWEEN CURRENT ROW AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS 1 PRECEDING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 FOLLOWING AND 3 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN 3 PRECEDING AND 1 PRECEDING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, group_concat(a, ',') FILTER (WHERE a > 2) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 0) OVER (ORDER BY a), lead(a, 0) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 1, 'd') OVER (PARTITION BY b ORDER BY a), lead(a, 1, -1) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 2, 99) OVER (ORDER BY a DESC) FROM t ORDER BY rowid",
    "SELECT rowid, a, lag(a, 3) OVER (ORDER BY a), lead(a, 3) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, last_value(a) OVER (ORDER BY a ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 1) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, nth_value(a, 5) OVER (ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, ntile(2) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, percent_rank() OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, rank() OVER (ORDER BY a DESC), dense_rank() OVER (ORDER BY a DESC) FROM t ORDER BY rowid",
    "SELECT rowid, a, rank() OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, rank() OVER w, dense_rank() OVER w FROM t WINDOW w AS (ORDER BY a DESC) ORDER BY rowid",
    "SELECT rowid, a, row_number() OVER (ORDER BY a DESC) FROM t ORDER BY rowid",
    "SELECT rowid, a, row_number() OVER (ORDER BY a), sum(a) OVER (PARTITION BY b), rank() OVER (ORDER BY b) FROM t ORDER BY rowid",
    "SELECT rowid, a, row_number() OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) FILTER (WHERE b = 'y') OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (ORDER BY a ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (PARTITION BY b ORDER BY a), count(*) OVER (PARTITION BY b ORDER BY a), avg(a) OVER (PARTITION BY b ORDER BY a), min(a) OVER (PARTITION BY b ORDER BY a), max(a) OVER (PARTITION BY b ORDER BY a), total(a) OVER (PARTITION BY b ORDER BY a), group_concat(a) OVER (PARTITION BY b ORDER BY a) FROM t ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER (w ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t WINDOW w AS (PARTITION BY b ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w, count(*) OVER w FROM t WINDOW w AS (PARTITION BY b ORDER BY a) ORDER BY rowid",
    "SELECT rowid, a, sum(a) OVER w1, count(*) OVER (w2 ROWS 1 PRECEDING) FROM t WINDOW w1 AS (PARTITION BY b ORDER BY a), w2 AS (ORDER BY a) ORDER BY rowid",
    "SELECT rowid, b, group_concat(a) OVER (ORDER BY b GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, b, nth_value(b, 2) OVER (PARTITION BY a ORDER BY b) FROM t ORDER BY rowid",
    "SELECT rowid, b, rank() OVER (ORDER BY b) FROM t ORDER BY rowid",
    "SELECT rowid, b, row_number() OVER (ORDER BY b DESC) FROM t ORDER BY rowid",
    "SELECT rowid, b, row_number() OVER (ORDER BY b) FROM t ORDER BY rowid",
    "SELECT rowid, b, row_number() OVER (PARTITION BY b), rank() OVER (PARTITION BY b), dense_rank() OVER (PARTITION BY b), ntile(3) OVER (PARTITION BY b), sum(a) OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, b, sum(a) OVER (PARTITION BY b), group_concat(a) OVER (PARTITION BY b) FROM t ORDER BY rowid",
    "SELECT rowid, c, group_concat(a) OVER (ORDER BY c DESC RANGE BETWEEN CURRENT ROW AND 2 FOLLOWING) FROM t ORDER BY rowid",
    "SELECT rowid, c, group_concat(a) OVER (ORDER BY c RANGE BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t ORDER BY rowid",
    "SELECT rowid, c, sum(c) OVER (ORDER BY c), avg(c) OVER (ORDER BY c), total(c) OVER (ORDER BY c) FROM t ORDER BY rowid",
    "SELECT rowid, n, avg(n) OVER (ORDER BY n), total(n) OVER (ORDER BY n), min(n) OVER (ORDER BY n), max(n) OVER (ORDER BY n), count(n) OVER (ORDER BY n), group_concat(n) OVER (ORDER BY n) FROM mix ORDER BY rowid",
    "SELECT rowid, n, count(*) OVER (PARTITION BY typeof(n)), avg(n) OVER (PARTITION BY typeof(n)) FROM mix ORDER BY rowid",
    "SELECT rowid, typeof(avg(n) OVER ()), typeof(total(n) OVER ()), typeof(group_concat(n) OVER ()) FROM mix ORDER BY rowid",
    "SELECT rowid, x, ntile(2) OVER (ORDER BY x), lag(x) OVER (ORDER BY x), first_value(x) OVER (ORDER BY x) FROM cn ORDER BY rowid",
    "SELECT rowid, x, row_number() OVER (PARTITION BY x ORDER BY rowid), rank() OVER (PARTITION BY x), dense_rank() OVER (ORDER BY x) FROM cn ORDER BY rowid",
    "WITH c AS (SELECT a, row_number() OVER (ORDER BY a) rn FROM t) SELECT * FROM c ORDER BY rn",
    "WITH c AS (SELECT b, sum(a) OVER (PARTITION BY b) s FROM t) SELECT b, s FROM c GROUP BY b ORDER BY b",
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
#[allow(clippy::too_many_lines)]
fn reports_window_errors() {
    if !oracle_available() {
        return;
    }
    let db = setup("errors");
    sqlite3(&db, SETUP);
    let cases: &[(&str, &str)] = &[
        (
            "SELECT abs(1) OVER ()",
            "abs() may not be used as a window function",
        ),
        (
            "SELECT max(1, 2) OVER ()",
            "max() may not be used as a window function",
        ),
        (
            "SELECT row_number(1) OVER ()",
            "wrong number of arguments to function row_number()",
        ),
        (
            "SELECT lag(1, 2, 3, 4) OVER ()",
            "wrong number of arguments to function lag()",
        ),
        ("SELECT foo() OVER ()", "no such function: foo"),
        (
            "SELECT row_number() FROM t",
            "misuse of window function row_number()",
        ),
        (
            "SELECT a FROM t WHERE row_number() OVER () = 1",
            "misuse of window function row_number()",
        ),
        (
            "SELECT a FROM t GROUP BY row_number() OVER ()",
            "misuse of window function row_number()",
        ),
        (
            "SELECT row_number() OVER (ORDER BY row_number() OVER ())",
            "misuse of window function row_number()",
        ),
        (
            "SELECT sum(DISTINCT a) OVER () FROM t",
            "DISTINCT is not supported for window functions",
        ),
        (
            "SELECT row_number() FILTER (WHERE 1) OVER ()",
            "FILTER clause may only be used with aggregate window functions",
        ),
        (
            "SELECT ntile(0) OVER ()",
            "argument of ntile must be a positive integer",
        ),
        (
            "SELECT ntile(NULL) OVER ()",
            "argument of ntile must be a positive integer",
        ),
        (
            "SELECT nth_value(1, 0) OVER ()",
            "second argument to nth_value must be a positive integer",
        ),
        (
            "SELECT nth_value(1, 1.5) OVER ()",
            "second argument to nth_value must be a positive integer",
        ),
        (
            "SELECT row_number() OVER (RANGE BETWEEN 1 PRECEDING AND CURRENT ROW)",
            "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression",
        ),
        (
            "SELECT row_number() OVER (ORDER BY 1 ROWS BETWEEN -1 PRECEDING AND CURRENT ROW)",
            "frame starting offset must be a non-negative integer",
        ),
        (
            "SELECT row_number() OVER (ORDER BY 1 ROWS BETWEEN CURRENT ROW AND 1.5 FOLLOWING)",
            "frame ending offset must be a non-negative integer",
        ),
        (
            "SELECT row_number() OVER (ORDER BY 1 RANGE BETWEEN -1 PRECEDING AND CURRENT ROW)",
            "frame starting offset must be a non-negative number",
        ),
        (
            "SELECT sum(a) OVER (ORDER BY a ROWS BETWEEN abs(-1) PRECEDING AND CURRENT ROW) FROM t",
            "frame starting offset must be a non-negative integer",
        ),
        (
            "SELECT sum(a) OVER (ORDER BY a ROWS BETWEEN random() PRECEDING AND CURRENT ROW) FROM t",
            "frame starting offset must be a non-negative integer",
        ),
        (
            "SELECT sum(a) OVER (ORDER BY a, b RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t WHERE 0",
            "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression",
        ),
        (
            "SELECT sum(a) OVER w2 FROM t WINDOW w AS (ORDER BY a ROWS 1 PRECEDING), w2 AS (w)",
            "cannot override frame specification of window: w",
        ),
        (
            "SELECT sum(a) OVER (w ROWS 1 PRECEDING) FROM t WINDOW w AS (ORDER BY a ROWS 2 PRECEDING)",
            "cannot override frame specification of window: w",
        ),
        (
            "SELECT a AS x, row_number() OVER (ORDER BY x) FROM t",
            "no such column: x",
        ),
        (
            "SELECT a AS x, count(*) OVER (PARTITION BY x) FROM t",
            "no such column: x",
        ),
        (
            "SELECT sum(a) OVER w FROM t WINDOW w AS (PARTITION BY b), w2 AS (w PARTITION BY a)",
            "cannot override PARTITION clause of window: w",
        ),
        (
            "SELECT sum(a) OVER (w PARTITION BY a) FROM t WINDOW w AS ()",
            "cannot override PARTITION clause of window: w",
        ),
        (
            "SELECT sum(a) OVER w FROM t WINDOW w AS (ORDER BY a), w2 AS (w ORDER BY b)",
            "cannot override ORDER BY clause of window: w",
        ),
        (
            "SELECT sum(a) OVER w FROM t WINDOW w AS (ROWS 1 PRECEDING), w2 AS (w ORDER BY a)",
            "cannot override frame specification of window: w",
        ),
        ("SELECT sum(a) OVER nope FROM t", "no such window: nope"),
        (
            "SELECT row_number() OVER (ROWS BETWEEN CURRENT ROW AND 1 PRECEDING)",
            "unsupported frame specification",
        ),
        (
            "SELECT b FROM t GROUP BY b HAVING row_number() OVER () = 1",
            "misuse of window function row_number()",
        ),
        ("SELECT lag(a) FROM t", "misuse of window function lag()"),
        (
            "SELECT first_value(a) FROM t",
            "misuse of window function first_value()",
        ),
        (
            "SELECT sum(row_number() OVER ()) FROM t",
            "misuse of window function row_number()",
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
