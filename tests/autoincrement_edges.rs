//! AUTOINCREMENT corner cases, differential against the reference SQLite CLI.
//!
//! These complement `tests/autoincrement.rs`: sequence saturation, savepoint
//! rollback, conflict actions, several tables sharing `sqlite_sequence`,
//! `ALTER TABLE ... RENAME`, triggers on the same table, deletes of the max
//! row, hand edits of `sqlite_sequence`, `DROP TABLE` and `VACUUM`.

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
        "rusty-sqlite-autoinc-edges-{}-{name}",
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

/// Runs a single statement through the reference CLI.
///
/// Returns whether it succeeded and its stdout. Each statement gets its own
/// process, so this is only for cases that do not need connection state.
fn sqlite3_one(db: &Path, sql: &str) -> (bool, String, String) {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    (
        output.status.success(),
        String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs a list of statements on one engine connection, keeping going after
/// errors like the reference CLI does.
fn ours_run(db: &Path, statements: &[&str]) -> (String, Vec<String>) {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for statement in statements {
        match executor::execute(&mut pager, statement) {
            Ok(result) => {
                let text = render(&[result]);
                if !text.is_empty() {
                    rows.push(text);
                }
            }
            Err(err) => errors.push(err.to_string()),
        }
    }
    (rows.join("\n"), errors)
}

/// Runs every statement on both engines. For each statement: if the oracle
/// succeeds the exact stdout must match, and if it fails ours must fail too.
fn assert_case(name: &str, statements: &[&str]) {
    assert_case_expecting(name, statements, None);
}

/// Like [`assert_case`], additionally checking that every failing statement
/// reports `expected_error` on both engines.
fn assert_case_expecting(name: &str, statements: &[&str], expected_error: Option<&str>) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let ref_db = dir.join("ref.db");
    let ours_db = dir.join("ours.db");

    let mut pager = Pager::open_or_create(&ours_db).expect("failed to open the database");
    for statement in statements {
        let (oracle_ok, expected, oracle_err) = sqlite3_one(&ref_db, statement);
        match executor::execute(&mut pager, statement) {
            Ok(result) => {
                assert!(
                    oracle_ok,
                    "{name}: oracle failed but ours succeeded for {statement:?}: {oracle_err}"
                );
                assert_eq!(
                    render(&[result]).trim_end(),
                    expected.trim_end(),
                    "{name}: output mismatch for {statement:?}"
                );
            }
            Err(err) => {
                assert!(
                    !oracle_ok,
                    "{name}: oracle succeeded but ours failed for {statement:?}: {err}"
                );
                if let Some(needle) = expected_error {
                    let ours = err.to_string();
                    assert!(
                        ours.contains(needle),
                        "{name}: expected {needle:?}, got {ours:?} for {statement:?}"
                    );
                    assert!(
                        oracle_err.contains(needle),
                        "{name}: oracle did not report {needle:?}: {oracle_err:?}"
                    );
                }
            }
        }
    }
    drop(pager);
    let _ = fs::remove_dir_all(dir);
}

/// Like [`assert_case`], but all statements share one connection, for
/// transactions and savepoints. The whole script must succeed on both.
fn assert_script(name: &str, statements: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let ref_db = dir.join("ref.db");
    let ours_db = dir.join("ours.db");

    let sql = format!("{};\n", statements.join(";\n"));
    let mut child = Command::new(SQLITE3)
        .arg(&ref_db)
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
    let expected = String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8");
    assert!(
        output.stderr.is_empty(),
        "{name}: reference script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (actual, errors) = ours_run(&ours_db, statements);
    assert!(errors.is_empty(), "{name}: ours failed: {errors:?}");
    assert_eq!(actual.trim_end(), expected.trim_end(), "{name}: mismatch");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn sequence_at_i64_max_is_full() {
    assert_case_expecting(
        "i64_max",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE sqlite_sequence SET seq = 9223372036854775807 WHERE name = 't'",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
        Some("database or disk is full"),
    );
}

#[test]
fn savepoint_rollback_restores_sequence() {
    assert_script(
        "savepoint",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "SAVEPOINT s",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "ROLLBACK TO s",
            "INSERT INTO t DEFAULT VALUES",
            "RELEASE s",
            "SELECT id FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn replace_and_do_nothing_burn_ids() {
    assert_case(
        "conflict_actions",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES ('a')",
            "INSERT OR REPLACE INTO t(u) VALUES ('a')",
            "INSERT INTO t(u) VALUES ('a') ON CONFLICT(u) DO NOTHING",
            "INSERT INTO t(u) VALUES ('b')",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn two_tables_share_sqlite_sequence() {
    assert_case(
        "two_tables",
        &[
            "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT, x)",
            "CREATE TABLE b(id INTEGER PRIMARY KEY AUTOINCREMENT, y)",
            "INSERT INTO a(x) VALUES ('a1')",
            "INSERT INTO b(y) VALUES ('b1')",
            "INSERT INTO a(x) VALUES ('a2')",
            "DELETE FROM b",
            "INSERT INTO b(y) VALUES ('b2')",
            "SELECT id, x FROM a ORDER BY id",
            "SELECT id, y FROM b ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence ORDER BY name",
        ],
    );
}

#[test]
fn alter_table_rename_renames_sequence() {
    assert_case(
        "rename",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "ALTER TABLE t RENAME TO u",
            "SELECT name, seq FROM sqlite_sequence",
            "INSERT INTO u DEFAULT VALUES",
            "SELECT id FROM u ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn trigger_insert_same_table_refreshes_allocator() {
    assert_case(
        "trigger_same_table",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x)",
            "CREATE TRIGGER tr AFTER INSERT ON t WHEN NEW.x NOT LIKE '%-trig' \
             BEGIN INSERT INTO t(x) VALUES (NEW.x || '-trig'); END",
            "INSERT INTO t(x) VALUES ('a')",
            "SELECT id, x FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn delete_max_row_then_insert_continues() {
    assert_case(
        "delete_max",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "DELETE FROM t WHERE id = 3",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn user_edits_of_sqlite_sequence() {
    assert_case(
        "user_edits",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "DELETE FROM sqlite_sequence WHERE name = 't'",
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE sqlite_sequence SET seq = 10 WHERE name = 't'",
            "INSERT INTO t DEFAULT VALUES",
            "DELETE FROM sqlite_sequence WHERE name = 't'",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn drop_table_removes_only_its_sequence() {
    assert_case(
        "drop_one",
        &[
            "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TABLE b(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO a DEFAULT VALUES",
            "INSERT INTO b DEFAULT VALUES",
            "DROP TABLE a",
            "SELECT name, seq FROM sqlite_sequence ORDER BY name",
            "INSERT INTO b DEFAULT VALUES",
            "SELECT id FROM b ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}

#[test]
fn vacuum_preserves_sqlite_sequence() {
    assert_case(
        "vacuum",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "DELETE FROM t WHERE id = 2",
            "VACUUM",
            "SELECT name, seq FROM sqlite_sequence",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT name, seq FROM sqlite_sequence",
        ],
    );
}
