//! Foreign-key corner cases, differential against the reference SQLite CLI.
//!
//! These complement `tests/foreign_keys.rs` with the corners the general tests
//! do not reach: composite keys, unique-index column order, action timing,
//! deferral at COMMIT, self references, affinity/collation, WITHOUT ROWID and
//! foreign-key actions driven by REPLACE and triggers.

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

/// Runs SQL through the reference CLI and returns stderr.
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
        .write_all(sql.as_bytes())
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
        "rusty-sqlite-fk-edges-{}-{name}",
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
        "foreign-key edge script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

/// Compares only the successful query output, tolerating expected errors.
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
        "foreign-key edge script mismatch for {name}"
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

#[test]
fn composite_keys_and_unique_index_column_order() {
    assert_script(
        "composite_order",
        "CREATE TABLE p(a INTEGER, b TEXT, PRIMARY KEY(a, b));\
         CREATE TABLE c(x INTEGER, y TEXT, FOREIGN KEY(x, y) REFERENCES p(a, b));\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES(1, 'one'), (2, 'two');\
         INSERT INTO c VALUES(1, 'one'), (2, 'two');\
         SELECT count(*) FROM c;\
         CREATE TABLE u(a INTEGER, b INTEGER, UNIQUE(b, a));\
         CREATE TABLE cu(x INTEGER, y INTEGER, FOREIGN KEY(y, x) REFERENCES u(a, b));\
         INSERT INTO u VALUES(1, 2);\
         INSERT INTO cu VALUES(2, 1);\
         SELECT count(*) FROM cu;",
    );
    // A mismatched column order is a plain constraint failure.
    assert_error(
        "composite_mismatch",
        "CREATE TABLE p(a INTEGER, b TEXT, PRIMARY KEY(a, b));\
         CREATE TABLE c(x INTEGER, y TEXT, FOREIGN KEY(x, y) REFERENCES p(a, b));\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES(1, 'one');\
         INSERT INTO c VALUES(1, 'two');",
        "FOREIGN KEY constraint failed",
    );
    // The reference is positional: (x, y) maps to (b, a), so (2, 1) matches.
    assert_script(
        "composite_positional",
        "CREATE TABLE p(a INTEGER, b INTEGER, PRIMARY KEY(a, b));\
         CREATE TABLE c(x INTEGER, y INTEGER, FOREIGN KEY(x, y) REFERENCES p(b, a));\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES(1, 2);\
         INSERT INTO c VALUES(2, 1);\
         SELECT count(*) FROM c;",
    );
}

#[test]
fn restrict_checks_immediately_but_no_action_waits_for_statement_end() {
    // An AFTER DELETE trigger repairs the child, which NO ACTION allows
    // because it only checks at the end of the statement.
    assert_script(
        "no_action_after_trigger",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON DELETE NO ACTION);\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1);\
         CREATE TRIGGER ad AFTER DELETE ON p BEGIN DELETE FROM c WHERE pid = OLD.id; END;\
         PRAGMA foreign_keys=ON;\
         DELETE FROM p;\
         SELECT count(*) FROM c;",
    );
    // RESTRICT fires before the trigger can repair anything.
    assert_error(
        "restrict_before_trigger",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON DELETE RESTRICT);\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1);\
         CREATE TRIGGER ad AFTER DELETE ON p BEGIN DELETE FROM c WHERE pid = OLD.id; END;\
         PRAGMA foreign_keys=ON;\
         DELETE FROM p;",
        "FOREIGN KEY constraint failed",
    );
    // The same timing difference on UPDATE.
    assert_script(
        "no_action_update_after_trigger",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON UPDATE NO ACTION);\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1);\
         CREATE TRIGGER au AFTER UPDATE ON p BEGIN UPDATE c SET pid = NEW.id WHERE pid = OLD.id; END;\
         PRAGMA foreign_keys=ON;\
         UPDATE p SET id = 2;\
         SELECT pid FROM c;",
    );
    assert_error(
        "restrict_update_before_trigger",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON UPDATE RESTRICT);\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1);\
         CREATE TRIGGER au AFTER UPDATE ON p BEGIN UPDATE c SET pid = NEW.id WHERE pid = OLD.id; END;\
         PRAGMA foreign_keys=ON;\
         UPDATE p SET id = 2;",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn deferrable_commit_failure_keeps_the_transaction_open_for_rollback() {
    // The failed COMMIT leaves the transaction open; ROLLBACK then undoes it.
    assert_script_continuing(
        "deferred_commit_rollback",
        "CREATE TABLE p(a INTEGER PRIMARY KEY);\
         CREATE TABLE c(x REFERENCES p(a) DEFERRABLE INITIALLY DEFERRED);\
         PRAGMA foreign_keys=ON;\
         BEGIN;\
         INSERT INTO c VALUES(5);\
         COMMIT;\
         SELECT count(*) FROM c;\
         ROLLBACK;\
         SELECT count(*) FROM c;",
    );
    // A deferred constraint that is fixed before COMMIT succeeds.
    assert_script(
        "deferred_commit_fixed",
        "CREATE TABLE p(a INTEGER PRIMARY KEY);\
         CREATE TABLE c(x REFERENCES p(a) DEFERRABLE INITIALLY DEFERRED);\
         PRAGMA foreign_keys=ON;\
         BEGIN;\
         INSERT INTO c VALUES(5);\
         INSERT INTO p VALUES(5);\
         COMMIT;\
         SELECT count(*) FROM c;",
    );
}

#[test]
fn set_null_set_default_and_update_cascade() {
    assert_script(
        "set_actions",
        "CREATE TABLE cp(a INTEGER, b INTEGER, PRIMARY KEY(a, b));\
         CREATE TABLE cc(x INTEGER, y INTEGER,\
             FOREIGN KEY(x, y) REFERENCES cp(a, b) ON DELETE SET NULL ON UPDATE CASCADE);\
         INSERT INTO cp VALUES(1, 2);\
         INSERT INTO cc VALUES(1, 2);\
         PRAGMA foreign_keys=ON;\
         UPDATE cp SET a = 10;\
         SELECT x, y FROM cc;\
         DELETE FROM cp;\
         SELECT x IS NULL, y IS NULL FROM cc;",
    );
    // SET DEFAULT uses the column default, even when it is NULL.
    assert_script(
        "set_default",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE d(x DEFAULT NULL REFERENCES p(id) ON DELETE SET DEFAULT);\
         CREATE TABLE e(x DEFAULT 9 REFERENCES p(id) ON DELETE SET DEFAULT);\
         INSERT INTO p VALUES(1), (9);\
         INSERT INTO d VALUES(1);\
         INSERT INTO e VALUES(1);\
         PRAGMA foreign_keys=ON;\
         DELETE FROM p WHERE id = 1;\
         SELECT x IS NULL FROM d;\
         SELECT x FROM e;",
    );
    // A default that no longer has a parent row fails the statement.
    assert_error(
        "set_default_missing_parent",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE e(x DEFAULT 9 REFERENCES p(id) ON DELETE SET DEFAULT);\
         INSERT INTO p VALUES(1);\
         INSERT INTO e VALUES(1);\
         PRAGMA foreign_keys=ON;\
         DELETE FROM p WHERE id = 1;",
        "FOREIGN KEY constraint failed",
    );
    // CASCADE on UPDATE rewrites the child key to the new parent key.
    assert_script(
        "update_cascade",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(x REFERENCES p(id) ON UPDATE CASCADE);\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1);\
         PRAGMA foreign_keys=ON;\
         UPDATE p SET id = 7;\
         SELECT x FROM c;",
    );
}

#[test]
fn self_referential_delete_then_reinsert_in_one_transaction() {
    assert_script(
        "self_ref_deferred",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, parent REFERENCES t(id));\
         INSERT INTO t VALUES(1, NULL), (2, 1), (3, 2);\
         PRAGMA foreign_keys=ON;\
         BEGIN;\
         PRAGMA defer_foreign_keys=ON;\
         DELETE FROM t WHERE id = 1;\
         INSERT INTO t VALUES(1, NULL);\
         COMMIT;\
         SELECT id, parent FROM t ORDER BY id;",
    );
    // Without deferral the delete fails immediately.
    assert_error(
        "self_ref_immediate",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, parent REFERENCES t(id));\
         INSERT INTO t VALUES(1, NULL), (2, 1);\
         PRAGMA foreign_keys=ON;\
         DELETE FROM t WHERE id = 1;",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn parent_affinity_and_collation_apply_to_lookups() {
    assert_script(
        "affinity_collation",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(x TEXT REFERENCES p(id));\
         CREATE TABLE n(a TEXT COLLATE NOCASE UNIQUE);\
         CREATE TABLE cn(x TEXT REFERENCES n(a));\
         CREATE TABLE tp(a TEXT UNIQUE);\
         CREATE TABLE ct(x INTEGER REFERENCES tp(a));\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES('01');\
         INSERT INTO n VALUES('AbC');\
         INSERT INTO cn VALUES('abc');\
         INSERT INTO cn VALUES('ABC');\
         INSERT INTO tp VALUES('1');\
         INSERT INTO ct VALUES(1);\
         SELECT count(*) FROM c;\
         SELECT count(*) FROM cn;\
         SELECT count(*) FROM ct;",
    );
    // The parent collation is also used when deleting the parent.
    assert_error(
        "collation_delete",
        "CREATE TABLE n(a TEXT COLLATE NOCASE UNIQUE);\
         CREATE TABLE cn(x TEXT REFERENCES n(a));\
         PRAGMA foreign_keys=ON;\
         INSERT INTO n VALUES('AbC');\
         INSERT INTO cn VALUES('abc');\
         DELETE FROM n WHERE a = 'ABC';",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn mismatch_for_missing_parent_and_non_unique_parent_key() {
    assert_error(
        "missing_parent",
        "CREATE TABLE cm(x REFERENCES nosuch);\
         PRAGMA foreign_keys=ON;\
         INSERT INTO cm VALUES(1);",
        "no such table: main.nosuch",
    );
    // UNIQUE(a) does not cover the composite (a, b) parent key.
    assert_error(
        "non_unique_parent",
        "CREATE TABLE q(a INTEGER, b INTEGER, UNIQUE(a));\
         CREATE TABLE cq(x INTEGER, y INTEGER, FOREIGN KEY(x, y) REFERENCES q(a, b));\
         PRAGMA foreign_keys=ON;\
         INSERT INTO cq VALUES(1, 2);",
        "foreign key mismatch",
    );
}

#[test]
fn foreign_key_check_after_cascade_and_list_output() {
    assert_script(
        "fk_check_and_list",
        "CREATE TABLE p(a INTEGER, b TEXT, PRIMARY KEY(a, b), UNIQUE(b, a));\
         CREATE TABLE c(x INTEGER, y TEXT,\
             FOREIGN KEY(x, y) REFERENCES p(a, b) ON DELETE CASCADE ON UPDATE SET NULL);\
         CREATE TABLE r(x INTEGER, y TEXT,\
             FOREIGN KEY(y, x) REFERENCES p(b, a) ON DELETE RESTRICT ON UPDATE NO ACTION);\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES(1, 'one'), (2, 'two');\
         INSERT INTO c VALUES(1, 'one');\
         INSERT INTO r VALUES(2, 'two');\
         PRAGMA foreign_key_list(c);\
         PRAGMA foreign_key_list(r);\
         DELETE FROM p WHERE a = 1;\
         SELECT count(*) FROM c;\
         PRAGMA foreign_key_check;",
    );
    // An orphan inserted with enforcement off is reported by the check.
    assert_script(
        "fk_check_reports_orphan",
        "CREATE TABLE p(a INTEGER PRIMARY KEY);\
         CREATE TABLE c(x REFERENCES p(a) ON DELETE CASCADE);\
         INSERT INTO c VALUES(42);\
         PRAGMA foreign_key_check;\
         PRAGMA foreign_key_check(c);",
    );
}

#[test]
fn without_rowid_parent_and_child() {
    assert_script(
        "without_rowid",
        "CREATE TABLE p(a TEXT PRIMARY KEY, b INTEGER) WITHOUT ROWID;\
         CREATE TABLE c(x TEXT PRIMARY KEY REFERENCES p(a) ON DELETE CASCADE) WITHOUT ROWID;\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES('k', 1);\
         INSERT INTO c VALUES('k');\
         DELETE FROM p;\
         SELECT count(*) FROM c;",
    );
    assert_error(
        "without_rowid_mismatch",
        "CREATE TABLE p(a TEXT PRIMARY KEY) WITHOUT ROWID;\
         CREATE TABLE c(x TEXT PRIMARY KEY REFERENCES p(a)) WITHOUT ROWID;\
         PRAGMA foreign_keys=ON;\
         INSERT INTO c VALUES('missing');",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn child_trigger_fires_during_a_cascade() {
    assert_script(
        "cascade_child_trigger",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON DELETE CASCADE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER cd AFTER DELETE ON c BEGIN INSERT INTO log VALUES(OLD.pid); END;\
         PRAGMA foreign_keys=ON;\
         INSERT INTO p VALUES(1), (2);\
         INSERT INTO c VALUES(1), (2);\
         DELETE FROM p WHERE id = 1;\
         SELECT count(*) FROM c;\
         SELECT * FROM log;",
    );
}
