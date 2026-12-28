//! Differential tests for REAL number formatting against the pinned reference
//! SQLite 3.55.0 shell at `no rust/sqlite3`.
//!
//! The tests compare exact stdout bytes, stderr bytes and exit status for
//! expression results, stored REAL values, aggregates and CLI output modes.
//! Temporary databases live under `/tmp/opencode` and are removed on drop.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, resolved from the crate root.
const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");

/// Scratch root requested for temporary databases.
const TEMP_ROOT: &str = "/tmp/opencode";

/// Raw result of one shell invocation.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Outcome {
    fn from_output(output: std::process::Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

fn reference_available() -> bool {
    Path::new(REFERENCE_SHELL).exists()
}

/// Temporary directory under `/tmp/opencode`, cleaned up automatically.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let path = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-real-formatting-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create temp dir under /tmp/opencode");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Runs `program db` with `script` on stdin.
fn run_stdin(program: &str, db: &Path, script: &str) -> Outcome {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start {program}: {error}"));
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(script.as_bytes())
        .unwrap_or_else(|error| panic!("failed to write stdin to {program}: {error}"));
    Outcome::from_output(
        child
            .wait_with_output()
            .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}")),
    )
}

/// Runs `program db args...` with stdin closed.
fn run_argv(program: &str, db: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .arg(db)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

/// Asserts exact exit status, stdout bytes and stderr bytes.
fn assert_outcome_matches(label: &str, sql: &str, ours: &Outcome, reference: &Outcome) {
    if ours == reference {
        return;
    }
    panic!(
        "{label}: output differs from reference sqlite3\n\
         --- SQL/script ---\n{sql}\n\
         --- exit status ---\nours (actual): {:?}\nreference (expected): {:?}\n\
         --- stdout: ours (actual), {} bytes ---\n{}\n\
         --- stdout: reference (expected), {} bytes ---\n{}\n\
         --- stderr: ours (actual), {} bytes ---\n{}\n\
         --- stderr: reference (expected), {} bytes ---\n{}",
        ours.code,
        reference.code,
        ours.stdout.len(),
        String::from_utf8_lossy(&ours.stdout),
        reference.stdout.len(),
        String::from_utf8_lossy(&reference.stdout),
        ours.stderr.len(),
        String::from_utf8_lossy(&ours.stderr),
        reference.stderr.len(),
        String::from_utf8_lossy(&reference.stderr),
    );
}

/// Runs `script` against both databases and asserts byte-identical outcomes.
fn assert_script_parity(
    label: &str,
    ours_db: &Path,
    reference_db: &Path,
    script: &str,
) -> Outcome {
    let ours = run_stdin(cli(), ours_db, script);
    let reference = run_stdin(REFERENCE_SHELL, reference_db, script);
    assert_outcome_matches(label, script, &ours, &reference);
    ours
}

/// Creates twin databases from the same fixture script.
fn setup_pair(tmp: &TempDir, setup: &str) -> (PathBuf, PathBuf) {
    let ours_db = tmp.path().join("ours.db");
    let reference_db = tmp.path().join("reference.db");
    let ours = run_stdin(cli(), &ours_db, setup);
    let reference = run_stdin(REFERENCE_SHELL, &reference_db, setup);
    assert_outcome_matches("fixture setup", setup, &ours, &reference);
    assert_eq!(
        ours.code,
        Some(0),
        "fixture setup failed: {}",
        String::from_utf8_lossy(&ours.stderr)
    );
    (ours_db, reference_db)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

const EXPRESSION_SCRIPT: &str = r#"
.mode list
.headers off
SELECT 'repeat -5.0/15.0', -5.0/15.0, typeof(-5.0/15.0), quote(-5.0/15.0);
SELECT 'repeat 1.0/9.0', 1.0/9.0, typeof(1.0/9.0), quote(1.0/9.0);
SELECT 'repeat 2.0/3.0', 2.0/3.0, typeof(2.0/3.0), quote(2.0/3.0);
SELECT 'repeat 1.0/7.0', 1.0/7.0, typeof(1.0/7.0), quote(1.0/7.0);
SELECT 'repeat more', -2.0/3.0, 10.0/3.0, 100.0/7.0, 1.0/6.0, 1.0/11.0, 1.0/13.0, 1.0/17.0, 1.0/19.0, 1.0/97.0, 355.0/113.0;
SELECT 'pow10', 1e-323, 1e-322, 1e-320, 1e-310, 1e-308, 1e-100, 1e-10, 1e-5, 1e-4, 1e-3, 1e-2, 1e-1, 1e0, 1e1, 1e15, 1e16, 1e17, 1e18, 1e100, 1e308;
SELECT 'pow10neg', -1e-323, -1e-320, -1e-308, -1e-100, -1e-5, -1e-4, -1e-3, -1e-2, -1e-1, -1.0, -1e15, -1e16, -1e17, -1e18, -1e308;
SELECT 'adjacent', 9.999999999999999e15, 9.9999999999999995e15, 1.0000000000000002e16, 9999999999999998.0, 9999999999999999.0, 10000000000000000.0, 10000000000000001.0, 10000000000000002.0, 0.00009999999999999999, 0.0001, 0.00010000000000000002, 9.999999999999999e-5, 1.0000000000000002e-4;
SELECT 'subnormal', 5e-324, 4.9406564584124654e-324, 1e-323, 1.5e-323, 2.225073858507201e-308, 2.2250738585072014e-308, -5e-324, -2.2250738585072014e-308;
SELECT 'extremes', 1.7976931348623157e308, -1.7976931348623157e308, 1e308, -1e308, 1e-308, -1e-308, 1e100, -1e100, 1e-100, -1e-100;
SELECT 'overflow', 1e308*10, -1e308*10, 1e999, -1e999, 1e999*1.0, -1e999*1.0;
SELECT 'integer-reals', 2.0, -2.0, 0.0, -0.0, 2.0/1.0, -0.0+0.0, typeof(2.0), quote(2.0);
SELECT 'non-finite-null', 0.0/0.0, 1.0/0.0, -1.0/0.0, 1e999-1e999, 1e999+(-1e999), CAST('NaN' AS REAL), typeof(0.0/0.0), quote(0.0/0.0), NULL;
SELECT 'cast-text', CAST(-5.0/15.0 AS TEXT), CAST(1.0/9.0 AS TEXT), CAST(2.0/3.0 AS TEXT), CAST(1.0/7.0 AS TEXT), CAST(1e16 AS TEXT), CAST(1e17 AS TEXT), CAST(5e-324 AS TEXT), CAST(1e999 AS TEXT), CAST(-1e999 AS TEXT), CAST(-0.0 AS TEXT), CAST(2.0 AS TEXT), CAST(0.0/0.0 AS TEXT);
"#;

#[test]
fn expression_real_formatting_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let tmp = TempDir::new("expressions");
    let ours_db = tmp.path().join("ours.db");
    let reference_db = tmp.path().join("reference.db");
    let outcome = assert_script_parity(
        "expression formatting",
        &ours_db,
        &reference_db,
        EXPRESSION_SCRIPT,
    );
    assert_eq!(outcome.code, Some(0));
    assert!(
        contains_bytes(&outcome.stdout, b"-0.33333333333333332"),
        "expected repeating-decimal output missing; stdout: {}",
        String::from_utf8_lossy(&outcome.stdout)
    );
    assert!(
        contains_bytes(&outcome.stdout, b"4.9406564584124654e-324"),
        "expected subnormal output missing; stdout: {}",
        String::from_utf8_lossy(&outcome.stdout)
    );
    assert!(
        contains_bytes(&outcome.stdout, b"1.7976931348623157e+308"),
        "expected f64::MAX output missing; stdout: {}",
        String::from_utf8_lossy(&outcome.stdout)
    );
}

const STORAGE_SETUP: &str = r#"
CREATE TABLE readings(
  id INTEGER PRIMARY KEY,
  r REAL,
  n NUMERIC,
  i INTEGER,
  raw
);
INSERT INTO readings(id, r, n, i, raw) VALUES
  (1, -5.0/15.0, 1.0/9.0, 1, 1),
  (2, 1.0/9.0, 2.0/3.0, 2, 1.0),
  (3, 2.0/3.0, 1.0/7.0, 3, '1'),
  (4, 1.0/7.0, 1e-5, 4, '1.0'),
  (5, 1e16, 1e17, 5, 'x'),
  (6, 1e-5, 1e-4, 6, x'0102'),
  (7, 5e-324, 2.2250738585072014e-308, 7, NULL),
  (8, -5e-324, 1.7976931348623157e308, 8, -0.0),
  (9, 1e308*10, -1e308*10, 9, 0.0),
  (10, -0.0, 2.0, 10, 1e999),
  (11, 2.0, 0.0/0.0, 11, -1e999),
  (12, 0.0/0.0, CAST('NaN' AS REAL), 12, 'NaN'),
  (13, '3.5', '4.25', 13, '2.0'),
  (14, 'text', 'other', 14, ' 1 ');
CREATE TABLE mixed(k);
INSERT INTO mixed VALUES
  (1), (1.0), ('1'), ('1.0'), (2), (2.0), ('2'),
  (0), (0.0), (-0.0), ('0'), (NULL), (1e999), ('Inf'), (-1e999), (5e-324), ('5e-324'),
  (1.0/9.0), (1.0/9.0), ('0.1111111111111111');
"#;

#[test]
fn stored_real_formatting_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let tmp = TempDir::new("storage");
    let (ours_db, reference_db) = setup_pair(&tmp, STORAGE_SETUP);

    let queries = [
        "SELECT id, typeof(r), quote(r), r FROM readings ORDER BY id;",
        "SELECT id, typeof(n), quote(n), n FROM readings ORDER BY id;",
        "SELECT id, typeof(raw), quote(raw), raw FROM readings ORDER BY id;",
        "SELECT typeof(r), count(*), min(r), max(r) FROM readings GROUP BY typeof(r) ORDER BY typeof(r);",
        "SELECT id, r FROM readings WHERE typeof(r) = 'real' ORDER BY r, id;",
        "SELECT typeof(k), quote(k), count(*), min(k), max(k) FROM mixed GROUP BY k ORDER BY k, typeof(k);",
        "SELECT k, typeof(k), quote(k) FROM mixed ORDER BY k, rowid;",
    ];
    for query in queries {
        let outcome = assert_script_parity(
            &format!("storage: {query}"),
            &ours_db,
            &reference_db,
            query,
        );
        assert_eq!(outcome.code, Some(0));
    }
}

const AGGREGATE_SETUP: &str = r#"
CREATE TABLE samples(grp TEXT, v REAL);
INSERT INTO samples VALUES
  ('a', -5.0/15.0), ('a', 1.0/9.0), ('a', 2.0/3.0),
  ('b', 1.0/7.0), ('b', 1e-5), ('b', 1e16),
  ('c', 0.1), ('c', 0.2), ('c', 0.3),
  ('d', 5e-324), ('d', 2.2250738585072014e-308),
  ('f', 2.0), ('f', 2.0), ('f', 3.0),
  ('g', NULL), ('g', 1.0/3.0);
CREATE TABLE mixed_agg(k);
INSERT INTO mixed_agg VALUES
  (1), (1.0), ('1'), ('1.0'), (2), (2.0), ('2'),
  (0), (0.0), (-0.0), ('0'), (NULL), (5e-324), ('5e-324');
"#;

#[test]
fn aggregate_real_formatting_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let tmp = TempDir::new("aggregates");
    let (ours_db, reference_db) = setup_pair(&tmp, AGGREGATE_SETUP);

    let queries = [
        "SELECT count(*), count(v), avg(v), sum(v), total(v), min(v), max(v) FROM samples;",
        "SELECT count(v), avg(v), sum(v), total(v), min(v), max(v) FROM samples WHERE grp IN ('a','b','c','d','f','g');",
        "SELECT avg(v), sum(v), total(v) FROM samples WHERE v > 0 AND v < 1e10;",
        "SELECT avg(v), sum(v), total(v) FROM samples WHERE grp = 'a';",
        "SELECT grp, count(v), avg(v), sum(v), total(v), min(v), max(v) FROM samples GROUP BY grp ORDER BY grp;",
        "SELECT v, typeof(v), count(*), avg(v), sum(v), total(v) FROM samples GROUP BY v ORDER BY v;",
        "SELECT typeof(k), quote(k), count(*), avg(k), sum(k), total(k) FROM mixed_agg GROUP BY k ORDER BY k, typeof(k);",
    ];
    for query in queries {
        let outcome = assert_script_parity(
            &format!("aggregate: {query}"),
            &ours_db,
            &reference_db,
            query,
        );
        assert_eq!(outcome.code, Some(0));
    }
}

const INFINITY_AGGREGATE_SETUP: &str = r#"
CREATE TABLE infs(grp TEXT, v REAL);
INSERT INTO infs VALUES
  ('finite', 1.0), ('finite', 2.0), ('finite', 3.0),
  ('pos', 1e999), ('pos', 1.0),
  ('neg', -1e999), ('neg', 1.0),
  ('mixed', 1e999), ('mixed', 1.0), ('mixed', -1e999);
"#;

#[test]
fn non_finite_expression_and_aggregate_formatting_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let tmp = TempDir::new("non-finite");
    let (ours_db, reference_db) = setup_pair(&tmp, INFINITY_AGGREGATE_SETUP);

    let queries = [
        // Expressions producing NaN become NULL in SQLite.
        "SELECT 0.0/0.0, 1.0/0.0, -1.0/0.0, 1e999-1e999, 1e999+(-1e999), typeof(1e999-1e999), NULL;",
        // Aggregates over positive/negative infinities.
        "SELECT grp, count(v), avg(v), sum(v), total(v), min(v), max(v) FROM infs GROUP BY grp ORDER BY grp;",
        // Inf plus -Inf produces NaN in the accumulator; SQLite reports NULL.
        "SELECT avg(v), sum(v), total(v) FROM infs WHERE grp = 'mixed';",
        "SELECT sum(v), avg(v), total(v) FROM (SELECT 1e999 AS v UNION ALL SELECT -1e999);",
    ];
    for query in queries {
        let outcome = assert_script_parity(
            &format!("non-finite: {query}"),
            &ours_db,
            &reference_db,
            query,
        );
        assert_eq!(outcome.code, Some(0));
    }
}

const CLI_FIXTURE: &str = r#"
CREATE TABLE rows(id INTEGER, label TEXT, value REAL, note);
INSERT INTO rows VALUES
  (1, 'repeat', -5.0/15.0, NULL),
  (2, 'ninth', 1.0/9.0, 'plain'),
  (3, 'two_thirds', 2.0/3.0, 'comma,quote''s'),
  (4, 'seventh', 1.0/7.0, ''),
  (5, 'tiny', 5e-324, NULL),
  (6, 'large', 1e17, NULL),
  (7, 'pow10', 1e16, NULL),
  (8, 'negzero', -0.0, NULL),
  (9, 'intreal', 2.0, NULL),
  (10, 'inf', 1e999, NULL),
  (11, 'neg_inf', -1e999, NULL),
  (12, 'null', NULL, NULL);
"#;

#[test]
fn cli_output_modes_match_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let tmp = TempDir::new("cli-modes");
    let (ours_db, reference_db) = setup_pair(&tmp, CLI_FIXTURE);

    for mode in ["list", "csv", "json", "quote", "column"] {
        let script = format!(
            ".mode {mode}\n\
             .headers off\n\
             .nullvalue NULL\n\
             SELECT id, label, value, note FROM rows ORDER BY id;\n\
             .headers on\n\
             SELECT id, label, value, note FROM rows ORDER BY id;\n\
             .nullvalue <nil>\n\
             SELECT id, value FROM rows WHERE value IS NULL OR id IN (1,5,10,11) ORDER BY id;\n"
        );
        let outcome = assert_script_parity(
            &format!("cli mode {mode}"),
            &ours_db,
            &reference_db,
            &script,
        );
        assert_eq!(outcome.code, Some(0));
        assert!(
            contains_bytes(&outcome.stdout, b"-0.33333333333333332"),
            "mode {mode}: expected formatted real; stdout: {}",
            String::from_utf8_lossy(&outcome.stdout)
        );
    }
}

#[test]
fn cli_sql_argument_real_formatting_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let tmp = TempDir::new("cli-argv");
    let (ours_db, reference_db) = setup_pair(&tmp, CLI_FIXTURE);

    let queries = [
        "SELECT -5.0/15.0, 1.0/9.0, 2.0/3.0, 1.0/7.0;",
        "SELECT id, value FROM rows ORDER BY id;",
        "SELECT value, typeof(value) FROM rows WHERE id IN (1,5,6,7,8,9,10,11,12) ORDER BY id;",
    ];
    for query in queries {
        let ours = run_argv(cli(), &ours_db, &[query]);
        let reference = run_argv(REFERENCE_SHELL, &reference_db, &[query]);
        assert_outcome_matches(&format!("argv query: {query}"), query, &ours, &reference);
    }
}
