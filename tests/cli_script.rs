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
    assert_ne!(stderr, "");

    // A dot-command error exits non-zero too.
    let (success, _, _) = run_cli(&db, ".mode bogus\n");
    assert!(!success, "a dot-command error must exit non-zero");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Whether the pinned reference shell is available in this checkout.
fn reference_available() -> bool {
    Path::new(REFERENCE_SHELL).exists()
}

/// Replaces the per-run directory (and timing numbers) so two shells' output
/// can be compared.
fn normalize(output: &str, dir: &Path) -> String {
    let prefix = dir.display().to_string();
    let replaced = output.replace(&prefix, "<DIR>");
    let mut out = String::new();
    for line in replaced.split_inclusive('\n') {
        if line.starts_with("Run Time: real ") {
            out.push_str("Run Time: <timer>\n");
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Runs `setup` then `script` with `program`, returning success, normalized
/// stdout, stderr and the normalized contents of the `{OUT}` file if any.
fn run_script(
    program: &str,
    dir: &Path,
    setup: &str,
    script: &str,
) -> (bool, String, String, Option<String>) {
    std::fs::create_dir_all(dir).unwrap();
    let db = dir.join("s.db");
    let out_file = dir.join("out.txt");
    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_file(&out_file);
    let (ok, _, err) = run_bytes(program, &db, setup);
    assert!(ok, "setup failed for {program}: {err}");
    let script = script
        .replace("{OUT}", &out_file.display().to_string())
        .replace("{DB2}", &dir.join("second.db").display().to_string())
        .replace("{DB}", &db.display().to_string());
    let (ok, stdout, stderr) = run_bytes(program, &db, &script);
    let out = std::fs::read_to_string(&out_file)
        .ok()
        .map(|text| normalize(&text, dir));
    (
        ok,
        normalize(&String::from_utf8_lossy(&stdout), dir),
        stderr,
        out,
    )
}

/// Runs the same script with both shells and asserts their stdout (and the
/// `{OUT}` file) match.
fn assert_script_matches_reference(name: &str, setup: &str, script: &str) {
    compare_script(name, setup, script, true);
}

/// Like [`assert_script_matches_reference`], for scripts that deliberately
/// contain errors and so may exit non-zero.
fn assert_script_matches_reference_any_status(name: &str, setup: &str, script: &str) {
    compare_script(name, setup, script, false);
}

fn compare_script(name: &str, setup: &str, script: &str, expect_ok: bool) {
    if !reference_available() {
        eprintln!("skipping {name}: reference sqlite3 not found");
        return;
    }
    let root = temp_dir(name);
    let ours_dir = root.join("ours");
    let ref_dir = root.join("ref");
    let (ours_ok, ours, ours_err, ours_out) =
        run_script(env!("CARGO_BIN_EXE_rusty-sqlite"), &ours_dir, setup, script);
    let (ref_ok, reference, ref_err, ref_out) =
        run_script(REFERENCE_SHELL, &ref_dir, setup, script);
    if expect_ok {
        assert!(ours_ok, "{name}: our shell failed: {ours_err}");
        assert!(ref_ok, "{name}: reference shell failed: {ref_err}");
    }
    assert_eq!(
        ours, reference,
        "{name}: stdout differs (ours ok={ours_ok}, stderr={ours_err})\nscript:\n{script}"
    );
    assert_eq!(ours_out, ref_out, "{name}: output file differs");
    let _ = std::fs::remove_dir_all(&root);
}

const SCRIPT_SETUP: &str = "CREATE TABLE t(a,b);\n\
     INSERT INTO t VALUES('x','y'),('p','q'),(NULL,'a longer value'),(1,2);\n";

#[test]
fn dot_separator_nullvalue_and_width_match_reference() {
    let script = ".nullvalue NULL\n\
         SELECT a,b FROM t;\n\
         .mode line\n\
         SELECT a,b FROM t;\n\
         .mode quote\n\
         .nullvalue Q\n\
         SELECT a,b FROM t;\n\
         .mode csv\n\
         .separator ; :\n\
         SELECT a,b FROM t;\n\
         .mode list\n\
         .separator \"\\t\" \"\\n\"\n\
         SELECT a,b FROM t;\n\
         .width 3 6\n\
         .mode column\n\
         SELECT a,b FROM t;\n\
         .width -4 0\n\
         .mode box\n\
         SELECT a,b FROM t;\n\
         .width\n\
         .mode table\n\
         SELECT a,b FROM t;\n";
    assert_script_matches_reference("dot-batch1-sep", SCRIPT_SETUP, script);
}

#[test]
fn dot_show_matches_reference() {
    let script = ".show\n\
         .headers on\n\
         .nullvalue NULL\n\
         .separator , ;\n\
         .width 4 8\n\
         .mode box\n\
         .show\n\
         .mode csv\n\
         .show\n\
         .bail on\n\
         .echo on\n\
         .echo off\n\
         .bail off\n\
         .explain on\n\
         .show\n\
         .explain off\n\
         .show\n";
    assert_script_matches_reference("dot-batch1-show", SCRIPT_SETUP, script);
}

#[test]
fn dot_once_and_output_match_reference() {
    // `.once` redirects only the next statement, then returns to stdout.
    let once = ".once {OUT}\nSELECT 1;\nSELECT 2;\n";
    assert_script_matches_reference("dot-batch1-once", "", once);

    // `.output` persists until cancelled.
    let output = ".output {OUT}\nSELECT 1;\n.output\nSELECT 2;\n";
    assert_script_matches_reference("dot-batch1-output", "", output);

    // `.show` goes to the redirect target too.
    let show = ".output {OUT}\n.show\nSELECT 3;\n";
    assert_script_matches_reference("dot-batch1-output-show", "", show);

    // `.once` after `.output` overrides it for one statement.
    let nested = ".output {OUT}\n.once stdout\nSELECT 1;\nSELECT 2;\n";
    assert_script_matches_reference("dot-batch1-once-over", "", nested);

    // A dot-command between `.once` and the statement does not consume it.
    let once_show = ".once {OUT}\n.show\nSELECT 1;\nSELECT 2;\n";
    assert_script_matches_reference("dot-batch1-once-show", "", once_show);
}

#[test]
fn dot_echo_and_bail_match_reference() {
    let echo =
        ".echo on\nSELECT 1;\nCREATE TABLE e(x);\nINSERT INTO e VALUES(2);\n.echo off\nSELECT 3;\n";
    assert_script_matches_reference("dot-batch1-echo", "", echo);

    // With bail on, the second statement never runs; without it, it does.
    let bail = ".bail on\nSELECT * FROM missing;\nSELECT 'after-bail';\n";
    assert_script_matches_reference_any_status("dot-batch1-bail", "", bail);
    let no_bail = ".bail off\nSELECT * FROM missing;\nSELECT 'after-error';\n";
    assert_script_matches_reference_any_status("dot-batch1-nobail", "", no_bail);
}

#[test]
fn dot_timer_matches_reference() {
    let script = ".timer on\nSELECT 1;\n.timer once\nSELECT 2;\nSELECT 3;\n.timer off\nSELECT 4;\n";
    assert_script_matches_reference("dot-batch1-timer", "", script);
}

#[test]
fn dot_open_matches_reference() {
    let script = ".open {DB2}\n\
         CREATE TABLE second(y);\n\
         INSERT INTO second VALUES(2);\n\
         .tables\n\
         SELECT * FROM second;\n\
         .show\n";
    assert_script_matches_reference("dot-batch1-open", SCRIPT_SETUP, script);

    // No filename opens a temporary database; `--new` recreates a file.
    let temp_open = ".open\n.tables\nCREATE TABLE tmp(x);\n.tables\n";
    assert_script_matches_reference("dot-batch1-open-temp", SCRIPT_SETUP, temp_open);
    let new_open = ".open --new {DB2}\nCREATE TABLE fresh(z);\n.tables\n";
    assert_script_matches_reference("dot-batch1-open-new", SCRIPT_SETUP, new_open);

    // Reopening the same database read-only still reads it.
    let readonly = ".open --readonly {DB}\nSELECT count(*) FROM t;\n.show\n";
    assert_script_matches_reference("dot-batch1-open-readonly", SCRIPT_SETUP, readonly);

    // A missing file with --ifexists falls back to a temporary database.
    let ifexists = ".open --ifexists {DB2}\n.tables\n";
    assert_script_matches_reference("dot-batch1-open-ifexists", SCRIPT_SETUP, ifexists);
}

#[test]
fn dot_print_and_limit_match_reference() {
    let script = ".print hello world\n\
         .print\n\
         .limit length\n\
         .limit length 123456\n\
         .limit length\n\
         .limit\n";
    assert_script_matches_reference("dot-batch2-print-limit", SCRIPT_SETUP, script);
}

#[test]
fn dot_parameter_bindings_match_reference() {
    // The reference shell exits non-zero after `.parameter` commands even when
    // they succeed, so only the output is compared.
    let script = ".parameter init\n\
         .parameter set :x 5\n\
         .parameter set :y 1.5\n\
         .parameter set :s text\n\
         .parameter set @named 'a b'\n\
         .parameter set ?3 7\n\
         .parameter list\n\
         .mode quote\n\
         SELECT typeof(:x), typeof(:y), typeof(:s), :x, :y, :s, @named;\n\
         SELECT ?1, ?2, ?3;\n\
         .parameter unset :x\n\
         SELECT :x IS NULL;\n\
         .parameter clear\n\
         .parameter list\n";
    assert_script_matches_reference_any_status("dot-batch2-parameter", SCRIPT_SETUP, script);
}

#[test]
fn dot_databases_matches_reference() {
    assert_script_matches_reference("dot-batch2-databases", SCRIPT_SETUP, ".databases\n");
}

#[test]
fn dot_fullschema_matches_reference() {
    assert_script_matches_reference("dot-batch2-fullschema", SCRIPT_SETUP, ".fullschema\n");
}

#[test]
fn dot_shell_and_trace_match_reference() {
    let script = ".shell echo hi there\n\
         .shell false\n\
         .trace stdout\n\
         SELECT 1;\n\
         .trace /dev/null\n\
         SELECT 2;\n";
    assert_script_matches_reference("dot-batch2-shell-trace", SCRIPT_SETUP, script);
}

#[test]
fn dot_dbinfo_matches_reference() {
    if !reference_available() {
        eprintln!("skipping dot-dbinfo: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("dot-dbinfo");
    let db = dir.join("s.db");
    // The database is created by the reference shell so both shells inspect
    // the same file: this engine's header counters differ for its own writes.
    let (ok, _, err) = run_ref(&db, SCRIPT_SETUP);
    assert!(ok, "setup: {err}");
    let (_, reference, ref_err) = run_ref(&db, ".dbinfo\n");
    let (_, ours, our_err) = run_cli(&db, ".dbinfo\n");
    assert_eq!(ours, reference);
    assert_eq!(our_err, ref_err);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dot_save_backup_clone_and_restore_round_trip() {
    let dir = temp_dir("dot-save");
    let db = dir.join("src.db");
    let (ok, _, err) = run_cli(&db, "CREATE TABLE t(a);\nINSERT INTO t VALUES(1),(2);\n");
    assert!(ok, "setup: {err}");

    let saved = dir.join("saved.db");
    let backup = dir.join("backup.db");
    let clone = dir.join("clone.db");
    let script = format!(
        ".save {}\n.backup {}\n.clone {}\n",
        saved.display(),
        backup.display(),
        clone.display()
    );
    let (ok, _, err) = run_cli(&db, &script);
    assert!(ok, "copy commands: {err}");

    for copy in [&saved, &backup, &clone] {
        let (ok, rows, err) = run_ref(copy, "SELECT * FROM t ORDER BY a;\n");
        assert!(ok, "{}: {err}", copy.display());
        assert_eq!(rows, "1\n2\n", "{}", copy.display());
    }

    // Restoring over an existing database replaces its content.
    let target = dir.join("target.db");
    let (ok, _, err) = run_cli(
        &target,
        "CREATE TABLE old(x);\nINSERT INTO old VALUES(9);\n",
    );
    assert!(ok, "target setup: {err}");
    let (ok, _, err) = run_cli(&target, &format!(".restore {}\n", saved.display()));
    assert!(ok, "restore: {err}");
    let (_, rows, _) = run_ref(&target, "SELECT * FROM t ORDER BY a;\n");
    assert_eq!(rows, "1\n2\n");
    let (_, count, _) = run_ref(
        &target,
        "SELECT count(*) FROM sqlite_schema WHERE name='old';\n",
    );
    assert_eq!(count.trim(), "0");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dot_dbtotxt_matches_reference() {
    if !reference_available() {
        eprintln!("skipping dot-dbtotxt: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("dot-dbtotxt");
    let db = dir.join("s.db");
    let (ok, _, err) = run_ref(&db, SCRIPT_SETUP);
    assert!(ok, "setup: {err}");
    let (_, reference, ref_err) = run_ref(&db, ".dbtotxt\n");
    let (_, ours, our_err) = run_cli(&db, ".dbtotxt\n");
    assert_eq!(ours, reference);
    assert_eq!(our_err, ref_err);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dot_import_matches_reference() {
    if !reference_available() {
        eprintln!("skipping dot-import: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("dot-import");
    let csv = dir.join("data.csv");
    std::fs::write(&csv, "1,one\n2,two\n3,\"a,b\"\n").unwrap();

    // Import into an existing table: rows, quoting and column-count warnings.
    let ours_db = dir.join("ours.db");
    let ref_db = dir.join("ref.db");
    let (ok, _, err) = run_cli(&ours_db, "CREATE TABLE t(a,b);\n");
    assert!(ok, "ours setup: {err}");
    let (ok, _, err) = run_ref(&ref_db, "CREATE TABLE t(a,b);\n");
    assert!(ok, "ref setup: {err}");
    let script = format!(
        ".mode csv\n.import {} t\n.mode quote\nSELECT * FROM t ORDER BY a;\n",
        csv.display()
    );
    let (_, ours, ours_err) = run_cli(&ours_db, &script);
    let (_, reference, ref_err) = run_ref(&ref_db, &script);
    assert_eq!(ours, reference);
    assert_eq!(ours_err, ref_err);

    // Import into a missing table: the first row becomes the columns.
    let ours_new = dir.join("ours-new.db");
    let ref_new = dir.join("ref-new.db");
    let script = format!(
        ".mode csv\n.import {} newtab\n.mode quote\nSELECT * FROM newtab;\n",
        csv.display()
    );
    let (_, ours, ours_err) = run_cli(&ours_new, &script);
    let (_, reference, ref_err) = run_ref(&ref_new, &script);
    assert_eq!(ours, reference);
    assert_eq!(ours_err, ref_err);

    // A missing file is an error (the exact message prefix differs between
    // command-line arguments and script lines, so only the status is checked).
    let (ours_ok, _, _) = run_cli(&ours_db, ".import nope.csv t\n");
    let (ref_ok, _, _) = run_ref(&ref_db, ".import nope.csv t\n");
    assert_eq!(ours_ok, ref_ok);
    assert!(!ours_ok);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dot_recover_matches_reference() {
    if !reference_available() {
        eprintln!("skipping dot-recover: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("dot-recover");
    let db = dir.join("s.db");
    // Built by the reference shell so both shells read the same file,
    // including sqlite_sequence and the sqlite_stat1 table.
    let setup = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c BLOB);\n\
         INSERT INTO t VALUES(5,'it''s',x'0102'),(6,NULL,NULL);\n\
         CREATE TABLE wr(k TEXT PRIMARY KEY, v) WITHOUT ROWID;\n\
         INSERT INTO wr VALUES('a',1),('b',2.5);\n\
         CREATE INDEX ix ON t(b);\n\
         CREATE VIEW v AS SELECT a FROM t;\n\
         CREATE TABLE ai(id INTEGER PRIMARY KEY AUTOINCREMENT, v);\n\
         INSERT INTO ai(v) VALUES('x');\n\
         ANALYZE;\n";
    let (ok, _, err) = run_ref(&db, setup);
    assert!(ok, "setup: {err}");
    let (_, reference, ref_err) = run_ref(&db, ".recover\n");
    let (_, ours, our_err) = run_cli(&db, ".recover\n");
    assert_eq!(ours, reference);
    assert_eq!(our_err, ref_err);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dot_dbconfig_matches_reference() {
    let script = ".dbconfig\n\
         .dbconfig defensive on\n\
         .dbconfig defensive\n\
         .dbconfig writable_schema 1\n\
         .dbconfig\n";
    assert_script_matches_reference("dot-batch3-dbconfig", SCRIPT_SETUP, script);
    // An unknown setting is an error but prints nothing on stdout.
    assert_script_matches_reference_any_status(
        "dot-batch3-dbconfig-bad",
        SCRIPT_SETUP,
        ".dbconfig bogus\n",
    );
}
