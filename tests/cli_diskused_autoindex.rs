//! Differential test for `.diskused` implied-index classification.

use std::{fs, path::PathBuf, process::Command};

const SQLITE3: &str = "no rust/sqlite3";

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-cli-diskused-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn cli_diskused_counts_autoindex_as_implied() {
    let db = setup("autoindex");
    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("create table t(a integer primary key, b unique); insert into t values(1,2);")
        .status()
        .expect("failed to create fixture");
    assert!(status.success(), "oracle failed to create fixture");

    let oracle = Command::new(SQLITE3)
        .arg(&db)
        .arg(".diskused")
        .output()
        .expect("failed to run oracle .diskused");
    assert!(
        oracle.status.success(),
        "oracle .diskused failed: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );

    let ours = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .arg(".diskused")
        .output()
        .expect("failed to run rusty-sqlite .diskused");
    assert!(
        ours.status.success(),
        "rusty-sqlite .diskused failed: {}{}",
        String::from_utf8_lossy(&ours.stderr),
        String::from_utf8_lossy(&ours.stdout)
    );

    let oracle_out = String::from_utf8(oracle.stdout).unwrap();
    let ours_out = String::from_utf8(ours.stdout).unwrap();
    assert_eq!(ours_out, oracle_out);
}
