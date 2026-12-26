//! Differential: `sqlite_sequence.seq` text parsing uses SQLite's ASCII-only
//! whitespace rules (like `sqlite3Atoi64`), not Unicode whitespace.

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

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-seq-ws-{}-{name}",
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
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn sqlite3_one(db: &Path, sql: &str) -> (bool, String, String) {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    (
        output.status.success(),
        String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn assert_case(name: &str, statements: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let ref_db = dir.join("ref.db");
    let ours_db = dir.join("ours.db");
    let mut pager = Pager::open_or_create(&ours_db).expect("failed to open the database");
    for statement in statements {
        let (oracle_ok, expected, oracle_err) = sqlite3_one(&ref_db, statement);
        match executor::execute(&mut pager, statement) {
            Ok(result) => {
                assert!(
                    oracle_ok,
                    "{name}: oracle failed but ours succeeded for {statement:?}: {oracle_err}"
                );
                assert_eq!(
                    render(&[result]).trim_end(),
                    expected.trim_end(),
                    "{name}: output mismatch for {statement:?}"
                );
            }
            Err(err) => {
                assert!(
                    !oracle_ok,
                    "{name}: oracle succeeded but ours failed for {statement:?}: {err}"
                );
            }
        }
    }
    drop(pager);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn seq_text_whitespace_is_ascii_only() {
    // char(160) is U+00A0 NBSP: Unicode whitespace but NOT SQLite whitespace.
    // char(9/10/11/12/13/32) are the ASCII whitespace chars SQLite skips.
    assert_case(
        "ascii_only",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE sqlite_sequence SET seq = char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||'42' WHERE name='t'",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT seq FROM sqlite_sequence",
            "UPDATE sqlite_sequence SET seq = char(160)||'99' WHERE name='t'",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT seq FROM sqlite_sequence",
        ],
    );
}
