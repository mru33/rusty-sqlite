//! Byte-for-byte CLI output parity against the pinned reference shell for
//! benchmark-style invocations: SQL arguments vs stdin, common output modes,
//! empty results, NULL/BLOB rendering, large output, and error reporting.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, resolved from the crate root so tests
/// that change the working directory still find it.
const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");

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

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-cli-output-parity-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `program` with `input` on stdin against `db`.
fn run_stdin(program: &str, db: &Path, input: &str) -> Outcome {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    Outcome::from_output(child.wait_with_output().expect("failed to wait"))
}

/// Runs `program db args...` with stdin closed.
fn run_argv(program: &str, db: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .arg(db)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to run the shell");
    Outcome::from_output(output)
}

/// Runs `program args...` in `cwd` with stdin closed.
fn run_in_dir(program: &str, cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to run the shell");
    Outcome::from_output(output)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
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

/// Asserts two invocations have identical exit code, stdout bytes and stderr
/// bytes.
fn assert_same_outcome(label: &str, ours: &Outcome, reference: &Outcome) {
    assert_eq!(
        ours.code, reference.code,
        "{label}: exit code differs (ours {:?}, reference {:?})",
        ours.code, reference.code
    );
    assert_eq!(
        ours.stderr,
        reference.stderr,
        "{label}: stderr differs (ours {:?}, reference {:?})",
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
            "{label}: stdout differs (ours {} bytes, reference {} bytes, first difference at {:?})",
            ours.stdout.len(),
            reference.stdout.len(),
            first_difference
        );
    }
}

/// Asserts a shell script matches the reference byte-for-byte via stdin.
fn assert_script_same(db: &Path, label: &str, script: &str) -> Outcome {
    let ours = run_stdin(cli(), db, script);
    let reference = run_stdin(REFERENCE_SHELL, db, script);
    assert_same_outcome(label, &ours, &reference);
    ours
}

/// Asserts a single SQL argument matches the reference byte-for-byte.
fn assert_arg_same(db: &Path, label: &str, sql: &str) -> Outcome {
    let ours = run_argv(cli(), db, &[sql]);
    let reference = run_argv(REFERENCE_SHELL, db, &[sql]);
    assert_same_outcome(label, &ours, &reference);
    ours
}

const FIXTURE_SQL: &str = "\
CREATE TABLE items(
  id INTEGER PRIMARY KEY,
  name TEXT,
  note TEXT,
  payload BLOB,
  score REAL
);
INSERT INTO items VALUES
  (1, 'alpha', 'plain', x'00ff41', 1.5),
  (2, 'beta', NULL, x'', 0.0),
  (3, 'gamma', 'it''s, \"quoted\"', x'deadbeef', -2.25),
  (4, '', 'line1
line2', NULL, NULL);
";

/// Creates a database with text, NULL, BLOB and REAL values.
fn make_fixture(dir: &Path, name: &str) -> PathBuf {
    let db = dir.join(name);
    let outcome = run_stdin(REFERENCE_SHELL, &db, FIXTURE_SQL);
    assert_success("fixture setup", &outcome);
    db
}

fn reference_available() -> bool {
    Path::new(REFERENCE_SHELL).exists()
}

#[test]
fn single_sql_argument_matches_stdin_and_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("argv-vs-stdin");
    let db = make_fixture(&dir, "data.db");

    let queries = [
        "SELECT id, name, note, payload, score FROM items ORDER BY id;",
        "SELECT count(*), sum(score), avg(score) FROM items;",
        "SELECT id, name FROM items WHERE id BETWEEN 2 AND 3 ORDER BY id;",
        "SELECT id, name FROM items WHERE id < 0;",
        "SELECT 1; SELECT 2;",
        "SELECT 'semi;colon' AS value;",
    ];
    for query in queries {
        let ours_arg = run_argv(cli(), &db, &[query]);
        let reference_arg = run_argv(REFERENCE_SHELL, &db, &[query]);
        assert_same_outcome(&format!("argument {query:?}"), &ours_arg, &reference_arg);

        let script = format!("{query}\n");
        let ours_stdin = run_stdin(cli(), &db, &script);
        let reference_stdin = run_stdin(REFERENCE_SHELL, &db, &script);
        assert_same_outcome(&format!("stdin {query:?}"), &ours_stdin, &reference_stdin);

        assert_eq!(
            ours_arg, ours_stdin,
            "our SQL argument and stdin outputs differ for {query:?}"
        );
        assert_eq!(
            reference_arg, reference_stdin,
            "reference SQL argument and stdin outputs differ for {query:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_mode_headers_and_null_rendering_match_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("list-headers-null");
    let db = make_fixture(&dir, "data.db");

    let plain = assert_script_same(
        &db,
        "list default",
        ".headers off\n.mode list\nSELECT id, note FROM items ORDER BY id;\n",
    );
    assert!(contains_bytes(&plain.stdout, b"2|\n3|i"));
    assert!(!contains_bytes(&plain.stdout, b"|NULL"));

    let headers = assert_script_same(
        &db,
        "list headers on",
        ".headers on\n.mode list\nSELECT id, note FROM items ORDER BY id;\n",
    );
    assert!(headers.stdout.starts_with(b"id|note\n"));

    let nullvalue = assert_script_same(
        &db,
        "list nullvalue",
        ".headers on\n.mode list\n.nullvalue NULL\nSELECT id, note, score FROM items ORDER BY id;\n",
    );
    assert!(contains_bytes(&nullvalue.stdout, b"2|NULL"));

    let separator = assert_script_same(
        &db,
        "list separator",
        ".headers on\n.separator , :\nSELECT id, name FROM items ORDER BY id;\n",
    );
    assert!(separator.stdout.starts_with(b"id,name:"));
    assert!(separator.stdout.contains(&b':'));
}

#[test]
fn column_mode_matches_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("column");
    let db = make_fixture(&dir, "data.db");

    let script = ".headers on\n.mode column\nSELECT id, name, note, payload, score FROM items ORDER BY id;\n";
    let outcome = assert_script_same(&db, "column with headers", script);
    let text = String::from_utf8_lossy(&outcome.stdout);
    assert!(text.contains("alpha"), "{text}");
    assert!(text.contains("gamma"), "{text}");
    assert!(text.contains("----"), "{text}");

    let no_headers = assert_script_same(
        &db,
        "column without headers",
        ".headers off\n.mode column\nSELECT id, name FROM items ORDER BY id;\n",
    );
    assert!(
        !String::from_utf8_lossy(&no_headers.stdout).starts_with("id"),
        "headers should be off"
    );

    let width = assert_script_same(
        &db,
        "column widths",
        ".headers on\n.mode column\n.width 4 8 10 8 6\nSELECT id, name, note, payload, score FROM items ORDER BY id;\n",
    );
    assert!(String::from_utf8_lossy(&width.stdout).contains("alpha"));
}

#[test]
fn csv_json_and_quote_modes_match_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("modes");
    let db = make_fixture(&dir, "data.db");
    let query = "SELECT id, name, note, payload, score FROM items ORDER BY id;";

    for mode in ["csv", "json", "quote"] {
        for headers in ["on", "off"] {
            let script = format!(".headers {headers}\n.mode {mode}\n{query}\n");
            let outcome =
                assert_script_same(&db, &format!("mode {mode} headers {headers}"), &script);
            assert!(!outcome.stdout.is_empty(), "mode {mode} produced no output");
            if headers == "on" {
                match mode {
                    "csv" => {
                        assert!(
                            outcome
                                .stdout
                                .starts_with(b"id,name,note,payload,score\r\n")
                        );
                        assert!(
                            contains_bytes(&outcome.stdout, b"\"it's, \"\"quoted\"\""),
                            "CSV quoting differs: {}",
                            String::from_utf8_lossy(&outcome.stdout)
                        );
                    }
                    "json" => {
                        assert!(outcome.stdout.starts_with(b"[{\"id\":1,"));
                        assert!(
                            contains_bytes(&outcome.stdout, b"\"note\":null"),
                            "JSON should render NULL as null"
                        );
                    }
                    "quote" => {
                        assert!(outcome.stdout.starts_with(b"'id','name'"));
                        assert!(
                            contains_bytes(&outcome.stdout, b"x'00ff41'"),
                            "quote mode should quote BLOBs"
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

#[test]
fn empty_results_match_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("empty");
    let db = make_fixture(&dir, "data.db");

    for mode in ["list", "column", "csv", "json", "quote"] {
        for headers in ["on", "off"] {
            let script = format!(
                ".headers {headers}\n.mode {mode}\nSELECT id, name, payload FROM items WHERE 0;\n"
            );
            let outcome = assert_script_same(
                &db,
                &format!("empty mode {mode} headers {headers}"),
                &script,
            );
            assert!(
                outcome.stdout.is_empty(),
                "empty result with headers {headers} in mode {mode} printed {:?}",
                String::from_utf8_lossy(&outcome.stdout)
            );
        }
        let always =
            format!(".headers always\n.mode {mode}\nSELECT id, name FROM items WHERE 0;\n");
        let outcome =
            assert_script_same(&db, &format!("empty mode {mode} headers always"), &always);
        if mode == "list" {
            assert_eq!(outcome.stdout, b"id|name\n");
        }
    }
}

#[test]
fn blob_rendering_matches_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("blob");
    let db = make_fixture(&dir, "data.db");

    let raw = assert_script_same(
        &db,
        "blob list raw bytes",
        ".headers off\n.mode list\nSELECT id, payload FROM items ORDER BY id;\n",
    );
    assert!(
        contains_bytes(&raw.stdout, &[b'^', b'@', 0xff, b'A']),
        "BLOB NUL escape and raw high bytes should be preserved"
    );
    assert!(
        contains_bytes(&raw.stdout, &[0xde, 0xad, 0xbe, 0xef]),
        "raw BLOB bytes should be preserved"
    );

    let metadata = assert_arg_same(
        &db,
        "blob metadata",
        "SELECT id, typeof(payload), length(payload), hex(payload) FROM items ORDER BY id;",
    );
    assert_eq!(
        metadata.stdout,
        b"1|blob|3|00FF41\n2|blob|0|\n3|blob|4|DEADBEEF\n4|null||\n"
    );

    let quoted = assert_script_same(
        &db,
        "blob quote mode",
        ".headers on\n.mode quote\nSELECT id, payload FROM items ORDER BY id;\n",
    );
    assert!(contains_bytes(&quoted.stdout, b"x'00ff41'"));
    assert!(contains_bytes(&quoted.stdout, b"x''"));
    assert!(contains_bytes(&quoted.stdout, b"NULL"));

    let json = assert_script_same(
        &db,
        "blob json mode",
        ".mode json\nSELECT id, payload FROM items ORDER BY id;\n",
    );
    assert!(contains_bytes(&json.stdout, b"\"payload\":null"));
    assert!(contains_bytes(&json.stdout, b"\"payload\":\"\""));

    let csv = assert_script_same(
        &db,
        "blob csv mode",
        ".headers on\n.mode csv\nSELECT id, payload FROM items ORDER BY id;\n",
    );
    assert!(contains_bytes(&csv.stdout, &[0x00, 0xff, 0x41]));
}

#[test]
fn large_output_matches_reference() {
    const ROWS: usize = 1200;
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("large");
    let db = dir.join("large.db");

    // The reference shell builds the 1200-row fixture quickly; both shells
    // then read the same database file.
    let setup = format!(
        "CREATE TABLE big(id INTEGER PRIMARY KEY, label TEXT, weight REAL, payload BLOB);\n\
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{ROWS})\n\
         INSERT INTO big(id, label, weight, payload)\n\
         SELECT i, 'row-' || printf('%04d', i), i * 0.5,\n\
                CASE WHEN i % 100 = 0 THEN NULL ELSE x'010203' END FROM n;\n"
    );
    let setup_out = run_stdin(REFERENCE_SHELL, &db, &setup);
    assert_success("large fixture setup", &setup_out);

    let query = "SELECT id, label, weight FROM big ORDER BY id;";
    let stdin_script = format!("{query}\n");

    let ours_stdin = run_stdin(cli(), &db, &stdin_script);
    let reference_stdin = run_stdin(REFERENCE_SHELL, &db, &stdin_script);
    assert_same_outcome("large list via stdin", &ours_stdin, &reference_stdin);
    assert_eq!(
        ours_stdin.stdout.split(|byte| *byte == b'\n').count() - 1,
        ROWS
    );
    assert!(ours_stdin.stdout.len() > 20_000);

    let ours_arg = run_argv(cli(), &db, &[query]);
    let reference_arg = run_argv(REFERENCE_SHELL, &db, &[query]);
    assert_same_outcome("large list via argument", &ours_arg, &reference_arg);
    assert_eq!(ours_arg, ours_stdin);

    let chunked_query = "SELECT printf('%0100d', id) FROM big ORDER BY id;";
    let chunked = assert_arg_same(&db, "chunked list", chunked_query);
    assert!(chunked.stdout.len() > 64 * 1024);

    let csv_script = format!(".headers on\n.mode csv\n{query}\n");
    let ours_csv = run_stdin(cli(), &db, &csv_script);
    let reference_csv = run_stdin(REFERENCE_SHELL, &db, &csv_script);
    assert_same_outcome("large csv", &ours_csv, &reference_csv);
    assert_eq!(
        ours_csv.stdout.split(|byte| *byte == b'\n').count() - 1,
        ROWS + 1
    );
    assert!(ours_csv.stdout.starts_with(b"id,label,weight\r\n"));
    assert!(contains_bytes(&ours_csv.stdout, b"row-1200"));

    let json_script = format!(".mode json\n{query}\n");
    let ours_json = run_stdin(cli(), &db, &json_script);
    let reference_json = run_stdin(REFERENCE_SHELL, &db, &json_script);
    assert_same_outcome("large json", &ours_json, &reference_json);
    assert!(ours_json.stdout.starts_with(b"[{\"id\":1,"));
    assert!(contains_bytes(&ours_json.stdout, b"\"id\":1200"));
    assert!(ours_json.stdout.len() > 50_000);

    let column_script = format!(".headers on\n.mode column\n{query}\n");
    let ours_column = run_stdin(cli(), &db, &column_script);
    let reference_column = run_stdin(REFERENCE_SHELL, &db, &column_script);
    assert_same_outcome("large column", &ours_column, &reference_column);
    assert!(contains_bytes(&ours_column.stdout, b"label"));
    assert!(contains_bytes(&ours_column.stdout, b"row-1200"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nul_terminated_text_matches_reference_across_modes() {
    if !reference_available() {
        return;
    }

    let mut setup = String::from("CREATE TABLE t(v TEXT);\n");
    for len in [0, 1, 7, 8, 15, 16, 31, 32, 63, 64, 255] {
        let text = "a".repeat(len);
        setup.push_str(&format!(
            "INSERT INTO t VALUES('{text}'),('{text}'||char(0)||'hidden');\n"
        ));
    }
    setup.push_str("INSERT INTO t VALUES('é🙂'||char(0)||'hidden'),(NULL);\n");
    for mode in [
        ".mode list --escape off",
        ".mode csv",
        ".mode json",
        ".mode quote",
        ".mode html",
        ".mode tcl",
    ] {
        let script = format!("{setup}{mode}\nSELECT v FROM t;\n");
        let ours = run_stdin(cli(), Path::new(":memory:"), &script);
        let reference = run_stdin(REFERENCE_SHELL, Path::new(":memory:"), &script);
        assert_success(mode, &reference);
        assert_same_outcome(mode, &ours, &reference);
    }
}

#[test]
fn nul_search_rendering_ignores_closed_pipe() {
    let mut child = Command::new(cli())
        .args([
            ":memory:",
            ".mode list --escape off",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<5000) \
             SELECT 'a long text value that fills the output pipe quickly' FROM n;",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start CLI");
    let mut stdout = child.stdout.take().unwrap();
    let mut prefix = [0; 8];
    stdout.read_exact(&mut prefix).unwrap();
    drop(stdout);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn error_exit_codes_and_messages_match_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("errors");
    let base = make_fixture(&dir, "base.db");

    error_stdin_cases(&dir, &base);
    error_argv_cases(&dir, &base);

    let _ = std::fs::remove_dir_all(&dir);
}

fn error_stdin_cases(dir: &Path, base: &Path) {
    let stdin_cases: &[(&str, &str, Option<i32>)] = &[
        ("missing table", "SELECT * FROM missing_table;\n", Some(1)),
        ("syntax error", "SELECT FROM;\n", Some(1)),
        (
            "unique constraint",
            "CREATE TABLE u(a UNIQUE);\nINSERT INTO u VALUES(1);\nINSERT INTO u VALUES(1);\n",
            Some(1),
        ),
        (
            "not null constraint",
            "CREATE TABLE n(a NOT NULL);\nINSERT INTO n VALUES(NULL);\n",
            Some(1),
        ),
        (
            "foreign key constraint",
            "PRAGMA foreign_keys=ON;\nCREATE TABLE par(id PRIMARY KEY);\n\
             CREATE TABLE ch(x REFERENCES par(id));\nINSERT INTO ch VALUES(5);\n",
            Some(1),
        ),
        ("no such function", "SELECT nosuchfunc(1);\n", Some(1)),
        (
            "ambiguous column",
            "CREATE TABLE e(a);\nSELECT a FROM e, e;\n",
            Some(1),
        ),
        (
            "partial output before error",
            "SELECT 1;\nSELECT * FROM missing_table;\nSELECT 2;\n",
            Some(1),
        ),
        ("unknown mode", ".mode bogus\n", Some(1)),
        (
            "bad mode option",
            ".mode column --bogus\nSELECT 1;\n",
            Some(1),
        ),
        ("bad separator usage", ".separator\n", Some(1)),
        (
            "missing read file",
            ".read /tmp/rusty-no-such-file-cli-output-parity.sql\n",
            Some(1),
        ),
        (
            "bad headers warning",
            ".headers maybe\nSELECT 1;\n",
            Some(0),
        ),
    ];

    for (index, (label, script, expected_code)) in stdin_cases.iter().enumerate() {
        let ours_db = dir.join(format!("ours-stdin-{index}.db"));
        let reference_db = dir.join(format!("reference-stdin-{index}.db"));
        std::fs::copy(std::path::Path::new(&base), &ours_db).unwrap();
        std::fs::copy(std::path::Path::new(&base), &reference_db).unwrap();

        let ours = run_stdin(cli(), &ours_db, script);
        let reference = run_stdin(REFERENCE_SHELL, &reference_db, script);
        assert_same_outcome(&format!("stdin error case {label}"), &ours, &reference);
        assert_eq!(
            ours.code,
            *expected_code,
            "{label}: expected exit code {expected_code:?}, stderr: {}",
            String::from_utf8_lossy(&ours.stderr)
        );
        assert!(
            !ours.stderr.is_empty(),
            "{label}: expected a diagnostic on stderr"
        );
    }
}

fn error_argv_cases(dir: &Path, base: &Path) {
    let argv_cases: &[(&str, &str, Option<i32>)] = &[
        ("missing table", "SELECT * FROM missing_table;", Some(1)),
        ("syntax error", "SELECT FROM;", Some(1)),
        (
            "unique constraint",
            "CREATE TABLE u(a UNIQUE); INSERT INTO u VALUES(1); INSERT INTO u VALUES(1);",
            Some(1),
        ),
        (
            "partial output before error",
            "SELECT 1; SELECT * FROM missing_table;",
            Some(1),
        ),
        ("unknown mode", ".mode bogus", Some(1)),
    ];

    for (index, (label, sql, expected_code)) in argv_cases.iter().enumerate() {
        let ours_db = dir.join(format!("ours-argv-{index}.db"));
        let reference_db = dir.join(format!("reference-argv-{index}.db"));
        std::fs::copy(std::path::Path::new(&base), &ours_db).unwrap();
        std::fs::copy(std::path::Path::new(&base), &reference_db).unwrap();

        let ours = run_argv(cli(), &ours_db, &[sql]);
        let reference = run_argv(REFERENCE_SHELL, &reference_db, &[sql]);
        assert_same_outcome(&format!("argument error case {label}"), &ours, &reference);
        assert_eq!(ours.code, *expected_code, "{label}");
        assert!(
            !ours.stderr.is_empty(),
            "{label}: expected a diagnostic on stderr"
        );
    }
}

#[test]
fn startup_dash_dash_memory_and_help_match_expected_behavior() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("startup");
    let ours_dir = dir.join("ours");
    let reference_dir = dir.join("reference");
    std::fs::create_dir_all(&ours_dir).unwrap();
    std::fs::create_dir_all(&reference_dir).unwrap();

    // A database named like an option works after "--" in both shells.
    let dash_args = [
        "--",
        "--help",
        "CREATE TABLE d(x); INSERT INTO d VALUES(7); SELECT x FROM d;",
    ];
    let ours = run_in_dir(cli(), &ours_dir, &dash_args);
    let reference = run_in_dir(REFERENCE_SHELL, &reference_dir, &dash_args);
    assert_same_outcome("dash-dash database name", &ours, &reference);
    assert_eq!(ours.stdout, b"7\n");
    assert!(ours_dir.join("--help").is_file());
    assert!(reference_dir.join("--help").is_file());

    // An in-memory database leaves no file behind and produces the same output.
    let memory_dir = dir.join("memory");
    std::fs::create_dir_all(&memory_dir).unwrap();
    let memory_sql =
        "CREATE TABLE m(x); INSERT INTO m VALUES (6), (5); SELECT x FROM m ORDER BY x;";
    let ours_memory = run_in_dir(cli(), &memory_dir, &[":memory:", memory_sql]);
    let reference_memory = run_in_dir(REFERENCE_SHELL, &memory_dir, &[":memory:", memory_sql]);
    assert_same_outcome(":memory: argument", &ours_memory, &reference_memory);
    assert_eq!(ours_memory.stdout, b"5\n6\n");
    assert!(std::fs::read_dir(&memory_dir).unwrap().next().is_none());

    // The shells use different help spellings (ours: -h/--help; reference:
    // -help/--help), so check the common behavior: exit 0, usage on stdout,
    // nothing on stderr, and no database file created.
    let help_dir = dir.join("help");
    std::fs::create_dir_all(&help_dir).unwrap();
    for (program, flag) in [
        (cli(), "-h"),
        (cli(), "--help"),
        (REFERENCE_SHELL, "-help"),
        (REFERENCE_SHELL, "--help"),
    ] {
        let outcome = run_in_dir(program, &help_dir, &[flag]);
        assert_eq!(
            outcome.code,
            Some(0),
            "{program} {flag}: stderr: {}",
            String::from_utf8_lossy(&outcome.stderr)
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&outcome.stdout),
            String::from_utf8_lossy(&outcome.stderr)
        );
        assert!(
            combined.to_ascii_lowercase().contains("usage"),
            "{program} {flag}: usage text missing"
        );
        assert!(
            std::fs::read_dir(&help_dir).unwrap().next().is_none(),
            "{program} {flag} must not create a database file"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
