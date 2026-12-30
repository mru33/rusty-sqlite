//! Differential test: PRAGMA `incremental_vacuum` on a read-only database must
//! report "attempt to write a readonly database", even when the database does
//! not use auto-vacuum.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    executor::execute(&mut pager, sql)
        .map(|_| String::new())
        .map_err(|error| error.to_string())
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-incvac-ro-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn make_readonly(db: &Path) {
    let mut perms = fs::metadata(db).unwrap().permissions();
    perms.set_mode(0o444);
    fs::set_permissions(db, perms).unwrap();
}

fn make_writable(db: &Path) {
    let mut perms = fs::metadata(db).unwrap().permissions();
    perms.set_mode(0o644);
    fs::set_permissions(db, perms).unwrap();
}

#[test]
fn incremental_vacuum_readonly_non_autovacuum_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("plain");
    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .status()
        .expect("failed to run the reference sqlite3");
    assert!(status.success());
    make_readonly(&db);

    let o = oracle(&db, "PRAGMA incremental_vacuum;");
    let u = ours(&db, "PRAGMA incremental_vacuum;");

    // Restore so temp cleanup isn't annoying.
    make_writable(&db);

    let o_err = o.expect_err("oracle should reject readonly incremental_vacuum");
    let u_err = u.expect_err("ours should reject readonly incremental_vacuum");
    assert!(
        o_err.contains("attempt to write a readonly database"),
        "oracle error: {o_err}"
    );
    assert_eq!(u_err, "attempt to write a readonly database");
}

#[test]
fn incremental_vacuum_readonly_autovacuum_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("auto");
    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("PRAGMA auto_vacuum=incremental; CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .status()
        .expect("failed to run the reference sqlite3");
    assert!(status.success());
    make_readonly(&db);

    let o = oracle(&db, "PRAGMA incremental_vacuum;");
    let u = ours(&db, "PRAGMA incremental_vacuum;");

    make_writable(&db);

    let o_err = o.expect_err("oracle should reject readonly incremental_vacuum");
    let u_err = u.expect_err("ours should reject readonly incremental_vacuum");
    assert!(
        o_err.contains("attempt to write a readonly database"),
        "oracle error: {o_err}"
    );
    assert_eq!(u_err, "attempt to write a readonly database");
}
