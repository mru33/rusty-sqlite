//! VACUUM and VACUUM INTO edge cases beyond `tests/vacuum.rs`.
//!
//! Every case runs the operation through our engine and, when the reference
//! `sqlite3` is available, checks the result with it (integrity, pragmas,
//! rows, schema) or compares our query results with the oracle's.

use std::{
    fs,
    io::{Seek, Write},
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

fn require_oracle() -> bool {
    if oracle_available() {
        true
    } else {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        false
    }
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

fn sqlite3_error(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        !output.status.success(),
        "sqlite3 unexpectedly succeeded for: {sql}"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs a multi-statement script through the reference shell, keeping going
/// after an error (like an interactive session). Returns stdout, stderr and
/// whether the whole script succeeded.
fn sqlite3_script(db: &Path, sql: &str) -> (String, String, bool) {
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
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", database.display()))
}

fn temp_db(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-vacuum-edges-{}-{name}", std::process::id()));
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

fn query(pager: &mut Pager, sql: &str) -> String {
    render(&executor::execute(pager, sql).unwrap().rows)
}

fn query_file(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).unwrap();
    query(&mut pager, sql)
}

/// Compares our result of `sql` with the reference engine's.
fn assert_matches_oracle(db: &Path, sql: &str) {
    assert_eq!(
        query_file(db, sql),
        sqlite3(db, sql).trim_end(),
        "query: {sql}"
    );
}

fn pragma_u32(db: &Path, name: &str) -> u32 {
    sqlite3(db, &format!("PRAGMA {name};"))
        .trim()
        .parse()
        .unwrap()
}

/// One header byte, by zero-based offset.
fn header_byte(db: &Path, offset: usize) -> u8 {
    fs::read(db).unwrap()[offset]
}

#[test]
fn vacuum_refuses_with_an_open_savepoint() {
    let db = temp_db("savepoint");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1), (2)").unwrap();
        executor::execute(&mut pager, "SAVEPOINT s").unwrap();
        assert_eq!(pager.savepoint_count(), 1);

        let err = executor::execute(&mut pager, "VACUUM").unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot VACUUM from within a transaction"),
            "unexpected error: {err}"
        );
        // The refused VACUUM leaves the savepoint and its changes intact.
        assert_eq!(pager.savepoint_count(), 1);
        assert_eq!(query(&mut pager, "SELECT a FROM t ORDER BY a"), "1\n2");

        executor::execute(&mut pager, "ROLLBACK TO s").unwrap();
        executor::execute(&mut pager, "RELEASE s").unwrap();
        // With the savepoint gone VACUUM is allowed again.
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(query(&mut pager, "SELECT a FROM t ORDER BY a"), "1\n2");
    }
    if require_oracle() {
        let oracle_db = db.with_file_name("oracle-savepoint.db");
        let _ = fs::remove_file(&oracle_db);
        sqlite3(
            &oracle_db,
            "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);",
        );
        let err = sqlite3_error(&oracle_db, "SAVEPOINT s; VACUUM;");
        assert!(
            err.contains("cannot VACUUM from within a transaction"),
            "oracle: {err}"
        );
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn vacuum_refuses_inside_begin_and_recovers() {
    let db = temp_db("begin");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES ('x')").unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();

        let err = executor::execute(&mut pager, "VACUUM").unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot VACUUM from within a transaction"),
            "unexpected error: {err}"
        );

        executor::execute(&mut pager, "ROLLBACK").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(query(&mut pager, "SELECT a FROM t"), "x");
    }
    if require_oracle() {
        let oracle_db = db.with_file_name("oracle.begin.sql");
        let _ = fs::remove_file(&oracle_db);
        sqlite3(&oracle_db, "CREATE TABLE t(a); INSERT INTO t VALUES ('x');");
        let err = sqlite3_error(&oracle_db, "BEGIN; VACUUM;");
        assert!(
            err.contains("cannot VACUUM from within a transaction"),
            "oracle: {err}"
        );
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn vacuum_into_reuses_an_empty_target_file() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("into-empty");
    let target = db.with_file_name("into-empty-target.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES ('b'), ('a'), ('c')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'b'").unwrap();

        fs::write(&target, b"").unwrap();
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap();
        // The source keeps its rowid hole; VACUUM INTO never renumbers.
        assert_eq!(query(&mut pager, "SELECT rowid, a FROM t"), "2|a\n3|c");
    }
    assert!(fs::metadata(&target).unwrap().len() > 0);
    assert_eq!(
        sqlite3(&target, "SELECT rowid, a FROM t;").trim(),
        "2|a\n3|c"
    );
    assert_eq!(sqlite3(&target, "PRAGMA integrity_check;").trim(), "ok");

    // The reference engine accepts an existing empty file too.
    let oracle_target = db.with_file_name("into-empty-oracle.db");
    let _ = fs::remove_file(&oracle_target);
    fs::write(&oracle_target, b"").unwrap();
    sqlite3(&db, &format!("VACUUM INTO '{}';", oracle_target.display()));
    assert_eq!(
        sqlite3(&oracle_target, "SELECT rowid, a FROM t;").trim(),
        "2|a\n3|c"
    );
    cleanup(&db);
}

#[test]
fn vacuum_into_rejects_non_empty_and_non_text_targets() {
    let db = temp_db("into-reject");
    let target = db.with_file_name("into-reject-target.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();

        // A target that already holds a database is refused.
        let mut other = Pager::open_or_create(&target).unwrap();
        executor::execute(&mut other, "CREATE TABLE u(b)").unwrap();
        drop(other);

        let err = executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display()))
            .unwrap_err();
        assert!(
            err.to_string().contains("output file already exists"),
            "unexpected error: {err}"
        );
        let err = executor::execute(&mut pager, "VACUUM INTO 123").unwrap_err();
        assert!(
            err.to_string().contains("non-text filename"),
            "unexpected error: {err}"
        );
        let err = executor::execute(&mut pager, "VACUUM INTO NULL").unwrap_err();
        assert!(
            err.to_string().contains("non-text filename"),
            "unexpected error: {err}"
        );
    }
    if require_oracle() {
        let err = sqlite3_error(&db, &format!("VACUUM INTO '{}';", target.display()));
        assert!(err.contains("output file already exists"), "oracle: {err}");
        let err = sqlite3_error(&db, "VACUUM INTO 123;");
        assert!(err.contains("non-text filename"), "oracle: {err}");
        let err = sqlite3_error(&db, "VACUUM INTO NULL;");
        assert!(err.contains("non-text filename"), "oracle: {err}");
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn vacuum_applies_a_pending_page_size_with_reserved_space() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("pending-reserved");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create_with(&db, 4096, 32).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        for i in 0..200 {
            executor::execute(&mut pager, &format!("INSERT INTO t VALUES ({i})")).unwrap();
        }

        executor::execute(&mut pager, "PRAGMA page_size = 8192").unwrap();
        // The new size is pending: reads still report the old one.
        assert_eq!(query(&mut pager, "PRAGMA page_size"), "4096");

        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(query(&mut pager, "PRAGMA page_size"), "8192");
        assert_eq!(pager.header().page_size, 8192);
        // The reserved tail of every page survives the rebuild.
        assert_eq!(pager.header().reserved_space, 32);
        assert_eq!(pager.header().freelist_pages, 0);
        assert_eq!(query(&mut pager, "SELECT count(*) FROM t"), "200");
        assert_eq!(query(&mut pager, "SELECT sum(a) FROM t"), "19900");
    }
    assert_eq!(header_byte(&db, 20), 32);
    assert_eq!(sqlite3(&db, "PRAGMA page_size;").trim(), "8192");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_reserved_space() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("reserved");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create_with(&db, 4096, 32).unwrap();
        assert_eq!(pager.header().reserved_space, 32);
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        let values = (0..100)
            .map(|i| format!("({i})"))
            .collect::<Vec<_>>()
            .join(", ");
        executor::execute(&mut pager, &format!("INSERT INTO t VALUES {values}")).unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 50").unwrap();

        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(pager.header().page_size, 4096);
        assert_eq!(pager.header().reserved_space, 32);
        assert_eq!(pager.header().freelist_pages, 0);
        assert_eq!(query(&mut pager, "SELECT count(*) FROM t"), "99");
    }
    assert_eq!(header_byte(&db, 20), 32);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "99");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    // The oracle's own VACUUM keeps the reserved bytes as well.
    let copy = db.with_file_name("reserved-oracle.db");
    let _ = fs::remove_file(&copy);
    fs::copy(&db, &copy).unwrap();
    sqlite3(&copy, "VACUUM;");
    assert_eq!(header_byte(&copy, 20), 32);
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_without_rowid_desc_collated_primary_key() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("wr-desc-collate");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE w(k TEXT COLLATE NOCASE, n INTEGER, v TEXT, \
             PRIMARY KEY (k DESC, n)) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO w VALUES ('a', 1, 'x'), ('A', 2, 'y'), ('b', 3, 'z'), ('c', 4, 'w')",
        )
        .unwrap();
        executor::execute(&mut pager, "DELETE FROM w WHERE k = 'b'").unwrap();
        let schema_before = query(&mut pager, "SELECT sql FROM sqlite_schema WHERE name = 'w'");
        assert!(schema_before.contains("DESC"));
        assert!(schema_before.contains("NOCASE"));
        assert!(schema_before.contains("WITHOUT ROWID"));

        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(
            query(&mut pager, "SELECT sql FROM sqlite_schema WHERE name = 'w'"),
            schema_before
        );
        assert_eq!(
            query(
                &mut pager,
                "SELECT k, n, v FROM w ORDER BY k COLLATE NOCASE DESC, n"
            ),
            "c|4|w\na|1|x\nA|2|y"
        );
    }
    assert_matches_oracle(
        &db,
        "SELECT k, n, v FROM w ORDER BY k COLLATE NOCASE DESC, n;",
    );
    assert_matches_oracle(&db, "SELECT n, v FROM w WHERE k = 'a';");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_desc_and_collated_indexes() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("desc-index");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT)").unwrap();
        executor::execute(&mut pager, "CREATE INDEX t_a_desc ON t(a DESC)").unwrap();
        executor::execute(
            &mut pager,
            "CREATE INDEX t_a_nocase ON t(a COLLATE NOCASE DESC)",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t VALUES (1, 'B'), (2, 'a'), (3, 'A'), (4, 'c')",
        )
        .unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE id = 4").unwrap();

        let schema_before = query(
            &mut pager,
            "SELECT name || ':' || sql FROM sqlite_schema WHERE type = 'index' ORDER BY name",
        );
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(
            query(
                &mut pager,
                "SELECT name || ':' || sql FROM sqlite_schema WHERE type = 'index' ORDER BY name"
            ),
            schema_before
        );
        // The surviving rows are still readable in DESC index order.
        assert_eq!(
            query(&mut pager, "SELECT a FROM t ORDER BY a DESC"),
            "a\nB\nA"
        );
    }
    assert_matches_oracle(&db, "SELECT a FROM t ORDER BY a DESC;");
    assert_matches_oracle(&db, "SELECT id FROM t WHERE a = 'A';");
    assert_matches_oracle(
        &db,
        "SELECT id FROM t WHERE a = 'A' COLLATE NOCASE ORDER BY id;",
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_triggers_views_autoincrement_and_header_ids() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("preserve-rich");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "PRAGMA user_version = 7").unwrap();
        executor::execute(&mut pager, "PRAGMA application_id = 42").unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT UNIQUE)",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE log(id INTEGER PRIMARY KEY, msg TEXT)",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE VIEW v AS SELECT id, a FROM t").unwrap();
        executor::execute(
            &mut pager,
            "CREATE TRIGGER tr_ins AFTER INSERT ON t BEGIN INSERT INTO log(msg) VALUES (new.a); END",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "CREATE TRIGGER tr_del AFTER DELETE ON t BEGIN INSERT INTO log(msg) VALUES ('del:' || old.a); END",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t(a) VALUES ('x'), ('y'), ('z')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'y'").unwrap();

        let schema_before = query(
            &mut pager,
            "SELECT type || ':' || name || ':' || tbl_name FROM sqlite_schema \
             WHERE name NOT LIKE 'sqlite_%' ORDER BY name",
        );
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(
            query(
                &mut pager,
                "SELECT type || ':' || name || ':' || tbl_name FROM sqlite_schema \
                 WHERE name NOT LIKE 'sqlite_%' ORDER BY name"
            ),
            schema_before
        );
        assert_eq!(query(&mut pager, "PRAGMA user_version"), "7");
        assert_eq!(query(&mut pager, "PRAGMA application_id"), "42");
        assert_eq!(
            query(
                &mut pager,
                "SELECT seq FROM sqlite_sequence WHERE name = 't'"
            ),
            "3"
        );
        assert_eq!(
            query(&mut pager, "SELECT id, a FROM v ORDER BY id"),
            "1|x\n3|z"
        );
        assert_eq!(query(&mut pager, "SELECT count(*) FROM log"), "4");

        // Triggers still fire on the rebuilt database.
        executor::execute(&mut pager, "INSERT INTO t(a) VALUES ('w')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'z'").unwrap();
        assert_eq!(
            query(&mut pager, "SELECT msg FROM log ORDER BY id"),
            "x\ny\nz\ndel:y\nw\ndel:z"
        );
        assert_eq!(
            query(
                &mut pager,
                "SELECT seq FROM sqlite_sequence WHERE name = 't'"
            ),
            "4"
        );
    }
    assert_eq!(sqlite3(&db, "PRAGMA user_version;").trim(), "7");
    assert_eq!(sqlite3(&db, "PRAGMA application_id;").trim(), "42");
    assert_eq!(
        sqlite3(&db, "SELECT seq FROM sqlite_sequence WHERE name = 't';").trim(),
        "4"
    );
    assert_eq!(
        sqlite3(
            &db,
            "SELECT group_concat(msg, ',') FROM (SELECT msg FROM log ORDER BY id);"
        )
        .trim(),
        "x,y,z,del:y,w,del:z"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_after_a_big_delete_shrinks_and_zeroes_the_freelist() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("big-delete");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    for batch in 0..40 {
        let values = (0..50)
            .map(|i| format!("('{}')", batch * 50 + i))
            .collect::<Vec<_>>()
            .join(", ");
        executor::execute(&mut pager, &format!("INSERT INTO t VALUES {values}")).unwrap();
    }
    executor::execute(&mut pager, "DELETE FROM t WHERE rowid > 100").unwrap();
    let before_pages = pager.db_size_pages();
    let before_free = pager.header().freelist_pages;
    assert!(before_free > 0, "the test needs free pages");
    drop(pager);

    // Snapshot the bloated file so the oracle can measure it too.
    let before_copy = db.with_file_name("big-delete-before.db");
    let _ = fs::remove_file(&before_copy);
    fs::copy(&db, &before_copy).unwrap();

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(pager.header().freelist_pages, 0);
        assert!(
            pager.db_size_pages() < before_pages,
            "page count did not shrink: {} -> {}",
            before_pages,
            pager.db_size_pages()
        );
        assert_eq!(query(&mut pager, "SELECT count(*) FROM t"), "100");
    }

    let oracle_before = pragma_u32(&before_copy, "page_count");
    let oracle_after = pragma_u32(&db, "page_count");
    assert_eq!(before_pages, oracle_before);
    assert!(oracle_after < oracle_before);
    assert_eq!(pragma_u32(&db, "freelist_count"), 0);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "100");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[cfg(unix)]
#[test]
fn vacuum_into_from_a_read_only_source() {
    use std::os::unix::fs::PermissionsExt;

    if !require_oracle() {
        return;
    }
    let db = temp_db("readonly-source");
    let copy = db.with_file_name("readonly-source-copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&copy);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES ('x'), ('y')").unwrap();
    }
    // Only the target needs write access.
    fs::set_permissions(&db, fs::Permissions::from_mode(0o444)).unwrap();
    {
        let mut pager = Pager::open(&db).unwrap();
        assert!(!pager.is_writable());
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", copy.display())).unwrap();
    }
    fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(sqlite3(&copy, "SELECT a FROM t ORDER BY a;").trim(), "x\ny");
    assert_eq!(sqlite3(&copy, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[cfg(unix)]
#[test]
fn vacuum_keeps_permissions_and_symlinks() {
    use std::os::unix::fs::PermissionsExt;

    if !require_oracle() {
        return;
    }
    let db = temp_db("permissions-symlink");
    let link = db.with_file_name("permissions-link.db");
    for path in [&db, &link] {
        let _ = fs::remove_file(path);
    }
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (7)").unwrap();
    }
    fs::set_permissions(&db, fs::Permissions::from_mode(0o604)).unwrap();
    std::os::unix::fs::symlink(&db, &link).unwrap();

    // Open through the symlink: the rebuild happens in place on the target.
    let mut pager = Pager::open_rw(&link).unwrap();
    executor::execute(&mut pager, "VACUUM").unwrap();
    drop(pager);

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlink was replaced by a regular file"
    );
    assert_eq!(
        fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o604
    );
    assert_eq!(sqlite3(&db, "SELECT a FROM t;").trim(), "7");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_of_an_empty_database() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("empty");
    let target = db.with_file_name("empty-into.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        assert_eq!(pager.db_size_pages(), 1);
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(pager.db_size_pages(), 1);
        assert_eq!(pager.header().freelist_pages, 0);
    }
    assert_eq!(sqlite3(&db, "PRAGMA page_count;").trim(), "1");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    // VACUUM INTO also yields a single-page database from an empty source.
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap();
    }
    assert_eq!(sqlite3(&target, "PRAGMA page_count;").trim(), "1");
    assert_eq!(sqlite3(&target, "PRAGMA integrity_check;").trim(), "ok");

    // The oracle agrees about an empty database.
    let oracle_db = db.with_file_name("empty-oracle.db");
    let _ = fs::remove_file(&oracle_db);
    sqlite3(&oracle_db, "VACUUM;");
    assert_eq!(sqlite3(&oracle_db, "PRAGMA page_count;").trim(), "1");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_the_connection_journal_mode() {
    let db = temp_db("journal-mode");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1), (2)").unwrap();
        for mode in ["truncate", "persist", "delete"] {
            assert_eq!(
                query(&mut pager, &format!("PRAGMA journal_mode = {mode}")),
                mode
            );
            executor::execute(&mut pager, "VACUUM").unwrap();
            // The rebuild never resets the connection's journal mode.
            assert_eq!(query(&mut pager, "PRAGMA journal_mode"), mode);
            assert_eq!(
                query(
                    &mut pager,
                    "SELECT group_concat(a) FROM (SELECT a FROM t ORDER BY a)"
                ),
                "1,2"
            );
        }
    }
    if require_oracle() {
        assert_eq!(sqlite3(&db, "SELECT group_concat(a) FROM t;").trim(), "1,2");
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn vacuum_bumps_the_schema_version_and_drops_the_cached_schema() {
    let db = temp_db("schema-version");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    executor::execute(&mut pager, "CREATE INDEX t_a ON t(a)").unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (1), (2)").unwrap();
    let before: u32 = query(&mut pager, "PRAGMA schema_version").parse().unwrap();
    // Fill the schema and table-definition caches before rebuilding.
    assert_eq!(query(&mut pager, "SELECT a FROM t WHERE a = 2"), "2");
    assert!(pager.table_def("t").unwrap().is_some());

    executor::execute(&mut pager, "VACUUM").unwrap();

    let after: u32 = query(&mut pager, "PRAGMA schema_version").parse().unwrap();
    assert_eq!(after, before.wrapping_add(1));
    // The cached schema was dropped: the table and its index still work.
    assert_eq!(query(&mut pager, "SELECT a FROM t WHERE a = 2"), "2");
    executor::execute(&mut pager, "INSERT INTO t VALUES (3)").unwrap();
    assert_eq!(query(&mut pager, "SELECT a FROM t WHERE a = 3"), "3");
    drop(pager);
    if require_oracle() {
        assert_eq!(
            sqlite3(&db, "PRAGMA schema_version;").trim(),
            after.to_string()
        );
        assert_eq!(sqlite3(&db, "SELECT a FROM t WHERE a = 2;").trim(), "2");
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[test]
fn vacuum_into_writes_the_next_schema_version() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("into-schema-version");
    let target = db.with_file_name("into-schema-version-copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    let source = {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
        let source: u32 = query(&mut pager, "PRAGMA schema_version").parse().unwrap();
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap();
        source
    };
    // VACUUM INTO is a fresh database, so it gets the source's next cookie.
    assert_eq!(pragma_u32(&target, "schema_version"), source + 1);
    // The source keeps its own cookie.
    assert_eq!(pragma_u32(&db, "schema_version"), source);
    assert_eq!(sqlite3(&target, "SELECT a FROM t;").trim(), "1");
    assert_eq!(sqlite3(&target, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_preserves_incremental_auto_vacuum() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("auto-vacuum-incremental");
    let target = db.with_file_name("auto-vacuum-incremental-copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    sqlite3(
        &db,
        "PRAGMA auto_vacuum = 2; CREATE TABLE t(a); \
         INSERT INTO t VALUES (1), (2), (3); DELETE FROM t WHERE a = 2;",
    );
    let mut pager = Pager::open_rw(&db).unwrap();
    assert_eq!(query(&mut pager, "PRAGMA auto_vacuum"), "2");
    executor::execute(&mut pager, "VACUUM").unwrap();
    assert_eq!(query(&mut pager, "PRAGMA auto_vacuum"), "2");
    executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap();
    drop(pager);
    assert_eq!(pragma_u32(&db, "auto_vacuum"), 2);
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&target, "SELECT a FROM t ORDER BY a;").trim(),
        "1\n3"
    );
    assert_eq!(pragma_u32(&target, "auto_vacuum"), 2);
    assert_eq!(sqlite3(&target, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_into_refuses_inside_a_savepoint() {
    let db = temp_db("into-savepoint");
    let target = db.with_file_name("into-savepoint-copy.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
        executor::execute(&mut pager, "SAVEPOINT s").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (2)").unwrap();
        let err = executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display()))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot VACUUM from within a transaction"),
            "unexpected error: {err}"
        );
        assert!(!target.exists(), "the refused VACUUM INTO wrote a target");
        // The refused statement neither committed nor dropped the savepoint.
        assert_eq!(pager.savepoint_count(), 1);
        assert_eq!(
            query(
                &mut pager,
                "SELECT group_concat(a) FROM (SELECT a FROM t ORDER BY a)"
            ),
            "1,2"
        );
        executor::execute(&mut pager, "ROLLBACK TO s").unwrap();
        executor::execute(&mut pager, "RELEASE s").unwrap();
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap();
    }
    if require_oracle() {
        assert_eq!(sqlite3(&target, "SELECT a FROM t;").trim(), "1");
        assert_eq!(sqlite3(&target, "PRAGMA integrity_check;").trim(), "ok");
        let err = sqlite3_error(&db, "SAVEPOINT s; VACUUM INTO 'refused.db';");
        assert!(
            err.contains("cannot VACUUM from within a transaction"),
            "oracle: {err}"
        );
    }
    cleanup(&db);
}

#[test]
fn vacuum_failure_keeps_the_pager_and_the_pending_page_size() {
    let db = temp_db("pending-failure");
    let target = db.with_file_name("pending-failure-taken.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(&target);
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
    executor::execute(&mut pager, "PRAGMA page_size = 1024").unwrap();
    fs::write(&target, b"not empty").unwrap();

    let err =
        executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap_err();
    assert!(
        err.to_string().contains("output file already exists"),
        "unexpected error: {err}"
    );
    // The source pager is untouched and still usable, and the failed
    // statement did not consume the pending page size.
    assert_eq!(query(&mut pager, "SELECT a FROM t"), "1");
    assert_eq!(pager.pending_page_size(), Some(1024));
    executor::execute(&mut pager, "VACUUM").unwrap();
    assert_eq!(pager.header().page_size, 1024);
    assert_eq!(query(&mut pager, "SELECT a FROM t"), "1");
    drop(pager);
    if require_oracle() {
        assert_eq!(sqlite3(&db, "PRAGMA page_size;").trim(), "1024");
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
    cleanup(&db);
}

#[cfg(unix)]
#[test]
fn vacuum_rewrites_in_place_through_hard_links() {
    use std::os::unix::fs::MetadataExt;

    if !require_oracle() {
        return;
    }
    let db = temp_db("hard-link");
    let link = db.with_file_name("hard-link-2.db");
    for path in [&db, &link] {
        let _ = fs::remove_file(path);
    }
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (7)").unwrap();
    }
    fs::hard_link(&db, &link).unwrap();
    let inode = fs::metadata(&db).unwrap().ino();

    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(&mut pager, "VACUUM").unwrap();
    drop(pager);

    // A true in-place rewrite: the inode (and thus the other link) is kept.
    assert_eq!(fs::metadata(&db).unwrap().ino(), inode);
    assert_eq!(fs::metadata(&link).unwrap().ino(), inode);
    assert_eq!(sqlite3(&link, "SELECT a FROM t;").trim(), "7");
    assert_eq!(sqlite3(&link, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_coerces_page_size_512_with_reserved_space() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("page512-reserved");
    let oracle_db = db.with_file_name("page512-reserved-oracle.db");
    for path in [&db, &oracle_db] {
        let _ = fs::remove_file(path);
    }
    {
        let mut pager = Pager::open_or_create_with(&db, 4096, 64).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        let values = (0..50)
            .map(|i| format!("({i})"))
            .collect::<Vec<_>>()
            .join(", ");
        executor::execute(&mut pager, &format!("INSERT INTO t VALUES {values}")).unwrap();
    }
    fs::copy(&db, &oracle_db).unwrap();

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "PRAGMA page_size = 512").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(pager.header().reserved_space, 64);
        assert_eq!(pager.header().freelist_pages, 0);
        assert_eq!(query(&mut pager, "SELECT count(*) FROM t"), "50");
    }

    // The oracle decides what 512 bytes with 64 reserved turns into.
    let oracle_output = sqlite3(
        &oracle_db,
        "PRAGMA page_size = 512; VACUUM; PRAGMA page_size;",
    );
    let oracle_page_size = oracle_output.lines().last().unwrap().trim();
    assert_eq!(
        pragma_u32(&db, "page_size").to_string(),
        oracle_page_size,
        "oracle output: {oracle_output}"
    );
    assert_eq!(header_byte(&db, 20), 64);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "50");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_of_an_empty_database_applies_pending_page_size() {
    if !require_oracle() {
        return;
    }
    let db = temp_db("empty-page-size");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        assert_eq!(pager.db_size_pages(), 1);
        executor::execute(&mut pager, "PRAGMA page_size = 8192").unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
        assert_eq!(pager.header().page_size, 8192);
        assert_eq!(pager.db_size_pages(), 1);
    }
    assert_eq!(sqlite3(&db, "PRAGMA page_size;").trim(), "8192");
    assert_eq!(sqlite3(&db, "PRAGMA page_count;").trim(), "1");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn vacuum_in_wal_mode_ignores_pending_page_size_but_into_applies_it() {
    if !require_oracle() {
        return;
    }
    let database = temp_db("wal-pending");
    let copy = database.with_file_name("wal-pending-copy.db");
    let target = database.with_file_name("wal-pending-target.db");
    for path in [
        database.clone(),
        copy.clone(),
        target.clone(),
        sidecar(&copy, "-wal"),
        sidecar(&copy, "-shm"),
        sidecar(&database, "-shm"),
    ] {
        let _ = fs::remove_file(path);
    }

    // Snapshot the database and its WAL while the oracle still holds it,
    // so our pager opens in WAL mode.
    let script = format!(
        "PRAGMA journal_mode=wal;\n\
         CREATE TABLE t(a);\n\
         INSERT INTO t VALUES (1),(2),(3);\n\
         DELETE FROM t WHERE a = 2;\n\
         .shell cp {database} {copy}\n\
         .shell cp {database}-wal {copy}-wal\n",
        database = database.display(),
        copy = copy.display(),
    );
    let (_, stderr, ok) = sqlite3_script(&database, &script);
    assert!(ok, "oracle script failed: {stderr}");
    assert!(fs::metadata(sidecar(&copy, "-wal")).unwrap().len() > 0);

    let mut pager = Pager::open_rw(&copy).unwrap();
    assert!(pager.has_wal());
    assert_eq!(query(&mut pager, "PRAGMA page_size"), "4096");
    executor::execute(&mut pager, "PRAGMA page_size = 1024").unwrap();

    // A plain VACUUM of a WAL database ignores the pending page size and
    // consumes it.
    executor::execute(&mut pager, "VACUUM").unwrap();
    assert_eq!(pager.header().page_size, 4096);
    assert_eq!(pager.pending_page_size(), None);
    assert_eq!(query(&mut pager, "PRAGMA journal_mode"), "wal");
    assert_eq!(query(&mut pager, "SELECT group_concat(a) FROM t"), "1,3");

    // VACUUM INTO still honours it, and the copy is a rollback database.
    executor::execute(&mut pager, "PRAGMA page_size = 2048").unwrap();
    executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).unwrap();
    assert_eq!(query(&mut pager, "PRAGMA page_size"), "4096");
    assert_eq!(query(&mut pager, "PRAGMA journal_mode"), "wal");
    drop(pager);
    assert_eq!(sqlite3(&target, "PRAGMA page_size;").trim(), "2048");
    assert_eq!(sqlite3(&target, "PRAGMA journal_mode;").trim(), "delete");
    assert_eq!(
        sqlite3(&target, "SELECT group_concat(a) FROM t;").trim(),
        "1,3"
    );
    assert_eq!(sqlite3(&target, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&database);
}

#[test]
fn vacuum_failure_leaves_the_source_intact_and_an_empty_target() {
    let db = temp_db("corrupt-source");
    let target = db.with_file_name("corrupt-target.db");
    for path in [&db, &target] {
        let _ = fs::remove_file(path);
    }
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
        let values = (0..200)
            .map(|i| format!("('{}')", "x".repeat(80) + &i.to_string()))
            .collect::<Vec<_>>()
            .join(", ");
        executor::execute(&mut pager, &format!("INSERT INTO t VALUES {values}")).unwrap();
    }
    // Damage the last page's type byte: the header and schema still load,
    // but the table b-tree cannot be walked, so VACUUM fails midway.
    let bytes = fs::read(&db).unwrap();
    let length = bytes.len();
    let page_size = bytes[16..18]
        .iter()
        .fold(0u64, |size, byte| (size << 8) | u64::from(*byte)) as usize;
    assert!(length > page_size, "the test needs a multi-page database");
    let last_page_offset = length - page_size;
    let mut file = fs::OpenOptions::new().write(true).open(&db).unwrap();
    file.seek(std::io::SeekFrom::Start(last_page_offset as u64))
        .unwrap();
    file.write_all(&[0xff]).unwrap();
    file.sync_all().unwrap();
    let corrupt = fs::read(&db).unwrap();

    let mut pager = Pager::open_rw(&db).unwrap();
    assert!(executor::execute(&mut pager, "VACUUM").is_err());
    drop(pager);
    // The failed in-place VACUUM neither changed the file nor left scratch.
    assert_eq!(fs::read(&db).unwrap(), corrupt);
    let scratch = db.with_file_name(format!(".rusty-vacuum-{}", std::process::id()));
    assert!(!scratch.exists(), "the VACUUM scratch file was left behind");

    let mut pager = Pager::open_rw(&db).unwrap();
    assert!(executor::execute(&mut pager, &format!("VACUUM INTO '{}'", target.display())).is_err());
    drop(pager);
    // The target is rolled back to an empty database, not left half-written.
    assert_eq!(fs::metadata(&target).unwrap().len(), 0);
    assert_eq!(fs::read(&db).unwrap(), corrupt);

    if require_oracle() {
        let oracle_target = db.with_file_name("corrupt-target-oracle.db");
        let _ = fs::remove_file(&oracle_target);
        let err = sqlite3_error(&db, &format!("VACUUM INTO '{}';", oracle_target.display()));
        assert!(
            err.contains("malformed") || err.contains("disk image"),
            "oracle: {err}"
        );
        assert_eq!(fs::metadata(&oracle_target).unwrap().len(), 0);
    }
    cleanup(&db);
}
