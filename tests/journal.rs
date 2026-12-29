//! Hot-journal recovery tests: a journal left behind by an uncommitted
//! writer is replayed when the database is reopened.

// Test-only style lints: the crash-simulation helpers reuse `pages`/`pager`
// names and open some pagers without mutating them.
#![allow(clippy::similar_names)]
#![allow(unused_mut)]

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

// --- Hand-built journals ---------------------------------------------------
//
// The tests below construct journal files byte by byte so a crash can be
// simulated at any stage: a torn header, a torn record, a bad checksum, a
// spilled second header, and so on. The format is SQLite's rollback-journal
// format and the checksum is the same one the pager writes.

const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
const SECTOR: u32 = 512;
/// The sector size the engine writes its own journal header with.
const ENGINE_SECTOR: u32 = 4096;

/// SQLite's journal checksum over one page.
fn journal_checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut sum = nonce;
    let mut offset = page.len();
    while offset > 200 {
        offset -= 200;
        sum = sum.wrapping_add(u32::from(page[offset]));
    }
    sum
}

fn page_size_of(db: &[u8]) -> u32 {
    let raw = u16::from_be_bytes([db[16], db[17]]);
    if raw == 1 { 65536 } else { u32::from(raw) }
}

fn page_of(db: &[u8], page_size: u32, page_number: u32) -> Vec<u8> {
    let start = usize::try_from((page_number - 1) * page_size).unwrap();
    db[start..start + page_size as usize].to_vec()
}

struct Record {
    page_number: u32,
    page: Vec<u8>,
    /// Overrides the computed checksum when set (to simulate corruption).
    checksum: Option<u32>,
}

impl Record {
    fn original(db: &[u8], page_size: u32, page_number: u32) -> Self {
        Self {
            page_number,
            page: page_of(db, page_size, page_number),
            checksum: None,
        }
    }
}

/// Builds one journal chunk: a header sector followed by page records.
fn build_chunk(
    page_size: u32,
    original_pages: u32,
    nonce: u32,
    n_rec_field: u32,
    records: &[Record],
    sector_size: u32,
) -> Vec<u8> {
    let mut journal = vec![0u8; sector_size as usize];
    journal[0..8].copy_from_slice(&MAGIC);
    journal[8..12].copy_from_slice(&n_rec_field.to_be_bytes());
    journal[12..16].copy_from_slice(&nonce.to_be_bytes());
    journal[16..20].copy_from_slice(&original_pages.to_be_bytes());
    journal[20..24].copy_from_slice(&sector_size.to_be_bytes());
    journal[24..28].copy_from_slice(&page_size.to_be_bytes());
    for record in records {
        journal.extend_from_slice(&record.page_number.to_be_bytes());
        journal.extend_from_slice(&record.page);
        let checksum = record
            .checksum
            .unwrap_or_else(|| journal_checksum(nonce, &record.page));
        journal.extend_from_slice(&checksum.to_be_bytes());
    }
    journal
}

fn build_journal(
    page_size: u32,
    original_pages: u32,
    nonce: u32,
    n_rec_field: u32,
    records: &[Record],
) -> Vec<u8> {
    build_chunk(
        page_size,
        original_pages,
        nonce,
        n_rec_field,
        records,
        SECTOR,
    )
}

/// Creates a small database through the pager and returns its bytes.
fn make_snapshot(name: &str) -> (PathBuf, Vec<u8>) {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t(name) VALUES ('one'), ('two'), ('three')",
        )
        .unwrap();
        // An index gives the fixture a third page, which the hand-built
        // journal tests reference.
        executor::execute(&mut pager, "CREATE INDEX t_name ON t(name)").unwrap();
    }
    let bytes = fs::read(&db).unwrap();
    assert!(
        bytes.len() >= 3 * page_size_of(&bytes) as usize,
        "the fixture needs at least three pages"
    );
    (db, bytes)
}

fn original_pages(db: &[u8]) -> u32 {
    u32::try_from(db.len()).unwrap() / page_size_of(db)
}

fn write_journal(db: &Path, journal: &[u8]) {
    fs::write(journal_path(db), journal).unwrap();
}

fn oracle_rows(db: &Path, sql: &str) -> String {
    sqlite3(db, sql).trim().to_owned()
}

fn assert_oracle_integrity(db: &Path) {
    if oracle_available() {
        assert_eq!(
            oracle_rows(db, "PRAGMA integrity_check;"),
            "ok",
            "the recovered file must pass the reference integrity check"
        );
    }
}

#[test]
fn partial_database_write_is_rolled_back() {
    let (db, snapshot) = make_snapshot("partial");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let nonce = 0x1234_5678;
    let records: Vec<Record> = (1..=pages)
        .map(|page| Record::original(&snapshot, page_size, page))
        .collect();
    write_journal(
        &db,
        &build_journal(page_size, pages, nonce, pages, &records),
    );

    // A crashed writer: page 2 overwritten and two junk pages appended.
    let mut damaged = snapshot.clone();
    let start = page_size as usize;
    damaged[start..start + page_size as usize].fill(0xEE);
    damaged.extend(std::iter::repeat_n(0xAB, page_size as usize * 2));
    fs::write(&db, &damaged).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );
    drop(pager);

    assert_eq!(
        fs::read(&db).unwrap(),
        snapshot,
        "recovery restores the original file exactly"
    );
    assert!(!journal_path(&db).exists());
    assert_oracle_integrity(&db);
    cleanup(&db);
}

#[test]
fn unknown_record_count_replays_complete_records() {
    let (db, snapshot) = make_snapshot("unknown-nrec");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let nonce = 0x0BAD_F00D;
    let records: Vec<Record> = (2..=pages)
        .map(|page| Record::original(&snapshot, page_size, page))
        .collect();
    let mut journal = build_journal(page_size, pages, nonce, u32::MAX, &records);
    // A torn trailing record: page number plus half a page.
    journal.extend_from_slice(&1u32.to_be_bytes());
    journal.extend(std::iter::repeat_n(0u8, page_size as usize / 2));
    write_journal(&db, &journal);

    let mut damaged = snapshot.clone();
    let start = page_size as usize;
    damaged[start..start + page_size as usize].fill(0xEE);
    fs::write(&db, &damaged).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );
    drop(pager);

    assert_eq!(fs::read(&db).unwrap(), snapshot);
    assert!(!journal_path(&db).exists());
    assert_oracle_integrity(&db);
    cleanup(&db);
}

#[test]
fn checksum_mismatch_prevents_rollback() {
    let (db, _) = make_snapshot("checksum");
    let page_size = db_page_size(&db);

    // Capture the journal of an uncommitted update, then commit it.
    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    executor::execute(&mut pager, "UPDATE t SET name='ONE' WHERE id=1").unwrap();
    let mut journal = fs::read(journal_path(&db)).unwrap();
    executor::execute(&mut pager, "COMMIT").unwrap();
    drop(pager);
    assert_eq!(oracle_rows(&db, "SELECT name FROM t WHERE id=1;"), "ONE");

    // Flip a byte of the first record's checksum.
    let checksum_offset = ENGINE_SECTOR as usize + 4 + page_size as usize;
    journal[checksum_offset] ^= 0xFF;
    write_journal(&db, &journal);

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT name FROM t WHERE id=1"),
        vec!["ONE".to_owned()]
    );
    drop(pager);
    assert!(!journal_path(&db).exists());
    assert_oracle_integrity(&db);

    // Control: the untouched journal does roll the update back.
    let unmodified = {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "UPDATE t SET name='TWO' WHERE id=2").unwrap();
        let bytes = fs::read(journal_path(&db)).unwrap();
        executor::execute(&mut pager, "COMMIT").unwrap();
        bytes
    };
    write_journal(&db, &unmodified);
    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT name FROM t WHERE id=2"),
        vec!["two".to_owned()]
    );
    drop(pager);
    assert_oracle_integrity(&db);
    cleanup(&db);
}

#[test]
fn torn_and_invalid_headers_are_discarded() {
    let (db, snapshot) = make_snapshot("torn-header");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let full = build_journal(page_size, pages, 7, u32::MAX, &[]);

    for length in [1usize, 8, 27, 28, 100, 511, 512] {
        fs::write(&db, &snapshot).unwrap();
        fs::write(journal_path(&db), &full[..length]).unwrap();
        let pager = Pager::open_rw(&db).unwrap();
        let _ = pager.db_size_pages();
        drop(pager);
        assert_eq!(fs::read(&db).unwrap(), snapshot, "length {length}");
        assert!(!journal_path(&db).exists(), "length {length}");
    }

    // A full sector of garbage is discarded too.
    fs::write(&db, &snapshot).unwrap();
    fs::write(journal_path(&db), vec![0xAB; 600]).unwrap();
    let pager = Pager::open_rw(&db).unwrap();
    let _ = pager.db_size_pages();
    drop(pager);
    assert_eq!(fs::read(&db).unwrap(), snapshot);
    assert!(!journal_path(&db).exists());

    // A header with an impossible page size is not replayed.
    let mut damaged = snapshot.clone();
    let start = page_size as usize;
    damaged[start..start + page_size as usize].fill(0xEE);
    fs::write(&db, &damaged).unwrap();
    let mut journal = build_journal(
        page_size,
        pages,
        7,
        1,
        &[Record::original(&snapshot, page_size, 2)],
    );
    journal[24..28].copy_from_slice(&100u32.to_be_bytes());
    write_journal(&db, &journal);
    let pager = Pager::open_rw(&db).unwrap();
    let _ = pager.db_size_pages();
    drop(pager);
    assert_eq!(
        fs::read(&db).unwrap(),
        damaged,
        "the database is left alone"
    );
    assert!(!journal_path(&db).exists());
    cleanup(&db);
}

#[test]
fn page_size_mismatch_is_discarded() {
    let (db, snapshot) = make_snapshot("page-size-mismatch");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let mut damaged = snapshot.clone();
    let start = page_size as usize;
    damaged[start..start + page_size as usize].fill(0xEE);
    fs::write(&db, &damaged).unwrap();

    let mut journal = build_journal(
        page_size,
        pages,
        11,
        1,
        &[Record::original(&snapshot, page_size, 2)],
    );
    journal[24..28].copy_from_slice(&1024u32.to_be_bytes());
    write_journal(&db, &journal);

    let pager = Pager::open_rw(&db).unwrap();
    let _ = pager.db_size_pages();
    drop(pager);
    assert_eq!(fs::read(&db).unwrap(), damaged);
    assert!(!journal_path(&db).exists());
    cleanup(&db);
}

#[test]
fn sector_size_from_the_header_is_honoured() {
    let (db, snapshot) = make_snapshot("sector-size");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let sector = 1024u32;
    let records = [Record::original(&snapshot, page_size, 2)];
    write_journal(&db, &build_chunk(page_size, pages, 99, 1, &records, sector));

    let mut damaged = snapshot.clone();
    let start = page_size as usize;
    damaged[start..start + page_size as usize].fill(0xEE);
    fs::write(&db, &damaged).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );
    drop(pager);
    assert_eq!(fs::read(&db).unwrap(), snapshot);
    assert_oracle_integrity(&db);
    cleanup(&db);
}

#[test]
fn nrec_limits_the_records_replayed() {
    let (db, snapshot) = make_snapshot("nrec-limit");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let records = [
        Record::original(&snapshot, page_size, 2),
        Record::original(&snapshot, page_size, 3),
    ];
    // Claim only one record even though two are present.
    write_journal(&db, &build_journal(page_size, pages, 5, 1, &records));

    let mut damaged = snapshot.clone();
    for page in [2u32, 3] {
        let start = (page as usize - 1) * page_size as usize;
        damaged[start..start + page_size as usize].fill(0xEE);
    }
    fs::write(&db, &damaged).unwrap();

    let pager = Pager::open_rw(&db).unwrap();
    let _ = pager.db_size_pages();
    drop(pager);

    let recovered = fs::read(&db).unwrap();
    assert_eq!(
        page_of(&recovered, page_size, 2),
        page_of(&snapshot, page_size, 2),
        "the first record is replayed"
    );
    assert_eq!(
        page_of(&recovered, page_size, 3),
        page_of(&damaged, page_size, 3),
        "records past nRec are ignored"
    );
    cleanup(&db);
}

#[test]
fn illegal_page_number_stops_replay() {
    let (db, snapshot) = make_snapshot("illegal-page");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);
    let records = [
        Record::original(&snapshot, page_size, 2),
        Record {
            page_number: 0,
            page: vec![0u8; page_size as usize],
            checksum: None,
        },
        Record::original(&snapshot, page_size, 3),
    ];
    write_journal(&db, &build_journal(page_size, pages, 6, 3, &records));

    let mut damaged = snapshot.clone();
    for page in [2u32, 3] {
        let start = (page as usize - 1) * page_size as usize;
        damaged[start..start + page_size as usize].fill(0xEE);
    }
    fs::write(&db, &damaged).unwrap();

    let pager = Pager::open_rw(&db).unwrap();
    let _ = pager.db_size_pages();
    drop(pager);

    let recovered = fs::read(&db).unwrap();
    assert_eq!(
        page_of(&recovered, page_size, 2),
        page_of(&snapshot, page_size, 2)
    );
    assert_eq!(
        page_of(&recovered, page_size, 3),
        page_of(&damaged, page_size, 3)
    );
    cleanup(&db);
}

#[test]
fn spilled_second_header_replays_every_chunk() {
    let (db, snapshot) = make_snapshot("multi-header");
    let page_size = page_size_of(&snapshot);
    let pages = original_pages(&snapshot);

    let first = build_journal(
        page_size,
        pages,
        21,
        1,
        &[Record::original(&snapshot, page_size, 2)],
    );
    let mut journal = first;
    // Pad to the next sector boundary, then append a second header chunk.
    let sector = SECTOR as usize;
    let next = journal.len().div_ceil(sector) * sector;
    journal.resize(next, 0);
    let second = build_journal(
        page_size,
        pages,
        22,
        1,
        &[Record::original(&snapshot, page_size, 3)],
    );
    journal.extend_from_slice(&second);
    write_journal(&db, &journal);

    let mut damaged = snapshot.clone();
    for page in [2u32, 3] {
        let start = (page as usize - 1) * page_size as usize;
        damaged[start..start + page_size as usize].fill(0xEE);
    }
    fs::write(&db, &damaged).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM t ORDER BY rowid"),
        base_rows()
    );
    drop(pager);
    assert_eq!(fs::read(&db).unwrap(), snapshot);
    assert_oracle_integrity(&db);
    cleanup(&db);
}

#[test]
fn read_only_open_ignores_a_non_hot_journal() {
    let (db, snapshot) = make_snapshot("readonly-tiny");
    for length in [0usize, 28, 100, 512] {
        fs::write(journal_path(&db), vec![0u8; length]).unwrap();
        let pager = Pager::open(&db).unwrap();
        drop(pager);
    }
    fs::remove_file(journal_path(&db)).unwrap();
    assert_eq!(fs::read(&db).unwrap(), snapshot);
    cleanup(&db);
}

#[test]
fn zero_original_pages_is_discarded() {
    let (db, snapshot) = make_snapshot("zero-original");
    let page_size = page_size_of(&snapshot);
    let records = [Record::original(&snapshot, page_size, 2)];
    write_journal(&db, &build_journal(page_size, 0, 3, 1, &records));

    let mut damaged = snapshot.clone();
    let start = page_size as usize;
    damaged[start..start + page_size as usize].fill(0xEE);
    fs::write(&db, &damaged).unwrap();

    let pager = Pager::open_rw(&db).unwrap();
    let _ = pager.db_size_pages();
    drop(pager);
    assert_eq!(fs::read(&db).unwrap(), damaged);
    assert!(!journal_path(&db).exists());
    cleanup(&db);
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
    // Like the oracle's SQLITE_READONLY_ROLLBACK, refusing to roll back a hot
    // journal on a read-only connection reports a write attempt.
    assert!(
        matches!(&err, Error::Message(message) if message == "attempt to write a readonly database"),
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
