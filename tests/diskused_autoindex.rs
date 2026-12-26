//! Differential test for `diskused()` implied-index accounting.
//!
//! A rowid table with a non-INTEGER PRIMARY KEY gets an implied
//! `sqlite_autoindex_*` index; the diskused report must count it as an
//! implied (not defined) index, matching the reference `sqlite3`.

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
    let mut pager = Pager::open(db).expect("failed to open the database");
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
        "rusty-sqlite-diskused-autoindex-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn diskused_counts_implied_autoindex_separately() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = setup("basic");
    let setup_sql = "create table t(a text primary key, b); insert into t values('x',1);";
    oracle(&db, setup_sql).expect("oracle setup failed");

    let query = "select diskused('main');";
    let our = ours(&db, query).expect("our diskused failed");
    let ora = oracle(&db, query).expect("oracle diskused failed");

    assert_eq!(
        our,
        ora.trim_end_matches('\n'),
        "diskused() report should match oracle for a table with an implied autoindex"
    );
}
