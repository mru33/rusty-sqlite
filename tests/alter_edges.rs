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

#[test]
fn rename_table_keeps_trigger_name_and_rewrites_body() {
    assert_script(
        "rename_table_trigger_name",
        "CREATE TABLE t(a);\
         CREATE TABLE log(x);\
         CREATE TRIGGER t AFTER INSERT ON t BEGIN INSERT INTO log VALUES(new.a); END;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         INSERT INTO u VALUES(7);\
         SELECT * FROM log;",
    );
}

#[test]
fn rename_column_keeps_trigger_name_and_rewrites_body() {
    assert_script(
        "rename_column_trigger_name",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER a AFTER INSERT ON t BEGIN INSERT INTO t VALUES(new.a + 1, 2); END;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         INSERT INTO t VALUES(5, 6);\
         SELECT * FROM t ORDER BY 1;",
    );
}

#[test]
fn rename_table_rewrites_self_reference() {
    assert_script(
        "rename_table_self_reference",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, parent REFERENCES t(id));\
         INSERT INTO t VALUES(1, NULL), (2, 1);\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM u ORDER BY id;",
    );
}

#[test]
fn rename_table_skips_new_old_and_insert_column_lists() {
    assert_script(
        "rename_table_trigger_columns",
        "CREATE TABLE t(t, a);\
         CREATE TABLE other(t);\
         CREATE TABLE hold(t);\
         CREATE TRIGGER tr AFTER INSERT ON other BEGIN \
             INSERT INTO t(t) VALUES(new.t); \
             INSERT INTO hold(t) VALUES(new.t); \
         END;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         INSERT INTO other VALUES(4);\
         SELECT * FROM u;\
         SELECT * FROM hold;",
    );
}

#[test]
fn rename_table_keeps_view_alias_qualifier() {
    assert_script(
        "rename_table_view_alias",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES(1);\
         CREATE VIEW v AS SELECT t.a FROM t AS t;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT * FROM v;",
    );
}

#[test]
fn rename_column_keeps_type_names_and_defaults() {
    assert_script(
        "rename_column_type_default",
        "CREATE TABLE t(a, b a, c DEFAULT a, d CHECK(d > a), e AS (a + 1));\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT sql FROM sqlite_schema WHERE name = 't';",
    );
}

#[test]
fn rename_column_rewrites_table_constraints() {
    assert_script(
        "rename_column_table_constraints",
        "CREATE TABLE t(a, b, UNIQUE(a), PRIMARY KEY(a, b), CHECK(a > 0));\
         INSERT INTO t VALUES(1, 2);\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         SELECT * FROM t;",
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
fn rename_table_sequence_is_case_insensitive() {
    assert_script(
        "rename_table_sequence_case",
        "CREATE TABLE T(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\
         INSERT INTO T(x) VALUES(1), (2);\
         DELETE FROM T;\
         ALTER TABLE t RENAME TO u;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;\
         INSERT INTO u(x) VALUES(9);\
         SELECT * FROM u ORDER BY id;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;",
    );
}

#[test]
fn rename_table_sequence_with_existing_row_for_new_name() {
    assert_script(
        "rename_table_sequence_duplicate",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\
         INSERT INTO t(x) VALUES(1), (2);\
         INSERT INTO sqlite_sequence VALUES('u', 50);\
         ALTER TABLE t RENAME TO u;\
         SELECT name, seq FROM sqlite_sequence ORDER BY seq;\
         INSERT INTO u(x) VALUES(3);\
         SELECT * FROM u ORDER BY id;\
         SELECT name, seq FROM sqlite_sequence ORDER BY seq;",
    );
}

#[test]
fn rename_table_sequence_in_savepoint_rolls_back() {
    assert_script(
        "rename_table_sequence_savepoint",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\
         INSERT INTO t(x) VALUES(1), (2);\
         BEGIN;\
         ALTER TABLE t RENAME TO u;\
         SAVEPOINT s;\
         ALTER TABLE u RENAME TO v;\
         ROLLBACK TO s;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;\
         SELECT * FROM u ORDER BY id;\
         ROLLBACK;\
         SELECT name, seq FROM sqlite_sequence ORDER BY name;\
         SELECT * FROM t ORDER BY id;",
    );
}

#[test]
fn rename_column_keeps_index_name() {
    assert_script(
        "rename_column_index_name",
        "CREATE TABLE t(i, b);\
         CREATE INDEX i ON t(i);\
         ALTER TABLE t RENAME COLUMN i TO z;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn rename_table_skips_update_of_column_list() {
    assert_script(
        "rename_table_update_of",
        "CREATE TABLE t(t, a);\
         CREATE TRIGGER tr AFTER UPDATE OF t ON t BEGIN SELECT 1; END;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn drop_column_guarded_by_object_named_like_column() {
    assert_both_fail(
        "drop_column_object_name",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT new.a; END;",
        "ALTER TABLE t DROP COLUMN a;",
    );
}

#[test]
fn add_column_goes_before_named_table_constraint() {
    assert_script(
        "add_column_named_constraint",
        "CREATE TABLE t(a, CONSTRAINT c CHECK(a > 0));\
         INSERT INTO t VALUES(1);\
         ALTER TABLE t ADD COLUMN b DEFAULT 2;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         SELECT * FROM t;",
    );
}

#[test]
fn drop_middle_column_keeps_table_constraint() {
    assert_script(
        "drop_middle_column_constraint",
        "CREATE TABLE t(a, b, c, UNIQUE(a, c));\
         INSERT INTO t VALUES(1, 2, 3);\
         ALTER TABLE t DROP COLUMN b;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         SELECT * FROM t;\
         INSERT INTO t VALUES(4, 5), (4, 6);",
    );
}

#[test]
fn rename_table_does_not_conflict_with_trigger_name() {
    assert_script(
        "rename_table_trigger_name_conflict",
        "CREATE TABLE t(a);\
         CREATE TRIGGER u AFTER INSERT ON t BEGIN SELECT 1; END;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         INSERT INTO u VALUES(5);",
    );
}

#[test]
fn rename_column_resolves_trigger_column_list_and_new_columns() {
    assert_script(
        "rename_column_trigger_resolution",
        "CREATE TABLE t(a, b);\
         CREATE TABLE other(a);\
         CREATE TRIGGER tr AFTER INSERT ON other BEGIN \
             INSERT INTO t(a) VALUES(new.a); \
             SELECT new.a; \
         END;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn rename_column_rewrites_new_column_on_own_trigger() {
    assert_script(
        "rename_column_new_own_trigger",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT new.a; END;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn rename_column_keeps_unrelated_view_column() {
    assert_script(
        "rename_column_unrelated_view",
        "CREATE TABLE t(a, b);\
         CREATE TABLE other(a);\
         CREATE VIEW v AS SELECT a FROM other;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn rename_column_rewrites_references_column_lists() {
    assert_script(
        "rename_column_references",
        "CREATE TABLE parent(id);\
         CREATE TABLE other(id);\
         CREATE TABLE child(x REFERENCES parent(id), y REFERENCES other(id));\
         ALTER TABLE parent RENAME COLUMN id TO ident;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn rename_table_rejects_invalid_trigger_column() {
    assert_both_fail(
        "rename_table_trigger_bad_column",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT t.a; END;",
        "ALTER TABLE t RENAME TO u;",
    );
}

#[test]
fn rename_column_rejects_invalid_trigger_column() {
    assert_both_fail(
        "rename_column_trigger_bad_column",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT t.a; END;",
        "ALTER TABLE t RENAME COLUMN a TO z;",
    );
}

#[test]
fn rename_table_rewrites_valid_trigger_subquery_qualifier() {
    assert_script(
        "rename_table_trigger_subquery",
        "CREATE TABLE t(a, b);\
         CREATE TABLE other(x);\
         CREATE TRIGGER tr AFTER INSERT ON other BEGIN \
             SELECT (SELECT a FROM t WHERE t.a = 1); \
         END;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

// ---------------------------------------------------------------------------
// RENAME / ADD / DROP tails.
// ---------------------------------------------------------------------------

#[test]
fn rename_rowid_alias_column_rewrites_dependents() {
    assert_script(
        "rename_rowid_alias",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b);\
         CREATE INDEX i ON t(a);\
         CREATE VIEW v AS SELECT a FROM t;\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = a + 1; END;\
         INSERT INTO t VALUES(1, 2);\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\
         SELECT rowid, z, b FROM t;",
    );
}

#[test]
fn rename_column_to_rowid_alias_is_rejected() {
    for shadow in ["rowid", "_rowid_", "oid"] {
        assert_both_fail(
            &format!("rename_to_{shadow}"),
            "CREATE TABLE t(a, b);",
            &format!("ALTER TABLE t RENAME COLUMN b TO {shadow};"),
        );
    }
}

#[test]
fn rename_column_duplicate_reports_table_context() {
    assert_both_fail(
        "rename_duplicate",
        "CREATE TABLE t(a, b);",
        "ALTER TABLE t RENAME COLUMN b TO a;",
    );
}

#[test]
fn rename_column_rewrites_direct_table_alias() {
    assert_script(
        "rename_column_alias",
        "CREATE TABLE t(a, b);\
         CREATE TABLE u(a);\
         CREATE VIEW v AS SELECT x.a, u.a FROM t x, u;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT sql FROM sqlite_schema WHERE name = 'v';",
    );
}

#[test]
fn add_column_rejects_rowid_shadow_names() {
    for shadow in ["rowid", "_rowid_", "oid"] {
        assert_both_fail(
            &format!("add_{shadow}"),
            "CREATE TABLE t(a);",
            &format!("ALTER TABLE t ADD COLUMN {shadow};"),
        );
    }
    // WITHOUT ROWID tables have no rowid alias to shadow.
    assert_script(
        "add_rowid_without_rowid",
        "CREATE TABLE t(a PRIMARY KEY) WITHOUT ROWID;\
         ALTER TABLE t ADD COLUMN rowid;\
         SELECT sql FROM sqlite_schema WHERE name = 't';",
    );
}

#[test]
fn add_column_references_with_nonnull_default_is_rejected() {
    assert_both_fail(
        "add_references_default",
        "CREATE TABLE p(id PRIMARY KEY); CREATE TABLE t(a); INSERT INTO t VALUES(1);",
        "PRAGMA foreign_keys=ON; ALTER TABLE t ADD COLUMN b REFERENCES p(id) DEFAULT 5;",
    );
}

#[test]
fn add_column_parenthesized_expression_default_is_rejected() {
    assert_both_fail(
        "add_paren_expression_default",
        "CREATE TABLE t(a); INSERT INTO t VALUES(1);",
        "ALTER TABLE t ADD COLUMN b DEFAULT (1 + 2);",
    );
}

#[test]
fn add_column_parenthesized_literal_default_is_accepted() {
    assert_script(
        "add_paren_literal_default",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES(1);\
         ALTER TABLE t ADD COLUMN b DEFAULT (5);\
         ALTER TABLE t ADD COLUMN c DEFAULT ((-5));\
         SELECT a, b, c FROM t;",
    );
}

#[test]
fn drop_column_ignores_unrelated_view_and_trigger() {
    assert_script(
        "drop_unrelated_objects",
        "CREATE TABLE t(a, b);\
         CREATE TABLE u(a);\
         CREATE VIEW v AS SELECT a FROM u;\
         CREATE TRIGGER tr AFTER INSERT ON u BEGIN SELECT a FROM u; END;\
         ALTER TABLE t DROP COLUMN a;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         SELECT sql FROM sqlite_schema WHERE name = 'v';\
         SELECT sql FROM sqlite_schema WHERE name = 'tr';",
    );
}

#[test]
fn drop_column_ignores_trigger_column_lists_and_update_targets() {
    assert_script(
        "drop_trigger_targets",
        "CREATE TABLE t(a, b);\
         CREATE TABLE u(x);\
         CREATE TRIGGER tr AFTER INSERT ON u BEGIN \
             INSERT INTO t(a) VALUES(1); UPDATE t SET a = 2; \
         END;\
         ALTER TABLE t DROP COLUMN a;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         SELECT sql FROM sqlite_schema WHERE name = 'tr';",
    );
}

#[test]
fn drop_column_reports_alias_qualified_reference() {
    assert_both_fail(
        "drop_alias_reference",
        "CREATE TABLE t(a, b); CREATE VIEW v AS SELECT x.a FROM t x;",
        "ALTER TABLE t DROP COLUMN a;",
    );
}

#[test]
fn drop_column_reports_generated_only_table() {
    assert_both_fail(
        "drop_generated_only",
        "CREATE TABLE t(a, b AS (a + 1));",
        "ALTER TABLE t DROP COLUMN a;",
    );
}

#[test]
fn without_rowid_add_column_rewrites_rows() {
    assert_script(
        "without_rowid_add",
        "CREATE TABLE t(a PRIMARY KEY, b TEXT) WITHOUT ROWID;\
         INSERT INTO t VALUES(1, 'x'), (3, 'y');\
         ALTER TABLE t ADD COLUMN c DEFAULT 5;\
         ALTER TABLE t ADD COLUMN d TEXT DEFAULT 'z';\
         SELECT a, b, c, d, typeof(c), typeof(d) FROM t ORDER BY a;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         INSERT INTO t(a, b) VALUES(2, 'q');\
         SELECT * FROM t ORDER BY a;",
    );
}

#[test]
fn without_rowid_add_virtual_generated_column() {
    assert_script(
        "without_rowid_add_generated",
        "CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID;\
         INSERT INTO t VALUES(1, 2);\
         ALTER TABLE t ADD COLUMN c AS (a + b);\
         SELECT a, b, c FROM t;\
         SELECT sql FROM sqlite_schema WHERE name = 't';",
    );
}

#[test]
fn without_rowid_drop_column_rewrites_rows() {
    assert_script(
        "without_rowid_drop",
        "CREATE TABLE t(a PRIMARY KEY, b, c TEXT) WITHOUT ROWID;\
         INSERT INTO t VALUES(3, 4, 'x'), (1, 2, 'y');\
         ALTER TABLE t DROP COLUMN b;\
         SELECT a, c FROM t ORDER BY a;\
         SELECT sql FROM sqlite_schema WHERE name = 't';\
         INSERT INTO t VALUES(2, 'q');\
         SELECT * FROM t ORDER BY a;",
    );
}

#[test]
fn without_rowid_add_and_drop_keep_check_constraints() {
    assert_both_fail(
        "without_rowid_add_check",
        "CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID; INSERT INTO t VALUES(1, 2);",
        "ALTER TABLE t ADD COLUMN c CHECK(c > 5) DEFAULT 1;",
    );
    assert_script(
        "without_rowid_add_check_ok",
        "CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID;\
         INSERT INTO t VALUES(1, 2);\
         ALTER TABLE t ADD COLUMN c CHECK(c > 0) DEFAULT 1;\
         SELECT * FROM t;",
    );
}

#[test]
fn alter_inside_transaction_commit_and_rollback() {
    assert_script(
        "alter_transaction",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES(1);\
         BEGIN;\
         ALTER TABLE t ADD COLUMN b DEFAULT 5;\
         ALTER TABLE t RENAME TO u;\
         COMMIT;\
         SELECT sql FROM sqlite_schema WHERE name = 'u';\
         SELECT * FROM u;\
         BEGIN;\
         ALTER TABLE u RENAME COLUMN a TO z;\
         ALTER TABLE u DROP COLUMN b;\
         ROLLBACK;\
         SELECT sql FROM sqlite_schema WHERE name = 'u';\
         SELECT * FROM u;",
    );
}

#[test]
fn legacy_alter_table_keeps_old_rewrite_scope() {
    assert_script(
        "legacy_alter_table",
        "CREATE TABLE t(a, b);\
         CREATE INDEX i ON t(a);\
         CREATE VIEW v AS SELECT * FROM t;\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET b = 1; END;\
         CREATE TABLE u(x REFERENCES t(a));\
         PRAGMA legacy_alter_table=ON;\
         ALTER TABLE t RENAME TO t2;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn strict_table_add_and_drop_column() {
    assert_script(
        "strict_alter",
        "CREATE TABLE t(a INTEGER, b TEXT) STRICT;\
         INSERT INTO t VALUES(1, 'x');\
         ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'd';\
         SELECT * FROM t;\
         ALTER TABLE t DROP COLUMN b;\
         SELECT * FROM t;\
         SELECT sql FROM sqlite_schema WHERE name = 't';",
    );
}

#[test]
fn add_column_generated_not_null_is_allowed_with_rows() {
    assert_script(
        "add_generated_not_null",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES(1);\
         ALTER TABLE t ADD COLUMN b AS (a) NOT NULL;\
         SELECT * FROM t;\
         SELECT sql FROM sqlite_schema WHERE name = 't';",
    );
}

#[test]
fn add_column_unknown_collation_is_rejected() {
    assert_both_fail(
        "add_unknown_collation",
        "CREATE TABLE t(a);",
        "ALTER TABLE t ADD COLUMN b TEXT COLLATE nosuch;",
    );
}

#[test]
fn add_column_check_must_resolve_its_columns() {
    assert_both_fail(
        "add_check_missing_column",
        "CREATE TABLE t(a);",
        "ALTER TABLE t ADD COLUMN b CHECK (c > 0);",
    );
    assert_both_fail(
        "add_check_missing_qualified_column",
        "CREATE TABLE t(a);",
        "ALTER TABLE t ADD COLUMN b CHECK (u.c > 0);",
    );
}

#[test]
fn add_column_check_can_use_old_and_new_columns() {
    assert_script(
        "add_check_old_new_columns",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES(1);\
         ALTER TABLE t ADD COLUMN b CHECK (a > 0 AND b > 0) DEFAULT 1;\
         SELECT * FROM t;",
    );
}

#[test]
fn add_generated_column_check_uses_computed_values() {
    assert_script(
        "add_generated_check",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES(1);\
         ALTER TABLE t ADD COLUMN c AS (a) CHECK (c IS NOT NULL);\
         SELECT * FROM t;\
         CREATE TABLE w(a PRIMARY KEY, b) WITHOUT ROWID;\
         INSERT INTO w VALUES(1, 2);\
         ALTER TABLE w ADD COLUMN c AS (a) CHECK (c IS NOT NULL);\
         SELECT * FROM w;",
    );
}

#[test]
fn drop_column_keeps_view_with_star_and_column_list() {
    assert_script(
        "drop_view_star_column_list",
        "CREATE TABLE t(a, b);\
         CREATE VIEW v(x) AS SELECT * FROM t;\
         ALTER TABLE t DROP COLUMN a;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn legacy_alter_table_skips_dependent_object_validation() {
    assert_script(
        "legacy_skips_validation",
        "CREATE TABLE t(a);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT t2.nosuch; END;\
         PRAGMA legacy_alter_table=ON;\
         ALTER TABLE t RENAME TO u;\
         SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;",
    );
}

#[test]
fn rename_column_validates_new_and_old_by_trigger_event() {
    assert_both_fail(
        "rename_old_in_insert_trigger",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET b = new.a + old.a; END;",
        "ALTER TABLE t RENAME COLUMN a TO z;",
    );
    assert_both_fail(
        "rename_new_in_delete_trigger",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER tr AFTER DELETE ON t BEGIN SELECT new.a; END;",
        "ALTER TABLE t RENAME COLUMN a TO z;",
    );
    assert_script(
        "rename_old_and_new_in_update_trigger",
        "CREATE TABLE t(a, b);\
         CREATE TRIGGER tr AFTER UPDATE ON t BEGIN SELECT old.a, new.a; END;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT sql FROM sqlite_schema WHERE name = 'tr';",
    );
}

#[test]
fn rename_table_leaves_column_and_alias_names_alone() {
    assert_script(
        "rename_table_column_same_name",
        "CREATE TABLE t(t, a);\
         INSERT INTO t VALUES(5, 6);\
         CREATE VIEW v AS SELECT t, t.t FROM t;\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = t; END;\
         ALTER TABLE t RENAME TO u;\
         SELECT sql FROM sqlite_schema WHERE name = 'v';\
         SELECT sql FROM sqlite_schema WHERE name = 'tr';\
         SELECT * FROM v;",
    );
}

#[test]
fn rename_column_keeps_view_column_list() {
    assert_script(
        "rename_column_view_column_list",
        "CREATE TABLE t(a, b);\
         CREATE VIEW v(a) AS SELECT b FROM t;\
         ALTER TABLE t RENAME COLUMN a TO z;\
         SELECT sql FROM sqlite_schema WHERE name = 'v';",
    );
}

#[test]
fn rename_table_keeps_view_column_list() {
    assert_script(
        "rename_table_view_column_list",
        "CREATE TABLE t(a);\
         CREATE VIEW v(t) AS SELECT a FROM t;\
         ALTER TABLE t RENAME TO u;\
         SELECT sql FROM sqlite_schema WHERE name = 'v';",
    );
}

#[test]
fn add_column_default_must_not_reference_columns() {
    assert_both_fail(
        "add_default_column_ref",
        "CREATE TABLE t(a);",
        "ALTER TABLE t ADD COLUMN b DEFAULT (a + 1);",
    );
}
