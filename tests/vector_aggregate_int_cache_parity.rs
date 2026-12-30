//! Differential parity tests for the vector aggregate direct integer-key cache
//! and grouped aggregate fast paths added in commit 3d43f6e.
//!
//! Every case runs through both this crate's CLI (`rusty-sqlite`) and the
//! reference SQLite 3.55.0 CLI in `no rust/sqlite3`, against the same fixture
//! database. Exit status, stdout bytes and stderr bytes must match exactly.
//! Each test owns a fresh database under `/tmp/opencode` and removes it on
//! drop.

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

/// Runs each query on the oracle and on our CLI with the vector path enabled,
/// comparing exit status, stdout and stderr byte-for-byte.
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
        if expected.status.code() != actual.status.code()
            || expected.stdout != actual.stdout
            || expected.stderr != actual.stderr
        {
            failures.push(format!(
                "query: {sql}\n  oracle: {}\n  ours:   {}",
                describe(&expected),
                describe(&actual),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector aggregate int-cache parity failures:\n{}",
        failures.join("\n\n")
    );
}

/// Checks that both `RUSTY_VECTOR=off` and the default vector path agree with
/// the reference CLI for each query.
fn assert_parity_vector_on_and_off(label: &str, db: &Path, queries: &[&str]) {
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
        for (mode, vector_env) in [("on", None), ("off", Some("off"))] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code()
                || expected.stdout != actual.stdout
                || expected.stderr != actual.stderr
            {
                failures.push(format!(
                    "query ({mode}): {sql}\n  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector on/off parity failures:\n{}",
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
            "rusty-sqlite-vector-agg-int-cache-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        assert!(
            output.status.success(),
            "failed to seed fixture `{name}`:\n{}",
            describe(&output)
        );
        assert!(
            output.stderr.is_empty(),
            "unexpected seed stderr for fixture `{name}`: {:?}",
            String::from_utf8_lossy(&output.stderr)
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
///   * `g`: 400 rows with negative, zero, duplicate and NULL integer keys,
///     mixed-type `mix` values, REAL, NOCASE and BINARY text columns, and
///     `NULLable` integer/REAL aggregate inputs.
///   * `many`: 1200 rows spanning multiple vector batches, with 600 distinct
///     integer keys (including negatives and keys colliding modulo 256), plus
///     duplicates, INTEGER extremes and NULLs.
///   * `types`: mixed INTEGER/REAL/TEXT/BLOB/NULL group keys, including both
///     `1` before `1.0` and `2.0` before `2`.
///   * `texts`: NOCASE and BINARY text columns with case variants, trailing
///     spaces, empty strings and NULLs.
///   * `empty` and `allnull`: empty and all-NULL tables.
///   * `j1`/`j2`: rowid-keyed join fixture for the fused inner-join aggregate
///     path; `n1`/`n2`: USING/NATURAL fallback fixture.
const SEED: &str = r"
CREATE TABLE g(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    mix,
    rt REAL,
    txt TEXT COLLATE NOCASE,
    btxt TEXT COLLATE BINARY,
    va INTEGER,
    vr REAL
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 400)
INSERT INTO g(id, k, mix, rt, txt, btxt, va, vr)
SELECT i,
    CASE
        WHEN i % 19 = 0 THEN NULL
        WHEN i % 23 = 0 THEN 0
        WHEN i % 13 = 0 THEN -i
        ELSE (i * 7) % 61 - 30
    END,
    CASE i % 9
        WHEN 0 THEN NULL
        WHEN 1 THEN 1
        WHEN 2 THEN 1.0
        WHEN 3 THEN '1'
        WHEN 4 THEN 'Alpha'
        WHEN 5 THEN 'alpha'
        WHEN 6 THEN i % 5
        WHEN 7 THEN (i % 5) * 1.0
        ELSE 'T' || (i % 4)
    END,
    CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 17) * 0.5 - 3.0 END,
    CASE i % 10
        WHEN 0 THEN NULL
        WHEN 1 THEN 'Alpha'
        WHEN 2 THEN 'alpha'
        WHEN 3 THEN 'beta'
        WHEN 4 THEN 'Beta'
        WHEN 5 THEN 'Zeta'
        WHEN 6 THEN ''
        WHEN 7 THEN 'a'
        ELSE printf('t%02d', i % 12)
    END,
    CASE i % 8
        WHEN 0 THEN NULL
        WHEN 1 THEN 'Alpha'
        WHEN 2 THEN 'alpha'
        WHEN 3 THEN 'beta '
        WHEN 4 THEN 'Beta'
        WHEN 5 THEN 'zeta'
        WHEN 6 THEN ''
        ELSE printf('B%02d', i % 7)
    END,
    CASE WHEN i % 7 = 0 THEN NULL ELSE (i % 31) - 15 END,
    CASE WHEN i % 6 = 0 THEN NULL ELSE (i % 19) * 1.25 - 5.0 END
FROM seq;

CREATE TABLE many(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    v INTEGER,
    r REAL,
    s TEXT
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1200)
INSERT INTO many(id, k, v, r, s)
SELECT i,
    CASE
        WHEN i <= 600 THEN i - 300
        WHEN i <= 900 THEN ((i - 601) % 7) - 3
        ELSE CASE (i % 6)
            WHEN 0 THEN -9223372036854775808
            WHEN 1 THEN 9223372036854775807
            WHEN 2 THEN -257
            WHEN 3 THEN 257
            WHEN 4 THEN 0
            ELSE NULL
        END
    END,
    CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 37) - 18 END,
    CASE WHEN i % 9 = 0 THEN NULL ELSE (i % 23) * 0.5 END,
    CASE WHEN i % 5 = 0 THEN NULL WHEN i % 2 = 0 THEN 'even' ELSE 'Odd' END
FROM seq;

CREATE TABLE bigints(k INTEGER, v INTEGER);
INSERT INTO bigints VALUES
    (9007199254740992, 1),
    (9007199254740993, 2),
    (9223372036854775806, 3),
    (9223372036854775807, 4),
    (-9007199254740992, 5),
    (-9007199254740993, 6),
    (-9223372036854775807, 7),
    (-9223372036854775808, 8);

CREATE TABLE types(k, v);
INSERT INTO types VALUES
    (1, 10),
    (1.0, 20),
    (1, 30),
    ('1', 40),
    (2.0, 50),
    (2, 60),
    (NULL, 70),
    (CAST('NaN' AS REAL), 80),
    (0.0/0.0, 90),
    (1.5, 100),
    ('Alpha', 110),
    ('alpha', 120),
    (-0.0, 130),
    (0, 140),
    (x'31', 150);

CREATE TABLE texts(
    t TEXT COLLATE NOCASE,
    b TEXT COLLATE BINARY,
    v INTEGER
);
INSERT INTO texts VALUES
    ('Alpha', 'Alpha', 1),
    ('alpha', 'alpha', 2),
    ('ALPHA', 'ALPHA', 3),
    ('beta', 'beta', 4),
    ('Beta', 'Beta', 5),
    ('beta ', 'beta ', 6),
    ('', '', 7),
    (' ', ' ', 8),
    (NULL, NULL, 9),
    ('Alpha', 'alpha', 10);

CREATE TABLE empty(k INTEGER, v INTEGER, r REAL, t TEXT);

CREATE TABLE allnull(k INTEGER, v INTEGER, r REAL, t TEXT);
INSERT INTO allnull VALUES
    (NULL, NULL, NULL, NULL),
    (NULL, NULL, NULL, NULL),
    (NULL, NULL, NULL, NULL);

CREATE TABLE allnull_then_val(k INTEGER, v INTEGER, t TEXT);
INSERT INTO allnull_then_val VALUES
    (NULL, NULL, NULL),
    (NULL, NULL, NULL),
    (NULL, 5, 'x');

CREATE TABLE j1(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER, txt TEXT COLLATE NOCASE);
INSERT INTO j1 VALUES
    (1, 1, 10, 'Alpha'),
    (2, 2, 20, 'beta'),
    (3, 3, 30, 'Gamma'),
    (4, NULL, 40, 'delta'),
    (5, 5, 50, 'Epsilon'),
    (6, 2, 60, 'zeta'),
    (7, 8, 70, 'Eta'),
    (8, 1, 80, 'theta'),
    (9, 4, 90, 'iota'),
    (10, 0, 100, 'kappa'),
    (11, 2, 110, 'lambda'),
    (12, NULL, 120, NULL);

CREATE TABLE j2(id INTEGER PRIMARY KEY, k INTEGER, w INTEGER, txt TEXT COLLATE NOCASE);
INSERT INTO j2 VALUES
    (-2, -1, 1, 'neg'),
    (0, 0, 2, 'zero'),
    (1, 9, 3, 'Alpha'),
    (2, 8, 4, 'beta'),
    (3, 7, NULL, 'gamma'),
    (5, 5, 6, 'delta'),
    (10, 10, 7, 'epsilon');

CREATE TABLE n1(k INTEGER, v INTEGER);
INSERT INTO n1 VALUES (1, 10), (2, 20), (2, 21), (3, 30), (NULL, 40);

CREATE TABLE n2(k INTEGER, w INTEGER);
INSERT INTO n2 VALUES (2, 5), (2, 6), (3, 7), (4, 8), (NULL, 9);
";

#[test]
fn integer_group_keys_direct_cache_and_mod_buckets() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("int_keys");
    let db = fixture.db();
    assert_parity(
        "int_keys",
        db,
        &[
            // No GROUP BY: ungrouped aggregate fast path over every aggregate.
            "SELECT count(*), count(k), count(va), count(vr), count(txt), sum(va), sum(vr), avg(va), avg(vr), min(va), max(va), min(txt), max(txt), min(btxt), max(btxt), total(va), total(vr), typeof(sum(va)), typeof(total(va)), typeof(avg(vr)) FROM g;",
            // GROUP BY an integer column, with and without ORDER BY.
            "SELECT k, count(*), count(va), sum(va), sum(vr), avg(va), avg(vr), min(va), max(va), min(txt), max(txt), total(va), total(vr) FROM g GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(va), min(vr), max(vr) FROM g GROUP BY k;",
            // Integer group keys are cached directly; check repeated groups and
            // negative/zero/NULL keys.
            "SELECT k, count(*), sum(va), min(va), max(va) FROM g WHERE k IN (-13, -5, 0, 1, 5, 30) GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(va) FROM g WHERE k < 0 GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(va) FROM g WHERE k IS NULL GROUP BY k;",
            // Modulo buckets with positive, negative, zero and one divisors.
            "SELECT k % 3, count(*), sum(va), min(vr), max(vr) FROM g GROUP BY k % 3 ORDER BY 1;",
            "SELECT k % 3 AS bucket, count(*), sum(va), total(vr) FROM g GROUP BY bucket;",
            "SELECT k % -3, count(*), sum(va) FROM g GROUP BY k % -3 ORDER BY 1;",
            "SELECT k % 5, count(*), sum(vr), min(va), max(va) FROM g GROUP BY k % 5;",
            "SELECT k % 0, count(*), sum(va), min(va), max(va) FROM g GROUP BY k % 0;",
            "SELECT k % 1, count(*), sum(va) FROM g GROUP BY k % 1;",
            "SELECT k % 3, count(*), sum(va) FROM g WHERE k IS NOT NULL GROUP BY k % 3 ORDER BY 1;",
            "SELECT k % 4, count(*), sum(va) FROM g WHERE va IS NOT NULL GROUP BY k % 4 ORDER BY 1;",
            // General (non-fast) GROUP BY expressions still go through the
            // aggregate machinery and must match.
            "SELECT abs(k) % 100, count(*), sum(va) FROM g GROUP BY abs(k) % 100 ORDER BY 1;",
            "SELECT -k, count(*), sum(va) FROM g GROUP BY -k ORDER BY 1;",
            // More than INT_CACHE_LEN (256) distinct keys across multiple
            // batches, with negative keys, modulo-256 collisions, duplicates,
            // and INTEGER min/max values.
            "SELECT k, count(*), sum(v), min(v), max(v) FROM many GROUP BY k ORDER BY k;",
            "SELECT k % 256, count(*), sum(v), min(v), max(v) FROM many GROUP BY k % 256 ORDER BY 1;",
            "SELECT k % 17, count(*), sum(v), avg(v), total(r), min(s), max(s) FROM many GROUP BY k % 17 ORDER BY 1;",
            "SELECT k, count(*), sum(v) FROM many WHERE k BETWEEN -5 AND 5 GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(v) FROM many WHERE k IN (-9223372036854775808, -257, -1, 0, 1, 257, 9223372036854775807) GROUP BY k ORDER BY k;",
            "SELECT k % 3, count(*), sum(v) FROM many WHERE k IN (-9223372036854775808, 9223372036854775807, -257, 257) GROUP BY k % 3 ORDER BY 1;",
            "SELECT k % -1, count(*), sum(v) FROM many GROUP BY k % -1;",
            "SELECT k % 0, count(*), sum(v) FROM many GROUP BY k % 0;",
            // Adjacent large integers share an f64 hash but are distinct groups.
            "SELECT k, count(*), sum(v) FROM bigints GROUP BY k ORDER BY k;",
            "SELECT k % 256, count(*), sum(v) FROM bigints GROUP BY k % 256 ORDER BY 1;",
            "SELECT k % 3, count(*), sum(v) FROM bigints GROUP BY k % 3 ORDER BY 1;",
            // Fallback shapes: LIMIT/OFFSET, DISTINCT aggregates, FILTER,
            // HAVING, and SELECT DISTINCT.
            "SELECT k, count(*), sum(v), min(r), max(r), min(s), max(s) FROM many GROUP BY k ORDER BY k LIMIT 20;",
            "SELECT k % 3, count(*), sum(v) FROM many GROUP BY k % 3 ORDER BY 1 LIMIT 2 OFFSET 1;",
            "SELECT k % 7, count(DISTINCT k), sum(DISTINCT v), total(DISTINCT r) FROM many GROUP BY k % 7 ORDER BY 1;",
            "SELECT k % 7, count(*) FILTER (WHERE v > 0), sum(v) FILTER (WHERE v IS NOT NULL), min(r) FILTER (WHERE k < 0), max(s) FILTER (WHERE k >= 0) FROM many GROUP BY k % 7 ORDER BY 1;",
            "SELECT k % 7, count(*), sum(v) FROM many GROUP BY k % 7 HAVING count(*) > 40 ORDER BY 1;",
            "SELECT DISTINCT k % 7, count(*), sum(v) FROM many GROUP BY k % 7 ORDER BY 1;",
        ],
    );
}

#[test]
fn mixed_group_keys_types_and_collations() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("mixed_keys");
    let db = fixture.db();
    assert_parity(
        "mixed_keys",
        db,
        &[
            // Mixed INTEGER/REAL/TEXT/BLOB/NULL keys; 1 and 1.0 share a
            // group, and the first-seen key representation is preserved.
            "SELECT quote(k), typeof(k), count(*), sum(v), min(v), max(v) FROM types GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), quote(k), count(*), sum(v) FROM types GROUP BY k;",
            "SELECT typeof(k), count(*), sum(v) FROM types GROUP BY typeof(k) ORDER BY 1;",
            "SELECT quote(k), count(*), sum(v), min(v), max(v) FROM types GROUP BY k % 2 ORDER BY 1;",
            "SELECT quote(k), typeof(k), count(*), sum(v) FROM types GROUP BY k % 0 ORDER BY 1;",
            "SELECT quote(k), count(*) FROM types GROUP BY k + 0 ORDER BY 1;",
            "SELECT quote(k), count(*) FROM types GROUP BY quote(k) ORDER BY 1;",
            "SELECT quote(k), count(*), sum(v) FROM types GROUP BY k, k ORDER BY k;",
            "SELECT count(*), quote(k) FROM types GROUP BY NULL ORDER BY 1;",
            // Mixed-type group key column in `g`.
            "SELECT mix, typeof(mix), count(*), sum(va), min(va), max(va) FROM g GROUP BY mix ORDER BY mix;",
            "SELECT mix % 3, count(*), sum(va) FROM g GROUP BY mix % 3 ORDER BY 1;",
            "SELECT rt % 3, count(*), sum(va), total(vr) FROM g GROUP BY rt % 3 ORDER BY 1;",
            "SELECT txt % 2, count(*), sum(va) FROM g WHERE txt IS NOT NULL GROUP BY txt % 2 ORDER BY 1;",
            // Text grouping under NOCASE vs BINARY collations.
            "SELECT t, count(*), sum(v), min(v), max(v) FROM texts GROUP BY t ORDER BY t;",
            "SELECT b, count(*), sum(v), min(v), max(v) FROM texts GROUP BY b ORDER BY b;",
            "SELECT t COLLATE BINARY, count(*), sum(v) FROM texts GROUP BY t COLLATE BINARY ORDER BY 1;",
            "SELECT b COLLATE NOCASE, count(*), sum(v) FROM texts GROUP BY b COLLATE NOCASE ORDER BY 1;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t, b;",
            // Multiple grouping keys (key_width > 1 fast path).
            "SELECT k, mix, count(*), sum(va), min(va), max(va) FROM g GROUP BY k, mix ORDER BY k, mix;",
            "SELECT k % 3, mix, count(*), sum(va) FROM g GROUP BY k % 3, mix ORDER BY 1, 2;",
            "SELECT k, count(*), sum(v) FROM many GROUP BY k, k % 5 ORDER BY k LIMIT 15;",
            "SELECT k % 3, count(*), sum(v) FROM many GROUP BY k % 3 ORDER BY k % 3 DESC;",
            // Duplicate groups and all-NULL grouping.
            "SELECT quote(k), count(*), sum(v) FROM types WHERE k IS NULL GROUP BY k;",
            "SELECT k, count(*), sum(v) FROM allnull GROUP BY k;",
        ],
    );
}

#[test]
fn empty_all_null_distinct_and_filter_aggregates() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("empty_nulls");
    let db = fixture.db();
    assert_parity(
        "empty_nulls",
        db,
        &[
            // Empty table: ungrouped aggregate still yields one row.
            "SELECT count(*), count(k), count(v), count(r), count(t), sum(v), sum(r), avg(v), avg(r), total(v), total(r), min(v), max(v), min(r), max(r), min(t), max(t), typeof(sum(v)), typeof(total(v)), typeof(avg(v)) FROM empty;",
            "SELECT k, count(*), sum(v) FROM empty GROUP BY k;",
            "SELECT k % 3, count(*), sum(v) FROM empty GROUP BY k % 3 ORDER BY 1;",
            "SELECT count(DISTINCT v), count(*) FILTER (WHERE v > 0), sum(v) FILTER (WHERE v IS NOT NULL) FROM empty;",
            // All-NULL table.
            "SELECT count(*), count(k), count(v), count(r), count(t), sum(v), sum(r), avg(v), avg(r), total(v), total(r), min(v), max(v), min(r), max(r), min(t), max(t), typeof(sum(v)), typeof(total(v)), typeof(avg(v)) FROM allnull;",
            "SELECT quote(k), typeof(k), count(*), count(v), sum(v), avg(v), total(v), min(v), max(v), min(t), max(t) FROM allnull GROUP BY k;",
            "SELECT k, count(*), sum(v) FROM allnull GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(v) FROM allnull_then_val GROUP BY k ORDER BY k;",
            // WHERE matching no rows / only NULLs.
            "SELECT count(*), count(va), sum(va), avg(va), total(va), min(va), max(va), min(txt), max(txt), typeof(sum(va)), typeof(total(va)) FROM g WHERE k > 100000;",
            "SELECT k, count(*), sum(va) FROM g WHERE k > 100000 GROUP BY k;",
            "SELECT count(*), count(va), sum(va), avg(va), total(va), min(va), max(va) FROM g WHERE k IS NULL;",
            // DISTINCT aggregates fall back off the vector path.
            "SELECT count(DISTINCT k), count(DISTINCT mix), sum(DISTINCT va), avg(DISTINCT vr), total(DISTINCT va), min(DISTINCT va), max(DISTINCT va), min(DISTINCT txt), max(DISTINCT txt) FROM g;",
            "SELECT k % 5, count(DISTINCT va), sum(DISTINCT va), total(DISTINCT vr), min(DISTINCT txt), max(DISTINCT txt) FROM g GROUP BY k % 5 ORDER BY 1;",
            // FILTER aggregates also fall back.
            "SELECT count(*) FILTER (WHERE k IS NOT NULL), count(va) FILTER (WHERE va > 0), sum(va) FILTER (WHERE va > 0), avg(va) FILTER (WHERE k < 0), total(vr) FILTER (WHERE vr IS NOT NULL), min(txt) FILTER (WHERE va IS NOT NULL), max(btxt) FILTER (WHERE k >= 0) FROM g;",
            "SELECT k % 4, count(*) FILTER (WHERE va IS NOT NULL), sum(va) FILTER (WHERE va > 0), min(txt) FILTER (WHERE va IS NOT NULL), max(vr) FILTER (WHERE k < 0) FROM g GROUP BY k % 4 ORDER BY 1;",
            "SELECT count(DISTINCT va) FILTER (WHERE va > 0), sum(DISTINCT va) FILTER (WHERE va < 0) FROM g;",
        ],
    );
}

#[test]
fn min_max_collation_and_aggregate_typing_fast_paths() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("min_max_types");
    let db = fixture.db();
    assert_parity(
        "min_max_types",
        db,
        &[
            // Aggregate result typing without GROUP BY.
            "SELECT typeof(count(*)), typeof(count(va)), typeof(sum(va)), typeof(avg(va)), typeof(total(va)), typeof(min(va)), typeof(max(va)), typeof(min(vr)), typeof(max(vr)), typeof(sum(vr)), typeof(avg(vr)), typeof(total(vr)) FROM g;",
            // Aggregate result typing per integer group.
            "SELECT k, typeof(sum(va)), typeof(avg(va)), typeof(total(va)), typeof(min(va)), typeof(max(va)), typeof(sum(vr)), typeof(avg(vr)), typeof(total(vr)), typeof(min(vr)), typeof(max(vr)) FROM g GROUP BY k ORDER BY k;",
            // Mixed-type min/max across storage classes.
            "SELECT min(k), max(k), typeof(min(k)), typeof(max(k)) FROM types;",
            "SELECT min(mix), max(mix), typeof(min(mix)), typeof(max(mix)) FROM g;",
            "SELECT typeof(min(k)), typeof(max(k)), typeof(min(mix)), typeof(max(mix)) FROM g GROUP BY k % 3 ORDER BY 1;",
            // Integer, REAL and text min/max with collations on the fast path.
            "SELECT k, min(va), max(va), min(vr), max(vr), min(txt), max(txt), min(btxt), max(btxt), count(*), sum(va), total(vr) FROM g GROUP BY k ORDER BY k;",
            "SELECT min(txt), max(txt), min(btxt), max(btxt), min(txt COLLATE BINARY), max(txt COLLATE BINARY), min(btxt COLLATE NOCASE), max(btxt COLLATE NOCASE) FROM g WHERE txt IS NOT NULL;",
            "SELECT k % 5, min(txt), max(txt), min(btxt), max(btxt), min(va), max(va), min(vr), max(vr) FROM g GROUP BY k % 5 ORDER BY 1;",
            "SELECT min(t), max(t), min(b), max(b), min(v), max(v) FROM texts;",
            "SELECT t, min(v), max(v), min(b), max(b) FROM texts GROUP BY t ORDER BY t;",
            "SELECT b, min(v), max(v), min(t), max(t) FROM texts GROUP BY b ORDER BY b;",
            "SELECT min(va), max(va), min(vr), max(vr), min(txt COLLATE NOCASE), max(txt COLLATE NOCASE) FROM g WHERE k < 0;",
            // Deferred min/max across multiple batches and many groups.
            "SELECT k % 11, min(v), max(v), min(r), max(r), min(s), max(s), count(*) FROM many GROUP BY k % 11 ORDER BY 1;",
            "SELECT min(v), max(v), min(r), max(r), min(s), max(s), count(*), sum(v), total(r), avg(v) FROM many;",
            "SELECT k, min(v), max(v), min(s), max(s) FROM many GROUP BY k ORDER BY k;",
            "SELECT k, min(va), max(va), sum(va), count(va), avg(va), total(va) FROM g GROUP BY k ORDER BY k DESC LIMIT 10;",
        ],
    );
}

#[test]
fn join_fused_fast_path_and_fallback_shapes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("joins");
    let db = fixture.db();
    assert_parity(
        "joins",
        db,
        &[
            // Fused inner-join aggregate fast path: ungrouped and grouped.
            "SELECT count(*), count(j1.k), count(j2.id), count(j1.v), count(j2.w), count(j1.txt), count(j2.txt), sum(j1.v), sum(j2.w), avg(j1.v), avg(j2.w), min(j1.v), max(j1.v), min(j2.txt), max(j2.txt), total(j1.v), total(j2.w), typeof(sum(j1.v)), typeof(total(j2.w)), typeof(avg(j1.v)) FROM j1 JOIN j2 ON j1.k = j2.id;",
            "SELECT j1.k, count(*), sum(j1.v), sum(j2.w), avg(j2.w), min(j1.v), max(j1.v), min(j2.txt), max(j2.txt), total(j1.v), total(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            "SELECT j1.k, count(*), sum(j1.v), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k;",
            "SELECT j1.k % 3, count(*), sum(j1.v), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k % 3 ORDER BY 1;",
            "SELECT j1.k % -3, count(*), sum(j1.v), total(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k % -3 ORDER BY 1;",
            "SELECT j1.k % 0, count(*), sum(j1.v) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k % 0;",
            "SELECT j2.k, count(*), sum(j1.v), sum(j2.w), min(j2.w), max(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j2.k ORDER BY j2.k;",
            "SELECT j1.k, j2.k, count(*), sum(j1.v), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k, j2.k ORDER BY 1, 2;",
            "SELECT j1.txt, count(*), sum(j1.v), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.txt ORDER BY j1.txt;",
            // Fused path with left-table WHERE predicates.
            "SELECT j1.k, count(*), sum(j1.v), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id WHERE j1.v > 25 GROUP BY j1.k ORDER BY j1.k;",
            "SELECT count(*), sum(j1.v), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id WHERE j1.v BETWEEN 20 AND 90;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id WHERE j1.v IS NOT NULL AND j1.k >= 2 GROUP BY j1.k ORDER BY j1.k;",
            // ORDER BY variants on the fused path and fallback sort shapes.
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY count(*) DESC, j1.k ASC;",
            "SELECT j1.k, count(*) AS c, sum(j2.w) AS s FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY s DESC, c ASC;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY 1 DESC;",
            "SELECT j1.txt, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.txt ORDER BY j1.txt COLLATE BINARY DESC;",
            "SELECT j1.txt, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.txt ORDER BY j1.txt NULLS LAST;",
            // DISTINCT/FILTER aggregates over the join fall back.
            "SELECT count(DISTINCT j2.w), sum(DISTINCT j1.v) FROM j1 JOIN j2 ON j1.k = j2.id;",
            "SELECT j1.k, count(DISTINCT j2.w), sum(DISTINCT j1.v) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            "SELECT count(*) FILTER (WHERE j1.k > 1), sum(j1.v) FILTER (WHERE j2.w IS NOT NULL) FROM j1 JOIN j2 ON j1.k = j2.id;",
            "SELECT j1.k, count(*) FILTER (WHERE j2.w > 3), sum(j1.v) FILTER (WHERE j2.w IS NOT NULL) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            // LEFT / RIGHT / FULL join fallbacks.
            "SELECT count(*), count(j1.id), count(j2.id), sum(j1.v), sum(j2.w), avg(j2.w), total(j2.w), min(j2.w), max(j2.w) FROM j1 LEFT JOIN j2 ON j1.k = j2.id;",
            "SELECT j1.k, count(*), count(j2.id), sum(j1.v), sum(j2.w), total(j2.w), avg(j2.w), min(j2.w), max(j2.w) FROM j1 LEFT JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            "SELECT count(*), count(j1.id), count(j2.id), sum(j1.v), sum(j2.w) FROM j1 RIGHT JOIN j2 ON j1.k = j2.id;",
            "SELECT j1.k, count(*), sum(j1.v), sum(j2.w) FROM j1 RIGHT JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            "SELECT count(*), count(j1.id), count(j2.id), sum(j1.v), sum(j2.w) FROM j1 FULL JOIN j2 ON j1.k = j2.id;",
            "SELECT j1.k, count(*), sum(j1.v), sum(j2.w) FROM j1 FULL JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            // USING / NATURAL join fallbacks.
            "SELECT count(*), sum(n1.v), sum(n2.w), min(n2.w), max(n2.w) FROM n1 JOIN n2 USING(k);",
            "SELECT k, count(*), sum(n1.v), sum(n2.w), total(n2.w), avg(n2.w), min(n2.w), max(n2.w) FROM n1 JOIN n2 USING(k) GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(n1.v), sum(n2.w) FROM n1 LEFT JOIN n2 USING(k) GROUP BY k ORDER BY k;",
            "SELECT count(*), sum(n1.v), sum(n2.w) FROM n1 NATURAL JOIN n2;",
            "SELECT k, count(*), sum(n1.v), sum(n2.w), min(n2.w), max(n2.w) FROM n1 NATURAL JOIN n2 GROUP BY k ORDER BY k;",
            "SELECT k, count(*), sum(n1.v), sum(n2.w) FROM n1 NATURAL LEFT JOIN n2 GROUP BY k ORDER BY k;",
            // HAVING / LIMIT / OFFSET / SELECT DISTINCT fallbacks.
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k HAVING count(*) > 1 ORDER BY j1.k;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k HAVING sum(j2.w) >= 5 ORDER BY j1.k;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k LIMIT 3;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k LIMIT 2 OFFSET 1;",
            "SELECT DISTINCT j1.k, count(*) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            // Non-rowid join keys and join-key expressions fall back.
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.v = j2.w GROUP BY j1.k ORDER BY j1.k;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k + 0 = j2.id GROUP BY j1.k ORDER BY j1.k;",
            // Single-table HAVING is handled by the vector aggregate path.
            "SELECT k % 3, count(*), sum(va) FROM g GROUP BY k % 3 HAVING count(*) > 20 ORDER BY 1;",
            "SELECT k % 3, count(*), sum(va) FROM g GROUP BY k % 3 HAVING sum(va) > 0 ORDER BY 1;",
        ],
    );
}

#[test]
fn vector_on_and_off_both_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("on_off");
    let db = fixture.db();
    assert_parity_vector_on_and_off(
        "on_off",
        db,
        &[
            "SELECT count(*), count(k), sum(va), avg(vr), min(va), max(va), min(txt), max(txt), total(vr) FROM g;",
            "SELECT k, count(*), sum(va), min(vr), max(vr) FROM g GROUP BY k ORDER BY k;",
            "SELECT k % 3, count(*), sum(va), min(vr), max(vr) FROM g GROUP BY k % 3 ORDER BY 1;",
            "SELECT k % -3, count(*), sum(va) FROM g GROUP BY k % -3 ORDER BY 1;",
            "SELECT k % 0, count(*), sum(va) FROM g GROUP BY k % 0;",
            "SELECT quote(k), typeof(k), count(*), sum(v) FROM types GROUP BY k ORDER BY k;",
            "SELECT mix, count(*), sum(va) FROM g GROUP BY mix ORDER BY mix;",
            "SELECT min(t), max(t), min(b), max(b) FROM texts GROUP BY t ORDER BY t;",
            "SELECT k, count(*), sum(v), min(r), max(r) FROM many GROUP BY k ORDER BY k;",
            "SELECT k % 256, count(*), sum(v) FROM many GROUP BY k % 256 ORDER BY 1;",
            "SELECT count(*), sum(v), avg(v), total(v), min(v), max(v) FROM empty;",
            "SELECT count(*), sum(v), total(v), min(v), max(v) FROM allnull;",
            "SELECT j1.k, count(*), sum(j1.v), sum(j2.w), min(j2.w), max(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            "SELECT j1.k % 3, count(*), sum(j2.w) FROM j1 JOIN j2 ON j1.k = j2.id GROUP BY j1.k % 3 ORDER BY 1;",
            "SELECT j1.k, count(*), sum(j2.w) FROM j1 LEFT JOIN j2 ON j1.k = j2.id GROUP BY j1.k ORDER BY j1.k;",
            "SELECT k % 7, count(DISTINCT va), sum(DISTINCT va) FROM g GROUP BY k % 7 ORDER BY 1;",
            "SELECT k % 7, count(*) FILTER (WHERE va > 0), sum(va) FILTER (WHERE va IS NOT NULL) FROM g GROUP BY k % 7 ORDER BY 1;",
        ],
    );
}
