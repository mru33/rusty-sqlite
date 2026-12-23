//! Freelist behaviour: pages released by deletes and drops are accounted for,
//! can be reused by later inserts, and corrupt trees are rejected instead of
//! hanging.
//!
//! When the reference `sqlite3` shell is available the same database is also
//! checked with it, so the tests double as an oracle comparison.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{free, pager::Pager, record::Value},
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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-freelist-{}-{name}", std::process::id()));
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

fn page_count(pager: &mut Pager) -> u32 {
    select(pager, "PRAGMA page_count").trim().parse().unwrap()
}

fn freelist_count(pager: &mut Pager) -> u32 {
    select(pager, "PRAGMA freelist_count")
        .trim()
        .parse()
        .unwrap()
}

fn integrity_ok(pager: &mut Pager) {
    assert_eq!(select(pager, "PRAGMA integrity_check"), "ok");
}

/// A deterministic, seeded payload: no randomness, but varied enough that
/// records do not all compress into the same b-tree shape.
fn seeded_text(seed: u64, len: usize) -> String {
    let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    let mut text = String::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        // Letters only: safe inside a SQL string literal.
        text.push(char::from(b'a' + ((state >> 33) % 26) as u8));
    }
    text
}

fn insert_rows(pager: &mut Pager, table: &str, rows: usize) {
    for row in 0..rows {
        let payload = seeded_text(row as u64, 900);
        executor::execute(
            pager,
            &format!("INSERT INTO {table} VALUES ({row}, '{payload}')"),
        )
        .unwrap();
    }
}

#[test]
fn deletes_and_drops_return_pages_that_later_inserts_reuse() {
    let db = temp_db("reuse");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();

    executor::execute(&mut pager, "CREATE TABLE t(id INTEGER, body TEXT)").unwrap();
    insert_rows(&mut pager, "t", 300);
    let pages_before = page_count(&mut pager);
    assert!(pages_before > 8, "the table should span many pages");
    integrity_ok(&mut pager);

    executor::execute(&mut pager, "DELETE FROM t").unwrap();
    let freed = freelist_count(&mut pager);
    assert!(freed > 0, "deleting every row must release pages");
    assert_eq!(page_count(&mut pager), pages_before, "a delete never grows");
    integrity_ok(&mut pager);

    // Filling the table again must consume the freelist, not the end of file.
    insert_rows(&mut pager, "t", 300);
    assert!(
        page_count(&mut pager) <= pages_before,
        "reinserted rows should reuse freed pages: {} > {pages_before}",
        page_count(&mut pager)
    );
    integrity_ok(&mut pager);

    executor::execute(&mut pager, "DROP TABLE t").unwrap();
    assert!(freelist_count(&mut pager) > 0, "a drop must release pages");
    integrity_ok(&mut pager);

    executor::execute(&mut pager, "CREATE TABLE u(id INTEGER, body TEXT)").unwrap();
    insert_rows(&mut pager, "u", 300);
    assert!(
        page_count(&mut pager) <= pages_before,
        "a dropped table's pages should be reused"
    );
    integrity_ok(&mut pager);
    drop(pager);
    cleanup(&db);
}

#[test]
fn oracle_database_matches_after_our_delete_and_drop() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("oracle");
    let _ = fs::remove_file(&db);
    sqlite3_stdin(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT);
         CREATE INDEX t_body ON t(body);
         WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n WHERE x < 400)
         INSERT INTO t SELECT x, printf('%.900d', x * 7919) FROM n;
         CREATE TABLE gone(a BLOB);
         INSERT INTO gone VALUES (zeroblob(20000)), (zeroblob(30000));",
    );

    // Run the same statements on two copies: one through our engine, one
    // through the reference.
    let ours = db.with_extension("ours.db");
    let reference = db.with_extension("reference.db");
    fs::copy(&db, &ours).unwrap();
    fs::copy(&db, &reference).unwrap();
    let statements = "DELETE FROM t WHERE id % 3 = 0; DROP TABLE gone;";

    {
        let mut pager = Pager::open_rw(&ours).unwrap();
        for statement in statements.split(';').filter(|s| !s.trim().is_empty()) {
            executor::execute(&mut pager, statement).unwrap();
        }
        integrity_ok(&mut pager);
        assert!(freelist_count(&mut pager) > 0);
    }
    sqlite3_stdin(&reference, statements);

    assert_eq!(
        sqlite3(&ours, "PRAGMA page_count;"),
        sqlite3(&reference, "PRAGMA page_count;"),
        "page counts diverge from the reference"
    );
    assert_eq!(sqlite3(&ours, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&reference, "PRAGMA integrity_check;").trim(), "ok");

    // And the file we produced is still usable and reuses its free pages.
    let before: u32 = sqlite3(&ours, "PRAGMA page_count;").trim().parse().unwrap();
    {
        let mut pager = Pager::open_rw(&ours).unwrap();
        let free_before = freelist_count(&mut pager);
        assert!(free_before > 0);
        executor::execute(&mut pager, "CREATE TABLE t2(id INTEGER, body TEXT)").unwrap();
        insert_rows(&mut pager, "t2", 20);
        assert!(
            freelist_count(&mut pager) < free_before,
            "inserting should consume freelist pages"
        );
        assert!(
            page_count(&mut pager) <= before,
            "inserts should reuse pages"
        );
        integrity_ok(&mut pager);
    }
    assert!(
        sqlite3(&ours, "PRAGMA page_count;")
            .trim()
            .parse::<u32>()
            .unwrap()
            <= before
    );
    assert_eq!(sqlite3(&ours, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

#[test]
fn deleting_overflow_rows_keeps_freed_pages_out_of_the_tree() {
    // Regression: an emptied leaf whose parent loses its last separator used
    // to be rebuilt while the deleted cell was still on disk. The rebuild
    // reinserted that cell, resurrecting an overflow chain that had just been
    // freed. Auto-vacuum's commit-time pointer-map rebuild exposes the clash.
    let db = temp_db("overflow-delete");
    let _ = fs::remove_file(&db);
    // Same shape as the oracle round-trip test: small pages, a secondary
    // index and overflow payloads, so leaves collapse into their parents.
    let mut pager = Pager::open_or_create_with(&db, 1024, 0).unwrap();
    executor::execute(&mut pager, "PRAGMA auto_vacuum=FULL").unwrap();
    executor::execute_all(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, body TEXT);\
         CREATE INDEX t_name ON t(name);\
         CREATE TABLE other(x TEXT);",
    )
    .unwrap();
    for row in 1..=600u64 {
        let name = format!("name {row}");
        let payload = seeded_text(row, 300 + (row as usize % 400));
        executor::execute(
            &mut pager,
            &format!("INSERT INTO t VALUES ({row}, '{name}', '{payload}')"),
        )
        .unwrap();
    }
    executor::execute(&mut pager, "INSERT INTO other SELECT 'o' || id FROM t").unwrap();
    pager.commit().unwrap();

    executor::execute(&mut pager, "DELETE FROM t WHERE id > 50").unwrap();
    // Committing runs the auto-vacuum pointer-map rebuild, which rejects a
    // page that is both live and free.
    pager.commit().unwrap();

    integrity_ok(&mut pager);
    assert_eq!(select(&mut pager, "SELECT count(*) FROM t"), "50");
    drop(pager);
    if oracle_available() {
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "50");
    }
    cleanup(&db);
}

#[test]
fn corrupt_tree_is_an_error_not_a_hang() {
    let db = temp_db("corrupt");
    let _ = fs::remove_file(&db);
    let root = {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(id INTEGER, body TEXT)").unwrap();
        insert_rows(&mut pager, "t", 200);
        let root: u32 = select(
            &mut pager,
            "SELECT rootpage FROM sqlite_schema WHERE name = 't'",
        )
        .trim()
        .parse()
        .unwrap();

        // Point the root's rightmost child at the root itself: a cycle.
        let mut page = pager.read_page(root).unwrap();
        assert_eq!(page[0], 0x05, "the root should be an interior table page");
        page[8..12].copy_from_slice(&root.to_be_bytes());
        pager.begin().unwrap();
        pager.write_page(root, &page).unwrap();
        pager.commit_transaction().unwrap();
        root
    };

    let mut pager = Pager::open_rw(&db).unwrap();
    let err = free::free_tree(&mut pager, root).unwrap_err();
    assert!(
        matches!(err, Error::InvalidDatabase(_)),
        "expected an InvalidDatabase error, got {err:?}"
    );
    drop(pager);
    cleanup(&db);
}
