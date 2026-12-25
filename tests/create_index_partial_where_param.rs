//! Differential test: partial index WHERE must not contain parameters.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-create-index-partial-param-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(sql.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn assert_rejected(name: &str, setup: &str, sql: &str) {
    let dir = temp_dir(name);
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    if !setup.is_empty() {
        executor::execute_all(&mut pager, setup).unwrap();
    }
    let ours = executor::execute_all(&mut pager, sql);
    assert!(ours.is_err(), "{name}: our engine accepted {sql:?}: {ours:?}");
    drop(pager);

    if oracle_available() {
        let ref_db = dir.join("ref.db");
        if !setup.is_empty() {
            let (_, stderr) = sqlite3_stdin(&ref_db, setup);
            assert!(
                stderr.trim().is_empty(),
                "{name}: reference setup failed: {stderr}"
            );
        }
        let (_, stderr) = sqlite3_stdin(&ref_db, sql);
        assert!(
            !stderr.trim().is_empty(),
            "{name}: reference accepted {sql:?}"
        );
        assert!(
            stderr.contains("parameters prohibited in partial index WHERE clauses"),
            "{name}: unexpected reference error: {stderr}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn partial_index_where_rejects_parameters() {
    assert_rejected(
        "qmark",
        "CREATE TABLE t(a, b);",
        "CREATE INDEX i ON t(a) WHERE a = ?1;",
    );
    assert_rejected(
        "named",
        "CREATE TABLE t(a, b);",
        "CREATE INDEX i2 ON t(a) WHERE a = :x;",
    );
}
