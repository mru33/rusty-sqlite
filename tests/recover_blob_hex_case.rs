//! Differential test: `.recover` must spell blob literals with uppercase hex
//! like the reference SQLite shell (`X'CAFE'`, not `X'cafe'`).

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
    text
}

fn recover_insert_line(text: &str) -> String {
    text.lines()
        .find(|line| line.starts_with("INSERT OR IGNORE INTO 't'"))
        .unwrap_or("")
        .to_owned()
}

#[test]
fn recover_blob_hex_is_uppercase_like_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-recover-blob-hex-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db_o = dir.join("oracle.db");
    let db_r = dir.join("ours.db");

    let setup = "CREATE TABLE t(b); INSERT INTO t VALUES(X'cafebabe');";
    // Create DBs with oracle so schema storage differences don't mask the gap.
    let status = Command::new(sqlite3_bin())
        .arg(&db_o)
        .arg(setup)
        .status()
        .expect("oracle setup failed");
    assert!(status.success());
    let status = Command::new(sqlite3_bin())
        .arg(&db_r)
        .arg(setup)
        .status()
        .expect("oracle setup failed");
    assert!(status.success());

    let o_out = run(&sqlite3_bin(), &db_o, ".recover");
    let r_out = run(&our_bin(), &db_r, ".recover");

    let o_line = recover_insert_line(&o_out);
    let r_line = recover_insert_line(&r_out);
    assert!(
        !o_line.is_empty(),
        "oracle did not emit INSERT line; output: {o_out}"
    );
    assert_eq!(
        r_line, o_line,
        "recover blob hex casing differs from oracle\nours:   {r_line}\noracle: {o_line}\nfull ours:\n{r_out}"
    );
}
