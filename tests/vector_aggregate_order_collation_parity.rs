//! Differential parity tests for vectorized aggregate `ORDER BY` collation
//! handling fixed in commit 3e5febd ("Compare ORDER BY heap keys from borrowed
//! record fields").
//!
//! Before that commit, `sort_vector_aggregate_rows` compared output values with
//! the default BINARY ordering even when the output column carried NOCASE or
//! RTRIM. Every query below runs through both this crate's CLI
//! (`rusty-sqlite`) and the reference SQLite 3.55.0 CLI in `no rust/sqlite3`
//! against the same fixture database, with both the default vector path and
//! `RUSTY_VECTOR=off`. Exact stdout bytes, stderr bytes and process exit status
//! must match.
//!
//! Each test owns a fresh database under `/tmp/opencode` seeded by the oracle
//! and removes it on drop.
//!
//! Coverage:
//! * the exact regression query over NOCASE `t` and BINARY `b`
//! * GROUP BY over NOCASE, RTRIM and BINARY text columns with ORDER BY the
//!   same column, another column, aliases, ordinals, ASC/DESC and mixed
//!   collations on different columns
//! * NULL group keys and explicit NULLS FIRST/LAST fallbacks
//! * ORDER BY aggregate expressions and explicit COLLATE fallbacks, HAVING,
//!   and LIMIT/OFFSET
//! * error queries whose exact stderr bytes must match too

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
                    "query ({mode}): {sql}\n  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector aggregate ORDER BY collation parity failures:\n{}",
        failures.join("\n\n")
    );
}

/// Like [`assert_parity`] but requires the oracle to fail and compares the
/// exact failing exit status, stdout bytes and stderr bytes in both modes.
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
                    "query ({mode}): {sql}\n  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector aggregate ORDER BY collation error parity failures:\n{}",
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
            "rusty-sqlite-vector-agg-order-collation-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        if !output.status.success() {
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

/// Fixture with one column per built-in collation:
/// * `t TEXT COLLATE NOCASE`: case-insensitive grouping, with `'Alpha'`,
///   `'alpha'`, `'ALPHA'` in one group; `'Alpha '` (trailing space) is a
///   separate group, and `'apple'` sorts before `'Banana'` under NOCASE but
///   after `'Banana'` under BINARY.
/// * `r TEXT COLLATE RTRIM`: trailing-space variants group together; the
///   `'a '` group sorts before the `'a\t'` group under RTRIM but after it
///   under BINARY.
/// * `b TEXT COLLATE BINARY`: case-sensitive grouping/ordering where uppercase
///   sorts before lowercase.
/// * NULLs in every text column.
const SEED: &str = "
CREATE TABLE texts(
    id INTEGER PRIMARY KEY,
    t TEXT COLLATE NOCASE,
    r TEXT COLLATE RTRIM,
    b TEXT COLLATE BINARY,
    v INTEGER
);
INSERT INTO texts VALUES
    (1, 'Alpha', 'a ', 'Alpha', 1),
    (2, 'alpha', 'a', 'alpha', 2),
    (3, 'ALPHA', 'a  ', 'ALPHA', 3),
    (4, 'Beta', 'b', 'beta', 4),
    (5, 'beta', 'b ', 'BETA', 5),
    (6, 'BETA', 'b  ', 'Beta', 6),
    (7, 'Alpha ', 'a' || char(9), 'Alpha', 7),
    (8, NULL, NULL, 'Alpha', 8),
    (9, '', '  ', '', 9),
    (10, 'apple', 'a ', 'apple', 10),
    (11, 'Banana', 'b', 'Banana', 11),
    (12, 'banana', 'b ', 'banana', 12),
    (13, 'alpha', 'a', 'Alpha', 13),
    (14, 'Beta', 'b', 'Beta', NULL);
";

#[test]
fn exact_regression_query_and_order_directions() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("regression");
    let db = fixture.db();
    assert_parity(
        "regression",
        db,
        &[
            // The exact regression query.
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t, b;",
            // The same order keys with explicit directions.
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t ASC, b ASC;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t DESC, b ASC;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t ASC, b DESC;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t DESC, b DESC;",
            // ORDER BY with the column names in different letter case still
            // resolves to the output columns carrying their collations.
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY T, B;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY T DESC, B DESC;",
        ],
    );
}

#[test]
fn group_by_collations_aliases_ordinals_and_mixed_columns() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("collations");
    let db = fixture.db();
    assert_parity(
        "collations",
        db,
        &[
            // NOCASE grouping and ordering on the same column.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t DESC;",
            // RTRIM grouping and ordering on the same column.
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r DESC;",
            // BINARY grouping and ordering on the same column.
            "SELECT b, count(*), sum(v) FROM texts GROUP BY b ORDER BY b;",
            "SELECT b, count(*), sum(v) FROM texts GROUP BY b ORDER BY b DESC;",
            // ORDER BY a different column than the first GROUP BY key.
            "SELECT t, r, count(*), sum(v) FROM texts GROUP BY t, r ORDER BY r, t;",
            "SELECT t, r, count(*), sum(v) FROM texts GROUP BY t, r ORDER BY r DESC, t DESC;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY b, t;",
            // Mixed collations (NOCASE, RTRIM, BINARY) on different columns.
            "SELECT t, r, b, count(*), sum(v) FROM texts GROUP BY t, r, b ORDER BY t, r, b;",
            "SELECT t, r, b, count(*), sum(v) FROM texts GROUP BY t, r, b ORDER BY r, t, b;",
            "SELECT t, r, b, count(*), sum(v) FROM texts GROUP BY t, r, b ORDER BY b, r, t;",
            "SELECT t, r, b, count(*), sum(v) FROM texts GROUP BY t, r, b ORDER BY b DESC, r DESC, t DESC;",
            // Output aliases over each collated column.
            "SELECT t AS txt, r AS trimmed, b AS binary_col, count(*) AS n, sum(v) AS total FROM texts GROUP BY t, r, b ORDER BY txt, trimmed, binary_col;",
            "SELECT t AS txt, r AS trimmed, b AS binary_col, count(*) AS n, sum(v) AS total FROM texts GROUP BY t, r, b ORDER BY trimmed, txt, binary_col;",
            "SELECT t AS txt, b AS binary_col, count(*) AS n, sum(v) AS total FROM texts GROUP BY t, b ORDER BY binary_col DESC, txt ASC;",
            // Ordinals referring to output columns with their collations.
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY 1, 2;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY 2 DESC, 1 ASC;",
            "SELECT b, t, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY 2, 1;",
            "SELECT r, b, t, count(*), sum(v) FROM texts GROUP BY t, r, b ORDER BY 1, 2, 3;",
            "SELECT t, r, b, count(*), sum(v) FROM texts GROUP BY t, r, b ORDER BY 3 DESC, 2 ASC, 1;",
            // Aliases that swap the original column names: ORDER BY resolves
            // output aliases, and metas must follow output positions.
            "SELECT t AS b, b AS t, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t, b;",
            "SELECT b AS t, t AS b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY b, t;",
            // Qualified column references fall back but must still match.
            "SELECT texts.t, texts.b, count(*), sum(v) FROM texts GROUP BY texts.t, texts.b ORDER BY texts.t, texts.b;",
        ],
    );
}

#[test]
fn nulls_having_and_alias_edge_cases() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("nulls_having");
    let db = fixture.db();
    assert_parity(
        "nulls_having",
        db,
        &[
            // NULL group keys: first for ASC, last for DESC, per collation.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t DESC;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r DESC;",
            "SELECT b, count(*), sum(v) FROM texts GROUP BY b ORDER BY b;",
            "SELECT b, count(*), sum(v) FROM texts GROUP BY b ORDER BY b DESC;",
            // Explicit NULLS FIRST/LAST exercise the scalar fallback.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t NULLS LAST;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t DESC NULLS FIRST;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r NULLS FIRST;",
            "SELECT b, count(*), sum(v) FROM texts GROUP BY b ORDER BY b DESC NULLS LAST;",
            // HAVING combined with collated ordering.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t HAVING count(*) >= 2 ORDER BY t;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t HAVING sum(v) > 4 ORDER BY t DESC;",
            "SELECT t, r, count(*), sum(v) FROM texts GROUP BY t, r HAVING count(*) >= 1 ORDER BY r, t;",
            "SELECT t, r, b, count(*), sum(v) FROM texts GROUP BY t, r, b HAVING count(*) >= 1 ORDER BY r DESC, b ASC, t;",
            "SELECT t, count(*) AS n FROM texts GROUP BY t HAVING n >= 2 ORDER BY t;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b HAVING count(*) >= 2 ORDER BY t, b;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b HAVING sum(v) IS NOT NULL ORDER BY t DESC, b DESC;",
            // Aggregates whose GROUP BY has a trailing-space group key.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t HAVING count(*) = 1 ORDER BY t;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r HAVING count(*) > 1 ORDER BY r DESC;",
        ],
    );
}

#[test]
fn aggregate_order_by_fallback_having_limit_and_offset() {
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
            // ORDER BY an aggregate expression not present in the output list
            // takes the scalar fallback.
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY count(*) DESC, t, b;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY sum(v) DESC, t, b;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY sum(v), t;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY count(*) + 0, t;",
            // Aggregate aliases are vector ORDER BY keys too.
            "SELECT t, b, count(*) AS n, sum(v) AS total FROM texts GROUP BY t, b ORDER BY n DESC, t, b;",
            "SELECT t, b, count(*) AS n, sum(v) AS total FROM texts GROUP BY t, b ORDER BY total DESC, t;",
            "SELECT t, b, count(*) AS n, sum(v) AS total FROM texts GROUP BY t, b ORDER BY total ASC, n DESC, t;",
            // Explicit COLLATE in ORDER BY takes the scalar fallback.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t COLLATE BINARY;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t COLLATE NOCASE DESC;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r COLLATE BINARY;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t COLLATE RTRIM, b COLLATE NOCASE;",
            // LIMIT/OFFSET on aggregate queries takes the scalar fallback.
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t, b LIMIT 3;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t, b LIMIT 4 OFFSET 2;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b ORDER BY t DESC, b LIMIT 3 OFFSET 1;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t LIMIT 2 OFFSET 2;",
            "SELECT r, count(*), sum(v) FROM texts GROUP BY r ORDER BY r LIMIT 1 OFFSET 1;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t LIMIT 0;",
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t ORDER BY t LIMIT 5 OFFSET 100;",
            // Combined HAVING + LIMIT/OFFSET + collated ORDER BY.
            "SELECT t, count(*), sum(v) FROM texts GROUP BY t HAVING count(*) >= 2 ORDER BY t LIMIT 2 OFFSET 1;",
            "SELECT t, b, count(*), sum(v) FROM texts GROUP BY t, b HAVING sum(v) > 2 ORDER BY t DESC, b DESC LIMIT 3 OFFSET 2;",
        ],
    );
}

#[test]
fn errors_match_oracle_bytes_and_exit_status() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("errors");
    let db = fixture.db();
    assert_error_parity(
        "errors",
        db,
        &[
            "SELECT nope FROM texts;",
            "SELECT t, count(*) FROM texts GROUP BY t ORDER BY nope;",
            "SELECT t, count(*) FROM texts GROUP BY t ORDER BY t COLLATE NO_SUCH_COLLATION;",
        ],
    );
}
