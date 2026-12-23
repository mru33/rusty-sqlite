//! Trigger corner cases, differential against the reference SQLite CLI.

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

/// Runs one SQL statement through the reference CLI and returns stderr.
fn sqlite3_error(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-trigger-edge-{}-{name}",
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

/// Runs the same script through both engines and compares their output.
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
        "trigger script mismatch for {name}"
    );
    let _ = fs::remove_dir_all(dir);
}

/// Runs `sql` after `setup` and asserts both engines reject it with `expected`.
fn assert_error(name: &str, setup: &str, sql: &str, expected: &str) {
    let dir = temp_dir(name);
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    if !setup.is_empty() {
        executor::execute_all(&mut pager, setup).unwrap();
    }
    let err = executor::execute_all(&mut pager, sql).unwrap_err();
    assert!(
        err.to_string().contains(expected),
        "{name}: expected {expected:?}, got {err}"
    );
    drop(pager);

    if oracle_available() {
        let ref_db = dir.join("ref.db");
        if !setup.is_empty() {
            let mut ref_pager = Pager::open_or_create(&ref_db).unwrap();
            executor::execute_all(&mut ref_pager, setup).unwrap();
            drop(ref_pager);
        }
        let stderr = sqlite3_error(&ref_db, sql);
        assert!(
            stderr.contains(expected),
            "{name}: reference said {stderr:?}, expected {expected:?}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn insert_trigger_on_without_rowid_sees_new_primary_key_and_column() {
    // WITHOUT ROWID rows have no rowid, so NEW.<pk> comes from the record
    // itself; NEW.other and a later AFTER image must agree.
    assert_script(
        "without_rowid_insert",
        "CREATE TABLE t(id TEXT PRIMARY KEY, n) WITHOUT ROWID;\
         CREATE TABLE log(x);\
         CREATE TRIGGER bi BEFORE INSERT ON t BEGIN \
             INSERT INTO log VALUES('b ' || NEW.id || '=' || NEW.n);\
         END;\
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN \
             INSERT INTO log VALUES('a ' || NEW.id || '=' || NEW.n);\
         END;\
         INSERT INTO t VALUES('k1', 7), ('k2', 8);\
         SELECT * FROM log;\
         SELECT id, n FROM t ORDER BY id;",
    );
}

#[test]
fn old_in_instead_of_insert_is_rejected() {
    assert_error(
        "old_instead_of_insert",
        "CREATE TABLE base(a, b);\
         CREATE VIEW v AS SELECT a, b FROM base;\
         CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN SELECT OLD.a; END;",
        "INSERT INTO v VALUES(1, 2);",
        "no such column: OLD.a",
    );
}

#[test]
fn new_in_instead_of_delete_is_rejected() {
    assert_error(
        "new_instead_of_delete",
        "CREATE TABLE base(a, b); INSERT INTO base VALUES(1, 2);\
         CREATE VIEW v AS SELECT a, b FROM base;\
         CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN SELECT NEW.a; END;",
        "DELETE FROM v;",
        "no such column: NEW.a",
    );
}

#[test]
fn update_of_multiple_columns_fires_once_per_row() {
    // One trigger per row even when both listed columns are assigned, and
    // never for an assignment that only touches an unlisted column.
    assert_script(
        "update_of_multi",
        "CREATE TABLE t(a, b, c);\
         CREATE TABLE log(x);\
         CREATE TRIGGER u AFTER UPDATE OF a, b ON t BEGIN \
             INSERT INTO log VALUES(OLD.a || '>' || NEW.a || ',' || OLD.b || '>' || NEW.b);\
         END;\
         INSERT INTO t VALUES(1, 2, 3);\
         UPDATE t SET b = 20;\
         UPDATE t SET a = 10, b = 200;\
         UPDATE t SET c = 30;\
         SELECT * FROM log;",
    );
}

#[test]
fn raise_ignore_in_a_when_subquery_skips_the_row() {
    assert_script(
        "when_subquery_ignore",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr BEFORE INSERT ON t WHEN (SELECT RAISE(IGNORE)) IS NULL BEGIN \
             SELECT 1;\
         END;\
         INSERT INTO t VALUES(1), (2);\
         SELECT * FROM t;",
    );
}

#[test]
fn raise_abort_in_a_when_subquery_fails_the_statement() {
    assert_error(
        "when_subquery_abort",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr BEFORE INSERT ON t WHEN (SELECT RAISE(ABORT, 'boom')) IS NULL BEGIN \
             SELECT 1;\
         END;",
        "INSERT INTO t VALUES(1);",
        "boom",
    );
}

#[test]
fn instead_of_update_and_delete_see_old_and_new() {
    assert_script(
        "instead_of_update_delete",
        "CREATE TABLE base(a, b);\
         INSERT INTO base VALUES(1, 2), (3, 4);\
         CREATE VIEW v AS SELECT a, b FROM base;\
         CREATE TABLE log(x);\
         CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN \
             INSERT INTO log VALUES('u ' || OLD.a || '>' || NEW.a || ' b ' || OLD.b || '>' || NEW.b);\
             UPDATE base SET a = NEW.a, b = NEW.b WHERE a = OLD.a;\
         END;\
         CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN \
             INSERT INTO log VALUES('d ' || OLD.a || ',' || OLD.b);\
             DELETE FROM base WHERE a = OLD.a;\
         END;\
         UPDATE v SET a = 10 WHERE a = 1;\
         DELETE FROM v WHERE a = 3;\
         SELECT * FROM log;\
         SELECT * FROM base ORDER BY a;",
    );
}

#[test]
fn runaway_recursion_reports_triggers_nested_too_deep() {
    let dir = temp_dir("recursion_limit");
    let setup = "PRAGMA recursive_triggers = on;\
                 CREATE TABLE t(n);\
                 CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO t VALUES(NEW.n + 1); END;";
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES(1);").unwrap_err();
    assert!(
        err.to_string().contains("triggers nested too deep"),
        "expected the nesting error, got {err}"
    );
    // The aborted statement is rolled back and the connection stays usable.
    let after = executor::execute_all(&mut pager, "SELECT count(*) FROM t;").unwrap();
    assert_eq!(render(&after), "0");
    drop(pager);

    if oracle_available() {
        let stderr = sqlite3_error(
            &dir.join("ref.db"),
            &format!("{setup} INSERT INTO t VALUES(1);"),
        );
        assert!(
            stderr.contains("triggers nested too deep"),
            "reference said {stderr:?}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn old_new_are_substituted_in_window_specs() {
    assert_script(
        "window_specs",
        "CREATE TABLE t(a);\
         CREATE TABLE src(z);\
         CREATE TABLE log(x);\
         INSERT INTO src VALUES(10), (20), (30);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO log SELECT count(*) OVER (PARTITION BY NEW.a ORDER BY NEW.a) FROM src;\
             INSERT INTO log SELECT count(*) OVER w FROM src WINDOW w AS (PARTITION BY NEW.a);\
             INSERT INTO log SELECT count(*) FILTER (WHERE NEW.a > 0) OVER (PARTITION BY NEW.a) FROM src;\
         END;\
         INSERT INTO t VALUES(5);\
         SELECT * FROM log;",
    );
}

#[test]
fn old_new_are_substituted_in_upsert_clauses() {
    assert_script(
        "upsert_old_new",
        "CREATE TABLE u(k PRIMARY KEY, v);\
         CREATE TABLE log(x);\
         CREATE TRIGGER ui AFTER INSERT ON u BEGIN \
             INSERT INTO u VALUES(NEW.k, NEW.v) ON CONFLICT(k) DO UPDATE SET v = NEW.v + 100;\
             INSERT INTO log VALUES('i ' || NEW.v);\
         END;\
         INSERT INTO u VALUES(1, 5);\
         CREATE TABLE w(k PRIMARY KEY, v);\
         CREATE TRIGGER wu AFTER UPDATE ON w BEGIN \
             INSERT INTO w VALUES(OLD.k, OLD.v) ON CONFLICT(k) DO UPDATE SET v = OLD.v + NEW.v;\
         END;\
         INSERT INTO w VALUES(1, 10);\
         UPDATE w SET v = 3;\
         SELECT 'u', k, v FROM u;\
         SELECT 'w', k, v FROM w;\
         SELECT * FROM log;",
    );
}

#[test]
fn raise_in_when_clause_is_handled_directly() {
    assert_script(
        "raise_when_direct",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr BEFORE INSERT ON t WHEN RAISE(IGNORE) BEGIN SELECT 1; END;\
         INSERT INTO t VALUES(1), (2);\
         SELECT count(*) FROM t;",
    );
}

#[test]
fn raise_abort_in_when_clause_fails_the_statement() {
    assert_error(
        "raise_when_abort_direct",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr BEFORE INSERT ON t WHEN RAISE(ABORT, 'boom') BEGIN SELECT 1; END;",
        "INSERT INTO t VALUES(1);",
        "boom",
    );
}

#[test]
fn raise_ignore_in_a_body_subquery_skips_the_row() {
    assert_script(
        "ignore_body_subquery",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr BEFORE INSERT ON t BEGIN \
             INSERT INTO log SELECT RAISE(IGNORE) WHERE NEW.a = 2;\
             INSERT INTO log VALUES('row ' || NEW.a);\
         END;\
         INSERT INTO t VALUES(1), (2);\
         SELECT * FROM t;\
         SELECT * FROM log;",
    );
}

#[test]
fn before_insert_nested_update_does_not_change_new() {
    // The nested UPDATE rewrites the existing row, but NEW keeps the values
    // the INSERT statement supplied.
    assert_script(
        "before_insert_nested_update",
        "CREATE TABLE t(id, a, b);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bi BEFORE INSERT ON t WHEN NEW.a = 10 BEGIN \
             UPDATE t SET b = 'changed' WHERE id = NEW.id;\
             INSERT INTO log VALUES('bi ' || NEW.a || '/' || NEW.b);\
         END;\
         INSERT INTO t VALUES(1, 1, 'old');\
         INSERT INTO t VALUES(1, 10, 'orig');\
         SELECT * FROM t ORDER BY b;\
         SELECT * FROM log;",
    );
}

#[test]
fn returning_on_a_view_uses_the_new_image() {
    assert_script(
        "view_returning",
        "CREATE TABLE base(a, b);\
         INSERT INTO base VALUES(1, 2);\
         CREATE VIEW v AS SELECT a, b FROM base;\
         CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN \
             INSERT INTO base VALUES(NEW.a + 100, NEW.b + 100);\
         END;\
         CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN \
             UPDATE base SET a = NEW.a + 100;\
         END;\
         CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN \
             DELETE FROM base;\
         END;\
         INSERT INTO v VALUES(3, 4) RETURNING a, b;\
         UPDATE v SET a = 10 RETURNING a, b;\
         DELETE FROM v RETURNING a, b;\
         SELECT * FROM base;",
    );
}

#[test]
fn view_column_affinity_is_not_applied_to_new() {
    // A view does not apply the underlying column's affinity: NEW keeps the
    // value as written, and RETURNING shows it unchanged.
    assert_script(
        "view_affinity",
        "CREATE TABLE base(a INTEGER, b TEXT);\
         CREATE VIEW v AS SELECT a, b FROM base;\
         CREATE TABLE log(x);\
         CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN \
             INSERT INTO log VALUES(typeof(NEW.a) || ':' || NEW.a || ',' || typeof(NEW.b) || ':' || NEW.b);\
         END;\
         INSERT INTO v VALUES('5', 6) RETURNING a, typeof(a), b, typeof(b);\
         SELECT * FROM log;",
    );
}

#[test]
fn instead_of_view_images_keep_column_collations() {
    assert_script(
        "instead_of_collations",
        "CREATE TABLE base(a TEXT COLLATE NOCASE);\
         INSERT INTO base VALUES('abc');\
         CREATE VIEW v AS SELECT a FROM base;\
         CREATE TABLE log(x);\
         CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN \
             INSERT INTO log VALUES(NEW.a = 'ABC');\
         END;\
         CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN \
             INSERT INTO log VALUES(OLD.a = 'ABC');\
             INSERT INTO log VALUES(NEW.a = 'XYZ');\
         END;\
         CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN \
             INSERT INTO log VALUES(OLD.a = 'ABC');\
         END;\
         INSERT INTO v VALUES('AbC');\
         UPDATE v SET a = 'xyz';\
         DELETE FROM v;\
         SELECT * FROM log;",
    );
}

#[test]
fn replace_delete_images_keep_column_collations() {
    assert_script(
        "replace_collations",
        "PRAGMA recursive_triggers = on;\
         CREATE TABLE t(a TEXT COLLATE NOCASE UNIQUE);\
         INSERT INTO t VALUES('abc');\
         CREATE TABLE log(x);\
         CREATE TRIGGER bd BEFORE DELETE ON t BEGIN \
             INSERT INTO log VALUES('before ' || (OLD.a = 'ABC'));\
         END;\
         CREATE TRIGGER ad AFTER DELETE ON t BEGIN \
             INSERT INTO log VALUES('after ' || (OLD.a = 'ABC'));\
         END;\
         INSERT OR REPLACE INTO t VALUES('AbC');\
         SELECT * FROM log;",
    );
}

#[test]
fn a_relation_without_the_column_does_not_shadow_new() {
    // `new` has only column b, so NEW.a still resolves to the trigger row;
    // NEW.b resolves to the FROM relation.
    assert_script(
        "shadow_fallback",
        "CREATE TABLE t(a);\
         CREATE TABLE new(b);\
         INSERT INTO new VALUES(100), (200);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO log SELECT NEW.a || '/' || NEW.b FROM new;\
         END;\
         INSERT INTO t VALUES(7);\
         SELECT * FROM log;",
    );
}

#[test]
fn nested_queries_restart_pseudo_table_shadowing() {
    // A FROM relation named NEW shadows only in its own query scope: inside a
    // subquery, NEW.a is the trigger row again unless that subquery has its
    // own relation named NEW.
    assert_script(
        "shadow_reset",
        "CREATE TABLE t(a);\
         CREATE TABLE new(a);\
         INSERT INTO new VALUES(100);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO log WITH new AS (SELECT 100 AS a) SELECT (SELECT NEW.a) FROM new;\
             INSERT INTO log SELECT 'on ' || (SELECT count(*) FROM new JOIN (SELECT 7 AS c) y ON NEW.a = y.c);\
             INSERT INTO log SELECT 'sub ' || (SELECT count(*) FROM new JOIN (SELECT 7 AS c) y ON (SELECT NEW.a) = y.c);\
             INSERT INTO log SELECT (SELECT (SELECT NEW.a) FROM new) FROM new;\
         END;\
         INSERT INTO t VALUES(7);\
         SELECT * FROM log;",
    );
}

#[test]
fn returning_in_a_trigger_body_is_rejected() {
    assert_error(
        "returning_in_trigger",
        "CREATE TABLE t(a);",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES(1) RETURNING a; END;",
        "cannot use RETURNING in a trigger",
    );
}

#[test]
fn foreign_key_delete_actions_fire_child_triggers() {
    assert_script(
        "fk_delete_cascade",
        "PRAGMA foreign_keys = on;\
         CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON DELETE CASCADE, x);\
         CREATE TABLE log(y);\
         CREATE TRIGGER ad AFTER DELETE ON c BEGIN INSERT INTO log VALUES('del ' || OLD.x); END;\
         CREATE TRIGGER ai AFTER INSERT ON c BEGIN INSERT INTO log VALUES('ins ' || NEW.x); END;\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1, 'a'), (1, 'b');\
         DELETE FROM p WHERE id = 1;\
         SELECT * FROM log;\
         SELECT * FROM c;",
    );
}

#[test]
fn foreign_key_update_cascade_fires_child_triggers() {
    assert_script(
        "fk_update_cascade",
        "PRAGMA foreign_keys = on;\
         CREATE TABLE p(id INTEGER PRIMARY KEY);\
         CREATE TABLE c(pid REFERENCES p(id) ON UPDATE CASCADE, x);\
         CREATE TABLE log(y);\
         CREATE TRIGGER au AFTER UPDATE ON c BEGIN \
             INSERT INTO log VALUES('upd ' || OLD.pid || '>' || NEW.pid || ' ' || OLD.x);\
         END;\
         INSERT INTO p VALUES(1);\
         INSERT INTO c VALUES(1, 'a');\
         UPDATE p SET id = 2;\
         SELECT * FROM log;\
         SELECT * FROM c;",
    );
}

#[test]
fn trigger_body_cte_and_upsert_see_old_and_new() {
    assert_script(
        "cte_upsert_body",
        "CREATE TABLE u(k PRIMARY KEY, v);\
         CREATE TABLE log(x);\
         CREATE TRIGGER ui AFTER INSERT ON u BEGIN \
             INSERT INTO u VALUES(NEW.k + 10, NEW.v) ON CONFLICT(k) DO UPDATE SET v = NEW.v + 100;\
             INSERT INTO log WITH src(z) AS (SELECT NEW.k) SELECT 'row ' || z FROM src;\
         END;\
         INSERT INTO u VALUES(1, 5);\
         SELECT 'u', k, v FROM u ORDER BY k;\
         SELECT * FROM log;",
    );
}
