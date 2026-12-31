//! Differential test: file I/O path arguments must use raw BLOB bytes, not a
//! lossy UTF-8 re-encoding (SQLite passes `sqlite3_value_text/blob` bytes through).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-fileio-blob-path-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sqlite3_query(sql: &str) -> Vec<String> {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8");
    stdout.lines().map(std::borrow::ToOwned::to_owned).collect()
}

fn our_query(dir: &Path, name: &str, sql: &str) -> Vec<String> {
    let db = dir.join(format!("{name}.db"));
    let init = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE IF NOT EXISTS _init(x); DROP TABLE IF EXISTS _init;")
        .output()
        .expect("failed to init db with reference sqlite3");
    assert!(
        init.status.success(),
        "sqlite3 init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let mut pager = Pager::open_rw(&db).expect("failed to open the database");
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

fn hex_blob(bytes: &[u8]) -> String {
    let mut s = String::from("X'");
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02X}");
    }
    s.push('\'');
    s
}

#[test]
fn readfile_writefile_accept_non_utf8_blob_path() {
    rusty_sqlite::set_host_functions_enabled(true);
    assert!(oracle_available(), "reference sqlite3 not found");
    let dir = temp_dir("rw");
    // File name contains a raw 0x80 byte, which is not valid UTF-8.
    let mut path_bytes = dir.as_os_str().as_encoded_bytes().to_vec();
    path_bytes.extend_from_slice(b"/blob");
    path_bytes.push(0x80);
    path_bytes.extend_from_slice(b"name.txt");
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&path_bytes))
    };
    #[cfg(not(unix))]
    let path = dir.join("blobname.txt");
    fs::write(&path, b"hello").unwrap();

    let path_lit = hex_blob(&path_bytes);
    let sql = format!("SELECT typeof(readfile({path_lit})), readfile({path_lit});");
    let oracle = sqlite3_query(&sql);
    let ours = our_query(&dir, "rw", &sql);
    assert_eq!(ours, oracle, "mismatch for readfile blob path");

    // writefile through a blob path should also address the same file.
    let mut out_bytes = dir.as_os_str().as_encoded_bytes().to_vec();
    out_bytes.extend_from_slice(b"/out");
    out_bytes.push(0x80);
    out_bytes.extend_from_slice(b".txt");
    #[cfg(unix)]
    let out_path = {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&out_bytes))
    };
    #[cfg(not(unix))]
    let out_path = dir.join("out.txt");
    let out_lit = hex_blob(&out_bytes);
    let sql = format!("SELECT writefile({out_lit}, 'hi'), readfile({out_lit});");
    let oracle = sqlite3_query(&sql);
    let ours = our_query(&dir, "ww", &sql);
    assert_eq!(ours, oracle, "mismatch for writefile blob path");
    #[cfg(unix)]
    {
        assert_eq!(fs::read(&out_path).unwrap(), b"hi");
    }

    let _ = fs::remove_dir_all(&dir);
}
