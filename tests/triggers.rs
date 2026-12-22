//! Trigger tests, differential against the reference SQLite CLI.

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
        "rusty-sqlite-trigger-{}-{name}",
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

#[test]
fn after_insert_with_when_and_new() {
    assert_script(
        "after_insert",
        "CREATE TABLE t(a, b);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t WHEN NEW.a > 0 BEGIN \
             INSERT INTO log VALUES('pos ' || NEW.a || ' ' || NEW.b || ' ' || NEW.rowid);\
         END;\
         INSERT INTO t VALUES(1, 'x'), (0, 'y'), (-2, 'z');\
         SELECT * FROM log;\
         SELECT * FROM t;",
    );
}

#[test]
fn update_of_sees_old_and_new() {
    assert_script(
        "update_of",
        "CREATE TABLE t(a, b);\
         CREATE TABLE log(x);\
         CREATE TRIGGER u AFTER UPDATE OF a ON t BEGIN \
             INSERT INTO log VALUES('u ' || OLD.a || '->' || NEW.a || ' b ' || OLD.b || '->' || NEW.b);\
         END;\
         INSERT INTO t VALUES(1, 'x');\
         UPDATE t SET a = 2;\
         UPDATE t SET a = 2;\
         UPDATE t SET b = 'y';\
         SELECT * FROM log;",
    );
}

#[test]
fn triggers_fire_newest_first() {
    assert_script(
        "ordering",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER b1 BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('b1'); END;\
         CREATE TRIGGER b2 BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('b2'); END;\
         CREATE TRIGGER a1 AFTER INSERT ON t BEGIN INSERT INTO log VALUES('a1'); END;\
         CREATE TRIGGER a2 AFTER INSERT ON t BEGIN INSERT INTO log VALUES('a2'); END;\
         INSERT INTO t VALUES(1);\
         SELECT * FROM log;",
    );
}

#[test]
fn raise_abort_rolls_back_the_statement() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("raise_abort");
    let setup = "CREATE TABLE t(a);\
                CREATE TABLE log(x);\
                CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                    INSERT INTO log VALUES('before ' || NEW.a);\
                    SELECT RAISE(ABORT, 'boom');\
                    INSERT INTO log VALUES('after');\
                END;";
    let inspect = "SELECT 't', a FROM t; SELECT 'log', x FROM log;";

    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES(1);").unwrap_err();
    assert_eq!(err.to_string(), "boom");
    let actual = render(&executor::execute_all(&mut pager, inspect).unwrap());
    drop(pager);

    let reference = sqlite3_stdin(
        &dir.join("ref.db"),
        &format!("{setup}\nINSERT INTO t VALUES(1);\n{inspect}"),
    );
    assert_eq!(actual.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn raise_fail_keeps_changes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("raise_fail");
    let setup = "CREATE TABLE t(a);\
                CREATE TABLE log(x);\
                CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                    INSERT INTO log VALUES('before ' || NEW.a);\
                    SELECT RAISE(FAIL, 'boom');\
                    INSERT INTO log VALUES('after');\
                END;";
    let inspect = "SELECT 't', a FROM t; SELECT 'log', x FROM log;";

    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES(1);").unwrap_err();
    assert_eq!(err.to_string(), "boom");
    let actual = render(&executor::execute_all(&mut pager, inspect).unwrap());
    drop(pager);

    let reference = sqlite3_stdin(
        &dir.join("ref.db"),
        &format!("{setup}\nINSERT INTO t VALUES(1);\n{inspect}"),
    );
    assert_eq!(actual.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn raise_ignore_before_skips_the_row() {
    assert_script(
        "ignore_before",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr BEFORE INSERT ON t BEGIN \
             INSERT INTO log VALUES('b');\
             SELECT RAISE(IGNORE);\
             INSERT INTO log VALUES('never');\
         END;\
         INSERT INTO t VALUES(1);\
         SELECT 't', a FROM t;\
         SELECT 'log', x FROM log;",
    );
}

#[test]
fn raise_ignore_after_keeps_the_row() {
    assert_script(
        "ignore_after",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER older AFTER INSERT ON t BEGIN INSERT INTO log VALUES('older'); END;\
         CREATE TRIGGER newer AFTER INSERT ON t BEGIN \
             INSERT INTO log VALUES('newer');\
             SELECT RAISE(IGNORE);\
         END;\
         INSERT INTO t VALUES(1);\
         SELECT 't', a FROM t;\
         SELECT 'log', x FROM log;",
    );
}

#[test]
fn ignore_in_a_nested_trigger_does_not_abort_the_outer() {
    assert_script(
        "nested_ignore",
        "CREATE TABLE u(b);\
         CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER ui AFTER INSERT ON u BEGIN \
             INSERT INTO log VALUES('ui');\
             SELECT RAISE(IGNORE);\
             INSERT INTO log VALUES('ui-never');\
         END;\
         CREATE TRIGGER ti AFTER INSERT ON t BEGIN \
             INSERT INTO log VALUES('ti-before');\
             INSERT INTO u VALUES(NEW.a);\
             INSERT INTO log VALUES('ti-after');\
         END;\
         INSERT INTO t VALUES(1);\
         SELECT * FROM u;\
         SELECT * FROM t;\
         SELECT * FROM log;",
    );
}

#[test]
fn recursion_is_off_by_default_and_can_be_enabled() {
    assert_script(
        "recursion_off",
        "CREATE TABLE t(n);\
         CREATE TRIGGER r AFTER INSERT ON t WHEN NEW.n < 3 BEGIN INSERT INTO t VALUES(NEW.n + 1); END;\
         INSERT INTO t VALUES(1);\
         SELECT * FROM t ORDER BY n;",
    );
    assert_script(
        "recursion_on",
        "PRAGMA recursive_triggers = on;\
         CREATE TABLE t(n);\
         CREATE TRIGGER r AFTER INSERT ON t WHEN NEW.n < 3 BEGIN INSERT INTO t VALUES(NEW.n + 1); END;\
         INSERT INTO t VALUES(1);\
         SELECT * FROM t ORDER BY n;\
         PRAGMA recursive_triggers;",
    );
}

#[test]
fn instead_of_triggers_on_views() {
    assert_script(
        "instead_of",
        "CREATE TABLE base(a, b);\
         CREATE VIEW v AS SELECT a, b FROM base;\
         CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN INSERT INTO base VALUES(NEW.a, NEW.b); END;\
         CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN UPDATE base SET a = NEW.a, b = NEW.b WHERE a = OLD.a; END;\
         CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN DELETE FROM base WHERE a = OLD.a; END;\
         INSERT INTO v VALUES(1, 'x'), (2, 'y');\
         SELECT * FROM base ORDER BY a;\
         UPDATE v SET b = 'z' WHERE a = 1;\
         SELECT * FROM base ORDER BY a;\
         DELETE FROM v WHERE a = 2;\
         SELECT * FROM base ORDER BY a;",
    );
}

#[test]
fn multiple_instead_of_triggers_fire_newest_first() {
    assert_script(
        "instead_of_order",
        "CREATE TABLE base(a);\
         CREATE TABLE log(x);\
         CREATE VIEW v AS SELECT a FROM base;\
         CREATE TRIGGER vi1 INSTEAD OF INSERT ON v BEGIN INSERT INTO base VALUES(NEW.a); INSERT INTO log VALUES('vi1'); END;\
         CREATE TRIGGER vi2 INSTEAD OF INSERT ON v BEGIN INSERT INTO log VALUES('vi2'); END;\
         INSERT INTO v VALUES(7);\
         SELECT * FROM base;\
         SELECT * FROM log;",
    );
}

#[test]
fn before_insert_rowid_is_provisional() {
    assert_script(
        "before_rowid",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER b BEFORE INSERT ON t BEGIN INSERT INTO log VALUES('b ' || NEW.rowid); END;\
         CREATE TRIGGER a AFTER INSERT ON t BEGIN INSERT INTO log VALUES('a ' || NEW.rowid); END;\
         INSERT INTO t VALUES('x');\
         INSERT INTO t VALUES('y');\
         SELECT * FROM log;",
    );
}

#[test]
fn rowid_allocator_refreshes_after_before_triggers() {
    assert_script(
        "allocator_refresh",
        "CREATE TABLE t(a);\
         CREATE TRIGGER b BEFORE INSERT ON t WHEN NEW.a = 1 BEGIN INSERT INTO t VALUES(100); END;\
         INSERT INTO t VALUES(1);\
         SELECT rowid, a FROM t ORDER BY rowid;",
    );
}

#[test]
fn trigger_body_subqueries_see_old_and_new() {
    assert_script(
        "body_subquery",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO log SELECT NEW.a WHERE NEW.a > 0;\
             INSERT INTO log SELECT (SELECT NEW.a * 2);\
         END;\
         INSERT INTO t VALUES(5), (-1);\
         SELECT * FROM log;",
    );
}

#[test]
fn drop_trigger_and_drop_table_remove_programs() {
    assert_script(
        "drop",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES('x'); END;\
         INSERT INTO t VALUES(1);\
         DROP TRIGGER tr;\
         INSERT INTO t VALUES(2);\
         CREATE TRIGGER tr2 AFTER INSERT ON t BEGIN INSERT INTO log VALUES('y'); END;\
         DROP TABLE t;\
         SELECT type, name FROM sqlite_schema WHERE type = 'trigger';\
         SELECT * FROM log;",
    );
}

#[test]
fn trigger_may_share_a_name_with_a_table() {
    assert_script(
        "same_name",
        "CREATE TABLE same(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER same AFTER INSERT ON same BEGIN INSERT INTO log VALUES('same'); END;\
         INSERT INTO same VALUES(1);\
         CREATE TRIGGER IF NOT EXISTS same AFTER INSERT ON same BEGIN INSERT INTO log VALUES('no'); END;\
         DROP TRIGGER IF EXISTS nope;\
         SELECT * FROM log;",
    );
}

#[test]
fn schema_stores_the_trigger() {
    assert_script(
        "schema",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END;\
         SELECT type, name, tbl_name, rootpage FROM sqlite_schema WHERE type = 'trigger';",
    );
}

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
fn create_trigger_errors() {
    assert_error(
        "missing_table",
        "",
        "CREATE TRIGGER x BEFORE INSERT ON nope BEGIN SELECT 1; END;",
        // The reference CLI qualifies the name as `main.nope`.
        "no such table:",
    );
    assert_error(
        "before_view",
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t;",
        "CREATE TRIGGER x BEFORE INSERT ON v BEGIN SELECT 1; END;",
        "cannot create BEFORE trigger on view: v",
    );
    assert_error(
        "instead_table",
        "CREATE TABLE t(a);",
        "CREATE TRIGGER x INSTEAD OF INSERT ON t BEGIN SELECT 1; END;",
        "cannot create INSTEAD OF trigger on table: t",
    );
    assert_error(
        "duplicate",
        "CREATE TABLE t(a); CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1; END;",
        "CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 2; END;",
        "trigger x already exists",
    );
    assert_error(
        "reserved",
        "CREATE TABLE t(a);",
        "CREATE TRIGGER sqlite_x AFTER INSERT ON t BEGIN SELECT 1; END;",
        "object name reserved for internal use: sqlite_x",
    );
    assert_error(
        "drop_missing",
        "",
        "DROP TRIGGER nope;",
        "no such trigger: nope",
    );
}

#[test]
fn raise_outside_a_trigger_is_rejected() {
    assert_error(
        "raise_outside",
        "",
        "SELECT RAISE(ABORT, 'x');",
        "RAISE() may only be used within a trigger-program",
    );
}

#[test]
fn pseudo_tables_are_checked_when_the_trigger_fires() {
    assert_error(
        "old_on_insert",
        "CREATE TABLE t(a); CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT OLD.a; END;",
        "INSERT INTO t VALUES(1);",
        "no such column: OLD.a",
    );
    assert_error(
        "new_on_delete",
        "CREATE TABLE t(a); CREATE TRIGGER x AFTER DELETE ON t BEGIN SELECT NEW.a; END;",
        "INSERT INTO t VALUES(1); DELETE FROM t;",
        "no such column: NEW.a",
    );
    assert_error(
        "rowid_on_view",
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t;\
         CREATE TRIGGER x INSTEAD OF INSERT ON v BEGIN SELECT NEW.rowid; END;",
        "INSERT INTO v VALUES(1);",
        "no such column: NEW.rowid",
    );
}

#[test]
fn unqualified_columns_are_not_target_columns() {
    assert_error(
        "unqualified",
        "CREATE TABLE t(a); CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT a; END;",
        "INSERT INTO t VALUES(1);",
        "no such column: a",
    );
}

#[test]
fn abort_inside_a_transaction_undoes_only_the_statement() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("tx_abort");
    let setup = "CREATE TABLE t(a);\
                CREATE TABLE log(x);\
                CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                    INSERT INTO log VALUES('row ' || NEW.a);\
                    SELECT RAISE(ABORT, 'boom');\
                END;";

    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    executor::execute(&mut pager, "INSERT INTO log VALUES(0)").unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES(1)").unwrap_err();
    assert_eq!(err.to_string(), "boom");
    let during = render(&[executor::execute(&mut pager, "SELECT * FROM log").unwrap()]);
    executor::execute(&mut pager, "COMMIT").unwrap();
    drop(pager);

    let reference = sqlite3_stdin(
        &dir.join("ref.db"),
        &format!(
            "{setup}\nBEGIN;\nINSERT INTO log VALUES(0);\nINSERT INTO t VALUES(1);\nSELECT * FROM log;\nCOMMIT;"
        ),
    );
    assert_eq!(during.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn rollback_inside_a_transaction_discards_everything() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("tx_rollback");
    let setup = "CREATE TABLE t(a);\
                CREATE TABLE log(x);\
                CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                    INSERT INTO log VALUES('row ' || NEW.a);\
                    SELECT RAISE(ROLLBACK, 'boom');\
                END;";

    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    executor::execute(&mut pager, "INSERT INTO log VALUES(0)").unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES(1)").unwrap_err();
    assert_eq!(err.to_string(), "boom");
    assert!(!pager.in_transaction());
    let during = render(&[executor::execute(&mut pager, "SELECT * FROM log").unwrap()]);
    drop(pager);

    let reference = sqlite3_stdin(
        &dir.join("ref.db"),
        &format!(
            "{setup}\nBEGIN;\nINSERT INTO log VALUES(0);\nINSERT INTO t VALUES(1);\nSELECT * FROM log;"
        ),
    );
    assert_eq!(during.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn update_re_reads_rows_rewritten_by_triggers() {
    // The AFTER trigger rewrites a later row before the outer loop reaches
    // it; the SET expression must see the rewritten value, not the snapshot.
    assert_script(
        "update_reread",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE TRIGGER tr AFTER UPDATE ON t WHEN NEW.id = 1 BEGIN \
             UPDATE t SET a = 100 WHERE id = 2;\
         END;\
         INSERT INTO t VALUES(1, 10), (2, 20);\
         UPDATE t SET a = a + 1;\
         SELECT id, a FROM t ORDER BY id;",
    );
}

#[test]
fn update_skips_rows_deleted_by_triggers() {
    // The BEFORE trigger deletes a later row; the outer loop must not
    // resurrect it by writing it back from the snapshot.
    assert_script(
        "update_deleted",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE TRIGGER tr BEFORE UPDATE ON t WHEN OLD.id = 1 BEGIN \
             DELETE FROM t WHERE id = 2;\
         END;\
         INSERT INTO t VALUES(1, 10), (2, 20);\
         UPDATE t SET a = a + 1;\
         SELECT id, a FROM t ORDER BY id;",
    );
}

#[test]
fn delete_skips_rows_deleted_by_triggers() {
    // Without re-reading, the second doomed row would try to remove index
    // entries that the trigger already removed ("index entry not found").
    assert_script(
        "delete_deleted",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE INDEX ia ON t(a);\
         CREATE TRIGGER tr BEFORE DELETE ON t WHEN OLD.id = 1 BEGIN \
             DELETE FROM t WHERE id = 2;\
         END;\
         INSERT INTO t VALUES(1, 10), (2, 20), (3, 30);\
         DELETE FROM t WHERE id IN (1, 2);\
         SELECT id, a FROM t ORDER BY id;",
    );
}

#[test]
fn new_carries_the_declared_collation() {
    assert_script(
        "new_collation",
        "CREATE TABLE t(a TEXT COLLATE NOCASE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t WHEN NEW.a = 'ABC' BEGIN \
             INSERT INTO log VALUES(NEW.a);\
         END;\
         INSERT INTO t VALUES('abc'), ('xyz');\
         SELECT * FROM log;",
    );
}

#[test]
fn explicit_collate_beats_the_declared_collation() {
    assert_script(
        "new_collation_explicit",
        "CREATE TABLE t(a TEXT COLLATE NOCASE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr AFTER INSERT ON t WHEN NEW.a = 'ABC' COLLATE BINARY BEGIN \
             INSERT INTO log VALUES(NEW.a);\
         END;\
         INSERT INTO t VALUES('abc'), ('ABC');\
         SELECT * FROM log;",
    );
}

#[test]
fn from_alias_shadows_the_pseudo_tables() {
    assert_script(
        "alias_shadow",
        "CREATE TABLE t(a);\
         CREATE TABLE u(b);\
         CREATE TABLE log(x);\
         INSERT INTO u VALUES('u');\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO log SELECT new.b FROM u AS new;\
             INSERT INTO log VALUES(NEW.a);\
         END;\
         INSERT INTO t VALUES('t');\
         SELECT * FROM log;",
    );
}

#[test]
fn raise_ignore_in_a_when_clause() {
    assert_script(
        "when_raise_ignore",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr BEFORE INSERT ON t WHEN NEW.a = 1 BEGIN \
             SELECT RAISE(IGNORE);\
         END;\
         INSERT INTO t VALUES(1), (2);\
         SELECT * FROM t ORDER BY a;",
    );
}

#[test]
fn schema_qualified_trigger_and_table_names() {
    assert_script(
        "schema_qualified",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER main.tr AFTER INSERT ON main.t BEGIN \
             INSERT INTO log VALUES(NEW.a);\
         END;\
         INSERT INTO t VALUES(5);\
         SELECT * FROM log;",
    );
}

#[test]
fn after_update_sees_columns_reloaded_after_before_triggers() {
    assert_script(
        "after_reload",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bu BEFORE UPDATE ON t WHEN OLD.id = 1 BEGIN \
             UPDATE t SET b = 'b2' WHERE id = 1;\
         END;\
         CREATE TRIGGER au AFTER UPDATE ON t BEGIN \
             INSERT INTO log VALUES(OLD.b || '>' || NEW.b);\
         END;\
         INSERT INTO t VALUES(1, 'a', 'b1');\
         UPDATE t SET a = 'a2';\
         SELECT id, a, b FROM t;\
         SELECT * FROM log;",
    );
}

#[test]
fn fail_inside_a_transaction_keeps_changes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("tx_fail");
    let setup = "CREATE TABLE t(a);\
                CREATE TABLE log(x);\
                CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                    INSERT INTO log VALUES('row ' || NEW.a);\
                    SELECT RAISE(FAIL, 'boom');\
                END;";

    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES(1)").unwrap_err();
    assert_eq!(err.to_string(), "boom");
    let during = render(
        &executor::execute_all(&mut pager, "SELECT 't', a FROM t; SELECT 'log', x FROM log")
            .unwrap(),
    );
    executor::execute(&mut pager, "COMMIT").unwrap();
    drop(pager);

    let reference = sqlite3_stdin(
        &dir.join("ref.db"),
        &format!(
            "{setup}\nBEGIN;\nINSERT INTO t VALUES(1);\nSELECT 't', a FROM t; SELECT 'log', x FROM log;\nCOMMIT;"
        ),
    );
    assert_eq!(during.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn update_evaluates_where_once_before_triggers() {
    // WHERE picks the rowid list up front. A trigger making a later row stop
    // matching must not skip it, and one making it match must not add it.
    assert_script(
        "update_where_once",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
         CREATE TRIGGER tr AFTER UPDATE ON t WHEN NEW.id = 1 BEGIN \
             UPDATE t SET b = 5 WHERE id = 2;\
             UPDATE t SET b = 0 WHERE id = 3;\
         END;\
         INSERT INTO t VALUES(1, 1, 0), (2, 2, 0), (3, 3, 9);\
         UPDATE t SET a = a + 10 WHERE b = 0;\
         SELECT id, a, b FROM t ORDER BY id;",
    );
}

#[test]
fn delete_evaluates_where_once_before_triggers() {
    // Same as the UPDATE case: the doomed rowid list is fixed before any
    // trigger runs.
    assert_script(
        "delete_where_once",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, b);\
         CREATE TRIGGER tr AFTER DELETE ON t WHEN OLD.id = 1 BEGIN \
             UPDATE t SET b = 0 WHERE id = 3;\
             UPDATE t SET b = 9 WHERE id = 2;\
         END;\
         INSERT INTO t VALUES(1, 0), (2, 0), (3, 9);\
         DELETE FROM t WHERE b = 0;\
         SELECT id, b FROM t ORDER BY id;",
    );
}

#[test]
fn delete_after_and_returning_use_the_pre_before_image() {
    // OLD is loaded before the BEFORE trigger and never reloaded, even when
    // that trigger rewrites the row that is about to be deleted.
    assert_script(
        "delete_old_before",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);\
         CREATE TABLE log(x);\
         CREATE TRIGGER bd BEFORE DELETE ON t WHEN OLD.id = 1 BEGIN \
             UPDATE t SET a = 99 WHERE id = 1;\
         END;\
         CREATE TRIGGER ad AFTER DELETE ON t BEGIN INSERT INTO log VALUES(OLD.a); END;\
         INSERT INTO t VALUES(1, 'x', 'y'), (2, 'p', 'q');\
         DELETE FROM t WHERE id = 1 RETURNING a;\
         SELECT * FROM log;",
    );
}

#[test]
fn without_rowid_update_processes_live_rows() {
    // A trigger on the first row changes a later one; the outer UPDATE must
    // see the live value instead of rebuilding from its snapshot.
    assert_script(
        "without_rowid_update_live",
        "CREATE TABLE t(id TEXT PRIMARY KEY, a) WITHOUT ROWID;\
         CREATE TRIGGER tr AFTER UPDATE ON t WHEN NEW.id = 'a' BEGIN \
             UPDATE t SET a = 99 WHERE id = 'b';\
         END;\
         INSERT INTO t VALUES('a', 1), ('b', 2);\
         UPDATE t SET a = a + 1;\
         SELECT id, a FROM t ORDER BY id;",
    );
}

#[test]
fn without_rowid_delete_processes_live_rows() {
    // The AFTER DELETE trigger inserts a row of its own; it must survive
    // instead of being discarded by a rebuild from the snapshot.
    assert_script(
        "without_rowid_delete_live",
        "CREATE TABLE t(id TEXT PRIMARY KEY, a) WITHOUT ROWID;\
         CREATE TRIGGER tr AFTER DELETE ON t WHEN OLD.id = 'a' BEGIN \
             INSERT INTO t VALUES('c', 3);\
         END;\
         INSERT INTO t VALUES('a', 1), ('b', 2);\
         DELETE FROM t WHERE id = 'a';\
         SELECT id, a FROM t ORDER BY id;",
    );
}

#[test]
fn without_rowid_update_does_not_resurrect_a_deleted_row() {
    assert_script(
        "without_rowid_update_resurrect",
        "CREATE TABLE t(id TEXT PRIMARY KEY, a) WITHOUT ROWID;\
         CREATE TRIGGER tr AFTER UPDATE ON t WHEN NEW.id = 'a' BEGIN \
             DELETE FROM t WHERE id = 'b';\
         END;\
         INSERT INTO t VALUES('a', 1), ('b', 2);\
         UPDATE t SET a = a + 1;\
         SELECT id, a FROM t ORDER BY id;",
    );
}

#[test]
fn new_carries_collation_through_parentheses_plus_and_cast() {
    assert_script(
        "new_collation_wrappers",
        "CREATE TABLE t(a TEXT COLLATE NOCASE);\
         CREATE TABLE log(x);\
         CREATE TRIGGER t1 AFTER INSERT ON t WHEN (NEW.a) = 'ABC' BEGIN INSERT INTO log VALUES('paren'); END;\
         CREATE TRIGGER t2 AFTER INSERT ON t WHEN +NEW.a = 'ABC' BEGIN INSERT INTO log VALUES('plus'); END;\
         CREATE TRIGGER t3 AFTER INSERT ON t WHEN CAST(NEW.a AS TEXT) = 'ABC' BEGIN INSERT INTO log VALUES('cast'); END;\
         INSERT INTO t VALUES('abc');\
         SELECT * FROM log;",
    );
}

#[test]
fn new_rowid_and_integer_primary_key_keep_integer_affinity() {
    assert_script(
        "new_rowid_affinity",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER tr1 AFTER INSERT ON t WHEN NEW.rowid = '1' BEGIN INSERT INTO log VALUES('rowid'); END;\
         CREATE TRIGGER tr2 AFTER INSERT ON t WHEN NEW.id = '1' BEGIN INSERT INTO log VALUES('id'); END;\
         INSERT INTO t VALUES(1, 'x');\
         SELECT * FROM log;",
    );
}

#[test]
fn replace_delete_trigger_ignore_aborts_the_insert() {
    // With recursive triggers on, the REPLACE conflict resolution runs the
    // DELETE triggers. RAISE(IGNORE) there must abort with the original
    // UNIQUE error instead of deleting the conflicting row.
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("replace_ignore");
    let setup = "PRAGMA recursive_triggers = on;\
                CREATE TABLE t(a UNIQUE);\
                CREATE TRIGGER bd BEFORE DELETE ON t BEGIN SELECT RAISE(IGNORE); END;\
                INSERT INTO t VALUES(1);";

    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute_all(&mut pager, setup).unwrap();
    let err = executor::execute_all(&mut pager, "INSERT OR REPLACE INTO t VALUES(1);").unwrap_err();
    assert!(
        err.to_string().contains("UNIQUE constraint failed: t.a"),
        "unexpected error: {err}"
    );
    let actual = render(&executor::execute_all(&mut pager, "SELECT * FROM t").unwrap());
    drop(pager);

    let reference = sqlite3_stdin(
        &dir.join("ref.db"),
        &format!("{setup}\nINSERT OR REPLACE INTO t VALUES(1);\nSELECT * FROM t;"),
    );
    assert_eq!(actual.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}
