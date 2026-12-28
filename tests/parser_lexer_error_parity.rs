//! Differential CLI parity for parser and lexer error reporting.
//!
//! Locks in the behavior matched by commits e66eae7 ("Match SQLite numeric,
//! parameter and parser error behavior") and 957d0ce ("Render vertical tabs as
//! spaces in CLI error context") against the reference SQLite 3.55.0 shell.
//!
//! Every case compares exact stdout bytes, stderr bytes and exit status.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const TMP_ROOT: &str = "/tmp/opencode";

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

fn oracle_available() -> bool {
    Path::new(REFERENCE_SHELL).exists()
}

/// A scratch directory under /tmp/opencode that is removed on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = Path::new(TMP_ROOT).join(format!(
            "rusty-sqlite-parser-lexer-parity-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create temp dir");
        Self { path }
    }

    fn db(&self, engine: &str, index: usize) -> PathBuf {
        self.path.join(format!("{engine}_{index}.db"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_argv(program: &str, db: &Path, sql: &str) -> Output {
    Command::new(program)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run shell")
}

fn run_stdin(program: &str, db: &Path, input: &[u8]) -> Output {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input)
        .expect("failed to write stdin");
    child.wait_with_output().expect("failed to wait for shell")
}

fn assert_output_eq(label: &str, sql: &str, ours: &Output, reference: &Output) {
    assert_eq!(
        ours.status.code(),
        reference.status.code(),
        "{label}: exit status differs for {sql:?}\n\
         oracle: {:?}\n\
         ours:   {:?}",
        reference.status.code(),
        ours.status.code()
    );
    assert_eq!(
        ours.stdout, reference.stdout,
        "{label}: stdout differs for {sql:?}\n\
         oracle: {:?}\n\
         ours:   {:?}",
        String::from_utf8_lossy(&reference.stdout),
        String::from_utf8_lossy(&ours.stdout)
    );
    assert_eq!(
        ours.stderr, reference.stderr,
        "{label}: stderr differs for {sql:?}\n\
         oracle: {:?}\n\
         ours:   {:?}",
        String::from_utf8_lossy(&reference.stderr),
        String::from_utf8_lossy(&ours.stderr)
    );
}

fn assert_argv_cases(dir: &TempDir, cases: &[&str]) {
    for (index, sql) in cases.iter().enumerate() {
        let ours = run_argv(cli(), &dir.db("ours", index), sql);
        let reference = run_argv(REFERENCE_SHELL, &dir.db("reference", index), sql);
        assert_output_eq("argv", sql, &ours, &reference);
    }
}

#[test]
fn malformed_numbers_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let dir = TempDir::new("numbers");
    assert_argv_cases(
        &dir,
        &[
            "SELECT 1e+;",
            "SELECT 1e-;",
            "SELECT 1__2;",
            "SELECT 1_;",
            "SELECT 123abc;",
            "SELECT 0x1g;",
            "SELECT 1.2.3;",
            "SELECT 1.2e3.4;",
        ],
    );
}

#[test]
fn vertical_tab_in_error_context_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let dir = TempDir::new("vertical-tab");

    // stdin: the echoed context line folds the vertical tab to a space while
    // the error message keeps the raw 0x0b byte and the caret column.
    let input = b"SELECT\x0b1;\n";
    let expected_stdin_stderr =
        b"Parse error near line 1: unrecognized token: \"\x0b\"\n  SELECT 1;\n        ^--- error here\n";
    let ours_stdin = run_stdin(cli(), Path::new(":memory:"), input);
    let reference_stdin = run_stdin(REFERENCE_SHELL, Path::new(":memory:"), input);
    assert_output_eq("stdin vertical tab", "SELECT\\u{b}1;", &ours_stdin, &reference_stdin);
    assert_eq!(
        ours_stdin.status.code(),
        Some(1),
        "ours stdin vertical tab exit code"
    );
    assert!(ours_stdin.stdout.is_empty(), "ours stdin vertical tab stdout");
    assert_eq!(
        ours_stdin.stderr, expected_stdin_stderr,
        "ours stdin vertical tab stderr bytes"
    );

    // argv: same folding, in the command-line argument error context.
    let sql = "SELECT\u{000b}1;";
    let expected_argv_stderr = b"Parse error in 2nd command line argument: unrecognized token: \"\x0b\"\n  SELECT 1;\n        ^--- error here\n";
    let ours_argv = run_argv(cli(), &dir.db("ours", 0), sql);
    let reference_argv = run_argv(REFERENCE_SHELL, &dir.db("reference", 0), sql);
    assert_output_eq("argv vertical tab", sql, &ours_argv, &reference_argv);
    assert_eq!(
        ours_argv.status.code(),
        Some(1),
        "ours argv vertical tab exit code"
    );
    assert!(ours_argv.stdout.is_empty(), "ours argv vertical tab stdout");
    assert_eq!(
        ours_argv.stderr, expected_argv_stderr,
        "ours argv vertical tab stderr bytes"
    );
}

#[test]
fn illegal_punctuation_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let dir = TempDir::new("punctuation");
    assert_argv_cases(&dir, &["CREATE TABLE t([c]]d] INT);"]);
}

#[test]
fn parameter_suffixes_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let dir = TempDir::new("parameters");
    assert_argv_cases(
        &dir,
        &[
            "SELECT $a::;",
            "SELECT $a(b;",
            "SELECT $a(c(d));",
            "SELECT ?999999999999999999999;",
        ],
    );
}

#[test]
fn parser_errors_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let dir = TempDir::new("parser-errors");
    assert_argv_cases(
        &dir,
        &[
            "SELECT 1 IN;",
            "SELECT 1 COLLATE;",
            "CREATE TABLE;",
            "SELECT 1 FROM;",
            "WITH a AS (SELECT 1 SELECT * FROM a;",
            "SELECT 1 UNION SELECT 2 ORDER BY 1 DESC UNION SELECT 3;",
        ],
    );
}

#[test]
fn valid_compound_values_union_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {REFERENCE_SHELL}");
        return;
    }
    let dir = TempDir::new("valid-compound");
    let sql = "VALUES (1,2),(3,4) UNION VALUES (5,6);";
    let ours = run_argv(cli(), &dir.db("ours", 0), sql);
    let reference = run_argv(REFERENCE_SHELL, &dir.db("reference", 0), sql);
    assert_output_eq("argv", sql, &ours, &reference);
    assert_eq!(ours.status.code(), Some(0), "valid compound exit code");
    assert_eq!(ours.stdout, b"1|2\n3|4\n5|6\n", "valid compound stdout");
    assert!(ours.stderr.is_empty(), "valid compound stderr");
}
