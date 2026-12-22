//! Reads databases whose committed data lives in a write-ahead log.

use std::{
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::storage::{pager::Pager, schema, table};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn wal_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push("-wal");
    PathBuf::from(name)
}

fn read_column(database: &Path) -> Vec<String> {
    let mut pager = Pager::open(database).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "t").unwrap();
    table::scan(&mut pager, entry.root_page)
        .unwrap()
        .iter()
        .map(|(_, values)| values[0].to_cli_string())
        .collect()
}

#[test]
fn reads_committed_wal_frames() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = std::env::temp_dir().join(format!("rusty-wal-db-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = dir.join("wal.db");
    let copy = dir.join("copy.db");
    let uncommitted = dir.join("uncommitted-wal");
    let _ = std::fs::remove_file(&database);
    let _ = std::fs::remove_file(&copy);
    let _ = std::fs::remove_file(wal_path(&copy));

    // Snapshot db + wal while the writer is still open, before and during
    // an uncommitted transaction.
    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n\
         BEGIN;\n\
         INSERT INTO t VALUES (4);\n\
         .shell cp {database}-wal {uncommitted}\n\
         ROLLBACK;\n",
        database = database.display(),
        copy = copy.display(),
        uncommitted = uncommitted.display(),
    );

    let mut child = Command::new(SQLITE3)
        .arg(&database)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(script.as_bytes())
        .expect("failed to write the script");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Committed frames only.
    assert_eq!(read_column(&copy), ["1", "2", "3"]);

    // The same WAL including an uncommitted frame: it must be ignored.
    std::fs::copy(&uncommitted, wal_path(&copy)).unwrap();
    assert_eq!(read_column(&copy), ["1", "2", "3"]);

    let _ = std::fs::remove_dir_all(&dir);
}
