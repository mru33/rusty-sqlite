//! Differential parity for the compiled scalar WHERE predicate path added in
//! commit 3d169e3.
//!
//! Every case runs through both CLIs and compares the exact stdout bytes and
//! exit status against the reference SQLite CLI in `no rust/sqlite3` (3.55.0).
//! The fixture is created by the reference CLI and contains mixed
//! string/numeric/blob/NULL values, collated text, rowid aliases, duplicate
//! join keys, NULL and NaN values, and an empty table.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

const FIXTURE: &str = "\
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    s TEXT,
    nc TEXT COLLATE NOCASE,
    nr TEXT COLLATE RTRIM,
    b BLOB,
    mix NUMERIC
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 50)
INSERT INTO t(id, n, r, s, nc, nr, b, mix)
SELECT
    i,
    CASE WHEN i % 10 = 0 THEN NULL ELSE (i % 13) - 6 END,
    CASE WHEN i % 10 = 0 THEN NULL ELSE (i % 9) * 0.5 - 2.0 END,
    CASE i % 5
        WHEN 0 THEN 'Alpha'
        WHEN 1 THEN 'alpha'
        WHEN 2 THEN 'beta '
        WHEN 3 THEN 'Beta'
        ELSE NULL
    END,
    CASE i % 4
        WHEN 0 THEN 'NoCase'
        WHEN 1 THEN 'nocase'
        WHEN 2 THEN 'NOCASE'
        ELSE NULL
    END,
    CASE i % 3
        WHEN 0 THEN 'trim '
        WHEN 1 THEN 'trim'
        ELSE 'trim  '
    END,
    CASE i % 4
        WHEN 0 THEN x'0001'
        WHEN 1 THEN x'01'
        WHEN 2 THEN x''
        ELSE NULL
    END,
    CASE i % 6
        WHEN 0 THEN i
        WHEN 1 THEN CAST(i AS TEXT)
        WHEN 2 THEN CAST(i AS TEXT) || '.5'
        WHEN 3 THEN 'abc'
        WHEN 4 THEN NULL
        ELSE i * 1.25
    END
FROM seq;
INSERT INTO t(id, n, r, s, nc, nr, b, mix) VALUES
    (100, 0, 0.0, '', '', '', x'', '0'),
    (101, -1, -0.0, 'NaN', 'nan', 'nan', x'ff', 'NaN'),
    (102, 2147483647, 1e20, '999', '999', 'x', x'00ff', 999),
    (103, -2147483648, -1e20, '1e3', '1E3', '  ', x'10', '1e3'),
    (104, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
    (105, 42, 42.0, '42', '42', '42 ', x'3432', '42'),
    (106, 7, CAST('NaN' AS REAL), '7', '7', '7', x'00', '7');
CREATE TABLE empty(id INTEGER PRIMARY KEY, n INTEGER, s TEXT, b BLOB);
CREATE TABLE allnull(id INTEGER PRIMARY KEY, n INTEGER, s TEXT, b BLOB);
INSERT INTO allnull VALUES (1, NULL, NULL, NULL), (2, NULL, NULL, NULL);
CREATE TABLE j1(id INTEGER PRIMARY KEY, k INTEGER, s TEXT COLLATE NOCASE, v TEXT);
INSERT INTO j1 VALUES
    (1, 1, 'Alpha', 'a1'),
    (2, 2, 'alpha', 'a2'),
    (3, 3, 'beta', 'a3'),
    (4, NULL, 'gamma', 'a4'),
    (5, 5, 'delta', 'a5'),
    (6, 2, 'Beta', 'a6'),
    (7, 8, 'epsilon', 'a7'),
    (8, 1, 'ALPHA', 'a8'),
    (9, 4, 'zeta', 'a9'),
    (10, 0, 'eta', 'a10'),
    (11, 2, 'beta ', 'a11'),
    (12, NULL, NULL, 'a12');
CREATE TABLE j2(id INTEGER PRIMARY KEY, k INTEGER, s TEXT COLLATE NOCASE, v TEXT);
INSERT INTO j2 VALUES
    (1, 1, 'Alpha', 'b1'),
    (2, 2, 'ALPHA', 'b2'),
    (3, 4, 'zeta', 'b3'),
    (4, NULL, 'gamma', 'b4'),
    (5, 2, 'beta', 'b5'),
    (6, 6, 'theta', 'b6'),
    (7, 1, 'alpha ', 'b7'),
    (8, 3, 'BETA', 'b8'),
    (9, 0, 'ETA', 'b9'),
    (10, 7, 'iota', 'b10'),
    (11, NULL, 'gamma', 'b11'),
    (12, 2, 'Alpha', 'b12');
CREATE TABLE u1(k INTEGER, s TEXT COLLATE NOCASE, a INTEGER);
INSERT INTO u1 VALUES
    (1, 'Alpha', 10),
    (2, 'beta', 20),
    (2, 'BETA', 21),
    (3, 'gamma', 30),
    (NULL, 'nil', 40),
    (4, 'delta', 41);
CREATE TABLE u2(k INTEGER, s TEXT COLLATE NOCASE, b INTEGER);
INSERT INTO u2 VALUES
    (1, 'Alpha', 100),
    (2, 'beta', 200),
    (2, 'BETA', 201),
    (5, 'eps', 500),
    (NULL, 'nil', 600),
    (4, 'delta', 401);
CREATE TABLE rw(id TEXT PRIMARY KEY, v INTEGER, s TEXT);
INSERT INTO rw VALUES
    ('x', 1, 'one'),
    ('y', 2, 'two'),
    ('z', 3, 'three'),
    ('w', NULL, NULL);";

/// Raw result of one CLI invocation.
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

struct TempDb {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn ours_cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

/// Runs `program db sql` from the repository root with stdin closed.
fn run_argv(program: &str, db: &Path, sql: &str) -> Outcome {
    let output = Command::new(program)
        .current_dir(REPO_ROOT)
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

fn fixture(name: &str) -> TempDb {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let dir = Path::new("/tmp/opencode").join(format!(
        "rusty-sqlite-where-fastpath-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("fixture.db");
    let outcome = run_argv(REFERENCE_SHELL, &db, FIXTURE);
    assert_eq!(
        outcome.code,
        Some(0),
        "failed to create fixture: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    assert!(
        outcome.stderr.is_empty(),
        "unexpected stderr while creating fixture: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    TempDb { dir, db }
}

/// Compares exact stdout bytes and exit status for each query.
fn check_queries(suite: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let reference = run_argv(REFERENCE_SHELL, db, query);
        if reference.code != Some(0) {
            failures.push(format!(
                "query: {query}\n  reference oracle failed with {:?}: {}",
                reference.code,
                String::from_utf8_lossy(&reference.stderr)
            ));
            continue;
        }
        let ours = run_argv(ours_cli(), db, query);
        if ours.code != reference.code || ours.stdout != reference.stdout {
            let first_difference = ours
                .stdout
                .iter()
                .zip(&reference.stdout)
                .position(|(a, b)| a != b);
            failures.push(format!(
                "query: {query}\n  exit code: ours {:?}, reference {:?}\n  \
                 stdout bytes: ours {}, reference {}, first difference at {:?}\n  \
                 ours stdout: {:?}\n  reference stdout: {:?}\n  \
                 ours stderr: {:?}\n  reference stderr: {:?}",
                ours.code,
                reference.code,
                ours.stdout.len(),
                reference.stdout.len(),
                first_difference,
                String::from_utf8_lossy(&ours.stdout),
                String::from_utf8_lossy(&reference.stdout),
                String::from_utf8_lossy(&ours.stderr),
                String::from_utf8_lossy(&reference.stderr),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{suite}: differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn comparisons_and_reversed_operands_match_reference() {
    let db = fixture("comparisons");
    check_queries(
        "comparisons",
        &db.db,
        &[
            // Numeric column operators.
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n = 2 ORDER BY id;",
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n != 2 ORDER BY id;",
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n <> 3 ORDER BY id;",
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n < -2 ORDER BY id;",
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n <= 0 ORDER BY id;",
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n > 5 ORDER BY id;",
            "SELECT id, n, quote(r), quote(s) FROM t WHERE n >= 6 ORDER BY id;",
            // Text column operators.
            "SELECT id, quote(s), quote(nc) FROM t WHERE s = 'Alpha' ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s != 'Alpha' ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s <> 'alpha' ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s < 'beta' ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s <= 'beta ' ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s > 'beta' ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s >= 'beta' ORDER BY id;",
            // Blob column operators.
            "SELECT id, quote(b) FROM t WHERE b = x'0001' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b != x'0001' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b <> x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b < x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b <= x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b > x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b >= x'01' ORDER BY id;",
            // NULL operands.
            "SELECT id, quote(s) FROM t WHERE s = NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s != NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s IS NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s IS NOT NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n < NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE NULL = n ORDER BY id;",
            // REAL column comparisons, including -0.0.
            "SELECT id, quote(r) FROM t WHERE r = 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r >= 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE 0.0 = r ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r != 0.0 ORDER BY id;",
            // Reversed operands: literal on the left, column on the right.
            "SELECT id, n FROM t WHERE 2 = n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 != n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 <> n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 < n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 <= n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 > n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 >= n ORDER BY id;",
            "SELECT id, n FROM t WHERE 10000 < n ORDER BY id;",
            "SELECT id, n FROM t WHERE 10000 > n ORDER BY id;",
            "SELECT id, n FROM t WHERE 10000 <= n ORDER BY id;",
            "SELECT id, n FROM t WHERE 10000 >= n ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE 'Alpha' = s ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE 'beta' < s ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE x'01' > b ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE x'01' <= b ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE 0.0 < r ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE NULL = s ORDER BY id;",
        ],
    );
}

#[test]
fn affinity_and_literal_coercion_match_reference() {
    let db = fixture("affinity");
    check_queries(
        "affinity",
        &db.db,
        &[
            // INTEGER column vs text literals: column affinity coerces literal.
            "SELECT id, n FROM t WHERE n = '2' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = '7' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = ' 2 ' ORDER BY id;",
            "SELECT id, n FROM t WHERE n < '10' ORDER BY id;",
            "SELECT id, n FROM t WHERE n >= '7' ORDER BY id;",
            "SELECT id, n FROM t WHERE '2' = n ORDER BY id;",
            "SELECT id, n FROM t WHERE '10' > n ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2.0 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = '2.0' ORDER BY id;",
            // TEXT column vs numeric literals: TEXT affinity applies.
            "SELECT id, quote(s) FROM t WHERE s = 42 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = '42' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE 42 = s ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s < 10 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s >= 100 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 7 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = x'41' ORDER BY id;",
            // NUMERIC affinity column vs numeric and text literals.
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 42 ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = '42' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 42.0 ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 'abc' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix > '2' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix BETWEEN 1 AND '10' ORDER BY id;",
            // BLOB affinity / literal edge cases.
            "SELECT id, quote(b) FROM t WHERE b = x'' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b IS NULL ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b = NULL ORDER BY id;",
            // REAL and INTEGER PRIMARY KEY affinities.
            "SELECT id, quote(r) FROM t WHERE r = 42 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = '1.5' ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r != '1.5' ORDER BY id;",
            "SELECT id, n FROM t WHERE id = '2' ORDER BY id;",
            "SELECT id, n FROM t WHERE id = 2.0 ORDER BY id;",
            "SELECT id, n FROM t WHERE id > '50' ORDER BY id;",
        ],
    );
}

#[test]
fn collations_between_and_conjunctions_match_reference() {
    let db = fixture("collations_between");
    check_queries(
        "collations_between",
        &db.db,
        &[
            // Declared COLLATE NOCASE on the column.
            "SELECT id, quote(nc) FROM t WHERE nc = 'alpha' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc = 'ALPHA' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc = 'Alpha' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE 'alpha' = nc ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc < 'beta' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc > 'beta' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc BETWEEN 'alpha' AND 'beta' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc NOT BETWEEN 'alpha' AND 'beta' ORDER BY id;",
            // Explicit COLLATE overrides in fast and fallback shapes.
            "SELECT id, quote(nc) FROM t WHERE nc = 'alpha' COLLATE BINARY ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc COLLATE BINARY = 'Alpha' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc COLLATE NOCASE = 'ALPHA' ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE nc COLLATE RTRIM = 'nocase' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'alpha' COLLATE NOCASE ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'ALPHA' COLLATE NOCASE ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s COLLATE NOCASE = 'alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s COLLATE BINARY = 'Alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'ALPHA' COLLATE BINARY ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s COLLATE RTRIM = 'beta' ORDER BY id;",
            // Declared COLLATE RTRIM on the column.
            "SELECT id, quote(nr) FROM t WHERE nr = 'trim' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE nr = 'trim ' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE nr = 'trim  ' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE nr COLLATE BINARY = 'trim' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE nr COLLATE BINARY = 'trim ' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE nr < 'trim ' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE 'TRIM' = nr COLLATE NOCASE ORDER BY id;",
            // BETWEEN / NOT BETWEEN across types and NULL boundaries.
            "SELECT id, n FROM t WHERE n BETWEEN -2 AND 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT BETWEEN -2 AND 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 3 AND -2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT BETWEEN 3 AND -2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN '1' AND '4' ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT BETWEEN '1' AND '4' ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 1 AND NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT BETWEEN 1 AND NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN NULL AND 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT BETWEEN NULL AND 3 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r BETWEEN -1.0 AND 1.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r NOT BETWEEN -1.0 AND 1.0 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s BETWEEN 'Alpha' AND 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s NOT BETWEEN 'Alpha' AND 'beta' ORDER BY id;",
            "SELECT id, quote(nr) FROM t WHERE nr BETWEEN 'trim' AND 'trim ' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b BETWEEN x'00' AND x'02' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b NOT BETWEEN x'00' AND x'02' ORDER BY id;",
            "SELECT id, n FROM t WHERE id BETWEEN 2 AND 5 ORDER BY id;",
            // AND combinations and parentheses.
            "SELECT id, n FROM t WHERE n >= -1 AND n <= 2 ORDER BY id;",
            "SELECT id, n, quote(s) FROM t WHERE n > 0 AND s = 'Alpha' ORDER BY id;",
            "SELECT id, n, quote(r) FROM t WHERE n > 0 AND r < 1.0 ORDER BY id;",
            "SELECT id, n FROM t WHERE (n >= 0) AND (n <= 4) ORDER BY id;",
            "SELECT id, n, quote(r) FROM t WHERE ((n = 2) AND (r = -1.0)) ORDER BY id;",
            "SELECT id, n FROM t WHERE (n = 2) ORDER BY id;",
            "SELECT id, n FROM t WHERE ((n = 2)) ORDER BY id;",
            "SELECT id, n, quote(s), quote(b) FROM t WHERE n = 2 AND s = 'beta ' AND b = x'01' ORDER BY id;",
            "SELECT id, n FROM t WHERE n != 2 AND n != 3 AND n < 0 ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN -6 AND 6 AND r NOT BETWEEN -2 AND 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n >= 0 AND n <= 100 AND nc = 'nocase' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 AND s = 'Alpha' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 AND s = 'alpha' ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 0 AND 5 AND s IS NOT NULL ORDER BY id;",
        ],
    );
}

#[test]
fn fallback_predicates_match_reference() {
    let db = fixture("fallbacks");
    check_queries(
        "fallbacks",
        &db.db,
        &[
            // OR fallback.
            "SELECT id, n FROM t WHERE n = 1 OR n = 2 ORDER BY id;",
            "SELECT id, n, quote(s) FROM t WHERE n < 0 OR s = 'Alpha' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 OR (s = 'Alpha' AND b IS NOT NULL) ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'Alpha' OR s = 'Beta' ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 1 AND 3 OR id = 100 ORDER BY id;",
            // NOT fallback.
            "SELECT id, n FROM t WHERE NOT (n = 2) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT n = 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n BETWEEN 1 AND 5) ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE NOT (s = 'Alpha') ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n > 0 AND n < 5) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IS NOT 2 ORDER BY id;",
            "SELECT id, quote(nc) FROM t WHERE NOT (nc = 'alpha') ORDER BY id;",
            // Expression fallback.
            "SELECT id, n FROM t WHERE n + 1 = 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE abs(n) = 2 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE length(s) > 4 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s || 'x' = 'Alphax' ORDER BY id;",
            "SELECT id, n FROM t WHERE CAST(n AS TEXT) = '2' ORDER BY id;",
            "SELECT id, n FROM t WHERE coalesce(n, -99) = -99 ORDER BY id;",
            "SELECT id, n FROM t WHERE CASE WHEN n > 0 THEN 1 ELSE 0 END = 1 ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN (1, 2, 3) ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s GLOB 'A*' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = +2 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = 0.0/0.0 ORDER BY id;",
            "SELECT id, quote(s), quote(nc) FROM t WHERE s BETWEEN 'alpha' COLLATE NOCASE AND 'beta' COLLATE NOCASE ORDER BY id;",
            // Subquery fallback.
            "SELECT id, n FROM t WHERE n IN (SELECT k FROM j1) ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT IN (SELECT k FROM j1 WHERE k IS NOT NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE n = (SELECT max(k) FROM j1) ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN (SELECT min(k) FROM j1) AND (SELECT max(k) FROM j1) ORDER BY id;",
            "SELECT id, n FROM t WHERE EXISTS (SELECT 1 FROM j1 WHERE j1.k = t.n) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT EXISTS (SELECT 1 FROM j2 WHERE j2.k = t.n) ORDER BY id;",
            "SELECT id, n FROM t WHERE (SELECT count(*) FROM j1 WHERE j1.k = t.n) > 0 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = (SELECT k FROM j1 WHERE id = 1) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN (SELECT k FROM j1 WHERE j1.id > t.id) ORDER BY id;",
            "SELECT id, n FROM t WHERE (SELECT max(j2.k) FROM j2 WHERE j2.k <= t.n) = 2 ORDER BY id;",
            // Correlated subqueries that also contain fast-looking comparisons.
            "SELECT j1.id, j1.k FROM j1 WHERE EXISTS (SELECT 1 FROM j2 WHERE j2.k = j1.k AND j2.id > 2) ORDER BY j1.id;",
            "SELECT j1.id FROM j1 WHERE (SELECT count(*) FROM j2 WHERE j2.k = j1.k) > 1 ORDER BY j1.id;",
            "SELECT j1.id FROM j1 WHERE EXISTS (SELECT 1 FROM j2 WHERE j2.k = j1.k AND j1.rowid > 1) ORDER BY j1.id;",
            "SELECT t.id, (SELECT count(*) FROM j1 WHERE j1.k = t.n) AS c FROM t WHERE n = 2 ORDER BY t.id;",
            "SELECT t.id FROM t WHERE EXISTS (SELECT 1 FROM u1 WHERE EXISTS (SELECT 1 FROM u2 WHERE u2.k = u1.k AND u1.k = t.n)) ORDER BY t.id;",
        ],
    );
}

#[test]
fn joins_using_natural_and_merged_columns_match_reference() {
    let db = fixture("joins");
    check_queries(
        "joins",
        &db.db,
        &[
            // INNER JOIN with qualified column, rowid and alias targets.
            "SELECT j1.id, j2.id, j1.k, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.id > 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 AND j2.id > 1 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = j2.k ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k > 0 AND j2.k < 5 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.s, j2.s FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.s = 'alpha' ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.s, j2.s FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.s = 'Beta' ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.v = 'a2' ORDER BY j1.id, j2.id;",
            "SELECT a.id, b.id FROM j1 AS a JOIN j2 AS b ON a.k = b.k WHERE a.k = 2 AND b.k = 2 ORDER BY a.id, b.id;",
            // LEFT JOIN including NULL-extended right rows.
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.id IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.id > 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.rowid > 5 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.rowid = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 AND j2.id IS NULL ORDER BY j1.id, j2.id;",
            // RIGHT JOIN including NULL-extended left rows.
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j1.id IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j1.id > 0 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j2.k < 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j1.rowid = 2 ORDER BY j1.id, j2.id;",
            // FULL JOIN with predicates on either side.
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j1.id IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j2.id IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j1.k > 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j2.k >= 2 ORDER BY j1.id, j2.id;",
            // USING(k): unqualified k is a merged column and must fall back;
            // qualified k stays on the fast path.
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE j1.s = 'alpha' AND j2.id > 0 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE k BETWEEN 1 AND 3 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE k != 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 LEFT JOIN j2 USING(k) WHERE k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 LEFT JOIN j2 USING(k) WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 RIGHT JOIN j2 USING(k) WHERE k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 RIGHT JOIN j2 USING(k) WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 FULL JOIN j2 USING(k) WHERE k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 FULL JOIN j2 USING(k) WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.k AS k1, j2.k AS k2, j1.id, j2.id FROM j1 FULL JOIN j2 USING(k) WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            // NATURAL JOIN on u1/u2 merges both k and s.
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE u1.k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE u2.k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE s = 'beta' ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE u1.s = 'beta' ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE u1.a > 10 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL JOIN u2 WHERE u1.k = u2.k ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL LEFT JOIN u2 WHERE k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL LEFT JOIN u2 WHERE u2.k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL RIGHT JOIN u2 WHERE k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL RIGHT JOIN u2 WHERE u1.k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL FULL JOIN u2 WHERE k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL FULL JOIN u2 WHERE u1.k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 NATURAL FULL JOIN u2 WHERE u2.k = 2 ORDER BY u1.k, u1.a, u2.b;",
            // Multi-column USING and another merged-column fallback.
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 JOIN u2 USING(k, s) WHERE k = 2 ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 JOIN u2 USING(k, s) WHERE s = 'beta' ORDER BY u1.k, u1.a, u2.b;",
            "SELECT u1.k AS k1, u1.s AS s1, u2.k AS k2, u2.s AS s2, u1.a, u2.b FROM u1 JOIN u2 USING(k, s) WHERE u1.k = 2 AND u2.b > 100 ORDER BY u1.k, u1.a, u2.b;",
        ],
    );
}

#[test]
fn rowid_qualification_aliases_and_outer_correlations_match_reference() {
    let db = fixture("rowid_scope");
    check_queries(
        "rowid_scope",
        &db.db,
        &[
            // Unqualified rowid aliases on a single table.
            "SELECT rowid, id, n FROM t WHERE rowid = 2 ORDER BY rowid;",
            "SELECT _rowid_, id FROM t WHERE _rowid_ > 55 ORDER BY _rowid_;",
            "SELECT oid, id FROM t WHERE oid <= 3 ORDER BY oid;",
            "SELECT rowid, id FROM t WHERE rowid BETWEEN 10 AND 12 ORDER BY rowid;",
            // Qualified rowid aliases.
            "SELECT t.rowid, t.id FROM t WHERE t.rowid = 5;",
            "SELECT t._rowid_, t.id FROM t WHERE t._rowid_ = 6;",
            "SELECT t.oid, t.id FROM t WHERE t.oid > 105 ORDER BY t.oid;",
            "SELECT t2.rowid, t2.id FROM t AS t2 WHERE t2.rowid = 7;",
            "SELECT x.id FROM t AS x WHERE x.rowid = 8;",
            "SELECT id, n AS value FROM t WHERE n = 2 ORDER BY id;",
            // Rowid independent of a TEXT PRIMARY KEY, and with NULLs.
            "SELECT rw.rowid, rw.id, rw.v FROM rw WHERE rw.rowid = 2;",
            "SELECT rowid, id, v FROM rw WHERE rowid = 2;",
            "SELECT rowid, id FROM rw WHERE rowid > 1 ORDER BY rowid;",
            "SELECT rowid, id FROM rw WHERE id = 'y';",
            "SELECT rowid, id FROM rw WHERE rowid = 2 AND id = 'y';",
            "SELECT rowid, id FROM rw WHERE rowid = 2 AND id = 'x';",
            "SELECT rowid, id, v FROM rw WHERE rowid = 4;",
            // Qualified rowids across joins.
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.rowid = 1 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.rowid = 1 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1._rowid_ = 2 AND j2.oid = 2 ORDER BY j1.id, j2.id;",
            // Unqualified rowid when only one source is a rowid table.
            "SELECT j1.id, d.id FROM j1 LEFT JOIN (SELECT id, k FROM j2) AS d ON j1.k = d.k WHERE rowid = 2 ORDER BY j1.id, d.id;",
            // Unqualified rowid inside a JOIN ... ON clause.
            "SELECT j1.id, d.id FROM j1 JOIN (SELECT id, k FROM j2) AS d ON rowid = d.k ORDER BY j1.id, d.id;",
            "SELECT j1.id, d.id FROM j1 LEFT JOIN (SELECT id, k FROM j2) AS d ON rowid = d.k ORDER BY j1.id, d.id;",
            // Correlated/nested subqueries resolving rowid in their own or an outer scope.
            "SELECT (SELECT count(*) FROM j1 JOIN (SELECT 1 AS x) AS d WHERE rowid = 1) FROM t LIMIT 1;",
            "SELECT t.id FROM t WHERE EXISTS (SELECT 1 FROM j1 JOIN (SELECT 1 AS x) AS d WHERE rowid = j1.id) ORDER BY t.id;",
            "SELECT t.id, (SELECT rowid FROM (SELECT 1 AS x)) FROM t ORDER BY t.id;",
            "SELECT j1.id, (SELECT rowid FROM (SELECT 1 AS x)) FROM j1 JOIN (SELECT 1 AS y) AS d ON j1.k = 1 ORDER BY j1.id;",
            "SELECT j1.id, (SELECT rowid FROM j1 AS inner_j1 WHERE inner_j1.id = 1) FROM j1 JOIN (SELECT 1 AS y) AS d ON j1.k = 1 ORDER BY j1.id;",
            // Correlated subqueries over the outer scope.
            "SELECT t.id, t.n FROM t WHERE EXISTS (SELECT 1 FROM j1 WHERE j1.k = t.n) ORDER BY t.id;",
            "SELECT t.id FROM t WHERE NOT EXISTS (SELECT 1 FROM j1 WHERE j1.k = t.n) ORDER BY t.id;",
            "SELECT t.id FROM t WHERE n IN (SELECT j1.k FROM j1 WHERE j1.id > t.id) ORDER BY t.id;",
            "SELECT j1.id, j1.k FROM j1 WHERE EXISTS (SELECT 1 FROM j2 WHERE j2.k = j1.k AND j2.id > 2) ORDER BY j1.id;",
            "SELECT j1.id FROM j1 WHERE (SELECT count(*) FROM j2 WHERE j2.k = j1.k) > 1 ORDER BY j1.id;",
            "SELECT t.id FROM t WHERE EXISTS (SELECT 1 FROM j1 WHERE j1.k = t.n AND j1.v = 'a2') ORDER BY t.id;",
            "SELECT t.id FROM t WHERE (SELECT max(j2.k) FROM j2 WHERE j2.k <= t.n) = 2 ORDER BY t.id;",
            "SELECT t.id FROM t WHERE EXISTS (SELECT 1 FROM u1 WHERE EXISTS (SELECT 1 FROM u2 WHERE u2.k = u1.k AND u1.k = t.n)) ORDER BY t.id;",
            "SELECT t.id, (SELECT count(*) FROM j1 WHERE j1.k = t.n) AS c FROM t WHERE n = 2 ORDER BY t.id;",
            "SELECT j1.id, (SELECT max(j2.k) FROM j2 WHERE j2.k = j1.k) AS m FROM j1 WHERE j1.k = 2 ORDER BY j1.id;",
        ],
    );
}

#[test]
fn null_nan_and_empty_tables_match_reference() {
    let db = fixture("null_nan_empty");
    check_queries(
        "null_nan_empty",
        &db.db,
        &[
            // NULL and NaN-ish REAL/NUMERIC values.
            "SELECT id, quote(r), typeof(r) FROM t WHERE r IS NULL ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r != 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r < 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r > 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = r ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r != r ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r < 1e308 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r > -1e308 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r BETWEEN -1.0 AND 1.0 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = -0.0 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE -0.0 = r ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = 1e20 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = 42.0 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = CAST('NaN' AS REAL) ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 'NaN' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix < 0 ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix IS NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'NaN' ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = 'NaN' ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE id = 106;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 0 ORDER BY id;",
            // Empty table: every predicate shape yields no rows.
            "SELECT id, n, s, quote(b) FROM empty WHERE n = 1 ORDER BY id;",
            "SELECT id, n, s, quote(b) FROM empty WHERE n != 1 ORDER BY id;",
            "SELECT id, n, s, quote(b) FROM empty WHERE n BETWEEN 0 AND 10 ORDER BY id;",
            "SELECT id, n, s, quote(b) FROM empty WHERE s = 'x' ORDER BY id;",
            "SELECT id, n, s, quote(b) FROM empty WHERE b = x'' ORDER BY id;",
            "SELECT id, n, s, quote(b) FROM empty WHERE n IS NULL ORDER BY id;",
            "SELECT id, n, s, quote(b) FROM empty WHERE rowid = 1 ORDER BY id;",
            "SELECT rowid FROM empty;",
            "SELECT _rowid_, oid FROM empty;",
            "SELECT json_extract('not json', rowid) FROM empty;",
            "SELECT CASE WHEN rowid = 0 THEN json_extract('not json', '$') ELSE 1 END FROM empty;",
            // Empty table on each side of each join kind.
            "SELECT e.id, t.id FROM empty AS e JOIN t ON e.id = t.id WHERE e.id = 1;",
            "SELECT t.id, e.id FROM t LEFT JOIN empty e ON t.id = e.id WHERE t.id = 2 ORDER BY t.id;",
            "SELECT t.id, e.id FROM t RIGHT JOIN empty e ON t.id = e.id WHERE t.id = 2 ORDER BY t.id;",
            "SELECT t.id, e.id FROM t FULL JOIN empty e ON t.id = e.id WHERE t.id = 2 ORDER BY t.id;",
            "SELECT e.id, t.id FROM empty e RIGHT JOIN t ON e.id = t.id WHERE t.id = 2 ORDER BY t.id;",
            "SELECT e.id, t.id FROM empty e FULL JOIN t ON e.id = t.id WHERE t.id = 2 ORDER BY t.id;",
            "SELECT e.id, t.id FROM empty e LEFT JOIN t ON e.id = t.id WHERE t.id = 2 ORDER BY t.id;",
            // All-NULL rows.
            "SELECT id, n, s FROM allnull WHERE n = 1 ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n != 1 ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n IS NULL ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE id = 2 ORDER BY id;",
            "SELECT a.id, t.id FROM allnull a JOIN t ON a.n = t.n WHERE a.id = 1 ORDER BY a.id, t.id;",
            "SELECT a.id, t.id FROM allnull a LEFT JOIN t ON a.n = t.n WHERE a.id = 1 ORDER BY a.id, t.id;",
            "SELECT a.id, t.id FROM allnull a FULL JOIN t ON a.n = t.n WHERE t.id = 2 ORDER BY a.id, t.id;",
        ],
    );
}
