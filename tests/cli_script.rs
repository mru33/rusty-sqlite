//! CLI script tests: dump/restore round-trips, dot-commands that lack
//! coverage elsewhere, trigger buffering from stdin, and exit codes.
//!
//! Control characters in dumped text are rendered as `unistr('...')`, which
//! this engine does not implement yet, so such a dump cannot be replayed.
//! The round-trip test below therefore only uses values without control
//! characters.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, relative to the crate root.
const REFERENCE_SHELL: &str = "no rust/sqlite3";

/// Runs `program` with `input` on stdin against `db`, returning whether it
/// succeeded, its raw stdout and its stderr.
fn run_bytes(program: &str, db: &Path, input: &str) -> (bool, Vec<u8>, String) {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the process");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child.wait_with_output().expect("failed to wait");
    (
        output.status.success(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, input: &str) -> (bool, String, String) {
    let (success, stdout, stderr) = run_bytes(env!("CARGO_BIN_EXE_rusty-sqlite"), db, input);
    (
        success,
        String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
    )
}

fn run_ref(db: &Path, input: &str) -> (bool, String, String) {
    let (success, stdout, stderr) = run_bytes(REFERENCE_SHELL, db, input);
    (
        success,
        String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-script-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Splits CLI output into whitespace-separated tokens, sorted, so listings
/// can be compared without depending on column layout.
fn sorted_tokens(output: &str) -> Vec<String> {
    let mut tokens: Vec<String> = output.split_whitespace().map(str::to_owned).collect();
    tokens.sort();
    tokens
}

/// Rows of `table` rendered in quote mode (so NULL, '' and numbers stay
/// distinguishable), read back through the reference shell.
fn table_rows(db: &Path, table: &str) -> String {
    let (success, stdout, stderr) = run_ref(db, &format!(".mode quote\nSELECT * FROM {table};\n"));
    assert!(success, "{table}: {stderr}");
    stdout
}

/// The user-visible schema, with this engine's deliberate `IF NOT EXISTS`
/// addition to `CREATE TABLE` normalized away.
fn schema_rows(db: &Path) -> String {
    let query = "SELECT type, name, tbl_name, ifnull(sql, '') FROM sqlite_schema \
                 WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name;";
    let (success, stdout, stderr) = run_ref(db, &format!(".mode quote\n{query}\n"));
    assert!(success, "{stderr}");
    stdout.replace("CREATE TABLE IF NOT EXISTS", "CREATE TABLE")
}

#[test]
fn dump_restores_into_a_fresh_database() {
    let dir = temp_dir("dump-restore");
    let original = dir.join("original.db");
    let restored = dir.join("restored.db");

    // Integers, text, reals, NULLs, a WITHOUT ROWID table, an index and a
    // view. No control characters: their dump needs unistr(), which is not
    // implemented, so it could not be replayed.
    let setup = "CREATE TABLE ints(i INTEGER, big INTEGER);\n\
                 INSERT INTO ints VALUES(0, -9223372036854775808), \
                 (42, 9223372036854775807), (NULL, NULL);\n\
                 CREATE TABLE texts(s TEXT);\n\
                 INSERT INTO texts VALUES(''), ('plain'), ('quote''d'), \
                 ('semi;colon'), ('unicode h\u{e9}llo');\n\
                 CREATE TABLE reals(r REAL);\n\
                 INSERT INTO reals VALUES(0.0), (1.5), (-0.25), (1e300), \
                 (-1e-300), (NULL);\n\
                 CREATE TABLE nulls(a, b, c);\n\
                 INSERT INTO nulls VALUES(NULL, NULL, NULL), (1, 'x', 2.5);\n\
                 CREATE TABLE wr(k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID;\n\
                 INSERT INTO wr VALUES('a', 1), ('b', NULL);\n\
                 CREATE INDEX idx_texts_s ON texts(s);\n\
                 CREATE VIEW v_ints AS SELECT i FROM ints;\n";
    let (success, _, stderr) = run_cli(&original, setup);
    assert!(success, "setup: {stderr}");

    let (success, dump, stderr) = run_cli(&original, ".dump\n");
    assert!(success, ".dump: {stderr}");
    assert!(dump.contains("CREATE TABLE IF NOT EXISTS wr"), "{dump}");
    assert!(dump.contains("WITHOUT ROWID"), "{dump}");
    assert!(dump.contains("CREATE INDEX idx_texts_s"), "{dump}");
    assert!(dump.contains("CREATE VIEW v_ints"), "{dump}");

    // Replay the dump through a second CLI process into an empty database.
    let (success, stdout, stderr) = run_cli(&restored, &dump);
    assert!(success, "replay: {stderr}");
    assert!(stdout.is_empty(), "replay stdout: {stdout}");

    for table in ["ints", "texts", "reals", "nulls", "wr"] {
        assert_eq!(
            table_rows(&original, table),
            table_rows(&restored, table),
            "rows of {table} after restore"
        );
    }
    // Only the documented IF NOT EXISTS deviation is normalized away.
    assert_eq!(schema_rows(&original), schema_rows(&restored));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn indexes_lists_all_and_filters_by_pattern() {
    let dir = temp_dir("indexes");
    let db = dir.join("indexes.db");
    let setup = "CREATE TABLE t(a, b);\nCREATE TABLE u(a);\n\
                 CREATE INDEX ix_t_b ON t(b);\nCREATE INDEX ix_u_a ON u(a);\n\
                 CREATE VIEW v AS SELECT a FROM t;\n";
    let (success, _, stderr) = run_cli(&db, setup);
    assert!(success, "setup: {stderr}");

    for command in [".indexes\n", ".indexes ix_t%\n"] {
        let (success, ours, stderr) = run_cli(&db, command);
        assert!(success, "{command}: {stderr}");
        // The reference columnizes the list; compare names, not layout.
        let (success, reference, stderr) = run_ref(&db, command);
        assert!(success, "{command}: {stderr}");
        assert_eq!(sorted_tokens(&ours), sorted_tokens(&reference), "{command}");
    }

    let (_, ours, _) = run_cli(&db, ".indexes\n");
    assert_eq!(sorted_tokens(&ours), ["ix_t_b", "ix_u_a"]);
    let (_, ours, _) = run_cli(&db, ".indexes ix_t%\n");
    assert_eq!(ours.trim(), "ix_t_b");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_shows_objects_for_no_argument_table_and_view() {
    let dir = temp_dir("schema");
    let db = dir.join("schema.db");
    let setup = "CREATE TABLE t(a, b);\nCREATE INDEX ix_t_b ON t(b);\n\
                 CREATE VIEW v AS SELECT a FROM t;\n";
    let (success, _, stderr) = run_cli(&db, setup);
    assert!(success, "setup: {stderr}");

    let (success, all, stderr) = run_cli(&db, ".schema\n");
    assert!(success, "{stderr}");
    for needle in [
        "CREATE TABLE t(a, b)",
        "CREATE INDEX ix_t_b ON t(b)",
        "CREATE VIEW v AS SELECT a FROM t",
    ] {
        assert!(all.contains(needle), "missing {needle:?} in {all}");
    }

    // A table pattern also shows the indexes that belong to the table.
    let (success, table, stderr) = run_cli(&db, ".schema t\n");
    assert!(success, "{stderr}");
    let (success, reference, stderr) = run_ref(&db, ".schema t\n");
    assert!(success, "{stderr}");
    assert_eq!(table, reference);

    // A view name matches the view itself.
    let (success, view, stderr) = run_cli(&db, ".schema v\n");
    assert!(success, "{stderr}");
    assert!(view.contains("CREATE VIEW v AS SELECT a FROM t"), "{view}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tables_pattern_filters_the_list() {
    let dir = temp_dir("tables-pattern");
    let db = dir.join("tables.db");
    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a);\nCREATE TABLE u(a);\nCREATE VIEW v AS SELECT a FROM t;\n",
    );
    assert!(success, "setup: {stderr}");

    for command in [".tables t%\n", ".tables v\n"] {
        let (success, ours, stderr) = run_cli(&db, command);
        assert!(success, "{command}: {stderr}");
        let (success, reference, stderr) = run_ref(&db, command);
        assert!(success, "{command}: {stderr}");
        assert_eq!(sorted_tokens(&ours), sorted_tokens(&reference), "{command}");
    }
    let (_, ours, _) = run_cli(&db, ".tables t%\n");
    assert_eq!(ours.trim(), "t");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_lists_the_supported_dot_commands() {
    let dir = temp_dir("help-dot");
    let db = dir.join("help.db");

    let (success, stdout, stderr) = run_cli(&db, ".help\n");
    assert!(success, "{stderr}");
    for command in [
        ".dump", ".headers", ".indexes", ".mode", ".read", ".schema", ".tables", ".quit",
    ] {
        assert!(
            stdout.contains(command),
            "help is missing {command}: {stdout}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_mode_reports_an_error_and_the_session_continues() {
    let dir = temp_dir("bad-mode");
    let db = dir.join("mode.db");

    let (success, stdout, stderr) = run_cli(&db, ".mode bogus\nSELECT 42;\n");
    assert!(!success, "an invalid mode must exit non-zero");
    assert!(stderr.contains("unknown mode"), "stderr: {stderr}");
    // The SELECT after the failed dot-command still ran.
    assert_eq!(stdout.trim(), "42");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn headers_accepts_yes_no_numbers_and_always() {
    let dir = temp_dir("headers");
    let db = dir.join("headers.db");

    let input = ".headers yes\nSELECT 1 AS one;\n\
                 .headers no\nSELECT 1 AS one;\n\
                 .headers 1\nSELECT 1 AS one;\n\
                 .headers 0\nSELECT 1 AS one;\n\
                 .headers always\nSELECT 1 AS one;\n";
    let (success, stdout, stderr) = run_cli(&db, input);
    assert!(success, "{stderr}");
    assert_eq!(stdout, "one\n1\n1\none\n1\n1\none\n1\n");

    // The reference shell agrees on every spelling.
    let (success, reference, stderr) = run_ref(&db, input);
    assert!(success, "{stderr}");
    assert_eq!(stdout, reference);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_read_file_reports_an_error_and_the_session_continues() {
    let dir = temp_dir("read-missing");
    let db = dir.join("read.db");
    let missing = dir.join("does-not-exist.sql");

    let input = format!(".read {}\nSELECT 7;\n", missing.display());
    let (success, stdout, stderr) = run_cli(&db, &input);
    assert!(!success, "a missing .read file must exit non-zero");
    assert!(stderr.contains("cannot open"), "stderr: {stderr}");
    // The statement after the failed .read still ran.
    assert_eq!(stdout.trim(), "7");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quit_inside_read_returns_to_the_outer_input() {
    let dir = temp_dir("quit-read");
    let db = dir.join("quit.db");
    let script = dir.join("inner.sql");
    std::fs::write(
        &script,
        "CREATE TABLE r(a);\nINSERT INTO r VALUES(1);\n.quit\nINSERT INTO r VALUES(2);\n",
    )
    .unwrap();

    let input = format!(
        ".read {}\nINSERT INTO r VALUES(3);\nSELECT a FROM r ORDER BY a;\n",
        script.display()
    );
    let (success, stdout, stderr) = run_cli(&db, &input);
    assert!(success, "{stderr}");
    // .quit stopped only inner.sql: 2 was skipped, 3 from the outer input ran.
    assert_eq!(stdout, "1\n3\n");
    assert_eq!(table_rows(&db, "r"), "1\n3\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multiline_trigger_from_stdin_is_buffered_until_end() {
    let dir = temp_dir("trigger-buffer");
    let db = dir.join("trigger.db");

    // If the first semicolon inside the body ended the statement, the
    // CREATE TRIGGER would fail as incomplete.
    let input = "CREATE TABLE t(a);\n\
                 CREATE TABLE log(msg);\n\
                 CREATE TRIGGER tr AFTER INSERT ON t BEGIN\n\
                   INSERT INTO log VALUES('first');\n\
                   INSERT INTO log VALUES('second');\n\
                 END;\n\
                 INSERT INTO t VALUES(1);\n\
                 SELECT msg FROM log ORDER BY rowid;\n";
    let (success, stdout, stderr) = run_cli(&db, input);
    assert!(success, "{stderr}");
    assert_eq!(stdout, "first\nsecond\n");

    let (success, count, stderr) = run_ref(
        &db,
        "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name = 'tr';",
    );
    assert!(success, "{stderr}");
    assert_eq!(count.trim(), "1");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exit_codes_reflect_errors() {
    let dir = temp_dir("exit-codes");
    let db = dir.join("codes.db");

    let (success, _, stderr) = run_cli(&db, "CREATE TABLE c(a);\nINSERT INTO c VALUES(1);\n");
    assert!(success, "a clean script must exit zero: {stderr}");

    // A SQL error after valid statements exits non-zero.
    let (success, _, stderr) = run_cli(&db, "INSERT INTO c VALUES(2);\nSELECT * FROM missing;\n");
    assert!(!success, "a script with an error must exit non-zero");
    assert!(!stderr.is_empty());

    // A dot-command error exits non-zero too.
    let (success, _, _) = run_cli(&db, ".mode bogus\n");
    assert!(!success, "a dot-command error must exit non-zero");

    let _ = std::fs::remove_dir_all(&dir);
}
