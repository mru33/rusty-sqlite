//! Differential parity tests for the vector scan prefilter wiring in
//! `src/exec/query/select.rs::vector_input` (commit 4a09863, "Specialize fused
//! join count and wire scan prefilters") against the reference SQLite 3.55.0
//! CLI in `no rust/sqlite3`.
//!
//! Every query is executed through both CLIs against the same fixture
//! database and exact stdout bytes, stderr bytes and exit status are compared.
//! Our CLI runs with `RUSTY_VECTOR` unset (default), `on`, and `off` so the
//! vector prefilter path, an explicit vector enable, and the scalar fallback
//! are all checked against the oracle.
//!
//! Coverage:
//! * predicates where the prefilter is safe: integer comparisons in both
//!   operand orders, `BETWEEN`/`NOT BETWEEN`, ASCII `LIKE` prefix/exact,
//!   `AND` conjunctions, multiple columns, wildcard and explicit projections,
//!   aggregates, `ORDER BY ... LIMIT`, and the vector join-aggregate path
//! * predicates that must skip the prefilter or fall back without losing rows:
//!   the `INTEGER PRIMARY KEY` rowid alias, pseudo-rowids, default-filled
//!   columns, generated `STORED`/`VIRTUAL` columns, `USING`/`NATURAL` merged
//!   keys, `TEXT`/`REAL`/`NUMERIC` affinity coercions, `OR`, `NOT`, `IN`,
//!   `IS`/`IS NULL`, expressions, float/string/BLOB/NULL literals, `LIKE`
//!   with `ESCAPE`/wildcards/non-ASCII, table and column aliases, and outer
//!   joins/subqueries
//! * fixtures with defaults, `ALTER TABLE ADD COLUMN` defaults, REAL
//!   affinity, generated columns, a rowid alias, NULL/empty values, all-NULL
//!   rows and an empty table
//! * `.scanstats on` / `.scanstats est` do not change query output, and the
//!   public pager scan statistics report sensible visited row counts for rows
//!   rejected by a prefilter
//! * errors are never hidden by the prefilter
//!
//! Each test owns a fresh database under `/tmp/opencode` seeded by the oracle
//! and removes it on drop.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");
const TEMP_ROOT: &str = "/tmp/opencode";

/// Number of rows in table `t` in [`FIXTURE`].
const T_ROWS: i64 = 29;

const VECTOR_MODES: [(&str, Option<&str>); 3] = [
    ("default", None),
    ("on", Some("on")),
    ("off", Some("off")),
];

const FIXTURE: &str = r#"
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    i INTEGER,
    r REAL,
    s TEXT,
    n NUMERIC,
    b BLOB,
    d INTEGER DEFAULT 77,
    extra TEXT
);
INSERT INTO t(id, i, r, s, n, b, d, extra) VALUES
 (1, 0, 0.0, '', 0, x'', 0, 'zero'),
 (2, 1, 1.0, 'a', 1, x'00', 1, 'one'),
 (3, -1, -1.5, 'abc', -1, x'01', -1, 'neg'),
 (4, 7, 7.0, 'Alpha', 7, x'07', 7, 'seven'),
 (5, 7, 7.5, 'alpha', '7', x'07', 77, 'seven-text'),
 (6, 8, 8.0, 'alphabeta', 7.5, x'08', 77, 'eight'),
 (7, 10, 10.0, 'row 1', 10, x'3132', 77, NULL),
 (8, 20, 20.0, 'row 10', 20, x'10', 77, 'row'),
 (9, 100, 100.0, 'ROW 1', '1e2', x'64', 100, 'HUNDRED'),
 (10, 127, 127.0, 'beta', 127, x'7f', 127, ''),
 (11, -128, -128.0, 'beta ', -128, x'80', -128, 'beta '),
 (12, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
 (13, 'abc', 1.25, '42', 'abc', 'text', 77, 'bad-i'),
 (14, '', 2.5, '', '', '', 77, 'empty-i'),
 (15, '7', 3.5, 'A_B', '7.5', x'4142', 77, 'text-7'),
 (16, 7, 4.5, 'a%b', 1, x'25', 77, 'percent'),
 (17, 7, 5.5, 'a_b', 2, x'5f', 77, 'underscore'),
 (18, 3, 6.5, '100%', 3, x'31', 77, 'hundred-pct'),
 (19, 4, 7.0, 'é', 4, x'c3a9', 77, 'unicode'),
 (20, 5, 8.5, 'x' || char(0) || 'y', 5, x'', 77, 'nul'),
 (21, 42, 42.0, '42', '42', x'3432', 42, 'answer'),
 (22, -129, 9007199254740993.0, '', 42.5, x'01', -129, NULL),
 (23, 9223372036854775807, 9223372036854775807.0, '7', 9223372036854775807, x'07', 77, 'max'),
 (24, -9223372036854775808, -9223372036854775808.0, '7', -9223372036854775808, x'07', 77, 'min'),
 (25, 2, 2.0, 'AlphaBeta', 2, x'02', 77, 'mixed'),
 (26, 6, 6.0, '7', 6, x'07', 77, 'str7'),
 (27, 9, 9.0, 'row 1' || char(0) || 'tail', 9, x'09', 77, 'nul-prefix'),
 (28, 7, 7.0, 'ALPHA', 7, x'07', 77, 'upper');
INSERT INTO t(id) VALUES (29);
CREATE TABLE empty(
    id INTEGER PRIMARY KEY,
    i INTEGER,
    r REAL,
    s TEXT,
    n NUMERIC,
    b BLOB,
    d INTEGER DEFAULT 77,
    extra TEXT
);
CREATE TABLE allnull(
    id INTEGER PRIMARY KEY,
    i INTEGER,
    r REAL,
    s TEXT,
    n NUMERIC,
    b BLOB,
    d INTEGER DEFAULT 77,
    extra TEXT
);
INSERT INTO allnull VALUES
 (1, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
 (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
 (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
CREATE TABLE alt(a INTEGER, b TEXT);
INSERT INTO alt VALUES (1, 'one'), (7, 'Alpha'), (8, 'alpha'), (NULL, NULL), (77, 'seven');
ALTER TABLE alt ADD COLUMN c INTEGER DEFAULT 77;
CREATE TABLE gen(
    id INTEGER PRIMARY KEY,
    a INTEGER,
    b INTEGER GENERATED ALWAYS AS (a * 2) STORED,
    c TEXT GENERATED ALWAYS AS (coalesce(a, 'n') || '-v') VIRTUAL,
    s TEXT DEFAULT 'dv'
);
INSERT INTO gen(id, a, s) VALUES (1, 7, 'Alpha'), (2, 8, 'beta'), (3, NULL, NULL), (4, 0, '');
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
 (10, 0, 2, 'a_b');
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
CREATE TABLE n1(k INTEGER, a INTEGER);
INSERT INTO n1 VALUES (1, 10), (2, 20), (2, 21), (3, 30), (NULL, 40), (4, 41);
CREATE TABLE n2(k INTEGER, b INTEGER);
INSERT INTO n2 VALUES (1, 100), (2, 200), (2, 201), (5, 500), (NULL, 600), (4, 401);
"#;

const SAFE_PREFILTER_QUERIES: &[&str] = &[
    // INTEGER comparisons and projections (wildcard, explicit, predicate
    // column omitted from the projection, aliases and qualified names).
    "SELECT * FROM t WHERE i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 ORDER BY id;",
    "SELECT id, s FROM t WHERE i = 7 ORDER BY id;",
    "SELECT i FROM t WHERE i = 7 ORDER BY id;",
    "SELECT id FROM t WHERE i = 7 ORDER BY id;",
    "SELECT i AS val, extra FROM t WHERE i = 7 ORDER BY id;",
    "SELECT t.id, t.i FROM t WHERE t.i = 7 ORDER BY t.id;",
    "SELECT tt.id, tt.i AS alias FROM t AS tt WHERE tt.i = 7 ORDER BY tt.id;",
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
    "SELECT id, i FROM t WHERE i = -129 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 9223372036854775807 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = -9223372036854775808 ORDER BY id;",
    // BETWEEN / NOT BETWEEN including inverted and zero-width bounds.
    "SELECT id, i FROM t WHERE i BETWEEN 1 AND 10 ORDER BY id;",
    "SELECT id, i FROM t WHERE i NOT BETWEEN 1 AND 10 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN 10 AND 1 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN 0 AND 0 ORDER BY id;",
    // ASCII LIKE exact/prefix, case folding and repeated `%`.
    "SELECT id, s FROM t WHERE s LIKE 'Alpha' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'alpha' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'ALPHA' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'alpha%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'A%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s NOT LIKE 'a%' ORDER BY id;",
    // AND conjunctions and predicates spanning multiple columns.
    "SELECT id, i, s FROM t WHERE i = 7 AND i >= 7 ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i BETWEEN 1 AND 10 AND s LIKE 'a%' ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i >= 0 AND s LIKE 'row%' ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i = 7 AND s LIKE 'alpha%' AND n = 7 ORDER BY id;",
    "SELECT id, i, s FROM t WHERE i = 7 AND TRUE ORDER BY id;",
    // NUMERIC and BLOB affinities stay comparable as integers.
    "SELECT id, n FROM t WHERE n = 7 ORDER BY id;",
    "SELECT id, n FROM t WHERE n BETWEEN 1 AND 10 ORDER BY id;",
    "SELECT id, n, s FROM t WHERE n = 7 AND s LIKE 'alpha%' ORDER BY id;",
    "SELECT id, b FROM t WHERE b = 7 ORDER BY id;",
    "SELECT id, b FROM t WHERE b BETWEEN 0 AND 100 ORDER BY id;",
    "SELECT id, quote(b) FROM t WHERE b LIKE 'A%' ORDER BY id;",
    // Aggregates, ORDER BY/LIMIT/OFFSET and the vector join aggregate path.
    "SELECT count(*) FROM t WHERE i = 7;",
    "SELECT count(*) FROM t WHERE s LIKE 'row 1%';",
    "SELECT i, count(*) FROM t WHERE i BETWEEN 1 AND 10 GROUP BY i ORDER BY i;",
    "SELECT count(*), sum(i) FROM t WHERE s LIKE 'row%';",
    "SELECT id, i FROM t WHERE i >= 0 ORDER BY i, id LIMIT 5 OFFSET 2;",
    "SELECT id, s FROM t WHERE s LIKE 'a%' ORDER BY id LIMIT 3;",
    "SELECT i AS x, count(*) FROM t WHERE i = 7 GROUP BY x ORDER BY x;",
    "SELECT i AS x FROM t WHERE i = 7 ORDER BY id LIMIT 5;",
    "SELECT count(*) FROM j1 JOIN j2 ON j1.k = j2.id WHERE j1.i = 7;",
    "SELECT count(*) FROM j1 JOIN j2 ON j1.k = j2.id WHERE j1.i BETWEEN 1 AND 100 AND j1.s LIKE 'a%';",
    "SELECT count(*) FROM j1 JOIN j2 ON j1.k = j2.id WHERE j1.i = 1000000;",
    // Empty and all-NULL tables.
    "SELECT count(*) FROM empty WHERE i = 7;",
    "SELECT id, i FROM empty WHERE i = 7 ORDER BY id;",
    "SELECT count(*) FROM allnull WHERE i = 7;",
    "SELECT id, i FROM allnull WHERE i = 7 ORDER BY id;",
    "SELECT count(*) FROM allnull WHERE s LIKE 'a%';",
];

const UNSAFE_OR_FALLBACK_QUERIES: &[&str] = &[
    // Rowid alias column and pseudo-rowids as predicates.
    "SELECT id, i FROM t WHERE id = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE id BETWEEN 3 AND 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE 7 = id ORDER BY id;",
    "SELECT id, i FROM t WHERE id LIKE '7%' ORDER BY id;",
    "SELECT id, i FROM t WHERE rowid = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE _rowid_ = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE oid = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE id = 7 AND i >= 0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 AND rowid > 0 ORDER BY id;",
    // Default-filled columns, both CREATE TABLE and ALTER TABLE defaults.
    "SELECT id, i FROM t WHERE d = 77 ORDER BY id;",
    "SELECT id, i FROM t WHERE d BETWEEN 70 AND 80 ORDER BY id;",
    "SELECT id, i FROM t WHERE d != 77 ORDER BY id;",
    "SELECT id, i FROM t WHERE d = 77 AND i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 AND d = 77 ORDER BY id;",
    "SELECT a, b, c FROM alt WHERE c = 77 ORDER BY a;",
    "SELECT a, b, c FROM alt WHERE c != 77 ORDER BY a;",
    "SELECT a, b, c FROM alt WHERE c IS NULL ORDER BY a;",
    "SELECT a, b, c FROM alt WHERE a = 7 ORDER BY a;",
    // Generated STORED and VIRTUAL columns (and predicates on plain columns
    // of a table that also has generated columns).
    "SELECT id, a, b, c FROM gen WHERE a = 7 ORDER BY id;",
    "SELECT id, a, b, c FROM gen WHERE b = 14 ORDER BY id;",
    "SELECT id, a, b, c FROM gen WHERE c LIKE '7%' ORDER BY id;",
    "SELECT id, a, b, c FROM gen WHERE s LIKE 'A%' ORDER BY id;",
    // USING / NATURAL merged join keys.
    "SELECT n1.k, n1.a, n2.b FROM n1 JOIN n2 USING(k) WHERE k = 2 ORDER BY n1.a, n2.b;",
    "SELECT n1.k, n1.a, n2.b FROM n1 JOIN n2 USING(k) WHERE n1.k = 2 ORDER BY n1.a, n2.b;",
    "SELECT n1.k, n1.a, n2.b FROM n1 NATURAL JOIN n2 WHERE k = 2 ORDER BY n1.a, n2.b;",
    "SELECT count(*) FROM n1 JOIN n2 USING(k) WHERE k = 2;",
    "SELECT count(*) FROM n1 NATURAL JOIN n2 WHERE k = 2;",
    // TEXT / REAL / NUMERIC affinity coercions.
    "SELECT id, s FROM t WHERE s = 7 ORDER BY id;",
    "SELECT id, s FROM t WHERE s = 'Alpha' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 7 ORDER BY id;",
    "SELECT id, r FROM t WHERE r = 7 ORDER BY id;",
    "SELECT id, r FROM t WHERE r > 7 ORDER BY id;",
    "SELECT id, r FROM t WHERE r BETWEEN 1 AND 10 ORDER BY id;",
    "SELECT id, r FROM t WHERE r LIKE '7%' ORDER BY id;",
    "SELECT id, n FROM t WHERE n = '7' ORDER BY id;",
    "SELECT id, n FROM t WHERE n > '1' ORDER BY id;",
    "SELECT id, n FROM t WHERE n LIKE '7%' ORDER BY id;",
    // OR, NOT, IN, IS / IS NULL, expressions, float/string/BLOB/NULL literals.
    "SELECT id, i FROM t WHERE i = 7 OR i = 8 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 OR s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, i FROM t WHERE NOT (i = 7) ORDER BY id;",
    "SELECT id, i FROM t WHERE NOT i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i IN (7, 8) ORDER BY id;",
    "SELECT id, i FROM t WHERE i NOT IN (7, 8) ORDER BY id;",
    "SELECT id, i FROM t WHERE i IN (7, NULL) ORDER BY id;",
    "SELECT id, i FROM t WHERE i IN () ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS NOT NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i IS NOT 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i + 0 = 7 ORDER BY id;",
    "SELECT id, s FROM t WHERE lower(s) LIKE 'alpha%' ORDER BY id;",
    "SELECT id, i FROM t WHERE coalesce(i, 0) = 0 ORDER BY id;",
    "SELECT id, i FROM t WHERE typeof(i) = 'integer' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7.0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i >= 1.5 ORDER BY id;",
    "SELECT id, i FROM t WHERE i BETWEEN 1.0 AND 10.0 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = '7' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 'abc' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = ' 7 ' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i != NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE NULL = i ORDER BY id;",
    "SELECT id, i FROM t WHERE i = x'37' ORDER BY id;",
    // LIKE with ESCAPE, wildcards, non-ASCII, NUL and COLLATE.
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' ESCAPE '\\' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '100!%' ESCAPE '!' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'a\\_b' ESCAPE '\\' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'a_b' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'a%c' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '%a%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE '_' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'é%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1' || char(0) || '%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s COLLATE NOCASE LIKE 'alpha%' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'a%' AND s LIKE '%b' ORDER BY id;",
    "SELECT id, s FROM t WHERE s LIKE 'row 1%' AND i >= 0 ORDER BY id;",
    // Mixed safe/unsafe conjunctions must discard the whole prefilter.
    "SELECT id, i FROM t WHERE i = 7 AND s = 'Alpha' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 AND i IS NOT NULL ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 AND i = 7.0 ORDER BY id;",
    // Table aliases and projection aliases.
    "SELECT i AS x FROM t WHERE i = 7 ORDER BY x, id;",
    "SELECT tt.i AS x FROM t AS tt WHERE tt.i = 7 ORDER BY x;",
    "SELECT tt.s AS x, count(*) FROM t AS tt WHERE tt.i = 7 GROUP BY x ORDER BY x;",
    // Outer joins, subqueries, correlated subqueries and compounds.
    "SELECT j1.id, j2.id FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j1.i = 7 ORDER BY j1.id, j2.id;",
    "SELECT j1.id, j2.id FROM j1 LEFT JOIN j2 ON j1.k = j2.k WHERE j2.i IS NULL ORDER BY j1.id, j2.id;",
    "SELECT id FROM t WHERE i IN (SELECT k FROM j2) ORDER BY id;",
    "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM j2 WHERE j2.k = t.i) ORDER BY id;",
    "SELECT count(*) FROM t WHERE i = (SELECT min(k) FROM j2);",
    "SELECT id, i FROM (SELECT id, i FROM t WHERE i = 7) AS sub WHERE sub.i >= 0 ORDER BY id;",
    "SELECT id, (SELECT count(*) FROM j2 WHERE j2.k = t.i) FROM t WHERE i = 7 ORDER BY id;",
    "SELECT id, i FROM t WHERE i = 7 UNION ALL SELECT id, i FROM t WHERE i = 8 ORDER BY id;",
];

const EDGE_VALUE_QUERIES: &[&str] = &[
    "SELECT id, quote(i), quote(s) FROM t WHERE i IS NULL ORDER BY id;",
    "SELECT id, quote(s) FROM t WHERE s = '' ORDER BY id;",
    "SELECT id, quote(s) FROM t WHERE s LIKE '' ORDER BY id;",
    "SELECT id, i FROM t WHERE i = '' ORDER BY id;",
    "SELECT id, d FROM t WHERE id = 29;",
    "SELECT id, d FROM t WHERE d = 77 ORDER BY id;",
    "SELECT id, quote(s), hex(s) FROM t WHERE s LIKE 'row 1%' ORDER BY id;",
    "SELECT id, quote(s), hex(s) FROM t WHERE s LIKE 'a%' ORDER BY id;",
    "SELECT id, quote(s), hex(s) FROM t WHERE s LIKE 'Alpha%' ORDER BY id;",
    "SELECT id, quote(i), quote(s) FROM t WHERE i = 7 ORDER BY id;",
    "SELECT count(*) FROM t WHERE i IS NULL;",
    "SELECT count(*) FROM allnull WHERE i IS NULL;",
    "SELECT id, i FROM allnull WHERE i BETWEEN -5 AND 5 ORDER BY id;",
    "SELECT id, s FROM allnull WHERE s LIKE 'a%' ORDER BY id;",
    "SELECT count(*) FROM empty WHERE i BETWEEN -5 AND 5;",
    "SELECT a, b, c, typeof(c) FROM alt ORDER BY a;",
    "SELECT a, b, c FROM alt WHERE c = 77 ORDER BY a;",
    "SELECT a, b, c FROM alt WHERE c = 77 AND a = 7 ORDER BY a;",
];

const ERROR_QUERIES: &[&str] = &[
    "SELECT id FROM t WHERE i = 7 AND abs(-9223372036854775808) > 0;",
    "SELECT id FROM t WHERE abs(-9223372036854775808) > 0 AND i = 7;",
    "SELECT id FROM t WHERE i = 1000000 AND abs(-9223372036854775808) > 0;",
    "SELECT id FROM t WHERE i = 7 AND nosuchcol = 1;",
    "SELECT id, s FROM t WHERE s LIKE 'a' ESCAPE 'xx' ORDER BY id;",
];

/// Raw result of one CLI invocation.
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

fn describe(outcome: &Outcome) -> String {
    format!(
        "exit={:?}\n  stdout bytes={:?}\n  stdout text={:?}\n  stderr bytes={:?}\n  stderr text={:?}",
        outcome.code,
        outcome.stdout,
        String::from_utf8_lossy(&outcome.stdout),
        outcome.stderr,
        String::from_utf8_lossy(&outcome.stderr),
    )
}

fn apply_vector_env(command: &mut Command, vector_env: Option<&str>) {
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
}

fn run_argv(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command
        .current_dir(REPO_ROOT)
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_vector_env(&mut command, vector_env);
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

fn run_script(program: &str, db: &Path, script: &str, vector_env: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command
        .current_dir(REPO_ROOT)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_vector_env(&mut command, vector_env);
    let mut child = command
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
            .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}")),
    )
}

fn fixture(name: &str) -> TempDb {
    assert!(
        Path::new(SQLITE3).is_file(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let dir = Path::new(TEMP_ROOT).join(format!(
        "rusty-sqlite-vector-prefilter-wiring-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("fixture.db");
    let outcome = run_script(SQLITE3, &db, FIXTURE, None);
    assert_eq!(
        outcome.code,
        Some(0),
        "failed to create fixture `{name}`:\n{}",
        describe(&outcome)
    );
    assert!(
        outcome.stderr.is_empty(),
        "unexpected stderr while creating fixture `{name}`:\n{}",
        describe(&outcome)
    );
    TempDb { dir, db }
}

/// Compares exact stdout bytes, stderr bytes and exit status in every vector
/// mode against the oracle.
fn check_queries(label: &str, db: &Path, queries: &[&str], require_oracle_success: bool) {
    let mut failures = Vec::new();
    for &query in queries {
        let expected = run_argv(SQLITE3, db, query, None);
        if require_oracle_success && expected.code != Some(0) {
            failures.push(format!(
                "query: {query}\n  oracle unexpectedly failed:\n  {}",
                describe(&expected)
            ));
            continue;
        }
        for (mode, vector_env) in VECTOR_MODES {
            let actual = run_argv(OURS, db, query, vector_env);
            if actual != expected {
                failures.push(format!(
                    "query: {query}\n  vector mode: {mode}\n  expected (oracle):\n  {}\n  actual (ours):\n  {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: differential parity mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn safe_prefilter_predicates_match_oracle() {
    let db = fixture("safe");
    check_queries("safe prefilter predicates", &db.db, SAFE_PREFILTER_QUERIES, true);
}

#[test]
fn unsafe_and_fallback_predicates_match_oracle() {
    let db = fixture("unsafe");
    check_queries(
        "unsafe or fallback predicates",
        &db.db,
        UNSAFE_OR_FALLBACK_QUERIES,
        true,
    );
}

#[test]
fn edge_tables_and_values_match_oracle() {
    let db = fixture("edges");
    check_queries("edge tables and values", &db.db, EDGE_VALUE_QUERIES, true);
}

#[test]
fn errors_are_not_hidden_by_prefilter() {
    let db = fixture("errors");
    check_queries("error behavior", &db.db, ERROR_QUERIES, false);
}

#[test]
fn dot_scanstats_modes_do_not_alter_query_output() {
    let db = fixture("dot-scanstats");
    let queries = [
        ("SELECT id, i FROM t WHERE i = 7 ORDER BY id;", T_ROWS),
        (
            "SELECT id, s FROM t WHERE s LIKE 'row 1%' ORDER BY id;",
            T_ROWS,
        ),
        ("SELECT id, i FROM t WHERE id = 7 ORDER BY id;", 1),
        (
            "SELECT id, i FROM t WHERE i = 7 OR i = 8 ORDER BY id;",
            T_ROWS,
        ),
    ];
    for (query, expected_rows) in queries {
        let expected = run_argv(SQLITE3, &db.db, query, None);
        assert_eq!(
            expected.code,
            Some(0),
            "oracle failed for `{query}`:\n{}",
            describe(&expected)
        );
        for (mode, vector_env) in VECTOR_MODES {
            for dot in [".scanstats on", ".scanstats est", ".scanstats off"] {
                let script = format!("{dot}\n{query}\n");
                let actual = run_script(OURS, &db.db, &script, vector_env);
                assert_eq!(
                    actual, expected,
                    "dot command `{dot}` changed query output for `{query}` in {mode}"
                );
            }
        }
        // The oracle's `.scanstats on` and `.scanstats est` output reports the
        // scanned table and its visited row count.
        for dot in [".scanstats on", ".scanstats est"] {
            let script = format!("{dot}\n{query}\n.scanstats off\n");
            let oracle = run_script(SQLITE3, &db.db, &script, None);
            assert_eq!(
                oracle.code,
                Some(0),
                "oracle scanstats script failed for `{query}`:\n{}",
                describe(&oracle)
            );
            let stdout = String::from_utf8_lossy(&oracle.stdout);
            let scan_line = stdout
                .lines()
                .find(|line| line.contains("SCAN t") || line.contains("SEARCH t"))
                .unwrap_or_else(|| {
                    panic!(
                        "oracle {dot} output did not report a plan for table t for `{query}`:\n{stdout}"
                    )
                });
            assert!(
                scan_line
                    .split_whitespace()
                    .any(|token| token == expected_rows.to_string()),
                "oracle {dot} plan line for `{query}` does not report {expected_rows} visited rows: {scan_line:?}"
            );
        }
    }
}

#[test]
fn pager_scanstats_report_visited_rows_including_prefilter_skips() {
    let db = fixture("scanstats-api");
    let mut pager = Pager::open_rw(&db.db).expect("failed to open fixture");

    // Every row is visited even when the prefilter rejects them all.
    assert_scan_visits(
        &mut pager,
        "t",
        "SELECT id, i FROM t WHERE i = 1000000;",
        0,
        T_ROWS,
    );
    // Partial match: all rows are still visited by the vector scan.
    assert_scan_visits(
        &mut pager,
        "t",
        "SELECT id, i FROM t WHERE i = 7;",
        6,
        T_ROWS,
    );
    // Same for the vector aggregate path.
    assert_scan_visits(
        &mut pager,
        "t",
        "SELECT count(*) FROM t WHERE i = 7;",
        1,
        T_ROWS,
    );
    // LIKE prefix filtering also visits the whole table.
    assert_scan_visits(
        &mut pager,
        "t",
        "SELECT id, s FROM t WHERE s LIKE 'row 1%';",
        4,
        T_ROWS,
    );
    // A rowid range only visits the rows in the range.
    assert_scan_visits(
        &mut pager,
        "t",
        "SELECT id, i FROM t WHERE id BETWEEN 3 AND 7;",
        5,
        5,
    );
    // Empty and all-NULL tables.
    assert_scan_visits(
        &mut pager,
        "empty",
        "SELECT id, i FROM empty WHERE i = 7;",
        0,
        0,
    );
    assert_scan_visits(
        &mut pager,
        "allnull",
        "SELECT count(*) FROM allnull WHERE i = 7;",
        1,
        3,
    );
}

fn assert_scan_visits(
    pager: &mut Pager,
    table: &str,
    sql: &str,
    expected_rows: usize,
    expected_visits: i64,
) {
    pager.reset_scan_stats();
    let result = executor::execute(pager, sql)
        .unwrap_or_else(|error| panic!("query `{sql}` failed: {error:?}"));
    assert_eq!(
        result.rows.len(),
        expected_rows,
        "unexpected result row count for `{sql}`"
    );
    let stats = pager.scan_stats();
    let stat = stats
        .iter()
        .find(|stat| stat.name == table)
        .unwrap_or_else(|| panic!("no scan stat for `{table}` after `{sql}`: {stats:?}"));
    assert_eq!(
        stat.n_visit, expected_visits,
        "unexpected visited row count for `{sql}`: {stat:?}"
    );
}
