//! DROP TABLE must refuse to drop virtual-table shadow tables.
//! Differential against the reference SQLite CLI.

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
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-drop-shadow-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn sqlite3_err(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        !output.status.success(),
        "oracle unexpectedly succeeded for {sql:?}"
    );
    let mut msg = String::from_utf8_lossy(&output.stderr).into_owned();
    msg.push_str(&String::from_utf8_lossy(&output.stdout));
    msg
}

fn assert_shadow_blocked(name: &str, setup: &str, drop: &str, canonical: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let ref_db = dir.join("ref.db");
    let ours_db = dir.join("ours.db");

    let out = Command::new(SQLITE3)
        .arg(&ref_db)
        .arg(setup)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "oracle setup failed for {setup:?}: {}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let oracle = sqlite3_err(&ref_db, drop);

    let mut pager = Pager::open_or_create(&ours_db).expect("failed to open the database");
    executor::execute(&mut pager, setup).unwrap();
    let ours = executor::execute(&mut pager, drop).unwrap_err().to_string();

    let expected = format!("table {canonical} may not be dropped");
    assert!(
        oracle.contains(&expected),
        "{name}: oracle error did not contain {expected:?}: {oracle}"
    );
    assert!(
        ours.contains(&expected),
        "{name}: our error did not contain {expected:?}: {ours}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn drop_rtree_shadow_is_rejected() {
    assert_shadow_blocked(
        "rtree-node",
        "CREATE VIRTUAL TABLE rt USING rtree(id, minX, maxX)",
        "DROP TABLE rt_node",
        "rt_node",
    );
}

#[test]
fn drop_rtree_shadow_if_exists_is_rejected() {
    assert_shadow_blocked(
        "rtree-node-ifexists",
        "CREATE VIRTUAL TABLE rt USING rtree(id, minX, maxX)",
        "DROP TABLE IF EXISTS rt_node",
        "rt_node",
    );
}

#[test]
fn drop_fts5_shadow_is_rejected() {
    assert_shadow_blocked(
        "fts5-data",
        "CREATE VIRTUAL TABLE ft USING fts5(content)",
        "DROP TABLE ft_data",
        "ft_data",
    );
}
