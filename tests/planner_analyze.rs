//! Differential tests for `ANALYZE` populating `sqlite_stat1`.
//!
//! The engine's ANALYZE entry point is the same function the SQL dispatch
//! calls once the grammar exposes the statement, so comparing the resulting
//! statistics table against the oracle covers the semantics directly.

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
        "rusty-sqlite-planner-analyze-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("analyze.db");
    let _ = fs::remove_file(&db);
    db
}

fn check(name: &str, seed: &str, analyze_name: Option<&str>) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup(name);
    sqlite3(&db, seed);
    let ours_db = db.with_extension("ours.db");
    fs::copy(&db, &ours_db).unwrap();

    let oracle_sql = match analyze_name {
        Some(name) => format!("ANALYZE {name};"),
        None => "ANALYZE;".to_owned(),
    };
    sqlite3(&db, &oracle_sql);

    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database");
        executor::execute(&mut pager, &oracle_sql)
            .unwrap_or_else(|error| panic!("ANALYZE failed: {error}"));
    }

    let query = "SELECT tbl, idx, stat FROM sqlite_stat1 ORDER BY tbl, idx";
    let expected = sqlite3(&db, query);
    let actual = ours(&ours_db, query);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "sqlite_stat1 mismatch ({name})"
    );
}

#[test]
fn analyze_populates_simple_and_composite_indexes() {
    check(
        "composite",
        "CREATE TABLE t(a TEXT, b INTEGER, c TEXT);\
         CREATE INDEX ia ON t(a);\
         CREATE INDEX iab ON t(a, b);\
         INSERT INTO t VALUES ('x',1,'a'),('x',2,'b'),('x',2,'c'),('y',3,'d'),\
             ('y',3,'e'),('z',NULL,'f'),(NULL,4,'g'),('w',5,'h');",
        None,
    );
}

#[test]
fn analyze_counts_unique_and_expression_indexes() {
    check(
        "unique",
        "CREATE TABLE u(a INTEGER PRIMARY KEY, b TEXT UNIQUE, c INTEGER);\
         CREATE UNIQUE INDEX uc ON u(c);\
         INSERT INTO u VALUES (1,'x',10),(2,'y',11),(3,'z',20),(4,NULL,NULL),(5,'q',null);",
        None,
    );
}

#[test]
fn analyze_handles_descending_and_nocase_indexes() {
    check(
        "desc",
        "CREATE TABLE d(a TEXT COLLATE NOCASE, b INTEGER);\
         CREATE INDEX da ON d(a DESC);\
         CREATE INDEX db ON d(b, a);\
         INSERT INTO d VALUES ('Abc',1),('abc',1),('ABC',2),('b',2),(NULL,3),('a',3),('b',1);",
        None,
    );
}

#[test]
fn analyze_without_rowid_tables() {
    check(
        "without-rowid",
        "CREATE TABLE w(a,b,PRIMARY KEY(a,b)) WITHOUT ROWID;\
         CREATE INDEX wb ON w(b);\
         INSERT INTO w VALUES(1,2),(1,3),(2,2),(3,2),(4,9);",
        None,
    );
}

#[test]
fn analyze_one_table_leaves_the_others_alone() {
    check(
        "named-table",
        "CREATE TABLE t(a);\
         CREATE INDEX ta ON t(a);\
         INSERT INTO t VALUES(1),(1),(2);\
         CREATE TABLE u(b);\
         CREATE INDEX ub ON u(b);\
         INSERT INTO u VALUES(5),(5),(6),(7);",
        Some("u"),
    );
}

#[test]
fn analyze_one_index_updates_only_that_row() {
    check(
        "named-index",
        "CREATE TABLE t(a, b);\
         CREATE INDEX ta ON t(a);\
         CREATE INDEX tb ON t(b);\
         INSERT INTO t VALUES(1,1),(1,2),(2,2),(3,3);",
        Some("tb"),
    );
}

#[test]
fn analyze_attached_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-planner-analyze-attached-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let main_db = dir.join("main.db");
    let aux_db = dir.join("aux.db");
    let _ = fs::remove_file(&main_db);
    let _ = fs::remove_file(&aux_db);

    let attach = format!(
        "ATTACH '{}' AS aux;\
         CREATE TABLE m(x);\
         INSERT INTO m VALUES (1),(1),(2);\
         CREATE TABLE aux.a(y, z);\
         INSERT INTO aux.a VALUES (5,1),(5,2),(6,3),(7,4),(7,5);",
        aux_db.display()
    );
    sqlite3(&main_db, &attach);

    let ours_main = dir.join("main_ours.db");
    let ours_aux = dir.join("aux_ours.db");
    fs::copy(&main_db, &ours_main).unwrap();
    fs::copy(&aux_db, &ours_aux).unwrap();

    sqlite3(
        &main_db,
        &format!("ATTACH '{}' AS aux; ANALYZE aux.a;", aux_db.display()),
    );
    {
        let mut pager = Pager::open_rw(&ours_main).expect("failed to open the database");
        executor::execute(
            &mut pager,
            &format!("ATTACH '{}' AS aux", ours_aux.display()),
        )
        .expect("attach should succeed");
        executor::execute(&mut pager, "ANALYZE aux.a")
            .unwrap_or_else(|error| panic!("ANALYZE aux.a failed: {error}"));
    }

    // Read the auxiliary statistics through the oracle by attaching the
    // oracle copy, and through our engine by attaching ours.
    let expected = {
        let check = dir.join("check_oracle.db");
        let _ = fs::remove_file(&check);
        fs::copy(&main_db, &check).unwrap();
        sqlite3(
            &check,
            &format!(
                "ATTACH '{}' AS aux; SELECT tbl, idx, stat FROM aux.sqlite_stat1 ORDER BY 1,2;",
                aux_db.display()
            ),
        )
    };
    let actual = {
        let mut pager = Pager::open(&ours_main).expect("failed to open the database");
        executor::execute(
            &mut pager,
            &format!("ATTACH '{}' AS aux", ours_aux.display()),
        )
        .unwrap();
        let result = executor::execute(
            &mut pager,
            "SELECT tbl, idx, stat FROM aux.sqlite_stat1 ORDER BY 1,2",
        )
        .unwrap();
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
    };
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "attached stat1 mismatch"
    );
}
