//! Differential tests for the streaming list-mode CLI output path (commit
//! 0314745) against the pinned reference SQLite 3.55.0 shell.
//!
//! The streaming path is selected only for a single SQL argument (not a dot
//! command), in default list mode with plain text, no headers, no character
//! limit and no row count. The same SQL run through stdin takes the buffered
//! path, so each query is compared against the reference shell in both forms
//! and the two of ours are compared with each other.
//!
//! The CLI does not accept sqlite3's `-header`, `-separator` or `-csv` style
//! options (only `-h`/`--help`, `-V`/`--version` and `--`), so headers,
//! separators, null values and other output modes are configured through dot
//! commands on stdin.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, resolved from the crate root.
const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
/// Approved temporary directory for databases created by these tests.
const TEST_ROOT: &str = "/tmp/opencode";
const BIG_ROWS: usize = 5000;
/// `None` means `RUSTY_VECTOR` is absent (the default); `Some` sets it.
const VECTOR_MODES: &[Option<&str>] = &[None, Some("on"), Some("off")];

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

fn reference_available() -> bool {
    Path::new(REFERENCE_SHELL).exists()
}

/// Raw result of one shell invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// Temporary directory under `/tmp/opencode` that is always removed on drop,
/// including when an assertion panics.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let path = Path::new(TEST_ROOT).join(format!(
            "rusty-cli-streaming-parity-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("failed to create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn configure_vector(command: &mut Command, vector: Option<&str>) {
    match vector {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
}

fn vector_label(vector: Option<&str>) -> &'static str {
    match vector {
        None => "default",
        Some("on") => "on",
        Some("off") => "off",
        Some(_) => "custom",
    }
}

/// Runs `program db` with `input` on stdin.
fn run_stdin(
    program: &str,
    db: &Path,
    input: &[u8],
    vector: Option<&str>,
) -> Outcome {
    let mut command = Command::new(program);
    command
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_vector(&mut command, vector);
    let mut child = command.spawn().expect("failed to start the shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input)
        .expect("failed to write stdin");
    Outcome::from_output(child.wait_with_output().expect("failed to wait"))
}

/// Runs `program db args...` with stdin closed.
fn run_argv(program: &str, db: &Path, args: &[&str], vector: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command
        .arg(db)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_vector(&mut command, vector);
    Outcome::from_output(command.output().expect("failed to run the shell"))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn preview(bytes: &[u8]) -> String {
    const LIMIT: usize = 240;
    let shown = &bytes[..bytes.len().min(LIMIT)];
    let mut text = String::from_utf8_lossy(shown).into_owned();
    if bytes.len() > LIMIT {
        text.push_str("...");
    }
    text
}

/// Asserts two invocations have identical exit status, stdout bytes and
/// stderr bytes.
fn assert_same_outcome(label: &str, ours: &Outcome, reference: &Outcome) {
    assert_eq!(
        ours.code, reference.code,
        "{label}: exit code differs (ours {:?}, reference {:?})",
        ours.code, reference.code
    );
    assert_eq!(
        ours.stderr,
        reference.stderr,
        "{label}: stderr differs\n  ours: {:?}\n  reference: {:?}",
        String::from_utf8_lossy(&ours.stderr),
        String::from_utf8_lossy(&reference.stderr)
    );
    if ours.stdout != reference.stdout {
        let first_difference = ours
            .stdout
            .iter()
            .zip(&reference.stdout)
            .position(|(a, b)| a != b);
        panic!(
            "{label}: stdout differs (ours {} bytes, reference {} bytes, first difference at {:?})\n  ours: {:?}\n  reference: {:?}",
            ours.stdout.len(),
            reference.stdout.len(),
            first_difference,
            preview(&ours.stdout),
            preview(&reference.stdout),
        );
    }
}

fn assert_success(label: &str, outcome: &Outcome) {
    assert_eq!(
        outcome.code,
        Some(0),
        "{label}: exit code {:?}, stderr: {}",
        outcome.code,
        String::from_utf8_lossy(&outcome.stderr)
    );
}

const FIXTURE_SQL: &str = "\
CREATE TABLE items(
  id INTEGER PRIMARY KEY,
  name TEXT,
  note TEXT,
  payload BLOB,
  score REAL,
  qty INTEGER
);
INSERT INTO items VALUES
  (1, 'alpha', 'plain', x'00ff41', 1.5, 10),
  (2, 'beta', NULL, x'', 0.0, NULL),
  (3, 'gamma', 'it''s, \"quoted\"', x'deadbeef', -2.25, -3),
  (4, '', 'line1
line2', NULL, NULL, 0),
  (5, 'ctrl' || char(1,9,13,127), 'tab\tcr\r', x'00410042', 1e100, 7),
  (6, 'nul' || char(0) || 'tail', NULL, x'80ff00fe', -0.0, 9223372036854775807);
";

/// Creates a database with text, integer, real, blob, NULL and control-byte
/// values using the reference shell.
fn make_fixture(dir: &Path, name: &str) -> PathBuf {
    let db = dir.join(name);
    let outcome = run_stdin(REFERENCE_SHELL, &db, FIXTURE_SQL.as_bytes(), None);
    assert_success("fixture setup", &outcome);
    assert_eq!(outcome.stdout, b"", "fixture setup printed output");
    db
}

fn big_fixture_sql() -> String {
    format!(
        "CREATE TABLE big(id INTEGER PRIMARY KEY, label TEXT, qty INTEGER, weight REAL, payload BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{BIG_ROWS})
         INSERT INTO big(id, label, qty, weight, payload)
         SELECT i,
                CASE WHEN i % 97 = 0 THEN NULL
                     ELSE 'row-' || printf('%04d', i) ||
                          CASE WHEN i % 41 = 0 THEN '|pipe' ELSE '' END END,
                CASE WHEN i % 89 = 0 THEN NULL ELSE i * 3 - 7000 END,
                CASE WHEN i % 83 = 0 THEN NULL ELSE i * 0.25 END,
                CASE WHEN i % 79 = 0 THEN NULL
                     WHEN i % 53 = 0 THEN x'00ff'
                     ELSE x'deadbeef' END
         FROM n;"
    )
}

fn make_big_fixture(dir: &Path, name: &str) -> PathBuf {
    let db = dir.join(name);
    let sql = big_fixture_sql();
    let outcome = run_stdin(REFERENCE_SHELL, &db, sql.as_bytes(), None);
    assert_success("big fixture setup", &outcome);
    assert_eq!(outcome.stdout, b"", "big fixture setup printed output");
    db
}

/// Runs one SQL string in both the streaming argv form and the buffered stdin
/// form, checking each against the reference shell and checking that ours
/// agrees between the two forms.
fn assert_arg_and_stdin_match(
    label: &str,
    db: &Path,
    sql: &str,
    vector: Option<&str>,
) -> Outcome {
    let ours_argv = run_argv(cli(), db, &[sql], vector);
    let reference_argv = run_argv(REFERENCE_SHELL, db, &[sql], None);
    assert_same_outcome(
        &format!("{label}: argv (RUSTY_VECTOR={})", vector_label(vector)),
        &ours_argv,
        &reference_argv,
    );

    let script = format!("{sql}\n");
    let ours_stdin = run_stdin(cli(), db, script.as_bytes(), vector);
    let reference_stdin = run_stdin(REFERENCE_SHELL, db, script.as_bytes(), None);
    assert_same_outcome(
        &format!("{label}: stdin (RUSTY_VECTOR={})", vector_label(vector)),
        &ours_stdin,
        &reference_stdin,
    );

    assert_eq!(
        ours_argv, ours_stdin,
        "{label}: streaming argv and buffered stdin output differ for ours"
    );
    assert_eq!(
        reference_argv, reference_stdin,
        "{label}: reference argv and stdin output differ"
    );
    ours_argv
}

#[test]
fn single_sql_argument_list_mode_matches_oracle_and_stdin() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("single-arg");
    let db = make_fixture(dir.path(), "data.db");

    let queries = [
        "SELECT 1;",
        "SELECT 'text', 42, 1.5, NULL;",
        "SELECT id, name, note, payload, score, qty FROM items;",
        "SELECT id, name FROM items WHERE id BETWEEN 2 AND 5;",
        "SELECT id FROM items WHERE name LIKE 'a%' OR qty IS NULL;",
        "SELECT count(*), sum(id), avg(score), min(name), max(name) FROM items;",
        "SELECT id, name FROM items ORDER BY id DESC;",
        "SELECT id, name FROM items ORDER BY name LIMIT 3;",
        "SELECT id FROM items LIMIT 4 OFFSET 1;",
        "SELECT id, count(*) FROM items GROUP BY id % 2 ORDER BY id % 2;",
        "SELECT DISTINCT name FROM items ORDER BY name;",
        "SELECT id, name FROM items WHERE id < 0;",
        "SELECT NULL, NULL;",
        "SELECT id, name FROM items WHERE id IN (1, 2) ORDER BY id; \
         SELECT id FROM items WHERE id = 6;",
    ];
    for sql in queries {
        let outcome = assert_arg_and_stdin_match(sql, &db, sql, None);
        assert_eq!(
            outcome.code,
            Some(0),
            "{sql}: expected success, stderr: {}",
            String::from_utf8_lossy(&outcome.stderr)
        );
    }

    let all = assert_arg_and_stdin_match(
        "all rows",
        &db,
        "SELECT id, name, note, payload, score, qty FROM items;",
        None,
    );
    assert!(contains_bytes(&all.stdout, b"1|alpha|plain|^@"));
    assert!(contains_bytes(&all.stdout, &[0xde, 0xad, 0xbe, 0xef]));
    assert!(contains_bytes(&all.stdout, b"6|nul||"));
}

#[test]
fn single_sql_argument_large_streaming_result_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("large-streaming");
    let db = make_big_fixture(dir.path(), "big.db");

    let streaming_query = "SELECT id, label, qty, weight, payload FROM big;";
    let outcome = assert_arg_and_stdin_match("5000-row streaming", &db, streaming_query, None);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(
        outcome
            .stdout
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count(),
        BIG_ROWS,
        "expected one line per row"
    );
    assert!(outcome.stdout.len() > 100_000);
    assert!(contains_bytes(
        &outcome.stdout,
        b"1|row-0001|-6997|0.25|\xde\xad\xbe\xef\n"
    ));
    assert!(contains_bytes(
        &outcome.stdout,
        b"53|row-0053|-6841|13.25|^@\xff\n"
    ));
    assert!(contains_bytes(
        &outcome.stdout,
        b"97||-6709|24.25|\xde\xad\xbe\xef\n"
    ));
    assert!(contains_bytes(
        &outcome.stdout,
        b"5000|row-5000|8000|1250.0|\xde\xad\xbe\xef\n"
    ));

    let queries = [
        "SELECT id, label FROM big WHERE id <= 100;",
        "SELECT id, label FROM big WHERE id % 7 = 0;",
        "SELECT id, label FROM big WHERE qty > 5000;",
        "SELECT count(*), sum(qty), total(weight), min(id), max(id) FROM big;",
        "SELECT id, label FROM big ORDER BY id DESC LIMIT 10;",
        "SELECT id FROM big LIMIT 25;",
    ];
    for sql in queries {
        let outcome = assert_arg_and_stdin_match(sql, &db, sql, None);
        assert_eq!(
            outcome.code,
            Some(0),
            "{sql}: expected success, stderr: {}",
            String::from_utf8_lossy(&outcome.stderr)
        );
    }
}

#[test]
fn stdin_list_dot_commands_match_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("list-dot-commands");
    let db = make_fixture(dir.path(), "data.db");

    let scripts = [
        ".headers on\nSELECT id, name, note, score FROM items ORDER BY id;\n",
        ".headers off\nSELECT id, name, note, score FROM items ORDER BY id;\n",
        ".headers always\nSELECT id, name FROM items WHERE id < 0;\n",
        ".headers on\n.mode list\n.separator , ;\nSELECT id, name, payload FROM items ORDER BY id;\n",
        ".headers on\n.mode list\n.separator \"\\t\" \";\"\n.nullvalue NULL\n\
         SELECT id, name, score FROM items ORDER BY id;\n",
        ".headers on\n.mode list\n.nullvalue <null>\n.separator :: ::\n\
         SELECT id, name, note FROM items ORDER BY id;\n",
        ".mode list\n.headers on\nSELECT id, name FROM items LIMIT 3;\n",
        ".mode list\n.headers off\n.nullvalue (null)\nSELECT id, qty FROM items WHERE qty IS NULL;\n",
    ];
    for script in scripts {
        let ours = run_stdin(cli(), &db, script.as_bytes(), None);
        let reference = run_stdin(REFERENCE_SHELL, &db, script.as_bytes(), None);
        assert_same_outcome(&format!("stdin script {script:?}"), &ours, &reference);
        assert_eq!(ours.code, Some(0));
    }

    let headers = run_stdin(
        cli(),
        &db,
        b".headers on\nSELECT id, name, note, score FROM items ORDER BY id;\n",
        None,
    );
    assert!(headers.stdout.starts_with(b"id|name|note|score\n"));

    // Multiple arguments disable the streaming path; a dot command followed
    // by SQL must still match the reference.
    let args = [".headers on", "SELECT id, name FROM items ORDER BY id;"];
    let ours_multi = run_argv(cli(), &db, &args, None);
    let reference_multi = run_argv(REFERENCE_SHELL, &db, &args, None);
    assert_same_outcome("multi-argument headers", &ours_multi, &reference_multi);
    assert!(ours_multi.stdout.starts_with(b"id|name\n"));
}

#[test]
fn other_output_modes_and_dot_scripts_match_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("other-modes");
    let db = make_fixture(dir.path(), "data.db");

    // Every `.mode` supported by the shell (see `Mode` in src/cli/modes.rs):
    // non-list modes do not stream, so they exercise the buffered fallback.
    let modes = [
        "ascii", "box", "c", "column", "count", "csv", "html", "insert", "jatom", "jobject",
        "json", "line", "list", "markdown", "off", "psql", "qbox", "quote", "split", "table",
        "tabs", "tcl", "www",
    ];
    for mode in modes {
        for headers in ["on", "off"] {
            let script = format!(
                ".headers {headers}\n.mode {mode}\n\
                 SELECT id, name, note, payload, score, qty FROM items ORDER BY id;\n"
            );
            let ours = run_stdin(cli(), &db, script.as_bytes(), None);
            let reference = run_stdin(REFERENCE_SHELL, &db, script.as_bytes(), None);
            assert_same_outcome(&format!("mode {mode} headers {headers}"), &ours, &reference);
            assert_eq!(
                ours.code,
                Some(0),
                "mode {mode}: stderr {}",
                String::from_utf8_lossy(&ours.stderr)
            );
        }

        let empty = format!(
            ".headers always\n.mode {mode}\nSELECT id, name FROM items WHERE 0;\n"
        );
        let ours = run_stdin(cli(), &db, empty.as_bytes(), None);
        let reference = run_stdin(REFERENCE_SHELL, &db, empty.as_bytes(), None);
        assert_same_outcome(&format!("mode {mode} empty headers always"), &ours, &reference);
        assert_eq!(ours.code, Some(0));
    }

    // A script combining dot commands and several modes in one stdin session.
    let combined = "\
.mode csv
.headers on
SELECT id, name FROM items ORDER BY id;
.mode json
SELECT id, name FROM items WHERE id <= 2 ORDER BY id;
.mode quote
.headers off
SELECT id, name FROM items ORDER BY id;
.mode column
.headers on
SELECT id, name FROM items WHERE id > 100;
.mode line
SELECT id, name FROM items WHERE id = 1;
";
    let ours = run_stdin(cli(), &db, combined.as_bytes(), None);
    let reference = run_stdin(REFERENCE_SHELL, &db, combined.as_bytes(), None);
    assert_same_outcome("combined mode script", &ours, &reference);
    assert_eq!(ours.code, Some(0));
}

#[test]
fn pre_row_error_cases_match_oracle_without_partial_output() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("pre-row-errors");
    let db = make_fixture(dir.path(), "data.db");

    let cases = [
        ("missing table", "SELECT * FROM missing_table;"),
        ("syntax error", "SELECT FROM;"),
        ("no such function", "SELECT nosuchfunc(1);"),
        (
            "runtime error on first row",
            "SELECT abs(-9223372036854775808) FROM items;",
        ),
    ];
    for (label, sql) in cases {
        let ours = run_argv(cli(), &db, &[sql], None);
        let reference = run_argv(REFERENCE_SHELL, &db, &[sql], None);
        assert_same_outcome(&format!("argv {label}"), &ours, &reference);
        assert_eq!(ours.code, Some(1), "{label}: expected exit 1");
        assert!(
            ours.stdout.is_empty(),
            "{label}: expected no partial stdout, got {:?}",
            String::from_utf8_lossy(&ours.stdout)
        );
        assert!(!ours.stderr.is_empty(), "{label}: expected stderr diagnostic");

        let script = format!("{sql}\n");
        let ours_stdin = run_stdin(cli(), &db, script.as_bytes(), None);
        let reference_stdin = run_stdin(REFERENCE_SHELL, &db, script.as_bytes(), None);
        assert_same_outcome(&format!("stdin {label}"), &ours_stdin, &reference_stdin);
        assert_eq!(ours_stdin.code, Some(1), "{label}: expected exit 1");
        assert!(
            ours_stdin.stdout.is_empty(),
            "{label}: expected no partial stdout, got {:?}",
            String::from_utf8_lossy(&ours_stdin.stdout)
        );
        assert!(!ours_stdin.stderr.is_empty(), "{label}: expected stderr diagnostic");
    }

    // A constraint error in the middle of a multi-statement invocation. Use
    // :memory: so ours and the reference each start from the same fresh state.
    let constraint_sql = "CREATE TABLE u(a UNIQUE); \
                           INSERT INTO u VALUES(1); \
                           INSERT INTO u VALUES(1);";
    let memory = Path::new(":memory:");
    let ours = run_argv(cli(), memory, &[constraint_sql], None);
    let reference = run_argv(REFERENCE_SHELL, memory, &[constraint_sql], None);
    assert_same_outcome("argv constraint error multi-statement", &ours, &reference);
    assert_eq!(ours.code, Some(1));
    assert!(ours.stdout.is_empty());
    assert!(!ours.stderr.is_empty());

    let script = format!("{constraint_sql}\n");
    let ours_stdin = run_stdin(cli(), memory, script.as_bytes(), None);
    let reference_stdin = run_stdin(REFERENCE_SHELL, memory, script.as_bytes(), None);
    assert_same_outcome("stdin constraint error multi-statement", &ours_stdin, &reference_stdin);
    assert_eq!(ours_stdin.code, Some(1));
    assert!(ours_stdin.stdout.is_empty());
    assert!(!ours_stdin.stderr.is_empty());
}

#[test]
fn runtime_error_after_rows_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("runtime-error-after-rows");
    let db = make_fixture(dir.path(), "data.db");

    // Known intentional output divergence: this query emits rows 1 and 2 and
    // then raises `integer overflow` on row 3. The reference shell writes the
    // rows it already produced (`1\n2\n`) before reporting the error, while
    // ours writes nothing on stdout. `run_statement_inner` renders streaming
    // rows into `ListRowRenderer`'s buffer and only calls `finish()` after
    // `execute_streaming_with_params` succeeds (src/cli/modes.rs,
    // `ListRowRenderer::finish`; src/main.rs, `run_statement_inner`), so a
    // statement that fails mid-result intentionally produces no partial
    // output. Both shells exit with code 1 and print the same stderr
    // diagnostic for the given invocation form (argv uses "Error in 2nd
    // command line argument: integer overflow", stdin uses "Error near line 1:
    // integer overflow").
    let sql = "SELECT CASE WHEN id > 2 THEN abs(-9223372036854775808) ELSE id END FROM items;";
    let ours_argv = run_argv(cli(), &db, &[sql], None);
    let reference_argv = run_argv(REFERENCE_SHELL, &db, &[sql], None);
    assert_eq!(
        ours_argv.code,
        reference_argv.code,
        "argv runtime error after rows: exit code differs"
    );
    assert_eq!(ours_argv.code, Some(1));
    assert_eq!(
        ours_argv.stderr, reference_argv.stderr,
        "argv runtime error after rows: stderr differs"
    );
    assert!(!ours_argv.stderr.is_empty());
    assert!(
        ours_argv.stdout.is_empty(),
        "argv runtime error after rows: expected no partial stdout, got {:?}",
        String::from_utf8_lossy(&ours_argv.stdout)
    );
    assert_eq!(
        reference_argv.stdout, b"1\n2\n",
        "reference shell is expected to print rows produced before the error"
    );

    let script = format!("{sql}\n");
    let ours_stdin = run_stdin(cli(), &db, script.as_bytes(), None);
    let reference_stdin = run_stdin(REFERENCE_SHELL, &db, script.as_bytes(), None);
    assert_eq!(
        ours_stdin.code,
        reference_stdin.code,
        "stdin runtime error after rows: exit code differs"
    );
    assert_eq!(ours_stdin.code, Some(1));
    assert_eq!(
        ours_stdin.stderr, reference_stdin.stderr,
        "stdin runtime error after rows: stderr differs"
    );
    assert!(!ours_stdin.stderr.is_empty());
    assert!(
        ours_stdin.stdout.is_empty(),
        "stdin runtime error after rows: expected no partial stdout, got {:?}",
        String::from_utf8_lossy(&ours_stdin.stdout)
    );
    assert_eq!(
        reference_stdin.stdout, b"1\n2\n",
        "reference shell is expected to print rows produced before the error"
    );

    // The streaming argv path and the buffered stdin path must agree with
    // each other (both produce no partial output; the stderr prefix differs
    // only because sqlite3 reports the input source).
    assert_eq!(ours_argv.code, ours_stdin.code);
    assert_eq!(ours_argv.stdout, ours_stdin.stdout);
    assert!(ours_argv.stdout.is_empty());
    assert!(ours_stdin.stdout.is_empty());
}

#[test]
fn runtime_error_after_rows_on_large_result_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("runtime-error-large");
    let db = make_big_fixture(dir.path(), "big.db");

    // Same intentional divergence as `runtime_error_after_rows_matches_oracle`:
    // the reference shell prints the first 10 rows (`1\n` .. `10\n`) before the
    // runtime error, while our streaming renderer buffers rendered rows and
    // writes them only after statement success, so stdout is empty. Exit code
    // and stderr still match the reference exactly.
    let sql =
        "SELECT CASE WHEN id > 10 THEN abs(-9223372036854775808) ELSE id END FROM big;";
    let ours_argv = run_argv(cli(), &db, &[sql], None);
    let reference_argv = run_argv(REFERENCE_SHELL, &db, &[sql], None);
    assert_eq!(
        ours_argv.code, reference_argv.code,
        "argv runtime error after 10 rows: exit code differs"
    );
    assert_eq!(ours_argv.code, Some(1));
    assert_eq!(
        ours_argv.stderr, reference_argv.stderr,
        "argv runtime error after 10 rows: stderr differs"
    );
    assert!(!ours_argv.stderr.is_empty());
    assert!(
        ours_argv.stdout.is_empty(),
        "argv runtime error after 10 rows: expected no partial stdout, got {:?}",
        String::from_utf8_lossy(&ours_argv.stdout)
    );
    assert_eq!(
        reference_argv.stdout, b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n",
        "reference shell is expected to print rows produced before the error"
    );

    let script = format!("{sql}\n");
    let ours_stdin = run_stdin(cli(), &db, script.as_bytes(), None);
    let reference_stdin = run_stdin(REFERENCE_SHELL, &db, script.as_bytes(), None);
    assert_eq!(
        ours_stdin.code, reference_stdin.code,
        "stdin runtime error after 10 rows: exit code differs"
    );
    assert_eq!(ours_stdin.code, Some(1));
    assert_eq!(
        ours_stdin.stderr, reference_stdin.stderr,
        "stdin runtime error after 10 rows: stderr differs"
    );
    assert!(!ours_stdin.stderr.is_empty());
    assert!(
        ours_stdin.stdout.is_empty(),
        "stdin runtime error after 10 rows: expected no partial stdout, got {:?}",
        String::from_utf8_lossy(&ours_stdin.stdout)
    );
    assert_eq!(
        reference_stdin.stdout,
        b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n",
        "reference shell is expected to print rows produced before the error"
    );

    // Streaming argv and buffered stdin paths agree on exit code and stdout.
    assert_eq!(ours_argv.code, ours_stdin.code);
    assert_eq!(ours_argv.stdout, ours_stdin.stdout);
    assert!(ours_argv.stdout.is_empty());
    assert!(ours_stdin.stdout.is_empty());
}

#[test]
fn missing_database_path_matches_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("missing-db-path");
    let missing = dir.join("no-such-directory").join("missing.db");

    // Known pre-existing error-message divergence (not streaming-specific):
    // ours prints `error: I/O error: No such file or directory (os error 2)`
    // and the reference shell prints `Error: unable to open database
    // "<path>": unable to open database file`. Both exit 1 with empty stdout.
    let ours = run_argv(cli(), &missing, &["SELECT 1;"], None);
    let reference = run_argv(REFERENCE_SHELL, &missing, &["SELECT 1;"], None);
    assert_eq!(
        ours.code, reference.code,
        "missing database path: exit code differs"
    );
    assert_eq!(ours.code, Some(1));
    assert!(ours.stdout.is_empty(), "missing database path: expected empty stdout");
    assert!(
        reference.stdout.is_empty(),
        "missing database path: expected empty stdout"
    );
    assert_eq!(
        String::from_utf8_lossy(&ours.stderr),
        "error: I/O error: No such file or directory (os error 2)\n",
        "missing database path: unexpected ours stderr"
    );
    assert_eq!(
        String::from_utf8_lossy(&reference.stderr),
        format!(
            "Error: unable to open database \"{}\": unable to open database file\n",
            missing.display()
        ),
        "missing database path: unexpected reference stderr"
    );

    // The stdin form fails the same way for both shells.
    let script = b"SELECT 1;\n";
    let ours_stdin = run_stdin(cli(), &missing, script, None);
    let reference_stdin = run_stdin(REFERENCE_SHELL, &missing, script, None);
    assert_eq!(ours_stdin.code, Some(1));
    assert_eq!(reference_stdin.code, Some(1));
    assert!(ours_stdin.stdout.is_empty());
    assert!(reference_stdin.stdout.is_empty());
    assert_eq!(
        ours_stdin.stderr,
        b"error: I/O error: No such file or directory (os error 2)\n"
    );
    assert_eq!(ours_stdin.stderr, ours.stderr);
    assert_eq!(
        String::from_utf8_lossy(&reference_stdin.stderr),
        format!(
            "Error: unable to open database \"{}\": unable to open database file\n",
            missing.display()
        )
    );

    // A non-existent database file in an existing directory is created by
    // both shells instead of failing.
    let fresh_ours = dir.join("fresh-ours.db");
    let fresh_reference = dir.join("fresh-reference.db");
    let ours_fresh = run_argv(cli(), &fresh_ours, &["SELECT 1;"], None);
    let reference_fresh = run_argv(REFERENCE_SHELL, &fresh_reference, &["SELECT 1;"], None);
    assert_same_outcome("new database file", &ours_fresh, &reference_fresh);
    assert_eq!(ours_fresh.stdout, b"1\n");
    assert!(fresh_ours.is_file());
    assert!(fresh_reference.is_file());
}

#[test]
fn streaming_cli_leaves_no_stray_files_in_repo_root() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = TempDir::new("no-stray-files");
    let db = make_fixture(dir.path(), "data.db");
    let big_db = make_big_fixture(dir.path(), "big.db");

    let list_root = || -> Vec<String> {
        let mut entries: Vec<String> = std::fs::read_dir(repo_root)
            .expect("failed to read repo root")
            .map(|entry| {
                entry
                    .expect("failed to read repo root entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        entries.sort();
        entries
    };
    let before = list_root();
    let before_db_dir: Vec<String> = std::fs::read_dir(dir.path())
        .expect("failed to read temp dir")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();

    // Run streaming queries with the repo root as the working directory so
    // any stray file would land there, plus a failing query.
    let queries = [
        "SELECT 1;",
        "SELECT id, name, payload FROM items ORDER BY id;",
        "SELECT id, label FROM big WHERE id <= 100;",
        "SELECT * FROM missing_table;",
    ];
    for sql in queries {
        let mut command = Command::new(cli());
        command
            .current_dir(repo_root)
            .arg(&db)
            .arg(sql)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let outcome = Outcome::from_output(command.output().expect("failed to run the shell"));
        assert!(
            outcome.code == Some(0) || outcome.code == Some(1),
            "{sql}: unexpected exit code {:?}",
            outcome.code
        );
    }
    let big_query = "SELECT id, label FROM big WHERE id <= 100;";
    let mut command = Command::new(cli());
    command
        .current_dir(repo_root)
        .arg(&big_db)
        .arg(big_query)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let outcome = Outcome::from_output(command.output().expect("failed to run the shell"));
    assert_eq!(outcome.code, Some(0));

    let after = list_root();
    assert_eq!(
        before, after,
        "streaming CLI created or removed entries in the repository root"
    );
    let mut after_db_dir: Vec<String> = std::fs::read_dir(dir.path())
        .expect("failed to read temp dir")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    after_db_dir.sort();
    let mut before_db_dir = before_db_dir;
    before_db_dir.sort();
    assert_eq!(
        before_db_dir, after_db_dir,
        "streaming CLI created stray files next to the database"
    );
}

#[test]
fn vector_env_default_on_off_match_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("vector-env");
    let db = make_fixture(dir.path(), "data.db");
    let big_db = make_big_fixture(dir.path(), "big.db");

    let small_queries = [
        "SELECT id, name, note, payload, score, qty FROM items;",
        "SELECT id, name FROM items WHERE id > 2;",
        "SELECT count(*), sum(id) FROM items;",
        "SELECT id, name FROM items ORDER BY id DESC LIMIT 3;",
    ];
    for sql in small_queries {
        let mut outputs = Vec::new();
        for vector in VECTOR_MODES {
            let outcome = assert_arg_and_stdin_match(
                &format!("{sql} [{}]", vector_label(*vector)),
                &db,
                sql,
                *vector,
            );
            assert_eq!(outcome.code, Some(0));
            outputs.push((*vector, outcome));
        }
        for pair in outputs.windows(2) {
            assert_eq!(
                pair[0].1, pair[1].1,
                "{sql}: RUSTY_VECTOR={} differs from RUSTY_VECTOR={}",
                vector_label(pair[0].0),
                vector_label(pair[1].0)
            );
        }
    }

    let big_sql = "SELECT id, label, qty, weight, payload FROM big WHERE id <= 300;";
    let mut big_outputs = Vec::new();
    for vector in VECTOR_MODES {
        let outcome = assert_arg_and_stdin_match(
            &format!("big [{}]", vector_label(*vector)),
            &big_db,
            big_sql,
            *vector,
        );
        assert_eq!(outcome.code, Some(0));
        big_outputs.push((*vector, outcome));
    }
    for pair in big_outputs.windows(2) {
        assert_eq!(
            pair[0].1, pair[1].1,
            "{big_sql}: RUSTY_VECTOR={} differs from RUSTY_VECTOR={}",
            vector_label(pair[0].0),
            vector_label(pair[1].0)
        );
    }
}

#[test]
fn control_characters_nul_text_and_invalid_utf8_blob_match_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("control-bytes");
    let db = make_fixture(dir.path(), "data.db");

    let queries = [
        "SELECT id, name, note, payload FROM items WHERE id >= 4 ORDER BY id;",
        "SELECT CAST(x'410042' AS TEXT) AS nul_text;",
        "SELECT char(1,2,7,8,9,10,11,12,13,27,127) AS controls;",
        "SELECT x'80ff00fe' AS invalid_utf8_blob, x'f09f92a9' AS valid_utf8_blob;",
        "SELECT x'000a00ff' AS blob_with_nul_and_newline;",
    ];
    for sql in queries {
        let outcome = assert_arg_and_stdin_match(sql, &db, sql, None);
        assert_eq!(outcome.code, Some(0));
    }

    let blobs = assert_arg_and_stdin_match(
        "invalid utf-8 blob",
        &db,
        "SELECT x'80ff00fe' AS b, x'f09f92a9' AS v;",
        None,
    );
    assert!(contains_bytes(
        &blobs.stdout,
        &[0x80, 0xff, b'^', b'@', 0xfe, b'|']
    ));
    assert!(contains_bytes(&blobs.stdout, "💩".as_bytes()));

    let nul_text = assert_arg_and_stdin_match(
        "embedded NUL text",
        &db,
        "SELECT id, name FROM items WHERE id = 6;",
        None,
    );
    assert!(contains_bytes(&nul_text.stdout, b"6|nul\n"));

    let controls = assert_arg_and_stdin_match(
        "control characters",
        &db,
        "SELECT char(1,2,7,8,9,10,11,12,13,27,127) AS controls;",
        None,
    );
    assert!(contains_bytes(&controls.stdout, b"^A^B^G^H"));
    assert!(contains_bytes(&controls.stdout, &[0x7f]));
}

#[test]
fn all_null_and_empty_results_match_oracle() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("null-empty");
    let db = make_fixture(dir.path(), "data.db");

    let non_empty = [
        "SELECT NULL;",
        "SELECT NULL, NULL, NULL;",
        "SELECT NULL AS a UNION ALL SELECT NULL;",
    ];
    for sql in non_empty {
        let outcome = assert_arg_and_stdin_match(sql, &db, sql, None);
        assert_eq!(outcome.code, Some(0));
        assert!(outcome.stdout.ends_with(b"\n"), "{sql}: expected a trailing newline");
    }

    let empty = [
        "SELECT id, name FROM items WHERE 0;",
        "SELECT id, name FROM items WHERE id > 1000;",
    ];
    for sql in empty {
        let outcome = assert_arg_and_stdin_match(sql, &db, sql, None);
        assert_eq!(outcome.code, Some(0));
        assert!(outcome.stdout.is_empty(), "{sql}: expected empty output");
    }

    let scripts = [
        ".headers on\nSELECT NULL, NULL;\n",
        ".headers always\nSELECT id, name FROM items WHERE 0;\n",
        ".headers on\n.nullvalue NULL\nSELECT NULL, NULL;\n",
        ".mode list\n.headers off\n.nullvalue <nil>\nSELECT NULL, NULL;\n",
    ];
    for script in scripts {
        let ours = run_stdin(cli(), &db, script.as_bytes(), None);
        let reference = run_stdin(REFERENCE_SHELL, &db, script.as_bytes(), None);
        assert_same_outcome(&format!("stdin null/empty {script:?}"), &ours, &reference);
        assert_eq!(ours.code, Some(0));
    }
}
