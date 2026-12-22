//! Hot-journal recovery tests: a journal left behind by an uncommitted
//! writer is replayed when the database is reopened.

use std::{
    ffi::OsString,
    fs,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";
/// Bytes in the rollback journal header (one sector).
const JOURNAL_HEADER: u64 = 512;

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-journal-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn journal_path(db: &Path) -> PathBuf {
    let mut name = OsString::from(db.as_os_str());
    name.push("-journal");
    PathBuf::from(name)
}

fn cleanup(db: &Path) {
    if let Some(dir) = db.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Runs SQL through the rusty-sqlite CLI, the same way a user would.
fn cli(db: &Path, sql: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(db)
        .args(sql)
        .output()
        .expect("failed to run the rusty-sqlite CLI");
    assert!(
        output.status.success(),
        "rusty-sqlite failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn db_page_size(db: &Path) -> u64 {
    let header = fs::read(db).expect("database is readable");
    let raw = u16::from_be_bytes([header[16], header[17]]);
    // A stored page size of 1 means 65536.
    if raw == 1 { 65536 } else { u64::from(raw) }
}

/// Waits until the writer has appended at least one whole journal record and
/// the file has stopped growing, so the copy is a complete snapshot.
fn wait_for_hot_journal(journal: &Path, page_size: u64) {
    let minimum = JOURNAL_HEADER + 4 + page_size + 4;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_len = 0;
    let mut stable_since = Instant::now();
    loop {
        let len = fs::metadata(journal).map_or(0, |metadata| metadata.len());
        if len != last_len {
            last_len = len;
            stable_since = Instant::now();
        }
        if len >= minimum && stable_since.elapsed() >= Duration::from_millis(50) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the hot journal"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Builds a database with committed rows, then copies it together with the
/// hot journal of an uncommitted transaction. The copy looks like a crashed
/// writer left it: the transaction never committed.
fn capture_hot_journal(name: &str) -> PathBuf {
    let source = temp_db(name);
    let _ = fs::remove_file(&source);
    cli(
        &source,
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)",
            "INSERT INTO t(name) VALUES ('one'), ('two'), ('three')",
        ],
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&source)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn the rusty-sqlite CLI");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(b"BEGIN;\nINSERT INTO t(name) VALUES ('uncommitted');\n")
        .unwrap();
    stdin.flush().unwrap();

    let journal = journal_path(&source);
    wait_for_hot_journal(&journal, db_page_size(&source));

    let copy = source.with_file_name(format!("{name}-copy.db"));
    fs::copy(&source, &copy).unwrap();
    fs::copy(&journal, journal_path(&copy)).unwrap();

    stdin.write_all(b"ROLLBACK;\n.quit\n").unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "rusty-sqlite failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    copy
}

fn rows(pager: &mut Pager, sql: &str) -> Vec<String> {
    executor::execute(pager, sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn base_rows() -> Vec<String> {
    vec!["1|one".to_owned(), "2|two".to_owned(), "3|three".to_owned()]
}

fn patch_journal_original_pages(journal: &Path, pages: u32) {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(journal)
        .unwrap();
    file.seek(SeekFrom::Start(16)).unwrap();
    file.write_all(&pages.to_be_bytes()).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn hot_journal_is_replayed_on_open_rw() {
    let db = capture_hot_journal("replay");
    let journal = journal_path(&db);
    assert!(journal.exists(), "the captured journal should be hot");

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows(),
        "the uncommitted row must be rolled back"
    );
    drop(pager);

    assert!(!journal.exists(), "recovery should delete the journal");
    if oracle_available() {
        assert_eq!(
            sqlite3(&db, "SELECT * FROM t ORDER BY rowid;").trim(),
            "1|one\n2|two\n3|three"
        );
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn read_only_open_refuses_a_hot_journal() {
    let db = capture_hot_journal("readonly");
    let journal = journal_path(&db);
    let db_before = fs::read(&db).unwrap();
    let journal_before = fs::read(&journal).unwrap();

    let Err(err) = Pager::open(&db) else {
        panic!("read-only open should refuse a hot journal");
    };
    assert!(
        matches!(&err, Error::Unsupported(_)),
        "unexpected error: {err}"
    );

    assert_eq!(
        fs::read(&db).unwrap(),
        db_before,
        "the database must be untouched"
    );
    assert_eq!(
        fs::read(&journal).unwrap(),
        journal_before,
        "the journal must be untouched"
    );
    cleanup(&db);
}

#[test]
fn invalid_journal_is_discarded() {
    let db = capture_hot_journal("stale");
    let journal = journal_path(&db);
    let length = usize::try_from(fs::metadata(&journal).unwrap().len()).unwrap();
    fs::write(&journal, vec![0xAB_u8; length]).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );
    drop(pager);

    assert!(!journal.exists(), "a stale journal should be deleted");
    if oracle_available() {
        assert_eq!(
            sqlite3(&db, "SELECT * FROM t ORDER BY rowid;").trim(),
            "1|one\n2|two\n3|three"
        );
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn journal_cannot_grow_the_database() {
    let db = capture_hot_journal("clamp");
    let journal = journal_path(&db);
    let page_size = db_page_size(&db);
    let file_pages = fs::metadata(&db).unwrap().len() / page_size;
    let bogus_pages = u32::try_from(file_pages).unwrap().checked_add(37).unwrap();
    patch_journal_original_pages(&journal, bogus_pages);

    let before = fs::read(&db).unwrap();
    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );
    drop(pager);

    assert_eq!(
        fs::read(&db).unwrap(),
        before,
        "recovery must not grow or zero-fill the database"
    );
    assert!(!journal.exists());
    if oracle_available() {
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn writes_commit_after_recovery() {
    let db = capture_hot_journal("after");
    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );

    executor::execute(&mut pager, "INSERT INTO t(name) VALUES ('after')").unwrap();
    let mut expected = base_rows();
    expected.push("4|after".to_owned());
    assert_eq!(rows(&mut pager, "SELECT * FROM t ORDER BY rowid"), expected);
    drop(pager);

    if oracle_available() {
        assert_eq!(
            sqlite3(&db, "SELECT * FROM t ORDER BY rowid;").trim(),
            "1|one\n2|two\n3|three\n4|after"
        );
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}
