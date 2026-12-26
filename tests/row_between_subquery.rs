//! Row-value BETWEEN against subquery bounds, differential against the
//! reference SQLite CLI.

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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-row-between-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("t.db")
}

fn assert_case(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping {name}: reference sqlite3 not found");
        return;
    }
    let db = setup(name);
    let o = oracle(&db, sql);
    let u = ours(&db, sql);
    match (&u, &o) {
        (Ok(u), Ok(o)) => assert_eq!(u.trim_end(), o.trim_end(), "mismatch for {sql}"),
        (Err(_), Err(_)) => {}
        _ => panic!("mismatch for {sql}: ours={u:?} oracle={o:?}"),
    }
    let _ = fs::remove_file(&db);
}

#[test]
fn row_between_subquery_bounds() {
    // Row value compared against scalar subquery bounds.
    assert_case("both", "SELECT (1,2) BETWEEN (SELECT 1,1) AND (SELECT 2,2);");
    assert_case("low_only", "SELECT (1,2) BETWEEN (SELECT 1,1) AND (2,2);");
    assert_case("high_only", "SELECT (1,2) BETWEEN (1,1) AND (SELECT 2,2);");
    assert_case("not", "SELECT (1,2) NOT BETWEEN (SELECT 1,1) AND (SELECT 2,2);");
    assert_case("false", "SELECT (1,2) BETWEEN (SELECT 2,1) AND (SELECT 3,3);");
}
