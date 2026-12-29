//! Differential parity tests for the aliased self-join count shortcut and
//! direct rowid join counts from commit 6e8a72f
//! ("Defer ORDER BY row decode and shortcut aliased self-join counts").
//!
//! Every SQL statement is executed through both this crate's CLI
//! (`rusty-sqlite`) and the reference SQLite 3.55.0 CLI in `no rust/sqlite3`
//! against the same fixture database. Exact stdout bytes, exact stderr bytes
//! and the process exit status must match. Our CLI is run both with its
//! default vector configuration and with `RUSTY_VECTOR=off`.
//!
//! The fixture is seeded by the oracle, lives under `/tmp/opencode`, and is
//! removed when dropped. The main table has ~100 rows so scans cross a single
//! direct-scan batch, and the tables cover negative, zero and duplicate keys,
//! empty tables, declared rowid aliases named `rowid`, `_rowid_` and `oid`,
//! default and generated columns, and shadowed rowid columns.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");
const TEMP_ROOT: &str = "/tmp/opencode";

fn oracle_available() -> bool {
    Path::new(SQLITE3).is_file()
}

fn run_cli(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.current_dir(REPO_ROOT).arg(db);
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            // Keep the default vector path even when the caller's shell sets
            // RUSTY_VECTOR=off.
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
        .unwrap_or_else(|error| panic!("failed to write SQL to {program}: {error}"));
    child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}"))
}

fn describe(output: &Output) -> String {
    format!(
        "exit={:?} stdout_len={} stdout={:?} stderr_len={} stderr={:?}",
        output.status.code(),
        output.stdout.len(),
        String::from_utf8_lossy(&output.stdout),
        output.stderr.len(),
        String::from_utf8_lossy(&output.stderr),
    )
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-self-join-count-{}-{id}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        if !output.status.success() || !output.stderr.is_empty() {
            let _ = fs::remove_dir_all(&dir);
            panic!(
                "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
                describe(&output)
            );
        }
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

/// Compares exact exit status, stdout bytes and stderr bytes in both the
/// default vector configuration and with the vector path disabled.
fn assert_parity(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!(
                "{label}: oracle rejected SQL:\n{sql}\n  oracle: {}",
                describe(&expected),
            ));
            continue;
        }
        for (mode, vector_env) in [("default", None), ("off", Some("off"))] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code()
                || expected.stdout != actual.stdout
                || expected.stderr != actual.stderr
            {
                failures.push(format!(
                    "{label}: mismatch (mode={mode}) for SQL:\n{sql}\n  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: {} parity failure(s):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// Seed data.
///
/// * `t` has 100 rows (`id` 1..100) with NULLs and duplicates in `k`, `val`
///   and `txt`.
/// * `u` has the same 100 rows plus `-5`, `0` and `101`, giving the same rowid
///   set as `t` plus extra rows on both sides for outer joins.
/// * `signed` has negative, zero and positive rowids.
/// * `dup` has duplicate non-rowid keys; `shadow` has a real `rowid` column
///   with duplicate values that shadows the hidden rowid.
/// * `r_rowid`, `r_under` and `r_oid` declare the rowid alias under the three
///   alternative names, each with 100 rows.
/// * `t_def` uses DEFAULT values; `t_gen` has VIRTUAL and STORED generated
///   columns.
/// * `empty` has no rows.
const SEED: &str = r#"
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    grp INTEGER,
    val INTEGER,
    txt TEXT
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO t(id, k, grp, val, txt)
SELECT i,
       CASE WHEN i % 10 = 0 THEN NULL ELSE i % 37 END,
       i % 7,
       CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 17) % 101 - 20 END,
       printf('v%03d', i % 13)
FROM seq;
CREATE TABLE u(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    grp INTEGER,
    val INTEGER,
    txt TEXT
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO u(id, k, grp, val, txt)
SELECT i,
       CASE WHEN i % 10 = 0 THEN NULL ELSE i % 37 END,
       i % 7,
       CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 17) % 101 - 20 END,
       printf('v%03d', i % 13)
FROM seq;
INSERT INTO u VALUES
    (-5, 1, 2, 3, 'u-neg'),
    (0, 2, 3, 4, 'u-zero'),
    (101, 3, 4, 5, 'u-extra');
CREATE TABLE signed(key INTEGER PRIMARY KEY, tag TEXT);
INSERT INTO signed VALUES
    (-100, 'n100'),
    (-5, 'n5'),
    (-1, 'n1'),
    (0, 'z'),
    (1, 'p1'),
    (2, 'p2'),
    (5, 'p5'),
    (100, 'p100');
CREATE TABLE dup(id INTEGER, tag TEXT);
INSERT INTO dup(rowid, id, tag) VALUES
    (1, 5, 'a'),
    (2, 5, 'b'),
    (3, -1, 'c'),
    (4, 0, 'd'),
    (5, -1, 'e'),
    (6, 5, 'f');
CREATE TABLE shadow(rowid INTEGER, v TEXT);
INSERT INTO shadow(rowid, v) VALUES
    (5, 'a'), (5, 'b'), (-1, 'c'), (0, 'd'), (0, 'e'), (2, 'f');
CREATE TABLE r_rowid(rowid INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO r_rowid(rowid, v) SELECT i, printf('r%03d', i) FROM seq;
CREATE TABLE r_under(_rowid_ INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO r_under(_rowid_, v) SELECT i, printf('u%03d', i) FROM seq;
CREATE TABLE r_oid(oid INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO r_oid(oid, v) SELECT i, printf('o%03d', i) FROM seq;
CREATE TABLE t_def(id INTEGER PRIMARY KEY, val INTEGER DEFAULT 42, txt TEXT DEFAULT 'dflt');
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO t_def(id) SELECT i FROM seq;
INSERT INTO t_def(id, val) VALUES (101, NULL), (102, -3);
CREATE TABLE t_gen(
    id INTEGER PRIMARY KEY,
    val INTEGER,
    virt INTEGER GENERATED ALWAYS AS (id * 2) VIRTUAL,
    stor INTEGER GENERATED ALWAYS AS (coalesce(val, 0) + 100) STORED
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO t_gen(id, val)
SELECT i, CASE WHEN i % 5 = 0 THEN NULL ELSE i % 9 END FROM seq;
CREATE TABLE empty(id INTEGER PRIMARY KEY, v TEXT);
"#;

#[test]
fn aliased_self_join_count_shortcut_and_rowid_bounds() {
    let fixture = Fixture::new("bounds");
    assert_parity(
        "bounds",
        fixture.db(),
        &[
            // The basic aliased self-join count shortcut.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id;",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t AS a JOIN t AS b ON a.id = b.id",
            "SELECT count(*) FROM t a INNER JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN t b ON b.id = a.id",
            // WHERE rowid bounds covered by the direct rowid scan.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id < 50",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id <= 50",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id > 50",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id >= 50",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id = 37",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id BETWEEN 10 AND 20",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id > 10 AND a.id <= 30",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id >= 10 AND a.id < 30",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id > 60 AND a.id < 40",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id > 100",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id < 0",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id = 0",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id >= 0 AND a.id <= 100",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id BETWEEN -5 AND 5",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE 40 < a.id AND a.id <= 60",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id <= 1",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id >= 100",
            // Rowid bounds with a table aliased through the declared column
            // and through the hidden rowid spellings.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a._rowid_ < 25",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.oid BETWEEN 75 AND 100",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.rowid = 1",
            // Fallback shapes that are not representable as a single rowid
            // bound but must still produce the same count.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id != 50",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id = 50 OR a.id = 51",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id IN (1, 2, 3, 50, 100)",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id = '37'",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id = 'not-an-int'",
        ],
    );
}

#[test]
fn aliased_self_join_multiple_aliases_and_subqueries() {
    let fixture = Fixture::new("aliases_subqueries");
    assert_parity(
        "aliases_subqueries",
        fixture.db(),
        &[
            // Three-table self joins and four-table self joins.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id JOIN t c ON b.id = c.id;",
            "SELECT count(*) FROM t a INNER JOIN t b ON a.id = b.id INNER JOIN t c ON b.id = c.id",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id JOIN t c ON b.id = c.id WHERE a.id < 10",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id JOIN t c ON b.id = c.id WHERE a.id BETWEEN 25 AND 35",
            "SELECT a.id, count(*) FROM t a JOIN t b ON a.id = b.id JOIN t c ON b.id = c.id WHERE a.id <= 5 GROUP BY a.id ORDER BY a.id",
            "SELECT count(*) FROM t x JOIN t y ON x.id = y.id JOIN t z ON z.id = y.id WHERE x.id > 95",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id JOIN u c ON b.id = c.id",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id JOIN t c ON b.id = c.id JOIN t d ON c.id = d.id WHERE a.id IN (10, 20, 30)",
            // Subquery wrappers, derived-table self joins and CTEs.
            "SELECT count(*) FROM (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id)",
            "SELECT c FROM (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id WHERE a.id < 3)",
            "SELECT max(c), min(c), sum(c) FROM (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id)",
            "SELECT count(*) FROM (SELECT * FROM t WHERE id <= 20) a JOIN (SELECT * FROM t WHERE id <= 20) b ON a.id = b.id",
            "SELECT count(*) FROM (SELECT id FROM t WHERE id BETWEEN 5 AND 15) a JOIN (SELECT id FROM t WHERE id BETWEEN 5 AND 15) b ON a.id = b.id",
            "SELECT count(*) FROM (SELECT * FROM t WHERE id <= 20) a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN (SELECT * FROM t WHERE id <= 20) b ON a.id = b.id WHERE a.id > 10",
            "SELECT c FROM (SELECT count(*) AS c FROM (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id WHERE a.id <= 7))",
            "SELECT count(*) FROM (SELECT * FROM (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id))",
            "WITH counted AS (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id) SELECT * FROM counted",
            "WITH counted AS (SELECT count(*) AS c FROM t a JOIN t b ON a.id = b.id WHERE a.id BETWEEN 1 AND 9) SELECT c, c * 2 FROM counted",
            "SELECT count(*) FROM (SELECT a.id FROM t a JOIN t b ON a.id = b.id WHERE a.id <= 12) WHERE id % 2 = 0",
        ],
    );
}

#[test]
fn rowid_alias_names_signed_duplicate_and_empty() {
    let fixture = Fixture::new("rowid_shapes");
    assert_parity(
        "rowid_shapes",
        fixture.db(),
        &[
            // Hidden rowid pseudo-aliases on t (`id INTEGER PRIMARY KEY`).
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN t b ON a.rowid = b.rowid",
            "SELECT count(*) FROM t a JOIN t b ON a._rowid_ = b._rowid_",
            "SELECT count(*) FROM t a JOIN t b ON a.oid = b.oid",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.rowid",
            "SELECT count(*) FROM t a JOIN t b ON a.rowid = b.id",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b._rowid_",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.oid",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.rowid WHERE a.id < 5",
            "SELECT count(*) FROM t a JOIN t b ON a._rowid_ = b.id WHERE a._rowid_ BETWEEN 2 AND 4",
            "SELECT count(*) FROM t a JOIN t b ON a.oid = b.oid WHERE a.oid > 95",
            // Declared rowid alias named `rowid`.
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid;",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid WHERE a.rowid < 10",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid WHERE a.rowid BETWEEN 5 AND 9",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid WHERE a.rowid > 50 AND a.rowid <= 60",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a._rowid_ = b.rowid",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b._rowid_",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.oid = b.oid",
            "SELECT count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid WHERE a._rowid_ BETWEEN 1 AND 3",
            // Declared rowid alias named `_rowid_`.
            "SELECT count(*) FROM r_under a JOIN r_under b ON a._rowid_ = b._rowid_;",
            "SELECT count(*) FROM r_under a JOIN r_under b ON a._rowid_ = b._rowid_ WHERE a._rowid_ < 10",
            "SELECT count(*) FROM r_under a JOIN r_under b ON a._rowid_ = b._rowid_ WHERE a._rowid_ BETWEEN 5 AND 9",
            "SELECT count(*) FROM r_under a JOIN r_under b ON a.rowid = b._rowid_",
            "SELECT count(*) FROM r_under a JOIN r_under b ON a._rowid_ = b.rowid",
            "SELECT count(*) FROM r_under a JOIN r_under b ON a.oid = b.oid",
            // Declared rowid alias named `oid`.
            "SELECT count(*) FROM r_oid a JOIN r_oid b ON a.oid = b.oid;",
            "SELECT count(*) FROM r_oid a JOIN r_oid b ON a.oid = b.oid WHERE a.oid < 10",
            "SELECT count(*) FROM r_oid a JOIN r_oid b ON a.oid = b.oid WHERE a.oid BETWEEN 5 AND 9",
            "SELECT count(*) FROM r_oid a JOIN r_oid b ON a.rowid = b.oid",
            "SELECT count(*) FROM r_oid a JOIN r_oid b ON a.oid = b._rowid_",
            "SELECT count(*) FROM r_oid a JOIN r_oid b ON a.rowid = b.rowid",
            // Negative, zero and positive rowids.
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key;",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key < 0",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key <= 0",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key BETWEEN -5 AND 2",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key > 0 AND a.key <= 5",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key = 0",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key = -1",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key BETWEEN -100 AND -1",
            "SELECT count(*) FROM signed a JOIN signed b ON a.key = b.key WHERE a.key >= 1",
            "SELECT count(*) FROM signed a JOIN signed b ON a.rowid = b.rowid",
            "SELECT count(*) FROM signed a JOIN signed b ON a._rowid_ = b._rowid_ WHERE a._rowid_ < 0",
            "SELECT count(*) FROM signed a JOIN signed b ON a.oid = b.oid WHERE a.oid BETWEEN -1 AND 2",
            // Duplicate join keys, duplicate declared `rowid` column values and
            // a real column shadowing the hidden rowid.
            "SELECT count(*) FROM dup a JOIN dup b ON a.id = b.id;",
            "SELECT a.id, count(*) FROM dup a JOIN dup b ON a.id = b.id GROUP BY a.id ORDER BY a.id",
            "SELECT count(*) FROM dup a JOIN dup b ON a.rowid = b.rowid",
            "SELECT count(*) FROM dup a JOIN dup b ON a._rowid_ = b._rowid_",
            "SELECT count(*) FROM shadow a JOIN shadow b ON a.rowid = b.rowid;",
            "SELECT a.rowid, count(*) FROM shadow a JOIN shadow b ON a.rowid = b.rowid GROUP BY a.rowid ORDER BY a.rowid",
            "SELECT count(*) FROM shadow a JOIN shadow b ON a._rowid_ = b._rowid_",
            "SELECT count(*) FROM shadow a JOIN shadow b ON a.oid = b.oid",
            "SELECT count(*) FROM shadow a JOIN shadow b ON a._rowid_ = b._rowid_ WHERE a._rowid_ <= 3",
            // Empty tables on either side.
            "SELECT count(*) FROM empty a JOIN empty b ON a.id = b.id;",
            "SELECT count(*) FROM empty a JOIN empty b ON a.id = b.id WHERE a.id < 5",
            "SELECT count(*) FROM empty a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN empty b ON a.id = b.id",
            "SELECT count(b.id) FROM empty a LEFT JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM empty a JOIN empty b ON a.rowid = b.rowid",
            "SELECT count(*) FROM empty a JOIN empty b ON a.id = b.id GROUP BY b.id % 7",
        ],
    );
}

#[test]
fn non_self_join_rowid_counts_and_fallbacks() {
    let fixture = Fixture::new("non_self_fallbacks");
    assert_parity(
        "non_self_fallbacks",
        fixture.db(),
        &[
            // Direct rowid join counts against a different table root.
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id;",
            "SELECT count(*) FROM t a INNER JOIN u b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.id < 25",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.id BETWEEN 10 AND 20",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.id > 90 AND a.id <= 100",
            "SELECT count(*) FROM u a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM u a JOIN t b ON a.id = b.id WHERE a.id >= 0",
            "SELECT count(*) FROM u a JOIN t b ON a.id = b.id WHERE a.id <= 0",
            "SELECT count(*) FROM signed a JOIN t b ON a.key = b.id",
            "SELECT count(*) FROM t a JOIN signed b ON a.id = b.key",
            "SELECT count(*) FROM t a JOIN u b ON a.rowid = b.rowid",
            "SELECT count(*) FROM t a JOIN u b ON a._rowid_ = b.id",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.oid",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id > 0 AND a.id < 3",
            // WHERE predicates on non-rowid left columns force the filter
            // fallback while keeping the fused join shape.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.val > 0",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.val BETWEEN -10 AND 10",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.txt = 'v001'",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.grp = 3",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.k IS NULL",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.val IS NOT NULL AND a.grp % 2 = 0",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id < 50 AND a.val > 0",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.val > 1000",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.val > 0",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.txt LIKE 'v%'",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.id < 50 AND a.val > 0",
            // Tables with DEFAULT values still agree and fall back from the
            // direct left-rowid shortcut.
            "SELECT count(*) FROM t_def a JOIN t_def b ON a.id = b.id;",
            "SELECT count(*) FROM t_def a JOIN t_def b ON a.id = b.id WHERE a.id < 50",
            "SELECT count(*) FROM t_def a JOIN t_def b ON a.id = b.id WHERE a.id BETWEEN 5 AND 15",
            "SELECT count(*) FROM t_def a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN t_def b ON a.id = b.id",
            "SELECT a.id, a.val, a.txt, count(*) FROM t_def a JOIN t_def b ON a.id = b.id WHERE a.id >= 100 GROUP BY a.id ORDER BY a.id",
            // Tables with generated columns are rejected by the fused join
            // path and must still match exactly.
            "SELECT count(*) FROM t_gen a JOIN t_gen b ON a.id = b.id;",
            "SELECT count(*) FROM t_gen a JOIN t_gen b ON a.id = b.id WHERE a.id BETWEEN 10 AND 20",
            "SELECT count(*) FROM t_gen a JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a JOIN t_gen b ON a.id = b.id",
            "SELECT a.id, count(*), min(a.virt), max(a.stor) FROM t_gen a JOIN t_gen b ON a.id = b.id WHERE a.id <= 5 GROUP BY a.id ORDER BY a.id",
            // Extra ON conjuncts force ON-evaluation fallback.
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id AND a.val = b.val",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id AND a.grp = b.grp",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id AND b.id < 50",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id AND a.id > 50 AND b.id < 100",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id AND a.id = 5",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id AND a.grp = b.grp",
            "SELECT count(*) FROM t a JOIN u b ON a.id = b.id AND a.val = b.val",
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id AND a.val > 1000",
        ],
    );
}

#[test]
fn outer_using_and_natural_join_parity() {
    let fixture = Fixture::new("outer_using_natural");
    assert_parity(
        "outer_using_natural",
        fixture.db(),
        &[
            // LEFT JOIN.
            "SELECT count(*) FROM t a LEFT JOIN t b ON a.id = b.id;",
            "SELECT count(*) FROM t a LEFT JOIN t b ON a.id = b.id WHERE a.id < 10",
            "SELECT count(*) FROM t a LEFT JOIN t b ON a.id = b.id WHERE b.id IS NULL",
            "SELECT count(b.id), count(a.id), count(*) FROM t a LEFT JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a LEFT JOIN u b ON a.id = b.id",
            "SELECT count(b.id), count(a.id), count(*) FROM t a LEFT JOIN u b ON a.id = b.id",
            // RIGHT JOIN.
            "SELECT count(*) FROM t a RIGHT JOIN t b ON a.id = b.id;",
            "SELECT count(*) FROM t a RIGHT JOIN t b ON a.id = b.id WHERE b.id < 10",
            "SELECT count(*) FROM t a RIGHT JOIN u b ON a.id = b.id",
            "SELECT count(a.id), count(b.id), count(*) FROM t a RIGHT JOIN u b ON a.id = b.id",
            "SELECT count(*) FROM t a RIGHT JOIN empty b ON a.id = b.id",
            // FULL JOIN.
            "SELECT count(*) FROM t a FULL JOIN t b ON a.id = b.id;",
            "SELECT count(*) FROM t a FULL JOIN t b ON a.id = b.id WHERE a.id < 10",
            "SELECT count(a.id), count(b.id), count(*) FROM t a FULL JOIN t b ON a.id = b.id",
            "SELECT count(*) FROM t a FULL JOIN u b ON a.id = b.id",
            "SELECT count(a.id), count(b.id), count(*) FROM t a FULL JOIN u b ON a.id = b.id",
            "SELECT count(*) FROM t a FULL JOIN empty b ON a.id = b.id",
            "SELECT count(*) FROM empty a FULL JOIN t b ON a.id = b.id",
            // USING.
            "SELECT count(*) FROM t a JOIN t b USING(id);",
            "SELECT count(*) FROM t a JOIN t b USING(id) WHERE a.id < 10",
            "SELECT count(*) FROM t a JOIN t b USING(id) WHERE id < 10",
            "SELECT count(*) FROM t a LEFT JOIN t b USING(id)",
            "SELECT count(*) FROM t a RIGHT JOIN t b USING(id)",
            "SELECT count(*) FROM t a FULL JOIN t b USING(id)",
            "SELECT count(*) FROM t a JOIN u b USING(id)",
            "SELECT count(*) FROM t a JOIN u b USING(id) WHERE id BETWEEN 10 AND 20",
            "SELECT count(*) FROM t a LEFT JOIN u b USING(id)",
            "SELECT count(*) FROM t a RIGHT JOIN u b USING(id)",
            "SELECT count(*) FROM t a FULL JOIN u b USING(id)",
            "SELECT count(*) FROM t a JOIN empty b USING(id)",
            // NATURAL (all common columns must compare equal).
            "SELECT count(*) FROM t a NATURAL JOIN t b;",
            "SELECT count(*) FROM t a NATURAL LEFT JOIN t b",
            "SELECT count(*) FROM t a NATURAL JOIN u b;",
            "SELECT count(*) FROM t a NATURAL LEFT JOIN u b",
            "SELECT count(*) FROM t a NATURAL JOIN empty b",
        ],
    );
}

#[test]
fn group_by_mod_counts_on_self_and_normal_joins() {
    let fixture = Fixture::new("group_mod");
    assert_parity(
        "group_mod",
        fixture.db(),
        &[
            // GROUP BY right column % constant on the aliased self-join.
            "SELECT b.id % 7 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 7 ORDER BY bucket;",
            "SELECT b.id % 7, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 7 ORDER BY 1",
            "SELECT a.id % 7 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY a.id % 7 ORDER BY bucket",
            "SELECT b.id % 10 AS bucket, count(*) AS c FROM t a JOIN t b ON a.id = b.id WHERE a.id <= 60 GROUP BY b.id % 10 ORDER BY bucket DESC",
            "SELECT b.id % 3 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id > 20 AND a.id <= 90 GROUP BY b.id % 3 ORDER BY bucket",
            "SELECT b.id % 7 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 7 ORDER BY count(*) DESC, bucket ASC",
            "SELECT b.id % 7 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 7 ORDER BY 2 DESC, 1",
            "SELECT b.id % 7 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 7 ORDER BY b.id % 7",
            "SELECT b.id % 7 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id BETWEEN 10 AND 40 GROUP BY b.id % 7 ORDER BY bucket",
            "SELECT b.id % 7 AS bucket, count(*) FROM t a INNER JOIN t b ON a.id = b.id GROUP BY b.id % 7 ORDER BY bucket",
            "SELECT b.id % 0 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 0 ORDER BY bucket",
            "SELECT b.val % 5 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id GROUP BY b.val % 5 ORDER BY bucket",
            "SELECT b.val % 5 AS bucket, count(*) FROM t a JOIN t b ON a.id = b.id WHERE a.id <= 50 GROUP BY b.val % 5 ORDER BY bucket",
            "SELECT b.key % 3 AS bucket, count(*) FROM signed a JOIN signed b ON a.key = b.key GROUP BY b.key % 3 ORDER BY bucket",
            "SELECT b.rowid % 5 AS bucket, count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid GROUP BY b.rowid % 5 ORDER BY bucket",
            "SELECT b.id % 5 AS bucket, count(*) AS c FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 5 HAVING count(*) > 15 ORDER BY bucket",
            "SELECT b.id % 5 AS bucket, count(*) AS c FROM t a JOIN t b ON a.id = b.id GROUP BY b.id % 5 ORDER BY bucket LIMIT 3 OFFSET 1",
            // GROUP BY right column % constant on a normal (different root)
            // join.
            "SELECT b.id % 7 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id GROUP BY b.id % 7 ORDER BY bucket;",
            "SELECT a.id % 7 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id GROUP BY a.id % 7 ORDER BY bucket",
            "SELECT b.grp % 3 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id GROUP BY b.grp % 3 ORDER BY bucket",
            "SELECT a.grp % 3 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id GROUP BY a.grp % 3 ORDER BY bucket",
            "SELECT b.id % 5 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.id BETWEEN 10 AND 50 GROUP BY b.id % 5 ORDER BY bucket",
            "SELECT b.id % 5 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id WHERE a.id < 25 GROUP BY b.id % 5 ORDER BY bucket DESC",
            "SELECT b.id % 5 AS bucket, count(*) AS c FROM t a JOIN u b ON a.id = b.id GROUP BY b.id % 5 ORDER BY c DESC, bucket",
            "SELECT b.id % 10 AS bucket, count(*) FROM t a JOIN u b ON a.id = b.id GROUP BY b.id % 10 ORDER BY 2 DESC, 1 ASC",
            "SELECT b.id % 5 AS bucket, count(*) FROM t a LEFT JOIN u b ON a.id = b.id GROUP BY b.id % 5 ORDER BY bucket",
            "SELECT b.id % 5 AS bucket, count(*) AS c FROM t a JOIN u b ON a.id = b.id GROUP BY b.id % 5 HAVING count(*) > 10 ORDER BY bucket",
            "SELECT b.id % 5 AS bucket, count(*) AS c FROM t a JOIN u b ON a.id = b.id GROUP BY b.id % 5 ORDER BY bucket LIMIT 2 OFFSET 2",
            "SELECT b.key % 4 AS bucket, count(*) FROM t a JOIN signed b ON a.id = b.key GROUP BY b.key % 4 ORDER BY bucket",
            "SELECT b.rowid % 5 AS bucket, count(*) FROM r_rowid a JOIN r_rowid b ON a.rowid = b.rowid GROUP BY b.rowid % 5 ORDER BY 1",
        ],
    );
}
