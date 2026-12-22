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
