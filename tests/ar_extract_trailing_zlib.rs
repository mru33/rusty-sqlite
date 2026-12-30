//! Differential test: `.ar -x` must reject a zlib stream that has trailing
//! bytes between the DEFLATE end and the Adler-32 trailer. Oracle SQLite's
//! shell reports an uncompress error; our CLI must not silently accept the
//! corrupted member.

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

fn make_bad_sqlar(db: &Path) {
    // "hello world" deflated as a fixed-huffman zlib stream, with one extra
    // 0xFF byte inserted before the 4-byte Adler-32 trailer. The uncompressed
    // size is 11 but the stored blob is 20 bytes, so extract must decompress.
    let bad: Vec<u8> = vec![
        0x78, 0x9c, // zlib header
        0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, // deflate ("hello world")
        0x28, 0xcf, 0x2f, 0xca, 0x49, 0x01, 0x00, // deflate cont.
        0xff, // spurious trailing byte before the Adler-32
        0x1a, 0x0b, 0x04, 0x5d, // Adler-32
    ];
    let status = Command::new(sqlite3_bin())
        .arg(db)
        .arg("CREATE TABLE sqlar(name TEXT PRIMARY KEY, mode INT, mtime INT, sz INT, data BLOB);")
        .status()
        .expect("failed to create sqlar table with oracle");
    assert!(status.success());
    // Insert via python-less path: use our own built binary? No - use sqlite3.
    // We need to bind a blob; easiest is to use the sqlite3 CLI's readfile-like
    // approach is not available. Use a hex literal.
    let mut hex = String::new();
    for byte in &bad {
        use std::fmt::Write as _;
        write!(hex, "{byte:02X}").expect("write to String cannot fail");
    }
    let sql = format!(
        "INSERT INTO sqlar VALUES('h.txt', 33188, 0, 11, X'{hex}');"
    );
    let status = Command::new(sqlite3_bin())
        .arg(db)
        .arg(&sql)
        .status()
        .expect("failed to insert sqlar row with oracle");
    assert!(status.success());
}

fn extract(bin: &Path, db: &Path, out_dir: &Path) -> (bool, String) {
    let output = Command::new(bin)
        .arg(db)
        .arg(format!(".ar -x -C {}", out_dir.display()))
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()));
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

#[test]
fn ar_extract_rejects_trailing_bytes_before_zlib_adler32() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-ar-trailing-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("bad.sqlar");
    make_bad_sqlar(&db);

    let out_o = dir.join("out_o");
    let out_r = dir.join("out_r");
    fs::create_dir_all(&out_o).unwrap();
    fs::create_dir_all(&out_r).unwrap();

    let (o_ok, o_text) = extract(&sqlite3_bin(), &db, &out_o);
    let (r_ok, r_text) = extract(&our_bin(), &db, &out_r);

    // Oracle must reject the corrupted member.
    assert!(
        !o_ok,
        "oracle should reject trailing zlib bytes, got success; output: {o_text}"
    );
    // Our CLI must also reject it (not silently extract).
    assert!(
        !r_ok,
        "our .ar -x should reject trailing zlib bytes like oracle, got success; output: {r_text}\noracle output: {o_text}"
    );
    // And the file must not have been extracted.
    assert!(
        !out_r.join("h.txt").exists(),
        "corrupted member must not be extracted"
    );
}
