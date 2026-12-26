//! Differential parity test for VFS delete semantics.
//!
//! SQLite's unixDelete treats a missing file (ENOENT) as success. This matters
//! for cleanup paths that remove journal/WAL sidecar files that may already be
//! absent.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::storage::vfs::{StdVfs, Vfs};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-vfs-delete-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn journal_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push("-journal");
    PathBuf::from(name)
}

#[test]
fn delete_missing_file_matches_oracle_contract() {
    assert!(oracle_available(), "reference sqlite3 not found");

    let dir = temp_dir("missing");
    let db = dir.join("test.db");

    // Oracle creates and commits a DB with default delete-journal mode; after a
    // clean commit there is no -journal file to delete.
    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .status()
        .expect("failed to run oracle sqlite3");
    assert!(status.success(), "oracle setup failed");

    let journal = journal_path(&db);
    assert!(
        !journal.exists(),
        "oracle should not leave a -journal after a clean commit"
    );

    // Oracle can still operate normally when the journal file is absent.
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("SELECT x FROM t;")
        .output()
        .expect("failed to run oracle sqlite3");
    assert!(output.status.success(), "oracle query failed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n");

    // The VFS delete must treat a missing file as success, matching SQLite's
    // unixDelete (ENOENT -> SQLITE_OK).
    let vfs = StdVfs;
    vfs.delete(&journal)
        .expect("deleting a missing file should be ok (oracle unixDelete contract)");

    // Idempotent: deleting again is also fine.
    vfs.delete(&journal)
        .expect("deleting a missing file twice should be ok");

    let _ = fs::remove_dir_all(dir);
}
