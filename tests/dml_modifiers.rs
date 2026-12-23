//! DML modifier edges: UPSERT conflict-target matching, multi-row VALUES and
//! INSERT ... SELECT width checks, REPLACE foreign key actions, and the
//! AUTOINCREMENT allocator after an UPSERT's triggers. Differential against
//! the reference SQLite CLI.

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
        "rusty-sqlite-dml-modifiers-{}-{name}",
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

/// Runs statements one at a time and keeps going after errors, like the
/// reference CLI reading from stdin. Each entry is a complete statement, so
/// trigger bodies may contain semicolons.
fn ours_statements(db: &Path, statements: &[&str]) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let mut results = Vec::new();
    for statement in statements {
        if let Ok(result) = executor::execute(&mut pager, statement) {
            results.push(result);
        }
    }
    render(&results)
}

fn assert_statements(name: &str, statements: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let script = statements.join(";\n") + ";\n";
    let expected = sqlite3_stdin(&dir.join("ref.db"), &script);
    let actual = ours_statements(&dir.join("ours.db"), statements);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "dml modifier script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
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
        "dml modifier script mismatch for {name}"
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
        "dml modifier script mismatch for {name}"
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

/// Like [`assert_error`], but each entry is a complete statement so trigger
/// bodies may contain semicolons.
fn assert_statements_error(name: &str, statements: &[&str], needle: &str) {
    let dir = temp_dir(name);
    let mut pager = Pager::open_or_create(dir.join("ours.db")).expect("open");
    let mut actual = String::new();
    for statement in statements {
        if let Err(err) = executor::execute(&mut pager, statement) {
            actual = err.to_string();
        }
    }
    assert!(
        actual.contains(needle),
        "expected {needle:?}, got {actual:?} for {name}"
    );
    if oracle_available() {
        let script = statements.join(";\n") + ";\n";
        let expected = sqlite3_error(&dir.join("ref.db"), &script);
        assert!(
            expected.contains(needle),
            "reference did not report {needle:?}: {expected:?}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

// D1: every spelling of the rowid (`rowid`, `_rowid_`, `oid`, any case) is a
// valid conflict target, with or without an INTEGER PRIMARY KEY alias.
#[test]
fn rowid_target_names() {
    assert_script(
        "rowid_target_names",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, c);\
         INSERT INTO t VALUES(1, 10, 'x');\
         INSERT INTO t VALUES(1, 11, 'y') ON CONFLICT(rowid) DO UPDATE SET c = 'via_rowid';\
         INSERT INTO t VALUES(1, 12, 'z') ON CONFLICT(_rowid_) DO UPDATE SET c = 'via__rowid_';\
         INSERT INTO t VALUES(1, 13, 'w') ON CONFLICT(ID) DO UPDATE SET c = 'via_ID';\
         INSERT INTO t VALUES(1, 14, 'v') ON CONFLICT(oid) DO UPDATE SET c = 'via_oid';\
         SELECT * FROM t;",
    );
    // A plain rowid table accepts the target, but it does not catch a
    // conflict on another constraint.
    assert_error(
        "rowid_target_no_alias",
        "CREATE TABLE t(a, b UNIQUE);\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(2, 10) ON CONFLICT(rowid) DO NOTHING;",
        "UNIQUE constraint failed: t.b",
    );
}

// D2: an index holding the INTEGER PRIMARY KEY alias cannot be a conflict
// target, even when the target names exactly its columns.
#[test]
fn index_containing_ipk_is_not_targetable() {
    assert_error(
        "ipk_index_target",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, UNIQUE(id, a));\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(id, a) DO UPDATE SET a = excluded.a;",
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
    );
    assert_error(
        "ipk_index_target_reversed",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, UNIQUE(a, id));\
         INSERT INTO t VALUES(1, 10);\
         INSERT INTO t VALUES(1, 20) ON CONFLICT(a, id) DO UPDATE SET a = excluded.a;",
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
    );
}

// D3: a repeated index column needs a repeated target column.
#[test]
fn repeated_index_columns() {
    assert_error(
        "repeated_index_short_target",
        "CREATE TABLE t(a, b, UNIQUE(a, a));\
         INSERT INTO t VALUES(1, 2);\
         INSERT INTO t VALUES(1, 3) ON CONFLICT(a) DO UPDATE SET b = excluded.b;",
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
    );
    assert_script(
        "repeated_index_full_target",
        "CREATE TABLE t(a, b, UNIQUE(a, a));\
         INSERT INTO t VALUES(1, 2);\
         INSERT INTO t VALUES(1, 3) ON CONFLICT(a, a) DO UPDATE SET b = excluded.b;\
         SELECT * FROM t;",
    );
}

// D4: rows of one VALUES list must all have the same width, before the table
// or column list is looked at.
#[test]
fn values_width_mismatch() {
    assert_error(
        "values_width_mismatch",
        "CREATE TABLE t(a, b);\
         INSERT INTO t VALUES(1), (2, 2);",
        "all VALUES must have the same number of terms",
    );
    assert_error(
        "values_width_mismatch_named",
        "CREATE TABLE t(a, b);\
         INSERT INTO t(a) VALUES(1, 2), (3);",
        "all VALUES must have the same number of terms",
    );
    assert_error(
        "values_width_mismatch_missing_table",
        "INSERT INTO missing VALUES(1), (2, 3);",
        "all VALUES must have the same number of terms",
    );
}

// D5: INSERT ... SELECT checks the SELECT's width even when it returns no
// rows, using the same wording as a VALUES row.
#[test]
fn select_width_checked_without_rows() {
    assert_error(
        "select_width_zero_rows",
        "CREATE TABLE t(a, b);\
         INSERT INTO t SELECT 1 WHERE 0;",
        "table t has 2 columns but 1 values were supplied",
    );
    assert_error(
        "select_width_zero_rows_named",
        "CREATE TABLE t(a, b);\
         INSERT INTO t(a) SELECT 1, 2 WHERE 0;",
        "2 values for 1 columns",
    );
}

// D6: a bad column in an INSERT list names the table.
#[test]
fn insert_column_name_error() {
    assert_error(
        "insert_column_name",
        "CREATE TABLE t(a, b);\
         INSERT INTO t(nope) VALUES(1);",
        "table t has no column named nope",
    );
}

// D7: the row deleted by OR REPLACE runs parent-side foreign key actions.
#[test]
fn replace_runs_parent_foreign_key_actions() {
    assert_script(
        "replace_fk_actions",
        "PRAGMA foreign_keys = ON;\
         CREATE TABLE p(id INTEGER PRIMARY KEY, u UNIQUE);\
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p(id) ON DELETE CASCADE);\
         CREATE TABLE s(id INTEGER PRIMARY KEY, pid REFERENCES p(id) ON DELETE SET NULL);\
         INSERT INTO p VALUES(1, 10);\
         INSERT INTO c VALUES(1, 1);\
         INSERT INTO s VALUES(1, 1);\
         INSERT OR REPLACE INTO p VALUES(2, 10);\
         SELECT * FROM p;\
         SELECT * FROM c;\
         SELECT * FROM s;",
    );
    assert_script_continuing(
        "replace_fk_restrict",
        "PRAGMA foreign_keys = ON;\
         CREATE TABLE p(id INTEGER PRIMARY KEY, u UNIQUE);\
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p(id) ON DELETE RESTRICT);\
         INSERT INTO p VALUES(1, 10);\
         INSERT INTO c VALUES(1, 1);\
         INSERT OR REPLACE INTO p VALUES(2, 10);\
         SELECT * FROM p;\
         SELECT * FROM c;",
    );
}

// D8: an UPSERT DO UPDATE runs UPDATE triggers, so the rowid allocator must
// see rows they inserted before allocating the next row.
#[test]
fn upsert_update_trigger_advances_allocator() {
    assert_script(
        "upsert_trigger_allocator",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE);\
         CREATE TRIGGER au AFTER UPDATE ON t BEGIN INSERT INTO t(id, u) VALUES(10, 999); END;\
         INSERT INTO t(u) VALUES(1);\
         INSERT INTO t(u) VALUES(2);\
         INSERT INTO t(u) VALUES(50), (1), (60) ON CONFLICT(u) DO UPDATE SET u = u + 100;\
         SELECT * FROM t ORDER BY id;\
         SELECT seq FROM sqlite_sequence WHERE name = 't';",
    );
}

// D9: REPLACE fills a violated NOT NULL column from its default, on both
// INSERT and UPDATE, and only aborts when there is no default.
#[test]
fn replace_fills_not_null_from_default() {
    assert_script(
        "replace_not_null_default",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, n NOT NULL DEFAULT 5, u UNIQUE);\
         INSERT INTO t VALUES(1, 1, 10);\
         INSERT OR REPLACE INTO t VALUES(2, NULL, 20);\
         INSERT OR REPLACE INTO t(u, n) VALUES(10, NULL);\
         SELECT * FROM t ORDER BY id;\
         CREATE TABLE g(a NOT NULL DEFAULT 5, g AS (a * 2));\
         INSERT OR REPLACE INTO g VALUES(NULL) RETURNING *;\
         UPDATE OR REPLACE t SET n = NULL WHERE id = 3 RETURNING *;\
         SELECT * FROM t ORDER BY id;",
    );
    assert_error(
        "replace_not_null_without_default",
        "CREATE TABLE m(a NOT NULL DEFAULT 1, b NOT NULL);\
         INSERT OR REPLACE INTO m VALUES(NULL, NULL);",
        "NOT NULL constraint failed: m.b",
    );
}

// D10: a BEFORE UPDATE trigger fired by DO UPDATE may rewrite or delete the
// row; the upsert then reloads unassigned columns or skips the row.
#[test]
fn upsert_update_honours_before_trigger_changes() {
    assert_script(
        "upsert_before_trigger_rewrites",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
         INSERT INTO t VALUES(1, 10, 100);\
         CREATE TRIGGER bu BEFORE UPDATE ON t BEGIN UPDATE t SET b = 999 WHERE id = OLD.id; END;\
         INSERT INTO t VALUES(1, 20, 200) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             RETURNING id, a, b;\
         SELECT * FROM t;",
    );
    assert_script(
        "upsert_before_trigger_deletes",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
         INSERT INTO t VALUES(1, 10, 100);\
         CREATE TRIGGER bu BEFORE UPDATE ON t BEGIN DELETE FROM t WHERE id = OLD.id; END;\
         INSERT INTO t VALUES(1, 20, 200) ON CONFLICT(id) DO UPDATE SET a = excluded.a \
             RETURNING id, a, b;\
         SELECT * FROM t;",
    );
}

// D11: once a REPLACE delete has fired DELETE triggers, a remaining conflict
// is rechecked with ABORT instead of being replaced again.
#[test]
fn replace_rechecks_after_triggers() {
    assert_statements(
        "replace_trigger_recheck_insert",
        &[
            "PRAGMA recursive_triggers = ON",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE)",
            "CREATE TABLE flag(x)",
            "CREATE TRIGGER ad AFTER DELETE ON t WHEN NOT EXISTS(SELECT 1 FROM flag) \
             BEGIN INSERT INTO flag VALUES(1); INSERT INTO t VALUES(100, 10); END",
            "INSERT INTO t VALUES(1, 10)",
            "INSERT OR REPLACE INTO t VALUES(2, 10)",
            "SELECT * FROM t ORDER BY id",
        ],
    );
    assert_statements(
        "replace_trigger_recheck_update",
        &[
            "PRAGMA recursive_triggers = ON",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE)",
            "CREATE TABLE flag(x)",
            "CREATE TRIGGER ad AFTER DELETE ON t WHEN NOT EXISTS(SELECT 1 FROM flag) \
             BEGIN INSERT INTO flag VALUES(1); INSERT INTO t VALUES(100, 10); END",
            "INSERT INTO t VALUES(1, 10), (2, 20)",
            "UPDATE OR REPLACE t SET u = 10 WHERE id = 2",
            "SELECT * FROM t ORDER BY id",
        ],
    );
}

// D12: a REPLACE row conflicting on two indexes deletes both rows, in the
// order SQLite checks the constraints, without an early abort.
#[test]
fn replace_deletes_every_conflicting_index() {
    assert_statements(
        "replace_two_index_deletes",
        &[
            "PRAGMA recursive_triggers = ON",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE, v UNIQUE)",
            "CREATE TABLE log(x)",
            "CREATE TRIGGER bd BEFORE DELETE ON t BEGIN \
             INSERT INTO log VALUES(OLD.id || ':' || OLD.u || ':' || OLD.v); END",
            "INSERT INTO t VALUES(1, 1, 1), (2, 2, 2)",
            "INSERT OR REPLACE INTO t VALUES(3, 1, 2)",
            "SELECT * FROM t ORDER BY id",
            "SELECT group_concat(x, ',') FROM log",
        ],
    );
    assert_statements(
        "update_replace_two_index_deletes",
        &[
            "PRAGMA recursive_triggers = ON",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE, v UNIQUE)",
            "CREATE TABLE log(x)",
            "CREATE TRIGGER bd BEFORE DELETE ON t BEGIN \
             INSERT INTO log VALUES(OLD.id || ':' || OLD.u || ':' || OLD.v); END",
            "INSERT INTO t VALUES(1, 1, 1), (2, 2, 2), (3, 3, 3)",
            "UPDATE OR REPLACE t SET u = 1, v = 2 WHERE id = 3",
            "SELECT * FROM t ORDER BY id",
            "SELECT group_concat(x, ',') FROM log",
        ],
    );
}

// D13: DEFAULT VALUES cannot carry a column list; the width error comes
// after the column names are resolved.
#[test]
fn default_values_with_column_list() {
    assert_error(
        "default_values_columns",
        "CREATE TABLE t(a DEFAULT 7, b DEFAULT 9);\
         INSERT INTO t(a) DEFAULT VALUES;",
        "0 values for 1 columns",
    );
    assert_error(
        "default_values_bad_column",
        "CREATE TABLE t(a DEFAULT 7, b DEFAULT 9);\
         INSERT INTO t(nope) DEFAULT VALUES;",
        "table t has no column named nope",
    );
    assert_script(
        "default_values_plain",
        "CREATE TABLE t(a DEFAULT 7, b DEFAULT 9);\
         INSERT INTO t DEFAULT VALUES RETURNING *;\
         SELECT * FROM t;",
    );
}

// D14: a view accepts the rowid pseudo-column in an INSERT column list (it is
// type-checked, then dropped) but rejects UPSERT.
#[test]
fn view_insert_modifiers() {
    assert_script(
        "view_rowid_insert",
        "CREATE TABLE t(a PRIMARY KEY, b);\
         CREATE VIEW v AS SELECT a, b FROM t;\
         CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES(NEW.a, NEW.b); END;\
         INSERT INTO v(rowid, a, b) VALUES(5, 1, 2);\
         INSERT INTO v(_rowid_, a, b) VALUES(NULL, 3, 4);\
         SELECT * FROM t ORDER BY a;",
    );
    assert_statements_error(
        "view_upsert",
        &[
            "CREATE TABLE t(a PRIMARY KEY, b)",
            "CREATE VIEW v AS SELECT a, b FROM t",
            "CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES(NEW.a, NEW.b); END",
            "INSERT INTO v VALUES(1, 10) ON CONFLICT DO NOTHING",
        ],
        "cannot UPSERT a view",
    );
}

// D15: a column named twice in an INSERT list keeps its first value, while
// the rowid (or its alias) keeps the last.
#[test]
fn duplicate_insert_columns() {
    assert_script(
        "duplicate_insert_columns",
        "CREATE TABLE t(a, b);\
         INSERT INTO t(a, a) VALUES(1, 2);\
         INSERT INTO t(a, b, a) VALUES(3, 4, 5);\
         SELECT * FROM t;\
         CREATE TABLE u(id INTEGER PRIMARY KEY, a);\
         INSERT INTO u(rowid, id, a) VALUES(1, 2, 'x');\
         INSERT INTO u(id, rowid, a) VALUES(3, 4, 'y');\
         INSERT INTO u(id, id, a) VALUES(5, 6, 'z');\
         SELECT * FROM u;",
    );
}

// D16: an unknown conflict-target column is a name error, not the generic
// "does not match" error.
#[test]
fn upsert_target_unknown_column() {
    assert_error(
        "upsert_target_unknown_column",
        "CREATE TABLE t(a UNIQUE, b);\
         INSERT INTO t VALUES(1, 2) ON CONFLICT(nope) DO NOTHING;",
        "no such column: nope",
    );
}
