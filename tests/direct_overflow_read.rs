//! End-to-end coverage for the `DIRECT_OVERFLOW_READ` compile option.
//!
//! Overflow pages are read directly from the database file when it is safe
//! to do so (file-backed, no dirty pages, page not in the WAL). The payload
//! results must stay identical across rollback-journal, WAL and in-memory
//! databases.

use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::{
    compile_options,
    exec::executor,
    storage::{pager::Pager, record::Value},
};

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-direct-overflow-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        Self { dir, path }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run(pager: &mut Pager, sql: &str) -> Vec<Vec<Value>> {
    executor::execute(pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"))
        .rows
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").unwrap();
        out
    })
}

fn assert_blob(rows: &[Vec<Value>], expected: &[u8]) {
    assert_eq!(rows.len(), 1);
    match &rows[0][0] {
        Value::Blob(bytes) => assert_eq!(bytes, expected),
        other => panic!("expected BLOB, got {other:?}"),
    }
}

#[test]
fn direct_overflow_read_is_reported_and_preserves_payloads() {
    assert!(compile_options::named("DIRECT_OVERFLOW_READ"));
    assert!(compile_options::used("SQLITE_DIRECT_OVERFLOW_READ"));

    let db = TempDb::new("roundtrip");
    let first: Vec<u8> = (0..20_000).map(|index| (index % 251) as u8).collect();
    {
        let mut pager = Pager::open_or_create(&db.path).unwrap();
        run(&mut pager, "CREATE TABLE t(id INTEGER PRIMARY KEY, data BLOB);");
        run(
            &mut pager,
            &format!("INSERT INTO t VALUES (1, x'{}');", hex(&first)),
        );
    }

    // Reopen cold and cap the cache at one page so overflow pages are not
    // prefetched; the rows come through the direct overflow read path.
    let mut reader = Pager::open(&db.path).unwrap();
    reader.set_cache_size(1);
    reader.reset_cache_counters();
    let rows = run(&mut reader, "SELECT data FROM t WHERE id=1;");
    assert_blob(&rows, &first);
    assert!(
        reader.cache_counters().3 <= 1,
        "direct overflow reads must not populate the one-page cache"
    );
    drop(reader);

    // WAL mode: a second large payload committed into the WAL still reads
    // back exactly when a fresh reader falls back to the WAL for its pages.
    let second: Vec<u8> = (0..20_000).map(|index| (250 - index % 251) as u8).collect();
    let mut writer = Pager::open_rw(&db.path).unwrap();
    writer.enter_wal_mode().unwrap();
    run(
        &mut writer,
        &format!("INSERT INTO t VALUES (2, x'{}');", hex(&second)),
    );
    drop(writer);

    let mut wal_reader = Pager::open(&db.path).unwrap();
    wal_reader.set_cache_size(1);
    let rows = run(&mut wal_reader, "SELECT data FROM t WHERE id=2;");
    assert_blob(&rows, &second);

    // In-memory databases have no file to read directly from; results match.
    let third: Vec<u8> = (0..8_000).map(|index| (index % 239) as u8).collect();
    let mut memory = Pager::open_memory().unwrap();
    run(&mut memory, "CREATE TABLE t(id INTEGER PRIMARY KEY, data BLOB);");
    run(
        &mut memory,
        &format!("INSERT INTO t VALUES (1, x'{}');", hex(&third)),
    );
    let rows = run(&mut memory, "SELECT data FROM t WHERE id=1;");
    assert_blob(&rows, &third);
}
