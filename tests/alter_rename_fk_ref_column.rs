//! Differential: RENAME COLUMN must not rewrite FK reference column names that
//! belong to a different table (oracle: ./no rust/sqlite3, 3.55.0).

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
        "rusty-sqlite-alter-fkref-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn rename_column_preserves_foreign_table_reference_column() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("other-table");
    let setup = "CREATE TABLE other(a);\nCREATE TABLE t(a, b REFERENCES other(a));\n";
    let alter = "ALTER TABLE t RENAME a TO c;\n";
    let query = "SELECT sql FROM sqlite_schema WHERE name='t' AND type='table';\n";

    let ref_db = dir.join("ref.db");
    let (_, err) = sqlite3_stdin(&ref_db, setup);
    assert!(err.trim().is_empty(), "oracle setup failed: {err}");
    let (_, err) = sqlite3_stdin(&ref_db, alter);
    assert!(err.trim().is_empty(), "oracle alter failed: {err}");
    let (ref_out, err) = sqlite3_stdin(&ref_db, query);
    assert!(err.trim().is_empty(), "oracle query failed: {err}");

    let our_db = dir.join("ours.db");
    let mut pager = Pager::open_or_create(&our_db).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    executor::execute_all(&mut pager, alter).unwrap();
    let res = executor::execute_all(&mut pager, query).unwrap();
    let our_out = res[0].rows[0][0].to_cli_string() + "\n";

    assert_eq!(our_out, ref_out, "schema SQL should match oracle");

    let _ = fs::remove_dir_all(dir);
}
