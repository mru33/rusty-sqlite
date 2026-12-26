//! Differential test: an inverted rowid range must still validate the table
//! b-tree, matching the oracle's corruption detection.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::storage::{pager::Pager, schema, table};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> std::process::Output {
    Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3")
}

fn sqlite3_ok(db: &Path, sql: &str) -> String {
    let output = sqlite3(db, sql);
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-inverted-range-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join("db.sqlite")
}

#[test]
fn inverted_range_matches_oracle_and_rejects_wrong_btree_kind() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let db = temp_db("corrupt-root");
    let _ = fs::remove_file(&db);
    sqlite3_ok(
        &db,
        "PRAGMA page_size=1024;\
         CREATE TABLE t(a);\
         CREATE INDEX ti ON t(a);\
         INSERT INTO t VALUES (1),(2),(3);",
    );

    // On a valid table, an inverted range is empty in both engines.
    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let t = entries
        .iter()
        .find(|e| e.kind == "table" && e.name == "t")
        .unwrap();
    let oracle_empty = sqlite3_ok(&db, "SELECT rowid, a FROM t WHERE rowid BETWEEN 200 AND 100;");
    assert!(oracle_empty.trim().is_empty());
    assert_eq!(
        table::scan_range(&mut pager, t.root_page, Some(200), Some(100)).unwrap(),
        Vec::new()
    );
    drop(pager);

    // Corrupt the schema so t's root page points at the index b-tree.
    let idx_root: u32 = sqlite3_ok(
        &db,
        "SELECT rootpage FROM sqlite_schema WHERE type='index' AND name='ti';",
    )
    .trim()
    .parse()
    .unwrap();
    let status = Command::new("python3")
        .arg("-c")
        .arg(format!(
            r#"
import sqlite3
db = r"{db}"
con = sqlite3.connect(db)
con.execute("PRAGMA writable_schema=ON")
con.execute(
    "UPDATE sqlite_schema SET rootpage=? WHERE type='table' AND name='t'",
    ({idx_root},),
)
con.commit()
con.close()
"#,
            db = db.display()
        ))
        .status()
        .expect("failed to run python3");
    assert!(status.success(), "python3 corruption helper failed");

    // The oracle detects the corruption even for the inverted range.
    let oracle = sqlite3(&db, "SELECT rowid, a FROM t WHERE rowid BETWEEN 200 AND 100;");
    assert!(
        !oracle.status.success(),
        "oracle unexpectedly accepted corrupted table: {}",
        String::from_utf8_lossy(&oracle.stdout)
    );

    // Our table scan must also reject it, not silently return an empty range.
    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let t = entries
        .iter()
        .find(|e| e.kind == "table" && e.name == "t")
        .unwrap();
    assert!(
        table::scan(&mut pager, t.root_page).is_err(),
        "plain scan should reject an index page used as a table root"
    );
    assert!(
        table::scan_range(&mut pager, t.root_page, Some(200), Some(100)).is_err(),
        "inverted range should reject an index page used as a table root"
    );
    assert!(
        table::lookup(&mut pager, t.root_page, 1).is_err(),
        "lookup should reject an index page used as a table root"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
