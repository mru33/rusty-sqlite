//! Differential test: INSERT ... RETURNING works on virtual tables.
//!
//! SQLite supports RETURNING for virtual table writes; rusty-sqlite
//! previously rejected INSERT ... RETURNING on virtual tables.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager, storage::record::Value};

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
        Ok(String::from_utf8(output.stdout)
            .expect("sqlite3 output is not UTF-8")
            .trim_end_matches('\n')
            .to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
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
        "rusty-sqlite-vtab-ret-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn insert_returning_on_rtree_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} is not available");
        return;
    }

    let oracle_db = setup("oracle");
    let ours_db = setup("ours");

    let setup_sql = "CREATE VIRTUAL TABLE rt USING rtree(id,minX,maxX,minY,maxY);";
    oracle(&oracle_db, setup_sql).expect("oracle setup");
    oracle(&ours_db, setup_sql).expect("oracle setup for ours db");

    let sql = "INSERT INTO rt VALUES(1, 0.0, 1.0, 2.0, 3.0) RETURNING id, minX, maxY;";
    let oracle_result = oracle(&oracle_db, sql);
    let ours_result = ours(&ours_db, sql);

    assert_eq!(ours_result, oracle_result);
}
