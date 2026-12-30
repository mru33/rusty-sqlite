//! Differential parity tests for scalar and vector table-scan prefilters
//! (commits b017b09 and 8075b9e) against the reference SQLite 3.55.0 CLI in
//! `no rust/sqlite3`.
//!
//! Every query is run against the oracle and against this CLI in both the
//! default (vector) mode and `RUSTY_VECTOR=off` (the scalar prefilter path),
//! comparing exact stdout bytes, stderr bytes and exit status. The fixture
//! covers NULLs, empty/all-NULL tables, mixed storage classes, TEXT/REAL/
//! NUMERIC affinity, embedded NULs, Unicode, every serial-width boundary,
//! defaults, generated columns, joins and aggregates.
//!
//! Additional tests exercise the public `Filter::prefilter` classification and
//! the public vector `TableScan` prefilter directly, and pin the scalar
//! `sqlite3_stmt_scanstatus` visit count so rows skipped by the prefilter are
//! still counted as visits.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use rusty_sqlite::{
    exec::{
        executor,
        vector::{
            BatchSource, ColumnLayout,
            filter::Filter,
            scan::{ScanSpec, TableScan},
        },
    },
    sql::{
        ast::{Expr, Statement},
        parser,
    },
    storage::{
        pager::Pager,
        record::{Affinity, Collation, Value},
    },
};

const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");
const TEMP_ROOT: &str = "/tmp/opencode";

const FIXTURE: &str = r"
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    i INTEGER,
    r REAL,
    s TEXT,
    n NUMERIC,
    b BLOB,
    mix,
    d INTEGER DEFAULT 99
);
INSERT INTO t(id, i, r, s, n, b, mix, d) VALUES
    (1, 0, 0.0, '', 0, x'', 0, 0),
    (2, 1, 1.0, 'a', 1, x'00', '1', 1),
    (3, -1, -1.5, 'abc', -1, x'01', 1.5, -1),
    (4, 127, 127.0, 'Alpha', 127, x'0102', x'01', 127),
    (5, -128, -128.0, 'alpha', -128, x'ff', NULL, -128),
    (6, 128, 128.5, 'row 1', 128, x'3132', 'abc', 128),
    (7, -129, -129.0, 'row 10', -129, x'', 127, -129),
    (8, 32767, 32767.0, 'row 1x', 32767, x'00', 32767, 32767),
    (9, -32768, -32768.0, 'ROW 1', -32768, x'abcd', -32768, -32768),
    (10, 32768, 32768.0, 'é', 32768, x'00', 'é', 32768),
    (11, 8388607, 8388607.0, '日本', 8388607, x'00', '日本', 8388607),
    (12, -8388608, -8388608.0, 'a' || char(0) || 'b', -8388608, x'00', 'nul' || char(0) || 'x', -8388608),
    (13, 8388608, 8388608.0, 'row 1' || char(0) || 'tail', 8388608, x'00', '😀', 8388608),
    (14, 2147483647, 2147483647.0, '😀', 2147483647, x'00', 2147483647, 2147483647),
    (15, -2147483648, -2147483648.0, ' beta ', -2147483648, x'00', -2147483648, -2147483648),
    (16, 2147483648, 2147483648.0, 'Beta', 2147483648, x'00', 2147483648, 2147483648),
    (17, 9223372036854775807, 9223372036854775807.0, 'beta', 9223372036854775807, x'00', 9223372036854775807, 9223372036854775807),
    (18, -9223372036854775808, -9223372036854775808.0, '100%', -9223372036854775808, x'00', -9223372036854775808, -9223372036854775808),
    (19, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
    (20, 'abc', 1.25, 42, 'abc', 'text', x'610062', 20),
    (21, '7x', 2.5, x'610062', '42', 42, 42, 21),
    (22, 2.5, 9007199254740993, 'AlphaBeta', '1e3', x'00ff', -1.25, 22),
    (23, x'2a', 9007199254740993.0, 42.0, 42.5, x'3432', 'blob', 23),
    (24, 7, 7.0, 'Alpha', 7, x'07', 7, 24),
    (25, 7, 7.0, 'Alpha', '7', x'07', '7', 25),
    (26, 42, 42.0, '42', '42', x'3432', '42', 26),
    (27, 2, 2.0, 'a_c', 2, x'02', 2, 27),
    (28, 3, 3.0, 'a%c', 3, x'03', 3, 28),
    (29, 15, 15.0, 'row 2', 15, x'0f', 15, 29);
INSERT INTO t(id, i, r, s, n, b, mix)
    VALUES (30, 7, 7.0, 'row 1', 7, x'07', 7);
INSERT INTO t(id, i, r, s, n, b, mix, d)
    VALUES (31, NULL, NULL, 'row 1', NULL, NULL, NULL, NULL);
CREATE TABLE empty(
    id INTEGER PRIMARY KEY,
    i INTEGER,
    r REAL,
    s TEXT,
    n NUMERIC,
    b BLOB,
    mix,
    d INTEGER DEFAULT 99
);
CREATE TABLE allnull(
    id INTEGER PRIMARY KEY,
    i INTEGER,
    r REAL,
    s TEXT,
    n NUMERIC,
    b BLOB,
    mix,
    d INTEGER DEFAULT 99
);
INSERT INTO allnull(id, i, r, s, n, b, mix, d) VALUES
    (1, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
    (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
    (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
CREATE TABLE gen(
    id INTEGER PRIMARY KEY,
    a INTEGER DEFAULT 10,
    b INTEGER GENERATED ALWAYS AS (a * 2) STORED,
    c TEXT DEFAULT 'dv',
    d INTEGER GENERATED ALWAYS AS (a + 1) VIRTUAL
);
INSERT INTO gen(id, a) VALUES (1, 5), (2, NULL), (3, -3);
INSERT INTO gen(id, a, c) VALUES (4, 7, 'x');
INSERT INTO gen(id, a, c) VALUES (5, 127, 'row 1');
CREATE TABLE j1(id INTEGER PRIMARY KEY, k INTEGER, i INTEGER, s TEXT);
INSERT INTO j1 VALUES
    (1, 1, 0, 'Alpha'),
    (2, 2, 7, 'alpha'),
    (3, 3, 127, 'row 1'),
    (4, NULL, -1, 'beta'),
    (5, 5, 42, NULL),
    (6, 2, 7, 'Beta'),
    (7, 8, NULL, 'row 10'),
    (8, 1, 128, 'ROW 1'),
    (9, 4, 32768, 'é'),
    (10, 0, 2, 'a_c');
CREATE TABLE j2(id INTEGER PRIMARY KEY, k INTEGER, i INTEGER, s TEXT);
INSERT INTO j2 VALUES
    (1, 1, 1, 'Alpha'),
    (2, 2, 2, 'ALPHA'),
    (3, 4, 3, 'zeta'),
    (4, NULL, 4, 'gamma'),
    (5, 2, 15, 'beta'),
    (6, 6, 6, 'theta'),
    (7, 1, 7, 'alpha '),
    (8, 3, 8, 'BETA'),
    (9, 0, 9, 'ETA'),
    (10, 7, 10, 'iota');
";

const SAFE_PREFILTER_QUERIES: &[&str] = &[
    // Integer comparisons in both operand orders.
    "SELECT id, i FROM t WHERE i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i != 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i <> 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i < 0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i <= 0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i > 127 ORDER BY id;",
    "SELECT id, i FROM t WHERE i >= 127 ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 = i ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 != i ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 < i ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 <= i ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 > i ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 >= i ORDER BY id;",
    "SELECT id, i FROM t WHERE i = -128 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = +128 ORDER BY id;",
    // Serial-width boundary values.
    "SELECT id, i FROM t WHERE i = 127 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 128 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = -129 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 32767 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 32768 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 8388607 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 8388608 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 2147483647 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 2147483648 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 9223372036854775807 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = -9223372036854775808 ORDER BY id;",
    "SELECT id, i FROM t WHERE i < -9223372036854775807 ORDER BY id;",
    "SELECT id, i FROM t WHERE i > 9223372036854775806 ORDER BY id;",
    "SELECT id, i FROM t WHERE i < -8388608 ORDER BY id;",
    // BETWEEN / NOT BETWEEN.
    "SELECT id, i FROM t WHERE i BETWEEN -128 AND 127 ORDER BY id;",
    "SELECT id, i FROM t WHERE i NOT BETWEEN -128 AND 127 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN 127 AND -128 ORDER BY id;",
    "SELECT id, i FROM t WHERE i NOT BETWEEN 127 AND -128 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN 0 AND 0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN -2147483648 AND 2147483647 ORDER BY id;",
    // ASCII LIKE prefix and exact matchers.
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'abc' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'Alpha' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'ROW 1%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '' ORDER BY id;",
    // Conjunctions, multiple columns, qualified and parenthesized terms.
    "SELECT id, i, s FROM t WHERE i > 0 AND i < 128 AND s LIKE 'row 1%' ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i BETWEEN -10 AND 30 AND s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, i, n, s FROM t WHERE i > 0 AND n >= 0 ORDER BY id;",
    "SELECT id, i, s FROM t WHERE t.i = 7 AND t.s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, i, s FROM t WHERE I = 7 AND S LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, i FROM t WHERE (i) = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE ((i)) BETWEEN 1 AND 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 AND TRUE ORDER BY id;",
    "SELECT id, i FROM t WHERE TRUE ORDER BY id LIMIT 3;",
    "SELECT id, i FROM t WHERE 7 = i AND 127 >= i ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i != -128 AND s LIKE 'Alpha%' ORDER BY id;",
    // Default, rowid-alias and rowid-range columns mixed with safe terms.
    "SELECT id, i FROM t WHERE i = 7 AND d = 99 ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i = 7 AND id > 0 ORDER BY id;",
    "SELECT id, i, s FROM t WHERE id BETWEEN 5 AND 15 AND i > 0 ORDER BY id;",
    // Scan-order (no ORDER BY) parity for rows rejected by the prefilter.
    "SELECT id, i FROM t WHERE i BETWEEN 1 AND 10;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%';",
    "SELECT id FROM t WHERE i = 7;",
];

const UNSAFE_PREDICATE_QUERIES: &[&str] = &[
    // OR, NOT, IN, IS / IS NULL.
    "SELECT id, i FROM t WHERE i = 7 OR i = 127 ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i = 7 OR s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, i FROM t WHERE NOT (i = 7) ORDER BY id;",
    "SELECT id, i FROM t WHERE NOT i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE NOT (i BETWEEN 1 AND 5) ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i = 7 AND NOT (s LIKE 'a%') ORDER BY id;",
    "SELECT id, i FROM t WHERE i IN (0, 1, -1, 127) ORDER BY id;",
    "SELECT id, i FROM t WHERE i NOT IN (0, 1, -1) ORDER BY id;",
    "SELECT id, s FROM t WHERE s IN ('a', 'abc', 'Alpha') ORDER BY id;",
    "SELECT id, i FROM t WHERE i IN (1, NULL) ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS NOT NULL ORDER BY id;",
    "SELECT id, s FROM t WHERE s IS NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS NOT 7 ORDER BY id;",
    "SELECT id, s FROM t WHERE NULL IS s ORDER BY id;",
    // Float, string, BLOB and NULL literals.
    "SELECT id, i FROM t WHERE i = 7.0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i >= 1.5 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN 1.0 AND 128.0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = '7' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 'abc' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = ' 7 ' ORDER BY id;",
    "SELECT id, s FROM t WHERE s = 'Alpha' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 1000000 OR i < -1000000 ORDER BY id;",
    "SELECT id, b FROM t WHERE b = x'3132' ORDER BY id;",
    "SELECT id, b FROM t WHERE b = x'00' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = x'2a' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i != NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE NULL = i ORDER BY id;",
    // LIKE with ESCAPE, wildcard in a non-prefix position, non-ASCII, NUL.
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' ESCAPE '\\' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '100!%' ESCAPE '!' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' ESCAPE NULL ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '%1%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '_row%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '_' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'a_c' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'a%c' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'é%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE char(0) OR s LIKE '%' || char(0) || '%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' COLLATE NOCASE ORDER BY id;",
    // Expressions, functions, rowid aliases and COLLATE wrappers.
    "SELECT id, i FROM t WHERE i + 1 > 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE abs(i + 1) = 8 ORDER BY id;",
    "SELECT id, i FROM t WHERE coalesce(i, 0) = 0 ORDER BY id;",
    "SELECT id, s FROM t WHERE lower(s) LIKE 'alpha%' ORDER BY id;",
    "SELECT id, i FROM t WHERE typeof(i) = 'integer' ORDER BY id;",
    "SELECT id, i FROM t WHERE i * 2 = 14 ORDER BY id;",
    "SELECT id, i FROM t WHERE -i = -7 ORDER BY id;",
    "SELECT id, i FROM t WHERE rowid = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE _rowid_ = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE oid = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE id = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE rowid > 20 AND i > 0 ORDER BY id;",
    "SELECT id, s FROM t WHERE s COLLATE NOCASE = 'Alpha' COLLATE NOCASE ORDER BY id;",
    "SELECT id, i FROM t WHERE i COLLATE NOCASE = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 COLLATE NOCASE ORDER BY id;",
    "SELECT id, s FROM t WHERE s COLLATE NOCASE LIKE 'row 1%' ORDER BY id;",
    // Mixed storage classes.
    "SELECT id, mix FROM t WHERE mix = 1.5 ORDER BY id;",
    "SELECT id, mix FROM t WHERE mix = 'abc' ORDER BY id;",
    "SELECT id, mix FROM t WHERE mix = x'01' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 2.5 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 'abc' OR i = x'2a' ORDER BY id;",
    // TEXT / REAL / NUMERIC affinity coercion.
    "SELECT id, s FROM t WHERE s = 42 ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 42 ORDER BY id;",
    "SELECT id, r FROM t WHERE r = 7 ORDER BY id;",
    "SELECT id, r FROM t WHERE r < 9007199254740993 ORDER BY id;",
    "SELECT id, r FROM t WHERE r = 9007199254740992 ORDER BY id;",
    "SELECT id, r FROM t WHERE r = 9007199254740993.0 ORDER BY id;",
    "SELECT id, r FROM t WHERE r LIKE '7%' ORDER BY id;",
    "SELECT id, n, typeof(n) FROM t WHERE n = '42' ORDER BY id;",
    "SELECT id, n, typeof(n) FROM t WHERE n = 42.0 ORDER BY id;",
    "SELECT id, n, typeof(n) FROM t WHERE n = 42.5 ORDER BY id;",
    "SELECT id, n FROM t WHERE n LIKE 'row 1%' ORDER BY id;",
    "SELECT id, n, typeof(n) FROM t WHERE n = 1000 ORDER BY id;",
    "SELECT id, n, typeof(n) FROM t WHERE n = '1e3' ORDER BY id;",
    // Defaults, generated columns and subqueries.
    "SELECT id, d FROM t WHERE d = 99 ORDER BY id;",
    "SELECT id, d FROM t WHERE d IS NULL ORDER BY id;",
    "SELECT id, a, b, c, d FROM gen WHERE a > 0 ORDER BY id;",
    "SELECT id, a, b, c, d FROM gen WHERE b > 0 ORDER BY id;",
    "SELECT id, a, b, c, d FROM gen WHERE d = 6 ORDER BY id;",
    "SELECT id, a, b, c, d FROM gen WHERE c = 'dv' ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN -5 AND 5 AND i IS NOT NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i IN (SELECT k FROM j2) ORDER BY id;",
    "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM j2 WHERE j2.k = t.i) ORDER BY id;",
];

const SHAPE_QUERIES: &[&str] = &[
    // Projections, WHERE, ORDER BY, LIMIT/OFFSET.
    "SELECT id, i, s FROM t WHERE i = 7 ORDER BY id;",
    "SELECT s, i, r FROM t WHERE i BETWEEN 1 AND 127 ORDER BY id;",
    "SELECT * FROM t WHERE i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i > 0 ORDER BY i, id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' ORDER BY s, id;",
    "SELECT id, i FROM t WHERE i > 0 ORDER BY i DESC, id ASC;",
    "SELECT id, i FROM t WHERE i > 0 ORDER BY i, id LIMIT 5 OFFSET 2;",
    "SELECT id FROM t WHERE s LIKE 'row 1%' ORDER BY id LIMIT 2 OFFSET 1;",
    // GROUP BY and aggregates.
    "SELECT i, count(*) FROM t WHERE i > 0 GROUP BY i ORDER BY i;",
    "SELECT s, count(*), min(i), max(i), sum(i) FROM t WHERE i BETWEEN -128 AND 32768 GROUP BY s ORDER BY s, count(*);",
    "SELECT count(*) FROM t WHERE i > 0;",
    "SELECT count(*), sum(i), min(i), max(i), avg(i), total(i) FROM t WHERE i BETWEEN -128 AND 127;",
    "SELECT count(*) FROM t WHERE s LIKE 'row 1%';",
    // Joins.
    "SELECT j1.id, j2.id, j1.i, j2.s FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.i > 0 ORDER BY j1.id, j2.id;",
    "SELECT count(*) FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.i > 0 AND j2.s LIKE 'row 1%';",
    "SELECT j1.s, count(*) FROM j1 JOIN j2 ON j1.k = j2.k WHERE j1.i BETWEEN 0 AND 100 GROUP BY j1.s ORDER BY j1.s;",
    "SELECT j1.id, j2.id FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.i > 0 ORDER BY j1.id, j2.id;",
    // Empty and all-NULL tables.
    "SELECT count(*) FROM empty WHERE i > 0;",
    "SELECT id, i FROM empty WHERE i = 1 ORDER BY id;",
    "SELECT count(*), sum(i) FROM empty WHERE s LIKE 'a%';",
    "SELECT id, i FROM allnull WHERE i = 1 ORDER BY id;",
    "SELECT id, i FROM allnull WHERE i IS NULL ORDER BY id;",
    "SELECT count(*) FROM allnull WHERE s LIKE 'a%';",
    "SELECT id FROM allnull WHERE i BETWEEN -5 AND 5 ORDER BY id;",
];

const ERROR_QUERIES: &[&str] = &[
    "SELECT id FROM t WHERE i = 2 AND abs(-9223372036854775808) > 0;",
    "SELECT id FROM t WHERE abs(-9223372036854775808) > 0 AND i = 2;",
    "SELECT id FROM t WHERE i = 1000000 AND abs(-9223372036854775808) > 0;",
    "SELECT id FROM t WHERE i = 1000000 AND (abs(-9223372036854775808) > 0);",
    "SELECT abs(-9223372036854775808);",
    "SELECT id, i FROM t WHERE abs(i) = 7 ORDER BY id;",
];

#[derive(Debug, PartialEq, Eq)]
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

struct TempDb {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn empty_temp_db(name: &str) -> TempDb {
    let dir = Path::new(TEMP_ROOT).join(format!(
        "rusty-sqlite-prefilter-scan-parity-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("fixture.db");
    TempDb { dir, db }
}

fn run_cli(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command.current_dir(REPO_ROOT).arg(db).arg(sql);
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

fn run_script(program: &str, db: &Path, script: &str, vector_env: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command.current_dir(REPO_ROOT).arg(db);
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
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
        .write_all(script.as_bytes())
        .expect("failed to write SQL to stdin");
    Outcome::from_output(
        child
            .wait_with_output()
            .expect("failed to wait for the CLI"),
    )
}

fn describe_outcome(outcome: &Outcome) -> String {
    format!(
        "exit={:?} stdout={:?} stderr={:?}",
        outcome.code,
        String::from_utf8_lossy(&outcome.stdout),
        String::from_utf8_lossy(&outcome.stderr),
    )
}

fn fixture(name: &str) -> TempDb {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let temp = empty_temp_db(name);
    let outcome = run_script(REFERENCE_SHELL, &temp.db, FIXTURE, None);
    assert_eq!(
        outcome.code,
        Some(0),
        "failed to create fixture `{name}`: {}",
        describe_outcome(&outcome)
    );
    assert!(
        outcome.stderr.is_empty(),
        "unexpected stderr while creating fixture `{name}`: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    temp
}

fn check_queries(label: &str, db: &Path, queries: &[&str], require_oracle_success: bool) {
    let mut failures = Vec::new();
    for &query in queries {
        let expected = run_cli(REFERENCE_SHELL, db, query, None);
        if require_oracle_success && expected.code != Some(0) {
            failures.push(format!(
                "query: {query}\n  oracle unexpectedly failed: {}",
                describe_outcome(&expected)
            ));
            continue;
        }
        for (mode, vector_env) in [("default", None), ("RUSTY_VECTOR=off", Some("off"))] {
            let actual = run_cli(OURS, db, query, vector_env);
            if actual != expected {
                failures.push(format!(
                    "query: {query}\nmode: {mode}\nexpected (oracle): {}\nactual: {}",
                    describe_outcome(&expected),
                    describe_outcome(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: prefilter scan parity mismatches:\n{}",
        failures.join("\n\n")
    );
}

fn parse_filter(sql: &str) -> Expr {
    let statement = parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}"))
        .unwrap_or_else(|error| panic!("failed to parse filter `{sql}`: {error:?}"));
    let Statement::Select(select) = statement else {
        panic!("expected SELECT for `{sql}`");
    };
    select
        .filter
        .unwrap_or_else(|| panic!("expected WHERE clause for `{sql}`"))
}

fn table_layout() -> ColumnLayout {
    ColumnLayout {
        table: "t".to_owned(),
        columns: ["id", "i", "r", "s", "n", "b", "mix", "d"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        collations: vec![Collation::Binary; 8],
        affinities: vec![
            Affinity::Integer,
            Affinity::Integer,
            Affinity::Real,
            Affinity::Text,
            Affinity::Numeric,
            Affinity::Blob,
            Affinity::Blob,
            Affinity::Integer,
        ],
        has_rowid: true,
    }
}

fn table_root(pager: &mut Pager) -> u32 {
    let result = executor::execute_all(
        pager,
        "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = 't';",
    )
    .expect("rootpage query failed");
    let value = result
        .first()
        .and_then(|result| result.rows.first())
        .and_then(|row| row.first())
        .cloned();
    match value {
        Some(Value::Integer(root)) => u32::try_from(root).expect("rootpage fits in u32"),
        other => panic!("unexpected rootpage result: {other:?}"),
    }
}

#[test]
fn safe_prefilter_predicates_match_oracle_in_both_modes() {
    let temp = fixture("safe");
    check_queries(
        "safe prefilter predicates",
        &temp.db,
        SAFE_PREFILTER_QUERIES,
        true,
    );
}

#[test]
fn unsafe_predicates_match_oracle_in_both_modes() {
    let temp = fixture("unsafe");
    check_queries(
        "unsafe predicates",
        &temp.db,
        UNSAFE_PREDICATE_QUERIES,
        true,
    );
}

#[test]
fn edge_values_tables_and_query_shapes_match_oracle_in_both_modes() {
    let temp = fixture("shapes");
    check_queries(
        "edge values and query shapes",
        &temp.db,
        SHAPE_QUERIES,
        true,
    );
}

#[test]
fn error_behavior_matches_oracle_in_both_modes() {
    let temp = fixture("errors");
    check_queries("error behavior", &temp.db, ERROR_QUERIES, false);
}

#[test]
fn filter_prefilter_compiles_only_the_safe_subset() {
    let layout = table_layout();
    let safe = [
        "i = 7",
        "i != 7",
        "i <> 7",
        "i < 0",
        "i <= 0",
        "i > 127",
        "i >= 127",
        "7 = i",
        "7 < i",
        "i BETWEEN -128 AND 127",
        "i NOT BETWEEN -128 AND 127",
        "s LIKE 'row 1%'",
        "s LIKE 'Alpha'",
        "i = 7 AND s LIKE 'Alpha%'",
        "i > 0 AND i < 128",
        "s LIKE 'row 1%' AND i >= 0",
        "n = 7",
        "n BETWEEN 1 AND 128",
        "n LIKE 'row 1%'",
        "mix = 7",
        "mix LIKE 'A%'",
        "i = 7 AND TRUE",
        "(i = 7)",
    ];
    for sql in safe {
        let filter = Filter::compile(&parse_filter(sql), &layout);
        let prefilter = filter.prefilter(&layout);
        assert!(
            prefilter.as_ref().is_some_and(|prefilter| !prefilter.is_empty()),
            "expected a non-empty prefilter for safe predicate `{sql}`"
        );
    }

    let unsafe_predicates = [
        "i = 7 OR i = 127",
        "NOT (i = 7)",
        "i NOT LIKE 'row 1%'",
        "i IN (1, 2)",
        "i NOT IN (1, 2)",
        "i IS NULL",
        "i IS NOT NULL",
        "i IS 7",
        "i IS NOT 7",
        "i = 7.0",
        "i BETWEEN 1.0 AND 2.0",
        "i = '7'",
        "i = x'07'",
        "i = NULL",
        "s = 'Alpha'",
        "s = 7",
        "r = 7",
        "r LIKE '7%'",
        "r BETWEEN 1 AND 2",
        "i = 7 AND r = 7",
        "i = 7 AND i = 8.0",
        "s LIKE 'row 1%' ESCAPE '\\'",
        "s LIKE 'row 1%' ESCAPE NULL",
        "s LIKE '%1%'",
        "s LIKE 'a_c'",
        "s LIKE 'a%c'",
        "s LIKE 'é'",
        "s LIKE 'a\0b'",
        "s LIKE 'a' || char(0) || 'b'",
        "i + 1 > 7",
        "abs(i) = 7",
        "coalesce(i, 0) = 0",
        "lower(s) LIKE 'alpha%'",
        "i COLLATE NOCASE = 7",
        "i = 7 COLLATE NOCASE",
        "s COLLATE NOCASE LIKE 'row 1%'",
        "i = 7 AND i IS NOT NULL",
        "i = 7 AND s = 'Alpha'",
        "rowid = 7",
        "_rowid_ = 7",
        "oid = 7",
        "i = 7 AND rowid > 0",
    ];
    for sql in unsafe_predicates {
        let filter = Filter::compile(&parse_filter(sql), &layout);
        assert!(
            filter.prefilter(&layout).is_none(),
            "expected no prefilter for unsafe predicate `{sql}`"
        );
    }
}

#[test]
fn vector_table_scan_prefilter_matches_query_results() {
    let temp = fixture("vector-scan");
    for predicate in [
        "i = 7",
        "i BETWEEN -128 AND 127 AND s LIKE 'Alpha%'",
        "s LIKE 'row 1%'",
        "i = 1000000",
    ] {
        let mut pager = Pager::open_rw(&temp.db).expect("failed to open fixture");
        let root = table_root(&mut pager);
        let layout = table_layout();
        let filter = Filter::compile(&parse_filter(predicate), &layout);
        let prefilter = filter
            .prefilter(&layout)
            .unwrap_or_else(|| panic!("expected prefilter for `{predicate}`"));
        assert!(!prefilter.is_empty());

        let expected = executor::execute_all(
            &mut pager,
            &format!(
                "SELECT id, i, r, s, n, b, mix, d FROM t WHERE {predicate} ORDER BY id;"
            ),
        )
        .expect("query failed");
        let expected_rows = expected[0].rows.clone();

        let mut spec = ScanSpec::new(root, 8);
        spec.name = "t".to_owned();
        spec.alias_indices = vec![0];
        spec.affinities = layout.affinities.clone();
        spec.defaults = vec![(7, Value::Integer(99))];
        spec.batch_rows = 3;
        spec.prefilter = Some(prefilter);

        let mut scan = TableScan::new(spec);
        let mut actual_rows = Vec::new();
        while let Some(batch) = scan.next_batch(&mut pager).expect("scan failed") {
            let filtered = filter.apply(&batch, &layout).expect("filter failed");
            actual_rows.extend(filtered.rows());
        }
        assert_eq!(
            actual_rows, expected_rows,
            "vector prefilter mismatch for `{predicate}`"
        );
    }
}

#[test]
fn vector_table_scan_prefilter_respects_decode_mask_and_defaults() {
    let temp = fixture("vector-scan-mask");
    let mut pager = Pager::open_rw(&temp.db).expect("failed to open fixture");
    let root = table_root(&mut pager);
    let layout = table_layout();
    let predicate = "i = 7 AND s LIKE 'row 1%'";
    let filter = Filter::compile(&parse_filter(predicate), &layout);
    let prefilter = filter
        .prefilter(&layout)
        .expect("expected prefilter for safe predicate");

    let expected = executor::execute_all(
        &mut pager,
        &format!("SELECT i, s, d FROM t WHERE {predicate} ORDER BY id;"),
    )
    .expect("query failed");
    let expected_rows = expected[0].rows.clone();

    let mut spec = ScanSpec::new(root, 8);
    spec.name = "t".to_owned();
    spec.alias_indices = vec![0];
    spec.affinities = layout.affinities.clone();
    spec.defaults = vec![(7, Value::Integer(99))];
    spec.decode_columns = Some(vec![1, 3, 7]);
    spec.batch_rows = 2;
    spec.prefilter = Some(prefilter);

    let mut scan = TableScan::new(spec);
    let mut actual_rows = Vec::new();
    while let Some(batch) = scan.next_batch(&mut pager).expect("scan failed") {
        let filtered = filter.apply(&batch, &layout).expect("filter failed");
        for logical in 0..filtered.len() {
            let row = filtered.row(logical).expect("row in range");
            actual_rows.push(vec![row[1].clone(), row[3].clone(), row[7].clone()]);
        }
    }
    assert_eq!(actual_rows, expected_rows);
}

#[test]
fn scalar_scanstats_counts_visited_rows_including_prefilter_skips() {
    let temp = fixture("scanstats");
    let mut pager = Pager::open_rw(&temp.db).expect("failed to open fixture");

    // DISTINCT forces the scalar scan path without mutating the process env.
    pager.reset_scan_stats();
    let result = executor::execute(&mut pager, "SELECT DISTINCT id FROM t WHERE i = 1000000;")
        .expect("query failed");
    assert_eq!(result.rows, [] as [std::vec::Vec<rusty_sqlite::storage::record::Value>; 0]);
    let stat = pager
        .scan_stats()
        .iter()
        .find(|stat| stat.name == "t")
        .unwrap_or_else(|| panic!("no scan stat for t: {:?}", pager.scan_stats()));
    assert_eq!(
        stat.n_visit,
        31,
        "prefilter-skipped rows must still count as visits"
    );

    pager.reset_scan_stats();
    let result = executor::execute(
        &mut pager,
        "SELECT DISTINCT id FROM t WHERE i = 7 ORDER BY id;",
    )
    .expect("query failed");
    assert_eq!(result.rows.len(), 3);
    let stat = pager
        .scan_stats()
        .iter()
        .find(|stat| stat.name == "t")
        .unwrap_or_else(|| panic!("no scan stat for t: {:?}", pager.scan_stats()));
    assert_eq!(
        stat.n_visit,
        31,
        "partially matching scan still visits every row"
    );
}

#[test]
fn dot_scanstats_does_not_change_query_output() {
    let temp = fixture("dot-scanstats");
    for query in [
        "SELECT id, i FROM t WHERE i = 7 ORDER BY id;",
        "SELECT id, s FROM t WHERE s LIKE 'row 1%' ORDER BY id;",
        "SELECT id, i FROM t WHERE i = 7 OR i = 127 ORDER BY id;",
    ] {
        let expected = run_cli(REFERENCE_SHELL, &temp.db, query, None);
        assert_eq!(
            expected.code,
            Some(0),
            "oracle failed for `{query}`: {}",
            describe_outcome(&expected)
        );
        for (mode, vector_env) in [("default", None), ("RUSTY_VECTOR=off", Some("off"))] {
            for dot in [".scanstats on", ".scanstats est", ".scanstats off"] {
                let script = format!("{dot}\n{query}\n");
                let actual = run_script(OURS, &temp.db, &script, vector_env);
                assert_eq!(
                    actual,
                    expected,
                    "dot command `{dot}` changed output for `{query}` in {mode}"
                );
            }
        }
    }
}

#[test]
fn invalid_utf8_error_is_not_hidden_by_prefilter() {
    let temp = empty_temp_db("badutf");
    let setup = "CREATE TABLE badutf(id INTEGER PRIMARY KEY, i INTEGER, s TEXT); \
                 INSERT INTO badutf VALUES \
                 (1, 1, CAST(x'80' AS TEXT)), (2, 2, 'ok');";
    let setup_outcome = run_cli(REFERENCE_SHELL, &temp.db, setup, None);
    assert_eq!(
        setup_outcome.code,
        Some(0),
        "failed to create badutf fixture: {}",
        describe_outcome(&setup_outcome)
    );

    // The oracle reads the raw bytes; our engine rejects invalid UTF-8 text on
    // read by design (see tests/encoding.rs). Both of our modes must reject it
    // identically, including when the prefilter skips the bad row.
    let oracle_plain = run_cli(REFERENCE_SHELL, &temp.db, "SELECT id FROM badutf ORDER BY id;", None);
    assert_eq!(oracle_plain.code, Some(0));
    assert_eq!(oracle_plain.stdout, b"1\n2\n");

    let non_text_query = "SELECT id FROM badutf WHERE i = 2 ORDER BY id;";
    let expected = run_cli(REFERENCE_SHELL, &temp.db, non_text_query, None);
    for (mode, vector_env) in [("default", None), ("RUSTY_VECTOR=off", Some("off"))] {
        let actual = run_cli(OURS, &temp.db, non_text_query, vector_env);
        assert_eq!(
            actual, expected,
            "non-text projection mismatch in {mode}: {}",
            describe_outcome(&actual)
        );
    }

    for query in [
        "SELECT id, s FROM badutf WHERE i = 1 ORDER BY id;",
        "SELECT id, s FROM badutf WHERE i = 2 ORDER BY id;",
        "SELECT id, s FROM badutf WHERE i = 2 AND s LIKE 'ok%' ORDER BY id;",
        "SELECT id, s FROM badutf WHERE i = 1 AND s LIKE 'ok%' ORDER BY id;",
    ] {
        let default = run_cli(OURS, &temp.db, query, None);
        let scalar = run_cli(OURS, &temp.db, query, Some("off"));
        assert_eq!(
            default, scalar,
            "invalid UTF-8 error differs between modes for `{query}`"
        );
        assert_eq!(
            default.code,
            Some(1),
            "expected failure for `{query}`: {}",
            describe_outcome(&default)
        );
        assert!(
            default.stdout.is_empty(),
            "unexpected stdout for `{query}`: {:?}",
            default.stdout
        );
        assert!(
            String::from_utf8_lossy(&default.stderr).contains("non-UTF-8 text"),
            "expected non-UTF-8 text error for `{query}`, got: {}",
            describe_outcome(&default)
        );
    }
}
