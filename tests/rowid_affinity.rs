//! Differential tests for rowid pseudo-column affinity.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result =
        executor::execute(&mut pager, sql).unwrap_or_else(|e| panic!("execute failed: {e}"));
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("rusty-sqlite-rowid-affinity");
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let path = dir.join(name);
    let _ = fs::remove_file(&path);
    path
}

#[test]
fn rowid_has_integer_affinity_in_covering_index_scan() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("covering-rowid-affinity.db");
    let setup = "create table t(a,b);\
                 insert into t values(1,'x');\
                 insert into t values(2,'y');\
                 create index i on t(b);";
    sqlite3(&db, setup);

    let sql = "select rowid,b from t where b='x' and rowid='1';";
    let oracle = sqlite3(&db, sql);
    let mine = ours(&db, sql);
    assert_eq!(
        mine.trim_end(),
        oracle.trim_end(),
        "rowid affinity mismatch for: {sql}"
    );

    let _ = fs::remove_file(&db);
}
