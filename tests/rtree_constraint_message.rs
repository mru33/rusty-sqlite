//! Differential test: rtree constraint error messages match the SQLite oracle.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn oracle_exec(db: &Path, sql: &str) {
    let out = Command::new(SQLITE3).arg(db).arg(sql).output().expect("run oracle");
    assert!(
        out.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn oracle_err(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3).arg(db).arg(sql).output().expect("run oracle");
    assert!(!output.status.success(), "oracle unexpectedly succeeded for: {sql}");
    String::from_utf8(output.stderr)
        .expect("stderr utf8")
        .trim()
        .strip_prefix("Error in 2nd command line argument: ")
        .unwrap_or_else(|| panic!("unexpected oracle stderr format for: {sql}"))
        .to_string()
}

fn our_err(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("open db");
    match executor::execute(&mut pager, sql) {
        Ok(_) => panic!("ours unexpectedly succeeded for: {sql}"),
        Err(err) => err.to_string(),
    }
}

fn our_exec(db: &Path, sql: &str) {
    let mut pager = Pager::open_or_create(db).expect("open db");
    executor::execute_all(&mut pager, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[test]
fn rtree_constraint_messages_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("rtree-constraint-message");
    let oracle = dir.join("oracle.db");
    let ours = dir.join("ours.db");
    let _ = fs::remove_file(&oracle);
    let _ = fs::remove_file(&ours);

    let setup = "CREATE VIRTUAL TABLE rt USING rtree(id,minX,maxX,minY,maxY); INSERT INTO rt VALUES(1,0,10,0,10);";
    oracle_exec(&oracle, setup);
    our_exec(&ours, setup);

    // Duplicate id -> UNIQUE constraint failed: rt.id
    let dup = "INSERT INTO rt VALUES(1,20,30,20,30);";
    assert_eq!(our_err(&ours, dup), oracle_err(&oracle, dup));

    // Invalid box (minX > maxX) -> rtree constraint failed: rt.(minX<=maxX)
    let bad_box = "INSERT INTO rt VALUES(2,10,5,0,10);";
    assert_eq!(our_err(&ours, bad_box), oracle_err(&oracle, bad_box));
}
