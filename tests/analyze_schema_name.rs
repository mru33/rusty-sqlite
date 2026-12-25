//! Differential test: `ANALYZE <schema>` analyzes the whole schema.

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
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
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
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-analyze-schema-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("analyze.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn analyze_main_schema_name_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("main");
    let seed = "CREATE TABLE t(a); CREATE INDEX i ON t(a); INSERT INTO t VALUES(1),(2),(3);";
    sqlite3(&db, seed);
    let ours_db = db.with_extension("ours.db");
    fs::copy(&db, &ours_db).unwrap();

    sqlite3(&db, "ANALYZE main;");
    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database");
        executor::execute(&mut pager, "ANALYZE main").expect("ANALYZE main failed");
    }
    let query = "SELECT tbl, idx, stat FROM sqlite_stat1 ORDER BY tbl, idx;";
    let expected = sqlite3(&db, query);
    let actual = ours(&ours_db, query);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(actual.trim_end(), expected.trim_end());
}

#[test]
fn analyze_main_schema_name_takes_precedence_over_table_named_main() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("precedence");
    let seed = "CREATE TABLE t(x); INSERT INTO t VALUES(1); \
                CREATE TABLE main(y); INSERT INTO main VALUES(2);";
    sqlite3(&db, seed);
    let ours_db = db.with_extension("ours.db");
    fs::copy(&db, &ours_db).unwrap();

    sqlite3(&db, "ANALYZE main;");
    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database");
        executor::execute(&mut pager, "ANALYZE main").expect("ANALYZE main failed");
    }
    let query = "SELECT tbl, idx, stat FROM sqlite_stat1 ORDER BY tbl, idx;";
    let expected = sqlite3(&db, query);
    let actual = ours(&ours_db, query);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    // Oracle analyzes the whole main schema (both t and main), not just table "main".
    assert_eq!(actual.trim_end(), expected.trim_end());
}
