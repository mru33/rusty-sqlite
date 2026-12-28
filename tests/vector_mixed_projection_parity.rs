//! Differential parity tests for mixed/computed vector projections in
//! `src/exec/vector/project.rs` (commit 835a258, "Avoid copying full rows in
//! mixed vector projections") against the reference SQLite 3.55.0 CLI in
//! `no rust/sqlite3`.
//!
//! Every query runs through both this crate's CLI (`rusty-sqlite`) and the
//! reference CLI against the same fixture database. Process exit status, exact
//! stdout bytes and exact stderr bytes must match.
//!
//! Coverage:
//! * mixed direct + computed select lists, aliases, and projections with 0,
//!   1 and multiple referenced columns
//! * reordered and duplicated direct columns mixed with expressions
//! * NULLs, negative integers, i64 boundary overflow, division/modulo by zero,
//!   REAL and mixed INTEGER/REAL arithmetic, TEXT affinity and BLOB values
//! * WHERE selection, ORDER BY, LIMIT/OFFSET, GROUP BY, DISTINCT, and joins
//!   on both the vector fast path and the scalar fallback
//! * tables with defaults, REAL affinity, generated columns, an
//!   `INTEGER PRIMARY KEY` rowid alias, and wide projections with unused
//!   columns
//!
//! Each test owns a fresh database under `/tmp/opencode` seeded by the oracle
//! and removes it on drop.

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

fn run_cli(program: &str, db: &Path, input: &str, vector_env: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.current_dir(REPO_ROOT).arg(db);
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
    {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin
            .write_all(input.as_bytes())
            .expect("failed to write SQL to stdin");
    }
    child.wait_with_output().expect("failed to wait for CLI")
}

fn describe(output: &Output) -> String {
    format!(
        "exit={:?}\n  stdout bytes={:?}\n  stdout text={:?}\n  stderr bytes={:?}\n  stderr text={:?}",
        output.status.code(),
        output.stdout,
        String::from_utf8_lossy(&output.stdout),
        output.stderr,
        String::from_utf8_lossy(&output.stderr),
    )
}

/// Runs every query on the oracle, then on this crate with both the default
/// vector path and `RUSTY_VECTOR=off`. Exit status, exact stdout bytes and
/// exact stderr bytes must match for both modes.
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
                "oracle failed for `{sql}`: {}",
                describe(&expected)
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
                    "query ({mode}): {sql}\n  expected/oracle: {}\n  actual/ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: mixed vector projection parity failures:\n{}",
        failures.join("\n\n")
    );
}

/// Checks exact stdout bytes against an explicit expectation, the oracle, and
/// this crate on both the default vector path and `RUSTY_VECTOR=off`.
fn assert_expected(label: &str, db: &Path, sql: &str, expected_stdout: &[u8]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let expected = run_cli(SQLITE3, db, sql, None);
    assert!(
        expected.status.success(),
        "{label}: oracle failed for `{sql}`: {}",
        describe(&expected)
    );
    assert_eq!(
        expected.stdout,
        expected_stdout,
        "{label}: oracle stdout differs from explicit expected bytes for `{sql}`\n  expected: {:?}\n  oracle:   {:?}",
        expected_stdout,
        expected.stdout
    );
    for (mode, vector_env) in [("default", None), ("off", Some("off"))] {
        let actual = run_cli(OURS, db, sql, vector_env);
        assert_eq!(
            expected.status.code(),
            actual.status.code(),
            "{label} ({mode}): exit status mismatch for `{sql}`\n  expected/oracle: {}\n  actual/ours:   {}",
            describe(&expected),
            describe(&actual)
        );
        assert_eq!(
            expected.stdout,
            actual.stdout,
            "{label} ({mode}): stdout bytes mismatch for `{sql}`\n  expected/oracle: {}",
            describe(&expected)
        );
        assert_eq!(
            expected.stderr,
            actual.stderr,
            "{label} ({mode}): stderr bytes mismatch for `{sql}`\n  expected/oracle: {}\n  actual/ours:   {}",
            describe(&expected),
            describe(&actual)
        );
    }
}

/// Requires the oracle to fail and compares the exact failing exit status,
/// stdout bytes and stderr bytes in both vector modes.
fn assert_error_parity(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if expected.status.success() {
            failures.push(format!(
                "oracle unexpectedly succeeded for `{sql}`: {}",
                describe(&expected)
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
                    "query ({mode}): {sql}\n  expected/oracle: {}\n  actual/ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: mixed vector projection error parity failures:\n{}",
        failures.join("\n\n")
    );
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        assert!(
            oracle_available(),
            "reference sqlite3 not found at {SQLITE3}"
        );
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-vector-mixed-projection-parity-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        if !output.status.success() || !output.stderr.is_empty() {
            let _ = fs::remove_dir_all(&dir);
            panic!(
                "failed to seed fixture `{name}` with the reference sqlite3: {}",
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

const SEED: &str = r#"
CREATE TABLE bench(
    id INTEGER PRIMARY KEY,
    value INTEGER,
    text TEXT,
    real_col REAL,
    blob_col BLOB,
    nullable INTEGER,
    def_col INTEGER DEFAULT 7,
    text_def TEXT DEFAULT 'dflt'
);
INSERT INTO bench(id, value, text, real_col, blob_col, nullable) VALUES
    (1, 10, 'alpha', 1.5, x'00ff41', 5),
    (2, -3, 'beta', -2.5, x'deadbeef', NULL),
    (3, NULL, NULL, NULL, NULL, 0),
    (4, 0, '', 0.0, x'', 2),
    (5, 7, '123', 3.0, x'41', 4),
    (6, 9223372036854775807, 'max', 1e20, x'7f', 4),
    (7, -9223372036854775808, 'min', -1e20, x'80', -1),
    (8, 3, 'it''s|x', 2.25, NULL, -2),
    (9, 10, 'alpha', 1.5, x'00ff41', 5);

CREATE TABLE extras(
    id INTEGER PRIMARY KEY,
    value INTEGER DEFAULT 5,
    real_col REAL DEFAULT 1.25,
    text_col TEXT DEFAULT 'd',
    nullable INTEGER DEFAULT NULL
);
INSERT INTO extras(id) VALUES (1);
INSERT INTO extras(id, value) VALUES (2, NULL);
INSERT INTO extras(id, value, real_col, text_col, nullable)
    VALUES (3, 4, 2, '4', 9);

CREATE TABLE gen(
    id INTEGER PRIMARY KEY,
    a INTEGER,
    b TEXT,
    stored INTEGER GENERATED ALWAYS AS (a * 2) STORED,
    virt TEXT GENERATED ALWAYS AS (b || '!') VIRTUAL
);
INSERT INTO gen(id, a, b) VALUES
    (1, 5, 'hi'),
    (2, NULL, NULL),
    (3, -4, 'x');

CREATE TABLE affinity(
    id INTEGER PRIMARY KEY,
    t TEXT,
    i INTEGER,
    r REAL,
    b BLOB
);
INSERT INTO affinity VALUES
    (1, '123', 123, 1.5, x'313233'),
    (2, '001', -4, -2.0, x''),
    (3, ' 5 ', 0, 0.0, x'0020ff'),
    (4, 'abc', NULL, NULL, NULL),
    (5, '', 7, 3.25, x'00');

CREATE TABLE wide(
    w00 INTEGER,
    w01 TEXT,
    w02 BLOB,
    w03 INTEGER,
    w04 REAL,
    w05 TEXT,
    w06 INTEGER,
    w07 INTEGER,
    w08 BLOB,
    w09 TEXT,
    w10 REAL,
    w11 INTEGER,
    w12 TEXT,
    w13 BLOB
);
INSERT INTO wide VALUES
    (1, 'unused-long-text-column-0123456789abcdef', x'00010203040506070809',
     10, 1.5, 'middle', 100, 20, x'ff', 'tail', 9.5, 30, 'end', x'ab'),
    (NULL, NULL, NULL, -5, NULL, 'only', NULL, 7, x'', NULL, 2.5,
     NULL, 'still', NULL),
    (3, 'x', x'deadbeef', 0, 0.0, '', 0, 0, x'0102030405060708',
     'unused', -1.25, -2, 'unused-tail', x'00');

CREATE TABLE l(id INTEGER PRIMARY KEY, k INTEGER, t TEXT);
INSERT INTO l VALUES
    (1, 10, 'l1'),
    (2, 20, 'l2'),
    (3, 10, 'l3'),
    (4, NULL, 'l4'),
    (5, 99, 'l5');

CREATE TABLE r(id INTEGER PRIMARY KEY, u TEXT, n INTEGER);
INSERT INTO r VALUES
    (10, 'r10', 1),
    (20, 'r20', 2),
    (30, 'r30', NULL),
    (40, 'r40b', 3);
"#;

#[test]
fn mixed_direct_and_computed_select_lists() {
    let fixture = Fixture::new("mixed_lists");
    let db = fixture.db();
    let queries = [
        // Direct + computed mixed select lists.
        "SELECT text, value + 1 FROM bench;",
        "SELECT value * 2, text FROM bench;",
        "SELECT value * 2 AS doubled, text AS label FROM bench;",
        "SELECT id, text, value + 1, value * 2, -value FROM bench;",
        // Reordered and duplicated direct columns mixed with expressions.
        "SELECT text, value, text, id, value FROM bench;",
        "SELECT text, text || '!', text, id + 0 FROM bench;",
        "SELECT value, value + 1, value * 2, value / 2, value % 7 FROM bench;",
        "SELECT -value, value / 2, value % 7 FROM bench;",
        "SELECT abs(value), value + 1 FROM bench WHERE value IS NULL OR value > -9223372036854775808;",
        "SELECT value || 'x', text || 'x' FROM bench;",
        // CASE / COALESCE mixed with direct columns.
        "SELECT COALESCE(text, 'MISSING'), COALESCE(nullable, value + 100, -1) FROM bench;",
        "SELECT CASE WHEN value IS NULL THEN 'null' WHEN value < 0 THEN 'neg' WHEN value = 0 THEN 'zero' ELSE 'pos' END AS bucket, text FROM bench;",
        "SELECT CASE value WHEN 10 THEN 'ten' WHEN -3 THEN 'minus3' ELSE 'other' END, value + 1 FROM bench;",
        // Zero referenced columns: constants only, repeated per input row.
        "SELECT 1, 2 + 3, 'const', NULL, 1.5, abs(-4) FROM bench;",
        "SELECT 1 + 2 AS c1, text FROM bench WHERE id IN (1, 3);",
        // One referenced column only.
        "SELECT value + 1 FROM bench;",
        "SELECT upper(text) FROM bench;",
        "SELECT abs(value) FROM bench WHERE value IS NULL OR value > -9223372036854775808;",
        "SELECT value || 'suffix' FROM bench;",
        // Multiple referenced columns.
        "SELECT value + real_col, text || 'x', blob_col, nullable FROM bench;",
        "SELECT CASE WHEN value > 0 AND real_col IS NOT NULL THEN text || '!' ELSE '?' END FROM bench;",
        // Aliases.
        "SELECT value + 1 AS plus_one, abs(value) AS magnitude, COALESCE(text, 'none') AS label FROM bench WHERE value IS NULL OR value > -9223372036854775808;",
    ];
    assert_parity("mixed direct and computed lists", db, &queries);
}

#[test]
fn headers_and_aliases_for_mixed_projections() {
    let fixture = Fixture::new("headers_aliases");
    let db = fixture.db();
    let scripts = [
        ".headers on\n.mode list\nSELECT value + 1 AS plus_one, text AS label, abs(value) AS magnitude, COALESCE(text, 'none') AS label2 FROM bench WHERE value IS NULL OR value > -9223372036854775808;\n",
        ".headers on\n.mode list\nSELECT value + 1 AS plus_one, value * 2 AS doubled, -value AS neg, text || 'x' AS bang FROM bench;\n",
        ".headers on\n.mode list\nSELECT CASE WHEN value < 0 THEN 'neg' ELSE 'other' END AS bucket, COALESCE(text, 'none') AS label FROM bench;\n",
        ".headers on\n.mode list\nSELECT text, text, value + 1 AS again, text FROM bench;\n",
    ];
    assert_parity("headers and aliases", db, &scripts);
}

#[test]
fn edge_values_arithmetic_types_and_boundaries() {
    let fixture = Fixture::new("edge_values");
    let db = fixture.db();
    let queries = [
        // NULLs, negative integers, integer arithmetic.
        "SELECT value, value + 1, value - 1, value * 2, value / 2, value % 7 FROM bench;",
        "SELECT value + 1 FROM bench WHERE value = 9223372036854775807;",
        "SELECT 9223372036854775807 + 1, 9223372036854775807 + 2, 9223372036854775807 * 2 FROM bench;",
        "SELECT -value, value / -1, value % -1 FROM bench;",
        "SELECT abs(value) FROM bench WHERE value IS NULL OR value > -9223372036854775808;",
        "SELECT value / 0, value % 0, value + 0, value * 0 FROM bench;",
        "SELECT real_col / 0, real_col % 0, real_col + 0.0, real_col * 2 FROM bench;",
        "SELECT 1 / 0, 1 % 0, 1.0 / 0, 1.0 % 0, -9223372036854775808 / -1, -9223372036854775808 % -1 FROM bench;",
        "SELECT value + 1, abs(value), -value, value || 'x', value / 2, value % 2 FROM bench WHERE value IS NULL;",
        // REAL values and mixed INTEGER/REAL arithmetic.
        "SELECT value, real_col, value + real_col, value * real_col, value / 2, value / 2.0, real_col * 2, real_col + 1 FROM bench;",
        "SELECT real_col, typeof(real_col), real_col + 1, real_col / 2 FROM bench;",
        "SELECT value / 2, value % 7, real_col / 2 FROM bench WHERE id <= 4;",
        // TEXT affinity conversions.
        "SELECT t, t + 1, t * 2, -t, t / 2, t || 'x' FROM affinity;",
        // BLOB values in direct and computed projections.
        "SELECT b, typeof(b), length(b), b + 1, hex(b) || 'x', hex(b) FROM affinity;",
        "SELECT blob_col, typeof(blob_col), length(blob_col), hex(blob_col) || 'x', value + blob_col FROM bench;",
    ];
    assert_parity("edge values", db, &queries);
}

#[test]
fn explicit_expected_bytes_and_error_parity() {
    let fixture = Fixture::new("expected_errors");
    let db = fixture.db();

    assert_expected(
        "basic mixed projection",
        db,
        "SELECT text, value + 1 FROM bench WHERE id <= 4;",
        b"alpha|11\nbeta|-2\n|\n|1\n",
    );
    assert_expected(
        "constant projection",
        db,
        "SELECT 1 + 2, 'x' FROM bench WHERE id = 1;",
        b"3|x\n",
    );
    assert_expected(
        "NULL arithmetic and division by zero",
        db,
        "SELECT value / 0, value % 0, value + 1 FROM bench WHERE id = 3;",
        b"||\n",
    );
    assert_expected(
        "REAL and integer mixed projection",
        db,
        "SELECT value, value + real_col, value / 2, text || '!' FROM bench WHERE id = 5;",
        b"7|10.0|3|123!\n",
    );

    assert_error_parity(
        "unknown column in mixed projection",
        db,
        &["SELECT value + 1, no_such_column FROM bench;"],
    );
}

#[test]
fn where_order_limit_group_distinct_and_fallbacks() {
    let fixture = Fixture::new("clauses");
    let db = fixture.db();
    let queries = [
        // WHERE selection on the vector projection path.
        "SELECT text, value + 1 FROM bench WHERE value > 0;",
        "SELECT text, value + 1 FROM bench WHERE value >= 0 AND nullable IS NOT NULL;",
        "SELECT text, value + 1 FROM bench WHERE value BETWEEN -3 AND 10;",
        "SELECT text, value + 1 FROM bench WHERE text LIKE 'a%';",
        "SELECT text, value + 1 FROM bench WHERE text IS NULL OR value < 0;",
        "SELECT text, value + 1 FROM bench WHERE id IN (1, 3, 5);",
        "SELECT text, value + 1 FROM bench WHERE value > 0 OR id = 3;",
        // ORDER BY + LIMIT/OFFSET through the vector order-limit path.
        "SELECT text, value + 1 FROM bench ORDER BY value LIMIT 4;",
        "SELECT text, value + 1 FROM bench ORDER BY value DESC LIMIT 3 OFFSET 1;",
        "SELECT value * 2, text FROM bench ORDER BY id LIMIT 5 OFFSET 2;",
        "SELECT text, value + 1 FROM bench ORDER BY id LIMIT 3 OFFSET 100;",
        "SELECT text, value + 1 FROM bench ORDER BY id LIMIT 0;",
        "SELECT text, value + 1 FROM bench ORDER BY text, value LIMIT 5;",
        // ORDER BY without LIMIT falls back to the scalar path.
        "SELECT text, value + 1 FROM bench ORDER BY value;",
        "SELECT text, value + 1 FROM bench ORDER BY value DESC;",
        // LIMIT without ORDER BY falls back to the scalar path.
        "SELECT text, value + 1 FROM bench LIMIT 4;",
        "SELECT text, value + 1 FROM bench LIMIT 3 OFFSET 2;",
        // GROUP BY through the vector aggregate + projection path.
        "SELECT text, count(*), sum(value) FROM bench GROUP BY text;",
        "SELECT text, count(*) AS cnt, sum(value) + 1 AS bumped, COALESCE(text, 'none') AS label FROM bench GROUP BY text ORDER BY text;",
        "SELECT value % 2 AS parity, count(*), max(real_col) FROM bench GROUP BY value % 2;",
        "SELECT text, value + 1 FROM bench GROUP BY text, value ORDER BY text, value;",
        // DISTINCT falls back to the scalar path.
        "SELECT DISTINCT text, value + 1 FROM bench;",
        "SELECT DISTINCT value FROM bench ORDER BY value;",
    ];
    assert_parity("WHERE/ORDER/LIMIT/GROUP/DISTINCT", db, &queries);
}

#[test]
fn schema_variants_defaults_real_affinity_generated_rowid_wide() {
    let fixture = Fixture::new("schema_variants");
    let db = fixture.db();
    let queries = [
        // Defaults, REAL affinity and the INTEGER PRIMARY KEY rowid alias.
        "SELECT id, value, value + 1, real_col, real_col * 2, text_col, text_col || '!' FROM extras;",
        "SELECT id + 1 AS next_id, value + 1 AS next_value, real_col + 0.5 AS shifted, typeof(real_col) AS rt, typeof(value) AS vt FROM extras;",
        "SELECT value, COALESCE(text_col, 'none'), COALESCE(nullable, value + 100) FROM extras WHERE id <= 3;",
        // Generated stored/virtual columns make the vector path fall back.
        "SELECT a + 1, b, stored, virt, a * 3 + 1 FROM gen;",
        "SELECT id, stored + 1, virt || '?', b || '!' FROM gen WHERE a IS NOT NULL;",
        "SELECT a, stored, virt FROM gen ORDER BY id;",
        // Wide table with unused columns between and around the projection.
        "SELECT w11, w03 + w07 AS total, w05 || ':' || w09 AS label, w04 * 2 AS doubled, w00 FROM wide;",
        "SELECT w00, w01, w02, w03, w04 FROM wide WHERE w00 IS NOT NULL;",
        "SELECT w13, w12 || '!', w11 + 1 FROM wide ORDER BY w00;",
        // The rowid pseudo-column is not a declared column: scalar fallback.
        "SELECT rowid, text, value + 1 FROM bench;",
        "SELECT id, rowid, value + 1 FROM bench WHERE rowid <= 3;",
    ];
    assert_parity("schema variants", db, &queries);
}

#[test]
fn joins_on_vector_and_scalar_paths() {
    let fixture = Fixture::new("joins");
    let db = fixture.db();
    let queries = [
        // Plain joins fall back to the scalar join path.
        "SELECT l.t, r.u, l.k + r.id AS key_sum, l.k * 2 AS doubled FROM l JOIN r ON l.k = r.id ORDER BY l.t, r.u;",
        "SELECT l.t, r.u, l.k + r.id FROM l JOIN r ON l.k = r.id WHERE l.k > 0 ORDER BY l.t, r.u;",
        "SELECT l.t, r.u FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id;",
        // Aggregate joins with the right-hand INTEGER PRIMARY KEY alias take
        // the vector join aggregate path and then project over grouped rows.
        "SELECT l.t, r.u, count(*), sum(r.n) FROM l JOIN r ON l.k = r.id GROUP BY l.t, r.u ORDER BY l.t, r.u;",
        "SELECT l.t, r.u, l.k + r.id AS key_sum, count(*) AS cnt, sum(r.n) + 1 AS bumped FROM l JOIN r ON l.k = r.id GROUP BY l.t, r.u ORDER BY l.t, r.u;",
        "SELECT l.t, count(*), count(r.u) FROM l JOIN r ON l.k = r.id GROUP BY l.t ORDER BY l.t;",
        "SELECT l.t, l.k + 1 FROM l JOIN r ON l.k = r.id GROUP BY l.t, l.k ORDER BY l.t;",
    ];
    assert_parity("joins", db, &queries);
}
