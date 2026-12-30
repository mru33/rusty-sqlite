//! Differential test: DROP COLUMN must fail when a partial index WHERE
//! clause references the column (oracle: ./no rust/sqlite3, 3.55.0).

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
        "rusty-sqlite-alter-partial-{name}-{}",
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
fn drop_column_referenced_by_partial_index_where_is_rejected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("where");
    let setup = "CREATE TABLE t(a, b);\nCREATE INDEX i ON t(b) WHERE a > 0;\nINSERT INTO t VALUES(1,2),(0,3);\n";
    let drop = "ALTER TABLE t DROP COLUMN a;\n";

    // Oracle: must fail.
    let ref_db = dir.join("ref.db");
    let (_, setup_err) = sqlite3_stdin(&ref_db, setup);
    assert!(setup_err.trim().is_empty(), "oracle setup failed: {setup_err}");
    let (_, ref_err) = sqlite3_stdin(&ref_db, drop);
    assert!(
        !ref_err.trim().is_empty(),
        "oracle should reject DROP COLUMN referenced by partial index WHERE"
    );
    assert!(
        ref_err.contains("error in index i after drop column: no such column: a"),
        "unexpected oracle error: {ref_err}"
    );

    // Ours: must fail the same way and leave schema/data intact.
    let our_db = dir.join("ours.db");
    let mut pager = Pager::open_or_create(&our_db).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    let err = executor::execute_all(&mut pager, drop).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("error in index i after drop column: no such column: a"),
        "unexpected error: {msg}"
    );

    // Schema and data must be unchanged.
    let schema = executor::execute_all(
        &mut pager,
        "SELECT sql FROM sqlite_schema WHERE type='index' AND name='i';",
    )
    .unwrap();
    assert_eq!(schema[0].rows[0][0].to_cli_string(), "CREATE INDEX i ON t(b) WHERE a > 0");
    let rows = executor::execute_all(&mut pager, "SELECT a, b FROM t ORDER BY rowid;").unwrap();
    let got: Vec<String> = rows[0]
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    assert_eq!(got, vec!["1|2".to_string(), "0|3".to_string()]);

    let _ = fs::remove_dir_all(dir);
}
