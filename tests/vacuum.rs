//! VACUUM and VACUUM INTO: rebuilding a database file.

use std::{
    ffi::OsString,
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

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-vacuum-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn select(pager: &mut Pager, sql: &str) -> String {
    render(&executor::execute(pager, sql).unwrap().rows)
}

#[test]
fn vacuum_compacts_rowids_without_ipk() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("renumber");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES ('x'), ('y'), ('z')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'y'").unwrap();
        // A hole in the rowid sequence before the rebuild.
        assert_eq!(select(&mut pager, "SELECT rowid, a FROM t"), "1|x\n3|z");
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(select(&mut pager, "SELECT rowid, a FROM t"), "1|x\n2|z");
    }
    assert_eq!(sqlite3(&db, "SELECT rowid, a FROM t;").trim(), "1|x\n2|z");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_keeps_rowids_with_ipk() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("ipk");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(id INTEGER PRIMARY KEY, a)").unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t VALUES (5, 'x'), (9, 'y'), (20, 'z')",
        )
        .unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'y'").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(
            select(&mut pager, "SELECT id, a FROM t ORDER BY id"),
            "5|x\n20|z"
        );
    }
    assert_eq!(
        sqlite3(&db, "SELECT id, a FROM t ORDER BY id;").trim(),
        "5|x\n20|z"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_reclaims_the_freelist_and_shrinks() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("shrink");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    for batch in 0..20 {
        let values = (0..50)
            .map(|i| format!("('{}')", batch * 50 + i))
            .collect::<Vec<_>>()
            .join(", ");
        executor::execute(&mut pager, &format!("INSERT INTO t VALUES {values}")).unwrap();
    }
    executor::execute(&mut pager, "DELETE FROM t WHERE rowid > 10").unwrap();
    let before_pages = pager.db_size_pages();
    let before_free = pager.header().freelist_pages;
    assert!(before_free > 0, "the test needs free pages");

    executor::execute(&mut pager, "VACUUM").unwrap();

    assert_eq!(pager.header().freelist_pages, 0);
    assert!(
        pager.db_size_pages() < before_pages,
        "page count did not shrink: {} -> {}",
        before_pages,
        pager.db_size_pages()
    );
    drop(pager);
    assert_eq!(sqlite3(&db, "PRAGMA freelist_count;").trim(), "0");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_applies_a_pending_page_size() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("pagesize");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1), (2), (3)").unwrap();
        // Reading before VACUUM still reports the current page size.
        assert_eq!(select(&mut pager, "PRAGMA page_size"), "4096");
        executor::execute(&mut pager, "PRAGMA page_size = 1024").unwrap();
        assert_eq!(select(&mut pager, "PRAGMA page_size"), "4096");
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(select(&mut pager, "PRAGMA page_size"), "1024");
        assert_eq!(select(&mut pager, "SELECT a FROM t ORDER BY a"), "1\n2\n3");
    }
    assert_eq!(sqlite3(&db, "PRAGMA page_size;").trim(), "1024");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_header_settings() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("header");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "PRAGMA user_version = 7").unwrap();
        executor::execute(&mut pager, "PRAGMA application_id = 42").unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(select(&mut pager, "PRAGMA user_version"), "7");
        assert_eq!(select(&mut pager, "PRAGMA application_id"), "42");
    }
    assert_eq!(sqlite3(&db, "PRAGMA user_version;").trim(), "7");
    assert_eq!(sqlite3(&db, "PRAGMA application_id;").trim(), "42");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_indexes_views_triggers_and_autoincrement() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("objects");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a)",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE INDEX i ON t(a)").unwrap();
        executor::execute(&mut pager, "CREATE VIEW v AS SELECT a FROM t").unwrap();
        executor::execute(&mut pager, "CREATE TABLE log(a)").unwrap();
        executor::execute(
            &mut pager,
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (new.a); END",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t(a) VALUES ('x'), ('y')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'y'").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();

        // Index entries still point at the surviving row.
        assert_eq!(select(&mut pager, "SELECT a FROM t WHERE a = 'x'"), "x");
        assert_eq!(select(&mut pager, "SELECT seq FROM sqlite_sequence"), "2");
        assert_eq!(select(&mut pager, "SELECT a FROM v"), "x");
        assert_eq!(select(&mut pager, "SELECT a FROM log ORDER BY a"), "x\ny");
    }
    assert_eq!(
        sqlite3(
            &db,
            "SELECT type, name, rootpage != 0 FROM sqlite_schema ORDER BY name;"
        )
        .trim(),
        "index|i|1\ntable|log|1\ntable|sqlite_sequence|1\ntable|t|1\ntrigger|tr|0\nview|v|0"
    );
    assert_eq!(sqlite3(&db, "SELECT a FROM t;").trim(), "x");
    assert_eq!(
        sqlite3(&db, "SELECT group_concat(a, ',') FROM log;").trim(),
        "x,y"
    );
    assert_eq!(sqlite3(&db, "SELECT seq FROM sqlite_sequence;").trim(), "2");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_without_rowid_tables() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("without-rowid");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(a TEXT PRIMARY KEY, b) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE INDEX i ON t(b)").unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t VALUES ('x', 1), ('y', 2), ('z', 3)",
        )
        .unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'y'").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(
            select(&mut pager, "SELECT a, b FROM t ORDER BY a"),
            "x|1\nz|3"
        );
        assert_eq!(select(&mut pager, "SELECT a FROM t WHERE b = 3"), "z");
    }
    assert_eq!(
        sqlite3(&db, "SELECT a, b FROM t ORDER BY a;").trim(),
        "x|1\nz|3"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_into_writes_a_copy() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("into");
    let copy = db.with_file_name("copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&copy);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES ('b'), ('a'), ('c')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'b'").unwrap();
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", copy.display())).unwrap();
        // The original is untouched and still holds the deleted-row hole.
        assert_eq!(select(&mut pager, "SELECT rowid, a FROM t"), "2|a\n3|c");
    }
    // VACUUM INTO keeps rowids, unlike a plain VACUUM.
    assert_eq!(sqlite3(&copy, "SELECT rowid, a FROM t;").trim(), "2|a\n3|c");
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_rewrites_an_oracle_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("oracle-made");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a UNIQUE);
         CREATE INDEX i ON t(a);
         CREATE VIEW v AS SELECT a FROM t;
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t(a) VALUES (new.a || '!'); END;
         INSERT INTO t(a) VALUES ('x'), ('y'), ('z');
         DELETE FROM t WHERE a = 'y';",
    );
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
    }
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    // The INTEGER PRIMARY KEY values survive, including the hole left by
    // the deleted row.
    assert_eq!(
        sqlite3(
            &db,
            "SELECT group_concat(id, ',') FROM (SELECT id FROM t ORDER BY id);"
        )
        .trim(),
        "1,2,4,5,6"
    );
    assert_eq!(
        sqlite3(
            &db,
            "SELECT group_concat(a, ',') FROM (SELECT a FROM t ORDER BY id);"
        )
        .trim(),
        "x,x!,y!,z,z!"
    );
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE type IN ('index','view','trigger');"
        )
        .trim(),
        "4"
    );
    assert_eq!(sqlite3(&db, "SELECT a FROM t WHERE a = 'z';").trim(), "z");
    cleanup(&db);
}

#[test]
fn vacuum_keeps_wal_mode() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let database = temp_db("wal-source");
    let copy = database.with_file_name("wal-copy.db");
    for path in [
        database.clone(),
        copy.clone(),
        sidecar(&copy, "-wal"),
        sidecar(&copy, "-shm"),
        sidecar(&database, "-shm"),
    ] {
        let _ = fs::remove_file(path);
    }

    // Snapshot the database and its WAL while the oracle still holds it.
    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         DELETE FROM t WHERE x = 2;\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    sqlite3_stdin(&database, &script);
    assert!(fs::metadata(sidecar(&copy, "-wal")).unwrap().len() > 0);

    {
        let mut pager = Pager::open_rw(&copy).unwrap();
        assert_eq!(
            executor::execute(&mut pager, "PRAGMA journal_mode")
                .unwrap()
                .rows,
            vec![vec![Value::Text("wal".to_owned())]]
        );
        executor::execute(&mut pager, "VACUUM").unwrap();
        // The log survives (checkpointed, not deleted) and the mode is
        // still WAL.
        assert_eq!(
            executor::execute(&mut pager, "PRAGMA journal_mode")
                .unwrap()
                .rows,
            vec![vec![Value::Text("wal".to_owned())]]
        );
    }

    assert!(sidecar(&copy, "-wal").exists());
    // Compare with the oracle's own view of the same file and of the
    // untouched original.
    assert_eq!(
        sqlite3(&copy, "PRAGMA journal_mode;").trim(),
        sqlite3(&database, "PRAGMA journal_mode;").trim()
    );
    assert_eq!(sqlite3(&copy, "PRAGMA journal_mode;").trim(), "wal");
    assert_eq!(
        sqlite3(
            &copy,
            "SELECT group_concat(x) FROM (SELECT x FROM t ORDER BY x);"
        )
        .trim(),
        "1,3"
    );
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&copy);
    cleanup(&database);
}

#[test]
fn vacuum_refuses_inside_a_transaction() {
    let db = temp_db("txn");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    let err = executor::execute(&mut pager, "VACUUM").unwrap_err();
    assert!(
        err.to_string()
            .contains("cannot VACUUM from within a transaction"),
        "unexpected error: {err}"
    );
    executor::execute(&mut pager, "ROLLBACK").unwrap();
    drop(pager);
    cleanup(&db);
}

#[test]
fn vacuum_refuses_a_readonly_database() {
    let db = temp_db("readonly");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    }
    let mut pager = Pager::open(&db).unwrap();
    let err = executor::execute(&mut pager, "VACUUM").unwrap_err();
    assert!(
        err.to_string().contains("readonly database"),
        "unexpected error: {err}"
    );
    drop(pager);
    cleanup(&db);
}

#[test]
fn vacuum_into_refuses_an_existing_target() {
    let db = temp_db("into-exists");
    let target = db.with_file_name("taken.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        fs::write(&target, b"not empty").unwrap();
        let err = executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display()))
            .unwrap_err();
        assert!(
            err.to_string().contains("output file already exists"),
            "unexpected error: {err}"
        );
    }
    cleanup(&db);
}

#[test]
fn vacuum_into_rejects_a_non_text_filename() {
    let db = temp_db("into-number");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    let err = executor::execute(&mut pager, "VACUUM INTO 123").unwrap_err();
    assert!(
        err.to_string().contains("non-text filename"),
        "unexpected error: {err}"
    );
    drop(pager);
    cleanup(&db);
}

#[test]
fn vacuum_rejects_an_unknown_database() {
    let db = temp_db("unknown-db");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    let err = executor::execute(&mut pager, "VACUUM foo").unwrap_err();
    assert!(
        err.to_string().contains("unknown database foo"),
        "unexpected error: {err}"
    );
    // `main` is accepted.
    executor::execute(&mut pager, "VACUUM main").unwrap();
    drop(pager);
    cleanup(&db);
}

#[cfg(unix)]
#[test]
fn vacuum_preserves_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("permissions");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
    }
    fs::set_permissions(&db, fs::Permissions::from_mode(0o640)).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(&mut pager, "VACUUM").unwrap();
    // The in-place rewrite never replaces the directory entry, so the mode
    // set on the original file survives.
    assert_eq!(
        fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o640
    );
    drop(pager);

    assert_eq!(sqlite3(&db, "SELECT a FROM t;").trim(), "1");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[cfg(unix)]
#[test]
fn vacuum_writes_through_a_symlink() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("symlink");
    let link = db.with_file_name("link.db");
    for path in [&db, &link] {
        let _ = fs::remove_file(path);
    }
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (7)").unwrap();
    }
    std::os::unix::fs::symlink(&db, &link).unwrap();

    let mut pager = Pager::open_rw(&link).unwrap();
    executor::execute(&mut pager, "VACUUM").unwrap();
    drop(pager);

    // The symlink is still a symlink; the target holds the rebuilt data.
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(sqlite3(&db, "SELECT a FROM t;").trim(), "7");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_into_works_on_a_read_only_source() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("into-readonly");
    let copy = db.with_file_name("readonly-copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&copy);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES ('x'), ('y')").unwrap();
    }

    // Only the target needs write access.
    let mut pager = Pager::open(&db).unwrap();
    executor::execute(&mut pager, &format!("VACUUM INTO '{}'", copy.display())).unwrap();
    drop(pager);

    assert_eq!(sqlite3(&copy, "SELECT a FROM t ORDER BY a;").trim(), "x\ny");
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_round_trips_non_utf8_text() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("non-utf8");
    let _ = fs::remove_file(&db);
    // SQLite stores text as arbitrary bytes; 0x80 0xff is not valid UTF-8.
    sqlite3(
        &db,
        "CREATE TABLE t(a); INSERT INTO t VALUES (CAST(x'80ff41' AS TEXT));",
    );
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
    }
    // The bytes are preserved exactly, not rejected or re-encoded.
    assert_eq!(sqlite3(&db, "SELECT hex(a) FROM t;").trim(), "80FF41");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_advances_the_change_counter() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("change-counter");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (1), (2)").unwrap();
    let before = pager.header().change_counter;
    executor::execute(&mut pager, "VACUUM").unwrap();
    let after = pager.header().change_counter;
    assert!(after > before, "change counter went {before} -> {after}");
    drop(pager);
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_into_works_on_an_auto_vacuum_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("auto-vacuum-into");
    let copy = db.with_file_name("auto-vacuum-copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&copy);
    sqlite3(
        &db,
        "PRAGMA auto_vacuum = 1; CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);",
    );

    let mut pager = Pager::open_rw(&db).unwrap();
    // The filename is checked before the auto-vacuum restriction.
    let err = executor::execute(&mut pager, "VACUUM INTO 123").unwrap_err();
    assert!(
        err.to_string().contains("non-text filename"),
        "unexpected error: {err}"
    );
    executor::execute(&mut pager, &format!("VACUUM INTO '{}'", copy.display())).unwrap();
    drop(pager);

    assert_eq!(sqlite3(&copy, "SELECT a FROM t ORDER BY a;").trim(), "1\n2");
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_an_auto_vacuum_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("auto-vacuum");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA auto_vacuum = 1; CREATE TABLE t(a); INSERT INTO t VALUES (1);",
    );
    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(&mut pager, "VACUUM").unwrap();
    drop(pager);
    assert_eq!(sqlite3(&db, "PRAGMA auto_vacuum;").trim(), "1");
    assert_eq!(sqlite3(&db, "SELECT a FROM t;").trim(), "1");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}
