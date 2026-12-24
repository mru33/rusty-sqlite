//! DDL error handling: a failed `CREATE`, `DROP` or `ALTER` must report an
//! error, leave `sqlite_schema` unchanged and keep the database intact.
//!
//! The reference SQLite CLI is the oracle when it is available: the same
//! statement must fail there too (except for documented refusals where we are
//! deliberately stricter), and `PRAGMA integrity_check` must still report ok
//! afterwards.
//!

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    error::Error,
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
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

/// Runs SQL in the reference CLI, returning whether it succeeded together with
/// the combined stdout/stderr.
fn sqlite3_try(db: &Path, sql: &str) -> (bool, String) {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

/// A scratch directory that is removed when it goes out of scope.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-ddl-errors-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("test.db")
    }

    fn ref_db(&self) -> PathBuf {
        self.0.join("reference.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Flattens `sqlite_schema` into one line per row so it can be compared before
/// and after a failed DDL statement.
fn schema_signature(pager: &mut Pager) -> Vec<String> {
    let result = executor::execute(
        pager,
        "SELECT type, name, tbl_name, rootpage, sql FROM sqlite_schema ORDER BY name",
    )
    .expect("reading sqlite_schema failed");
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// Asserts the oracle still considers the database intact.
fn assert_integrity(db: &Path) {
    if oracle_available() {
        assert_eq!(
            sqlite3(db, "PRAGMA integrity_check;").trim(),
            "ok",
            "database is corrupted after a failed DDL statement"
        );
    }
}

/// Runs `setup`, then `sql`, which must fail in our engine. Asserts that
/// `sqlite_schema` is unchanged and the database still passes the oracle's
/// integrity check. Returns our error.
fn ours_refusal(dir: &TempDir, setup: &str, sql: &str) -> Error {
    let db = dir.db();
    let err = {
        let mut pager = Pager::open_or_create(&db).expect("failed to open the database");
        if !setup.is_empty() {
            executor::execute_all(&mut pager, setup).expect("setup statement failed");
        }
        let before = schema_signature(&mut pager);
        let err = executor::execute(&mut pager, sql).expect_err("statement unexpectedly succeeded");
        let after = schema_signature(&mut pager);
        assert_eq!(before, after, "sqlite_schema changed after refusing: {sql}");
        err
    };
    assert_integrity(&db);
    err
}

/// Runs `setup` then `sql` in the reference CLI. Returns whether SQLite
/// accepted `sql`, or `None` when the oracle is unavailable.
fn reference_accepts(dir: &TempDir, setup: &str, sql: &str) -> Option<bool> {
    if !oracle_available() {
        return None;
    }
    let ref_db = dir.ref_db();
    if !setup.is_empty() {
        let (ok, output) = sqlite3_try(&ref_db, setup);
        assert!(ok, "reference setup failed: {output}");
    }
    let (ok, _) = sqlite3_try(&ref_db, sql);
    Some(ok)
}

/// A refusal that SQLite also rejects.
fn refusal(dir: &TempDir, setup: &str, sql: &str) -> Error {
    let err = ours_refusal(dir, setup, sql);
    if let Some(accepted) = reference_accepts(dir, setup, sql) {
        assert!(!accepted, "reference SQLite accepted {sql:?}");
    }
    err
}

/// Runs `setup` then `sql`, which both engines accept.
fn accepted(dir: &TempDir, setup: &str, sql: &str) {
    let db = dir.db();
    {
        let mut pager = Pager::open_or_create(&db).expect("failed to open the database");
        if !setup.is_empty() {
            executor::execute_all(&mut pager, setup).expect("setup statement failed");
        }
        executor::execute(&mut pager, sql).expect("statement unexpectedly failed");
    }
    assert_integrity(&db);
    if let Some(accepted) = reference_accepts(dir, setup, sql) {
        assert!(accepted, "reference SQLite rejected {sql:?}");
    }
}

/// Runs `setup` then `sql`, which both engines accept and which must not
/// change `sqlite_schema` (for example `DROP ... IF EXISTS` on a missing
/// object).
fn no_op(dir: &TempDir, setup: &str, sql: &str) {
    let db = dir.db();
    {
        let mut pager = Pager::open_or_create(&db).expect("failed to open the database");
        if !setup.is_empty() {
            executor::execute_all(&mut pager, setup).expect("setup statement failed");
        }
        let before = schema_signature(&mut pager);
        executor::execute(&mut pager, sql).expect("statement unexpectedly failed");
        let after = schema_signature(&mut pager);
        assert_eq!(before, after, "sqlite_schema changed after {sql}");
    }
    assert_integrity(&db);
    if let Some(accepted) = reference_accepts(dir, setup, sql) {
        assert!(accepted, "reference SQLite rejected {sql:?}");
    }
}

// ---------------------------------------------------------------------------
// CREATE TABLE
// ---------------------------------------------------------------------------

// BUG: our engine accepts a duplicate column name and stores the table. The
// reference reports "malformed database schema (t) - duplicate column name: a"
// on the next open, i.e. the file is corrupt.
#[test]
fn create_table_duplicate_column_name() {
    let dir = TempDir::new("create-table-duplicate-column");
    let err = refusal(&dir, "", "CREATE TABLE t(a, a)");
    assert!(
        matches!(err, Error::Constraint(_) | Error::Message(_)),
        "expected a duplicate-column error, got {err:?}"
    );
}

#[test]
fn create_table_duplicate_table() {
    let dir = TempDir::new("create-table-duplicate-table");
    let err = refusal(&dir, "CREATE TABLE t(a)", "CREATE TABLE t(b)");
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

#[test]
fn create_table_reserved_sqlite_name() {
    let dir = TempDir::new("create-table-reserved-name");
    let err = refusal(&dir, "", "CREATE TABLE sqlite_foo(a)");
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

#[test]
fn create_table_unbalanced_parentheses() {
    let dir = TempDir::new("create-table-unbalanced");
    let err = refusal(&dir, "", "CREATE TABLE t(a INTEGER");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
}

#[test]
fn create_table_trailing_garbage() {
    // SQLite says "unknown table option: garbage"; we say "expected a
    // statement, found Ident(\"garbage\")". Both are syntax errors.
    let dir = TempDir::new("create-table-trailing-garbage");
    let err = refusal(&dir, "", "CREATE TABLE t(a) garbage");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
}

// The reference reports `near ")": syntax error`; we do too (wrapped in our
// own syntax-error envelope). Previously we accepted the empty column list and
// stored the table, corrupting the schema.
#[test]
fn create_table_empty_column_list() {
    let dir = TempDir::new("create-table-empty-columns");
    let err = refusal(&dir, "", "CREATE TABLE t()");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
}

#[test]
fn create_table_trailing_comma() {
    let dir = TempDir::new("create-table-trailing-comma");
    let err = refusal(&dir, "", "CREATE TABLE t(a, )");
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
}

#[test]
fn create_table_empty_column_between_commas() {
    for sql in ["CREATE TABLE t(a,,b)", "CREATE TABLE t(,a)"] {
        let dir = TempDir::new("create-table-empty-segment");
        let err = refusal(&dir, "", sql);
        assert!(
            matches!(err, Error::Syntax { .. }),
            "expected Syntax for {sql}, got {err:?}"
        );
    }
}

#[test]
fn create_table_unterminated_is_incomplete_input() {
    let dir = TempDir::new("create-table-unterminated");
    let err = refusal(&dir, "", "CREATE TABLE t(");
    match &err {
        Error::Syntax { message, .. } => assert!(
            message.contains("incomplete input"),
            "unexpected message: {message}"
        ),
        other => panic!("expected Syntax, got {other:?}"),
    }
}

#[test]
fn create_table_strict_column_without_type() {
    let dir = TempDir::new("create-table-strict-no-type");
    let err = refusal(&dir, "", "CREATE TABLE t(a) STRICT");
    match &err {
        Error::Message(message) => assert!(
            message.contains("missing datatype"),
            "unexpected message: {message}"
        ),
        other => panic!("expected Message, got {other:?}"),
    }
}

// BUG: our engine accepts an unknown collation at CREATE TABLE time (SQLite
// rejects it with "no such collation sequence: nosuch"). The schema is not
// corrupted, so this is a divergence rather than corruption.
#[test]
fn create_table_unknown_collation() {
    let dir = TempDir::new("create-table-unknown-collation");
    let err = refusal(&dir, "", "CREATE TABLE t(a TEXT COLLATE nosuch)");
    assert!(
        matches!(err, Error::Collation(_) | Error::Message(_)),
        "expected a collation error, got {err:?}"
    );
}

// BUG: our engine accepts two PRIMARY KEY declarations and stores the table.
// The reference reports "malformed database schema (t) - table \"t\" has more
// than one primary key" on the next open, i.e. the file is corrupt.
#[test]
fn create_table_two_primary_keys() {
    let dir = TempDir::new("create-table-two-primary-keys");
    let err = refusal(&dir, "", "CREATE TABLE t(a PRIMARY KEY, b PRIMARY KEY)");
    assert!(
        matches!(err, Error::Constraint(_) | Error::Message(_)),
        "expected a primary-key error, got {err:?}"
    );
}

#[test]
fn create_table_unique_on_primary_key_is_accepted() {
    // SQLite folds `PRIMARY KEY UNIQUE` into a single automatic index, and so
    // do we, so this is not an error in either engine.
    let dir = TempDir::new("create-table-unique-on-pk");
    accepted(&dir, "", "CREATE TABLE t(a PRIMARY KEY UNIQUE)");
}

// ---------------------------------------------------------------------------
// CREATE INDEX
// ---------------------------------------------------------------------------

#[test]
fn create_index_duplicate_name() {
    let dir = TempDir::new("create-index-duplicate-name");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE INDEX i ON t(a)",
        "CREATE INDEX i ON t(a)",
    );
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

#[test]
fn create_index_name_collides_with_table() {
    // SQLite: "there is already a table named t"; ours: "index t already
    // exists". Both are constraint errors.
    let dir = TempDir::new("create-index-collides-with-table");
    let err = refusal(&dir, "CREATE TABLE t(a)", "CREATE INDEX t ON t(a)");
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

#[test]
fn create_index_unknown_table() {
    // SQLite prefixes the schema: "no such table: main.nosuch".
    let dir = TempDir::new("create-index-unknown-table");
    let err = refusal(&dir, "", "CREATE INDEX i ON nosuch(a)");
    assert!(
        matches!(err, Error::TableNotFound(_)),
        "expected TableNotFound, got {err:?}"
    );
}

#[test]
fn create_index_unknown_column() {
    let dir = TempDir::new("create-index-unknown-column");
    let err = refusal(&dir, "CREATE TABLE t(a)", "CREATE INDEX i ON t(b)");
    assert!(
        matches!(err, Error::NoSuchColumn(_)),
        "expected NoSuchColumn, got {err:?}"
    );
}

#[test]
fn create_index_duplicate_column_is_accepted() {
    // Neither engine treats a repeated column in an index as an error.
    let dir = TempDir::new("create-index-duplicate-column");
    accepted(&dir, "CREATE TABLE t(a)", "CREATE INDEX i ON t(a, a)");
}

#[test]
fn create_unique_index_is_accepted() {
    let dir = TempDir::new("create-unique-index");
    accepted(&dir, "CREATE TABLE t(a)", "CREATE UNIQUE INDEX i ON t(a)");
}

#[test]
fn create_unique_index_on_duplicate_data_fails() {
    let dir = TempDir::new("create-unique-index-duplicate");
    let db = dir.db();
    {
        let mut pager = Pager::open_or_create(&db).expect("failed to open the database");
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a); INSERT INTO t VALUES (1), (1);",
        )
        .expect("setup failed");
        let err = executor::execute(&mut pager, "CREATE UNIQUE INDEX i ON t(a)")
            .expect_err("duplicate data must reject the unique index");
        assert!(
            err.to_string().contains("UNIQUE constraint failed: t.a"),
            "unexpected error: {err}"
        );
        let rows = executor::execute(&mut pager, "SELECT count(*) FROM t").unwrap();
        assert_eq!(rows.rows[0][0].to_cli_string(), "2");
        let indexes = executor::execute(&mut pager, "PRAGMA index_list(t)").unwrap();
        assert!(indexes.rows.is_empty(), "the failed index must not remain");
    }
    assert_integrity(&db);
}

// ---------------------------------------------------------------------------
// CREATE VIEW
// ---------------------------------------------------------------------------

#[test]
fn create_view_duplicate_name() {
    let dir = TempDir::new("create-view-duplicate-name");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM t",
        "CREATE VIEW v AS SELECT 1",
    );
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

#[test]
fn create_view_name_collides_with_table() {
    let dir = TempDir::new("create-view-collides-with-table");
    let err = refusal(&dir, "CREATE TABLE t(a)", "CREATE VIEW t AS SELECT 1");
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// CREATE TRIGGER
// ---------------------------------------------------------------------------

#[test]
fn create_trigger_duplicate_name() {
    let dir = TempDir::new("create-trigger-duplicate-name");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn create_trigger_unknown_table() {
    // SQLite prefixes the schema: "no such table: main.nosuch".
    let dir = TempDir::new("create-trigger-unknown-table");
    let err = refusal(
        &dir,
        "",
        "CREATE TRIGGER tr AFTER INSERT ON nosuch BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::TableNotFound(_)),
        "expected TableNotFound, got {err:?}"
    );
}

#[test]
fn create_trigger_before_on_view() {
    let dir = TempDir::new("create-trigger-before-view");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM t",
        "CREATE TRIGGER tr BEFORE INSERT ON v BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn create_trigger_instead_of_on_table() {
    let dir = TempDir::new("create-trigger-instead-table");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a)",
        "CREATE TRIGGER tr INSTEAD OF INSERT ON t BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn create_trigger_bad_raise() {
    // SQLite: near "NOPE": syntax error; ours: unknown RAISE action: NOPE.
    let dir = TempDir::new("create-trigger-bad-raise");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a)",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT RAISE(NOPE); END",
    );
    assert!(
        matches!(err, Error::Syntax { .. }),
        "expected Syntax, got {err:?}"
    );
}

#[test]
fn create_trigger_returning_is_refused() {
    let dir = TempDir::new("create-trigger-returning");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a)",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES(1) RETURNING *; END",
    );
    assert!(
        matches!(err, Error::Message(ref message) if message == "cannot use RETURNING in a trigger"),
        "expected the RETURNING-in-trigger error, got {err:?}"
    );
}

#[test]
fn create_index_partial_filter_error_precedence() {
    // A malformed filter reports the token error before our unsupported
    // partial-index message, matching SQLite's `near ";": syntax error`.
    let dir = TempDir::new("create-index-partial-empty");
    let err = refusal(&dir, "CREATE TABLE t(a)", "CREATE INDEX i ON t(a) WHERE;");
    match &err {
        Error::Syntax { message, .. } => assert!(
            message.contains("near \";\""),
            "unexpected message: {message}"
        ),
        other => panic!("expected Syntax, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// DROP
// ---------------------------------------------------------------------------

#[test]
fn drop_index_of_autoindex() {
    let dir = TempDir::new("drop-autoindex");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a UNIQUE)",
        "DROP INDEX sqlite_autoindex_t_1",
    );
    assert!(
        matches!(err, Error::Constraint(_)),
        "expected Constraint, got {err:?}"
    );
}

#[test]
fn drop_table_on_view() {
    let dir = TempDir::new("drop-table-on-view");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM t",
        "DROP TABLE v",
    );
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn drop_view_on_table() {
    let dir = TempDir::new("drop-view-on-table");
    let err = refusal(&dir, "CREATE TABLE t(a)", "DROP VIEW t");
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn drop_missing_object_is_an_error() {
    for (kind, sql) in [
        ("table", "DROP TABLE nosuch"),
        ("index", "DROP INDEX nosuch"),
        ("view", "DROP VIEW nosuch"),
        ("trigger", "DROP TRIGGER nosuch"),
    ] {
        let dir = TempDir::new(&format!("drop-missing-{kind}"));
        refusal(&dir, "", sql);
    }
}

#[test]
fn drop_missing_object_with_if_exists_succeeds() {
    for (kind, sql) in [
        ("table", "DROP TABLE IF EXISTS nosuch"),
        ("index", "DROP INDEX IF EXISTS nosuch"),
        ("view", "DROP VIEW IF EXISTS nosuch"),
        ("trigger", "DROP TRIGGER IF EXISTS nosuch"),
    ] {
        let dir = TempDir::new(&format!("drop-if-exists-{kind}"));
        no_op(&dir, "", sql);
    }
}

// ---------------------------------------------------------------------------
// ALTER TABLE
// ---------------------------------------------------------------------------

#[test]
fn alter_unknown_table() {
    let dir = TempDir::new("alter-unknown-table");
    let err = refusal(&dir, "", "ALTER TABLE nosuch RENAME TO other");
    assert!(
        matches!(err, Error::TableNotFound(_)),
        "expected TableNotFound, got {err:?}"
    );
}

#[test]
fn alter_unknown_column() {
    let dir = TempDir::new("alter-unknown-column");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a)",
        "ALTER TABLE t RENAME COLUMN b TO c",
    );
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn alter_rename_to_existing_name() {
    let dir = TempDir::new("alter-rename-existing");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE TABLE u(b)",
        "ALTER TABLE t RENAME TO u",
    );
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

#[test]
fn alter_drop_last_column() {
    let dir = TempDir::new("alter-drop-last-column");
    let err = refusal(&dir, "CREATE TABLE t(a)", "ALTER TABLE t DROP COLUMN a");
    assert!(
        matches!(err, Error::Message(_)),
        "expected Message, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Error precedence and messages matching the reference.
// ---------------------------------------------------------------------------

#[test]
fn create_index_on_view_is_refused() {
    let dir = TempDir::new("create-index-on-view");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t",
        "CREATE INDEX i ON v(a)",
    );
    assert!(
        matches!(err, Error::Message(ref message) if message == "views may not be indexed"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn create_index_name_collides_with_view() {
    let dir = TempDir::new("create-index-collides-view");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t",
        "CREATE INDEX v ON t(a)",
    );
    assert!(
        matches!(err, Error::Constraint(ref message) if message == "there is already a table named v"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn create_view_with_parameter_is_refused() {
    let dir = TempDir::new("create-view-parameter");
    let err = refusal(&dir, "", "CREATE VIEW v AS SELECT ?");
    assert!(
        matches!(err, Error::Message(ref message) if message == "parameters are not allowed in views"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn drop_schema_table_is_refused() {
    for sql in [
        "DROP TABLE sqlite_master",
        "DROP TABLE sqlite_schema",
        "DROP VIEW sqlite_master",
    ] {
        let dir = TempDir::new("drop-schema-table");
        let err = refusal(&dir, "", sql);
        assert!(
            matches!(err, Error::Constraint(ref message) if message == "table sqlite_master may not be dropped"),
            "{sql}: unexpected error: {err:?}"
        );
    }
}

#[test]
fn alter_schema_table_is_refused() {
    for sql in [
        "ALTER TABLE sqlite_master RENAME TO m",
        "ALTER TABLE sqlite_schema ADD COLUMN x",
    ] {
        let dir = TempDir::new("alter-schema-table");
        let err = refusal(&dir, "", sql);
        assert!(
            matches!(err, Error::Message(ref message) if message == "table sqlite_master may not be altered"),
            "{sql}: unexpected error: {err:?}"
        );
    }
}

#[test]
fn drop_missing_qualified_object_reports_schema() {
    for (sql, expected) in [
        ("DROP TABLE main.nosuch", "no such table: main.nosuch"),
        ("DROP INDEX main.nosuch", "no such index: main.nosuch"),
        ("DROP VIEW main.nosuch", "no such view: main.nosuch"),
        ("DROP TRIGGER main.nosuch", "no such trigger: main.nosuch"),
        (
            "ALTER TABLE main.nosuch RENAME TO x",
            "no such table: main.nosuch",
        ),
    ] {
        let dir = TempDir::new("drop-qualified-missing");
        let err = refusal(&dir, "", sql);
        assert!(
            err.to_string().contains(expected),
            "{sql}: expected {expected:?} in {err:?}"
        );
    }
}

#[test]
fn if_not_exists_only_suppresses_the_same_object_kind() {
    // A table name that collides with an index still fails, with or without
    // IF NOT EXISTS; a view name is a no-op for CREATE TABLE.
    let dir = TempDir::new("if-not-exists-kinds");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE INDEX i ON t(a)",
        "CREATE TABLE IF NOT EXISTS i(x)",
    );
    assert!(
        matches!(err, Error::Constraint(ref message) if message == "there is already an index named i"),
        "unexpected error: {err:?}"
    );
    let dir = TempDir::new("if-not-exists-view");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE INDEX i ON t(a)",
        "CREATE VIEW IF NOT EXISTS i AS SELECT 1",
    );
    assert!(
        matches!(err, Error::Constraint(ref message) if message == "there is already an index named i"),
        "unexpected error: {err:?}"
    );
    let dir = TempDir::new("if-not-exists-index-on-view-name");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT 1",
        "CREATE INDEX IF NOT EXISTS v ON t(a)",
    );
    assert!(
        matches!(err, Error::Constraint(ref message) if message == "there is already a table named v"),
        "unexpected error: {err:?}"
    );
    let dir = TempDir::new("if-not-exists-table-on-view");
    no_op(
        &dir,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT 1",
        "CREATE TABLE IF NOT EXISTS v(x)",
    );
    let dir = TempDir::new("if-not-exists-view-on-table");
    no_op(
        &dir,
        "CREATE TABLE t(a)",
        "CREATE VIEW IF NOT EXISTS t AS SELECT 1",
    );
}

#[test]
fn create_index_on_internal_table_is_refused() {
    for (setup, sql, expected) in [
        (
            "",
            "CREATE INDEX i ON sqlite_master(a)",
            "table sqlite_master may not be indexed",
        ),
        (
            "",
            "CREATE INDEX i ON sqlite_schema(a)",
            "table sqlite_master may not be indexed",
        ),
        (
            "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE INDEX i ON sqlite_sequence(a)",
            "table sqlite_sequence may not be indexed",
        ),
    ] {
        let dir = TempDir::new("create-index-internal");
        let err = refusal(&dir, setup, sql);
        assert!(
            err.to_string().contains(expected),
            "{sql}: expected {expected:?} in {err:?}"
        );
    }
}

#[test]
fn create_trigger_on_internal_table_is_refused() {
    for sql in [
        "CREATE TRIGGER tr AFTER INSERT ON sqlite_master BEGIN SELECT 1; END",
        "CREATE TRIGGER tr AFTER INSERT ON sqlite_schema BEGIN SELECT 1; END",
    ] {
        let dir = TempDir::new("create-trigger-internal");
        let err = refusal(&dir, "", sql);
        assert!(
            matches!(err, Error::Message(ref message) if message == "cannot create trigger on system table"),
            "{sql}: unexpected error: {err:?}"
        );
    }
}

#[test]
fn trigger_name_and_table_errors_follow_the_reference_order() {
    let dir = TempDir::new("trigger-error-order");
    // A missing table is reported before the reserved trigger name...
    let err = refusal(
        &dir,
        "",
        "CREATE TRIGGER sqlite_tr AFTER INSERT ON nosuch BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::TableNotFound(ref name) if name == "main.nosuch"),
        "unexpected error: {err:?}"
    );
    // ...but an existing system table reports the reserved name first.
    let err = refusal(
        &dir,
        "",
        "CREATE TRIGGER sqlite_tr AFTER INSERT ON sqlite_master BEGIN SELECT 1; END",
    );
    assert!(
        matches!(err, Error::Constraint(ref message) if message == "object name reserved for internal use: sqlite_tr"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn create_index_reserved_name_is_refused() {
    for sql in [
        "CREATE INDEX sqlite_foo ON t(a)",
        "CREATE INDEX sqlite_autoindex_t_1 ON t(a)",
    ] {
        let dir = TempDir::new("create-index-reserved");
        let err = refusal(&dir, "CREATE TABLE t(a)", sql);
        assert!(
            matches!(err, Error::Constraint(ref message) if message.starts_with("object name reserved for internal use:")),
            "{sql}: unexpected error: {err:?}"
        );
    }
}

#[test]
fn drop_view_of_sequence_table_reports_internal_guard() {
    let dir = TempDir::new("drop-view-sequence");
    let err = refusal(
        &dir,
        "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT)",
        "DROP VIEW sqlite_sequence",
    );
    assert!(
        matches!(err, Error::Constraint(ref message) if message == "table sqlite_sequence may not be dropped"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn create_table_default_must_not_reference_columns() {
    let dir = TempDir::new("create-default-column-ref");
    let err = refusal(&dir, "", "CREATE TABLE t(a, b DEFAULT (a + 1))");
    assert!(
        matches!(err, Error::Message(ref message) if message == "default value of column [b] is not constant"),
        "unexpected error: {err:?}"
    );
}
