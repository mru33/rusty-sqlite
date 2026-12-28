//! Differential parity tests for the fused rowid-join -> vector aggregate path
//! added in commit 022f749.
//!
//! Every query is executed through both this crate's CLI
//! (`rusty-sqlite`) and the reference SQLite 3.55.0 CLI in `no rust/sqlite3`
//! against the same fixture database. The exact stdout bytes and process exit
//! status must match. Each test owns a fresh database under `/tmp/opencode`
//! seeded by the oracle and removes it on drop.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const TEMP_ROOT: &str = "/tmp/opencode";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn run_cli(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.arg(db);
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            // Keep the vector path enabled even when the caller's shell
            // disables it.
            command.env_remove("RUSTY_VECTOR");
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start {program}: {error}"));
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL to stdin");
    child.wait_with_output().expect("failed to wait for CLI")
}

fn describe(output: &Output) -> String {
    format!(
        "exit={:?} stdout={:?} stderr={:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

/// Runs `sql` on both CLIs and reports every query whose exit status or exact
/// stdout bytes differ. Valid queries are also checked to succeed on the
/// oracle so a shared parse error cannot masquerade as parity.
fn assert_parity(label: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!(
                "oracle failed for `{sql}`: {}",
                describe(&expected)
            ));
            continue;
        }
        let actual = run_cli(OURS, db, sql, None);
        if expected.status.code() != actual.status.code() || expected.stdout != actual.stdout {
            failures.push(format!(
                "query: {sql}\n  oracle: {}\n  ours:   {}",
                describe(&expected),
                describe(&actual),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector join aggregate parity failures:\n{}",
        failures.join("\n\n")
    );
}

/// Like `assert_parity` but expects a non-zero exit status on both sides and
/// still compares exact stdout bytes.
fn assert_error_parity(label: &str, db: &Path, sql: &str) {
    let expected = run_cli(SQLITE3, db, sql, None);
    let actual = run_cli(OURS, db, sql, None);
    let expected_desc = describe(&expected);
    let actual_desc = describe(&actual);
    assert!(
        !expected.status.success(),
        "{label}: expected oracle failure for `{sql}`: {expected_desc}"
    );
    assert_eq!(
        (expected.status.code(), &expected.stdout),
        (actual.status.code(), &actual.stdout),
        "{label}: error parity mismatch for `{sql}`\n  oracle: {expected_desc}\n  ours:   {actual_desc}",
    );
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-vector-join-agg-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        assert!(
            output.status.success(),
            "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
            describe(&output)
        );
        Self { dir, db }
    }

    fn db(&self) -> &Path {
        &self.db
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Shared fixture:
///   * `l` has 100 rows (ids 1..100) with duplicate, NULL, negative and
///     non-monotonic keys, NULL/NaN-ish REAL keys, NOCASE text, and mixed
///     integer/real aggregate inputs.
///   * `r` has 92 rows with an `INTEGER PRIMARY KEY` (`id`) used as the rowid
///     probe target, including negative rowids and gaps for missing keys.
///   * `r_rowid`, `r_under` and `r_oid` declare the rowid alias under the three
///     alternative names; `l_shadow` has a real column named `rowid` that
///     shadows the hidden rowid while `_rowid_` still reaches it.
///   * `empty_l`, `empty_r`, `allnull_l`, `allnull_r` and `r_zero` cover empty,
///     NULL-only and zero-rowid probes.
const SEED: &str = "
CREATE TABLE l(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    kr REAL,
    kt TEXT COLLATE NOCASE,
    grp INTEGER,
    va INTEGER,
    vr REAL,
    txt TEXT
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 90)
INSERT INTO l(id, k, kr, kt, grp, va, vr, txt)
SELECT i,
       CASE
           WHEN i % 13 = 0 THEN NULL
           WHEN i % 17 = 0 THEN 999
           ELSE (i * 11) % 100
       END,
       CASE
           WHEN i % 13 = 0 THEN NULL
           WHEN i % 19 = 0 THEN CAST('NaN' AS REAL)
           ELSE (i * 13) % 100
       END,
       CASE
           WHEN i % 9 = 0 THEN NULL
           WHEN i % 2 = 0 THEN 'alpha'
           WHEN i % 3 = 0 THEN 'ALPHA'
           ELSE printf('Tag%02d', i % 12)
       END,
       i % 7,
       CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 23) - 5 END,
       CASE WHEN i % 7 = 0 THEN NULL ELSE (i % 13) * 1.5 END,
       CASE WHEN i % 4 = 0 THEN NULL ELSE printf('t%02d', i % 8) END
FROM seq;
INSERT INTO l VALUES
    (91, NULL, NULL, 'alpha', 1, 5, 1.5, 'null-key'),
    (92, 0, 0.0, 'ALPHA', 2, 6, 2.5, 'zero-key'),
    (93, -4, -4.0, 'tag01', 3, 7, NULL, 'neg-key'),
    (94, -2, -2.0, 'TAG01', 4, NULL, 3.5, 'neg-key2'),
    (95, 2, CAST('NaN' AS REAL), 'beta', 5, 8, NULL, 'nanish1'),
    (96, 4, 0.0/0.0, 'BETA', 6, 9, 4.5, 'nanish2'),
    (97, 2, NULL, 'Beta', 0, 10, 5.5, 'dup-key'),
    (98, 1000, 1000.0, 'gamma', 6, 11, NULL, 'missing-right'),
    (99, 999, 999.0, 'GAMMA', 0, NULL, 6.5, 'missing-right'),
    (100, -4, NULL, NULL, 1, 12, 7.5, 'dup-neg');
CREATE TABLE r(id INTEGER PRIMARY KEY, rv INTEGER, label TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 90)
INSERT INTO r(id, rv, label)
SELECT i * 2, (i * 7) % 17, printf('R%02d', i % 10) FROM seq;
INSERT INTO r VALUES (-4, 11, 'R-4'), (-2, 13, 'R-2');
CREATE TABLE r_zero(id INTEGER PRIMARY KEY, v INTEGER);
INSERT INTO r_zero VALUES (0, 77), (1, 88);
CREATE TABLE r_rowid(rowid INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO r_rowid(rowid, v) SELECT i * 2, printf('rowid%03d', i) FROM seq;
CREATE TABLE r_under(_rowid_ INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO r_under(_rowid_, v) SELECT i * 2, printf('under%03d', i) FROM seq;
CREATE TABLE r_oid(oid INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO r_oid(oid, v) SELECT i * 2, printf('oid%03d', i) FROM seq;
CREATE TABLE l_shadow(rowid INTEGER, k INTEGER, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 90)
INSERT INTO l_shadow(_rowid_, rowid, k, v)
SELECT i * 10, i, (i * 3) % 50, printf('S%03d', i) FROM seq;
CREATE TABLE empty_l(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER);
CREATE TABLE empty_r(id INTEGER PRIMARY KEY, v INTEGER);
CREATE TABLE allnull_l(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER);
INSERT INTO allnull_l VALUES (1, NULL, 10), (2, NULL, 20), (3, NULL, NULL);
CREATE TABLE allnull_r(id INTEGER PRIMARY KEY, v INTEGER);
INSERT INTO allnull_r VALUES (1, 5), (2, 6);
";

#[test]
fn inner_join_aggregates_grouping_and_ordering() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("aggregates");
    let db = fixture.db();
    assert_parity(
        "aggregates",
        db,
        &[
            // Aggregates without GROUP BY over a plain and an INNER join.
            "SELECT count(*), sum(l.va), avg(l.va), min(l.va), max(l.va), total(l.va), sum(r.rv), avg(r.rv), min(r.rv), max(r.rv), total(r.rv) FROM l JOIN r ON l.k = r.id",
            "SELECT count(*), count(l.k), count(r.id), count(r.rv), sum(l.va), sum(r.rv), avg(l.va), avg(r.rv), min(l.va), max(l.va), min(r.rv), max(r.rv), total(l.va), total(r.rv) FROM l INNER JOIN r ON l.k = r.id",
            // Same join with a WHERE predicate on the left table.
            "SELECT count(*), sum(l.va), avg(l.va), min(l.va), max(l.va), total(l.va), sum(r.rv), avg(r.rv), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va > 0",
            "SELECT l.grp, count(*), sum(l.va), avg(l.va), min(l.va), max(l.va), total(l.va) FROM l INNER JOIN r ON l.k = r.id WHERE l.va IS NOT NULL AND l.grp IN (0, 2, 4, 6) GROUP BY l.grp ORDER BY l.grp",
            // GROUP BY a plain column, with every requested aggregate.
            "SELECT l.grp, count(*), count(l.k), count(r.id), count(r.rv), sum(l.va), sum(r.rv), total(l.va), total(r.rv), avg(l.va), avg(r.rv), min(l.va), max(l.va), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // GROUP BY a plain right-side column.
            "SELECT r.rv, count(*), sum(l.va), avg(l.va), min(l.va), max(l.va), total(l.va) FROM l JOIN r ON l.k = r.id GROUP BY r.rv ORDER BY r.rv",
            // GROUP BY `column % constant` on left and right columns.
            "SELECT l.grp % 3 AS bucket, count(*), sum(l.va), total(l.vr), avg(l.vr), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp % 3 ORDER BY 1",
            "SELECT l.k % 5 AS bucket, count(*), sum(r.rv), avg(l.va), min(l.va), max(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.k IS NOT NULL GROUP BY l.k % 5 ORDER BY 1",
            "SELECT r.id % 7 AS bucket, count(*), sum(l.va), total(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY r.id % 7 ORDER BY 1",
            // Multiple grouping keys and mixed direction ordering.
            "SELECT l.grp, r.rv, count(*), sum(l.va), sum(r.rv), avg(l.vr) FROM l JOIN r ON l.k = r.id GROUP BY l.grp, r.rv ORDER BY l.grp DESC, r.rv ASC",
            // ORDER BY aliases, ordinals and aggregate expressions.
            "SELECT l.grp AS g, count(*) AS c, sum(r.rv) AS s FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY s DESC, g ASC",
            "SELECT l.grp, count(*) AS c, total(r.rv) AS s FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY 2 ASC, 1 DESC",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY count(*) DESC, l.grp ASC",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp % 2, l.grp",
        ],
    );
}

#[test]
fn null_nan_duplicate_and_empty_keys() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("keys");
    let db = fixture.db();
    assert_parity(
        "keys",
        db,
        &[
            // NULL left keys never match, even when selected/filtered.
            "SELECT count(*), sum(r.rv), min(l.id), max(l.id) FROM l JOIN r ON l.k = r.id WHERE l.k IS NULL",
            "SELECT l.id, l.k, r.id, r.rv FROM l JOIN r ON l.k = r.id WHERE l.k IS NULL ORDER BY l.id",
            "SELECT l.k IS NULL AS is_null, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.k IS NULL ORDER BY 1",
            "SELECT count(*) FROM l JOIN r ON l.k = r.id WHERE l.k IS NULL OR l.kr IS NULL",
            // NaN-ish REAL left keys (`CAST('NaN' AS REAL)` is 0.0 in SQLite,
            // `0.0/0.0` is NULL): neither matches a right row because `r` has
            // no rowid 0 or NULL.
            "SELECT count(*), sum(r.rv), min(l.id), max(l.id) FROM l JOIN r ON l.kr = r.id WHERE l.kr = CAST('NaN' AS REAL)",
            "SELECT count(*), sum(r.rv), min(l.id), max(l.id) FROM l JOIN r ON l.kr = r.id WHERE l.kr = 0.0/0.0",
            "SELECT l.id, l.kr, r.id FROM l JOIN r ON l.kr = r.id WHERE l.txt IN ('nanish1', 'nanish2', 'null-key') ORDER BY l.id",
            // Against `r_zero`, the NaN-coerced 0.0 key matches rowid 0, while
            // the NULL `0.0/0.0` key still does not match.
            "SELECT count(*), sum(r_zero.v), min(l.id), max(l.id) FROM l JOIN r_zero ON l.kr = r_zero.id WHERE l.kr = CAST('NaN' AS REAL)",
            "SELECT l.id, l.kr, r_zero.id, r_zero.v FROM l JOIN r_zero ON l.kr = r_zero.id WHERE l.id >= 91 ORDER BY l.id",
            "SELECT l.id, l.k, r_zero.id, r_zero.v FROM l JOIN r_zero ON l.k = r_zero.id ORDER BY l.id",
            // Duplicate, non-monotonic and out-of-order left keys aggregated
            // per key and per left rowid.
            "SELECT l.k, count(*), sum(l.va), sum(r.rv), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.k ORDER BY l.k",
            "SELECT l.id, l.k, count(*), sum(r.rv), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.id ORDER BY l.id",
            "SELECT l.k, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.k < 0 GROUP BY l.k ORDER BY l.k",
            // Missing right keys: 0, 999 and 1000 have no matching row in r.
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.k IN (0, 999, 1000)",
            "SELECT l.k, count(*) FROM l JOIN r ON l.k = r.id WHERE l.k > 180 GROUP BY l.k ORDER BY l.k",
            "SELECT count(*) FROM l JOIN r ON l.k = r.id",
            "SELECT count(*) FROM l JOIN r_zero ON l.k = r_zero.id WHERE l.k = 0",
            // Left rows 91..100 in rowid order show which special keys match.
            "SELECT l.id, l.k, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.id >= 91 GROUP BY l.id ORDER BY l.id",
            "SELECT l.id, l.kr, count(*), sum(r_zero.v) FROM l JOIN r_zero ON l.kr = r_zero.id WHERE l.id >= 91 GROUP BY l.id ORDER BY l.id",
            // Empty tables on either side, with and without grouping.
            "SELECT count(*), sum(r.rv), avg(r.rv), min(r.rv), max(r.rv), total(r.rv), typeof(sum(r.rv)), typeof(total(r.rv)) FROM empty_l JOIN r ON empty_l.k = r.id",
            "SELECT count(*), sum(empty_r.v), avg(empty_r.v), min(empty_r.v), max(empty_r.v), total(empty_r.v), typeof(sum(empty_r.v)), typeof(total(empty_r.v)) FROM l JOIN empty_r ON l.k = empty_r.id",
            "SELECT count(*), sum(empty_r.v), total(empty_r.v) FROM empty_l JOIN empty_r ON empty_l.k = empty_r.id",
            "SELECT empty_l.k, count(*), sum(r.rv) FROM empty_l JOIN r ON empty_l.k = r.id GROUP BY empty_l.k ORDER BY 1",
            "SELECT l.grp, count(*), sum(empty_r.v) FROM l JOIN empty_r ON l.k = empty_r.id GROUP BY l.grp ORDER BY 1",
            // All-NULL left keys against a normal right table.
            "SELECT count(*), sum(allnull_r.v), total(allnull_r.v) FROM allnull_l JOIN allnull_r ON allnull_l.k = allnull_r.id",
            "SELECT allnull_l.k, count(*), sum(allnull_r.v) FROM allnull_l JOIN allnull_r ON allnull_l.k = allnull_r.id GROUP BY allnull_l.k ORDER BY 1",
            // A WHERE that matches no rows still emits the aggregate row.
            "SELECT count(*), sum(r.rv), total(r.rv), min(r.rv), max(r.rv), typeof(sum(r.rv)) FROM l JOIN r ON l.k = r.id WHERE l.va > 1000",
        ],
    );
}

#[test]
fn text_nocase_grouping_and_min_max_collation() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("text");
    let db = fixture.db();
    assert_parity(
        "text",
        db,
        &[
            // NOCASE column grouping merges mixed-case spellings.
            "SELECT l.kt, count(*), sum(l.va), min(l.va), max(l.va) FROM l JOIN r ON l.k = r.id GROUP BY l.kt ORDER BY l.kt",
            // BINARY text column grouping keeps mixed-case spellings apart.
            "SELECT l.txt, count(*), sum(r.rv), total(l.vr), avg(l.vr) FROM l JOIN r ON l.k = r.id GROUP BY l.txt ORDER BY l.txt",
            // Explicit COLLATE overrides on the grouping key.
            "SELECT l.kt COLLATE BINARY, count(*), sum(l.va) FROM l JOIN r ON l.k = r.id GROUP BY l.kt COLLATE BINARY ORDER BY 1",
            "SELECT l.txt COLLATE NOCASE, count(*), sum(l.va) FROM l JOIN r ON l.k = r.id GROUP BY l.txt COLLATE NOCASE ORDER BY 1",
            // MIN/MAX over text with column and explicit collations.
            "SELECT l.grp, min(l.kt), max(l.kt), min(l.txt), max(l.txt), min(l.txt COLLATE NOCASE), max(l.txt COLLATE NOCASE) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT min(l.kt), max(l.kt), min(l.txt), max(l.txt), min(l.txt COLLATE NOCASE), max(l.txt COLLATE NOCASE) FROM l JOIN r ON l.k = r.id",
            // Text grouping combined with a WHERE filter and ordering.
            "SELECT l.kt, l.txt, count(*), sum(l.va), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.txt IS NOT NULL GROUP BY l.kt, l.txt ORDER BY l.kt, l.txt",
        ],
    );
}

#[test]
fn rowid_alias_column_names() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("rowid_aliases");
    let db = fixture.db();
    assert_parity(
        "rowid_aliases",
        db,
        &[
            // Right table with `id INTEGER PRIMARY KEY`, reached via every
            // rowid spelling on the right side.
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id",
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.rowid",
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r._rowid_",
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.oid",
            "SELECT l.grp, count(*), sum(r.rv), min(r.id), max(r.id) FROM l JOIN r ON l.k = r.rowid GROUP BY l.grp ORDER BY l.grp",
            // Declared `rowid INTEGER PRIMARY KEY` on the right.
            "SELECT l.grp, count(*), sum(l.va), min(x.rowid), max(x.rowid) FROM l JOIN r_rowid x ON l.k = x.rowid GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va) FROM l JOIN r_rowid x ON l.k = x._rowid_",
            "SELECT count(*), sum(l.va) FROM l JOIN r_rowid x ON l.k = x.oid",
            "SELECT x.rowid, count(*), sum(l.va) FROM l JOIN r_rowid x ON l.k = x.rowid GROUP BY x.rowid ORDER BY x.rowid LIMIT 8",
            // Declared `_rowid_ INTEGER PRIMARY KEY` on the right.
            "SELECT l.grp, count(*), sum(l.va), min(x._rowid_), max(x._rowid_) FROM l JOIN r_under x ON l.k = x._rowid_ GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va) FROM l JOIN r_under x ON l.k = x.rowid",
            "SELECT count(*), sum(l.va) FROM l JOIN r_under x ON l.k = x.oid",
            // Declared `oid INTEGER PRIMARY KEY` on the right.
            "SELECT l.grp, count(*), sum(l.va), min(x.oid), max(x.oid) FROM l JOIN r_oid x ON l.k = x.oid GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va) FROM l JOIN r_oid x ON l.k = x.rowid",
            "SELECT count(*), sum(l.va) FROM l JOIN r_oid x ON l.k = x._rowid_",
            // Rowid spellings on the left side.
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.rowid = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l._rowid_ = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.oid = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(x.v) FROM l JOIN r_rowid x ON l.rowid = x.rowid GROUP BY l.grp ORDER BY l.grp",
            // A declared column named `rowid` shadows the hidden rowid, while
            // `_rowid_` and `oid` still reach the hidden rowid.
            "SELECT count(*), sum(r.rv) FROM l_shadow s JOIN r ON s.rowid = r.id",
            "SELECT count(*), sum(r.rv) FROM l_shadow s JOIN r ON s._rowid_ = r.id",
            "SELECT count(*), sum(r.rv) FROM l_shadow s JOIN r ON s.oid = r.id",
            "SELECT s.rowid, count(*), sum(r.rv) FROM l_shadow s JOIN r ON s.rowid = r.id GROUP BY s.rowid ORDER BY s.rowid LIMIT 8",
            "SELECT s._rowid_, count(*), sum(r.rv) FROM l_shadow s JOIN r ON s._rowid_ = r.id GROUP BY s._rowid_ ORDER BY s._rowid_ LIMIT 8",
            "SELECT s.rowid, s._rowid_, s.v, r.id, r.rv FROM l_shadow s JOIN r ON s._rowid_ = r.id ORDER BY s.rowid LIMIT 8",
        ],
    );
}

#[test]
fn where_on_left_table_comparisons_between_null() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("where");
    let db = fixture.db();
    assert_parity(
        "where",
        db,
        &[
            // Qualified left-only predicates keep the fused path.
            "SELECT count(*), sum(l.va), sum(r.rv), min(l.id), max(l.id) FROM l JOIN r ON l.k = r.id WHERE l.va > 10",
            "SELECT count(*), sum(l.va), sum(r.rv), min(l.id), max(l.id) FROM l JOIN r ON l.k = r.id WHERE l.va < 0",
            "SELECT count(*), sum(l.va), sum(r.rv), min(l.id), max(l.id) FROM l JOIN r ON l.k = r.id WHERE l.va >= 2 AND l.va <= 8",
            "SELECT l.grp, count(*), sum(l.va), total(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va > 5 GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va BETWEEN 3 AND 12 GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va NOT BETWEEN 3 AND 12 GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va IS NULL",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va IS NULL GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va IS NOT NULL",
            "SELECT l.grp, count(*), sum(l.va) FROM l JOIN r ON l.k = r.id WHERE l.va IS NULL OR l.va > 18 GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va IN (1, 2, 3, NULL) GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va NOT IN (1, 2, 3) GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.kt, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.kt = 'alpha' GROUP BY l.kt ORDER BY l.kt",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.kt LIKE 'tag%' GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.vr IS NULL",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.vr IS NOT NULL AND l.grp % 2 = 0 GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.k IS NOT NULL AND l.k > 0 GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.grp = 0",
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE 0",
            "SELECT count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va > 1000",
            // Unqualified left column in WHERE forces the scalar fallback and
            // must still agree with the oracle.
            "SELECT l.grp, count(*), sum(r.rv), min(l.va), max(l.va) FROM l JOIN r ON l.k = r.id WHERE va > 10 GROUP BY l.grp ORDER BY l.grp",
            // WHERE referencing the right table also falls back.
            "SELECT l.grp, count(*), sum(l.va), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE r.rv > 5 GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va) FROM l JOIN r ON l.k = r.id WHERE r.rv IS NULL",
            // Subquery in WHERE falls back.
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.va IN (SELECT va FROM l WHERE va > 0) GROUP BY l.grp ORDER BY l.grp",
        ],
    );
}

#[test]
fn projections_and_aggregate_typing() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("projections");
    let db = fixture.db();
    assert_parity(
        "projections",
        db,
        &[
            // Integer SUM/AVG/TOTAL/MIN/MAX typing.
            "SELECT typeof(sum(l.va)), typeof(avg(l.va)), typeof(total(l.va)), typeof(min(l.va)), typeof(max(l.va)), typeof(count(*)), typeof(count(l.va)) FROM l JOIN r ON l.k = r.id",
            "SELECT l.grp, typeof(sum(l.va)), sum(l.va), typeof(avg(l.va)), avg(l.va), typeof(total(l.va)), total(l.va), typeof(min(l.va)), min(l.va), typeof(max(l.va)), max(l.va) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // Real SUM/AVG/TOTAL/Min/Max typing.
            "SELECT typeof(sum(l.vr)), typeof(avg(l.vr)), typeof(total(l.vr)), typeof(min(l.vr)), typeof(max(l.vr)) FROM l JOIN r ON l.k = r.id",
            "SELECT l.grp, typeof(sum(l.vr)), sum(l.vr), typeof(avg(l.vr)), avg(l.vr), typeof(total(l.vr)), total(l.vr), typeof(min(l.vr)), min(l.vr), typeof(max(l.vr)), max(l.vr) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // Mixed integer/real expression promotes SUM to real.
            "SELECT l.grp, typeof(sum(CASE WHEN l.va % 2 = 0 THEN l.va ELSE l.vr END)), sum(CASE WHEN l.va % 2 = 0 THEN l.va ELSE l.vr END), typeof(avg(CASE WHEN l.va % 2 = 0 THEN l.va ELSE l.vr END)), avg(CASE WHEN l.va % 2 = 0 THEN l.va ELSE l.vr END) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // Empty aggregate typing.
            "SELECT typeof(sum(l.va)), sum(l.va), typeof(avg(l.va)), avg(l.va), typeof(min(l.va)), min(l.va), typeof(max(l.va)), max(l.va), typeof(total(l.va)), total(l.va), typeof(count(*)), count(*) FROM l JOIN r ON l.k = r.id WHERE l.va > 1000",
            // Text aggregate typing and collations.
            "SELECT l.grp, typeof(min(l.kt)), min(l.kt), typeof(max(l.kt)), max(l.kt), typeof(min(l.txt)), min(l.txt), typeof(max(l.txt)), max(l.txt) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // Projection mixtures: literals, expressions, grouped columns,
            // aggregates and aliases.
            "SELECT 'tag', 123, 4.5, NULL, l.grp, l.grp * 2, printf('g%d', l.grp), l.grp IS NULL, l.grp || 'x', count(*), count(r.id), sum(l.va), total(l.vr), avg(l.va), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp AS g, count(*) AS rows, sum(l.va) AS sum_int, total(l.vr) AS sum_real, avg(l.va) AS avg_int, min(l.txt) AS lo, max(l.txt) AS hi FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY g",
            // DISTINCT aggregates are still aggregates over the fused join.
            "SELECT count(DISTINCT r.rv), sum(DISTINCT r.rv), total(DISTINCT l.va), avg(DISTINCT l.va), min(DISTINCT r.rv), max(DISTINCT r.rv) FROM l JOIN r ON l.k = r.id",
            "SELECT l.grp, count(DISTINCT r.rv), sum(DISTINCT r.rv), total(DISTINCT l.va) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // Aggregate arithmetic and CASE over aggregates.
            "SELECT l.grp, count(*) + 1, sum(l.va) * 2, sum(r.rv) - min(r.rv), CASE WHEN count(*) > 1 THEN 'many' ELSE 'one' END FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv), count(*) - count(r.rv), coalesce(min(l.va), 0), coalesce(max(r.rv), 0) FROM l JOIN r ON l.k = r.id",
            // Table aliases in the FROM clause.
            "SELECT a.grp, count(*), sum(a.va), sum(b.rv), min(b.label), max(b.label) FROM l AS a JOIN r AS b ON a.k = b.id GROUP BY a.grp ORDER BY a.grp",
            "SELECT x.grp, count(*), sum(x.va), sum(y.rv) FROM l x INNER JOIN r y ON x.k = y.id WHERE x.va IS NOT NULL GROUP BY x.grp ORDER BY x.grp",
            // Projecting the right rowid alias column.
            "SELECT r.id, count(*), sum(l.va), min(r.rv), max(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY r.id ORDER BY r.id LIMIT 12",
            "SELECT r_rowid.rowid, count(*), sum(l.va), min(r_rowid.v), max(r_rowid.v) FROM l JOIN r_rowid ON l.k = r_rowid.rowid GROUP BY r_rowid.rowid ORDER BY r_rowid.rowid LIMIT 12",
        ],
    );
}

#[test]
fn unsupported_shapes_fall_back_and_still_match() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("fallback");
    let db = fixture.db();
    assert_parity(
        "fallback",
        db,
        &[
            // LEFT / RIGHT / FULL joins are outside the fused inner-join path.
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l LEFT JOIN r ON l.k = r.id",
            "SELECT l.grp, count(*), sum(l.va), sum(r.rv), total(r.rv), avg(r.rv), min(r.rv), max(r.rv) FROM l LEFT JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l RIGHT JOIN r ON l.k = r.id",
            "SELECT l.grp, count(*), sum(l.va), sum(r.rv) FROM l RIGHT JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l FULL JOIN r ON l.k = r.id",
            "SELECT l.grp, count(*), sum(l.va), sum(r.rv) FROM l FULL JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // USING / NATURAL constraints instead of an ON equality.
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l JOIN r USING(id)",
            "SELECT l.grp, count(*), sum(l.va), sum(r.rv) FROM l JOIN r USING(id) GROUP BY l.grp ORDER BY l.grp",
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l NATURAL JOIN r",
            "SELECT l.grp, count(*), sum(l.va), sum(r.rv) FROM l NATURAL JOIN r GROUP BY l.grp ORDER BY l.grp",
            // Non-rowid join keys.
            "SELECT count(*), sum(l.va), sum(r.rv) FROM l JOIN r ON l.k = r.rv",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.rv GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.va = r.rv GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.kr = r.rv GROUP BY l.grp ORDER BY l.grp",
            // HAVING.
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp HAVING count(*) > 5 ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp HAVING sum(r.rv) >= 40 ORDER BY l.grp",
            "SELECT count(*) FROM l JOIN r ON l.k = r.id HAVING count(*) > 0",
            // DISTINCT.
            "SELECT DISTINCT l.grp, count(*) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT DISTINCT l.grp, r.rv, count(*), sum(l.va) FROM l JOIN r ON l.k = r.id GROUP BY l.grp, r.rv ORDER BY l.grp, r.rv",
            // Window functions.
            "SELECT l.grp, count(*), sum(count(*)) OVER () FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), row_number() OVER (ORDER BY l.grp) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            // LIMIT / OFFSET.
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp LIMIT 3",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp LIMIT 3 OFFSET 2",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp LIMIT -1 OFFSET 1",
            // Subqueries in SELECT, WHERE, FROM and EXISTS.
            "SELECT (SELECT max(id) FROM r), l.grp, count(*) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE EXISTS (SELECT 1 FROM r AS r2 WHERE r2.id = l.k) GROUP BY l.grp ORDER BY l.grp",
            "SELECT sub.grp, count(*), sum(sub.rv) FROM (SELECT l.grp AS grp, r.rv AS rv FROM l JOIN r ON l.k = r.id) AS sub GROUP BY sub.grp ORDER BY sub.grp",
            // Join-key expressions and other expression shapes.
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k + 1 = r.id GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id + 0 GROUP BY l.grp ORDER BY l.grp",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = abs(r.id) GROUP BY l.grp ORDER BY l.grp",
            // Supported projection/group expressions alongside the fused path.
            "SELECT (l.grp + 1) % 4 AS g, count(*), sum(l.va) + 1, CASE WHEN count(*) > 5 THEN 'big' ELSE 'small' END FROM l JOIN r ON l.k = r.id GROUP BY (l.grp + 1) % 4 ORDER BY g",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp + 1 ORDER BY 1",
            // ORDER BY shapes that fall back (collation, NULLS, expression).
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp COLLATE BINARY DESC",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp NULLS LAST",
            "SELECT l.grp, count(*), sum(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY abs(l.grp), l.grp",
            // CTE and three-table joins.
            "WITH joined AS (SELECT l.grp AS grp, r.rv AS rv FROM l JOIN r ON l.k = r.id) SELECT grp, count(*), sum(rv) FROM joined GROUP BY grp ORDER BY grp",
            "SELECT count(*), sum(l.va), sum(r.rv), sum(r_oid.oid) FROM l JOIN r ON l.k = r.id JOIN r_oid ON r.rv = r_oid.oid",
            "SELECT l.grp, count(*), sum(r.rv), sum(r_oid.oid) FROM l JOIN r ON l.k = r.id JOIN r_oid ON r.rv = r_oid.oid GROUP BY l.grp ORDER BY l.grp",
            // Wildcard select item.
            "SELECT * FROM l JOIN r ON l.k = r.id GROUP BY l.id, r.id ORDER BY l.id LIMIT 3",
        ],
    );

    // Invalid SQL still has matching exit status and stdout bytes.
    assert_error_parity(
        "fallback",
        db,
        "SELECT count(*) FROM l JOIN r ON l.k = r.id GROUP BY l.grp HAVING nope",
    );
    assert_error_parity(
        "fallback",
        db,
        "SELECT count(*) + FROM l JOIN r ON l.k = r.id",
    );
}

#[test]
fn vector_off_agrees_with_oracle_and_vector_on() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("vector_off");
    let db = fixture.db();
    let queries = [
        "SELECT l.grp, count(*), sum(l.va), sum(r.rv), avg(r.rv), min(r.rv), max(r.rv), total(r.rv) FROM l JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
        "SELECT l.grp % 3, count(*), sum(l.va), total(l.vr) FROM l JOIN r ON l.k = r.id WHERE l.va BETWEEN 2 AND 10 GROUP BY l.grp % 3 ORDER BY 1",
        "SELECT l.kt, count(*), min(l.txt), max(l.txt) FROM l JOIN r ON l.k = r.id GROUP BY l.kt ORDER BY l.kt",
        "SELECT count(*), sum(l.va), sum(r.rv) FROM l JOIN r ON l.k = r.id WHERE l.k IS NULL",
        "SELECT count(*), sum(r.rv), total(r.rv) FROM empty_l JOIN r ON empty_l.k = r.id",
        "SELECT l.grp, count(*), sum(r.rv) FROM l LEFT JOIN r ON l.k = r.id GROUP BY l.grp ORDER BY l.grp",
    ];
    for &sql in &queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        let vector_on = run_cli(OURS, db, sql, None);
        let vector_off = run_cli(OURS, db, sql, Some("off"));
        assert!(
            expected.status.success(),
            "oracle failed for `{sql}`: {}",
            describe(&expected)
        );
        assert_eq!(
            (expected.status.code(), &expected.stdout),
            (vector_on.status.code(), &vector_on.stdout),
            "vector-on parity mismatch for `{sql}`\n  oracle: {}\n  ours:   {}",
            describe(&expected),
            describe(&vector_on),
        );
        assert_eq!(
            (expected.status.code(), &expected.stdout),
            (vector_off.status.code(), &vector_off.stdout),
            "vector-off parity mismatch for `{sql}`\n  oracle: {}\n  ours:   {}",
            describe(&expected),
            describe(&vector_off),
        );
    }
}
