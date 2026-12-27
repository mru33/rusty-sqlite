//! Differential: in-memory image opening must resolve the database size from
//! the header the same way SQLite does (trusted only when the version-valid-for
//! counter matches the change counter and the size is non-zero; a trusted size
//! larger than the image is malformed corruption).

use std::{fs, path::PathBuf, process::Command};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    std::path::Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-memory-image-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn be_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn put_be_u32(bytes: &mut [u8], off: usize, v: u32) {
    bytes[off..off + 4].copy_from_slice(&v.to_be_bytes());
}

#[test]
fn memory_image_rejects_trusted_header_larger_than_image() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("oversize");
    let db = dir.join("db.sqlite");
    let out = Command::new(SQLITE3)
        .arg(&db)
        .arg("create table t(x); insert into t values(1);")
        .output()
        .expect("run sqlite3");
    assert!(out.status.success(), "oracle setup failed: {}", String::from_utf8_lossy(&out.stderr));

    let mut image = fs::read(&db).unwrap();
    let change_counter = be_u32(&image, 24);
    // Make the in-header size trusted but larger than the actual image.
    put_be_u32(&mut image, 92, change_counter); // version-valid-for
    put_be_u32(&mut image, 28, 9999); // database size in pages

    let err = match Pager::open_memory_image(&image) {
        Ok(_) => panic!("expected malformed-image error"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("database disk image is malformed"),
        "unexpected error: {err}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn memory_image_uses_file_size_when_header_size_not_trusted() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("untrusted-size");
    let db = dir.join("db.sqlite");
    let out = Command::new(SQLITE3)
        .arg(&db)
        .arg("create table t(x); insert into t values(7);")
        .output()
        .expect("run sqlite3");
    assert!(out.status.success(), "oracle setup failed: {}", String::from_utf8_lossy(&out.stderr));

    let mut image = fs::read(&db).unwrap();
    let change_counter = be_u32(&image, 24);
    // Keep version-valid-for == change_counter but set db size to 0, so the
    // header size is not trusted and the real image size must be used.
    put_be_u32(&mut image, 92, change_counter);
    put_be_u32(&mut image, 28, 0);

    let mut pager = Pager::open_memory_image(&image).expect("open image");
    let rows = executor::execute(&mut pager, "select x from t;").expect("query");
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0][0].to_cli_string(), "7");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn memory_image_trusted_smaller_header_limits_db_size() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("trusted-smaller");
    let db = dir.join("db.sqlite");
    let out = Command::new(SQLITE3)
        .arg(&db)
        .arg("create table t(x); insert into t values(1); insert into t values(2);")
        .output()
        .expect("run sqlite3");
    assert!(out.status.success(), "oracle setup failed: {}", String::from_utf8_lossy(&out.stderr));

    let mut image = fs::read(&db).unwrap();
    let page_size = u16::from_be_bytes(image[16..18].try_into().unwrap()) as usize;
    assert!(image.len() >= page_size * 2, "need a multi-page db");

    let change_counter = be_u32(&image, 24);
    // Trust a header that claims only 1 page even though the image is larger.
    // Oracle treats this as a 1-page DB (the schema root is then out of range).
    put_be_u32(&mut image, 92, change_counter);
    put_be_u32(&mut image, 28, 1);

    let mut pager = Pager::open_memory_image(&image).expect("open image");
    let err = executor::execute(&mut pager, "select * from t;")
        .expect_err("trusted smaller header should hide pages beyond db size");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("malformed") || msg.contains("invalid") || msg.contains("corrupt"),
        "unexpected error: {err}"
    );

    let _ = fs::remove_dir_all(&dir);
}
