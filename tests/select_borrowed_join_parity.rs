//! Differential parity tests for commit 3b5fda8 ("Specialize borrowed ORDER BY
//! and fused join probes") in `src/exec/query/select.rs`.
//!
//! This file covers two specializations introduced by that commit:
//!
//! 1. The single-key specialization of the borrowed raw ORDER BY heap
//!    (`decide_borrowed_order_row` / `vector_order_limit_borrowed`).
//! 2. The fused two-table rowid join's direct left-rowid scan and direct
//!    right-column group decode (`try_vector_join_aggregate`,
//!    `DirectJoinGroupDecode`, `rowid_bounds_cover_filter`).
//!
//! The oracle is the reference SQLite 3.55.0 CLI in `no rust/sqlite3`.  Every
//! query is sent to both CLIs against the same fixture database and the exact
//! stdout bytes, stderr bytes and process exit status are compared.  Our CLI
//! is run both with its default vector configuration and with
//! `RUSTY_VECTOR=off`.
//!
//! Fixtures are seeded by the oracle, live under `/tmp/opencode`, and are
//! removed when dropped.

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
            // Keep the default vector path even if the caller's environment
            // sets RUSTY_VECTOR=off.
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
    fn new(name: &str, seed: &str) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-select-borrowed-join-{}-{id}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, seed, None);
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
                "{label}: oracle rejected SQL:\n{sql}  oracle: {}",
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
                    "{label}: mismatch (mode={mode}) for SQL:\n{sql}  oracle: {}\n  ours:   {}",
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

/* ------------------------------------------------------------------------- */
/* Borrowed single-key ORDER BY fixtures                                   */
/* ------------------------------------------------------------------------- */

/// 150 rows.  `id` is a rowid alias (excluded from borrowed-path queries),
/// `k` is an INTEGER column with many ties and NULLs, `s` is BINARY UTF-8 text
/// with Unicode, embedded NUL, empty strings, NULLs and duplicates, `u` is a
/// NOCASE column for fallback, and `m` mixes storage classes.
const ORDER_SEED: &str = r#"
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    s TEXT COLLATE BINARY,
    u TEXT COLLATE NOCASE,
    m
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO t(id, k, s, u, m)
SELECT i,
       CASE WHEN i % 17 = 0 THEN NULL
            WHEN i % 5 = 0 THEN (i * 3) % 11 - 5
            ELSE (i * 7) % 23 END,
       CASE WHEN i % 13 = 0 THEN NULL
            WHEN i % 19 = 0 THEN 'é' || printf('%02d', i % 5)
            WHEN i % 23 = 0 THEN 'A' || char(0) || 'B' || printf('%02d', i % 3)
            WHEN i % 29 = 0 THEN ''
            ELSE printf('s%02d', (i * 5) % 31) END,
       CASE WHEN i % 11 = 0 THEN NULL
            WHEN i % 3 = 0 THEN printf('Alpha%02d', i % 7)
            WHEN i % 3 = 1 THEN printf('alpha%02d', i % 7)
            ELSE printf('ALPHA%02d', i % 7) END,
       CASE WHEN i % 12 = 0 THEN NULL
            WHEN i % 8 = 0 THEN (i / 3.0)
            WHEN i % 4 = 0 THEN 'T' || printf('%03d', i % 17)
            WHEN i % 6 = 0 THEN i - 75
            ELSE CAST(i % 19 AS BLOB) END
FROM seq;

CREATE TABLE real_t(id INTEGER PRIMARY KEY, tag TEXT, r REAL, v INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO real_t(id, tag, r, v)
SELECT i, printf('r%03d', i),
       CASE WHEN i % 9 = 0 THEN NULL ELSE (i % 17) * 0.5 - 2.0 END,
       (i * 11) % 31
FROM seq;

CREATE TABLE gen_t(
    id INTEGER PRIMARY KEY,
    tag TEXT,
    v INTEGER,
    doubled INTEGER GENERATED ALWAYS AS (v * 2) VIRTUAL,
    stored_tripled INTEGER GENERATED ALWAYS AS (v * 3) STORED
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO gen_t(id, tag, v)
SELECT i, printf('g%03d', i), (i * 5) % 29
FROM seq;

CREATE TABLE defaults_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER, note TEXT DEFAULT 'fallback');
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO defaults_t(id, tag, v, note)
SELECT i, printf('d%03d', i), (i * 3) % 23, 'stored'
FROM seq;

CREATE TABLE added_default_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO added_default_t(id, tag, v)
SELECT i, printf('a%03d', i), (i * 7) % 19
FROM seq;
ALTER TABLE added_default_t ADD COLUMN extra TEXT DEFAULT 'filled';
INSERT INTO added_default_t(id, tag, v, extra) VALUES
    (121, 'tail1', 4, 'explicit'),
    (122, 'tail2', -2, NULL);

CREATE TABLE p(id INTEGER PRIMARY KEY, ref INTEGER, w INTEGER, label TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO p(id, ref, w, label)
SELECT i, i, (i * 13) % 37, printf('p%03d', i)
FROM seq;

CREATE TABLE missing(id INTEGER PRIMARY KEY, k INTEGER, s TEXT COLLATE BINARY);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO missing(id, k, s)
SELECT i,
       CASE WHEN i % 13 = 0 THEN NULL ELSE (i * 5) % 17 - 4 END,
       CASE WHEN i % 17 = 0 THEN NULL
            WHEN i % 23 = 0 THEN 'A' || char(0) || 'M'
            WHEN i % 19 = 0 THEN 'é' || printf('%02d', i % 3)
            ELSE printf('m%02d', (i * 7) % 23) END
FROM seq;
ALTER TABLE missing ADD COLUMN extra TEXT;
INSERT INTO missing(id, k, s, extra) VALUES
    (121, 3, 'tail1', 'present'),
    (122, -1, 'tail2', ''),
    (123, NULL, 'A' || char(0) || 'B', 'zzz');
"#;

#[test]
fn borrowed_single_key_order_by_integer_and_text() {
    let fixture = Fixture::new("order_basic", ORDER_SEED);
    assert_parity(
        "order_basic",
        fixture.db(),
        &[
            // Stored INTEGER BINARY key, small heap windows.
            "SELECT k, s FROM t ORDER BY k LIMIT 5;\n",
            "SELECT k, s FROM t ORDER BY k ASC LIMIT 5;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 5;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 7 OFFSET 3;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 7 OFFSET 3;\n",
            // Ties: `k` has far fewer values than rows, so scan-order stability
            // across equal keys is exercised.
            "SELECT k, s FROM t ORDER BY k LIMIT 24;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 24;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 20 OFFSET 5;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 20 OFFSET 5;\n",
            // Default NULL placement and explicit NULLS FIRST/LAST, with and
            // without an offset.
            "SELECT k, s FROM t ORDER BY k LIMIT 20;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 20;\n",
            "SELECT k, s FROM t ORDER BY k ASC NULLS FIRST LIMIT 12;\n",
            "SELECT k, s FROM t ORDER BY k ASC NULLS LAST LIMIT 12;\n",
            "SELECT k, s FROM t ORDER BY k DESC NULLS FIRST LIMIT 12;\n",
            "SELECT k, s FROM t ORDER BY k DESC NULLS LAST LIMIT 12;\n",
            "SELECT k, s FROM t ORDER BY k ASC NULLS FIRST LIMIT 8 OFFSET 20;\n",
            "SELECT k, s FROM t ORDER BY k DESC NULLS LAST LIMIT 8 OFFSET 20;\n",
            // Large LIMIT/OFFSET window still within the borrowed heap bound
            // (boundary = limit + offset <= 1024).
            "SELECT k, s FROM t ORDER BY k LIMIT 900 OFFSET 100;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 800 OFFSET 200;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 5 OFFSET 145;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 5 OFFSET 200;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 0;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 0 OFFSET 10;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT -1 OFFSET 145;\n",
            "SELECT k, s FROM t ORDER BY k LIMIT 10, 5;\n",
            // Boundary above MAX_HEAP_WINDOW falls back to the full vector path.
            "SELECT k, s FROM t ORDER BY k LIMIT 1025;\n",
            "SELECT k, s FROM t ORDER BY k DESC LIMIT 1025 OFFSET 10;\n",
            // Stored TEXT BINARY key: Unicode, embedded NUL, empty strings,
            // NULLs, duplicates and case variants.
            "SELECT k, s FROM t ORDER BY s LIMIT 8;\n",
            "SELECT k, s FROM t ORDER BY s ASC LIMIT 8;\n",
            "SELECT k, s FROM t ORDER BY s DESC LIMIT 8;\n",
            "SELECT k, s FROM t ORDER BY s LIMIT 30;\n",
            "SELECT k, s FROM t ORDER BY s DESC LIMIT 30;\n",
            "SELECT k, s FROM t ORDER BY s LIMIT 10 OFFSET 4;\n",
            "SELECT k, s FROM t ORDER BY s DESC LIMIT 10 OFFSET 4;\n",
            "SELECT k, s FROM t ORDER BY s ASC NULLS FIRST LIMIT 10;\n",
            "SELECT k, s FROM t ORDER BY s ASC NULLS LAST LIMIT 10;\n",
            "SELECT k, s FROM t ORDER BY s DESC NULLS FIRST LIMIT 10;\n",
            "SELECT k, s FROM t ORDER BY s DESC NULLS LAST LIMIT 10;\n",
            // Explicit BINARY keeps the borrowed path.
            "SELECT k, s FROM t ORDER BY s COLLATE BINARY DESC LIMIT 9 OFFSET 2;\n",
            // Mixed storage classes (INTEGER / REAL / TEXT / BLOB / NULL).
            "SELECT s, m FROM t ORDER BY m LIMIT 12;\n",
            "SELECT s, m FROM t ORDER BY m DESC LIMIT 12;\n",
            "SELECT s, m FROM t ORDER BY m LIMIT 12 OFFSET 6;\n",
            "SELECT s, m FROM t ORDER BY m DESC LIMIT 12 OFFSET 6;\n",
            "SELECT s, m FROM t ORDER BY m NULLS FIRST LIMIT 10;\n",
            "SELECT s, m FROM t ORDER BY m NULLS LAST LIMIT 10;\n",
            "SELECT s, m FROM t ORDER BY m DESC NULLS FIRST LIMIT 10;\n",
            "SELECT s, m FROM t ORDER BY m DESC NULLS LAST LIMIT 10;\n",
        ],
    );
}

#[test]
fn borrowed_single_key_missing_fields_and_fallbacks() {
    let fixture = Fixture::new("order_fallbacks", ORDER_SEED);
    assert_parity(
        "order_fallbacks",
        fixture.db(),
        &[
            // Missing trailing fields (ALTER TABLE ADD COLUMN without DEFAULT).
            "SELECT k, s, extra FROM missing ORDER BY extra LIMIT 8;\n",
            "SELECT k, s, extra FROM missing ORDER BY extra DESC LIMIT 8;\n",
            "SELECT k, s, extra FROM missing ORDER BY extra LIMIT 8 OFFSET 116;\n",
            "SELECT k, s, extra FROM missing ORDER BY k DESC LIMIT 8 OFFSET 116;\n",
            "SELECT k, s, extra FROM missing ORDER BY s LIMIT 10 OFFSET 112;\n",
            // WHERE filter disables the borrowed path.
            "SELECT k, s FROM t WHERE k IS NOT NULL ORDER BY k LIMIT 7;\n",
            "SELECT k, s FROM t WHERE id BETWEEN 20 AND 90 ORDER BY s DESC LIMIT 9;\n",
            "SELECT k, s FROM t WHERE k < 0 ORDER BY k DESC LIMIT 6;\n",
            // DISTINCT disables the borrowed path.
            "SELECT DISTINCT k FROM t ORDER BY k LIMIT 9;\n",
            "SELECT DISTINCT s FROM t ORDER BY s DESC LIMIT 7 OFFSET 2;\n",
            // Window functions disable the borrowed path.
            "SELECT k, row_number() OVER (ORDER BY k) AS rn FROM t ORDER BY rn LIMIT 7;\n",
            "SELECT k, rank() OVER (ORDER BY k DESC) AS rk FROM t ORDER BY rk LIMIT 7 OFFSET 2;\n",
            // Aggregates disable the borrowed path.
            "SELECT k, count(*) AS n FROM t GROUP BY k ORDER BY n DESC, k LIMIT 6;\n",
            "SELECT count(*), min(k), max(s) FROM t ORDER BY 1 LIMIT 1;\n",
            // Joins disable the borrowed path.
            "SELECT t.k, p.w FROM t JOIN p ON p.ref = t.id ORDER BY p.w DESC LIMIT 9;\n",
            "SELECT t.k, p.w FROM t LEFT JOIN p ON p.ref = t.id ORDER BY p.w DESC NULLS LAST, t.k LIMIT 8;\n",
            // NOCASE/RTRIM collations disable the borrowed path; explicit
            // BINARY re-enables it.
            "SELECT k, u FROM t ORDER BY u LIMIT 9;\n",
            "SELECT k, u FROM t ORDER BY u DESC LIMIT 9 OFFSET 3;\n",
            "SELECT k, u FROM t ORDER BY u COLLATE BINARY LIMIT 9;\n",
            "SELECT k, s FROM t ORDER BY s COLLATE NOCASE LIMIT 9;\n",
            "SELECT k, s FROM t ORDER BY s COLLATE RTRIM LIMIT 9;\n",
            // Projecting the rowid alias disables the borrowed path.
            "SELECT id, k FROM t ORDER BY k LIMIT 7;\n",
            "SELECT id, s FROM t ORDER BY s DESC LIMIT 7;\n",
            // REAL affinity on any column of the table disables it.
            "SELECT tag, r, v FROM real_t ORDER BY v LIMIT 7;\n",
            "SELECT tag, r, v FROM real_t ORDER BY r DESC LIMIT 7 OFFSET 2;\n",
            "SELECT tag, r, v FROM real_t ORDER BY r NULLS LAST LIMIT 7;\n",
            "SELECT tag, r, v FROM real_t ORDER BY v DESC LIMIT 7 OFFSET 110;\n",
            // Column defaults disable the borrowed path.
            "SELECT tag, v, note FROM defaults_t ORDER BY v LIMIT 7;\n",
            "SELECT tag, v, note FROM defaults_t ORDER BY note, v DESC LIMIT 7 OFFSET 2;\n",
            "SELECT tag, v, extra FROM added_default_t ORDER BY v LIMIT 7;\n",
            "SELECT tag, v, extra FROM added_default_t ORDER BY extra, v DESC LIMIT 7 OFFSET 2;\n",
            // Generated columns disable the borrowed path.
            "SELECT tag, v FROM gen_t ORDER BY v LIMIT 7;\n",
            "SELECT tag, v, doubled FROM gen_t ORDER BY v LIMIT 7;\n",
            "SELECT tag, v, stored_tripled FROM gen_t ORDER BY stored_tripled DESC LIMIT 7 OFFSET 2;\n",
            "SELECT tag, v, doubled FROM gen_t ORDER BY v NULLS LAST LIMIT 7;\n",
            // Projection expressions disable the borrowed path.
            "SELECT tag, v + 1 FROM real_t ORDER BY v LIMIT 5;\n",
        ],
    );
}

/* ------------------------------------------------------------------------- */
/* Fused join fixtures                                                     */
/* ------------------------------------------------------------------------- */

/// Two rowid-alias tables (`a.id`, `b.id`) with 150 rows each.  `b` contains
/// integer, REAL, NULL and negative values, many duplicates in `v` and `w`,
/// and a NOCASE text column.  Additional tables exercise empty, all-NULL,
/// REAL-affinity, defaults, generated-column and non-rowid join fallbacks.
const JOIN_SEED: &str = r#"
CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO a(id, k)
SELECT i, (i * 7) % 29
FROM seq;

CREATE TABLE b(id INTEGER PRIMARY KEY, v, w TEXT COLLATE NOCASE, r REAL);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO b(id, v, w, r)
SELECT i,
       CASE WHEN i % 10 = 0 THEN NULL
            WHEN i % 7 = 0 THEN i - 75
            WHEN i % 5 = 0 THEN (i % 13) * 1.5
            ELSE (i * 3) % 17 - 8 END,
       CASE WHEN i % 9 = 0 THEN NULL
            WHEN i % 4 = 0 THEN printf('Beta%02d', i % 5)
            WHEN i % 4 = 1 THEN printf('BETA%02d', i % 5)
            ELSE printf('beta%02d', i % 5) END,
       CASE WHEN i % 6 = 0 THEN NULL ELSE i * 0.25 END
FROM seq;

CREATE TABLE b_real(id INTEGER PRIMARY KEY, r REAL);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO b_real(id, r)
SELECT i, (i % 9) - 4
FROM seq;

CREATE TABLE b_null(id INTEGER PRIMARY KEY, v INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO b_null(id, v)
SELECT i, NULL
FROM seq;

CREATE TABLE b_empty(id INTEGER PRIMARY KEY, v INTEGER);
CREATE TABLE a_empty(id INTEGER PRIMARY KEY, k INTEGER);

CREATE TABLE a_def(id INTEGER PRIMARY KEY, k INTEGER DEFAULT 5);
CREATE TABLE b_def(id INTEGER PRIMARY KEY, v INTEGER DEFAULT 9);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO a_def(id, k)
SELECT i, (i * 3) % 11
FROM seq;
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO b_def(id, v)
SELECT i, (i * 5) % 13 - 6
FROM seq;

CREATE TABLE a_gen(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    doubled INTEGER GENERATED ALWAYS AS (k * 2) VIRTUAL
);
CREATE TABLE b_gen(id INTEGER PRIMARY KEY, v INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO a_gen(id, k)
SELECT i, (i * 5) % 17
FROM seq;
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 120)
INSERT INTO b_gen(id, v)
SELECT i, (i * 7) % 19 - 9
FROM seq;

CREATE TABLE na(k INTEGER, v INTEGER);
CREATE TABLE nb(k INTEGER, w INTEGER);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO na(k, v)
SELECT i % 37, i
FROM seq;
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 150)
INSERT INTO nb(k, w)
SELECT i % 37, (i * 11) % 23 - 11
FROM seq;
"#;

#[test]
fn fused_join_direct_count_with_rowid_bounds() {
    let fixture = Fixture::new("join_count", JOIN_SEED);
    assert_parity(
        "join_count",
        fixture.db(),
        &[
            // No WHERE: direct left scan with no bounds.
            "SELECT count(*) FROM a JOIN b ON a.id = b.id;\n",
            "SELECT count(*) FROM a INNER JOIN b ON a.id = b.id;\n",
            "SELECT count(*) FROM a JOIN b ON b.id = a.id;\n",
            // Single upper bound.
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 60;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id <= 60;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE 60 > a.id;\n",
            // Single lower bound.
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id > 100;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id >= 100;\n",
            // BETWEEN and equivalent explicit two-sided bounds.
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 30 AND 90;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id >= 30 AND a.id <= 90;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id > 30 AND a.id < 90;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 90 AND a.id > 30;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 1 AND 500;\n",
            // Empty ranges.
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 1;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id >= 151;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 151 AND 200;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 90 AND 30;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id = 42;\n",
            // A non-rowid conjunct prevents replacing the filter with scan
            // bounds; it still must match the oracle.
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 80 AND a.k > 10;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 20 AND 120 AND a.k % 2 = 0;\n",
            "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 80 AND b.v IS NOT NULL;\n",
            // Empty left/right tables.
            "SELECT count(*) FROM a JOIN b_empty ON a.id = b_empty.id;\n",
            "SELECT count(*) FROM a JOIN b_empty ON a.id = b_empty.id WHERE a.id < 80;\n",
            "SELECT count(*) FROM a_empty JOIN b ON a_empty.id = b.id WHERE a_empty.id < 80;\n",
            "SELECT count(*) FROM a_empty JOIN b_empty ON a_empty.id = b_empty.id;\n",
            // All-NULL right column still joins and counts.
            "SELECT count(*) FROM a JOIN b_null ON a.id = b_null.id WHERE a.id < 80;\n",
            // Defaults on either side fall back and match.
            "SELECT count(*) FROM a_def JOIN b ON a_def.id = b.id WHERE a_def.id < 80;\n",
            "SELECT count(*) FROM a JOIN b_def ON a.id = b_def.id WHERE a.id < 80;\n",
            // Generated columns fall back and match.
            "SELECT count(*) FROM a_gen JOIN b_gen ON a_gen.id = b_gen.id WHERE a_gen.id < 80;\n",
            // Non-rowid join keys fall back and match.
            "SELECT count(*) FROM na JOIN nb ON na.k = nb.k;\n",
            "SELECT count(*) FROM na JOIN nb ON na.k = nb.k WHERE na.k < 20;\n",
        ],
    );
}

#[test]
fn fused_join_direct_group_decode_matrix() {
    let fixture = Fixture::new("join_group", JOIN_SEED);
    assert_parity(
        "join_group",
        fixture.db(),
        &[
            // Direct group over a stored right column with mixed INTEGER,
            // REAL, NULL and negative values, with duplicates.
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 80 GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 7 AS g, count(*) FROM a JOIN b ON a.id = b.id GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id <= 60 GROUP BY g ORDER BY g DESC;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id > 100 GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id >= 100 GROUP BY g ORDER BY g DESC;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 25 AND 125 GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id >= 40 AND a.id <= 120 GROUP BY g ORDER BY g DESC;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 80 AND a.k > 10 GROUP BY g ORDER BY g;\n",
            // Direct rowid-alias group decode.
            "SELECT b.id % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 90 GROUP BY g ORDER BY g;\n",
            "SELECT b.id % 13 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 60 AND 140 GROUP BY g ORDER BY g DESC;\n",
            "SELECT b.id % 10 AS g, count(*) FROM a JOIN b ON b.id = a.id WHERE a.id >= 50 AND a.id < 130 GROUP BY g ORDER BY g;\n",
            // REAL right column in the right table (including REAL affinity
            // conversion when SQLite stores exact integers compactly).
            "SELECT b.r % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 100 GROUP BY g ORDER BY g;\n",
            "SELECT b.r % 5 AS g, count(*) FROM a JOIN b ON a.id = b.id GROUP BY g ORDER BY g DESC;\n",
            "SELECT b_real.r % 10 AS g, count(*) FROM a JOIN b_real ON a.id = b_real.id WHERE a.id < 120 GROUP BY g ORDER BY g;\n",
            "SELECT b_real.r % 7 AS g, count(*) FROM a JOIN b_real ON a.id = b_real.id WHERE a.id >= 40 AND a.id <= 140 GROUP BY g ORDER BY g DESC;\n",
            // Empty result and all-NULL group column.
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 1 GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 151 AND 200 GROUP BY g ORDER BY g;\n",
            "SELECT b_empty.v % 10 AS g, count(*) FROM a JOIN b_empty ON a.id = b_empty.id GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a_empty JOIN b ON a_empty.id = b.id GROUP BY g ORDER BY g;\n",
            "SELECT b_null.v % 10 AS g, count(*) FROM a JOIN b_null ON a.id = b_null.id WHERE a.id < 80 GROUP BY g ORDER BY g;\n",
            // Collation fallbacks on the right table.
            "SELECT b.w, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 100 GROUP BY b.w ORDER BY b.w;\n",
            "SELECT b.w, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 100 GROUP BY b.w ORDER BY b.w DESC;\n",
            "SELECT b.w, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 100 GROUP BY b.w COLLATE BINARY ORDER BY b.w;\n",
            "SELECT b.w, count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 20 AND 120 GROUP BY b.w ORDER BY count(*) DESC, b.w;\n",
            // Defaults on the right or left table fall back.
            "SELECT b_def.v % 10 AS g, count(*) FROM a JOIN b_def ON a.id = b_def.id WHERE a.id < 80 GROUP BY g ORDER BY g;\n",
            "SELECT b.v % 10 AS g, count(*) FROM a_def JOIN b ON a_def.id = b.id WHERE a_def.id < 80 GROUP BY g ORDER BY g;\n",
            // Generated columns fall back.
            "SELECT b_gen.v % 10 AS g, count(*) FROM a_gen JOIN b_gen ON a_gen.id = b_gen.id WHERE a_gen.id < 80 GROUP BY g ORDER BY g;\n",
            // Non-rowid joins fall back.
            "SELECT nb.w % 10 AS g, count(*) FROM na JOIN nb ON na.k = nb.k GROUP BY g ORDER BY g;\n",
            "SELECT nb.w % 5 AS g, count(*) FROM na JOIN nb ON na.k = nb.k WHERE na.k < 20 GROUP BY g ORDER BY g;\n",
        ],
    );
}
