//! Differential parity tests for full table scan output and projection paths
//! against the reference SQLite 3.55.0 CLI in `no rust/sqlite3`.
//!
//! The fixture has ~5000 rows mixing TEXT, INTEGER, REAL, BLOB and NULL
//! values.  TEXT lengths range from empty to short strings plus values that
//! spill onto overflow pages; BLOB values include empty blobs, embedded NULs,
//! invalid UTF-8 bytes and values that spill onto overflow pages.  TEXT
//! values also exercise control characters, NUL truncation, newlines, quotes
//! and multi-byte UTF-8.
//!
//! Every case is run through both CLIs and exact stdout bytes, stderr bytes
//! and exit status are compared.  Our CLI is run with `RUSTY_VECTOR` unset
//! (default), `on` and `off` so the vectorized and scalar full-scan paths are
//! both checked against the oracle.  Each test owns a fresh database under
//! `/tmp/opencode` and removes that directory when it finishes.

use std::fmt::Write as _;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const TEMP_ROOT: &str = "/tmp/opencode";

const VECTOR_MODES: [(&str, Option<&str>); 3] = [
    ("default", None),
    ("on", Some("on")),
    ("off", Some("off")),
];

const MODES: [&str; 5] = ["list", "csv", "json", "quote", "column"];

const SEED: &str = "
PRAGMA page_size = 4096;
CREATE TABLE big(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    txt TEXT,
    blob BLOB,
    longtxt TEXT,
    longblob BLOB
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 5000)
INSERT INTO big(id, n, r, txt, blob, longtxt, longblob)
SELECT
    i,
    CASE WHEN i % 17 = 0 THEN NULL ELSE (i % 2001) - 1000 END,
    CASE WHEN i % 19 = 0 THEN NULL ELSE ((i % 401) - 200) * 0.125 END,
    CASE i % 20
        WHEN 0 THEN NULL
        WHEN 1 THEN ''
        WHEN 2 THEN 'short'
        WHEN 3 THEN 'tab' || char(9) || 'sep'
        WHEN 4 THEN 'ctrl' || char(1) || char(2) || char(31) || 'end'
        WHEN 5 THEN 'nul' || char(0) || 'tail'
        WHEN 6 THEN 'line1' || char(10) || 'line2'
        WHEN 7 THEN 'quote''s \"dq\" comma,semi;'
        WHEN 8 THEN 'é漢'
        WHEN 9 THEN printf('%.*c', 20 + (i % 60), 't')
        WHEN 10 THEN printf('%.*c', 80, 'u')
        WHEN 11 THEN 'crlf' || char(13) || char(10) || 'end'
        WHEN 12 THEN 'vt' || char(11) || 'ff' || char(12) || 'del' || char(127)
        ELSE 'row-' || printf('%05d', i)
    END,
    CASE i % 23
        WHEN 0 THEN NULL
        WHEN 1 THEN x''
        WHEN 2 THEN x'00ff41'
        WHEN 3 THEN x'deadbeef'
        WHEN 4 THEN x'fffe80'
        WHEN 5 THEN x'61006200'
        WHEN 6 THEN zeroblob(8)
        ELSE CAST('b' || i AS BLOB)
    END,
    CASE WHEN i % 250 = 0 THEN printf('overflow-%d:', i) || printf('%.*c', 5000, 'O') ELSE NULL END,
    CASE WHEN i % 500 = 0 THEN zeroblob(6000) ELSE NULL END
FROM seq;
CREATE TABLE empty(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    txt TEXT,
    blob BLOB
);
CREATE TABLE allnull(
    id INTEGER PRIMARY KEY,
    n INTEGER,
    r REAL,
    txt TEXT,
    blob BLOB
);
INSERT INTO allnull VALUES
    (1, NULL, NULL, NULL, NULL),
    (2, NULL, NULL, NULL, NULL),
    (3, NULL, NULL, NULL, NULL);
CREATE TABLE onlynull(a, b, c);
INSERT INTO onlynull VALUES
    (NULL, NULL, NULL),
    (NULL, NULL, NULL),
    (NULL, NULL, NULL);
";

/// Full-scan projection used for the output-mode matrix.  It includes the
/// short/medium TEXT and BLOB values (controls, NULs, invalid UTF-8, NULLs)
/// while leaving the multi-kilobyte overflow columns out so `column` mode
/// stays a reasonable size; overflow payloads are covered by dedicated full
/// scans below.
const FULL_SCAN_QUERY: &str = "SELECT id, n, r, txt, blob FROM big;";

fn oracle_available() -> bool {
    Path::new(SQLITE3).is_file()
}

fn run_cli(program: &str, db: &Path, script: &str, vector_env: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.arg(db);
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
        .unwrap_or_else(|error| panic!("failed to write SQL to {program}: {error}"));
    child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}"))
}

/// Runs `program db SQL` with the SQL as an argv argument.
fn run_cli_argv(
    program: &str,
    db: &Path,
    sql: &str,
    vector_env: Option<&str>,
) -> Output {
    let mut command = Command::new(program);
    command.arg(db).arg(sql);
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"))
}

/// Runs the CLI with its stdout attached directly to `out_path` (the same
/// thing as a shell `> out_path` redirect).  The returned `Outcome` carries
/// the exact bytes of the output file in `stdout`.
fn run_cli_stdout_file(
    program: &str,
    db: &Path,
    script: &str,
    vector_env: Option<&str>,
    out_path: &Path,
) -> Outcome {
    let file = File::create(out_path)
        .unwrap_or_else(|error| panic!("failed to create {}: {error}", out_path.display()));
    let mut command = Command::new(program);
    command.arg(db);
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
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start {program}: {error}"));
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(script.as_bytes())
        .unwrap_or_else(|error| panic!("failed to write SQL to {program}: {error}"));
    let output = child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}"));
    Outcome {
        code: output.status.code(),
        stdout: fs::read(out_path).unwrap_or_else(|error| {
            panic!("failed to read {}: {error}", out_path.display())
        }),
        stderr: output.stderr,
    }
}

#[derive(Debug)]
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

fn preview(bytes: &[u8], max: usize) -> String {
    let len = bytes.len().min(max);
    format!("{:?}", String::from_utf8_lossy(&bytes[..len]))
}

fn hex_window(bytes: &[u8], at: usize) -> String {
    let start = at.saturating_sub(8);
    let end = (at + 24).min(bytes.len());
    let mut out = String::new();
    for &byte in &bytes[start..end] {
        out.write_fmt(format_args!("{byte:02x} ")).expect("write to String cannot fail");
    }
    out
}

fn first_difference(expected: &[u8], actual: &[u8]) -> Option<usize> {
    expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .or_else(|| {
            if expected.len() == actual.len() {
                None
            } else {
                Some(expected.len().min(actual.len()))
            }
        })
}

fn describe(label: &str, outcome: &Outcome) -> String {
    format!(
        "{label}: exit={:?} stdout_len={} stdout_prefix={} stderr={:?}",
        outcome.code,
        outcome.stdout.len(),
        preview(&outcome.stdout, 240),
        String::from_utf8_lossy(&outcome.stderr),
    )
}

/// Returns a detailed mismatch report, or `None` when exit status, stderr and
/// stdout all match byte-for-byte.
fn compare_outcomes(
    context: &str,
    expected: &Outcome,
    actual: &Outcome,
) -> Option<String> {
    if expected.code == actual.code
        && expected.stderr == actual.stderr
        && expected.stdout == actual.stdout
    {
        return None;
    }
    let diff = first_difference(&expected.stdout, &actual.stdout);
    let diff_detail = diff.map_or_else(
        || "stdout identical".to_owned(),
        |at| {
            format!(
                "first stdout difference at byte {at}\n    \
                 oracle bytes around diff: {}\n    \
                 ours bytes around diff:   {}",
                hex_window(&expected.stdout, at),
                hex_window(&actual.stdout, at),
            )
        },
    );
    Some(format!(
        "{context}: mismatch\n  \
         {}\n  \
         {}\n  \
         oracle stdout len {}, ours stdout len {}\n  \
         {diff_detail}\n  \
         oracle stdout prefix: {}\n  \
         ours stdout prefix:   {}\n  \
         oracle stderr: {:?}\n  \
         ours stderr:   {:?}",
        describe("oracle", expected),
        describe("ours", actual),
        expected.stdout.len(),
        actual.stdout.len(),
        preview(&expected.stdout, 320),
        preview(&actual.stdout, 320),
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr),
    ))
}

fn assert_query_parity(label: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if expected.status.code() != Some(0) {
            failures.push(format!(
                "query: {sql}\n  oracle did not succeed: {}",
                describe("oracle", &Outcome::from_output(expected))
            ));
            continue;
        }
        let expected = Outcome::from_output(expected);
        for (vector_mode, vector_env) in VECTOR_MODES {
            let actual = Outcome::from_output(run_cli(OURS, db, sql, vector_env));
            if let Some(report) = compare_outcomes(
                &format!("query: {sql}\n  RUSTY_VECTOR={vector_mode}"),
                &expected,
                &actual,
            ) {
                failures.push(report);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: full scan output parity failures:\n{}",
        failures.join("\n\n")
    );
}

/// Runs a dot-command script against the oracle and our CLI in all three
/// `RUSTY_VECTOR` configurations.  Returns the oracle's outcome.
fn assert_script_parity(label: &str, db: &Path, script: &str) -> Outcome {
    let expected = run_cli(SQLITE3, db, script, None);
    assert_eq!(
        expected.status.code(),
        Some(0),
        "{label}: oracle failed for script:\n{script}\n{}",
        describe("oracle", &Outcome::from_output(run_cli(
            SQLITE3, db, script, None
        )))
    );
    let expected = Outcome::from_output(expected);
    let mut failures = Vec::new();
    for (vector_mode, vector_env) in VECTOR_MODES {
        let actual = Outcome::from_output(run_cli(OURS, db, script, vector_env));
        if let Some(report) = compare_outcomes(
            &format!("script:\n{script}\n  RUSTY_VECTOR={vector_mode}"),
            &expected,
            &actual,
        ) {
            failures.push(report);
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: full scan script parity failures:\n{}",
        failures.join("\n\n")
    );
    expected
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-full-scan-output-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        assert_eq!(
            output.status.code(),
            Some(0),
            "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
            describe("oracle", &Outcome::from_output(output))
        );
        assert!(
            output.stderr.is_empty(),
            "reference sqlite3 wrote to stderr while seeding `{name}`:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self { dir, db }
    }

    fn db(&self) -> &Path {
        &self.db
    }

    fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn large_scan_projections_filters_ordering_and_overflow_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("projections");
    let db = fixture.db();

    // Confirm the fixture really has 5000 rows, overflow pages and the
    // expected total overflow payload size.
    assert!(
        fs::metadata(db).expect("database metadata").len() > 256 * 1024,
        "fixture should contain overflow pages"
    );
    let probe = run_cli(
        SQLITE3,
        db,
        "SELECT count(*), sum(length(longtxt)), sum(length(longblob)), count(longtxt), count(longblob) FROM big;",
        None,
    );
    assert_eq!(probe.status.code(), Some(0));
    assert_eq!(probe.stdout, b"5000|100277|60000|20|10\n");

    let expected_small = run_cli(
        SQLITE3,
        db,
        "SELECT id, txt FROM big WHERE id IN (1, 5, 20) ORDER BY id;",
        None,
    );
    assert_eq!(expected_small.status.code(), Some(0));
    assert_eq!(expected_small.stdout, b"1|\n5|nul\n20|\n");

    assert_query_parity(
        "projections/filters/ordering/overflow",
        db,
        &[
            // SELECT text (all rows) and SELECT * (all rows, including
            // overflow payloads and raw BLOB bytes).
            "SELECT txt FROM big;",
            "SELECT * FROM big;",
            // Multiple columns, reordered columns, duplicated columns and
            // aliases.
            "SELECT txt, id, txt AS again, n AS num, n, r, blob FROM big;",
            "SELECT id AS row_id, rowid, _rowid_, oid, n + 1 AS next_n, r * 2.0 AS doubled, txt || '!' AS bang, length(blob) AS blen FROM big;",
            "SELECT rowid AS rid, id, oid FROM big WHERE id IN (1, 20, 250, 500, 1000, 2500, 4999, 5000) ORDER BY rid;",
            "SELECT * FROM big WHERE id IN (1, 20, 250, 500, 5000) ORDER BY id;",
            // WHERE filters over the full scan.
            "SELECT id, n, r, txt, blob FROM big WHERE id BETWEEN 1000 AND 1050;",
            "SELECT id, txt FROM big WHERE id % 997 = 0;",
            "SELECT id, txt FROM big WHERE txt IS NULL ORDER BY id LIMIT 12;",
            "SELECT id, blob FROM big WHERE blob IS NULL ORDER BY id LIMIT 12;",
            "SELECT id, txt FROM big WHERE id > 4000 AND n IS NOT NULL ORDER BY id DESC LIMIT 10;",
            "SELECT id, txt FROM big WHERE id IN (2, 3, 4, 5, 6, 7, 8, 11, 12, 20, 23) ORDER BY id;",
            // LIMIT/OFFSET and ORDER BY.
            "SELECT id, txt FROM big LIMIT 10;",
            "SELECT id, txt FROM big LIMIT 15 OFFSET 4985;",
            "SELECT id, txt FROM big ORDER BY id DESC LIMIT 12 OFFSET 7;",
            "SELECT id, txt FROM big ORDER BY txt, id LIMIT 25;",
            "SELECT id, n FROM big ORDER BY n DESC, id LIMIT 15;",
            "SELECT id, length(txt), length(blob) FROM big ORDER BY length(blob) DESC, id LIMIT 20;",
            // Overflow TEXT and BLOB values, both length/metadata views and
            // raw payloads.
            "SELECT id, length(longtxt), substr(longtxt, 1, 12), length(longblob), hex(substr(longblob, 1, 4)) FROM big WHERE longtxt IS NOT NULL OR longblob IS NOT NULL ORDER BY id;",
            "SELECT id, longtxt FROM big WHERE id IN (250, 500, 1000);",
            "SELECT id, hex(longblob) FROM big WHERE id = 500;",
            // Aggregates over the full scan, including overflow values.
            "SELECT count(*), count(txt), count(blob), count(longtxt), count(longblob), sum(length(longtxt)), sum(length(longblob)) FROM big;",
        ],
    );
}

#[test]
fn large_scan_all_cli_output_modes_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("modes");
    let db = fixture.db();

    for mode in MODES {
        for headers in ["on", "off"] {
            let script = format!(
                ".headers {headers}\n.mode {mode}\n.nullvalue NULL\n{FULL_SCAN_QUERY}\n"
            );
            let outcome = assert_script_parity(
                &format!("mode={mode} headers={headers} nullvalue=NULL"),
                db,
                &script,
            );
            assert!(
                !outcome.stdout.is_empty(),
                "mode={mode} headers={headers} produced no output"
            );

            // Spot-check that each mode really rendered the full 5000-row scan
            // with the expected mode-specific representation.
            assert!(
                contains_bytes(&outcome.stdout, b"row-00019")
                    || contains_bytes(&outcome.stdout, b"\\\\u0072\\\\u006f\\\\u0077")
                    || contains_bytes(&outcome.stdout, b"'row-00019'")
                    || mode == "column",
                "mode={mode}: expected row-00019 in output"
            );
            if headers == "on" {
                match mode {
                    "list" => {
                        assert!(outcome.stdout.starts_with(b"id|n|r|txt|blob\n"));
                        assert!(contains_bytes(&outcome.stdout, b"|nul|"));
                        assert!(contains_bytes(&outcome.stdout, b"|NULL|"));
                        assert!(contains_bytes(&outcome.stdout, b"ctrl^A^B^_end"));
                        assert!(contains_bytes(&outcome.stdout, b"\n5000|"));
                    }
                    "csv" => {
                        assert!(outcome.stdout.starts_with(b"id,n,r,txt,blob\r\n"));
                        assert!(contains_bytes(&outcome.stdout, &[0xff, 0xfe, 0x80]));
                    }
                    "json" => {
                        assert!(outcome.stdout.starts_with(b"[{\"id\":1,"));
                        assert!(contains_bytes(&outcome.stdout, b"\"txt\":null"));
                        assert!(contains_bytes(
                            &outcome.stdout,
                            b"\"blob\":\"\\u0000\\u00ff\\u0041\""
                        ));
                        assert!(contains_bytes(&outcome.stdout, b"\"id\":5000"));
                    }
                    "quote" => {
                        assert!(outcome.stdout.starts_with(b"'id','n','r','txt','blob'\n"));
                        assert!(contains_bytes(&outcome.stdout, b"x'fffe80'"));
                        assert!(contains_bytes(&outcome.stdout, b"NULL"));
                    }
                    "column" => {
                        assert!(outcome.stdout.trim_ascii_start().starts_with(b"id"));
                        assert!(contains_bytes(&outcome.stdout, b"ctrl^A^B^_end"));
                        assert!(contains_bytes(&outcome.stdout, b"row-00019"));
                    }
                    _ => {}
                }
            }
        }
    }

    // Default nullvalue (unset) behavior for every mode, with headers on.
    for mode in MODES {
        let script = format!(".headers on\n.mode {mode}\n{FULL_SCAN_QUERY}\n");
        let outcome =
            assert_script_parity(&format!("mode={mode} headers=on default nullvalue"), db, &script);
        assert_ne!(outcome.stdout, [] as [u8; 0]);
    }
}

#[test]
fn control_chars_nul_truncation_and_invalid_utf8_blob_match_oracle_in_all_modes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("special");
    let db = fixture.db();
    // Rows 1..25 include: empty/NULL/short/long TEXT, tab, CR/LF, controls,
    // embedded NUL, quotes, multi-byte UTF-8, empty/NULL blobs, NUL bytes,
    // invalid UTF-8 bytes, and zero blobs.
    let query =
        "SELECT id, n, r, txt, blob FROM big WHERE id BETWEEN 1 AND 25 ORDER BY id;";

    for mode in MODES {
        for headers in ["on", "off"] {
            let script =
                format!(".headers {headers}\n.mode {mode}\n.nullvalue <nil>\n{query}\n");
            let outcome = assert_script_parity(
                &format!("special mode={mode} headers={headers}"),
                db,
                &script,
            );
            // NUL truncates TEXT at "nul" in all modes.
            assert!(
                contains_bytes(&outcome.stdout, b"nul"),
                "mode={mode}: expected NUL-truncated text 'nul'"
            );
            assert!(
                !contains_bytes(&outcome.stdout, b"nul\0tail"),
                "mode={mode}: TEXT output must stop at the embedded NUL"
            );
            // Custom nullvalue is honored outside JSON (JSON always uses
            // `null`).
            if mode == "json" {
                assert!(contains_bytes(&outcome.stdout, b"\"txt\":null"));
            } else {
                assert!(
                    contains_bytes(&outcome.stdout, b"<nil>"),
                    "mode={mode}: expected custom nullvalue <nil>"
                );
            }
            // The invalid UTF-8 blob x'fffe80' is rendered in each mode's
            // native encoding.
            match mode {
                "json" => assert!(contains_bytes(
                    &outcome.stdout,
                    b"\"blob\":\"\\u00ff\\u00fe\\u0080\""
                )),
                "quote" => assert!(contains_bytes(&outcome.stdout, b"x'fffe80'")),
                "list" | "csv" | "column" => {
                    assert!(contains_bytes(&outcome.stdout, &[0xff, 0xfe, 0x80]));
                }
                _ => {}
            }
        }
    }
}

#[test]
fn stdout_file_redirect_and_output_dot_commands_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("redirect");
    let db = fixture.db();

    // 1. OS-level stdout redirect to a file: compare the exact file bytes,
    // stderr and exit status.
    let redirect_script = format!(
        ".headers on\n.mode csv\n.nullvalue NULL\n{query}\nSELECT count(*) FROM big;\n",
        query = "SELECT id, n, r, txt, blob FROM big;"
    );
    let oracle_file = fixture.dir().join("oracle_stdout.csv");
    let expected = run_cli_stdout_file(SQLITE3, db, &redirect_script, None, &oracle_file);
    assert_eq!(expected.code, Some(0));
    assert_eq!(expected.stderr, [] as [u8; 0]);
    assert!(expected.stdout.len() > 100_000);

    for (vector_mode, vector_env) in VECTOR_MODES {
        let ours_file = fixture.dir().join(format!("ours_stdout_{vector_mode}.csv"));
        let actual =
            run_cli_stdout_file(OURS, db, &redirect_script, vector_env, &ours_file);
        if let Some(report) =
            compare_outcomes(&format!("stdout redirect RUSTY_VECTOR={vector_mode}"), &expected, &actual)
        {
            panic!("{report}");
        }
    }

    // 2. `.output FILE` followed by `.output stdout`.
    let oracle_output = fixture.dir().join("oracle_dot_output.txt");
    let ours_output = fixture.dir().join("ours_dot_output.txt");
    let oracle_script = format!(
        ".headers on\n.mode list\n.nullvalue NULL\n.output {}\nSELECT id, txt FROM big WHERE id BETWEEN 100 AND 150 ORDER BY id;\n.output stdout\nSELECT count(*) AS total FROM big;\n",
        oracle_output.display()
    );
    let expected = assert_script_parity(".output FILE", db, &oracle_script);
    let expected_file =
        fs::read(&oracle_output).expect("oracle .output file should exist");
    assert_ne!(expected_file, [] as [u8; 0]);
    assert!(expected.stdout.starts_with(b"total\n5000\n"));
    for (vector_mode, vector_env) in VECTOR_MODES {
        let ours_script = format!(
            ".headers on\n.mode list\n.nullvalue NULL\n.output {}\nSELECT id, txt FROM big WHERE id BETWEEN 100 AND 150 ORDER BY id;\n.output stdout\nSELECT count(*) AS total FROM big;\n",
            ours_output.display()
        );
        let actual = Outcome::from_output(run_cli(OURS, db, &ours_script, vector_env));
        if let Some(report) =
            compare_outcomes(&format!(".output stdout RUSTY_VECTOR={vector_mode}"), &expected, &actual)
        {
            panic!("{report}");
        }
        let actual_file =
            fs::read(&ours_output).expect("ours .output file should exist");
        assert_eq!(
            actual_file, expected_file,
            ".output file bytes differ for RUSTY_VECTOR={vector_mode}"
        );
    }

    // 3. `.once FILE` redirects only the next command.
    let oracle_once = fixture.dir().join("oracle_dot_once.txt");
    let ours_once = fixture.dir().join("ours_dot_once.txt");
    let oracle_once_script = format!(
        ".headers on\n.mode json\n.nullvalue NULL\n.once {}\nSELECT id, txt, blob FROM big WHERE id BETWEEN 4990 AND 5000 ORDER BY id;\nSELECT count(*) AS total FROM big;\n",
        oracle_once.display()
    );
    let expected = assert_script_parity(".once FILE", db, &oracle_once_script);
    let expected_once = fs::read(&oracle_once).expect("oracle .once file should exist");
    assert_ne!(expected_once, [] as [u8; 0]);
    assert!(expected.stdout.starts_with(b"[{\"total\":5000}]"));
    for (vector_mode, vector_env) in VECTOR_MODES {
        let ours_once_script = format!(
            ".headers on\n.mode json\n.nullvalue NULL\n.once {}\nSELECT id, txt, blob FROM big WHERE id BETWEEN 4990 AND 5000 ORDER BY id;\nSELECT count(*) AS total FROM big;\n",
            ours_once.display()
        );
        let actual = Outcome::from_output(run_cli(OURS, db, &ours_once_script, vector_env));
        if let Some(report) =
            compare_outcomes(&format!(".once stdout RUSTY_VECTOR={vector_mode}"), &expected, &actual)
        {
            panic!("{report}");
        }
        let actual_once = fs::read(&ours_once).expect("ours .once file should exist");
        assert_eq!(
            actual_once, expected_once,
            ".once file bytes differ for RUSTY_VECTOR={vector_mode}"
        );
    }
}

#[test]
fn empty_and_all_null_tables_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("empty_null");
    let db = fixture.db();

    assert_query_parity(
        "empty/all-null",
        db,
        &[
            "SELECT * FROM empty;",
            "SELECT txt FROM empty;",
            "SELECT id, n, r, txt, blob FROM empty WHERE id > 0;",
            "SELECT id, n, r, txt, blob FROM empty ORDER BY id LIMIT 5 OFFSET 2;",
            "SELECT * FROM allnull ORDER BY id;",
            "SELECT txt, blob FROM allnull ORDER BY id;",
            "SELECT * FROM onlynull;",
            "SELECT a, b, c FROM onlynull WHERE a IS NULL;",
            "SELECT count(*), count(n), count(r), count(txt), count(blob) FROM allnull;",
            "SELECT count(*) FROM onlynull WHERE a IS NULL;",
            "SELECT id, n + 1, coalesce(txt, 'none'), length(blob) FROM allnull ORDER BY id;",
        ],
    );

    for mode in MODES {
        for headers in ["on", "off"] {
            let empty_script =
                format!(".headers {headers}\n.mode {mode}\n.nullvalue NULL\nSELECT * FROM empty;\n");
            assert_script_parity(
                &format!("empty mode={mode} headers={headers}"),
                db,
                &empty_script,
            );
            let null_script =
                format!(".headers {headers}\n.mode {mode}\n.nullvalue NULL\nSELECT * FROM allnull ORDER BY id;\n");
            let outcome = assert_script_parity(
                &format!("allnull mode={mode} headers={headers}"),
                db,
                &null_script,
            );
            if headers == "on" {
                assert!(
                    contains_bytes(&outcome.stdout, b"NULL")
                        || contains_bytes(&outcome.stdout, b"<nil>")
                        || mode == "json",
                    "allnull mode={mode}: expected NULL rendering"
                );
            }
        }
    }
}

#[test]
fn argv_full_scan_queries_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("argv");
    let db = fixture.db();
    let queries = [
        "SELECT txt FROM big;",
        "SELECT * FROM big;",
        "SELECT id, n, r, txt, blob FROM big WHERE id BETWEEN 100 AND 120 ORDER BY id;",
        "SELECT id, txt FROM big ORDER BY id DESC LIMIT 11 OFFSET 10;",
        "SELECT id, length(longtxt), length(longblob) FROM big WHERE longtxt IS NOT NULL OR longblob IS NOT NULL ORDER BY id;",
        "SELECT * FROM empty;",
        "SELECT * FROM allnull ORDER BY id;",
    ];
    let mut failures = Vec::new();
    for sql in queries {
        let expected = run_cli_argv(SQLITE3, db, sql, None);
        if expected.status.code() != Some(0) {
            failures.push(format!(
                "argv query: {sql}\n  oracle failed: {}",
                describe("oracle", &Outcome::from_output(expected))
            ));
            continue;
        }
        let expected = Outcome::from_output(expected);
        for (vector_mode, vector_env) in VECTOR_MODES {
            let actual = Outcome::from_output(run_cli_argv(OURS, db, sql, vector_env));
            if let Some(report) = compare_outcomes(
                &format!("argv query: {sql}\n  RUSTY_VECTOR={vector_mode}"),
                &expected,
                &actual,
            ) {
                failures.push(report);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "argv full scan parity failures:\n{}",
        failures.join("\n\n")
    );
}
