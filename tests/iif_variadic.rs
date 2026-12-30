//! Differential test: `iif()/if()` are variadic CASE-like functions.
//! They take (cond, val) pairs and an optional trailing else.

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
        "rusty-sqlite-iif-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    // Create an empty db the oracle recognizes.
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); DROP TABLE t;")
        .output()
        .expect("failed to initialize db with reference sqlite3");
    assert!(output.status.success());
    db
}

fn assert_same(db: &Path, sql: &str) {
    let o = oracle(db, sql).expect("oracle failed");
    let r = ours(db, sql).expect("ours failed");
    assert_eq!(o.trim_end(), r.trim_end(), "sql: {sql}");
}

#[test]
fn iif_variadic_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = setup("variadic");
    // 2-arg form
    assert_same(&db, "SELECT iif(1, 'yes');");
    assert_same(&db, "SELECT iif(0, 'yes');");
    // 3-arg form
    assert_same(&db, "SELECT iif(1, 2, 3);");
    assert_same(&db, "SELECT iif(0, 2, 3);");
    // 4-arg form: (cond1,val1,cond2,val2) no else
    assert_same(&db, "SELECT iif(0, 2, 3, 4);");
    assert_same(&db, "SELECT iif(1, 2, 3, 4);");
    assert_same(&db, "SELECT iif(0, 1, 0, 2);");
    assert_same(&db, "SELECT iif(0, 1, 1, 2);");
    // 5-arg chained form
    assert_same(&db, "SELECT iif(0, 1, 0, 2, 9);");
    assert_same(&db, "SELECT iif(0, 1, 1, 2, 9);");
    assert_same(&db, "SELECT iif(1, 1, 0, 2, 9);");
    // if() alias
    assert_same(&db, "SELECT if(0, 2, 3, 4);");
    assert_same(&db, "SELECT if(0, 1, 0, 2, 9);");
}
