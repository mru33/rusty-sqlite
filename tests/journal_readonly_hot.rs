//! Differential test: a non-empty rollback journal means the database needs
//! recovery, so a read-only open must refuse with "attempt to write a readonly
//! database" (SQLite tries to roll the journal back and cannot write).
//!
//! The engine previously only rejected journals larger than one 512-byte
//! sector, so a small non-empty journal was silently ignored on read-only
//! open.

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

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn oracle_error_message(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find(|line| {
            line.starts_with("Error") || line.starts_with("Parse error") || line.contains("error")
        })
        .unwrap_or(stderr)
        .trim();
    line.find(": ").map_or_else(
        || line.to_owned(),
        |colon| line[colon + 2..].trim().to_owned(),
    )
}

fn ours_readonly(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).map_err(|err| err.to_string())?;
    let result = executor::execute(&mut pager, sql).map_err(|err| err.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-journal-ro-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(db.with_extension("db-journal"));
    db
}

#[test]
fn small_nonempty_journal_blocks_readonly_open() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("small");
    oracle(
        &db,
        "PRAGMA journal_mode=delete; CREATE TABLE t(x); INSERT INTO t VALUES(1),(2),(3);",
    )
    .expect("setup");
    // A small (<= 512 bytes) non-empty journal. SQLite treats any non-empty
    // journal as needing recovery, which a read-only opener cannot do.
    fs::write(db.with_extension("db-journal"), b"Z".repeat(100)).unwrap();

    let ro = format!("file:{}?mode=ro", db.display());
    let oracle_err = oracle(Path::new(&ro), "SELECT * FROM t;")
        .expect_err("oracle should refuse read-only open with a hot journal");
    let expected = oracle_error_message(&oracle_err);
    let expected_core = expected.split(" (").next().unwrap_or(&expected);

    let ours = ours_readonly(&db, "SELECT * FROM t;")
        .expect_err("our engine should refuse read-only open with a hot journal");
    assert!(
        ours.contains(expected_core),
        "expected an error containing {expected_core:?}, got {ours:?}\noracle: {expected:?}"
    );
}
