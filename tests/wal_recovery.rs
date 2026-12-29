//! WAL recovery corners: torn tails, salt and page-number stops, checkpoints,
//! journal-mode transitions, shared-memory handling and savepoints.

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
    storage::{
        pager::Pager,
        record::Value,
        schema, table,
        wal::{self, Wal, WalIndex},
    },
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
    let dir =
        std::env::temp_dir().join(format!("rusty-wal-recovery-{}-{name}", std::process::id()));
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

fn clean(database: &Path) {
    let _ = fs::remove_file(database);
    let _ = fs::remove_file(wal_path(database));
    let _ = fs::remove_file(shm_path(database));
}

/// Creates a WAL-mode database with `t` holding 1, 2 and 3, then copies both
/// the database and its WAL to `dir`, returning the copy's path.
fn oracle_wal_copy(dir: &Path, name: &str) -> PathBuf {
    let database = dir.join(format!("{name}.db"));
    let copy = dir.join(format!("{name}-copy.db"));
    clean(&database);
    clean(&copy);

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

/// Snapshots db + WAL after the first commit (1, 2, 3) and again after a
/// second commit (4), returning the two copies.
fn two_commits(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let database = dir.join(format!("{name}.db"));
    let first = dir.join(format!("{name}-first.db"));
    let second = dir.join(format!("{name}-second.db"));
    for path in [&database, &first, &second] {
        clean(path);
    }

    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         .shell cp {database} {first}\n\
         .shell cp {database}-wal {first}-wal\n\
         INSERT INTO t VALUES (4);\n\
         .shell cp {database} {second}\n\
         .shell cp {database}-wal {second}-wal\n",
        database = database.display(),
        first = first.display(),
        second = second.display(),
    );
    sqlite3_stdin(&database, &script);
    (first, second)
}

/// Snapshots a database after two commits (1..4) together with a WAL whose
/// tail holds an uncommitted transaction (5, 6).
fn commits_then_uncommitted(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let database = dir.join(format!("{name}.db"));
    let copy = dir.join(format!("{name}-copy.db"));
    let uncommitted = dir.join(format!("{name}-uncommitted-wal"));
    clean(&database);
    clean(&copy);
    let _ = fs::remove_file(&uncommitted);

    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         INSERT INTO t VALUES (4);\n\
         BEGIN;\n\
         INSERT INTO t VALUES (5),(6);\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {uncommitted}\n\
         ROLLBACK;\n",
        database = database.display(),
        copy = copy.display(),
        uncommitted = uncommitted.display(),
    );
    sqlite3_stdin(&database, &script);
    (copy, uncommitted)
}

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    let slice = &bytes[offset..offset + 4];
    u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// The committed frame count and page size of a WAL.
fn frame_layout(database: &Path) -> (u32, usize) {
    let wal = wal::Wal::read(database, None).unwrap().unwrap();
    (wal.mx_frame(), wal.page_size() as usize)
}

fn frame_offset(index: u32, page_size: usize) -> usize {
    wal::WAL_HEADER_SIZE + (index as usize - 1) * (wal::FRAME_HEADER_SIZE + page_size)
}

/// Patches bytes at `field` of the frame header (or page data) of frame
/// `index` (1-based) in the WAL next to `database`.
fn patch_frame(database: &Path, index: u32, field: usize, bytes: &[u8]) {
    let mut image = fs::read(wal_path(database)).unwrap();
    let page_size = be_u32(&image, 8) as usize;
    let offset = frame_offset(index, page_size) + field;
    image[offset..offset + bytes.len()].copy_from_slice(bytes);
    fs::write(wal_path(database), image).unwrap();
}

fn patch_wal_page_size(database: &Path, page_size: u32) {
    let mut image = fs::read(wal_path(database)).unwrap();
    put_u32(&mut image, 8, page_size);
    let big_endian = be_u32(&image, 0) & 1 == 1;
    let header = wal::checksum(big_endian, [0, 0], &image[0..24]);
    put_u32(&mut image, 24, header[0]);
    put_u32(&mut image, 28, header[1]);
    fs::write(wal_path(database), image).unwrap();
}

#[test]
fn torn_frame_tail_reads_only_the_committed_prefix() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("torn");
    let (first, second) = two_commits(&dir, "torn");
    let (first_frames, page_size) = frame_layout(&first);
    let (second_frames, _) = frame_layout(&second);
    assert!(second_frames > first_frames);

    // Corrupt the page data of the last committed frame.
    let offset = frame_offset(second_frames, page_size) + wal::FRAME_HEADER_SIZE;
    let mut image = fs::read(wal_path(&second)).unwrap();
    image[offset] ^= 0xff;
    fs::write(wal_path(&second), image).unwrap();

    assert_eq!(read_column(&second), ["1", "2", "3"]);
    assert_eq!(all_values(&second), "1,2,3");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn uncommitted_tail_after_several_commits_is_ignored() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("uncommitted");
    let (copy, uncommitted) = commits_then_uncommitted(&dir, "uncommitted");
    fs::copy(&uncommitted, wal_path(&copy)).unwrap();

    assert_eq!(read_column(&copy), ["1", "2", "3", "4"]);
    assert_eq!(all_values(&copy), "1,2,3,4");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn salt_mismatch_in_trailing_frames_is_ignored() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("salt");
    let (first, second) = two_commits(&dir, "salt");
    let (first_frames, _) = frame_layout(&first);
    let (second_frames, _) = frame_layout(&second);
    assert!(second_frames > first_frames);

    let image = fs::read(wal_path(&second)).unwrap();
    let salt = [be_u32(&image, 16), be_u32(&image, 20)];
    for frame in first_frames + 1..=second_frames {
        patch_frame(&second, frame, 8, &(salt[0] ^ u32::MAX).to_be_bytes());
        patch_frame(&second, frame, 12, &(salt[1] ^ u32::MAX).to_be_bytes());
    }

    assert_eq!(read_column(&second), ["1", "2", "3"]);
    assert_eq!(all_values(&second), "1,2,3");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn frame_with_page_number_zero_is_ignored_from_there() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("page-zero");
    let (first, second) = two_commits(&dir, "page-zero");
    let (first_frames, _) = frame_layout(&first);
    let (second_frames, _) = frame_layout(&second);
    assert!(second_frames > first_frames);

    patch_frame(&second, first_frames + 1, 0, &0u32.to_be_bytes());

    assert_eq!(read_column(&second), ["1", "2", "3"]);
    assert_eq!(all_values(&second), "1,2,3");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn journal_mode_transitions_are_reported_or_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("journal-mode");
    let copy = oracle_wal_copy(&dir, "modes");

    // OFF is refused while the database is in WAL mode: the current mode is
    // reported instead.
    let mut pager = Pager::open_rw(&copy).unwrap();
    let result = executor::execute(&mut pager, "PRAGMA journal_mode=off").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Text("wal".to_owned())]]);
    drop(pager);

    // Leaving WAL for a rollback mode checkpoints the log and reports the
    // requested mode.
    for mode in ["truncate", "persist", "memory", "delete"] {
        let mut pager = Pager::open_rw(&copy).unwrap();
        let result = executor::execute(&mut pager, &format!("PRAGMA journal_mode={mode}")).unwrap();
        assert_eq!(result.rows, vec![vec![Value::Text(mode.to_owned())]]);
    }

    // Entering WAL on a database that is not in WAL mode is supported.
    let plain = dir.join("plain.db");
    clean(&plain);
    let mut pager = Pager::open_or_create(&plain).unwrap();
    let result = executor::execute(&mut pager, "PRAGMA journal_mode=wal").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Text("wal".to_owned())]]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn open_rw_falls_back_to_read_only_for_a_shared_memory_index() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("shm");
    let copy = oracle_wal_copy(&dir, "shm");

    // A syntactically valid foreign index that matches this WAL: even a
    // matching index must not be taken over on open_rw.
    let log = Wal::read(&copy, None).unwrap().unwrap();
    WalIndex::recovered(&log).write(&copy).unwrap();
    let shm_before = fs::read(shm_path(&copy)).unwrap();

    let mut pager = Pager::open_rw(&copy)
        .expect("open_rw should fall back to read-only for a foreign -shm");
    assert!(
        !pager.is_writable(),
        "a foreign -shm must force read-only mode"
    );
    let observed: Vec<String> = executor::execute(&mut pager, "SELECT x FROM t ORDER BY x")
        .unwrap()
        .rows
        .into_iter()
        .map(|row| row[0].to_cli_string())
        .collect();
    assert_eq!(observed, ["1", "2", "3"]);

    let write = executor::execute(&mut pager, "INSERT INTO t VALUES (4)");
    assert!(
        matches!(&write, Err(Error::Message(message)) if message == "attempt to write a readonly database"),
        "writing through a foreign -shm must be refused: {write:?}"
    );
    drop(pager);
    assert_eq!(
        fs::read(shm_path(&copy)).unwrap(),
        shm_before,
        "the foreign -shm must not be modified"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_foreign_shared_memory_index_does_not_block_readers() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("foreign-shm");
    let copy = oracle_wal_copy(&dir, "foreign-shm");

    // A syntactically valid index that belongs to another WAL generation.
    let other = dir.join("other.db");
    fs::write(&other, [0u8; 100]).unwrap();
    let mut other_wal = Wal::empty(4096);
    other_wal
        .append(&other, &[(1, vec![1u8; 4096])], 1)
        .unwrap();
    WalIndex::recovered(&other_wal).write(&copy).unwrap();
    let shm_before = fs::read(shm_path(&copy)).unwrap();

    // Readers ignore the foreign index and still see the WAL's rows.
    assert_eq!(read_column(&copy), ["1", "2", "3"]);

    // open_rw falls back to a read-only process-local view instead of taking
    // over an index it does not own; the foreign -shm stays untouched.
    let mut pager = Pager::open_rw(&copy)
        .expect("open_rw should fall back to read-only for a foreign -shm");
    assert!(
        !pager.is_writable(),
        "a foreign -shm must force read-only mode"
    );
    let observed: Vec<String> = executor::execute(&mut pager, "SELECT x FROM t ORDER BY x")
        .unwrap()
        .rows
        .into_iter()
        .map(|row| row[0].to_cli_string())
        .collect();
    assert_eq!(observed, ["1", "2", "3"]);
    let write = executor::execute(&mut pager, "INSERT INTO t VALUES (4)");
    assert!(
        matches!(&write, Err(Error::Message(message)) if message == "attempt to write a readonly database"),
        "writing through a foreign -shm must be refused: {write:?}"
    );
    drop(pager);
    assert_eq!(
        fs::read(shm_path(&copy)).unwrap(),
        shm_before,
        "the foreign -shm must not be modified"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wal_page_size_mismatch_is_reported() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("page-size");
    let copy = oracle_wal_copy(&dir, "page-size");

    patch_wal_page_size(&copy, 1024);

    match Pager::open_rw(&copy) {
        Err(Error::InvalidDatabase(reason)) => {
            assert!(reason.contains("page size"), "got {reason}");
        }
        Err(err) => panic!("expected an invalid database error, got {err}"),
        Ok(_) => panic!("a WAL page size different from the database must be refused"),
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn savepoint_rollback_in_a_wal_session_restores_rows() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("savepoint");
    let copy = oracle_wal_copy(&dir, "savepoint");

    let mut pager = Pager::open_rw(&copy).unwrap();
    executor::execute(&mut pager, "SAVEPOINT s").unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (4)").unwrap();
    executor::execute(&mut pager, "ROLLBACK TO s").unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (5)").unwrap();
    executor::execute(&mut pager, "RELEASE s").unwrap();
    drop(pager);

    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&copy), "1,2,3,5");

    let _ = fs::remove_dir_all(&dir);
}

/// Copies a database and its WAL aside so the oracle can consume (and
/// checkpoint) the copy without disturbing the original.
fn oracle_copy(database: &Path, name: &str) -> PathBuf {
    let copy = database.with_file_name(format!("{name}.db"));
    clean(&copy);
    fs::copy(database, &copy).unwrap();
    fs::copy(wal_path(database), wal_path(&copy)).unwrap();
    copy
}

/// Table names our engine sees when it opens the database read-only.
fn our_tables(database: &Path) -> Vec<String> {
    let mut pager = Pager::open(database).unwrap();
    let mut names: Vec<String> = schema::load(&mut pager)
        .unwrap()
        .iter()
        .filter(|entry| entry.kind == "table")
        .map(|entry| entry.name.clone())
        .collect();
    names.sort();
    names
}

/// Table names the oracle sees, without failing when the WAL is unusable.
fn oracle_tables(database: &Path) -> Vec<String> {
    let output = Command::new(SQLITE3)
        .arg(database)
        .arg("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name;")
        .output()
        .expect("failed to run the reference sqlite3");
    String::from_utf8(output.stdout)
        .expect("sqlite3 output is not UTF-8")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_truncated_wal_header_falls_back_to_the_main_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("truncated-header");
    let (_first, second) = two_commits(&dir, "truncated-header");

    for length in [0, 20, wal::WAL_HEADER_SIZE - 1] {
        let mut image = fs::read(wal_path(&second)).unwrap();
        image.truncate(length);
        fs::write(wal_path(&second), &image).unwrap();

        let ours = our_tables(&second);
        let oracle = oracle_tables(&oracle_copy(&second, "truncated-header-copy"));
        assert_eq!(ours, oracle, "WAL truncated to {length} bytes");
        assert!(ours.is_empty(), "the main database has no schema yet");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_wal_of_garbage_frames_falls_back_to_the_main_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("garbage-frames");
    let (_first, second) = two_commits(&dir, "garbage-frames");
    let (second_frames, page_size) = frame_layout(&second);

    let mut image = fs::read(wal_path(&second)).unwrap();
    image.truncate(wal::WAL_HEADER_SIZE);
    image.extend_from_slice(&vec![
        0xAA;
        second_frames as usize
            * (wal::FRAME_HEADER_SIZE + page_size)
    ]);
    fs::write(wal_path(&second), &image).unwrap();

    let ours = our_tables(&second);
    let oracle = oracle_tables(&oracle_copy(&second, "garbage-frames-copy"));
    assert_eq!(ours, oracle);
    assert_eq!(ours, Vec::<String>::new());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_physically_torn_frame_tail_reads_the_committed_prefix() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("torn-bytes");
    let (first, second) = two_commits(&dir, "torn-bytes");
    let (first_frames, page_size) = frame_layout(&first);
    let (second_frames, _) = frame_layout(&second);
    assert!(second_frames > first_frames);

    // Cut inside the last committed frame: its header is complete but the
    // page data is not.
    let mut image = fs::read(wal_path(&second)).unwrap();
    image.truncate(frame_offset(second_frames, page_size) + wal::FRAME_HEADER_SIZE + 100);
    fs::write(wal_path(&second), &image).unwrap();

    assert_eq!(read_column(&second), ["1", "2", "3"]);
    assert_eq!(
        all_values(&oracle_copy(&second, "torn-bytes-copy")),
        "1,2,3"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_checksum_break_hides_a_later_commit() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("checksum-break");
    let (first, second) = two_commits(&dir, "checksum-break");
    let (first_frames, page_size) = frame_layout(&first);
    let (second_frames, _) = frame_layout(&second);
    assert!(second_frames > first_frames);

    // Break the commit that inserted 1, 2 and 3: the table exists (its root
    // was committed earlier) but is empty, and the final commit must not be
    // reached through the broken chain.
    let offset = frame_offset(first_frames, page_size) + wal::FRAME_HEADER_SIZE + 8;
    let mut image = fs::read(wal_path(&second)).unwrap();
    image[offset] ^= 0xff;
    fs::write(wal_path(&second), &image).unwrap();

    assert_eq!(read_column(&second), Vec::<String>::new());
    assert_eq!(all_values(&oracle_copy(&second, "checksum-break-copy")), "");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_garbage_frame_tail_is_ignored() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("garbage-tail");
    let (_first, second) = two_commits(&dir, "garbage-tail");
    let (_frames, page_size) = frame_layout(&second);

    let mut image = fs::read(wal_path(&second)).unwrap();
    image.extend_from_slice(&vec![0xEE; wal::FRAME_HEADER_SIZE + page_size]);
    image.extend_from_slice(&[0x42; 33]);
    fs::write(wal_path(&second), &image).unwrap();

    assert_eq!(read_column(&second), ["1", "2", "3", "4"]);
    assert_eq!(
        all_values(&oracle_copy(&second, "garbage-tail-copy")),
        "1,2,3,4"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn append_over_a_torn_tail_is_readable_by_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("append-torn");
    let (_first, second) = two_commits(&dir, "append-torn");
    let (second_frames, page_size) = frame_layout(&second);

    let mut image = fs::read(wal_path(&second)).unwrap();
    image.extend_from_slice(&[0xEE; 100]);
    fs::write(wal_path(&second), &image).unwrap();
    assert_eq!(read_column(&second), ["1", "2", "3", "4"]);

    let mut pager = Pager::open_rw(&second).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (5)").unwrap();
    drop(pager);

    // The torn tail was discarded: the log ends after the new commit.
    let length = fs::metadata(wal_path(&second)).unwrap().len();
    let minimum = wal::WAL_HEADER_SIZE as u64
        + u64::from(second_frames + 1) * (wal::FRAME_HEADER_SIZE + page_size) as u64;
    assert!(
        length >= minimum,
        "WAL is {length} bytes, expected at least {minimum}"
    );
    assert_eq!(sqlite3(&second, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&second), "1,2,3,4,5");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn append_over_a_bad_checksum_tail_is_readable_by_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("append-checksum");
    let (_first, second) = two_commits(&dir, "append-checksum");
    let (second_frames, page_size) = frame_layout(&second);

    // Corrupt the last committed frame (the INSERT of 4).
    let offset = frame_offset(second_frames, page_size) + wal::FRAME_HEADER_SIZE;
    let mut image = fs::read(wal_path(&second)).unwrap();
    image[offset] ^= 0xff;
    fs::write(wal_path(&second), &image).unwrap();

    assert_eq!(read_column(&second), ["1", "2", "3"]);
    assert_eq!(
        all_values(&oracle_copy(&second, "append-checksum-copy")),
        "1,2,3"
    );

    let mut pager = Pager::open_rw(&second).unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (5)").unwrap();
    drop(pager);

    assert_eq!(sqlite3(&second, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(all_values(&second), "1,2,3,5");

    let _ = fs::remove_dir_all(&dir);
}
