//! Differential test: a bare parameter sigil (`:`, `@`, `$`) with no name is
//! an `unrecognized token`, matching the reference sqlite3.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

#[derive(Debug)]
struct Outcome {
    success: bool,
    stdout: String,
    stderr: String,
}

fn oracle_run(db: &Path, sql: &str) -> Outcome {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    Outcome {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn ours_run(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Outcome {
            success: true,
            stdout: result
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(rusty_sqlite::storage::record::Value::to_cli_string)
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            stderr: String::new(),
        },
        Err(error) => Outcome {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-param-sigil-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    // Create a valid database file via oracle so Pager can open it.
    let out = oracle_run(&db, "CREATE TABLE t(x);");
    assert!(out.success, "failed to create db: {}", out.stderr);
    db
}

#[test]
fn bare_parameter_sigil_is_unrecognized_token() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("bare");
    let cases = [
        ("SELECT :;", "unrecognized token: \":\""),
        ("SELECT @;", "unrecognized token: \"@\""),
        ("SELECT $;", "unrecognized token: \"$\""),
    ];
    for (sql, expected_msg) in cases {
        let oracle = oracle_run(&db, sql);
        let ours = ours_run(&db, sql);
        assert!(
            !oracle.success,
            "oracle should reject {sql}, got {:?}",
            oracle.stdout
        );
        assert!(
            oracle.stderr.contains(expected_msg),
            "oracle stderr for {sql} should contain {expected_msg:?}, got {:?}",
            oracle.stderr
        );
        assert!(
            !ours.success,
            "ours should reject {sql}, got {:?}",
            ours.stdout
        );
        assert!(
            ours.stderr.contains(expected_msg),
            "ours stderr for {sql} should contain {expected_msg:?}, got {:?}",
            ours.stderr
        );
    }
}
