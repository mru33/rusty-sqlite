//! Integrity-check tests: a valid database must pass, while deliberately
//! corrupted copies must be reported as message rows instead of `ok`.
//!
//! The reference SQLite builds the databases and its own `integrity_check`
//! output is printed as a sanity reference for every corruption.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

/// A function that damages a database copy in place.
type Corruption = fn(&Path);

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

fn sqlite3_stdin(db: &Path, sql: &str) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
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

/// Runs a query with the reference engine without insisting that it succeeds:
/// a badly corrupted database may make the shell fail. Both streams are
/// returned so the caller can print them as a reference.
fn sqlite3_lenient(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text.trim().to_owned()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-integrity-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs a `PRAGMA` through our executor and flattens every row to text.
fn check(db: &Path, pragma: &str) -> Vec<String> {
    let mut pager = match Pager::open(db) {
        Ok(pager) => pager,
        // A file whose header no longer fits the file (for example a truncated
        // database) is rejected at open, just like SQLite's corrupt error.
        Err(error) => return vec![format!("error: {error}")],
    };
    let result = executor::execute(&mut pager, &format!("PRAGMA {pragma}"))
        .expect("the integrity check itself failed");
    result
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

fn page_size(db: &Path) -> usize {
    sqlite3(db, "PRAGMA page_size;")
        .trim()
        .parse()
        .expect("page size")
}

fn root_page(db: &Path, name: &str) -> usize {
    sqlite3(
        db,
        &format!("SELECT rootpage FROM sqlite_schema WHERE name = '{name}';"),
    )
    .trim()
    .parse()
    .expect("root page")
}

/// Builds an ordinary database with several tables, an index, a WITHOUT
/// ROWID table, a view and free pages, all with the reference engine.
fn build_reference_database(db: &Path) {
    let _ = fs::remove_file(db);
    sqlite3(
        db,
        "PRAGMA page_size = 4096;\
         CREATE TABLE accounts(id INTEGER PRIMARY KEY, name TEXT, balance INTEGER);\
         CREATE TABLE ledger(account INTEGER, amount INTEGER, note TEXT);\
         CREATE INDEX ledger_account ON ledger(account);\
         CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT) WITHOUT ROWID;\
         CREATE VIEW rich AS SELECT name FROM accounts WHERE balance > 1000;\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 800)\
           INSERT INTO accounts SELECT x, 'account ' || x, x * 10 FROM c;\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 1500)\
           INSERT INTO ledger SELECT (x % 800) + 1, x * 3, 'entry ' || x FROM c;\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 300)\
           INSERT INTO settings SELECT 'key ' || x, 'value ' || x FROM c;\
         CREATE TABLE scratch(x);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 500)\
           INSERT INTO scratch SELECT x FROM c;\
         DROP TABLE scratch;",
    );
}

/// Applies `mutate` to the page at `page`, passing the b-tree header offset.
fn edit_page(db: &Path, page: usize, mutate: impl FnOnce(&mut [u8], usize)) {
    let page_size = page_size(db);
    let mut image = fs::read(db).unwrap();
    let start = (page - 1) * page_size;
    let header = if page == 1 { 100 } else { 0 };
    mutate(&mut image[start..start + page_size], header);
    fs::write(db, image).unwrap();
}

/// Size of a b-tree header: interior pages have 12 bytes, leaves 8.
fn header_size(kind: u8) -> usize {
    if matches!(kind, 2 | 5) { 12 } else { 8 }
}

fn corrupt_cell_pointer(db: &Path) {
    let root = root_page(db, "accounts");
    edit_page(db, root, |page, header| {
        let offset = header + header_size(page[header]);
        // Past the end of the page, so the cursor rejects it immediately.
        page[offset..offset + 2].copy_from_slice(&u16::MAX.to_be_bytes());
    });
}

fn corrupt_cell_count(db: &Path) {
    let root = root_page(db, "accounts");
    edit_page(db, root, |page, header| {
        page[header + 3..header + 5].copy_from_slice(&u16::MAX.to_be_bytes());
    });
}

fn truncate_database(db: &Path) {
    let image = fs::read(db).unwrap();
    fs::write(db, &image[..image.len() / 2]).unwrap();
}

fn corrupt_freelist_trunk(db: &Path) {
    let mut image = fs::read(db).unwrap();
    // Header offset 32: first freelist trunk page. Point it past the file.
    image[32..36].copy_from_slice(&0xFFFF_FFF0u32.to_be_bytes());
    fs::write(db, image).unwrap();
}

fn corrupt_freelist_count(db: &Path) {
    let mut image = fs::read(db).unwrap();
    // Header offset 36: number of freelist pages.
    let count = u32::from_be_bytes(image[36..40].try_into().unwrap());
    image[36..40].copy_from_slice(&(count + 1).to_be_bytes());
    fs::write(db, image).unwrap();
}

/// Writes to an auto-vacuum database are maintained through the pointer map:
/// a row insert and a header-only pragma write must both leave a database the
/// reference engine still calls consistent, in full and incremental mode.
#[test]
fn writes_to_auto_vacuum_databases_are_maintained() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("auto-vacuum");
    for (name, mode) in [("full", 1), ("incremental", 2)] {
        let db = dir.join(format!("{name}.db"));
        let _ = fs::remove_file(&db);
        sqlite3(
            &db,
            &format!(
                "PRAGMA auto_vacuum={mode}; VACUUM;\
                 CREATE TABLE t(a);\
                 INSERT INTO t VALUES (1), (2);"
            ),
        );

        let mut pager = Pager::open_rw(&db).unwrap();
        assert!(
            pager.is_auto_vacuum(),
            "{name}: the reference database should be auto-vacuum"
        );

        for sql in ["INSERT INTO t VALUES (3)", "PRAGMA user_version = 7"] {
            executor::execute(&mut pager, sql)
                .unwrap_or_else(|err| panic!("{name}: {sql} failed: {err}"));
        }
        drop(pager);

        assert_eq!(
            sqlite3(&db, "PRAGMA integrity_check;").trim(),
            "ok",
            "{name}: the reference engine found corruption"
        );
        assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "3");
        assert_eq!(sqlite3(&db, "PRAGMA user_version;").trim(), "7");
        assert_eq!(check(&db, "integrity_check"), vec!["ok".to_owned()]);
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// A table whose leaves need more than two pages must stay consistent.
///
/// Tiny cells mixed with cells larger than half a page force a leaf that
/// already holds many small cells to accept a huge one: no two-way split has
/// room for both halves, so the split has to spread over three or more pages.
/// The reference engine's `integrity_check` is the oracle for the result.
#[test]
fn multi_page_splits_leave_an_integrity_clean_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("multi-page");
    let db = dir.join("multi.db");
    let _ = fs::remove_file(&db);

    let mut expected_bytes = 0usize;
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, blob TEXT)",
    )
    .unwrap();
    for id in 1..=120_i64 {
        // Most rows are small, so leaves fill up; every seventh row is bigger
        // than half a page and cannot share a page with anything.
        let len = if id % 7 == 0 {
            2600 + (id as usize * 53) % 1200
        } else {
            40 + (id as usize * 37) % 320
        };
        expected_bytes += len;
        let payload = "x".repeat(len);
        executor::execute(
            &mut pager,
            &format!("INSERT INTO t VALUES ({id}, '{payload}')"),
        )
        .unwrap();
    }
    pager.commit().unwrap();
    drop(pager);

    assert_eq!(
        sqlite3(&db, "PRAGMA integrity_check;").trim(),
        "ok",
        "the reference engine rejected our multi-page split output"
    );
    assert_eq!(
        sqlite3(&db, "SELECT count(*), sum(length(blob)) FROM t;").trim(),
        format!("120|{expected_bytes}")
    );
    assert_eq!(check(&db, "integrity_check"), vec!["ok".to_owned()]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn integrity_check_detects_corruption() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("corrupt");
    let master = dir.join("master.db");
    build_reference_database(&master);
    assert_eq!(sqlite3(&master, "PRAGMA integrity_check;").trim(), "ok");
    assert!(
        sqlite3(&master, "PRAGMA freelist_count;").trim() != "0",
        "the database needs free pages for the freelist corruptions"
    );

    // A pristine copy must still be reported healthy by both pragmas.
    let valid = dir.join("valid.db");
    fs::copy(&master, &valid).unwrap();
    assert_eq!(check(&valid, "integrity_check"), vec!["ok".to_owned()]);
    assert_eq!(check(&valid, "quick_check"), vec!["ok".to_owned()]);

    let cases: [(&str, Corruption); 5] = [
        ("cell_pointer", corrupt_cell_pointer),
        ("cell_count", corrupt_cell_count),
        ("truncated", truncate_database),
        ("freelist_trunk", corrupt_freelist_trunk),
        ("freelist_count", corrupt_freelist_count),
    ];
    for (name, corrupt) in cases {
        let db = dir.join(format!("{name}.db"));
        fs::copy(&master, &db).unwrap();
        corrupt(&db);

        let oracle = sqlite3_lenient(&db, "PRAGMA integrity_check;");
        eprintln!("{name}: reference sqlite3 integrity_check:\n{oracle}");

        for pragma in ["integrity_check", "quick_check"] {
            let rows = check(&db, pragma);
            assert!(!rows.is_empty(), "{name}: {pragma} returned no rows at all");
            assert_ne!(
                rows,
                vec!["ok".to_owned()],
                "{name}: {pragma} said ok for a corrupted database (reference: {oracle})"
            );
        }
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn integrity_check_accepts_uncheckpointed_wal() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("wal");
    let database = dir.join("wal.db");
    let copy = dir.join("copy.db");
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);

    // Snapshot the database and its WAL while the writer still has the log
    // open, so the copy keeps uncheckpointed frames.
    let script = format!(
        "PRAGMA journal_mode=wal;\
         CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\
         CREATE INDEX t_v ON t(v);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 400)\
           INSERT INTO t SELECT x, 'value ' || x FROM c;\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    sqlite3_stdin(&database, &script);

    let wal = dir.join("copy.db-wal");
    assert!(
        fs::metadata(&wal).unwrap().len() > 0,
        "the copied WAL should hold uncheckpointed frames"
    );

    // Read-only, as the main file alone does not contain the latest data.
    let mut pager = Pager::open(&copy).unwrap();
    assert!(pager.has_wal(), "the copy should be opened through its WAL");
    let result = executor::execute(&mut pager, "PRAGMA integrity_check").unwrap();
    let rows: Vec<String> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    assert_eq!(rows, vec!["ok".to_owned()]);
    drop(pager);

    fs::remove_dir_all(&dir).unwrap();
}
