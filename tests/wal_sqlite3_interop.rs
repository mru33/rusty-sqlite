//! Read-only interop with a WAL database produced by the reference `sqlite3`.
//!
//! rusty-sqlite cannot take SQLite's fcntl byte-range WAL locks (no `unsafe`
//! FFI), so it must not pretend to coordinate writes with a live sqlite3
//! process. This test covers the safe slice we can support without unsafe:
//! reading committed WAL frames left behind by sqlite3, and refusing to open
//! read-write when a foreign `-shm` index is present.

use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::{error::Error, exec::executor, storage::pager::Pager, storage::record::Value};

const ORACLE: &str = "./no rust/sqlite3";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-sqlite3-interop-{}-{tag}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn wait_for_wal(database: &PathBuf) {
    let wal = database.with_extension("db-wal");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !wal.exists() {
        assert!(Instant::now() < deadline, "oracle did not create a WAL");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn reads_committed_frames_from_sqlite3_wal_and_refuses_foreign_shm_write() {
    let dir = temp_dir("read");
    let database = dir.join("test.db");

    // Keep sqlite3 alive with an uncommitted write so the WAL and foreign -shm
    // remain on disk after we kill it.
    let mut child = Command::new(ORACLE)
        .arg(&database)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn reference sqlite3");
    {
        let stdin = child.stdin.as_mut().expect("stdin piped");
        use std::io::Write;
        stdin
            .write_all(
                b"PRAGMA journal_mode=WAL;\n\
                  PRAGMA wal_autocheckpoint=0;\n\
                  CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\n\
                  INSERT INTO t VALUES(1,'hello');\n\
                  INSERT INTO t VALUES(2,'world');\n\
                  BEGIN;\n\
                  INSERT INTO t VALUES(3,'uncommitted');\n",
            )
            .unwrap();
        stdin.flush().unwrap();
    }
    wait_for_wal(&database);
    // Give sqlite3 a moment to flush the uncommitted frame.
    thread::sleep(Duration::from_millis(100));
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        database.with_extension("db-wal").exists(),
        "expected a leftover WAL file"
    );
    assert!(
        database.with_extension("db-shm").exists(),
        "expected a leftover foreign -shm file"
    );

    // Read-only: committed WAL frames must be visible; the uncommitted row must not.
    let mut pager = Pager::open(&database).expect("read-only open should read WAL frames");
    let result = executor::execute(&mut pager, "SELECT id, v FROM t ORDER BY id").unwrap();
    let rows: Vec<(i64, String)> = result
        .rows
        .into_iter()
        .map(|row| match (&row[0], &row[1]) {
            (Value::Integer(id), Value::Text(v)) => (*id, v.clone()),
            other => panic!("unexpected row {other:?}"),
        })
        .collect();
    assert_eq!(rows, vec![(1, "hello".to_owned()), (2, "world".to_owned())]);

    // Read-write: refuse before taking locks because the -shm belongs to
    // sqlite3's locking protocol, which we cannot participate in safely.
    let err = match Pager::open_rw(&database) {
        Ok(_) => panic!("rw open must refuse a foreign WAL -shm"),
        Err(err) => err,
    };
    assert!(
        matches!(err, Error::Unsupported(msg) if msg.contains("foreign") || msg.contains("not written by rusty-sqlite")),
        "unexpected error: {err:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
