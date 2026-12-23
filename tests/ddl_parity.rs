//! DDL parity with the reference SQLite CLI: stored schema text and the
//! behaviour of `CREATE`/`DROP`/`ALTER` beyond error cases.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-ddl-parity-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_script(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql).expect("script failed");
    render(&results)
}

fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    (
        String::from_utf8(output.stdout).expect("sqlite3 stdout is not UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs a script that must succeed in both engines and compares the output.
fn assert_script(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let (expected, stderr) = sqlite3_stdin(&dir.join("ref.db"), sql);
    assert!(
        stderr.trim().is_empty(),
        "{name}: reference script failed: {stderr}"
    );
    let actual = ours_script(&dir.join("ours.db"), sql);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "DDL script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn stored_sql_drops_if_not_exists() {
    assert_script(
        "stored_sql_if_not_exists",
        "CREATE TABLE IF NOT EXISTS t(a);\
         CREATE INDEX IF NOT EXISTS i ON t(a);\
         CREATE VIEW IF NOT EXISTS v AS SELECT * FROM t;\
         CREATE TRIGGER IF NOT EXISTS tr AFTER INSERT ON t BEGIN SELECT 1; END;\
         SELECT type, name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn stored_sql_after_if_not_exists_collision_is_unchanged() {
    assert_script(
        "stored_sql_if_not_exists_collision",
        "CREATE TABLE t(a);\
         CREATE TABLE IF NOT EXISTS t(b);\
         CREATE INDEX i ON t(a);\
         CREATE INDEX IF NOT EXISTS i ON t(a);\
         SELECT sql FROM sqlite_schema ORDER BY name;",
    );
}
