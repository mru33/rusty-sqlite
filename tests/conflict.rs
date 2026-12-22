//! Conflict resolution, UPSERT and RETURNING, differential against the
//! reference SQLite CLI.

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
        "rusty-sqlite-conflict-{}-{name}",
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
/// reference CLI reading from stdin. No trigger bodies are used here.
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
        "conflict script mismatch for {name}"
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
        "conflict script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

/// Runs one statement through both engines and checks both report `needle`.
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

// T1: OR IGNORE across every constraint kind.
#[test]
fn or_ignore_across_constraints() {
    assert_script(
        "ignore",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE, n NOT NULL, c CHECK(c > 0));\
         INSERT INTO t VALUES(1, 'a', 1, 1);\
         INSERT OR IGNORE INTO t VALUES(1, 'b', 2, 2);\
         INSERT OR IGNORE INTO t VALUES(2, 'a', 3, 3);\
         INSERT OR IGNORE INTO t VALUES(3, 'c', NULL, 4);\
         INSERT OR IGNORE INTO t VALUES(4, 'd', 5, 0);\
         INSERT INTO t VALUES(5, 'e', 5, 5);\
         SELECT * FROM t ORDER BY id;",
    );
}

// T2: OR REPLACE deletes every conflicting row.
#[test]
fn or_replace_deletes_all_conflicts() {
    assert_script(
        "replace_multi",
        "CREATE TABLE t(a UNIQUE, b UNIQUE, c);\
         INSERT INTO t VALUES(1, 1, 'old');\
         INSERT INTO t VALUES(3, 3, 'x');\
         INSERT OR REPLACE INTO t VALUES(1, 3, 'new');\
         SELECT * FROM t ORDER BY a;",
    );
}

// T2b: REPLACE removes index entries of a row whose key includes the IPK.
#[test]
fn or_replace_deletes_alias_index_entries() {
    assert_script(
        "replace_alias_index",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE);\
         CREATE INDEX i ON t(id);\
         INSERT INTO t VALUES(1, 10);\
         INSERT OR REPLACE INTO t VALUES(2, 10);\
         SELECT * FROM t;\
         SELECT count(*) FROM t WHERE id = 1;",
    );
}

// T3: REPLACE trigger order, with recursion off and on.
#[test]
fn replace_trigger_order() {
    assert_script(
        "replace_triggers_off",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bi BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('bi'); END;\
         CREATE TRIGGER bd BEFORE DELETE ON t BEGIN INSERT INTO log VALUES('bd'); END;\
         CREATE TRIGGER ad AFTER DELETE ON t BEGIN INSERT INTO log VALUES('ad'); END;\
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN INSERT INTO log VALUES('ai'); END;\
         INSERT INTO t VALUES(1, 1);\
         DELETE FROM log;\
         INSERT OR REPLACE INTO t VALUES(1, 2);\
         SELECT group_concat(x, '') FROM log;",
    );
    assert_script(
        "replace_triggers_on",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bi BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('bi'); END;\
         CREATE TRIGGER bd BEFORE DELETE ON t BEGIN INSERT INTO log VALUES('bd'); END;\
         CREATE TRIGGER ad AFTER DELETE ON t BEGIN INSERT INTO log VALUES('ad'); END;\
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN INSERT INTO log VALUES('ai'); END;\
         PRAGMA recursive_triggers = ON;\
         INSERT INTO t VALUES(1, 1);\
         DELETE FROM log;\
         INSERT OR REPLACE INTO t VALUES(1, 2);\
         SELECT group_concat(x, '') FROM log;",
    );
}

// T4: REPLACE still aborts on NOT NULL and CHECK; IGNORE skips them.
#[test]
fn replace_versus_not_null_and_check() {
    assert_script_continuing(
        "replace_not_null",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, n NOT NULL, c CHECK(c > 0));\
         INSERT INTO t VALUES(1, 1, 1);\
         INSERT OR REPLACE INTO t VALUES(2, NULL, 2);\
         INSERT OR IGNORE INTO t VALUES(3, NULL, 3);\
         INSERT OR REPLACE INTO t VALUES(4, 4, 0);\
         INSERT OR IGNORE INTO t VALUES(5, 5, 0);\
         SELECT * FROM t ORDER BY id;",
    );
}

// T5: FAIL keeps the rows already changed; ABORT undoes the statement.
#[test]
fn fail_versus_abort() {
    assert_script_continuing(
        "fail_abort",
        "CREATE TABLE f(id INTEGER PRIMARY KEY, u UNIQUE);\
         INSERT INTO f VALUES(1, 1);\
         INSERT OR FAIL INTO f VALUES(2, 2), (3, 1), (4, 4);\
         SELECT * FROM f ORDER BY id;\
         CREATE TABLE a(id INTEGER PRIMARY KEY, u UNIQUE);\
         INSERT INTO a VALUES(1, 1);\
         INSERT OR ABORT INTO a VALUES(2, 2), (3, 1), (4, 4);\
         SELECT * FROM a ORDER BY id;",
    );
}

// T6: ROLLBACK undoes the whole transaction.
#[test]
fn or_rollback_undoes_transaction() {
    assert_script_continuing(
        "rollback",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE);\
         INSERT INTO t VALUES(1, 1);\
         BEGIN;\
         INSERT INTO t VALUES(2, 2);\
         INSERT OR ROLLBACK INTO t VALUES(3, 1);\
         SELECT count(*) FROM t;",
    );
}

// T7: UPSERT basics, DO NOTHING and DO UPDATE with `excluded`.
#[test]
fn upsert_basics() {
    assert_script(
        "upsert_basics",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b UNIQUE);\
         INSERT INTO t VALUES(1, 10, 100);\
         INSERT INTO t VALUES(1, 11, 101) ON CONFLICT(id) DO UPDATE SET a = excluded.a;\
         INSERT INTO t VALUES(2, 20, 100) ON CONFLICT(b) DO NOTHING;\
         INSERT INTO t VALUES(2, 20, 100) ON CONFLICT(b) DO UPDATE SET a = excluded.a + 1;\
         SELECT * FROM t ORDER BY id;",
    );
}

// T7b: DO UPDATE fires UPDATE triggers; a false WHERE changes nothing.
#[test]
fn upsert_update_triggers_and_where() {
    assert_script(
        "upsert_update_triggers",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bu BEFORE UPDATE ON t BEGIN \
             INSERT INTO log VALUES('bu:' || OLD.a || '>' || NEW.a); END;\
         CREATE TRIGGER au AFTER UPDATE ON t BEGIN \
             INSERT INTO log VALUES('au:' || OLD.a || '>' || NEW.a); END;\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(id) DO UPDATE SET a = excluded.a;\
         INSERT INTO t VALUES(1, 30) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             WHERE 0 RETURNING id, a;\
         SELECT * FROM t;\
         SELECT * FROM log;",
    );
}

// T8: target clauses are checked in the order they were written.
#[test]
fn upsert_target_order() {
    assert_script(
        "upsert_target_order",
        "CREATE TABLE t(a UNIQUE, b UNIQUE, c);\
         INSERT INTO t VALUES(1, 1, 0);\
         INSERT INTO t VALUES(1, 1, 5) ON CONFLICT(a) DO UPDATE SET c = c + 1 \
             ON CONFLICT(b) DO UPDATE SET c = c + 10;\
         SELECT * FROM t;\
         INSERT INTO t VALUES(1, 1, 5) ON CONFLICT(b) DO UPDATE SET c = c + 10 \
             ON CONFLICT(a) DO UPDATE SET c = c + 1;\
         SELECT * FROM t;",
    );
}

// T9: a DO UPDATE that violates a constraint aborts.
#[test]
fn do_update_conflicts_abort() {
    assert_script_continuing(
        "do_update_abort",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE);\
         INSERT INTO t VALUES(1, 10), (2, 20);\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(id) DO UPDATE SET a = excluded.a;\
         SELECT * FROM t ORDER BY id;",
    );
}

// T10: RETURNING for insert, wildcard, upsert update, do-nothing and replace.
#[test]
fn returning_rows() {
    assert_script(
        "returning",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE);\
         INSERT INTO t VALUES(1, 10) RETURNING id, a;\
         INSERT INTO t VALUES(2, 20) RETURNING *;\
         INSERT INTO t VALUES(1, 30) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             RETURNING id, a;\
         INSERT INTO t VALUES(1, 40) ON CONFLICT(id) DO NOTHING RETURNING id, a;\
         INSERT OR REPLACE INTO t VALUES(1, 50) RETURNING id, a;\
         SELECT * FROM t ORDER BY id;",
    );
}

// T11: RETURNING runs before AFTER triggers.
#[test]
fn returning_before_after_trigger() {
    assert_script(
        "returning_trigger_order",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN INSERT INTO log VALUES('ai:' || NEW.id); END;\
         INSERT INTO t VALUES(1, 10) RETURNING id, a;\
         SELECT * FROM log;",
    );
}

// T12: `excluded` is not visible in RETURNING.
#[test]
fn excluded_not_visible_in_returning() {
    assert_error(
        "excluded_returning",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             RETURNING excluded.a;",
        "no such column: excluded.a",
    );
}

// T13: UPDATE OR REPLACE and UPDATE OR IGNORE.
#[test]
fn update_or_replace_and_ignore() {
    assert_script(
        "update_or",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE, c);\
         INSERT INTO t VALUES(1, 1, 'a'), (2, 2, 'b');\
         UPDATE OR IGNORE t SET u = 1 WHERE id = 2;\
         UPDATE OR REPLACE t SET id = 2 WHERE id = 1;\
         SELECT * FROM t ORDER BY id;",
    );
}

// T14: AUTOINCREMENT burns a skipped rowid, a plain rowid is reused, and an
// explicit rowid advances the sequence even when skipped.
#[test]
fn ignored_row_rowid_allocation() {
    assert_script(
        "rowid_allocation_auto",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE);\
         INSERT INTO t(u) VALUES(10);\
         INSERT OR IGNORE INTO t(u) VALUES(10);\
         INSERT INTO t(u) VALUES(20);\
         INSERT OR IGNORE INTO t(id, u) VALUES(100, 10);\
         INSERT INTO t(u) VALUES(30);\
         SELECT id, u FROM t ORDER BY id;\
         SELECT seq FROM sqlite_sequence WHERE name = 't';",
    );
    assert_script(
        "rowid_allocation_plain",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE);\
         INSERT INTO t(u) VALUES(10);\
         INSERT OR IGNORE INTO t(u) VALUES(10);\
         INSERT INTO t(u) VALUES(20);\
         SELECT id, u FROM t ORDER BY id;",
    );
}

// T15: a targetless ON CONFLICT clause catches any uniqueness conflict.
#[test]
fn targetless_upsert() {
    assert_script(
        "targetless",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE);\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(2, 10) ON CONFLICT DO UPDATE SET a = a + 1;\
         INSERT INTO t VALUES(1, 99) ON CONFLICT DO NOTHING;\
         SELECT * FROM t ORDER BY id;",
    );
}

// T16: an unmatched target is rejected.
#[test]
fn unmatched_upsert_target_is_an_error() {
    assert_error(
        "bad_target",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         INSERT INTO t VALUES(1, 10) ON CONFLICT(a) DO NOTHING;",
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
    );
}

// T17: RETURNING on UPDATE and DELETE.
#[test]
fn returning_update_and_delete() {
    assert_script(
        "returning_update_delete",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         INSERT INTO t VALUES(1, 10), (2, 20), (3, 30);\
         UPDATE t SET a = a + 1 WHERE id <= 2 RETURNING id, a;\
         DELETE FROM t WHERE id = 2 RETURNING *;\
         SELECT * FROM t ORDER BY id;",
    );
}

// T18: IGNORE runs BEFORE INSERT but not AFTER INSERT.
#[test]
fn ignore_runs_before_but_not_after_insert() {
    assert_script(
        "ignore_triggers",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bi BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('bi:' || NEW.id); END;\
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN INSERT INTO log VALUES('ai:' || NEW.id); END;\
         INSERT INTO t VALUES(1, 1);\
         DELETE FROM log;\
         INSERT OR IGNORE INTO t VALUES(2, 1);\
         SELECT * FROM log;",
    );
}
