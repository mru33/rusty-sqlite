//! CLI integration tests: statements and dot-commands from standard input.

use std::{
    io::Write,
    process::{Command, Stdio},
};

fn run_cli(db: &std::path::Path, input: &str) -> (bool, String, String) {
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
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn cli_runs_multiple_statements_from_an_argument() {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-batch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-partial-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-split-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-dots-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-csv-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
fn cli_mode_column_aligns_and_pads() {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-col-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
fn cli_read_executes_file_in_session() {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-read-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
fn cli_dump_renders_schema_and_data() {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-cli-dump-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
         CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);\n\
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
         CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);\n\
         INSERT INTO people VALUES(1,'ann');\n\
         INSERT INTO people VALUES(2,'bob');\n\
         COMMIT;\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
