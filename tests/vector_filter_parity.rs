//! Differential parity tests for the vector WHERE filter fast paths added in
//! commits 02d2970 ("Borrow batch cells in vector filter predicates") and
//! 722ce89 ("Reuse scratch buffers in vector filter evaluation").
//!
//! Every case is executed through both CLIs and the exact stdout bytes, stderr
//! bytes and process exit status are compared against the reference SQLite CLI
//! in `no rust/sqlite3` (3.55.0).  Each test seeds its own database under
//! `/tmp/opencode` with the reference CLI and removes it when the test ends.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// ~108 rows in `t` plus all-NULL, empty, duplicate and join fixtures.
const FIXTURE: &str = r"
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    s TEXT,
    tn TEXT,
    b BLOB,
    mix NUMERIC
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 100)
INSERT INTO t(id, n, r, s, tn, b, mix)
SELECT
    i,
    CASE WHEN i % 10 = 0 THEN NULL ELSE (i % 13) - 6 END,
    CASE WHEN i % 10 = 0 THEN NULL ELSE (i % 9) * 0.5 - 2.0 END,
    CASE i % 7
        WHEN 0 THEN 'Alpha'
        WHEN 1 THEN 'alpha'
        WHEN 2 THEN 'beta '
        WHEN 3 THEN 'Beta'
        WHEN 4 THEN 'a_b'
        WHEN 5 THEN '100%'
        ELSE NULL
    END,
    CASE i % 8
        WHEN 0 THEN '12'
        WHEN 1 THEN ' 12 '
        WHEN 2 THEN '1e2'
        WHEN 3 THEN char(9) || 'tab'
        WHEN 4 THEN 'line' || char(10) || 'break'
        WHEN 5 THEN 'nul' || char(0) || 'end'
        WHEN 6 THEN 'A_B'
        ELSE 'a%b'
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
INSERT INTO t(id, n, r, s, tn, b, mix) VALUES
    (101, 0, 0.0, '', '', x'', '0'),
    (102, -1, -0.0, 'NaN', char(0), x'ff', 'NaN'),
    (103, 2147483647, 1e20, '999', char(1) || char(2), x'00ff', 999),
    (104, -2147483648, -1e20, '1e3', char(31), x'10', '1e3'),
    (105, NULL, NULL, NULL, NULL, NULL, NULL),
    (106, 42, 42.0, '42', '42', x'3432', '42'),
    (107, 7, CAST('NaN' AS REAL), '7', '7', x'00', '7'),
    (108, 2, 2.5, 'Alpha', '12', x'610062', '2');
CREATE TABLE empty(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    s TEXT,
    tn TEXT,
    b BLOB,
    mix NUMERIC
);
CREATE TABLE allnull(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    s TEXT,
    tn TEXT,
    b BLOB,
    mix NUMERIC
);
INSERT INTO allnull VALUES
    (1, NULL, NULL, NULL, NULL, NULL, NULL),
    (2, NULL, NULL, NULL, NULL, NULL, NULL);
CREATE TABLE dup(id INTEGER, n INTEGER, r REAL, s TEXT, b BLOB);
INSERT INTO dup VALUES
    (1, 1, 1.0, 'alpha', x'01'),
    (1, 1, 1.0, 'alpha', x'01'),
    (2, 2, 2.0, 'beta', x'02'),
    (2, 2, 2.0, 'beta', x'02'),
    (2, 2, 2.0, 'beta', x'02'),
    (3, NULL, NULL, NULL, NULL),
    (3, NULL, NULL, NULL, NULL),
    (4, 1, 1.0, 'Alpha', x'0001');
CREATE TABLE j1(id INTEGER PRIMARY KEY, k INTEGER, s TEXT, v INTEGER);
INSERT INTO j1 VALUES
    (1, 1, 'Alpha', 10),
    (2, 2, 'alpha', 20),
    (3, 3, 'beta', 30),
    (4, NULL, 'gamma', 40),
    (5, 5, 'delta', 50),
    (6, 2, 'Beta', 60),
    (7, 8, 'epsilon', 70),
    (8, 1, 'ALPHA', 80),
    (9, 4, 'zeta', 90),
    (10, 0, 'eta', 100),
    (11, 2, 'beta ', 110),
    (12, NULL, NULL, 120);
CREATE TABLE j2(id INTEGER PRIMARY KEY, k INTEGER, s TEXT, v INTEGER);
INSERT INTO j2 VALUES
    (1, 1, 'Alpha', 1),
    (2, 2, 'ALPHA', 2),
    (3, 4, 'zeta', 3),
    (4, NULL, 'gamma', 4),
    (5, 2, 'beta', 5),
    (6, 6, 'theta', 6),
    (7, 1, 'alpha ', 7),
    (8, 3, 'BETA', 8),
    (9, 0, 'ETA', 9),
    (10, 7, 'iota', 10),
    (11, NULL, 'gamma', 11),
    (12, 2, 'Alpha', 12);
";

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

/// Runs `program db sql` from the repository root with stdin closed and the
/// vector path forced on.
fn run_argv(program: &str, db: &Path, sql: &str) -> Outcome {
    let output = Command::new(program)
        .current_dir(REPO_ROOT)
        .env_remove("RUSTY_VECTOR")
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
        "rusty-sqlite-vector-filter-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("fixture.db");
    let outcome = run_argv(REFERENCE_SHELL, &db, FIXTURE);
    assert_eq!(
        outcome.code,
        Some(0),
        "failed to create fixture `{name}`: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    assert!(
        outcome.stderr.is_empty(),
        "unexpected stderr while creating fixture `{name}`: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    TempDb { dir, db }
}

/// Compares exact stdout bytes, stderr bytes and exit status for each query.
fn check_queries(suite: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let reference = run_argv(REFERENCE_SHELL, db, query);
        let ours = run_argv(ours_cli(), db, query);
        if ours.code != reference.code
            || ours.stdout != reference.stdout
            || ours.stderr != reference.stderr
        {
            let first_difference = ours
                .stdout
                .iter()
                .zip(&reference.stdout)
                .position(|(a, b)| a != b);
            failures.push(format!(
                "query: {query}\n  \
                 exit code: ours {:?}, reference {:?}\n  \
                 stdout bytes: ours {}, reference {}, first difference at {:?}\n  \
                 ours stdout: {:?}\n  reference stdout: {:?}\n  \
                 ours stderr: {:?}\n  reference stderr: {:?}",
                ours.code,
                reference.code,
                ours.stdout.len(),
                reference.stdout.len(),
                first_difference,
                ours.stdout,
                reference.stdout,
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
fn comparisons_affinity_reversed_operands_and_literal_coercion() {
    let db = fixture("comparisons");
    comparison_column_queries(&db.db);
    comparison_null_reversed_and_int_affinity_queries(&db.db);
    comparison_text_numeric_and_blob_queries(&db.db);
}

fn comparison_column_queries(db: &Path) {
    check_queries(
        "comparisons",
        db,
        &[
            // INTEGER column: all comparison operators.
            "SELECT id, n FROM t WHERE n = 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n != 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n <> 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n < -2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n <= 0 ORDER BY id;",
            "SELECT id, n FROM t WHERE n > 5 ORDER BY id;",
            "SELECT id, n FROM t WHERE n >= 6 ORDER BY id;",
            // REAL column: all comparison operators, zero, -0.0 and NaN.
            "SELECT id, quote(r) FROM t WHERE r = -1.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r != 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r <> 1.5 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r < -1.5 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r <= 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r > 2.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r >= 3.5 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = 0.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = -0.0 ORDER BY id;",
            // TEXT column: BINARY collation, case sensitivity and trailing space.
            "SELECT id, quote(s) FROM t WHERE s = 'Alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s != 'Alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s <> 'alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s < 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s <= 'beta ' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s > 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s >= 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'ALPHA' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 'beta' ORDER BY id;",
            // BLOB column: bytes compare lexicographically.
            "SELECT id, quote(b) FROM t WHERE b = x'0001' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b != x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b <> x'' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b < x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b <= x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b > x'01' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b >= x'0001' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b = x'610062' ORDER BY id;",
            // NULL literals and NULL column values.
            "SELECT id, quote(n) FROM t WHERE n = NULL ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE n != NULL ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE NULL = n ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE n < NULL ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE n IS NULL ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE n IS NOT NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s IS NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s IS NOT NULL ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b IS NULL ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b IS NOT NULL ORDER BY id;",
        ],
    );
}

fn comparison_null_reversed_and_int_affinity_queries(db: &Path) {
    check_queries(
        "comparisons",
        db,
        &[
            "SELECT id, quote(n) FROM t WHERE NULL IS n ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE 2 IS n ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE 2 IS NOT n ORDER BY id;",
            // Reversed operands: constant on the left, column on the right.
            "SELECT id, n FROM t WHERE 2 = n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 != n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 <> n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 < n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 <= n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 > n ORDER BY id;",
            "SELECT id, n FROM t WHERE 2 >= n ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE -1.0 = r ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE 0.0 < r ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE 'Alpha' = s ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE 'beta' < s ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE x'01' > b ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE x'01' <= b ORDER BY id;",
            // INTEGER affinity: literals are coerced to INTEGER/NUMERIC.
            "SELECT id, n FROM t WHERE n = '2' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = ' 2 ' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = '2.0' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = '2e0' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 'abc' ORDER BY id;",
            "SELECT id, n FROM t WHERE n < 'abc' ORDER BY id;",
            "SELECT id, n FROM t WHERE n > 'abc' ORDER BY id;",
            "SELECT id, n FROM t WHERE n < '10' ORDER BY id;",
            "SELECT id, n FROM t WHERE n >= '7' ORDER BY id;",
            "SELECT id, n FROM t WHERE '2' = n ORDER BY id;",
            "SELECT id, n FROM t WHERE '10' > n ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2.0 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2.5 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = +2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 1 + 1 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = abs(-2) ORDER BY id;",
            "SELECT id, n FROM t WHERE n = -(-2) ORDER BY id;",
        ],
    );
}

fn comparison_text_numeric_and_blob_queries(db: &Path) {
    check_queries(
        "comparisons",
        db,
        &[
            // TEXT affinity: numeric literals are coerced to TEXT.
            "SELECT id, quote(s) FROM t WHERE s = 42 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = '42' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE 42 = s ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s = 7 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s < 10 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s >= 100 ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn = 12 ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn = '12' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn = ' 12 ' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn < 20 ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn >= '1e2' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE '12' = tn ORDER BY id;",
            // NUMERIC affinity: text literals are converted when numeric.
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 42 ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = '42' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 42.0 ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 'abc' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix > '2' ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix < 0 ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE 2 = mix ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = '2.5' ORDER BY id;",
            // REAL and INTEGER PRIMARY KEY affinity and literal coercion.
            "SELECT id, quote(r) FROM t WHERE r = 42 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r = '1.5' ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r != '1.5' ORDER BY id;",
            "SELECT id, n FROM t WHERE id = '2' ORDER BY id;",
            "SELECT id, n FROM t WHERE id = 2.0 ORDER BY id;",
            "SELECT id, n FROM t WHERE id > '100' ORDER BY id;",
            "SELECT id, n FROM t WHERE id = 'abc' ORDER BY id;",
            "SELECT id, n FROM t WHERE '100' < id ORDER BY id;",
            // BLOB vs TEXT literal: blobs sort after text.
            "SELECT id, quote(b) FROM t WHERE b = 'A' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b > 'A' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b < 'A' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn = x'3132' ORDER BY id;",
        ],
    );
}

#[test]
fn between_logical_operators_parentheses_and_in_list() {
    let db = fixture("between_logic_in");
    check_queries(
        "between_logic_in",
        &db.db,
        &[
            // BETWEEN and NOT BETWEEN across types, reversed and NULL bounds.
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
            "SELECT id, n FROM t WHERE n BETWEEN NULL AND NULL ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r BETWEEN -1.0 AND 1.0 ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r NOT BETWEEN -1.0 AND 1.0 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s BETWEEN 'Alpha' AND 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s NOT BETWEEN 'Alpha' AND 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s BETWEEN 'alpha' AND 'beta ' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b BETWEEN x'00' AND x'02' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b NOT BETWEEN x'00' AND x'02' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn BETWEEN 10 AND 20 ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn BETWEEN '10' AND '20' ORDER BY id;",
            "SELECT id, quote(mix) FROM t WHERE mix BETWEEN 1 AND '10' ORDER BY id;",
            "SELECT id, n FROM t WHERE id BETWEEN 2 AND 5 ORDER BY id;",
            "SELECT id, n FROM t WHERE id BETWEEN 5 AND 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 1 + 0 AND 2 * 2 ORDER BY id;",
            // AND / OR / NOT, precedence and parentheses.
            "SELECT id, n FROM t WHERE n >= -1 AND n <= 2 ORDER BY id;",
            "SELECT id, n, quote(s) FROM t WHERE n > 0 AND s = 'Alpha' ORDER BY id;",
            "SELECT id, n, quote(r) FROM t WHERE n > 0 AND r < 1.0 ORDER BY id;",
            "SELECT id, n FROM t WHERE (n >= 0) AND (n <= 4) ORDER BY id;",
            "SELECT id, n, quote(r) FROM t WHERE ((n = 2) AND (r = -1.0)) ORDER BY id;",
            "SELECT id, n FROM t WHERE (n = 2) ORDER BY id;",
            "SELECT id, n FROM t WHERE ((n = 2)) ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 OR n = 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 OR n = 3 AND s IS NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE (n = 2 OR n = 3) AND s IS NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n < -2 OR s = 'Alpha' ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 OR (s = 'Alpha' AND b IS NOT NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n = 2) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT n = 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n BETWEEN 1 AND 5) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n > 0 AND n < 5) ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE NOT (s = 'Alpha') ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n IN (1, 2, 3)) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n IS NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT NOT (n = 2) ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE NOT (s LIKE 'a%') ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN -6 AND 6 AND r NOT BETWEEN -2 AND 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n != 2 AND n != 3 AND n < 0 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 AND s = 'Alpha' ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 0 AND 5 AND s IS NOT NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n = 2 OR n = 3) ORDER BY id;",
            // IN / NOT IN lists, including NULL, empty list and affinity.
            "SELECT id, n FROM t WHERE n IN (1, 2, 3) ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT IN (1, 2, 3) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN (1, NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT IN (1, NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN (1) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN () ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT IN () ORDER BY id;",
            "SELECT count(*) FROM t WHERE n IN ();",
            "SELECT count(*) FROM t WHERE n NOT IN ();",
            "SELECT count(*) FROM t WHERE NOT (n IN ());",
            "SELECT count(*) FROM t WHERE n NOT IN () AND n IS NULL;",
            "SELECT count(*) FROM t WHERE n NOT IN () OR n = 1;",
            "SELECT id, quote(s) FROM t WHERE s IN ('Alpha', 'alpha', 'Beta') ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s NOT IN ('Alpha', 'alpha') ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn IN (12, '12', ' 12 ') ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn NOT IN ('12', 'A_B') ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b IN (x'01', x'0001') ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b NOT IN (x'01', x'0001') ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b IN (x'01', NULL) ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r IN (0.0, 1.0, -1.0) ORDER BY id;",
            "SELECT id, quote(mix) FROM t WHERE mix IN (2, 'abc', '2.5') ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN (2, 3) AND s IN ('Alpha', 'alpha') ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN (2, '3') ORDER BY id;",
            "SELECT id, n FROM t WHERE n IN ('2', '3') ORDER BY id;",
        ],
    );
}

#[test]
fn like_patterns_escape_nul_control_chars_and_non_text() {
    let db = fixture("like");
    check_queries(
        "like",
        &db.db,
        &[
            // Exact, prefix, general patterns and case folding.
            "SELECT id, quote(s) FROM t WHERE s LIKE 'Alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'alpha' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'ALPHA' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'A%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s NOT LIKE 'a%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '%a%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a_b' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'beta ' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'Beta' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '%%%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '_' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '____' ORDER BY id;",
            // ESCAPE with backslash and custom escape character.
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a\\%' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '100\\%' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE '100!%' ESCAPE '!' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a\\_b' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a!_b' ESCAPE '!' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'A\\_B' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'A!_B' ESCAPE '!' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE '100\\%' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'a\\%b' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE '12' ESCAPE NULL ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'alpha' ESCAPE '\\' ORDER BY id;",
            // NUL and control characters in values and patterns.
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE 'nul' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE 'nul%' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn NOT LIKE 'nul%' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE 'nul' || char(0) || 'end' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE char(0) ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE '%' || char(0) || '%' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE char(9) || 'tab' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE 'line' || char(10) || '%' ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE char(1) || char(2) ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn LIKE char(31) ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'nul' || char(0) || '%' ORDER BY id;",
            // NULL pattern and other column pattern shapes.
            "SELECT id, quote(tn) FROM t WHERE tn LIKE NULL ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn NOT LIKE NULL ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'A%' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE '%b%' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE '__' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 12 ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE '12' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn NOT LIKE '12' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 1e2 ORDER BY id;",
            // Non-TEXT column values.
            "SELECT id, quote(n) FROM t WHERE n LIKE '2%' ORDER BY id;",
            "SELECT id, quote(n) FROM t WHERE n LIKE '2' ORDER BY id;",
            "SELECT id, quote(r) FROM t WHERE r LIKE '2%' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b LIKE 'A%' ORDER BY id;",
            "SELECT id, quote(b) FROM t WHERE b LIKE x'41' || '%' ORDER BY id;",
            "SELECT id, quote(mix) FROM t WHERE mix LIKE '%2%' ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE x'41' || '%' ORDER BY id;",
            // LIKE in boolean contexts.
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a%' AND n > 0 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE s LIKE 'a%' OR n = 2 ORDER BY id;",
            "SELECT id, quote(s) FROM t WHERE NOT (s LIKE 'a%') ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'A%' AND b IS NOT NULL ORDER BY id;",
        ],
    );
}

#[test]
fn three_valued_logic_null_and_nan() {
    let db = fixture("three_valued");
    check_queries(
        "three_valued",
        &db.db,
        &[
            // Projected truth values across TRUE/FALSE/UNKNOWN.
            "SELECT id, n = 2, n != 2, n IS NULL, n = 2 AND n IS NULL, n = 2 OR n IS NULL, NOT (n = 2) FROM t WHERE id IN (1, 2, 10, 105) ORDER BY id;",
            "SELECT id, (n = 2) AND (n = 3), (n = 2) AND (n IS NULL), (n = 2) OR (n IS NULL), (n = 2) OR (n = 3), NOT (n = 2), NOT (n IS NULL) FROM t WHERE id IN (1, 2, 10, 105) ORDER BY id;",
            "SELECT id, (r = 2.0) AND (r IS NULL), (r = 2.0) OR (r IS NULL), NOT (r = 2.0) FROM t WHERE id IN (101, 102, 105, 106, 107) ORDER BY id;",
            // WHERE truth table combinations.
            "SELECT id, n FROM t WHERE n = 2 AND n = 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 AND n = 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 AND n = NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 OR n = 3 ORDER BY id;",
            "SELECT id, n FROM t WHERE n = 2 OR n = NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n IS NULL OR n = 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE n IS NULL AND n = 2 ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n = 2) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n = NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE NOT (n IS NULL) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IS NULL OR NOT (n = 2) ORDER BY id;",
            "SELECT id, n FROM t WHERE n IS NOT NULL AND NOT (n > 3) ORDER BY id;",
            // Constant truth values.
            "SELECT id FROM t WHERE TRUE ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE FALSE ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE NULL ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE NOT NULL ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE 1 ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE 0 ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE 'x' ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE '' ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE 1 AND n = 2 ORDER BY id;",
            "SELECT id FROM t WHERE 0 AND n = 2 ORDER BY id;",
            "SELECT id FROM t WHERE NULL AND n = 2 ORDER BY id;",
            "SELECT id FROM t WHERE NULL OR n = 2 ORDER BY id;",
            "SELECT id FROM t WHERE 1 OR n = 2 ORDER BY id;",
            "SELECT id FROM t WHERE NOT (1) ORDER BY id LIMIT 3;",
            "SELECT id FROM t WHERE NOT (NULL) ORDER BY id LIMIT 3;",
            // Three-valued BETWEEN, IN and LIKE.
            "SELECT id, n FROM t WHERE n BETWEEN 1 AND 3 OR n IS NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n BETWEEN 1 AND NULL AND n IS NOT NULL ORDER BY id;",
            "SELECT id, n FROM t WHERE n NOT IN (1, NULL) OR n = 2 ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE NULL OR tn IS NULL ORDER BY id;",
            // NaN, -0.0 and NULL REAL values.
            "SELECT id, quote(r), typeof(r) FROM t WHERE r IS NULL ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = r ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r != r ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r < r ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r > -1e308 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r < 1e308 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = 0.0 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = -0.0 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r BETWEEN -1.0 AND 1.0 ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE r = CAST('NaN' AS REAL) ORDER BY id;",
            "SELECT id, quote(mix), typeof(mix) FROM t WHERE mix = 'NaN' ORDER BY id;",
            "SELECT id, quote(r), typeof(r) FROM t WHERE id IN (101, 105, 106, 107) ORDER BY id;",
            "SELECT id, quote(r) || '' FROM t WHERE r = 'NaN' ORDER BY id;",
            "SELECT id, r = NULL, r IS NULL, r != r FROM t WHERE id IN (101, 102, 105, 106, 107) ORDER BY id;",
        ],
    );
}

#[test]
fn projections_aggregates_grouping_ordering_and_limit() {
    let db = fixture("aggregates");
    check_queries(
        "aggregates",
        &db.db,
        &[
            // Projection subsets and column reordering.
            "SELECT id FROM t WHERE n = 2 ORDER BY id;",
            "SELECT s, n FROM t WHERE n = 2 ORDER BY id;",
            "SELECT b, s, id FROM t WHERE b IS NOT NULL ORDER BY id LIMIT 5;",
            "SELECT quote(b), quote(s), quote(r), quote(n), quote(mix) FROM t WHERE id IN (1, 101, 102, 105) ORDER BY id;",
            "SELECT DISTINCT s FROM t WHERE n IS NOT NULL ORDER BY s;",
            "SELECT DISTINCT n FROM t WHERE s LIKE 'A%' ORDER BY n;",
            // count(*), count(col), sum/avg/min/max/total.
            "SELECT count(*) FROM t;",
            "SELECT count(*) FROM t WHERE n = 2;",
            "SELECT count(*) FROM t WHERE n IS NULL;",
            "SELECT count(n), count(r), count(s), count(tn), count(b), count(mix) FROM t WHERE n IS NOT NULL;",
            "SELECT count(*) FROM t WHERE 0 AND n = 1;",
            "SELECT sum(n), avg(n), min(n), max(n), total(n) FROM t WHERE n IS NOT NULL;",
            "SELECT sum(n), avg(n), min(n), max(n), total(n) FROM t WHERE n BETWEEN -2 AND 2;",
            "SELECT count(r), sum(r), avg(r), min(r), max(r), total(r) FROM t WHERE r BETWEEN -1.0 AND 1.0;",
            "SELECT min(s), max(s), min(tn), max(tn) FROM t WHERE s IS NOT NULL AND tn IS NOT NULL;",
            "SELECT min(b), max(b) FROM t WHERE b IS NOT NULL;",
            "SELECT sum(n) FROM t WHERE n > 0 AND s LIKE 'a%';",
            "SELECT count(*) FROM t WHERE n IN (1, 2, 3) OR s = 'Alpha';",
            "SELECT count(*) FROM t WHERE NOT (n = 2);",
            "SELECT count(*) FROM t WHERE n = 2 AND s IS NULL;",
            // GROUP BY / HAVING.
            "SELECT n, count(*), min(id), max(id) FROM t WHERE n IS NOT NULL GROUP BY n ORDER BY n;",
            "SELECT s, count(*), min(n), max(n) FROM t WHERE n IS NOT NULL GROUP BY s ORDER BY s;",
            "SELECT n, count(*) FROM t WHERE n IS NOT NULL GROUP BY n HAVING count(*) > 5 ORDER BY n;",
            "SELECT s, count(*) FROM t WHERE s LIKE 'a%' GROUP BY s ORDER BY s;",
            "SELECT b, count(*) FROM t WHERE b IS NOT NULL GROUP BY b ORDER BY b;",
            "SELECT n, count(*) FROM t WHERE n BETWEEN -2 AND 2 GROUP BY n ORDER BY n;",
            "SELECT s, count(*) FROM t WHERE s IS NULL GROUP BY s ORDER BY s;",
            // ORDER BY / LIMIT / OFFSET.
            "SELECT id, n FROM t WHERE n > 0 ORDER BY n DESC, id LIMIT 5;",
            "SELECT id, n FROM t WHERE n IS NOT NULL ORDER BY id LIMIT 10 OFFSET 5;",
            "SELECT id, s FROM t WHERE s LIKE 'a%' ORDER BY id LIMIT 3 OFFSET 2;",
            "SELECT id, n FROM t WHERE n BETWEEN -6 AND 6 ORDER BY n, id LIMIT 100;",
            "SELECT id, n FROM t WHERE n = 2 ORDER BY id DESC LIMIT 1;",
            "SELECT id FROM t WHERE n > 0 ORDER BY id LIMIT 0;",
            "SELECT id FROM t WHERE n > 0 ORDER BY n LIMIT 2 OFFSET 1;",
            // Aggregates over expressions and DISTINCT.
            "SELECT count(DISTINCT n), count(DISTINCT s), count(DISTINCT b) FROM t WHERE n IS NOT NULL OR s IS NOT NULL;",
            "SELECT n, count(*) FROM t WHERE n IS NULL GROUP BY n;",
            "SELECT count(*) FROM t WHERE 1;",
            "SELECT min(id), max(id), count(*) FROM t WHERE n IN (1, 2, 3) AND s IS NOT NULL;",
        ],
    );
}

#[test]
fn joins_single_table_and_two_table() {
    let db = fixture("joins");
    check_queries(
        "joins",
        &db.db,
        &[
            // Single-table self joins / scans with WHERE predicates.
            "SELECT a.id, b.id FROM j1 AS a JOIN j1 AS b ON a.k = b.k WHERE a.id = 1 ORDER BY a.id, b.id;",
            "SELECT a.id, b.id FROM j1 AS a JOIN j1 AS b ON a.k = b.k WHERE a.k = 2 ORDER BY a.id, b.id;",
            "SELECT id, s FROM j1 WHERE k = 2 ORDER BY id;",
            "SELECT id, s FROM j1 WHERE k BETWEEN 1 AND 3 ORDER BY id;",
            // Two-table INNER JOIN: fast-path predicates on either side.
            "SELECT j1.id, j2.id, j1.k, j1.s, j2.s FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j1.s, j2.s FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.id > 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.v, j2.v FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 AND j2.id > 1 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.s = 'alpha' ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j2.s LIKE 'a%' ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k BETWEEN 1 AND 3 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k IN (1, 4) ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k IN (1, 4) OR j2.s = 'beta' ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE NOT (j1.k = 2) ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k != j2.k ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.s IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k IS NOT NULL AND j2.k >= 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 AND j2.s = 'Alpha' ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.v > 20 AND j2.v < 10 ORDER BY j1.id, j2.id;",
            // LEFT / RIGHT / FULL joins with predicates.
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.id IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.k IS NULL AND j1.k IS NOT NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.k > 5 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j2.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 RIGHT JOIN j2 ON j1.k = j2.k WHERE j1.id IS NULL ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id, j1.k, j2.k FROM j1 FULL JOIN j2 ON j1.k = j2.k WHERE j1.id IS NULL OR j2.id IS NULL ORDER BY j1.id, j2.id;",
            // USING, aliases and CROSS JOIN.
            "SELECT j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE j1.k = 2 ORDER BY j1.id, j2.id;",
            "SELECT j1.id, j2.id FROM j1 JOIN j2 USING(k) WHERE k = 2 ORDER BY j1.id, j2.id;",
            "SELECT a.id, b.id FROM j1 AS a LEFT JOIN j2 AS b ON a.k = b.k WHERE b.s IS NULL ORDER BY a.id, b.id;",
            "SELECT j1.id, j2.id FROM j1 CROSS JOIN j2 WHERE j1.k = 2 AND j2.k = 1 ORDER BY j1.id, j2.id;",
            // Joins with aggregates and ORDER BY/LIMIT.
            "SELECT j1.k, count(*), sum(j2.v), min(j2.id), max(j2.id) FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.s IS NOT NULL GROUP BY j1.k ORDER BY j1.k;",
            "SELECT count(*) FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k = 2;",
            "SELECT count(*) FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.id IS NULL;",
            "SELECT j1.id, count(*) FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.k > 0 GROUP BY j1.id ORDER BY j1.id LIMIT 5;",
            // Joins against empty and all-NULL tables.
            "SELECT j1.id, e.id FROM j1 LEFT JOIN empty AS e ON j1.k = e.n WHERE j1.k = 2 ORDER BY j1.id;",
            "SELECT a.id, j1.id FROM allnull AS a LEFT JOIN j1 ON a.n = j1.k WHERE a.id = 1 ORDER BY j1.id;",
        ],
    );
}

#[test]
fn empty_all_null_and_duplicate_rows() {
    let db = fixture("empty_allnull_dup");
    check_queries(
        "empty_allnull_dup",
        &db.db,
        &[
            // Empty table.
            "SELECT count(*) FROM empty;",
            "SELECT id, n FROM empty WHERE n = 1 ORDER BY id;",
            "SELECT id, n FROM empty WHERE n != 1 ORDER BY id;",
            "SELECT id, n FROM empty WHERE n BETWEEN 0 AND 10 ORDER BY id;",
            "SELECT id, n FROM empty WHERE n IN (1, 2) ORDER BY id;",
            "SELECT id, quote(s) FROM empty WHERE s LIKE 'a%' ORDER BY id;",
            "SELECT id, quote(b) FROM empty WHERE b = x'' ORDER BY id;",
            "SELECT id, n FROM empty WHERE n IS NULL ORDER BY id;",
            "SELECT id, n FROM empty WHERE n IS NOT NULL ORDER BY id;",
            "SELECT count(*), sum(n), avg(n), min(n), max(n) FROM empty WHERE n = 1;",
            "SELECT n, count(*) FROM empty WHERE n = 1 GROUP BY n ORDER BY n;",
            "SELECT id FROM empty WHERE NOT (n = 1) ORDER BY id;",
            "SELECT id FROM empty WHERE n = 1 OR s = 'x' ORDER BY id;",
            // All-NULL rows.
            "SELECT id, n, s FROM allnull ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n = 1 ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n != 1 ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n IS NULL ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n IS NOT NULL ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE NOT (n = 1) ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n BETWEEN 1 AND 2 ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n IN (1, 2) ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE s LIKE 'a%' ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n = 1 AND s IS NULL ORDER BY id;",
            "SELECT id, n, s FROM allnull WHERE n = 1 OR s IS NULL ORDER BY id;",
            "SELECT count(*), count(n), sum(n), avg(n), min(n), max(n) FROM allnull WHERE n IS NULL;",
            "SELECT id, n, count(*) FROM allnull WHERE n IS NULL GROUP BY id, n ORDER BY id;",
            // Duplicate rows.
            "SELECT id, n, r, s, quote(b) FROM dup ORDER BY id, n;",
            "SELECT id, n, r, s, quote(b) FROM dup WHERE n = 1 ORDER BY id, n;",
            "SELECT id, n, r, s, quote(b) FROM dup WHERE n IS NULL ORDER BY id;",
            "SELECT id, n, r, s, quote(b) FROM dup WHERE s LIKE 'a%' ORDER BY id, n;",
            "SELECT count(*) FROM dup;",
            "SELECT count(DISTINCT id), count(DISTINCT n), count(DISTINCT s), count(DISTINCT b) FROM dup;",
            "SELECT n, count(*) FROM dup WHERE n IS NOT NULL GROUP BY n ORDER BY n;",
            "SELECT id, n, count(*) FROM dup WHERE n IS NOT NULL GROUP BY id, n ORDER BY id, n;",
            "SELECT DISTINCT n FROM dup WHERE n IS NOT NULL ORDER BY n;",
            "SELECT id, n FROM dup WHERE n = 1 ORDER BY id LIMIT 1 OFFSET 1;",
            "SELECT s, count(*) FROM dup WHERE s LIKE 'a%' GROUP BY s ORDER BY s;",
            "SELECT id, n FROM dup WHERE b = x'01' ORDER BY id;",
            "SELECT id, n FROM dup WHERE b IN (x'01', x'0001') ORDER BY id, n;",
        ],
    );
}

#[test]
fn empty_in_list_with_null_left_operand() {
    // SQLite defines `x IN ()` as 0 and `x NOT IN ()` as 1 even when `x` is
    // NULL.  The compiled vector InList kernel must match that for every
    // column type, aggregate and grouping shape.
    let db = fixture("empty_in");
    check_queries(
        "empty_in",
        &db.db,
        &[
            "SELECT count(*) FROM t WHERE n IN ();",
            "SELECT count(*) FROM t WHERE n NOT IN ();",
            "SELECT count(*) FROM t WHERE NOT (n IN ());",
            "SELECT count(*) FROM t WHERE NOT (n NOT IN ());",
            "SELECT count(*) FROM t WHERE r NOT IN ();",
            "SELECT count(*) FROM t WHERE s NOT IN ();",
            "SELECT count(*) FROM t WHERE tn NOT IN ();",
            "SELECT count(*) FROM t WHERE b NOT IN ();",
            "SELECT count(*) FROM t WHERE mix NOT IN ();",
            "SELECT count(*) FROM t WHERE id NOT IN ();",
            "SELECT count(*) FROM t WHERE n NOT IN () AND n IS NULL;",
            "SELECT count(*) FROM t WHERE n NOT IN () OR n = 1;",
            "SELECT count(*) FROM t WHERE n NOT IN () AND id < 20;",
            "SELECT count(*) FROM t WHERE n IN () OR n IS NULL;",
            "SELECT count(*) FROM t WHERE n NOT IN () AND s IS NOT NULL;",
            "SELECT count(n), count(*) FROM t WHERE n NOT IN ();",
            "SELECT min(id), max(id), sum(id), total(id), count(*) FROM t WHERE n NOT IN ();",
            "SELECT count(DISTINCT n), count(DISTINCT s), count(DISTINCT b) FROM t WHERE n NOT IN ();",
            "SELECT n, count(*) FROM t WHERE n NOT IN () GROUP BY n ORDER BY n;",
            "SELECT s, count(*) FROM t WHERE n NOT IN () GROUP BY s ORDER BY s;",
            "SELECT count(*) FROM t WHERE n NOT IN () GROUP BY n IS NULL ORDER BY 1;",
            "SELECT count(*) FROM allnull WHERE n NOT IN ();",
            "SELECT count(*) FROM allnull WHERE n IN ();",
            "SELECT id, count(*) FROM allnull WHERE n NOT IN () GROUP BY id ORDER BY id;",
            "SELECT count(*) FROM dup WHERE n NOT IN ();",
            "SELECT n, count(*) FROM dup WHERE n NOT IN () GROUP BY n ORDER BY n;",
            "SELECT count(*) FROM empty WHERE n NOT IN ();",
            "SELECT count(*) FROM dup WHERE s NOT IN ();",
            "SELECT count(*) FROM dup WHERE b NOT IN ();",
        ],
    );
}

#[test]
fn cli_exact_stdout_bytes_and_exit_status() {
    let db = fixture("cli_bytes");
    // Explicit byte-level assertions for representative outputs.
    let one_ref = run_argv(REFERENCE_SHELL, &db.db, "SELECT 1;");
    let one_ours = run_argv(ours_cli(), &db.db, "SELECT 1;");
    assert_eq!(one_ref.code, Some(0));
    assert_eq!(one_ours.code, Some(0));
    assert_eq!(one_ref.stdout, b"1\n");
    assert_eq!(one_ours.stdout, b"1\n");
    assert_eq!(one_ref.stderr, [] as [u8; 0]);
    assert_eq!(one_ours.stderr, [] as [u8; 0]);

    let empty_ref = run_argv(
        REFERENCE_SHELL,
        &db.db,
        "SELECT id FROM t WHERE n = 'no-such-number' ORDER BY id;",
    );
    let empty_ours = run_argv(
        ours_cli(),
        &db.db,
        "SELECT id FROM t WHERE n = 'no-such-number' ORDER BY id;",
    );
    assert_eq!(empty_ref.code, Some(0));
    assert_eq!(empty_ours.code, Some(0));
    assert_eq!(empty_ref.stdout, [] as [u8; 0]);
    assert_eq!(empty_ours.stdout, [] as [u8; 0]);

    // An invalid ESCAPE must fail with the same status and stdout bytes.
    let err_sql = "SELECT id FROM t WHERE s LIKE 'a%' ESCAPE char(0);";
    let err_ref = run_argv(REFERENCE_SHELL, &db.db, err_sql);
    let err_ours = run_argv(ours_cli(), &db.db, err_sql);
    assert_eq!(err_ref.code, Some(1));
    assert_eq!(err_ours.code, err_ref.code);
    assert_eq!(err_ours.stdout, err_ref.stdout);
    assert_eq!(err_ours.stdout, [] as [u8; 0]);

    check_queries(
        "cli_bytes",
        &db.db,
        &[
            // Raw control bytes in output (NUL truncates in CLI text output;
            // tab, newline, 0x01 and 0x1f are emitted raw).
            "SELECT id, tn FROM t WHERE id IN (3, 4, 5, 102, 103, 104) ORDER BY id;",
            "SELECT id, b FROM t WHERE id IN (101, 102, 106) ORDER BY id;",
            "SELECT id, quote(tn), hex(tn) FROM t WHERE tn = 'nul' || char(0) || 'end' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn = char(9) || 'tab' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn = 'line' || char(10) || 'break' ORDER BY id;",
            "SELECT id, hex(tn) FROM t WHERE tn = char(0) ORDER BY id;",
            // Empty result, single row and multi-row output.
            "SELECT id FROM t WHERE n = 'no-such-number' ORDER BY id;",
            "SELECT 1;",
            "SELECT id, quote(s) FROM t WHERE id IN (1, 2, 3) ORDER BY id;",
            "SELECT id, n FROM t WHERE n >= 0 ORDER BY id;",
            // Invalid LIKE ESCAPE forms: both engines report status 1 and no stdout.
            "SELECT id FROM t WHERE s LIKE 'a%' ESCAPE char(0);",
            "SELECT id FROM t WHERE s LIKE 'a%' ESCAPE x'00';",
            "SELECT id FROM t WHERE s LIKE 'a%' ESCAPE 'ab';",
            "SELECT id FROM t WHERE s LIKE 'a%' ESCAPE '';",
            "SELECT 'a' LIKE 'a' ESCAPE char(0);",
            "SELECT 'a' LIKE 'a' ESCAPE x'00';",
            // Valid ESCAPE with custom char and NULL escape.
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'A!_B' ESCAPE '!' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'A\\_B' ESCAPE '\\' ORDER BY id;",
            "SELECT id, quote(tn) FROM t WHERE tn LIKE 'nul' ESCAPE NULL ORDER BY id;",
        ],
    );
}
