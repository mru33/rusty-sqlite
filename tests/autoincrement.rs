//! AUTOINCREMENT rowid allocation and `sqlite_sequence`.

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

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-autoinc-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

#[test]
fn autoincrement_never_reuses_rowids() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("reuse");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x)",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t(x) VALUES ('a'), ('b')").unwrap();
        executor::execute(&mut pager, "DELETE FROM t").unwrap();
        executor::execute(&mut pager, "INSERT INTO t(x) VALUES ('c')").unwrap();
    }

    assert_eq!(sqlite3(&db, "SELECT id, x FROM t;").trim(), "3|c");
    assert_eq!(
        sqlite3(&db, "SELECT name, seq FROM sqlite_sequence;").trim(),
        "t|3"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn autoincrement_tracks_explicit_rowids() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("explicit");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t(id) VALUES (100)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
        executor::execute(&mut pager, "INSERT INTO t(id) VALUES (5)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
    }

    assert_eq!(
        sqlite3(
            &db,
            "SELECT group_concat(id) FROM (SELECT id FROM t ORDER BY id);"
        )
        .trim(),
        "5,100,101,102"
    );
    assert_eq!(
        sqlite3(&db, "SELECT seq FROM sqlite_sequence;").trim(),
        "102"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn autoincrement_rolls_back_with_the_transaction() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("rollback");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
        executor::execute(&mut pager, "ROLLBACK").unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
    }

    assert_eq!(
        sqlite3(
            &db,
            "SELECT group_concat(id) FROM (SELECT id FROM t ORDER BY id);"
        )
        .trim(),
        "1,2"
    );
    assert_eq!(sqlite3(&db, "SELECT seq FROM sqlite_sequence;").trim(), "2");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn text_sequence_values_parse_like_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("text_seq");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
        executor::execute(
            &mut pager,
            "UPDATE sqlite_sequence SET seq = '1e5' WHERE name = 't'",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
    }

    // SQLite reads the sequence with an integer-prefix conversion: '1e5' is 1.
    assert_eq!(sqlite3(&db, "SELECT max(id) FROM t;").trim(), "2");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn autoincrement_schema_and_drop() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("drop");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
    )
    .unwrap();
    executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE name = 'sqlite_sequence';"
        )
        .trim(),
        "1"
    );

    executor::execute(&mut pager, "DROP TABLE t").unwrap();
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM sqlite_sequence;").trim(),
        "0"
    );
    assert!(executor::execute(&mut pager, "DROP TABLE sqlite_sequence").is_err());
    drop(pager);

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
