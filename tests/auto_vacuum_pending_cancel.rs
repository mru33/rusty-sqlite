//! Differential test: a pending `auto_vacuum` mode change is cancelled when the
//! mode is set back before VACUUM (matches the SQLite reference).

use std::{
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
        "rusty-sqlite-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn our_exec(db: &Path, sql: &str) {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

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

#[test]
fn pending_auto_vacuum_change_is_cancelled() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("auto-vacuum-pending-cancel");

    // Case 1: auto_vacuum=1 on a non-empty db, request disable, then set back
    // to 1 before VACUUM. VACUUM must not disable auto-vacuum.
    let oracle = dir.join("case1_oracle.db");
    let ours = dir.join("case1_ours.db");
    let setup = "PRAGMA auto_vacuum=1; CREATE TABLE t(x); INSERT INTO t VALUES(1); INSERT INTO t VALUES(2);";
    sqlite3(&oracle, setup);
    let _ = fs::remove_file(&ours);
    our_exec(&ours, setup);
    let toggle = "PRAGMA auto_vacuum=0; PRAGMA auto_vacuum=1; VACUUM; PRAGMA auto_vacuum;";
    let oracle_out = sqlite3(&oracle, toggle).trim().to_owned();
    our_exec(&ours, "PRAGMA auto_vacuum=0; PRAGMA auto_vacuum=1; VACUUM;");
    let our_out = our_query(&ours, "PRAGMA auto_vacuum;");
    assert_eq!(oracle_out, "1", "oracle sanity");
    assert_eq!(our_out, vec!["1".to_string()], "case 1: pending disable cancelled by reset to 1");

    // Case 2: pending disable cancelled by switching to incremental (2).
    let oracle = dir.join("case2_oracle.db");
    let ours = dir.join("case2_ours.db");
    sqlite3(&oracle, setup);
    let _ = fs::remove_file(&ours);
    our_exec(&ours, setup);
    let toggle = "PRAGMA auto_vacuum=0; PRAGMA auto_vacuum=2; VACUUM; PRAGMA auto_vacuum;";
    let oracle_out = sqlite3(&oracle, toggle).trim().to_owned();
    our_exec(&ours, "PRAGMA auto_vacuum=0; PRAGMA auto_vacuum=2; VACUUM;");
    let our_out = our_query(&ours, "PRAGMA auto_vacuum;");
    assert_eq!(oracle_out, "2", "oracle sanity");
    assert_eq!(our_out, vec!["2".to_string()], "case 2: pending disable cancelled by switch to 2");

    // Case 3: auto_vacuum=0 on a non-empty db, request enable, then cancel.
    let oracle = dir.join("case3_oracle.db");
    let ours = dir.join("case3_ours.db");
    let setup0 = "PRAGMA auto_vacuum=0; CREATE TABLE t(x); INSERT INTO t VALUES(1);";
    sqlite3(&oracle, setup0);
    let _ = fs::remove_file(&ours);
    our_exec(&ours, setup0);
    let toggle = "PRAGMA auto_vacuum=1; PRAGMA auto_vacuum=0; VACUUM; PRAGMA auto_vacuum;";
    let oracle_out = sqlite3(&oracle, toggle).trim().to_owned();
    our_exec(&ours, "PRAGMA auto_vacuum=1; PRAGMA auto_vacuum=0; VACUUM;");
    let our_out = our_query(&ours, "PRAGMA auto_vacuum;");
    assert_eq!(oracle_out, "0", "oracle sanity");
    assert_eq!(our_out, vec!["0".to_string()], "case 3: pending enable cancelled by reset to 0");
}
