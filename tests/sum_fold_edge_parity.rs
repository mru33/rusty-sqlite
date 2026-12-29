//! Differential edge-case tests for `SumState::fold_values` and ungrouped
//! vector aggregate folding (commit e267274) against the reference SQLite
//! 3.55.0 CLI in `no rust/sqlite3`.
//!
//! The fixture exercises integer-only runs (including `i64::MIN`/`i64::MAX`
//! and magnitudes around `BIG_INT = 2^52`), real-only runs, mixed int/real
//! runs across the 1024-row vector batch boundaries, overflow followed by a
//! later REAL (must not error), integer-only overflow (must error exactly like
//! the oracle), fully numeric / prefix numeric / non-numeric TEXT, BLOBs,
//! NULL-only and empty tables, and Inf/-Inf producing NULL.  Every query is
//! run through both CLIs with `RUSTY_VECTOR` unset (default) and set to `off`;
//! exact stdout bytes, stderr bytes and exit status are compared.  Each test
//! owns a fresh database under `/tmp/opencode` and removes it on drop.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const TEMP_ROOT: &str = "/tmp/opencode";

/// `None` means `RUSTY_VECTOR` is absent (the default); `Some("off")` forces
/// the scalar path.
const VECTOR_MODES: [(&str, Option<&str>); 2] = [("default", None), ("off", Some("off"))];

const SEED: &str = "
CREATE TABLE ints(v INTEGER);
INSERT INTO ints VALUES
    (-9223372036854775808),
    (9223372036854775807),
    (4503599627370496),
    (4503599627370495),
    (4503599627370497),
    (-4503599627370496),
    (-4503599627370495),
    (-4503599627370497),
    (9007199254740992),
    (9007199254740993),
    (-9007199254740992),
    (-9007199254740993),
    (0), (1), (-1), (123456789), (-987654321),
    (4503599627370496), (-4503599627370496);

CREATE TABLE bigints(v INTEGER);
INSERT INTO bigints VALUES
    (4503599627370496), (4503599627370496),
    (-4503599627370496), (4503599627370497),
    (-4503599627370497), (9007199254740993),
    (-9007199254740993), (1), (-1);

CREATE TABLE overflow_later_real(v);
INSERT INTO overflow_later_real VALUES
    (9223372036854775807), (1), (0.5), (2), (-1);

CREATE TABLE overflow_later_real_batch(v);
INSERT INTO overflow_later_real_batch VALUES (9223372036854775807);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1023)
INSERT INTO overflow_later_real_batch SELECT 1 FROM seq;
INSERT INTO overflow_later_real_batch VALUES (0.5), (2), (-1.25);

CREATE TABLE overflow_at_boundary(v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1023)
INSERT INTO overflow_at_boundary SELECT 1 FROM seq;
INSERT INTO overflow_at_boundary VALUES (9223372036854774784);
INSERT INTO overflow_at_boundary VALUES (1), (0.5);

CREATE TABLE int_overflow(v INTEGER);
INSERT INTO int_overflow VALUES (9223372036854775807), (1);

CREATE TABLE int_overflow_batch(v INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1024)
INSERT INTO int_overflow_batch SELECT 1 FROM seq;
INSERT INTO int_overflow_batch VALUES (9223372036854775807);

CREATE TABLE reals(v REAL);
INSERT INTO reals VALUES
    (0.1), (0.2), (0.3), (-0.5), (1.25), (-2.75),
    (1e-300), (-1e-300), (1e300), (-1e300),
    (1.0), (-1.0), (2.5), (-3.5), (0.0);

CREATE TABLE reals_many(v REAL);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 2049)
INSERT INTO reals_many SELECT (i - 1025) * 0.125 FROM seq;

CREATE TABLE mix_1024(v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1024)
INSERT INTO mix_1024
SELECT CASE WHEN i <= 512 THEN i - 256 ELSE (i - 512) * 0.5 END FROM seq;

CREATE TABLE mix_1025(v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1025)
INSERT INTO mix_1025
SELECT CASE WHEN i <= 1024 THEN i - 512 ELSE 0.25 END FROM seq;

CREATE TABLE mix_2048(v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 2048)
INSERT INTO mix_2048
SELECT CASE
    WHEN i <= 1024 THEN (i - 512) * 2
    ELSE ((i - 1024) - 512) * 0.25
END FROM seq;

CREATE TABLE mix_alt2048(v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 2048)
INSERT INTO mix_alt2048
SELECT CASE WHEN i % 2 = 1 THEN i ELSE i * 0.5 END FROM seq;

CREATE TABLE mix_big_1025(v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1025)
INSERT INTO mix_big_1025
SELECT CASE WHEN i <= 1024 THEN 4503599627370496 ELSE 1.5 END FROM seq;

CREATE TABLE text_full(v TEXT);
INSERT INTO text_full VALUES
    ('1'), ('-2'), ('0'), ('+3'), ('1.5'), ('-0.25'), ('1e3'), ('2.5e-2'),
    (' 5 '), ('00042'), ('9223372036854775807'),
    ('-9223372036854775808'), ('4503599627370497');

CREATE TABLE text_prefix(v TEXT);
INSERT INTO text_prefix VALUES
    ('123abc'), ('12.5xyz'), ('-3e2tail'), ('  7xyz'), ('+4.5pi'),
    ('.5x'), ('0x10'), ('--1'), ('123 456');

CREATE TABLE text_nonnum(v TEXT);
INSERT INTO text_nonnum VALUES
    ('abc'), (''), ('   '), ('NaN'), ('0x'), ('.');

CREATE TABLE texts(v TEXT);
INSERT INTO texts VALUES
    ('1'), ('-2'), ('1.5'), ('1e3'), (' 5 '), ('00042'),
    ('123abc'), ('12.5xyz'), ('-3e2tail'), ('  7xyz'), ('+4.5pi'),
    ('abc'), (''), ('   '), ('NaN'), ('0x10'),
    (NULL), ('9223372036854775808');

CREATE TABLE blobs(v BLOB);
INSERT INTO blobs VALUES
    (x'31'), (x'31322e35'), (x'313233616263'), (x'2d332e35'),
    (x'00'), (x''), (x'fffe'), (zeroblob(3)), (x'34352e367879'), (NULL);

CREATE TABLE blobs_inf(v BLOB);
INSERT INTO blobs_inf VALUES (x'696e66'), (x'2d696e66');

CREATE TABLE nulls(v);
INSERT INTO nulls VALUES (NULL), (NULL), (NULL);

CREATE TABLE empty(v);

CREATE TABLE infs(v REAL);
INSERT INTO infs VALUES (1e999), (-1e999);

CREATE TABLE inf_pair(v REAL);
INSERT INTO inf_pair VALUES (1e999), (-1e999), (1.0);

CREATE TABLE inf_pos(v REAL);
INSERT INTO inf_pos VALUES (1e999);

CREATE TABLE inf_neg(v REAL);
INSERT INTO inf_neg VALUES (-1e999);

CREATE TABLE inf_text(v TEXT);
INSERT INTO inf_text VALUES ('inf'), ('-inf');

CREATE TABLE grouped(g INTEGER, v);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 2048)
INSERT INTO grouped(g, v)
SELECT i % 5,
       CASE
           WHEN i % 13 = 0 THEN NULL
           WHEN i <= 1024 THEN i - 512
           ELSE (i - 1536) * 0.25
       END
FROM seq;

CREATE TABLE grouped_text(g TEXT, v TEXT);
INSERT INTO grouped_text VALUES
    ('a', '1'), ('a', '2.5'), ('a', '3abc'), ('a', NULL),
    ('b', '-4'), ('b', '10'), ('b', 'abc'),
    ('c', '1e2'), ('c', '2.5e1'), ('c', 'x'), ('c', '  8 ');

CREATE TABLE grouped_overflow(g INTEGER, v);
INSERT INTO grouped_overflow VALUES
    (1, 9223372036854775807), (1, 1), (2, 5), (2, 2.5);
";

const SUCCESS_QUERIES: &[&str] = &[
    // All-integer tables, including i64::MIN/MAX and magnitudes around 2^52.
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM bigints;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM ints;",
    // All-real tables, including values crossing the 1024-row batch boundary.
    "SELECT count(*), sum(v), avg(v), total(v) FROM reals;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM reals_many;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM reals;",
    // Mixed int/real runs at 1024, 1025 and 2048 rows.
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_1024;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_1025;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_2048;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_alt2048;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_big_1025;",
    // Integer overflow followed by a later REAL must not error.
    "SELECT count(*), sum(v), avg(v), total(v) FROM overflow_later_real;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM overflow_later_real_batch;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM overflow_at_boundary;",
    "SELECT count(*), sum(v), avg(v), total(v), typeof(sum(v)) FROM overflow_later_real;",
    "SELECT count(*), sum(v), avg(v), total(v), typeof(sum(v)) FROM overflow_later_real_batch;",
    "SELECT count(*), sum(v), avg(v), total(v), typeof(sum(v)) FROM overflow_at_boundary;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM overflow_later_real WHERE v > 0;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM overflow_at_boundary WHERE v > 0;",
    "SELECT sum(v), avg(v), total(v), typeof(sum(v)) FROM overflow_later_real WHERE v IN (9223372036854775807, 0.5);",
    // avg/total over integer-only overflow do not error; only sum errors.
    "SELECT count(*), avg(v), total(v), typeof(avg(v)), typeof(total(v)) FROM int_overflow;",
    "SELECT count(*), avg(v), total(v), typeof(avg(v)), typeof(total(v)) FROM int_overflow_batch;",
    // Text: fully numeric, prefix numeric, non-numeric, and mixed.
    "SELECT count(*), sum(v), avg(v), total(v) FROM text_full;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM text_prefix;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM text_nonnum;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM texts;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM text_full;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM text_prefix;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM text_nonnum;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM blobs;",
    // BLOBs (numeric prefix, NULs, empty, invalid UTF-8, NULL).
    "SELECT count(*), sum(v), avg(v), total(v) FROM blobs;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM blobs_inf;",
    // NULL-only and empty tables.
    "SELECT count(*), sum(v), avg(v), total(v) FROM nulls;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM empty;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM nulls;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM empty;",
    // Inf/-Inf produce NULL results (real and text forms).
    "SELECT count(*), sum(v), avg(v), total(v) FROM infs;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM inf_pair;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM inf_pos;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM inf_neg;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM inf_text;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM infs;",
    "SELECT count(*), sum(v), typeof(sum(v)), avg(v), typeof(avg(v)), total(v), typeof(total(v)) FROM inf_text;",
    // Filtered aggregates: BETWEEN, LIKE/GLOB and integer ranges.
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v BETWEEN -4503599627370497 AND 4503599627370497;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v >= 0 AND v < 4503599627370497;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v < 0 AND v > -4503599627370497;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v IN (-4503599627370497, 4503599627370497, 0);",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v BETWEEN 1 AND 1000;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_2048 WHERE v BETWEEN 0 AND 50;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_2048 WHERE v >= 0;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM mix_1025 WHERE v BETWEEN -500 AND 600;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM reals WHERE v BETWEEN -1.0 AND 1.0;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM texts WHERE v LIKE '1%';",
    "SELECT count(*), sum(v), avg(v), total(v) FROM texts WHERE v LIKE '%abc' OR v LIKE '%-%';",
    "SELECT count(*), sum(v), avg(v), total(v) FROM text_full WHERE v LIKE '%-%';",
    "SELECT count(*), sum(v), avg(v), total(v) FROM texts WHERE v GLOB '*[0-9]*';",
    "SELECT count(*), sum(v), avg(v), total(v) FROM blobs WHERE length(v) > 0;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE 0;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM empty WHERE v > 0;",
    // GROUP BY variants, including groups spanning batch boundaries.
    "SELECT g, count(*), count(v), sum(v), avg(v), total(v) FROM grouped GROUP BY g ORDER BY g;",
    "SELECT g, count(*), sum(v), avg(v), total(v) FROM grouped WHERE v BETWEEN -10 AND 10 GROUP BY g ORDER BY g;",
    "SELECT g, count(*), sum(v), avg(v), total(v) FROM grouped WHERE g IN (1, 3) GROUP BY g ORDER BY g;",
    "SELECT g, sum(v), avg(v), total(v) FROM grouped WHERE v > 0 GROUP BY g HAVING sum(v) > 100 ORDER BY g;",
    "SELECT typeof(v) AS kind, count(*), sum(v), avg(v), total(v) FROM grouped GROUP BY typeof(v) ORDER BY kind;",
    "SELECT g % 2 AS parity, count(*), sum(v), avg(v), total(v) FROM grouped GROUP BY g % 2 ORDER BY parity;",
    "SELECT g, count(*), sum(v), avg(v), total(v) FROM grouped_text GROUP BY g ORDER BY g;",
    "SELECT g, sum(v), avg(v), total(v) FROM grouped_overflow WHERE g = 2 GROUP BY g ORDER BY g;",
];

const ERROR_QUERIES: &[&str] = &[
    // Integer-only overflow must error like the oracle's `integer overflow`.
    "SELECT count(*), sum(v), avg(v), total(v) FROM int_overflow;",
    "SELECT sum(v) FROM int_overflow;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM int_overflow_batch;",
    "SELECT sum(v) FROM int_overflow_batch;",
    "SELECT g, sum(v) FROM grouped_overflow GROUP BY g ORDER BY g;",
    "SELECT sum(v) FROM grouped_overflow WHERE g = 1;",
    "SELECT sum(v) FROM (SELECT 9223372036854775807 AS v UNION ALL SELECT 1);",
    "SELECT sum(v) FROM overflow_later_real WHERE v <> 0.5;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v >= 0;",
    "SELECT count(*), sum(v), avg(v), total(v) FROM ints WHERE v < 0;",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Outcome {
    fn from_output(output: Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

fn oracle_available() -> bool {
    Path::new(SQLITE3).is_file()
}

fn configure_vector(command: &mut Command, vector: Option<&str>) {
    match vector {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
}

/// Runs `program db SQL` with SQL as an argv argument, capturing exact bytes.
fn run_cli(program: &str, db: &Path, sql: &str, vector: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_vector(&mut command, vector);
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

/// Runs `program db` with `script` on stdin.
fn run_script(program: &str, db: &Path, script: &str) -> Outcome {
    let mut command = Command::new(program);
    command
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start {program}: {error}"));
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(script.as_bytes())
        .unwrap_or_else(|error| panic!("failed to write SQL to {program}: {error}"));
    let output = child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}"));
    Outcome::from_output(output)
}

fn describe(outcome: &Outcome) -> String {
    format!(
        "exit={:?} stdout={:?} stderr={:?}",
        outcome.code,
        String::from_utf8_lossy(&outcome.stdout),
        String::from_utf8_lossy(&outcome.stderr)
    )
}

fn mismatch(context: &str, expected: &Outcome, actual: &Outcome) -> String {
    format!(
        "{context}\n  oracle: {}\n  ours:   {}\n  oracle stdout bytes: {:?}\n  ours stdout bytes:   {:?}\n  oracle stderr bytes: {:?}\n  ours stderr bytes:   {:?}",
        describe(expected),
        describe(actual),
        expected.stdout,
        actual.stdout,
        expected.stderr,
        actual.stderr
    )
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-sum-fold-edge-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir under /tmp/opencode");
        let db = dir.join("parity.db");
        let outcome = run_script(SQLITE3, &db, SEED);
        assert_eq!(
            outcome.code,
            Some(0),
            "failed to seed fixture `{name}` with the reference sqlite3: {}",
            describe(&outcome)
        );
        assert!(
            outcome.stderr.is_empty(),
            "reference sqlite3 wrote to stderr while seeding `{name}`: {:?}",
            outcome.stderr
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

fn assert_success_queries(db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if expected.code != Some(0) || !expected.stderr.is_empty() {
            failures.push(format!(
                "query: {sql}\n  oracle was expected to succeed but did not: {}",
                describe(&expected)
            ));
            continue;
        }
        for (mode, vector) in VECTOR_MODES {
            let actual = run_cli(OURS, db, sql, vector);
            if actual != expected {
                failures.push(mismatch(
                    &format!("query: {sql}\n  RUSTY_VECTOR={mode}"),
                    &expected,
                    &actual,
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "sum fold edge parity failures ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn assert_error_queries(db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if expected.code == Some(0) {
            failures.push(format!(
                "query: {sql}\n  oracle was expected to fail but succeeded: {}",
                describe(&expected)
            ));
            continue;
        }
        if !String::from_utf8_lossy(&expected.stderr).contains("overflow") {
            failures.push(format!(
                "query: {sql}\n  oracle failed without an overflow message: {}",
                describe(&expected)
            ));
            continue;
        }
        for (mode, vector) in VECTOR_MODES {
            let actual = run_cli(OURS, db, sql, vector);
            if actual != expected {
                failures.push(mismatch(
                    &format!("query: {sql}\n  RUSTY_VECTOR={mode}"),
                    &expected,
                    &actual,
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "sum fold overflow parity failures ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn sum_fold_edge_parity_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("all");
    let db = fixture.db();
    assert_success_queries(db, SUCCESS_QUERIES);
    assert_error_queries(db, ERROR_QUERIES);
}
