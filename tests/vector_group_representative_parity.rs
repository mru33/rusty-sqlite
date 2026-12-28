//! Differential parity tests for the vectorized GROUP BY key representative
//! fix from commit f3cfee6 ("Use extremum row as grouped vector key
//! representative").
//!
//! SQLite chooses a group's key representative (which determines both the
//! printed `GROUP BY` key and the bare columns of a group) from the row that
//! supplied the last `min()`/`max()` aggregate, while equal group keys can
//! have different storage representations (`1` INTEGER vs `1.0` REAL, or
//! `Alpha` vs `alpha` under NOCASE). Every query below runs through both this
//! crate's CLI (`rusty-sqlite`) and the reference SQLite 3.55.0 CLI in
//! `no rust/sqlite3` against the same fixture database. The exact stdout
//! bytes, stderr bytes and process exit status must match.
//!
//! Each test owns a fresh database under `/tmp/opencode` seed by the oracle
//! and removes it on drop.
//!
//! Coverage:
//! * equal numeric keys with different storage representations, including
//!   `0`/`0.0`, negative values and NULL, with and without min/max
//! * NOCASE text keys with differing case, with and without min/max
//! * multi-column GROUP BY with mixed equal keys
//! * multiple min/max aggregates, last-extremum-wins ordering, aggregate
//!   ORDER BY and HAVING, plus duplicate extremum expressions
//! * DISTINCT and FILTER fallbacks, and aggregate ORDER BY fallback
//! * empty / all-NULL tables
//! * the fused rowid-join vector aggregate path
//! * a >1024-row table crossing vector batch boundaries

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

/// Runs every query on both CLIs and reports each query whose exit status,
/// exact stdout bytes or exact stderr bytes differ. A query that fails on the
/// oracle is reported as a test failure so a shared parse error cannot pass.
fn assert_parity(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!("oracle failed for `{sql}`: {}", describe(&expected)));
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
        "{label}: vector group representative parity failures:\n{}",
        failures.join("\n\n")
    );
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-vector-group-rep-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        assert!(
            output.status.success(),
            "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
            describe(&output)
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

/// Shared fixture. Untyped `k` columns preserve the stored INTEGER / REAL
/// representation so equal numeric keys can still differ in `typeof(k)`.
/// Every group's first row and its min/max row intentionally disagree on the
/// key representation (and on bare `tag` columns).
const SEED: &str = "
CREATE TABLE nums(id INTEGER PRIMARY KEY, k, v, tag);
INSERT INTO nums VALUES
    (1, 1, 10, 'one-int'),
    (2, 1.0, 30, 'one-real'),
    (3, 1, 20, 'one-int2'),
    (4, 0, 5, 'zero-int'),
    (5, 0.0, 25, 'zero-real'),
    (6, 0, 15, 'zero-int2'),
    (7, -4, 7, 'neg-int'),
    (8, -4.0, 40, 'neg-real'),
    (9, -4, 3, 'neg-int2'),
    (10, -2.0, 18, 'neg2-real'),
    (11, -2, 9, 'neg2-int'),
    (12, 2.0, 11, 'two-real'),
    (13, 2, 21, 'two-int'),
    (14, NULL, 1, 'null-key'),
    (15, NULL, 2, 'null-key2');

CREATE TABLE texts(id INTEGER PRIMARY KEY, k TEXT COLLATE NOCASE, v, tag);
INSERT INTO texts VALUES
    (1, 'Alpha', 10, 'Alpha'),
    (2, 'alpha', 30, 'alpha'),
    (3, 'ALPHA', 20, 'ALPHA'),
    (4, 'Beta', 5, 'Beta'),
    (5, 'beta', 25, 'beta'),
    (6, 'BETA', 15, 'BETA'),
    (7, NULL, 7, 'null'),
    (8, '', 8, 'empty');

CREATE TABLE texts_untyped(id INTEGER PRIMARY KEY, k, v, tag);
INSERT INTO texts_untyped VALUES
    (1, 'Alpha', 10, 'Alpha'),
    (2, 'alpha', 30, 'alpha'),
    (3, 'ALPHA', 20, 'ALPHA'),
    (4, 'Beta', 5, 'Beta'),
    (5, 'beta', 25, 'beta'),
    (6, 'BETA', 15, 'BETA');

CREATE TABLE multi(id INTEGER PRIMARY KEY, a, b TEXT COLLATE NOCASE, v, tag);
INSERT INTO multi VALUES
    (1, 1, 'Alpha', 10, 'm1'),
    (2, 1.0, 'alpha', 30, 'm2'),
    (3, 1, 'ALPHA', 20, 'm3'),
    (4, 0, 'Beta', 5, 'm4'),
    (5, 0.0, 'beta', 25, 'm5'),
    (6, -1.0, 'Alpha', 7, 'm6'),
    (7, -1, 'alpha', 40, 'm7'),
    (8, 1, 'Beta', 9, 'm8'),
    (9, 1.0, 'beta', 12, 'm9');

CREATE TABLE empty_t(k, v, tag);
CREATE TABLE nulls_t(k, v, tag);
INSERT INTO nulls_t VALUES
    (NULL, NULL, NULL),
    (NULL, NULL, 'x'),
    (NULL, 5, NULL),
    (NULL, 7, 'y');
CREATE TABLE all_null_t(k, v, tag);
INSERT INTO all_null_t VALUES
    (NULL, NULL, NULL),
    (NULL, NULL, NULL);

CREATE TABLE l(id INTEGER PRIMARY KEY, rid INTEGER, k, v, tag);
CREATE TABLE r(id INTEGER PRIMARY KEY, v, tag);
INSERT INTO r VALUES
    (1, 10, 'r1'),
    (2, 30, 'r2'),
    (3, 20, 'r3'),
    (4, 5, 'r4'),
    (5, 25, 'r5'),
    (6, NULL, 'r6');
INSERT INTO l VALUES
    (1, 1, 1, 100, 'l1'),
    (2, 2, 1.0, 200, 'l2'),
    (3, 3, 1, 300, 'l3'),
    (4, 4, 0, 400, 'l4'),
    (5, 5, 0.0, 500, 'l5'),
    (6, 99, NULL, 600, 'nomatch');

CREATE TABLE big(id INTEGER PRIMARY KEY, k, v, tag);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1300)
INSERT INTO big(id, k, v, tag)
SELECT i, CASE WHEN i % 2 = 0 THEN 1.0 ELSE 1 END, i, printf('b%d', i)
FROM seq;
";

#[test]
fn numeric_equal_keys_with_and_without_extrema() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("numeric");
    let db = fixture.db();
    assert_parity(
        "numeric",
        db,
        &[
            // No min/max: the first row's representation and bare columns win.
            "SELECT k, typeof(k), v, tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), tag FROM nums GROUP BY k ORDER BY k;",
            // min only, max only.
            "SELECT k, typeof(k), min(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), tag FROM nums GROUP BY k ORDER BY k;",
            // Both extrema: the extremum row supplies key and bare columns.
            "SELECT k, typeof(k), min(v), max(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM nums GROUP BY k ORDER BY k;",
            // Key displayed via a non-bare expression too.
            "SELECT k, typeof(k), min(v), max(v), v, tag FROM nums GROUP BY k ORDER BY k;",
            // Explicitly include the zero and negative groups with min/max
            // ordering that flips the representative.
            "SELECT k, typeof(k), min(v), max(v), tag FROM nums WHERE k IN (0, 0.0, -4, -4.0, -2, -2.0) GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM nums WHERE k IN (0, 0.0, -4, -4.0, -2, -2.0) GROUP BY k ORDER BY k;",
        ],
    );
}

#[test]
fn nocase_text_equal_keys_with_and_without_extrema() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("nocase");
    let db = fixture.db();
    assert_parity(
        "nocase",
        db,
        &[
            // Declared NOCASE collation on the key column.
            "SELECT k, typeof(k), v, tag FROM texts GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), tag FROM texts GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), tag FROM texts GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), tag FROM texts GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), max(v), tag FROM texts GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM texts GROUP BY k ORDER BY k;",
            // Explicit GROUP BY ... COLLATE NOCASE on untyped TEXT values.
            "SELECT k, typeof(k), min(v), tag FROM texts_untyped GROUP BY k COLLATE NOCASE ORDER BY k COLLATE NOCASE;",
            "SELECT k, typeof(k), max(v), tag FROM texts_untyped GROUP BY k COLLATE NOCASE ORDER BY k COLLATE NOCASE;",
            "SELECT k, typeof(k), min(v), max(v), tag FROM texts_untyped GROUP BY k COLLATE NOCASE ORDER BY k COLLATE NOCASE;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM texts_untyped GROUP BY k COLLATE NOCASE ORDER BY k COLLATE NOCASE;",
        ],
    );
}

#[test]
fn multi_column_group_by_with_mixed_equal_keys() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("multi");
    let db = fixture.db();
    assert_parity(
        "multi",
        db,
        &[
            // No extrema: first row of each (a, b COLLATE NOCASE) group.
            "SELECT a, typeof(a), b, typeof(b), v, tag FROM multi GROUP BY a, b ORDER BY a, b;",
            "SELECT a, typeof(a), b, typeof(b), tag FROM multi GROUP BY a, b ORDER BY a, b;",
            // min then max, and max then min, flip both the numeric key
            // representation and the NOCASE text spelling.
            "SELECT a, typeof(a), b, typeof(b), min(v), max(v), tag FROM multi GROUP BY a, b ORDER BY a, b;",
            "SELECT a, typeof(a), b, typeof(b), max(v), min(v), tag FROM multi GROUP BY a, b ORDER BY a, b;",
            "SELECT a, typeof(a), b, typeof(b), min(v), tag FROM multi GROUP BY a, b ORDER BY a, b;",
            "SELECT a, typeof(a), b, typeof(b), max(v), tag FROM multi GROUP BY a, b ORDER BY a, b;",
            // Mixed grouping with a HAVING clause.
            "SELECT a, b, min(v), max(v), tag FROM multi GROUP BY a, b HAVING max(v) > 20 ORDER BY a, b;",
            "SELECT a, b, max(v), min(v), tag FROM multi GROUP BY a, b HAVING min(v) < 10 ORDER BY a, b;",
        ],
    );
}

#[test]
fn multiple_extrema_and_aggregate_order_by_having() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("extrema");
    let db = fixture.db();
    assert_parity(
        "extrema",
        db,
        &[
            // Distinct multiple min/max aggregates: the last distinct one
            // wins as the representative row.
            "SELECT k, typeof(k), min(v), max(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), max(v), min(v + 0), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), max(v + 0), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), max(v), min(v + 1), max(v + 1), tag FROM nums GROUP BY k ORDER BY k;",
            // Aggregate ORDER BY establishes/extreme ordering without changing
            // the representative beyond SQLite's aggregate list rules.
            "SELECT k, typeof(k), max(v), tag FROM nums GROUP BY k ORDER BY min(v);",
            "SELECT k, typeof(k), min(v), tag FROM nums GROUP BY k ORDER BY max(v);",
            "SELECT k, typeof(k), min(v), max(v), tag FROM nums GROUP BY k ORDER BY max(v) DESC;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM nums GROUP BY k ORDER BY min(v) DESC;",
            // HAVING with an additional distinct extremum updates the row.
            "SELECT k, min(v), tag FROM nums GROUP BY k HAVING max(v) > 20 ORDER BY k;",
            "SELECT k, max(v), tag FROM nums GROUP BY k HAVING min(v) < 10 ORDER BY k;",
            "SELECT k, min(v), max(v), tag FROM nums GROUP BY k HAVING min(v) > 20 ORDER BY k;",
            // HAVING over a non-extremum aggregate keeps the extremum row.
            "SELECT k, min(v), tag FROM nums GROUP BY k HAVING count(*) > 1 ORDER BY k;",
            "SELECT k, max(v), tag FROM nums GROUP BY k HAVING count(*) > 1 ORDER BY k;",
            // Multi-extrema with NOCASE text keys.
            "SELECT k, typeof(k), min(v), max(v), tag FROM texts GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM texts GROUP BY k ORDER BY k;",
        ],
    );
}

#[test]
fn duplicate_extremum_expressions_follow_sqlite_dedup() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("duplicate_extrema");
    let db = fixture.db();
    assert_parity(
        "duplicate_extrema",
        db,
        &[
            // SQLite deduplicates identical aggregate expressions: a repeated
            // min(v) after max(v) does not become the "last" extremum.
            "SELECT k, typeof(k), min(v), max(v), min(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), max(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), max(v), min(v) AS m3, tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), max(v) AS m3, tag FROM nums GROUP BY k ORDER BY k;",
            // ORDER BY reuses the existing min(v) aggregate rather than
            // adding a new last extremum.
            "SELECT k, min(v), max(v), tag FROM nums GROUP BY k ORDER BY min(v);",
            "SELECT k, min(v), max(v), tag FROM nums GROUP BY k ORDER BY min(v) DESC;",
            "SELECT k, min(v) AS mn, max(v) AS mx, tag FROM nums GROUP BY k ORDER BY mn DESC;",
            // HAVING reuses the existing max(v) aggregate.
            "SELECT k, max(v), min(v), tag FROM nums GROUP BY k HAVING max(v) > 20 ORDER BY k;",
        ],
    );
}

#[test]
fn distinct_filter_and_aggregate_order_fallbacks() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("fallbacks");
    let db = fixture.db();
    assert_parity(
        "fallbacks",
        db,
        &[
            // SELECT DISTINCT falls back to the scalar path and must still
            // pick the same representative.
            "SELECT DISTINCT k, typeof(k), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT DISTINCT k, typeof(k), min(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT DISTINCT k, typeof(k), max(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT DISTINCT k, typeof(k), min(v), max(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT DISTINCT k, typeof(k), max(v), min(v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT DISTINCT k, typeof(k), min(v), tag FROM texts GROUP BY k ORDER BY k;",
            // FILTER falls back to the scalar path; the filtered extremum row
            // remains the representative.
            "SELECT k, typeof(k), min(v) FILTER (WHERE v > 5), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v) FILTER (WHERE v < 30), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v) FILTER (WHERE v > 5), max(v) FILTER (WHERE v < 30), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v) FILTER (WHERE v < 30), min(v) FILTER (WHERE v > 5), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v) FILTER (WHERE v > 5), tag FROM texts GROUP BY k ORDER BY k;",
            // Aggregate with its own ORDER BY also takes the scalar fallback.
            "SELECT k, typeof(k), group_concat(tag, ',' ORDER BY v), tag FROM nums GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), group_concat(tag, ',' ORDER BY v), tag FROM nums GROUP BY k ORDER BY k;",
        ],
    );
}

#[test]
fn empty_and_all_null_tables() {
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
            // Empty table, both ungrouped and grouped.
            "SELECT count(*), min(v), max(v), tag FROM empty_t;",
            "SELECT k, min(v), max(v), tag FROM empty_t GROUP BY k ORDER BY k;",
            "SELECT k, tag FROM empty_t GROUP BY k ORDER BY k;",
            // NULL group key with NULL/non-NULL aggregate inputs.
            "SELECT k, v, tag FROM nulls_t GROUP BY k ORDER BY k;",
            "SELECT k, min(v), max(v), tag FROM nulls_t GROUP BY k ORDER BY k;",
            "SELECT k, max(v), min(v), tag FROM nulls_t GROUP BY k ORDER BY k;",
            "SELECT k, min(v), tag FROM nulls_t GROUP BY k HAVING max(v) IS NOT NULL ORDER BY k;",
            // All-NULL rows: every aggregate is NULL and there is one group.
            "SELECT k, min(v), max(v), tag FROM all_null_t GROUP BY k ORDER BY k;",
            "SELECT count(*), min(v), max(v), tag FROM all_null_t;",
        ],
    );
}

#[test]
fn joined_fused_aggregate_path() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("join");
    let db = fixture.db();
    assert_parity(
        "join",
        db,
        &[
            // Plain inner join on the right table's INTEGER PRIMARY KEY keeps
            // this on the fused rowid-join vector aggregate path.
            "SELECT l.k, typeof(l.k), min(r.v), max(r.v), l.tag, r.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            "SELECT l.k, typeof(l.k), max(r.v), min(r.v), l.tag, r.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            "SELECT l.k, typeof(l.k), min(r.v), r.tag, l.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            "SELECT l.k, typeof(l.k), max(r.v), r.tag, l.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            "SELECT l.k, typeof(l.k), r.v, r.tag, l.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            "SELECT l.k, typeof(l.k), min(r.v), max(l.v), l.tag, r.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            // Multiple min/max aggregates on the fused path.
            "SELECT l.k, typeof(l.k), min(r.v), max(r.v), min(l.v + 0), l.tag, r.tag FROM l JOIN r ON l.rid = r.id GROUP BY l.k ORDER BY l.k;",
            // Group key from the right table's rowid alias.
            "SELECT r.id, typeof(r.id), min(l.v), max(l.v), l.tag, r.tag FROM l JOIN r ON l.rid = r.id GROUP BY r.id ORDER BY r.id;",
        ],
    );
}

#[test]
fn batch_boundary_representative() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("batches");
    let db = fixture.db();
    assert_parity(
        "batches",
        db,
        &[
            // 1300 rows cross the vector batch boundary; the min/max rows are
            // in different batches and flip the key representation.
            "SELECT k, typeof(k), min(v), max(v), tag FROM big GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), min(v), tag FROM big GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), min(v), tag FROM big GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), max(v), tag FROM big GROUP BY k ORDER BY k;",
            "SELECT k, typeof(k), count(*), min(v), max(v), tag FROM big GROUP BY k ORDER BY k;",
        ],
    );
}
