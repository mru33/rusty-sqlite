//! UPSERT edge cases, differential against the reference SQLite CLI.
//!
//! These complement `tests/conflict.rs` with the corners that the general
//! conflict tests do not reach: conflicts raised within one multi-row VALUES,
//! updates that collide with a different key, composite targets, sequences,
//! `excluded` in the update WHERE clause, multiple ON CONFLICT clauses,
//! target selection, RETURNING and triggers.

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

/// Runs SQL through the reference CLI, returning stdout even when a
/// statement fails (the CLI keeps going, like an interactive session).
fn sqlite3_stdin(db: &Path, sql: &str) -> String {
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
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn sqlite3_error(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.replace(';', ";\n").as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// One statement per line so the reference CLI keeps going after an error.
fn per_line(sql: &str) -> String {
    sql.replace(';', ";\n")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-upsert-edges-{}-{name}",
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

/// Runs every statement, stopping at the first error like `execute_all`.
fn ours_script(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql).expect("script failed");
    render(&results)
}

/// Runs statements one at a time and keeps going after errors, like the
/// reference CLI reading from stdin.
fn ours_script_continuing(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let mut results = Vec::new();
    for statement in sql.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if let Ok(result) = executor::execute(&mut pager, statement) {
            results.push(result);
        }
    }
    render(&results)
}

fn assert_script(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let expected = sqlite3_stdin(&dir.join("ref.db"), sql);
    let actual = ours_script(&dir.join("ours.db"), sql);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "upsert edge script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

fn assert_script_continuing(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let expected = sqlite3_stdin(&dir.join("ref.db"), &per_line(sql));
    let actual = ours_script_continuing(&dir.join("ours.db"), sql);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "upsert edge script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

/// Runs the script through both engines and checks both report `needle`.
fn assert_error(name: &str, sql: &str, needle: &str) {
    let dir = temp_dir(name);
    let mut pager = Pager::open_or_create(dir.join("ours.db")).expect("open");
    let mut actual = String::new();
    for statement in sql.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if let Err(err) = executor::execute(&mut pager, statement) {
            actual = err.to_string();
        }
    }
    assert!(
        actual.contains(needle),
        "expected {needle:?}, got {actual:?} for {name}"
    );
    if oracle_available() {
        let expected = sqlite3_error(&dir.join("ref.db"), sql);
        assert!(
            expected.contains(needle),
            "reference did not report {needle:?}: {expected:?}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

// E1: a later row in the same VALUES list conflicts with a row inserted by an
// earlier row of that same statement, so DO UPDATE runs against it.
#[test]
fn multi_row_values_conflicts_within_statement() {
    assert_script(
        "multi_row_same_statement",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);\
         INSERT INTO t VALUES(1, 1, 1), (1, 1, 2) ON CONFLICT(a) DO UPDATE SET c = excluded.c;\
         SELECT * FROM t;\
         CREATE TABLE u(id INTEGER PRIMARY KEY, a UNIQUE, c);\
         INSERT INTO u VALUES(1, 10, 1), (2, 10, 2) ON CONFLICT(a) DO UPDATE SET c = excluded.c;\
         SELECT * FROM u;",
    );
}

// E2: DO UPDATE may move a row onto another existing key; the UNIQUE
// conflict raised by the update itself aborts the statement.
#[test]
fn do_update_onto_another_key_aborts() {
    let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE);\
               INSERT INTO t VALUES(1, 10), (2, 20);\
               INSERT INTO t VALUES(1, 20) ON CONFLICT(id) DO UPDATE SET a = excluded.a;\
               SELECT * FROM t ORDER BY id;";
    assert_script_continuing("update_onto_key", sql);
    assert_error("update_onto_key_error", sql, "UNIQUE constraint failed");

    let composite = "CREATE TABLE c(k1, k2, v, UNIQUE(k1, k2));\
                     INSERT INTO c VALUES(1, 1, 'a'), (2, 2, 'b');\
                     INSERT INTO c VALUES(1, 1, 'x') ON CONFLICT(k1, k2) \
                         DO UPDATE SET k1 = 2, k2 = 2;\
                     SELECT * FROM c ORDER BY k1, k2;";
    assert_script_continuing("update_onto_composite", composite);
    assert_error(
        "update_onto_composite_error",
        composite,
        "UNIQUE constraint failed",
    );
}

// E3: composite UNIQUE targets match regardless of the order the columns are
// written in, and the target must name the whole constraint.
#[test]
fn composite_unique_target_and_column_order() {
    assert_script(
        "composite_target",
        "CREATE TABLE t(a, b, c, UNIQUE(a, b));\
         INSERT INTO t VALUES(1, 2, 'x');\
         INSERT INTO t VALUES(1, 2, 'y') ON CONFLICT(a, b) DO UPDATE SET c = excluded.c;\
         INSERT INTO t VALUES(1, 2, 'z') ON CONFLICT(b, a) DO UPDATE SET c = 'reversed';\
         SELECT * FROM t;",
    );
    assert_error(
        "composite_target_prefix",
        "CREATE TABLE t(a, b, c, UNIQUE(a, b));\
         INSERT INTO t VALUES(1, 2, 'x') ON CONFLICT(a) DO NOTHING;",
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
    );
}

// E4: DO NOTHING still allocates (and burns) an AUTOINCREMENT rowid, and an
// explicit rowid in an ignored insert advances sqlite_sequence.
#[test]
fn autoincrement_do_nothing_sequence() {
    assert_script(
        "autoincrement_do_nothing",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE);\
         INSERT INTO t(u) VALUES(10);\
         INSERT INTO t(u) VALUES(10) ON CONFLICT(u) DO NOTHING;\
         INSERT INTO t(u) VALUES(20);\
         INSERT INTO t(id, u) VALUES(100, 10) ON CONFLICT(u) DO NOTHING;\
         INSERT INTO t(u) VALUES(30);\
         SELECT id, u FROM t ORDER BY id;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;",
    );
}

// E5: `excluded` is visible in the DO UPDATE WHERE clause, both to reject and
// to accept an update.
#[test]
fn excluded_in_do_update_where() {
    assert_script(
        "excluded_where",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
         INSERT INTO t VALUES(1, 10, 100);\
         INSERT INTO t VALUES(1, 20, 50) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             WHERE excluded.b > b;\
         INSERT INTO t VALUES(1, 30, 200) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             WHERE excluded.b > b;\
         INSERT INTO t VALUES(1, 40, 300) ON CONFLICT(id) DO UPDATE SET b = excluded.b \
             WHERE excluded.a = a;\
         SELECT * FROM t;",
    );
}

// E6: a targeted clause may be followed by a targetless one, which catches
// conflicts the targeted clause does not match. The reverse order is a parse
// error: a targetless clause must be last.
#[test]
fn targeted_then_targetless_clauses() {
    assert_script(
        "targeted_then_targetless",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, c);\
         INSERT INTO t VALUES(1, 10, 0);\
         INSERT INTO t VALUES(1, 10, 5) ON CONFLICT(id) DO UPDATE SET c = c + 1 \
             ON CONFLICT DO UPDATE SET c = c + 100;\
         SELECT * FROM t;\
         INSERT INTO t VALUES(2, 10, 5) ON CONFLICT(id) DO UPDATE SET c = c + 1 \
             ON CONFLICT DO UPDATE SET c = c + 100;\
         SELECT * FROM t;",
    );
    assert_error(
        "targetless_not_last",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, c);\
         INSERT INTO t VALUES(1, 10, 0);\
         INSERT INTO t VALUES(1, 10, 5) ON CONFLICT DO UPDATE SET c = 1 \
             ON CONFLICT(id) DO UPDATE SET c = 2;",
        "syntax error",
    );
}

// E7: when a row conflicts on both the IPK and a UNIQUE index, the conflict
// target decides which row is updated.
#[test]
fn target_choice_ipk_versus_unique() {
    assert_script(
        "target_choice",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, c);\
         INSERT INTO t VALUES(1, 10, 'one'), (2, 20, 'two');\
         INSERT INTO t VALUES(1, 20, 'x') ON CONFLICT(id) DO UPDATE SET c = 'via_id';\
         SELECT * FROM t ORDER BY id;\
         INSERT INTO t VALUES(1, 20, 'y') ON CONFLICT(a) DO UPDATE SET c = 'via_a';\
         SELECT * FROM t ORDER BY id;",
    );
}

// E8: RETURNING emits the updated row for DO UPDATE, no row for a DO NOTHING
// that hits a conflict, and the inserted row for a DO NOTHING that does not.
#[test]
fn do_update_returning() {
    assert_script(
        "do_update_returning",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             RETURNING id, a, a + 1;\
         INSERT INTO t VALUES(1, 30) ON CONFLICT(id) DO NOTHING RETURNING id, a;\
         INSERT INTO t VALUES(2, 30) ON CONFLICT(id) DO NOTHING RETURNING id, a;\
         SELECT * FROM t ORDER BY id;",
    );
}

// E9: a DO UPDATE fires UPDATE triggers, not INSERT triggers.
#[test]
fn do_update_fires_update_not_insert_triggers() {
    assert_script(
        "do_update_triggers",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bi BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('bi'); END;\
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN INSERT INTO log VALUES('ai'); END;\
         CREATE TRIGGER bu BEFORE UPDATE ON t BEGIN \
             INSERT INTO log VALUES('bu:' || OLD.a || '>' || NEW.a); END;\
         CREATE TRIGGER au AFTER UPDATE ON t BEGIN \
             INSERT INTO log VALUES('au:' || OLD.a || '>' || NEW.a); END;\
         INSERT INTO t VALUES(1, 10);\
         DELETE FROM log;\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(id) DO UPDATE SET a = excluded.a;\
         SELECT group_concat(x, ',') FROM log;\
         SELECT * FROM t;",
    );
}
