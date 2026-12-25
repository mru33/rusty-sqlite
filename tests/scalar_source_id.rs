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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-srcid-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn sqlite_source_id_matches_oracle() {
    assert!(oracle_available(), "oracle binary missing at {SQLITE3}");
    let db_o = setup("source-id-o");
    let db_r = setup("source-id-r");
    let sql = "SELECT sqlite_source_id();";
    let o = oracle(&db_o, sql).unwrap().trim_end_matches('\n').to_owned();
    let r = ours(&db_r, sql).unwrap();
    assert_eq!(r, o);
}

#[test]
fn sqlite_version_and_source_id_match_oracle() {
    assert!(oracle_available(), "oracle binary missing at {SQLITE3}");
    let db_o = setup("version-source-id-o");
    let db_r = setup("version-source-id-r");
    let sql = "SELECT sqlite_version(), sqlite_source_id();";
    let o = oracle(&db_o, sql).unwrap().trim_end_matches('\n').to_owned();
    let r = ours(&db_r, sql).unwrap();
    assert_eq!(r, o);
}
