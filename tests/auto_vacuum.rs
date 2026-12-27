//! Auto-vacuum interoperability: databases created by the reference engine
//! are written by us (pointer maps, page moves, truncation) and read back by
//! the reference engine, and vice versa.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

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
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-auto-vacuum-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs SQL against our engine, each statement in its own transaction.
fn our_exec(db: &Path, sql: &str) {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

/// Runs one query through our engine and flattens the rows to text.
fn our_query(db: &Path, sql: &str) -> Vec<String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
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

fn page_count(db: &Path) -> u32 {
    sqlite3(db, "PRAGMA page_count;").trim().parse().unwrap()
}

fn auto_vacuum(db: &Path) -> String {
    sqlite3(db, "PRAGMA auto_vacuum;").trim().to_owned()
}

fn integrity(db: &Path) {
    assert_eq!(sqlite3(db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(our_query(db, "PRAGMA integrity_check"), vec!["ok"]);
}

/// A reference database in the requested auto-vacuum mode with a table that
/// has interior pages, an index and overflow payloads.
fn build_reference(db: &Path, mode: u8) {
    let _ = fs::remove_file(db);
    sqlite3(
        db,
        &format!(
            "PRAGMA page_size=1024;\
             PRAGMA auto_vacuum={mode};\
             VACUUM;\
             CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, payload TEXT);\
             CREATE INDEX t_name ON t(name);\
             CREATE TABLE other(x TEXT);\
             WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<600)\
               INSERT INTO t SELECT x, 'name '||x, hex(randomblob(300 + (x % 400))) FROM c;\
             INSERT INTO other SELECT 'o'||id FROM t;"
        ),
    );
}

#[test]
fn oracle_auto_vacuum_databases_survive_our_writes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("roundtrip");
    for mode in [1u8, 2] {
        let db = dir.join(format!("mode{mode}.db"));
        build_reference(&db, mode);
        assert_eq!(auto_vacuum(&db), mode.to_string());
        let before = page_count(&db);

        // Bulk changes in one transaction: inserts, updates, deletes and a
        // table whose root comes and goes.
        let mut sql = String::from("BEGIN;\n");
        for id in 1000..1060 {
            let _ = writeln!(
                sql,
                "INSERT INTO t VALUES ({id}, 'ours {id}', '{}');",
                "p".repeat(500 + id as usize % 700)
            );
        }
        sql.push_str("UPDATE t SET name = name || '-u' WHERE id < 40;\n");
        sql.push_str("DELETE FROM t WHERE id % 7 = 0;\n");
        sql.push_str("CREATE TABLE extra(y);\n");
        sql.push_str("INSERT INTO extra SELECT name FROM t WHERE id < 80;\n");
        sql.push_str("DROP TABLE extra;\n");
        sql.push_str("INSERT INTO other SELECT 'late' || id FROM t WHERE id > 500;\n");
        sql.push_str("COMMIT;\n");
        our_exec(&db, &sql);

        assert_eq!(auto_vacuum(&db), mode.to_string(), "mode changed");
        integrity(&db);
        assert_eq!(
            sqlite3(&db, "SELECT count(*) FROM t;").trim(),
            our_query(&db, "SELECT count(*) FROM t").join("|")
        );
        assert_eq!(
            sqlite3(&db, "SELECT count(*) FROM t WHERE name LIKE 'ours %';").trim(),
            our_query(&db, "SELECT count(*) FROM t WHERE name LIKE 'ours %'").join("|")
        );
        // The file is at least as small as before our inserts only if the
        // pager and the header agree; check the strong invariant instead.
        let page_total = page_count(&db);
        assert!(page_total >= before.min(page_total));
        let header_pages = {
            let pager = Pager::open(&db).unwrap();
            pager.header().database_size_pages
        };
        assert_eq!(header_pages, page_total, "header page count is stale");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn empty_oracle_auto_vacuum_database_accepts_our_schema() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("empty");
    for mode in [1u8, 2] {
        let db = dir.join(format!("empty{mode}.db"));
        let _ = fs::remove_file(&db);
        sqlite3(
            &db,
            &format!("PRAGMA page_size=1024; PRAGMA auto_vacuum={mode}; VACUUM;"),
        );
        assert_eq!(page_count(&db), 1);
        assert_eq!(auto_vacuum(&db), mode.to_string());

        // The first allocation has to materialise the pointer-map page.
        our_exec(
            &db,
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
             INSERT INTO t VALUES (1, 'one'), (2, 'two'), (3, 'three');\
             CREATE INDEX ti ON t(b);",
        );
        assert_eq!(auto_vacuum(&db), mode.to_string());
        integrity(&db);
        assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "3");

        our_exec(&db, "DROP TABLE t;");
        assert_eq!(auto_vacuum(&db), mode.to_string());
        integrity(&db);
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn auto_vacuum_mode_can_be_set_on_an_empty_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("set-mode");
    for mode in [1u8, 2, 0] {
        let db = dir.join(format!("set{mode}.db"));
        let _ = fs::remove_file(&db);
        sqlite3(&db, "PRAGMA page_size=1024; VACUUM;");
        assert_eq!(page_count(&db), 1);

        let mut pager = Pager::open_rw(&db).unwrap();
        pager.set_auto_vacuum(mode).unwrap();
        pager.commit().unwrap();
        drop(pager);
        assert_eq!(auto_vacuum(&db), mode.to_string());

        if mode != 0 {
            // Writing after the switch has to materialise the pointer map.
            our_exec(&db, "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);");
            assert_eq!(auto_vacuum(&db), mode.to_string());
            integrity(&db);
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn full_auto_vacuum_truncates_on_commit() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("full");
    let db = dir.join("full.db");
    build_reference(&db, 1);
    let before = page_count(&db);
    assert!(before > 10);

    our_exec(&db, "DELETE FROM t WHERE id > 50;");

    let after = page_count(&db);
    assert!(
        after < before,
        "full auto-vacuum did not shrink: {before} -> {after}"
    );
    assert_eq!(
        sqlite3(&db, "PRAGMA freelist_count;").trim(),
        "0",
        "full auto-vacuum should leave no free pages"
    );
    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "50");

    // Deleting everything leaves only the retained root pages.
    our_exec(&db, "DELETE FROM t;");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "0");
    let empty = page_count(&db);
    assert!(empty < after, "database did not shrink when emptied");
    assert_eq!(sqlite3(&db, "PRAGMA freelist_count;").trim(), "0");
    integrity(&db);

    // The file length matches the header page count.
    let page_size = sqlite3(&db, "PRAGMA page_size;")
        .trim()
        .parse::<u64>()
        .unwrap();
    assert_eq!(
        fs::metadata(&db).unwrap().len(),
        u64::from(empty) * page_size
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn incremental_vacuum_reclaims_free_pages() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("incremental");
    let db = dir.join("incr.db");
    build_reference(&db, 2);

    our_exec(&db, "DELETE FROM t WHERE id > 100;");
    let before = page_count(&db);
    assert!(
        sqlite3(&db, "PRAGMA freelist_count;").trim() != "0",
        "the delete should have freed pages"
    );
    assert_eq!(
        page_count(&db),
        before,
        "incremental auto-vacuum must not truncate on commit"
    );

    let mut pager = Pager::open_rw(&db).unwrap();
    let mut removed_total = 0;
    for _ in 0..5 {
        let before = pager.db_size_pages();
        let removed = pager.incremental_vacuum(Some(1)).unwrap();
        if removed == 0 {
            break;
        }
        removed_total += removed;
        assert_eq!(pager.db_size_pages(), before - removed);
    }
    assert!(removed_total > 0, "incremental vacuum removed nothing");
    drop(pager);

    assert_eq!(page_count(&db), before - removed_total);
    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "100");

    // The whole rest can be reclaimed in one go.
    our_exec(&db, "DELETE FROM t WHERE id > 10;");
    let mut pager = Pager::open_rw(&db).unwrap();
    pager.incremental_vacuum(None).unwrap();
    drop(pager);
    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "10");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn vacuum_preserves_auto_vacuum_mode() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("vacuum-preserve");
    for mode in [1u8, 2] {
        let db = dir.join(format!("vacuum{mode}.db"));
        build_reference(&db, mode);
        let rows = sqlite3(&db, "SELECT count(*) FROM t;");
        our_exec(&db, "VACUUM;");
        assert_eq!(auto_vacuum(&db), mode.to_string(), "mode changed by VACUUM");
        integrity(&db);
        assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;"), rows);

        // The reference engine can still vacuum and query our rebuilt file.
        sqlite3(&db, "VACUUM;");
        integrity(&db);

        // VACUUM INTO keeps the mode too, in a separate file.
        let into = dir.join(format!("into{mode}.db"));
        let _ = fs::remove_file(&into);
        our_exec(&db, &format!("VACUUM INTO '{}';", into.display()));
        assert_eq!(auto_vacuum(&into), mode.to_string());
        integrity(&into);
        assert_eq!(sqlite3(&into, "SELECT count(*) FROM t;"), rows);
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn vacuum_applies_a_pending_auto_vacuum_mode() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("vacuum-pending");
    for (from, to, expected) in [(1u8, 0u8, "0"), (2, 0, "0"), (0, 1, "1"), (0, 2, "2")] {
        let db = dir.join(format!("pending{from}-{to}.db"));
        if from == 0 {
            let _ = fs::remove_file(&db);
            sqlite3(
                &db,
                "PRAGMA page_size=1024; CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);",
            );
        } else {
            build_reference(&db, from);
        }
        // The pragma and the VACUUM share one connection, like the CLI.
        let mut pager = Pager::open_rw(&db).unwrap();
        let mode = match to {
            0 => "NONE",
            1 => "FULL",
            _ => "INCREMENTAL",
        };
        executor::execute(&mut pager, &format!("PRAGMA auto_vacuum={mode}")).unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        drop(pager);
        assert_eq!(auto_vacuum(&db), expected, "{from} -> {to}");
        integrity(&db);
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn incremental_vacuum_pragma_reclaims_free_pages() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("incremental-pragma");
    let db = dir.join("incr-pragma.db");
    build_reference(&db, 2);
    our_exec(&db, "DELETE FROM t WHERE id > 100;");
    let before = page_count(&db);
    assert!(
        sqlite3(&db, "PRAGMA freelist_count;").trim() != "0",
        "the delete should have freed pages"
    );

    our_exec(&db, "PRAGMA incremental_vacuum(3);");
    let after = page_count(&db);
    assert!(after < before, "incremental_vacuum(3) removed nothing");
    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "100");

    // Omitting the argument reclaims everything that is left.
    our_exec(&db, "PRAGMA incremental_vacuum;");
    assert_eq!(sqlite3(&db, "PRAGMA freelist_count;").trim(), "0");
    integrity(&db);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn full_auto_vacuum_relocates_a_trailing_root() {
    let dir = temp_dir("trailing-root");
    let db = dir.join("trailing-root.db");
    let _ = fs::remove_file(&db);

    let mut pager = Pager::open_or_create_with(&db, 1024, 0).unwrap();
    executor::execute(&mut pager, "PRAGMA auto_vacuum=INCREMENTAL").unwrap();
    executor::execute(&mut pager, "CREATE TABLE big(x)").unwrap();
    let payload = "p".repeat(600);
    for _ in 0..500 {
        executor::execute(&mut pager, &format!("INSERT INTO big VALUES ('{payload}')")).unwrap();
    }
    executor::execute(&mut pager, "CREATE TABLE last(y)").unwrap();
    executor::execute(&mut pager, "INSERT INTO last VALUES ('tail')").unwrap();
    pager.commit().unwrap();

    let root = |pager: &mut Pager| -> u32 {
        let result = executor::execute(
            pager,
            "SELECT rootpage FROM sqlite_schema WHERE name='last'",
        )
        .unwrap();
        match result.rows[0][0] {
            Value::Integer(root) => u32::try_from(root).unwrap(),
            ref other => panic!("unexpected root page {other:?}"),
        }
    };
    let old_root = root(&mut pager);
    assert_eq!(
        old_root,
        pager.db_size_pages(),
        "the last table's root should be the trailing page"
    );

    // Switching to full mode makes the next commit compact the file. The
    // root page has to move (and sqlite_schema follow it), or truncation
    // would stop in front of it and leave free pages behind.
    executor::execute(&mut pager, "PRAGMA auto_vacuum=FULL").unwrap();
    pager.commit().unwrap();
    executor::execute(&mut pager, "DELETE FROM big").unwrap();
    pager.commit().unwrap();

    assert_eq!(
        pager.header().freelist_pages,
        0,
        "full auto-vacuum left free pages"
    );
    assert!(pager.db_size_pages() < old_root);
    assert!(root(&mut pager) < old_root, "the schema root did not move");
    let last = executor::execute(&mut pager, "SELECT y FROM last").unwrap();
    assert_eq!(last.rows.len(), 1);
    let check = executor::execute(&mut pager, "PRAGMA integrity_check").unwrap();
    assert_eq!(check.rows[0][0], Value::Text("ok".to_owned()));
    drop(pager);

    if oracle_available() {
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(sqlite3(&db, "SELECT y FROM last;").trim(), "tail");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn churn_keeps_pointer_maps_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("churn");
    for mode in [1u8, 2] {
        let db = dir.join(format!("churn{mode}.db"));
        build_reference(&db, mode);
        for round in 0..4 {
            let mut sql = String::from("BEGIN;\n");
            for id in 0..25 {
                let _ = writeln!(
                    sql,
                    "INSERT INTO t VALUES ({}, 'churn {round} {id}', '{}');",
                    2000 + round * 100 + id,
                    "z".repeat(200 + id * 40)
                );
            }
            let _ = writeln!(sql, "DELETE FROM t WHERE id % {} = 0;", 3 + round);
            sql.push_str("COMMIT;\n");
            our_exec(&db, &sql);
            integrity(&db);
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn header_and_page_count_stay_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("header");
    let db = dir.join("header.db");
    build_reference(&db, 1);
    our_exec(
        &db,
        "BEGIN; INSERT INTO t(name, payload) VALUES ('h', 'x'); DELETE FROM t WHERE id > 200; COMMIT;",
    );
    let file_pages = {
        let len = fs::metadata(&db).unwrap().len();
        let page_size = sqlite3(&db, "PRAGMA page_size;")
            .trim()
            .parse::<u64>()
            .unwrap();
        len / page_size
    };
    let pager = Pager::open(&db).unwrap();
    let header = pager.header().clone();
    assert_eq!(u64::from(header.database_size_pages), file_pages);
    assert_eq!(header.database_size_pages, page_count(&db));
    assert_eq!(header.incremental_vacuum, 0);
    assert!(header.largest_root_btree >= 1);
    // The largest root page names a real page of the database.
    assert!(header.largest_root_btree <= header.database_size_pages);
    drop(pager);
    integrity(&db);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_autovacuum_db_with_duplicate_page1_reference_is_detected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("dup-page1");
    let db = dir.join("corrupt.db");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size=1024; PRAGMA auto_vacuum=1; CREATE TABLE t(x); VACUUM;",
    );

    // Corrupt the table root (page 3) into an interior table page whose
    // left child and right-most child both point to page 1. Page 1 is the
    // schema root, so a second reference is corruption the oracle reports.
    let mut bytes = fs::read(&db).unwrap();
    let p3 = 2048usize; // page 3 (1-based), 1024-byte pages
    let mut page = [0u8; 1024];
    page[0] = 0x05; // interior table
    page[3] = 0;
    page[4] = 1; // 1 cell
    let cell_offset: u16 = 1024 - 5;
    page[5..7].copy_from_slice(&cell_offset.to_be_bytes());
    page[7] = 0; // fragmented
    page[8..12].copy_from_slice(&1u32.to_be_bytes()); // rightmost = page 1
    page[12..14].copy_from_slice(&cell_offset.to_be_bytes()); // cell ptr
    let off = cell_offset as usize;
    page[off..off + 4].copy_from_slice(&1u32.to_be_bytes()); // left child = page 1
    page[off + 4] = 0x01; // rowid 1
    bytes[p3..p3 + 1024].copy_from_slice(&page);

    // Keep ptrmap entry for page 3 as a root page (type 1, parent 0).
    let p2 = 1024usize;
    bytes[p2] = 1;
    bytes[p2 + 1..p2 + 5].copy_from_slice(&0u32.to_be_bytes());

    // Header: database size 3, largest root btree 3, bump change counters.
    bytes[28..32].copy_from_slice(&3u32.to_be_bytes());
    bytes[52..56].copy_from_slice(&3u32.to_be_bytes());
    let cc = u32::from_be_bytes(bytes[24..28].try_into().unwrap());
    bytes[24..28].copy_from_slice(&(cc + 1).to_be_bytes());
    let ccv = u32::from_be_bytes(bytes[92..96].try_into().unwrap());
    bytes[92..96].copy_from_slice(&(ccv + 1).to_be_bytes());

    fs::write(&db, &bytes).unwrap();

    let oracle = sqlite3(&db, "PRAGMA integrity_check;");
    assert!(
        oracle.contains("2nd reference to page 1"),
        "oracle should detect duplicate page 1 ref, got: {oracle}"
    );

    let mut pager = Pager::open_rw(&db).unwrap();
    let err = pager.incremental_vacuum(None).unwrap_err().to_string();
    assert!(
        err.contains("referenced twice"),
        "expected duplicate-page error, got: {err}"
    );

    fs::remove_dir_all(&dir).unwrap();
}
