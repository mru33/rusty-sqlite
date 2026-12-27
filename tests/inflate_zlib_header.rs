//! Differential check: `.ar -x` rejects zlib streams with an invalid CINFO
//! window size, matching the reference SQLite shell.

use std::{
    fs,
    path::PathBuf,
    process::Command,
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_path() -> PathBuf {
    std::fs::canonicalize(SQLITE3).expect("reference sqlite3 not found")
}

fn oracle_available() -> bool {
    std::path::Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-inflate-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Build a sqlar archive containing one member whose payload is a zlib stream
/// with CINFO=8 (invalid for deflate; valid values are 0-7). The compressed
/// bytes decode to "hello world" if the header is (incorrectly) accepted.
fn make_db(db: &std::path::Path, bin: &std::path::Path) {
    let status = Command::new(bin)
        .arg(db)
        .arg("CREATE TABLE sqlar(name TEXT PRIMARY KEY, mode INT, mtime INT, sz INT, data BLOB); INSERT INTO sqlar VALUES('hello.txt', 33188, 0, 11, X'881ccb48cdc9c95728cf2fca4901001a0b045d');")
        .status()
        .expect("failed to create sqlar db");
    assert!(status.success(), "setup failed");
}

fn extract(bin: &std::path::Path, db: &std::path::Path, out: &std::path::Path) -> (bool, String, bool) {
    let output = Command::new(bin)
        .arg(db)
        .arg(".ar -x")
        .current_dir(out)
        .output()
        .expect("failed to run extractor");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let extracted = out.join("hello.txt");
    let content = fs::read(&extracted).ok();
    // "success" here means the invalid stream was accepted and the original
    // content was produced.
    let decompressed = content.as_deref() == Some(b"hello world");
    (decompressed, text, output.status.success())
}

#[test]
fn ar_extract_rejects_invalid_zlib_cinfo() {
    assert!(oracle_available(), "reference sqlite3 not found at {SQLITE3}");

    let dir = temp_dir("cinfo");
    let db = dir.join("test.db");
    let oracle = oracle_path();
    make_db(&db, &oracle);

    let oracle_out = dir.join("oracle");
    let ours_out = dir.join("ours");
    fs::create_dir_all(&oracle_out).unwrap();
    fs::create_dir_all(&ours_out).unwrap();

    let (oracle_ok, oracle_msg, _) = extract(&oracle, &db, &oracle_out);
    let ours = PathBuf::from(env!("CARGO_BIN_EXE_rusty-sqlite"));
    let (ours_ok, ours_msg, _) = extract(&ours, &db, &ours_out);

    assert_eq!(
        oracle_ok, ours_ok,
        "oracle decompressed={oracle_ok} msg={oracle_msg:?}\nours decompressed={ours_ok} msg={ours_msg:?}"
    );
    // Both should reject the invalid stream.
    assert!(!oracle_ok, "oracle unexpectedly accepted invalid CINFO: {oracle_msg}");
    assert!(!ours_ok, "our binary accepted invalid CINFO: {ours_msg}");
}
