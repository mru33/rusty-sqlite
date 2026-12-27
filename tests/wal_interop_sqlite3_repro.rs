//! Deterministic WAL interop repro against the reference sqlite3.
//!
//! Current constraint (2026-12-27): rusty-sqlite uses whole-file flock locking
//! and a private `RSQW` WAL-index owner marker. Real sqlite3 `-shm` files are
//! therefore not interoperable yet (see tmp/todos.md P1b/WAL-1..2). This test
//! documents the current failure mode and the cases that already work.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{error::Error, storage::pager::Pager, storage::schema, storage::table};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn wal_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push("-wal");
    PathBuf::from(name)
}

fn shm_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push("-shm");
    PathBuf::from(name)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-wal-interop-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sqlite3(database: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(database)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn read_t_x(database: &Path) -> Result<Vec<String>, Error> {
    let mut pager = Pager::open(database)?;
    let entries = schema::load(&mut pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.name == "t")
        .expect("missing table t");
    let rows = table::scan(&mut pager, entry.root_page)?
        .iter()
        .map(|(_, values)| values[0].to_cli_string())
        .collect();
    Ok(rows)
}


#[test]
fn sqlite3_wal_checkpointed_db_is_readable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("checkpointed");
    let db = dir.join("db.sqlite");
    sqlite3(
        &db,
        "PRAGMA journal_mode=WAL;\
         CREATE TABLE t(x);\
         INSERT INTO t VALUES(1),(2),(3);\
         PRAGMA wal_checkpoint(TRUNCATE);",
    );

    // After TRUNCATE checkpoint sqlite3 should have no live WAL frames.
    // The DB header may remain in WAL mode; rusty-sqlite should still read it.
    let rows = read_t_x(&db).expect("checkpointed WAL-mode DB should be readable");
    assert_eq!(rows, vec!["1", "2", "3"]);
}

#[test]
fn sqlite3_wal_frames_without_shm_are_readable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("no-shm");
    let db = dir.join("db.sqlite");
    // Keep WAL frames but no -shm: copy db+wal only (same pattern as wal_recovery).
    let copy = dir.join("copy.sqlite");
    let script = format!(
        "PRAGMA journal_mode=WAL;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES(1),(2),(3);\n\
         .shell cp {db} {copy}\n\
         .shell cp {db}-wal {copy}-wal\n",
        db = db.display(),
        copy = copy.display(),
    );
    let output = Command::new(SQLITE3)
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())?;
            child.wait_with_output()
        })
        .expect("failed to run sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wal_path(&copy).exists(), "expected copied -wal file");
    let _ = fs::remove_file(shm_path(&copy));

    let rows = read_t_x(&copy).expect("WAL frames without foreign -shm should be readable");
    assert_eq!(rows, vec!["1", "2", "3"]);
}

#[test]
fn sqlite3_wal_snapshot_with_foreign_shm_is_readable_but_static_only() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = temp_dir("foreign-shm");
    let db = dir.join("db.sqlite");
    let copy = dir.join("copy.sqlite");

    // Snapshot db+wal+shm while sqlite3 has the DB open. This reproduces a
    // foreign (sqlite3-format) -shm on disk. A static snapshot is readable
    // today because rusty-sqlite does not recognize the foreign shm format as
    // valid and recovers from the WAL frames instead.
    //
    // This is NOT live-process interop: whole-file flock locking and the
    // private -shm format/owner marker mean rusty-sqlite cannot safely
    // coordinate with a live sqlite3 writer/reader yet (P1b/WAL-1..2).
    let script = format!(
        "PRAGMA journal_mode=WAL;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES(1),(2),(3);\n\
         PRAGMA wal_autocheckpoint=0;\n\
         INSERT INTO t VALUES(4);\n\
         .shell cp {db} {copy}\n\
         .shell cp {db}-wal {copy}-wal\n\
         .shell cp {db}-shm {copy}-shm\n",
        db = db.display(),
        copy = copy.display(),
    );
    let output = Command::new(SQLITE3)
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())?;
            child.wait_with_output()
        })
        .expect("failed to run sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if !shm_path(&copy).exists() {
        eprintln!(
            "skipping: sqlite3 did not leave a -shm file; cannot reproduce foreign-shm case"
        );
        return;
    }

    let rows = read_t_x(&copy).expect("static WAL snapshot with foreign -shm should be readable");
    assert_eq!(rows, vec!["1", "2", "3", "4"]);
}
