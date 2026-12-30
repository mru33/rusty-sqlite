//! Differential test: a negative `default_cache_size` in the DB header is a
//! signed KiB value (SQLite format). The pager must honor it when sizing the
//! page cache.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

const SQLITE3: &str = "no rust/sqlite3";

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
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-default-cache-size-signed-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    let _ = fs::remove_file(&db);
    db
}

/// Patch the 4-byte big-endian `default_cache_size` at header offset 48.
fn patch_default_cache_size(db: &Path, value: i32) {
    let mut bytes = fs::read(db).expect("read db");
    bytes[48..52].copy_from_slice(&value.to_be_bytes());
    fs::write(db, &bytes).expect("write patched db");
}

#[test]
fn negative_default_cache_size_in_header_is_kibibytes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("neg");
    // Build a multi-page table.
    sqlite3(
        &db,
        "PRAGMA page_size=4096; CREATE TABLE t(x); BEGIN;\
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<400) \
         INSERT INTO t SELECT randomblob(200) FROM n; COMMIT;",
    );
    // Store a negative default_cache_size in the header (-8 => 8 KiB = 2 pages
    // at 4096-byte pages). SQLite stores/reads this field as a signed integer.
    patch_default_cache_size(&db, -8);

    let query = "SELECT count(*) FROM t;";
    let expected = sqlite3(&db, query);
    let actual = ours(&db, query);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "query result must match oracle when header default_cache_size is negative"
    );

    // The real pager behavior: the cache must respect the signed KiB limit.
    // -8 KiB with 4096-byte pages means a 2-page cache. After scanning the
    // table, the live cache must not have grown to hold every page.
    let mut pager = Pager::open(&db).expect("failed to open the database");
    let _ = executor::execute(&mut pager, query).expect("query failed");
    let (.., current_pages, _peak_pages) = pager.cache_counters();
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        current_pages <= 10,
        "page cache should be bounded by signed default_cache_size from header; \
         got {current_pages} cached pages (limit should be ~2 pages)"
    );
}
