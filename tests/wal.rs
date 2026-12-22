//! Reading and writing databases whose data lives in a write-ahead log.

use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{pager::Pager, schema, table},
};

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
    let dir = std::env::temp_dir().join(format!("rusty-wal-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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

fn sqlite3_stdin(database: &Path, sql: &str) {
    let mut child = Command::new(SQLITE3)
        .arg(database)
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
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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

fn all_values(database: &Path) -> String {
    sqlite3(
        database,
        "SELECT group_concat(x) FROM (SELECT x FROM t ORDER BY x);",
    )
    .trim()
    .to_owned()
}

/// Creates a WAL-mode database with `t` holding 1, 2 and 3, then copies both
/// the database and its WAL to `dir`, returning the copy's path.
fn oracle_wal_copy(dir: &Path, name: &str) -> PathBuf {
    let database = dir.join(format!("{name}.db"));
    let copy = dir.join(format!("{name}-copy.db"));
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(wal_path(&copy));
    let _ = fs::remove_file(shm_path(&copy));

    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    sqlite3_stdin(&database, &script);
    copy
}

fn checkpoint_sequence(database: &Path) -> u32 {
    let image = fs::read(wal_path(database)).unwrap();
    u32::from_be_bytes(image[12..16].try_into().unwrap())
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
    sqlite3_stdin(&database, &script);

    // Committed frames only.
    assert_eq!(read_column(&copy), ["1", "2", "3"]);

    // The same WAL including an uncommitted frame: it must be ignored.
    std::fs::copy(&uncommitted, wal_path(&copy)).unwrap();
    assert_eq!(read_column(&copy), ["1", "2", "3"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn appends_frames_to_an_oracle_wal() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("append");
    let database = dir.join("wal.db");
    let copy = dir.join("copy.db");
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(wal_path(&copy));
    let _ = fs::remove_file(shm_path(&copy));

    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    sqlite3_stdin(&database, &script);
    assert!(fs::metadata(wal_path(&copy)).unwrap().len() > 0);

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (4),(5);").unwrap();
    drop(pager);

    // We appended to the log instead of writing the main database.
    assert!(fs::metadata(wal_path(&copy)).unwrap().len() > 0);
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,4,5");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_copies_the_wal_into_the_main_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("checkpoint");
    let database = dir.join("wal.db");
    let copy = dir.join("copy.db");
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(wal_path(&copy));
    let _ = fs::remove_file(shm_path(&copy));

    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    sqlite3_stdin(&database, &script);

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (4);").unwrap();
    pager.checkpoint().unwrap();
    drop(pager);

    // The log is emptied and everything lives in the main file.
    assert!(
        fs::metadata(wal_path(&copy)).map_or(true, |metadata| metadata.len() == 0),
        "WAL should be gone or empty after a checkpoint"
    );
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,4");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writes_after_checkpoint_restart_the_log() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("restart");
    let database = dir.join("wal.db");
    let copy = dir.join("copy.db");
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(wal_path(&copy));
    let _ = fs::remove_file(shm_path(&copy));

    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    sqlite3_stdin(&database, &script);

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (4);").unwrap();
    pager.checkpoint().unwrap();
    // A new generation of the log with advanced salts and sequence.
    executor::execute(&mut pager, "INSERT INTO t VALUES (5);").unwrap();
    drop(pager);

    assert!(fs::metadata(wal_path(&copy)).unwrap().len() > 0);
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,4,5");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn recovers_a_wal_with_uncommitted_frames() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("recover");
    let database = dir.join("wal.db");
    let copy = dir.join("copy.db");
    let uncommitted = dir.join("uncommitted-wal");
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(wal_path(&copy));
    let _ = fs::remove_file(shm_path(&copy));

    // Leave a WAL whose tail is an uncommitted transaction.
    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {copy}\n\
         BEGIN;\n\
         INSERT INTO t VALUES (4);\n\
         .shell cp {database}-wal {uncommitted}\n\
         ROLLBACK;\n",
        database = database.display(),
        copy = copy.display(),
        uncommitted = uncommitted.display(),
    );
    sqlite3_stdin(&database, &script);
    fs::copy(&uncommitted, wal_path(&copy)).unwrap();

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (5);").unwrap();
    drop(pager);

    // The rolled-back row 4 must not reappear, and the new row must commit.
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,5");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_is_refused_while_a_transaction_is_open() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("checkpoint-begin");
    let copy = oracle_wal_copy(&dir, "begin");

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    let refused = pager.checkpoint();
    assert!(
        matches!(refused, Err(Error::Unsupported(_))),
        "checkpoint must be refused inside a transaction, got {refused:?}"
    );
    executor::execute(&mut pager, "ROLLBACK").unwrap();
    drop(pager);

    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_is_refused_while_a_savepoint_is_open() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("checkpoint-savepoint");
    let copy = oracle_wal_copy(&dir, "savepoint");

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "SAVEPOINT s").unwrap();
    let refused = pager.checkpoint();
    assert!(
        matches!(refused, Err(Error::Unsupported(_))),
        "checkpoint must be refused with an open savepoint, got {refused:?}"
    );
    executor::execute(&mut pager, "ROLLBACK").unwrap();
    drop(pager);

    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_write_after_checkpoint_restarts_the_wal_header() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("header-restart");
    let copy = oracle_wal_copy(&dir, "header");

    let before = checkpoint_sequence(&copy);
    let mut pager = Pager::open_rw(&copy).unwrap();
    pager.checkpoint().unwrap();
    assert_eq!(
        fs::metadata(wal_path(&copy)).unwrap().len(),
        0,
        "checkpoint truncates the WAL"
    );

    // The next commit must write a fresh header with an advanced sequence.
    executor::execute(&mut pager, "INSERT INTO t VALUES (4)").unwrap();
    drop(pager);

    assert_eq!(checkpoint_sequence(&copy), before.wrapping_add(1));
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,4");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn padded_commits_are_read_back_by_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("padding");
    let copy = oracle_wal_copy(&dir, "padding");

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (4),(5)").unwrap();
    drop(pager);

    let length = fs::metadata(wal_path(&copy)).unwrap().len();
    assert_eq!(
        length % 512,
        0,
        "the commit tail should end on a sector boundary (got {length} bytes)"
    );
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,4,5");

    let _ = fs::remove_dir_all(&dir);
}
