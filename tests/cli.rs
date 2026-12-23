//! CLI integration tests: statements and dot-commands from standard input.

use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

/// Runs the CLI with `input` on stdin, returning raw stdout bytes.
fn run_cli_bytes(db: &Path, input: &str) -> (bool, Vec<u8>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the CLI");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child
        .wait_with_output()
        .expect("failed to wait for the CLI");
    (
        output.status.success(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, input: &str) -> (bool, String, String) {
    let (success, stdout, stderr) = run_cli_bytes(db, input);
    (
        success,
        String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
    )
}

/// Runs the reference shell with `input` on stdin.
fn run_ref_bytes(db: &Path, input: &str) -> (bool, Vec<u8>, String) {
    let mut child = Command::new("no rust/sqlite3")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child
        .wait_with_output()
        .expect("failed to wait for the reference sqlite3");
    (
        output.status.success(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_ref(db: &Path, input: &str) -> (bool, String, String) {
    let (success, stdout, stderr) = run_ref_bytes(db, input);
    (
        success,
        String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
    )
}

/// Normalizes a dump for comparison with the reference shell: we always emit
/// `IF NOT EXISTS` for table schemas (a deliberate deviation from 3.55),
/// except for the hardcoded `sqlite_sequence` line which the shell also emits.
fn normalize_dump(dump: &str) -> String {
    let mut out: String = dump
        .lines()
        .map(|line| {
            if line.starts_with("CREATE TABLE IF NOT EXISTS sqlite_sequence") {
                line.to_owned()
            } else {
                line.replace("CREATE TABLE IF NOT EXISTS", "CREATE TABLE")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    out.push('\n');
    out
}

/// Runs the CLI with command-line arguments instead of stdin.
fn run_cli_args(db: &Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(db)
        .args(args)
        .output()
        .expect("failed to run the CLI");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cli_runs_multiple_statements_from_an_argument() {
    let dir = temp_dir("batch");
    let db = dir.join("batch.db");
    let _ = std::fs::remove_file(&db);

    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .arg("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2); SELECT a FROM t ORDER BY a;")
        .output()
        .expect("failed to run the CLI");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1\n2");

    // The schema text is the statement's own slice, not the whole batch.
    let schema = Command::new("no rust/sqlite3")
        .arg(&db)
        .arg("SELECT sql FROM sqlite_schema WHERE name = 't';")
        .output()
        .expect("failed to run the reference sqlite3");
    assert_eq!(
        String::from_utf8_lossy(&schema.stdout).trim(),
        "CREATE TABLE t(a)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_keeps_earlier_statements_when_a_later_one_fails() {
    let dir = temp_dir("partial");
    let db = dir.join("partial.db");
    let _ = std::fs::remove_file(&db);

    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .arg("CREATE TABLE t(a); INSERT INTO t VALUES (1); SELECT FROM;")
        .output()
        .expect("failed to run the CLI");
    assert!(!output.status.success(), "the bad statement must fail");

    // The statements before the failure still ran, like sqlite3_exec.
    let check = Command::new("no rust/sqlite3")
        .arg(&db)
        .arg("SELECT * FROM t;")
        .output()
        .expect("failed to run the reference sqlite3");
    assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "1");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_handles_multiple_statements_and_semicolons_in_strings() {
    let dir = temp_dir("split");
    let db = dir.join("split.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        "CREATE TABLE t(x TEXT);\n\
         INSERT INTO t VALUES ('a;\n\
         b');\n\
         CREATE TABLE y(a); INSERT INTO y VALUES (1); SELECT a FROM y;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "1");

    let check = Command::new("no rust/sqlite3")
        .arg(&db)
        .arg("SELECT quote(x) FROM t;")
        .output()
        .expect("failed to run the reference sqlite3");
    assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "'a;\nb'");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_runs_statements_from_stdin() {
    let dir = temp_dir("stdin");
    let db = dir.join("cli.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        "CREATE TABLE t(x);\nINSERT INTO t VALUES (2), (1);\nSELECT * FROM t ORDER BY x;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "1\n2");

    // The database we created is a real SQLite file.
    let check = Command::new("no rust/sqlite3")
        .arg(&db)
        .arg("PRAGMA integrity_check; SELECT count(*) FROM t;")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(check.status.success());
    assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "ok\n2");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_supports_dot_commands() {
    let dir = temp_dir("dots");
    let db = dir.join("dots.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);\n\
         .tables\n\
         .schema people\n\
         .headers on\n\
         SELECT id, name FROM people;\n\
         .quit\n\
         INSERT INTO people(name) VALUES ('ignored');\n",
    );
    assert!(success, "stderr: {stderr}");
    assert!(stdout.contains("people"), "stdout: {stdout}");
    assert!(stdout.contains("CREATE TABLE people"), "stdout: {stdout}");
    assert!(stdout.contains("id|name"), "stdout: {stdout}");

    let count = Command::new("no rust/sqlite3")
        .arg(&db)
        .arg("SELECT count(*) FROM people;")
        .output()
        .expect("failed to run the reference sqlite3");
    // .quit stopped before the INSERT.
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "0");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mode_csv_quotes_fields() {
    let dir = temp_dir("csv");
    let db = dir.join("csv.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a, b);\n\
         INSERT INTO t VALUES (1, 'x,y'), (2, 'q\"q');\n\
         .headers on\n\
         .mode csv\n\
         SELECT a, b FROM t ORDER BY a;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout, "a,b\r\n1,\"x,y\"\r\n2,\"q\"\"q\"\r\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mode_csv_matches_reference_quoting() {
    let dir = temp_dir("csv-ref");
    let db = dir.join("csv.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a,b);\n\
         INSERT INTO t VALUES ('has space','plain'),('it''s','dq\"x'),\
         ('\u{1}c','high\u{e9}'),(NULL,x'00ff4122');\n",
    );
    assert!(success, "stderr: {stderr}");

    let input = ".mode csv\nSELECT a, b FROM t ORDER BY rowid;\n";
    let (ours_ok, ours, ours_err) = run_cli_bytes(&db, input);
    let (ref_ok, reference, ref_err) = run_ref_bytes(&db, input);
    assert!(ours_ok, "stderr: {ours_err}");
    assert!(ref_ok, "stderr: {ref_err}");
    assert_eq!(ours, reference);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mode_list_escapes_controls_and_keeps_blob_bytes() {
    let dir = temp_dir("list-ref");
    let db = dir.join("list.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a,b);\n\
         INSERT INTO t VALUES ('\u{1}\u{2}\t\n\u{7f}A', x'00ff4127');\n",
    );
    assert!(success, "stderr: {stderr}");

    for mode in ["list", "tabs"] {
        let input = format!(".mode {mode}\nSELECT a, b FROM t;\n");
        let (ours_ok, ours, ours_err) = run_cli_bytes(&db, &input);
        let (ref_ok, reference, ref_err) = run_ref_bytes(&db, &input);
        assert!(ours_ok, "stderr: {ours_err}");
        assert!(ref_ok, "stderr: {ref_err}");
        assert_eq!(ours, reference, "mode {mode}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_text_output_stops_at_nul() {
    let dir = temp_dir("nul-ref");
    let db = dir.join("nul.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a,b);\n\
         INSERT INTO t VALUES ('a'||char(0)||'b', x'610062');\n",
    );
    assert!(success, "stderr: {stderr}");

    for mode in ["list", "tabs", "csv", "quote", "line", "box"] {
        let input = format!(".mode {mode}\nSELECT a, b FROM t;\n");
        let (ours_ok, ours, ours_err) = run_cli_bytes(&db, &input);
        let (ref_ok, reference, ref_err) = run_ref_bytes(&db, &input);
        assert!(ours_ok, "mode {mode} stderr: {ours_err}");
        assert!(ref_ok, "mode {mode} stderr: {ref_err}");
        assert_eq!(ours, reference, "mode {mode}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mode_quote_uses_unistr_for_controls() {
    let dir = temp_dir("quote-ref");
    let db = dir.join("quote.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a);\n\
         INSERT INTO t VALUES ('\u{1}A\tB''C\\D');\n\
         INSERT INTO t VALUES ('no ctrl '' here');\n",
    );
    assert!(success, "stderr: {stderr}");

    let input = ".headers on\n.mode quote\nSELECT a FROM t;\n";
    let (ours_ok, ours, ours_err) = run_cli_bytes(&db, input);
    let (ref_ok, reference, ref_err) = run_ref_bytes(&db, input);
    assert!(ours_ok, "stderr: {ours_err}");
    assert!(ref_ok, "stderr: {ref_err}");
    assert_eq!(
        String::from_utf8_lossy(&ours),
        String::from_utf8_lossy(&reference)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mode_column_aligns_and_pads() {
    let dir = temp_dir("col");
    let db = dir.join("column.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a, b);\n\
         INSERT INTO t VALUES (1, 'x'), (22, 'y');\n\
         .headers on\n\
         .mode column\n\
         SELECT a, b FROM t ORDER BY a;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout, "a   b\n--  -\n 1  x\n22  y\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mode_column_handles_wide_combining_multiline_and_tabs() {
    let dir = temp_dir("col-ref");
    let db = dir.join("column.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a,b);\n\
         INSERT INTO t VALUES (1,'line1');\n\
         INSERT INTO t VALUES (2,'x\nyy');\n\
         INSERT INTO t VALUES (3,'\u{4e2d}\u{6587}');\n\
         INSERT INTO t VALUES (4,'e\u{301}');\n\
         INSERT INTO t VALUES (5,'\ttab');\n",
    );
    assert!(success, "stderr: {stderr}");

    let input = ".headers on\n.mode column\nSELECT a, b FROM t ORDER BY a;\n";
    let (ours_ok, ours, ours_err) = run_cli_bytes(&db, input);
    let (ref_ok, reference, ref_err) = run_ref_bytes(&db, input);
    assert!(ours_ok, "stderr: {ours_err}");
    assert!(ref_ok, "stderr: {ref_err}");
    assert_eq!(
        String::from_utf8_lossy(&ours),
        String::from_utf8_lossy(&reference)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_read_executes_file_in_session() {
    let dir = temp_dir("read");
    let db = dir.join("read.db");
    let _ = std::fs::remove_file(&db);
    let script = dir.join("script.sql");
    std::fs::write(
        &script,
        "CREATE TABLE r(a);\n\
         INSERT INTO r VALUES (7), (8);\n\
         .headers on\n\
         .mode csv\n\
         SELECT * FROM r ORDER BY a;\n",
    )
    .unwrap();

    let input = format!(".read {}\nSELECT a FROM r WHERE a = 7;\n", script.display());
    let (success, stdout, stderr) = run_cli(&db, &input);
    assert!(success, "stderr: {stderr}");
    // The file's `.headers` and `.mode` settings persist for later statements.
    assert_eq!(stdout, "a\r\n7\r\n8\r\na\r\n7\r\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_read_accepts_quoted_filename_with_spaces() {
    let dir = temp_dir("read-quoted");
    let db = dir.join("read.db");
    let _ = std::fs::remove_file(&db);
    let script = dir.join("script with space.sql");
    std::fs::write(&script, "CREATE TABLE q(a);\nINSERT INTO q VALUES (42);\n").unwrap();

    let input = format!(".read \"{}\"\nSELECT a FROM q;\n", script.display());
    let (success, stdout, stderr) = run_cli(&db, &input);
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "42");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dump_renders_schema_and_data() {
    let dir = temp_dir("dump");
    let db = dir.join("dump.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);\n\
         INSERT INTO people VALUES (1, 'ann'), (2, 'bob');\n\
         CREATE INDEX idx_people_name ON people(name);\n",
    );
    assert!(success, "stderr: {stderr}");

    let (success, stdout, stderr) = run_cli(&db, ".dump\n");
    assert!(success, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "PRAGMA foreign_keys=OFF;\n\
         BEGIN TRANSACTION;\n\
         CREATE TABLE IF NOT EXISTS people(id INTEGER PRIMARY KEY, name TEXT);\n\
         INSERT INTO people VALUES(1,'ann');\n\
         INSERT INTO people VALUES(2,'bob');\n\
         CREATE INDEX idx_people_name ON people(name);\n\
         COMMIT;\n"
    );

    // A table argument limits the dump to that table's schema and rows.
    let (success, stdout, stderr) = run_cli(&db, ".dump people\n");
    assert!(success, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "PRAGMA foreign_keys=OFF;\n\
         BEGIN TRANSACTION;\n\
         CREATE TABLE IF NOT EXISTS people(id INTEGER PRIMARY KEY, name TEXT);\n\
         INSERT INTO people VALUES(1,'ann');\n\
         INSERT INTO people VALUES(2,'bob');\n\
         COMMIT;\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dump_treats_argument_as_like_pattern() {
    let dir = temp_dir("dump-like");
    let db = dir.join("dump.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE people(a);\nINSERT INTO people VALUES (1);\n\
         CREATE TABLE pets(a);\nINSERT INTO pets VALUES (2);\n",
    );
    assert!(success, "stderr: {stderr}");

    let (success, stdout, stderr) = run_cli(&db, ".dump peo%\n");
    assert!(success, "stderr: {stderr}");
    assert!(
        stdout.contains("CREATE TABLE IF NOT EXISTS people"),
        "{stdout}"
    );
    assert!(stdout.contains("INSERT INTO people VALUES(1);"), "{stdout}");
    assert!(!stdout.contains("pets"), "{stdout}");

    let (success, stdout, stderr) = run_cli(&db, ".dump p_ts\n");
    assert!(success, "stderr: {stderr}");
    assert!(stdout.contains("INSERT INTO pets VALUES(2);"), "{stdout}");
    assert!(!stdout.contains("people"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dump_includes_view_schema_for_single_object() {
    let dir = temp_dir("dump-view");
    let db = dir.join("dump.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a);\nCREATE VIEW v AS SELECT a FROM t;\n",
    );
    assert!(success, "stderr: {stderr}");

    let (success, stdout, stderr) = run_cli(&db, ".dump v\n");
    assert!(success, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "PRAGMA foreign_keys=OFF;\n\
         BEGIN TRANSACTION;\n\
         CREATE VIEW v AS SELECT a FROM t;\n\
         COMMIT;\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dump_emits_sqlite_sequence_only_when_nonempty() {
    let dir = temp_dir("dump-seq");
    let db = dir.join("dump.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE e(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\n",
    );
    assert!(success, "stderr: {stderr}");
    let (success, stdout, stderr) = run_cli(&db, ".dump\n");
    assert!(success, "stderr: {stderr}");
    assert!(!stdout.contains("sqlite_sequence"), "{stdout}");

    let (success, _, stderr) = run_cli(&db, "INSERT INTO e(x) VALUES ('a');\n");
    assert!(success, "stderr: {stderr}");
    let (success, stdout, stderr) = run_cli(&db, ".dump\n");
    assert!(success, "stderr: {stderr}");
    assert!(
        stdout.contains("CREATE TABLE IF NOT EXISTS sqlite_sequence"),
        "{stdout}"
    );
    assert!(
        stdout.contains("INSERT INTO sqlite_sequence VALUES('e',1);"),
        "{stdout}"
    );
    // writable_schema is turned off just before COMMIT.
    assert!(
        stdout.contains("PRAGMA writable_schema=OFF;\nCOMMIT;\n"),
        "{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dump_matches_reference_for_autoincrement_view_and_index() {
    let dir = temp_dir("dump-ref");
    let db = dir.join("dump.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\n\
         INSERT INTO t(x) VALUES ('a'), ('b');\n\
         CREATE TABLE u(a);\n\
         INSERT INTO u VALUES (1);\n\
         CREATE VIEW v AS SELECT x FROM t;\n\
         CREATE INDEX idx_u ON u(a);\n",
    );
    assert!(success, "stderr: {stderr}");

    let (ours_ok, ours, ours_err) = run_cli(&db, ".dump\n");
    assert!(ours_ok, "stderr: {ours_err}");
    let (ref_ok, reference, ref_err) = run_ref(&db, ".dump\n");
    assert!(ref_ok, "stderr: {ref_err}");
    assert_eq!(normalize_dump(&ours), reference);

    // A single-object argument is a LIKE pattern for views and indexes too.
    for arg in ["v", "idx_u", "t"] {
        let (ours_ok, ours, ours_err) = run_cli(&db, &format!(".dump {arg}\n"));
        assert!(ours_ok, "stderr: {ours_err}");
        let (ref_ok, reference, ref_err) = run_ref(&db, &format!(".dump {arg}\n"));
        assert!(ref_ok, "stderr: {ref_err}");
        assert_eq!(normalize_dump(&ours), reference, ".dump {arg}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dump_matches_reference_after_analyze() {
    let dir = temp_dir("dump-analyze");
    let db = dir.join("dump.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a);\n\
         INSERT INTO t VALUES (1), (2), (3);\n\
         CREATE INDEX idx ON t(a);\n",
    );
    assert!(success, "stderr: {stderr}");

    // ANALYZE is not implemented by this engine yet, so let the reference
    // shell create sqlite_stat1 and then compare how both dump it.
    let (ref_ok, _, ref_err) = run_ref(&db, "ANALYZE;\n");
    assert!(ref_ok, "stderr: {ref_err}");

    let (ours_ok, ours, ours_err) = run_cli(&db, ".dump\n");
    assert!(ours_ok, "stderr: {ours_err}");
    let (ref_ok, reference, ref_err) = run_ref(&db, ".dump\n");
    assert!(ref_ok, "stderr: {ref_err}");
    assert_eq!(normalize_dump(&ours), reference);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dot_commands_accept_unique_prefixes() {
    let dir = temp_dir("prefix");
    let db = dir.join("prefix.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        "CREATE TABLE alpha(x);\n\
         .tab\n\
         .head on\n\
         SELECT 1 AS one;\n\
         .mode\n",
    );
    assert!(success, "stderr: {stderr}");
    assert!(stdout.contains("alpha"), "stdout: {stdout}");
    assert!(stdout.contains("one\n1"), "stdout: {stdout}");
    assert!(
        stdout.contains(".mode list --titles on"),
        "stdout: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_dot_commands_run_as_arguments_in_order() {
    let dir = temp_dir("args");
    let db = dir.join("args.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli_args(
        &db,
        &[
            "CREATE TABLE m(x);",
            "INSERT INTO m VALUES (5);",
            "SELECT x FROM m;",
            ".tables",
        ],
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout, "5\nm\n");

    let (success, stdout, stderr) = run_cli_args(&db, &[".dump m"]);
    assert!(success, "stderr: {stderr}");
    assert!(
        stdout.contains("CREATE TABLE IF NOT EXISTS m(x)"),
        "{stdout}"
    );
    assert!(stdout.contains("INSERT INTO m VALUES(5);"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_indented_dot_command_is_sql() {
    let dir = temp_dir("indent");
    let db = dir.join("indent.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(&db, "CREATE TABLE t(a);\n  .tables\n");
    assert!(!success, "an indented dot-command must be parsed as SQL");
    assert!(stdout.is_empty(), "stdout: {stdout}");
    assert!(!stderr.is_empty(), "expected a SQL error");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_help_and_version_exit_zero_without_creating_a_file() {
    let dir = temp_dir("help");

    for flag in ["-h", "--help"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
            .arg(flag)
            .current_dir(&dir)
            .output()
            .expect("failed to run the CLI");
        assert!(output.status.success(), "{flag} must exit 0");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("usage:"), "{flag}: {stdout}");
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "{flag} must not create a database file"
        );
    }

    for flag in ["-V", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
            .arg(flag)
            .current_dir(&dir)
            .output()
            .expect("failed to run the CLI");
        assert!(output.status.success(), "{flag} must exit 0");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("rusty-sqlite {}", env!("CARGO_PKG_VERSION")),
            "{flag}"
        );
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "{flag} must not create a database file"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_double_dash_allows_a_database_named_like_an_option() {
    let dir = temp_dir("dashdash");
    let db = dir.join("--help");

    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg("--")
        .arg("--help")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the CLI");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The option text was treated as a database path, not as an option.
    assert!(
        output.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(db.exists(), "the database named --help should be created");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_memory_database_works_without_creating_a_file() {
    let dir = temp_dir("memory");

    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(":memory:")
        .arg("CREATE TABLE t(a); INSERT INTO t VALUES(1); SELECT * FROM t;")
        .current_dir(&dir)
        .output()
        .expect("failed to run the CLI");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n");
    assert!(
        std::fs::read_dir(&dir).unwrap().next().is_none(),
        "no file named :memory: may be created"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_ignores_a_closed_stdout_pipe() {
    let dir = temp_dir("broken-pipe");
    let db = dir.join("pipe.db");
    let _ = std::fs::remove_file(&db);

    // Enough rows that the dump is larger than a pipe buffer, so the child
    // really hits the closed pipe instead of finishing in one buffered write.
    let mut input = String::from("CREATE TABLE t(a TEXT);\nINSERT INTO t VALUES");
    for row in 0..2000 {
        if row > 0 {
            input.push(',');
        }
        input.push_str("('a row of text long enough to fill the pipe')");
    }
    input.push_str(";\n");
    let (success, _, stderr) = run_cli(&db, &input);
    assert!(success, "stderr: {stderr}");

    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .arg(".dump")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the CLI");
    {
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let mut head = [0u8; 8];
        stdout
            .read_exact(&mut head)
            .expect("failed to read the start of the output");
        // Dropping the reader closes the pipe, like `... | head`.
    }
    let output = child
        .wait_with_output()
        .expect("failed to wait for the CLI");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_unknown_dot_command_fails_non_interactively() {
    let dir = temp_dir("unknown");
    let db = dir.join("unknown.db");
    let _ = std::fs::remove_file(&db);

    let (success, _, stderr) = run_cli(&db, ".bogus\n");
    assert!(!success, "unknown dot commands must exit non-zero");
    assert!(stderr.contains("unknown command"), "stderr: {stderr}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Whether the pinned reference shell is available in this checkout.
fn reference_available() -> bool {
    Path::new("no rust/sqlite3").exists()
}

#[test]
fn cli_output_modes_match_reference() {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("modes-ref");
    let db = dir.join("modes.db");
    let _ = std::fs::remove_file(&db);

    let setup = "CREATE TABLE t(a,b,c);\n\
                 INSERT INTO t VALUES (1,'x',NULL);\n\
                 INSERT INTO t VALUES (22,'it''s',x'00ff41');\n\
                 INSERT INTO t VALUES (333,'line1\nline2',2.5);\n\
                 INSERT INTO t VALUES (0,'',0.0);\n";
    let (success, _, stderr) = run_cli(&db, setup);
    assert!(success, "stderr: {stderr}");

    let modes = [
        "ascii", "box", "html", "insert", "json", "line", "markdown", "table", "tcl", "column",
        "list", "quote", "tabs", "csv",
    ];
    for mode in modes {
        for headers in ["on", "off"] {
            let input = format!(".headers {headers}\n.mode {mode}\nSELECT a,b,c FROM t;\n");
            let (ours_ok, ours, ours_err) = run_cli_bytes(&db, &input);
            let (ref_ok, reference, ref_err) = run_ref_bytes(&db, &input);
            assert!(ours_ok, "{mode}/{headers} stderr: {ours_err}");
            assert!(ref_ok, "{mode}/{headers} reference stderr: {ref_err}");
            assert_eq!(ours, reference, "mode {mode}, headers {headers}");
        }
    }

    // Modes whose default header setting keeps the title even for an empty
    // result.
    for mode in ["box", "table", "markdown", "column", "html"] {
        let input = format!(".mode {mode}\nSELECT a,b FROM t WHERE 0;\n");
        let (ours_ok, ours, ours_err) = run_cli_bytes(&db, &input);
        let (ref_ok, reference, ref_err) = run_ref_bytes(&db, &input);
        assert!(ours_ok, "{mode} empty stderr: {ours_err}");
        assert!(ref_ok, "{mode} empty reference stderr: {ref_err}");
        assert_eq!(ours, reference, "mode {mode}, empty result");
    }

    // `.mode insert TABLE` chooses the destination table name.
    let input = ".headers on\n.mode insert people\nSELECT a,b FROM t;\n";
    let (ours_ok, ours, ours_err) = run_cli_bytes(&db, input);
    let (ref_ok, reference, ref_err) = run_ref_bytes(&db, input);
    assert!(ours_ok, "insert table stderr: {ours_err}");
    assert!(ref_ok, "insert table reference stderr: {ref_err}");
    assert_eq!(ours, reference, "insert with a table name");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_explain_setting_is_accepted() {
    let dir = temp_dir("explain");
    let db = dir.join("explain.db");
    let _ = std::fs::remove_file(&db);

    let (success, stdout, stderr) = run_cli(
        &db,
        ".explain on\n.explain off\n.explain auto\nSELECT 1 AS one;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(stdout, "1\n");

    let _ = std::fs::remove_dir_all(&dir);
}
