//! Differential test: `completion()` must not duplicate a schema object name
//! when the same name exists in both temp and main schemas. Oracle's shell
//! completion reports the name once.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(SQLITE3)
}

fn our_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/rusty-sqlite")
}

fn run(bin: &Path, db: &Path, sql: &str) -> String {
    let output = Command::new(bin)
        .arg(db)
        .arg(sql)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()));
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{} failed: {text}", bin.display());
    text
}

#[test]
fn completion_dedupes_shadowed_table_name() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-completion-shadow-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db_o = dir.join("oracle.db");
    let db_r = dir.join("ours.db");

    let script = "CREATE TABLE t(x);\nCREATE TEMP TABLE t(y);\nSELECT candidate, phase FROM completion('t') ORDER BY phase, candidate;\n";

    let oracle_out = run(&sqlite3_bin(), &db_o, script);
    let our_out = run(&our_bin(), &db_r, script);

    // Oracle reports the shadowed table name once.
    assert_eq!(
        oracle_out, our_out,
        "completion() should not duplicate a table name that exists in both temp and main schemas"
    );

    let _ = fs::remove_dir_all(&dir);
}
