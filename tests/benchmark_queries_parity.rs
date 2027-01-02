//! Differential parity tests for all queries in `scripts/bench.sh`.
//!
//! The oracle is the reference SQLite 3.55.0 CLI in `no rust/sqlite3`.
//! Each test creates a temporary database with the same schema and data
//! pattern as the benchmark (1000 rows instead of 100000 to stay fast), then
//! runs the benchmark queries through both CLIs from the repository root.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, resolved from the crate root.
const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");

/// All commands run from the repository root, matching `scripts/bench.sh`.
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// Number of fixture rows; the benchmark uses 100000, but the query shapes
/// and expected results are identical at a smaller size.
const BENCH_ROWS: u32 = 1000;

/// The 11 benchmark queries from `scripts/bench.sh`, in the same order.
const BENCH_QUERIES: &[(&str, &str)] = &[
    (
        "aggregate count/sum/avg",
        "SELECT count(*), sum(value), avg(value) FROM bench;",
    ),
    (
        "full scan (text column)",
        "SELECT text FROM bench;",
    ),
    (
        "filter (no index)",
        "SELECT count(*) FROM bench WHERE value BETWEEN 10000 AND 20000;",
    ),
    (
        "primary key range",
        "SELECT count(*) FROM bench WHERE id BETWEEN 1000 AND 2000;",
    ),
    (
        "group by value % 100",
        "SELECT value % 100 AS g, count(*) FROM bench GROUP BY g ORDER BY g;",
    ),
    (
        "order by text limit 10",
        "SELECT text FROM bench ORDER BY text LIMIT 10;",
    ),
    (
        "join on rowid",
        "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 5000;",
    ),
    (
        "group by with 4 aggregates",
        "SELECT value % 100 AS g, count(*), sum(value), avg(value), max(text) FROM bench GROUP BY g ORDER BY g;",
    ),
    (
        "join + group by",
        "SELECT b.value % 100 AS g, count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 20000 GROUP BY g ORDER BY g;",
    ),
    (
        "wide filter + aggregate",
        "SELECT count(*), sum(value) FROM bench WHERE text LIKE 'row 1%' AND value > 500;",
    ),
    (
        "order by with offset",
        "SELECT id FROM bench ORDER BY value DESC LIMIT 100 OFFSET 90000;",
    ),
];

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

/// Runs `program db` from the repository root, feeding `input` on stdin.
fn run_stdin(program: &str, db: &Path, input: &str) -> Outcome {
    let mut child = Command::new(program)
        .current_dir(REPO_ROOT)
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
        .write_all(input.as_bytes())
        .expect("failed to write fixture SQL");
    Outcome::from_output(child.wait_with_output().expect("failed to wait for shell"))
}

/// Creates a fresh benchmark fixture with the exact schema/data pattern from
/// `scripts/bench.sh`.
fn bench_fixture(name: &str) -> PathBuf {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let dir = Path::new("/tmp/opencode").join(format!(
        "rusty-sqlite-benchmark-queries-parity-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("bench.db");
    let setup = format!(
        "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);\n\
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {BENCH_ROWS})\n\
         INSERT INTO bench(value, text) SELECT i, 'row ' || i FROM n;\n"
    );
    let outcome = run_stdin(REFERENCE_SHELL, &db, &setup);
    assert_eq!(
        outcome.code,
        Some(0),
        "failed to create benchmark fixture: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    assert!(
        outcome.stderr.is_empty(),
        "unexpected stderr while creating fixture: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    db
}

/// Formats a byte mismatch with the first differing byte offset.
fn describe_mismatch(label: &str, ours: &Outcome, reference: &Outcome) -> Option<String> {
    if ours.code == reference.code
        && ours.stdout == reference.stdout
        && ours.stderr == reference.stderr
    {
        return None;
    }
    let first_difference = ours
        .stdout
        .iter()
        .zip(&reference.stdout)
        .position(|(a, b)| a != b);
    Some(format!(
        "{label}\n  exit code: ours {:?}, reference {:?}\n  \
         stdout bytes: ours {}, reference {}, first difference at {:?}\n  \
         ours stdout: {:?}\n  reference stdout: {:?}\n  \
         stderr: ours {:?}, reference {:?}",
        ours.code,
        reference.code,
        ours.stdout.len(),
        reference.stdout.len(),
        first_difference,
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&reference.stdout),
        String::from_utf8_lossy(&ours.stderr),
        String::from_utf8_lossy(&reference.stderr),
    ))
}

#[test]
fn benchmark_queries_match_reference_stdout_and_exit_status() {
    let db = bench_fixture("queries");
    let mut failures = Vec::new();
    for &(label, sql) in BENCH_QUERIES {
        let ours = run_argv(cli(), &db, sql);
        let reference = run_argv(REFERENCE_SHELL, &db, sql);
        if let Some(mismatch) = describe_mismatch(label, &ours, &reference) {
            failures.push(format!("{mismatch}\n  query: {sql}"));
        }
        assert_eq!(
            reference.code,
            Some(0),
            "{label}: reference oracle failed: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
    }
    let _ = fs::remove_dir_all(db.parent().expect("fixture has a parent dir"));
    assert!(
        failures.is_empty(),
        "benchmark query mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn benchmark_writes_match_reference_database_contents() {
    let fixture = bench_fixture("writes");
    let dir = fixture.parent().expect("fixture has a parent dir");
    let writes = [
        (
            "insert",
            "BEGIN; INSERT INTO bench(value,text) WITH RECURSIVE n(i) AS \
             (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<50) \
             SELECT i+1000000, 'w'||i FROM n; COMMIT;",
        ),
        (
            "rollback",
            "UPDATE bench SET value = value + 1 WHERE id BETWEEN 1 AND 100;",
        ),
        (
            "wal",
            "PRAGMA journal_mode=WAL; \
             UPDATE bench SET value = value + 1 WHERE id BETWEEN 1 AND 100;",
        ),
        (
            "delete",
            "DELETE FROM bench WHERE id BETWEEN 1 AND 100;",
        ),
        (
            "delete-wal",
            "PRAGMA journal_mode=WAL; \
             DELETE FROM bench WHERE id BETWEEN 1 AND 100;",
        ),
    ];
    for (name, sql) in writes {
        let ours_db = dir.join(format!("{name}-ours.db"));
        let reference_db = dir.join(format!("{name}-reference.db"));
        fs::copy(&fixture, &ours_db).expect("copy fixture for engine");
        fs::copy(&fixture, &reference_db).expect("copy fixture for reference");

        let ours = run_argv(cli(), &ours_db, sql);
        let reference = run_argv(REFERENCE_SHELL, &reference_db, sql);
        assert_eq!(reference.code, Some(0), "{name}: {reference:?}");
        assert_eq!(ours, reference, "{name}: write outcomes differ");

        let inspect = "SELECT id, value, text FROM bench ORDER BY id; PRAGMA integrity_check;";
        let ours_contents = run_argv(REFERENCE_SHELL, &ours_db, inspect);
        let reference_contents = run_argv(REFERENCE_SHELL, &reference_db, inspect);
        assert_eq!(
            reference_contents.code,
            Some(0),
            "{name}: {reference_contents:?}"
        );
        assert!(
            reference_contents.stdout.ends_with(b"ok\n"),
            "{name}: reference integrity check failed"
        );
        assert_eq!(
            ours_contents, reference_contents,
            "{name}: database contents differ"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn large_order_windows_match_reference_with_and_without_filtering() {
    let db = bench_fixture("order-window");
    let setup = run_argv(
        REFERENCE_SHELL,
        &db,
        "UPDATE bench SET value = NULL WHERE id % 17 = 0;",
    );
    assert_eq!(setup.code, Some(0), "fixture update failed: {setup:?}");
    for sql in [
        "SELECT id, value, text FROM bench ORDER BY value, id LIMIT 1100 OFFSET 20;",
        "SELECT id, value, text FROM bench WHERE id % 2 = 0 ORDER BY value DESC, id LIMIT 1100 OFFSET 20;",
    ] {
        let ours = run_argv(cli(), &db, sql);
        let reference = run_argv(REFERENCE_SHELL, &db, sql);
        assert_eq!(
            reference.code,
            Some(0),
            "reference query failed: {reference:?}"
        );
        assert_eq!(ours, reference, "query results differ: {sql}");
    }
    let _ = fs::remove_dir_all(db.parent().expect("fixture has a parent dir"));
}

#[test]
fn bulk_insert_partial_columns_resets_defaults_for_each_row() {
    let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT DEFAULT 'default', n INTEGER DEFAULT 7);
        INSERT INTO t(v) VALUES('first'),('second'),('third');
        INSERT INTO t(n) VALUES(1),(2);
        WITH RECURSIVE c(i) AS (VALUES(3) UNION ALL SELECT i+1 FROM c WHERE i<20)
        INSERT INTO t(n) SELECT i FROM c;
        SELECT id, v, n FROM t ORDER BY id;";
    let db = Path::new(":memory:");
    let reference = run_argv(REFERENCE_SHELL, db, sql);
    let ours = run_argv(cli(), db, sql);
    assert_eq!(
        reference.code,
        Some(0),
        "reference insert failed: {reference:?}"
    );
    assert_eq!(ours, reference, "partial-column inserts differ");
}

/// Extracts the plan detail lines from the reference shell's tree rendering.
fn reference_plan_details(stdout: &[u8]) -> Vec<String> {
    const KEYWORDS: [&str; 8] = [
        "SCAN ",
        "SEARCH ",
        "USE TEMP",
        "LIST SUBQUERY",
        "SCALAR SUBQUERY",
        "CORRELATED ",
        "COMPOUND QUERY",
        "MATERIALIZE",
    ];
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            KEYWORDS
                .iter()
                .filter_map(|keyword| line.find(keyword))
                .min()
                .map(|position| line[position..].trim_end().to_owned())
        })
        .collect()
}

/// Extracts the detail column from our CLI's `id|parent|notused|detail` rows.
fn our_plan_details(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|line| {
            let mut columns = line.splitn(4, '|');
            let id = columns.next();
            let parent = columns.next();
            let not_used = columns.next();
            let detail = columns.next();
            assert!(
                id.is_some() && parent.is_some() && not_used.is_some() && detail.is_some(),
                "malformed EXPLAIN QUERY PLAN row: {line:?}"
            );
            detail.unwrap_or_default().trim_end().to_owned()
        })
        .collect()
}

/// Canonicalizes table aliases in a plan detail line so equivalent join plans
/// (including the symmetric `bench a`/`bench b` join) compare equal.
fn canonicalize_plan_detail(detail: &str) -> String {
    let mut parts: Vec<&str> = detail.split(' ').collect();
    if (parts.first() == Some(&"SEARCH") || parts.first() == Some(&"SCAN"))
        && parts.len() >= 2
        && (parts[1] == "a" || parts[1] == "b")
    {
        parts[1] = "bench";
    }
    parts.join(" ")
}

fn canonical_plan(stdout: &[u8], ours: bool) -> Vec<String> {
    let mut details = if ours {
        our_plan_details(stdout)
    } else {
        reference_plan_details(stdout)
    };
    for detail in &mut details {
        *detail = canonicalize_plan_detail(detail);
    }
    details.sort();
    details
}

#[test]
fn explain_query_plan_matches_reference_plan_details() {
    let db = bench_fixture("eqp");
    let mut failures = Vec::new();
    for &(label, sql) in BENCH_QUERIES {
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let ours = run_argv(cli(), &db, &explain);
        let reference = run_argv(REFERENCE_SHELL, &db, &explain);
        if ours.code != Some(0) || reference.code != Some(0) {
            failures.push(format!(
                "{label}: EQP exit codes differ: ours {:?}, reference {:?}\n  \
                 ours stderr: {}\n  reference stderr: {}\n  query: {explain}",
                ours.code,
                reference.code,
                String::from_utf8_lossy(&ours.stderr),
                String::from_utf8_lossy(&reference.stderr),
            ));
            continue;
        }
        if ours.stdout.is_empty() || reference.stdout.is_empty() {
            failures.push(format!(
                "{label}: empty EXPLAIN QUERY PLAN output (ours {}, reference {})\n  query: {explain}",
                ours.stdout.len(),
                reference.stdout.len(),
            ));
            continue;
        }
        let actual = canonical_plan(&ours.stdout, true);
        let expected = canonical_plan(&reference.stdout, false);
        if actual.is_empty() || actual != expected {
            failures.push(format!(
                "{label}: plan details differ\n  ours:   {actual:?}\n  reference: {expected:?}\n  query: {explain}"
            ));
        }
    }
    let _ = fs::remove_dir_all(db.parent().expect("fixture has a parent dir"));
    assert!(
        failures.is_empty(),
        "EXPLAIN QUERY PLAN mismatches:\n{}",
        failures.join("\n\n")
    );
}
