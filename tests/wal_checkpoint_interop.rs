//! Interop with a WAL database that was checkpointed with SQLite's PASSIVE
//! checkpoint while a foreign sqlite3 connection (and its `-shm` index) stays
//! alive. rusty-sqlite must read both checkpointed pages and uncheckpointed
//! WAL frames without mutating the foreign `-shm`, and write/checkpoint gates
//! must keep refusing the foreign index.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        pager::Pager,
        record::Value,
        wal::{WALINDEX_OWNER_MAGIC, Wal},
    },
};

const SQLITE3: &str = "./no rust/sqlite3";
const MARKER: &str = "__RUSTY_SQLITE_DONE__";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

struct OracleSession {
    child: Child,
    reader: BufReader<ChildStdout>,
}

impl OracleSession {
    fn spawn(database: &Path) -> Self {
        let mut child = Command::new(SQLITE3)
            .arg(database)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn reference sqlite3");
        let reader = BufReader::new(child.stdout.take().expect("sqlite3 stdout piped"));
        Self { child, reader }
    }

    /// Runs SQL and waits until sqlite3 has answered the trailing marker, so
    /// every statement (and any checkpoint it triggered) is complete.
    fn run(&mut self, sql: &str) -> String {
        let stdin = self.child.stdin.as_mut().expect("sqlite3 stdin piped");
        stdin.write_all(sql.as_bytes()).expect("write sqlite3 SQL");
        if !sql.ends_with('\n') {
            stdin.write_all(b"\n").expect("terminate sqlite3 SQL");
        }
        writeln!(stdin, "SELECT '{MARKER}';").expect("write sqlite3 marker");
        stdin.flush().expect("flush sqlite3 stdin");

        let mut output = String::new();
        loop {
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .expect("read sqlite3 stdout");
            assert!(
                read > 0,
                "sqlite3 exited before answering the marker; captured output: {output:?}"
            );
            if line.trim_end() == MARKER {
                return output;
            }
            output.push_str(&line);
        }
    }
}

impl Drop for OracleSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-wal-checkpoint-interop-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    Fixture {
        db: dir.join("test.db"),
        dir,
    }
}

fn wal_path(database: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", database.display()))
}

fn shm_path(database: &Path) -> PathBuf {
    PathBuf::from(format!("{}-shm", database.display()))
}

fn query_rows(database: &Path, sql: &str) -> Vec<Vec<String>> {
    let mut pager = Pager::open(database).expect("failed to open with rusty-sqlite");
    let results = executor::execute_all(&mut pager, sql).expect("query failed");
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| row.iter().map(Value::to_cli_string).collect())
        .collect()
}

fn sqlite3_query(database: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(database)
        .arg(sql)
        .output()
        .expect("failed to run reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn rows(id: i64, value: &str) -> Vec<String> {
    vec![id.to_string(), value.to_owned()]
}

#[test]
fn passive_checkpoint_then_read_and_uncheckpointed_wal_frames() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let fx = fixture("passive");
    let mut oracle = passive_checkpoint_setup(&fx);
    let (wal_before, shm_before) = insert_uncheckpointed_rows(&fx, &mut oracle);
    assert_foreign_shm_index(&fx, &shm_before);
    assert_readonly_fallback_and_untouched(&fx, &wal_before, &shm_before, oracle);
}

fn passive_checkpoint_setup(fx: &Fixture) -> OracleSession {
    let mut oracle = OracleSession::spawn(&fx.db);
    oracle.run(
        "PRAGMA journal_mode=WAL;\n\
         PRAGMA wal_autocheckpoint=0;\n\
         CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\n\
         INSERT INTO t VALUES (1,'checkpointed'),(2,'checkpointed');\n",
    );
    assert!(wal_path(&fx.db).exists(), "expected sqlite3 -wal");
    assert!(shm_path(&fx.db).exists(), "expected sqlite3 -shm");

    // PASSIVE checkpoints everything it can without blocking readers and
    // without resetting/truncating the WAL.
    let checkpoint = oracle.run("PRAGMA wal_checkpoint(PASSIVE);\n");
    let first_field = checkpoint
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| line.split('|').next())
        .and_then(|field| field.trim().parse::<i64>().ok())
        .unwrap_or_else(|| panic!("unexpected checkpoint output: {checkpoint:?}"));
    assert_eq!(first_field, 0, "PASSIVE checkpoint must not be busy");
    assert!(
        fs::metadata(wal_path(&fx.db)).unwrap().len() > 32,
        "PASSIVE checkpoint leaves WAL frames on disk"
    );

    // Reading right after the checkpoint must see the checkpointed rows and
    // leave the foreign -shm byte-for-byte untouched.
    let shm_before = fs::read(shm_path(&fx.db)).unwrap();
    assert_eq!(
        query_rows(&fx.db, "SELECT id, v FROM t ORDER BY id;"),
        vec![rows(1, "checkpointed"), rows(2, "checkpointed")]
    );
    assert_eq!(
        fs::read(shm_path(&fx.db)).unwrap(),
        shm_before,
        "reading after PASSIVE must not modify the foreign -shm"
    );
    oracle
}

fn insert_uncheckpointed_rows(fx: &Fixture, oracle: &mut OracleSession) -> (Vec<u8>, Vec<u8>) {
    // These rows live only in the WAL (wal_autocheckpoint=0).
    oracle.run("INSERT INTO t VALUES (3,'uncheckpointed'),(4,'uncheckpointed');\n");
    let wal_before = fs::read(wal_path(&fx.db)).unwrap();
    let shm_before = fs::read(shm_path(&fx.db)).unwrap();
    assert!(wal_before.len() > 32, "expected uncheckpointed WAL frames");

    // Prove the main database file alone does not contain the new rows.
    let main_only = fx.dir.join("main-only.db");
    fs::copy(&fx.db, &main_only).unwrap();
    assert_eq!(
        sqlite3_query(
            &main_only,
            "SELECT group_concat(id) FROM (SELECT id FROM t ORDER BY id);"
        )
        .trim(),
        "1,2"
    );
    (wal_before, shm_before)
}

fn assert_foreign_shm_index(fx: &Fixture, shm_before: &Vec<u8>) {
    // A process-local index is rebuilt from the WAL for the foreign -shm; it
    // carries the foreign (non-rusty-sqlite) owner and is never written back.
    let wal = Wal::read(&fx.db, None)
        .expect("read WAL")
        .expect("WAL has committed frames");
    let index = wal
        .index()
        .expect("matching foreign -shm should produce an in-memory index");
    assert_ne!(index.owner(), WALINDEX_OWNER_MAGIC);
    assert_eq!(
        index.header().expect("valid header").mx_frame,
        wal.mx_frame()
    );
    let target = *wal.frame_pages().last().expect("at least one frame");
    let latest = wal
        .frame_pages()
        .iter()
        .rposition(|&page| page == target)
        .expect("target frame") as u32
        + 1;
    assert_eq!(index.lookup(target), Some(latest));
    assert_eq!(&fs::read(shm_path(&fx.db)).unwrap(), shm_before);
}

fn assert_readonly_fallback_and_untouched(
    fx: &Fixture,
    wal_before: &Vec<u8>,
    shm_before: &Vec<u8>,
    oracle: OracleSession,
) {
    // Read-only open sees checkpointed and uncheckpointed rows.
    assert_eq!(
        query_rows(&fx.db, "SELECT id, v FROM t ORDER BY id;"),
        vec![
            rows(1, "checkpointed"),
            rows(2, "checkpointed"),
            rows(3, "uncheckpointed"),
            rows(4, "uncheckpointed"),
        ]
    );

    // open_rw falls back to a read-only process-local view: reads work, but
    // writes and checkpoints are refused and the foreign -shm stays intact.
    let mut pager =
        Pager::open_rw(&fx.db).expect("open_rw should fall back to read-only for foreign -shm");
    let results = executor::execute_all(&mut pager, "SELECT id, v FROM t ORDER BY id;")
        .expect("read through read-only fallback");
    let observed: Vec<Vec<String>> = results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| row.iter().map(Value::to_cli_string).collect())
        .collect();
    assert_eq!(
        observed,
        vec![
            rows(1, "checkpointed"),
            rows(2, "checkpointed"),
            rows(3, "uncheckpointed"),
            rows(4, "uncheckpointed"),
        ]
    );

    let write = executor::execute_all(&mut pager, "INSERT INTO t VALUES (99,'blocked');");
    assert!(
        write.is_err(),
        "writing through a foreign -shm must be refused"
    );
    let checkpoint = pager.checkpoint();
    assert!(
        matches!(checkpoint, Err(Error::Unsupported(_))),
        "checkpointing through a foreign -shm must be refused, got {checkpoint:?}"
    );
    drop(pager);

    assert_eq!(
        &fs::read(shm_path(&fx.db)).unwrap(),
        shm_before,
        "rusty-sqlite must not claim or modify the foreign -shm"
    );
    assert_eq!(
        &fs::read(wal_path(&fx.db)).unwrap(),
        wal_before,
        "rusty-sqlite read-only access must not modify the WAL"
    );

    drop(oracle);
}

#[test]
fn snapshot_with_foreign_shm_rebuilds_index_and_refuses_writes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let fx = fixture("snapshot");
    let mut oracle = OracleSession::spawn(&fx.db);
    oracle.run(
        "PRAGMA journal_mode=WAL;\n\
         PRAGMA wal_autocheckpoint=0;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n",
    );

    // Copy a consistent db+WAL+shm snapshot while sqlite3 is idle.
    let snapshot = fx.dir.join("snapshot.db");
    for (from, to) in [
        (fx.db.clone(), snapshot.clone()),
        (wal_path(&fx.db), wal_path(&snapshot)),
        (shm_path(&fx.db), shm_path(&snapshot)),
    ] {
        fs::copy(from, to).unwrap();
    }
    drop(oracle);

    let shm_before = fs::read(shm_path(&snapshot)).unwrap();
    let wal_before = fs::read(wal_path(&snapshot)).unwrap();

    // The copied -shm is a valid SQLite (foreign) index.
    let on_disk = rusty_sqlite::storage::wal::WalIndex::read(&snapshot, 0)
        .unwrap()
        .expect("snapshot -shm");
    assert!(on_disk.header().is_some());
    assert_ne!(on_disk.owner(), WALINDEX_OWNER_MAGIC);

    // Reading rebuilds an in-memory index without trusting or writing the
    // foreign one.
    let wal = Wal::read(&snapshot, None).unwrap().expect("WAL frames");
    assert_ne!(
        wal.index().expect("in-memory index").owner(),
        WALINDEX_OWNER_MAGIC
    );
    assert_eq!(
        query_rows(&snapshot, "SELECT x FROM t ORDER BY x;"),
        vec![
            vec!["1".to_owned()],
            vec!["2".to_owned()],
            vec!["3".to_owned()]
        ]
    );

    // open_rw is read-only for a foreign index; writes and checkpoints are
    // refused instead of taking over or rewriting the foreign -shm.
    let mut pager = Pager::open_rw(&snapshot).expect("fallback to read-only");
    let write = executor::execute_all(&mut pager, "INSERT INTO t VALUES (4);");
    assert!(write.is_err(), "write through foreign -shm must fail");
    match pager.checkpoint() {
        Err(Error::Unsupported(message)) => {
            assert!(
                message.contains("read-only"),
                "unexpected checkpoint refusal: {message}"
            );
        }
        other => panic!("expected read-only checkpoint refusal, got {other:?}"),
    }
    drop(pager);

    assert_eq!(
        fs::read(shm_path(&snapshot)).unwrap(),
        shm_before,
        "snapshot foreign -shm must be unchanged"
    );
    assert_eq!(
        fs::read(wal_path(&snapshot)).unwrap(),
        wal_before,
        "snapshot WAL must be unchanged"
    );
}
