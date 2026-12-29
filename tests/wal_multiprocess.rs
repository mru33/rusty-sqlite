//! Multi-process locking and WAL coordination.
//!
//! Real child processes exercise what a single-process test cannot: the
//! operating system's whole-file locks (shared readers, one WAL writer),
//! lock release when a process is killed, and checkpoint coordination through
//! the `-shm` index. Mixing with the reference `sqlite3` is deliberately not
//! tested: its byte-range locks do not interact with whole-file locks (see
//! `src/storage/vfs/locking.rs`).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        pager::{Header, Pager},
        record::Value,
        vfs::LockConfig,
        wal::{self, Wal, WalIndex},
    },
};

const BIN: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const WAIT: Duration = Duration::from_secs(10);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-multiprocess-{}-{tag}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Creates a database with `t(x)` holding 1, 2 and 3, then moves its pages
/// into a WAL so every later open takes the WAL path.
fn wal_database(dir: &Path) -> PathBuf {
    let database = dir.join("test.db");
    {
        let mut pager = Pager::open_or_create(&database).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(x INTEGER)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1),(2),(3)").unwrap();
    }
    let bytes = fs::read(&database).unwrap();
    let header = Header::parse(&bytes[..100]).unwrap();
    let page_size = header.page_size as usize;
    let pages = bytes.len() / page_size;
    let frames: Vec<(u32, Vec<u8>)> = (1..=pages as u32)
        .map(|pgno| {
            let start = (pgno as usize - 1) * page_size;
            (pgno, bytes[start..start + page_size].to_vec())
        })
        .collect();
    Wal::empty(header.page_size)
        .append(&database, &frames, pages as u32)
        .unwrap();
    database
}

/// All `t.x` values through a fresh read-only connection.
fn values(database: &Path) -> Vec<i64> {
    let mut pager = Pager::open(database).unwrap();
    let result = executor::execute(&mut pager, "SELECT x FROM t ORDER BY x").unwrap();
    result
        .rows
        .into_iter()
        .map(|row| match row[0] {
            Value::Integer(value) => value,
            ref other => panic!("unexpected value {other:?}"),
        })
        .collect()
}

fn wait_for_values(database: &Path, expected: &[i64]) {
    let deadline = Instant::now() + WAIT;
    loop {
        let current = values(database);
        if current == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected:?}, saw {current:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// A CLI process reading SQL from stdin, so the test controls when it exits
/// (and therefore when it releases its locks).
struct Shell {
    child: Child,
}

impl Shell {
    fn spawn(database: &Path) -> Self {
        let child = Command::new(BIN)
            .arg(database)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn the CLI");
        Self { child }
    }

    fn send(&mut self, sql: &str) {
        let stdin = self.child.stdin.as_mut().expect("stdin is piped");
        stdin.write_all(sql.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn finish(&mut self) {
        drop(self.child.stdin.take());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "CLI failed with {status}");
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs one SQL argument in a separate CLI process and returns its stdout.
fn run_sql(database: &Path, sql: &str) -> String {
    let output = Command::new(BIN)
        .arg(database)
        .arg(sql)
        .output()
        .expect("failed to run the CLI");
    assert!(
        output.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn readers_continue_while_a_writer_holds_the_wal() {
    let dir = temp_dir("reader-writer");
    let database = wal_database(&dir);

    let mut writer = Shell::spawn(&database);
    writer.send("INSERT INTO t VALUES (4);\n");
    wait_for_values(&database, &[1, 2, 3, 4]);

    // The writer still holds its exclusive WAL lock while this read-only
    // connection opens a snapshot and reads it.
    assert_eq!(values(&database), [1, 2, 3, 4]);

    writer.send("INSERT INTO t VALUES (5);\n");
    wait_for_values(&database, &[1, 2, 3, 4, 5]);
    writer.finish();

    assert_eq!(values(&database), [1, 2, 3, 4, 5]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_second_writer_waits_for_the_first() {
    let dir = temp_dir("writer-writer");
    let database = wal_database(&dir);

    let mut first = Shell::spawn(&database);
    first.send("INSERT INTO t VALUES (10);\n");
    wait_for_values(&database, &[1, 2, 3, 10]);

    let mut second = Command::new(BIN)
        .arg(&database)
        .arg("INSERT INTO t VALUES (11);")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(
        second.try_wait().unwrap().is_none(),
        "the second writer must block on the WAL writer lock"
    );

    first.finish();

    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = second.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the second writer never got the lock"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success());

    assert_eq!(values(&database), [1, 2, 3, 10, 11]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_writers_serialize_and_readers_see_stable_snapshots() {
    let dir = temp_dir("stress");
    let database = wal_database(&dir);

    let batch = |start: i64, count: i64| {
        (start..start + count)
            .map(|value| format!("INSERT INTO t VALUES ({value});"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut first = Command::new(BIN)
        .arg(&database)
        .arg(batch(100, 40))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut second = Command::new(BIN)
        .arg(&database)
        .arg(batch(200, 40))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Read snapshots while both writers are alive: rows only ever grow, and
    // no snapshot is torn even though the second writer is blocked.
    let deadline = Instant::now() + WAIT;
    let mut seen = 3;
    while first.try_wait().unwrap().is_none() || second.try_wait().unwrap().is_none() {
        let current = values(&database);
        assert!(
            current.len() >= seen,
            "a snapshot lost committed rows: {} < {seen}",
            current.len()
        );
        seen = current.len();
        assert!(Instant::now() < deadline, "writers did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());

    let final_values = values(&database);
    assert_eq!(final_values.len(), 3 + 80);
    for expected in (100..140).chain(200..240) {
        assert!(
            final_values.contains(&expected),
            "missing {expected}: {final_values:?}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_second_wal_writer_honours_the_busy_timeout() {
    let dir = temp_dir("wal-busy");
    let database = wal_database(&dir);
    let first = Pager::open_rw(&database).unwrap();

    let mut config = LockConfig::default();
    config.set_busy_timeout_millis(50);
    let start = Instant::now();
    let Err(err) = Pager::open_rw_with_config(&database, config) else {
        panic!("the second WAL writer must not get the lock");
    };
    let elapsed = start.elapsed();
    assert!(
        matches!(&err, Error::Message(message) if message == "database is locked"),
        "unexpected error: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(45),
        "the busy timeout returned too early: {elapsed:?}"
    );

    drop(first);
    Pager::open_rw(&database).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_killed_writer_releases_its_locks() {
    let dir = temp_dir("kill");
    let database = wal_database(&dir);

    let mut writer = Shell::spawn(&database);
    writer.send("INSERT INTO t VALUES (12);\n");
    wait_for_values(&database, &[1, 2, 3, 12]);

    // SIGKILL: no destructor runs, only the operating system releases locks.
    writer.child.kill().unwrap();
    writer.child.wait().unwrap();

    // A new writer gets the WAL lock and recovers any partial tail.
    let output = run_sql(&database, "INSERT INTO t VALUES (13);");
    assert!(output.is_empty(), "unexpected output: {output}");
    assert_eq!(values(&database), [1, 2, 3, 12, 13]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_reports_busy_while_a_reader_is_open() {
    let dir = temp_dir("checkpoint-busy");
    let database = wal_database(&dir);

    // A read-only connection holds the shared database lock for its whole
    // lifetime, which the checkpoint's exclusive upgrade cannot pass.
    let reader = Pager::open(&database).unwrap();
    let busy = run_sql(&database, "PRAGMA wal_checkpoint;");
    assert!(
        busy.starts_with("1|"),
        "checkpoint should report busy, got {busy:?}"
    );
    assert!(fs::metadata(wal::wal_path(&database)).unwrap().len() > 0);
    drop(reader);

    let done = run_sql(&database, "PRAGMA wal_checkpoint;");
    assert!(
        done.starts_with("0|"),
        "checkpoint should succeed after the reader closed, got {done:?}"
    );
    assert_eq!(fs::metadata(wal::wal_path(&database)).unwrap().len(), 0);
    assert_eq!(values(&database), [1, 2, 3]);
    let _ = fs::remove_dir_all(&dir);
}

/// Runs the reference shell, when it is present.
fn sqlite3(database: &Path, sql: &str) -> Option<String> {
    let oracle = Path::new("no rust/sqlite3");
    if !oracle.exists() {
        return None;
    }
    let output = Command::new(oracle)
        .arg(database)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(String::from_utf8(output.stdout).unwrap())
}

#[test]
fn sqlite3_reads_the_database_after_our_writers_exit() {
    let dir = temp_dir("oracle-read");
    let database = wal_database(&dir);
    run_sql(&database, "INSERT INTO t VALUES (40);");

    // Our `-shm` header deliberately fails SQLite's checksum, so SQLite must
    // treat it as invalid and recover rather than trusting it.
    let Some(output) = sqlite3(
        &database,
        "PRAGMA integrity_check; SELECT group_concat(x) FROM (SELECT x FROM t ORDER BY x);",
    ) else {
        let _ = fs::remove_dir_all(&dir);
        return;
    };
    let mut lines = output.lines();
    assert_eq!(lines.next(), Some("ok"));
    assert_eq!(lines.next(), Some("1,2,3,40"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_unowned_but_matching_index_falls_back_to_read_only() {
    let dir = temp_dir("unowned-index");
    let database = wal_database(&dir);

    // A SQLite-style index with no ownership marker, even one that exactly
    // matches the log: it could be live, so a writer must not take it over.
    let log = Wal::read(&database, None).unwrap().unwrap();
    WalIndex::recovered(&log).write(&database).unwrap();
    let shm = wal::shm_path(&database);
    let shm_before = fs::read(&shm).unwrap();

    // open_rw falls back to a read-only process-local view instead of
    // claiming an index it does not own.
    let mut pager = Pager::open_rw(&database)
        .expect("open_rw should fall back to read-only for an unowned -shm");
    assert!(
        !pager.is_writable(),
        "an unowned -shm must force read-only mode"
    );
    let observed: Vec<i64> = executor::execute(&mut pager, "SELECT x FROM t ORDER BY x")
        .unwrap()
        .rows
        .into_iter()
        .map(|row| match row[0] {
            Value::Integer(value) => value,
            ref other => panic!("unexpected value {other:?}"),
        })
        .collect();
    assert_eq!(observed, [1, 2, 3]);

    // Writing through the fallback is refused and leaves the index untouched.
    let write = executor::execute(&mut pager, "INSERT INTO t VALUES (4)");
    assert!(
        matches!(&write, Err(Error::Message(message)) if message == "attempt to write a readonly database"),
        "a writer must not take over an index it does not own: {write:?}"
    );
    drop(pager);
    assert_eq!(
        fs::read(&shm).unwrap(),
        shm_before,
        "the unowned -shm must not be modified"
    );

    // A read-only connection still ignores the index and reads the WAL.
    assert_eq!(values(&database), [1, 2, 3]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_owned_index_is_recovered_by_the_next_writer() {
    let dir = temp_dir("stale-index");
    let database = wal_database(&dir);

    // A writer creates and claims the index.
    run_sql(&database, "INSERT INTO t VALUES (30);");

    // Simulate a crash between appending to the log and publishing the
    // index: append a committed duplicate of page 2 directly, leaving the
    // `-shm` file one generation behind.
    let mut log = Wal::open_for_write(&database, None).unwrap().unwrap();
    let page_two = log.page(2).expect("database has a second page").to_vec();
    let db_size = log.db_size();
    log.append(&database, &[(2, page_two)], db_size).unwrap();
    drop(log);
    let current = Wal::read(&database, None).unwrap().unwrap();
    let stale = WalIndex::read(&database, current.page_size())
        .unwrap()
        .unwrap();
    assert!(!stale.matches_wal(&current));

    // The next writer recognizes the ownership marker, rebuilds the index
    // from the log and commits normally.
    run_sql(&database, "INSERT INTO t VALUES (31);");
    assert_eq!(values(&database), [1, 2, 3, 30, 31]);

    let log = Wal::read(&database, None).unwrap().unwrap();
    let index = WalIndex::read(&database, log.page_size()).unwrap().unwrap();
    assert_eq!(index.owner(), wal::WALINDEX_OWNER_MAGIC);
    assert!(index.matches_wal(&log));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_shared_index_follows_writes_from_several_processes() {
    let dir = temp_dir("index");
    let database = wal_database(&dir);

    for value in 20..24 {
        run_sql(&database, &format!("INSERT INTO t VALUES ({value});"));
    }
    assert_eq!(values(&database), [1, 2, 3, 20, 21, 22, 23]);

    let log = Wal::read(&database, None).unwrap().unwrap();
    let index = WalIndex::read(&database, log.page_size())
        .unwrap()
        .expect("a writer maintains the shared index");
    assert_eq!(index.owner(), wal::WALINDEX_OWNER_MAGIC);
    assert!(
        index.matches_wal(&log),
        "the shared index must describe the committed log"
    );
    for frame in 1..=log.mx_frame() {
        assert_eq!(
            index.frame_page(frame),
            Some(log.frame_pages()[frame as usize - 1])
        );
    }
    let _ = fs::remove_dir_all(&dir);
}
