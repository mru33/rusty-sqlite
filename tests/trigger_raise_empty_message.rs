//! A RAISE with an explicit empty message should surface an empty error,
//! matching the oracle's `sqlite3_errmsg()` output.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-raise-empty-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

#[test]
fn raise_abort_empty_message_matches_oracle() {
    const SQLITE3: &str = "no rust/sqlite3";
    if !Path::new(SQLITE3).exists() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let script = "CREATE TABLE t(x);\n\
                  CREATE TRIGGER tr BEFORE INSERT ON t BEGIN SELECT RAISE(ABORT,''); END;\n\
                  INSERT INTO t VALUES(1);";

    // Oracle: capture the error message.
    let ref_db = temp_db("ref");
    let _ = fs::remove_file(&ref_db);
    let output = Command::new(SQLITE3)
        .arg(&ref_db)
        .arg(script)
        .output()
        .expect("failed to run the reference sqlite3");
    let ref_err = String::from_utf8_lossy(&output.stderr).to_string();
    // Oracle prints "Error: ...: <message>" on stderr; the message is empty.
    // Normalize: extract the text after the last ": " on the last non-empty line.
    let ref_msg = ref_err
        .lines()
        .last()
        .unwrap_or("")
        .rsplit(": ")
        .next()
        .unwrap_or("");
    cleanup(&ref_db);

    // Ours.
    let our_db = temp_db("our");
    let _ = fs::remove_file(&our_db);
    let mut p = Pager::open_or_create(&our_db).unwrap();
    executor::execute(&mut p, "CREATE TABLE t(x);").unwrap();
    executor::execute(
        &mut p,
        "CREATE TRIGGER tr BEFORE INSERT ON t BEGIN SELECT RAISE(ABORT,''); END;",
    )
    .unwrap();
    let err = executor::execute(&mut p, "INSERT INTO t VALUES(1);").unwrap_err();
    let our_msg = err.to_string();
    cleanup(&our_db);

    assert_eq!(our_msg, ref_msg, "oracle stderr was: {ref_err:?}");
    assert_eq!(our_msg, "", "explicit empty RAISE message should be empty");
}
