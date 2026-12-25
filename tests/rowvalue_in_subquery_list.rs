//! Differential test: row-value IN where the list item is a row-valued subquery.
//!
//! SQLite treats `(a,b) IN ((SELECT a,b))` as a row IN against a subquery
//! result, not as a syntactic row literal list.

use std::{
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
        .join("\n")
        + if result.rows.is_empty() { "" } else { "\n" })
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty_sqlite_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn check(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("oracle missing, skipping {name}");
        return;
    }
    let dir = temp_dir(name);
    let db = dir.join("t.db");
    let _ = Command::new(SQLITE3).arg(&db).arg("CREATE TABLE t(x);").output().unwrap();
    let o = oracle(&db, sql);
    let r = ours(&db, sql);
    match (&o, &r) {
        (Ok(ov), Ok(rv)) => assert_eq!(ov, rv, "{name}: oracle={ov:?} ours={rv:?} sql={sql}"),
        (Err(_), Err(_)) => {}
        _ => panic!("{name}: oracle={o:?} ours={r:?} sql={sql}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn row_in_list_with_row_valued_subquery() {
    let cases = [
        ("match", "SELECT (1,2) IN ((SELECT 1,2));"),
        ("no_match", "SELECT (1,2) IN ((SELECT 1,3));"),
        ("empty_subquery", "SELECT (1,2) IN ((SELECT 1,2 WHERE 0));"),
        ("not_in_match", "SELECT (1,2) NOT IN ((SELECT 1,2));"),
        ("not_in_empty", "SELECT (1,2) NOT IN ((SELECT 1,2 WHERE 0));"),
        ("three_columns", "SELECT (1,2,3) IN ((SELECT 1,2,3));"),
    ];
    for (name, sql) in cases {
        check(name, sql);
    }
}
