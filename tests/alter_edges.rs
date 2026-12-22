//! ALTER TABLE corner cases, differential against the reference SQLite CLI.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-alter-edge-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_script(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql).expect("script failed");
    render(&results)
}

/// Runs SQL through the reference CLI via stdin so the whole script is
/// processed even when one statement fails. Returns stdout and stderr.
fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    (
        String::from_utf8(output.stdout).expect("sqlite3 stdout is not UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs a script that must succeed in both engines and compares the output.
fn assert_script(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let (expected, stderr) = sqlite3_stdin(&dir.join("ref.db"), sql);
    assert!(
        stderr.trim().is_empty(),
        "{name}: reference script failed: {stderr}"
    );
    let actual = ours_script(&dir.join("ours.db"), sql);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "alter script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

/// Runs `setup`, then `sql`, and asserts both engines reject `sql`.
fn assert_both_fail(name: &str, setup: &str, sql: &str) {
    let dir = temp_dir(name);
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    if !setup.is_empty() {
        executor::execute_all(&mut pager, setup).unwrap();
    }
    let ours = executor::execute_all(&mut pager, sql);
    assert!(ours.is_err(), "{name}: our engine accepted {sql:?}");
    drop(pager);

    if oracle_available() {
        let ref_db = dir.join("ref.db");
        if !setup.is_empty() {
            let (_, stderr) = sqlite3_stdin(&ref_db, setup);
            assert!(
                stderr.trim().is_empty(),
                "{name}: reference setup failed: {stderr}"
            );
        }
        let (_, stderr) = sqlite3_stdin(&ref_db, sql);
        assert!(
            !stderr.trim().is_empty(),
            "{name}: reference accepted {sql:?}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn rename_column_rewrites_trigger_body_and_view() {
    assert_script(
        "rename_column_trigger_view",
        "CREATE TABLE t(a, b);\
         CREATE TABLE log(x);\
         INSERT INTO t VALUES(1, 2);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES(new.a); END;\
         CREATE VIEW v AS SELECT a FROM t;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         INSERT INTO t VALUES(3, 4);\
         SELECT type, name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM log;\
         SELECT * FROM v ORDER BY 1;",
    );
}

#[test]
fn rename_table_moves_sqlite_sequence_row() {
    assert_script(
        "rename_table_sequence",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\
         INSERT INTO t(x) VALUES(10), (20);\
         DELETE FROM t WHERE x = 20;\
         ALTER TABLE t RENAME TO u;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;\
         SELECT * FROM u ORDER BY id;\
         INSERT INTO u(x) VALUES(30);\
         SELECT * FROM u ORDER BY id;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;",
    );
}

#[test]
fn rename_table_rewrites_references_in_another_table() {
    assert_script(
        "rename_table_references",
        "CREATE TABLE parent(id INTEGER PRIMARY KEY);\
         CREATE TABLE child(x REFERENCES parent(id));\
         ALTER TABLE parent RENAME TO par;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn alter_inside_savepoint_rolls_back_schema_and_rows() {
    assert_script(
        "alter_rollback",
        "CREATE TABLE t(a, b);\
         INSERT INTO t VALUES(1, 2), (3, 4);\
         BEGIN;\
         ALTER TABLE t ADD COLUMN c DEFAULT 5;\
         SAVEPOINT s;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         ALTER TABLE t RENAME TO u;\
         ROLLBACK TO s;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM t ORDER BY 1;\
         ROLLBACK;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM t ORDER BY 1;",
    );
}

#[test]
fn add_column_check_is_validated_against_existing_rows() {
    assert_both_fail(
        "add_check_nonempty",
        "CREATE TABLE t(a); INSERT INTO t VALUES(1);",
        "ALTER TABLE t ADD COLUMN b CHECK(b > 0) DEFAULT -1;",
    );
}

#[test]
fn add_column_check_on_empty_table_succeeds() {
    assert_script(
        "add_check_empty",
        "CREATE TABLE t(a);\
         ALTER TABLE t ADD COLUMN b CHECK(b > 0) DEFAULT 1;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         INSERT INTO t(a) VALUES(7);\
         SELECT * FROM t;",
    );
}

#[test]
fn drop_column_guarded_by_multi_column_index() {
    assert_both_fail(
        "drop_multi_column_index",
        "CREATE TABLE t(a, b, c); CREATE INDEX i ON t(a, b);",
        "ALTER TABLE t DROP COLUMN a;",
    );
}

#[test]
fn without_rowid_rename_column_and_table() {
    assert_script(
        "without_rowid_rename",
        "CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID;\
         INSERT INTO t VALUES(1, 2), (3, 4);\
         ALTER TABLE t RENAME COLUMN b TO bb;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM u ORDER BY a;",
    );
}

#[test]
fn add_column_nonconstant_default_on_nonempty_table() {
    assert_both_fail(
        "add_nonconstant_default",
        "CREATE TABLE t(a); INSERT INTO t VALUES(1);",
        "ALTER TABLE t ADD COLUMN b DEFAULT (a + 1);",
    );
}

#[test]
fn add_then_rename_then_drop_same_column() {
    assert_script(
        "add_rename_drop",
        "CREATE TABLE t(a, b);\
         INSERT INTO t VALUES(1, 2);\
         ALTER TABLE t ADD COLUMN c DEFAULT 9;\
         ALTER TABLE t RENAME COLUMN c TO d;\
         ALTER TABLE t DROP COLUMN d;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM t ORDER BY a;\
         INSERT INTO t(a, b) VALUES(3, 4);\
         SELECT * FROM t ORDER BY a;",
    );
}
