//! Differential test: `printf('%q'/'%Q', ...)` must treat blob/text as a
//! C string (truncate at the first embedded NUL), matching oracle sqlite3.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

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
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-printf-q-nul-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn printf_q_and_upper_q_truncate_at_embedded_nul() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();

    let cases = [
        "SELECT printf('%Q', X'00');",
        "SELECT printf('%q', X'00');",
        "SELECT printf('%Q', X'410042');",
        "SELECT printf('%q', X'410042');",
        "SELECT printf('%Q', CAST(X'410042' AS TEXT));",
        "SELECT printf('%q', CAST(X'410042' AS TEXT));",
    ];

    for sql in cases {
        let o = oracle(&db, sql).unwrap_or_else(|e| format!("ERR:{e}"));
        let r = ours(&db, sql).unwrap_or_else(|e| format!("ERR:{e}"));
        assert_eq!(o.trim(), r.trim(), "mismatch for: {sql}");
    }
}
