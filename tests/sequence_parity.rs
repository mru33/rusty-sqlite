//! AUTOINCREMENT / `sqlite_sequence` parity with the reference SQLite CLI.
//!
//! These cases pin the allocator semantics that `tests/autoincrement.rs` and
//! `tests/autoincrement_edges.rs` do not: one counter shared by every trigger
//! program of a statement, the "never lower" write-back rule, sequence rows
//! created at statement end, and `sqlite_sequence` metadata.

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
        "rusty-sqlite-sequence-parity-{}-{name}",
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

// ---------------------------------------------------------------------------
// CREATE INDEX on sqlite_sequence
// ---------------------------------------------------------------------------

/// `sqlite_sequence` is a real table, but it may never be indexed.
#[test]
fn index_forms_on_sequence_are_rejected() {
    assert_case_expecting(
        "index_forms",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "CREATE INDEX i ON sqlite_sequence(name)",
            "CREATE INDEX IF NOT EXISTS j ON sqlite_sequence(seq)",
            "CREATE INDEX k ON sqlite_sequence(seq DESC)",
        ],
        Some("table sqlite_sequence may not be indexed"),
    );
}

/// The "may not be indexed" check wins over the UNIQUE-index limitation, as in
/// SQLite.
#[test]
fn unique_index_on_sequence_reports_table_error() {
    assert_case_expecting(
        "index_unique",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "CREATE UNIQUE INDEX i ON sqlite_sequence(name)",
        ],
        Some("table sqlite_sequence may not be indexed"),
    );
}

/// Before any AUTOINCREMENT table exists, the table is simply missing.
#[test]
fn index_on_missing_sequence_reports_no_such_table() {
    assert_case_expecting(
        "index_missing",
        &["CREATE INDEX i ON sqlite_sequence(name)"],
        Some("no such table: main.sqlite_sequence"),
    );
}

// ---------------------------------------------------------------------------
// One counter per statement, shared with triggers
// ---------------------------------------------------------------------------

/// The UPSERT update trigger inserts into the same table. SQLite's counter is
/// shared, so the trigger's row takes the rowid the failed insert burned.
#[test]
fn upsert_trigger_insert_shares_counter() {
    assert_case(
        "upsert_shared",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES('a')",
            "CREATE TRIGGER tu AFTER UPDATE ON t BEGIN INSERT INTO t(u) VALUES('b'); END",
            "INSERT INTO t(u) VALUES('a') ON CONFLICT(u) DO UPDATE SET u=u",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// A later row of the same multi-row INSERT keeps using the shared counter
/// after the trigger inserted rows.
#[test]
fn upsert_multi_row_keeps_shared_counter() {
    assert_case(
        "upsert_multi",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES('a')",
            "CREATE TRIGGER tu AFTER UPDATE ON t BEGIN INSERT INTO t(u) VALUES('b'); END",
            "INSERT INTO t(u) VALUES('a'),('c') ON CONFLICT(u) DO UPDATE SET u=u",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// `INSERT OR REPLACE` fires the DELETE trigger, whose insert shares the
/// counter. The sequence row is written once, at the end.
#[test]
fn replace_delete_trigger_shares_counter() {
    // One connection: `recursive_triggers` is connection-local, and the
    // REPLACE delete triggers only fire when it is on.
    assert_script(
        "replace_trigger",
        &[
            "PRAGMA recursive_triggers=ON",
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES('a')",
            "CREATE TRIGGER td AFTER DELETE ON t BEGIN INSERT INTO t(u) VALUES('d'); END",
            "INSERT OR REPLACE INTO t(u) VALUES('a')",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// `RAISE(IGNORE)` keeps the rows the trigger already inserted and their
/// counter contributions.
#[test]
fn ignore_raise_keeps_nested_inserts() {
    assert_case(
        "ignore_raise",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES('a')",
            "CREATE TRIGGER ti AFTER INSERT ON t WHEN NEW.u='x' BEGIN INSERT INTO t(u) VALUES('y'); SELECT RAISE(IGNORE); END",
            "INSERT INTO t(u) VALUES('x')",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// INSERTs from UPDATE and DELETE triggers use the same shared counter and
/// are written back once at the end of the outer statement.
#[test]
fn update_and_delete_triggers_share_counter() {
    assert_case(
        "update_delete_triggers",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v)",
            "CREATE TABLE z(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t(v) VALUES('a')",
            "CREATE TRIGGER tu AFTER UPDATE ON t BEGIN INSERT INTO z(id) VALUES(NULL); END",
            "CREATE TRIGGER td AFTER DELETE ON t BEGIN INSERT INTO z(id) VALUES(NULL); END",
            "UPDATE t SET v='b'",
            "DELETE FROM t",
            "SELECT rowid, name, seq FROM sqlite_sequence ORDER BY rowid",
        ],
    );
}

/// A counter first used by a trigger starts from the statement-start value,
/// not from what the trigger had already changed.
#[test]
fn trigger_only_table_uses_statement_start_snapshot() {
    assert_case(
        "snapshot_raise",
        &[
            "CREATE TABLE z(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO z DEFAULT VALUES",
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE sqlite_sequence SET seq=50 WHERE name='z'; INSERT INTO z(id) VALUES(NULL); END",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM z ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence ORDER BY rowid",
        ],
    );
}

/// The sequence rowid is also taken from the statement-start snapshot, even
/// when the trigger deleted and recreated rows before the first counter use.
#[test]
fn trigger_reinsert_uses_statement_start_rowid() {
    assert_case(
        "snapshot_rowid",
        &[
            "CREATE TABLE z(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO z DEFAULT VALUES",
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM sqlite_sequence WHERE name='z'; INSERT INTO sqlite_sequence(name,seq) VALUES('q',9); INSERT INTO z(id) VALUES(NULL); END",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM z ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence ORDER BY rowid",
        ],
    );
}

// ---------------------------------------------------------------------------
// "Never lower" write-back rule
// ---------------------------------------------------------------------------

/// The BEFORE trigger lowers the sequence and ignores the row. No rowid was
/// allocated, so the counter did not grow past the stored value and SQLite
/// leaves the lowered value alone.
#[test]
fn before_trigger_lowering_survives_ignored_insert() {
    assert_case(
        "lower_ignored",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "CREATE TRIGGER tr BEFORE INSERT ON t BEGIN UPDATE sqlite_sequence SET seq=0 WHERE name='t'; SELECT RAISE(IGNORE); END",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// An explicit rowid below the stored counter does not lower it either.
#[test]
fn explicit_rowid_does_not_lower_sequence() {
    assert_case(
        "explicit_lower",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t(id) VALUES(10)",
            "UPDATE sqlite_sequence SET seq=5",
            "INSERT INTO t(id) VALUES(3)",
            "SELECT rowid, name, seq FROM sqlite_sequence",
            "SELECT id FROM t ORDER BY id",
        ],
    );
}

/// Stored BLOB values are read as an integer prefix too, like TEXT.
#[test]
fn blob_sequence_forms() {
    for (name, blob) in [("digits", "x'3130'"), ("bad_prefix", "x'ff31'")] {
        assert_case(
            &format!("blob_{name}"),
            &[
                "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
                "INSERT INTO t DEFAULT VALUES",
                &format!("UPDATE sqlite_sequence SET seq={blob}"),
                "INSERT INTO t DEFAULT VALUES",
                "SELECT rowid, name, seq, typeof(seq) FROM sqlite_sequence",
                "SELECT id FROM t ORDER BY id",
            ],
        );
    }
}

/// A stored NULL is integerized to 0, so a statement that allocates nothing
/// leaves it NULL; a missing row is different and is created with 0.
#[test]
fn null_stored_value_with_no_rows_keeps_null() {
    assert_case(
        "null_row",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE sqlite_sequence SET seq=NULL",
            "INSERT INTO t(id) SELECT 1 WHERE 0",
            "SELECT rowid, name, seq FROM sqlite_sequence",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// A statement that inserts no rows still creates a missing sequence row with
/// counter 0.
#[test]
fn zero_row_insert_creates_zero_row() {
    assert_case(
        "zero_row",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t(id) SELECT 1 WHERE 0",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

// ---------------------------------------------------------------------------
// Where a missing sequence row is created
// ---------------------------------------------------------------------------

/// The sequence row is missing when the statement starts: SQLite allocates its
/// rowid at the end, after the trigger inserted another row.
#[test]
fn missing_row_is_created_at_statement_end() {
    assert_case(
        "missing_row_end",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TRIGGER tr BEFORE INSERT ON t BEGIN INSERT INTO sqlite_sequence(name,seq) VALUES('q',7); END",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// Two tables get their first sequence rows in one statement. SQLite walks its
/// counter list newest first, so the table first touched by the trigger gets
/// rowid 1 and the outer table rowid 2.
#[test]
fn two_missing_rows_are_written_newest_first() {
    assert_case(
        "two_missing",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TABLE z(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO z(id) VALUES(NULL); END",
            "INSERT INTO t(id) VALUES(NULL)",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// Nested programs do not write `sqlite_sequence` eagerly: a later trigger
/// statement still sees the previous contents.
#[test]
fn nested_sequence_writes_are_deferred() {
    assert_case(
        "deferred",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TABLE z(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TABLE log(x)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO z(id) VALUES(NULL); INSERT INTO log SELECT seq FROM sqlite_sequence WHERE name='z'; END",
            "INSERT INTO t(id) VALUES(NULL)",
            "SELECT count(*) FROM log",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// Deleting the sequence row and inserting no rows: the row is recreated with
/// counter 0 at the next rowid.
#[test]
fn delete_sequence_then_zero_row_insert() {
    assert_case(
        "delete_zero",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "DELETE FROM sqlite_sequence WHERE name='t'",
            "INSERT INTO t(id) SELECT 1 WHERE 0",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// A failed statement discards its counters even when a trigger had already
/// inserted rows.
#[test]
fn failed_statement_with_trigger_insert_does_not_advance() {
    assert_case(
        "fail_trigger",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES('a')",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t(u) VALUES('b'); END",
            "INSERT INTO t(u) VALUES('a')",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

/// `OR FAIL` keeps the rows already written but does not write the sequence;
/// the next insert still avoids the kept row's rowid.
#[test]
fn fail_conflict_keeps_rows_but_not_sequence() {
    assert_case(
        "or_fail",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, u UNIQUE)",
            "INSERT INTO t(u) VALUES('a')",
            "INSERT OR FAIL INTO t(u) VALUES('b'),('a')",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
            "INSERT INTO t(u) VALUES('c')",
            "SELECT id, u FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

// ---------------------------------------------------------------------------
// Rowid exhaustion
// ---------------------------------------------------------------------------

/// An explicit `i64::MAX` rowid saturates the counter; the next implicit rowid
/// is "database or disk is full".
#[test]
fn rowid_max_exhausts_the_sequence() {
    assert_case_expecting(
        "rowid_max",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t(id) VALUES(9223372036854775807)",
            "INSERT INTO t(id) VALUES(NULL)",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
        Some("database or disk is full"),
    );
}

/// Explicit rowids are never reused, even after the rows are deleted.
#[test]
fn explicit_rowids_are_never_reused() {
    assert_case(
        "never_reuse",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t(id) VALUES(100)",
            "DELETE FROM t",
            "INSERT INTO t(id) VALUES(50)",
            "INSERT INTO t(id) VALUES(NULL)",
            "SELECT id FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

// ---------------------------------------------------------------------------
// Savepoints and rollback
// ---------------------------------------------------------------------------

/// A savepoint rollback restores the sequence row, including a write made by a
/// trigger's statement.
#[test]
fn savepoint_restores_trigger_raised_sequence() {
    assert_script(
        "savepoint_trigger",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "BEGIN",
            "INSERT INTO t DEFAULT VALUES",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE sqlite_sequence SET seq=100 WHERE name='t'; END",
            "INSERT INTO t DEFAULT VALUES",
            "ROLLBACK",
            "SELECT rowid, name, seq FROM sqlite_sequence",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT id FROM t ORDER BY id",
            "SELECT rowid, name, seq FROM sqlite_sequence",
        ],
    );
}

// ---------------------------------------------------------------------------
// Metadata and row shape
// ---------------------------------------------------------------------------

/// `sqlite_sequence` is an ordinary two-column rowid table with no declared
/// types, created on demand by the first AUTOINCREMENT table.
#[test]
fn sequence_metadata_and_row_shape() {
    assert_case(
        "metadata",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "PRAGMA table_info(sqlite_sequence)",
            "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE name='sqlite_sequence'",
            "SELECT typeof(name), typeof(seq), rowid FROM sqlite_sequence",
            "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TABLE b(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "SELECT count(*) FROM sqlite_sequence",
            "INSERT INTO b DEFAULT VALUES",
            "SELECT name, seq FROM sqlite_sequence ORDER BY name",
        ],
    );
}

/// Rows of `sqlite_sequence` can be deleted and updated by hand, and a wrong
/// column count is a normal insert error.
#[test]
fn sequence_rows_can_be_edited_by_hand() {
    assert_case(
        "hand_edits",
        &[
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT INTO t DEFAULT VALUES",
            "DELETE FROM sqlite_sequence",
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE sqlite_sequence SET seq=40",
            "INSERT INTO t DEFAULT VALUES",
            "SELECT rowid, name, seq FROM sqlite_sequence",
            "SELECT id FROM t ORDER BY id",
            "INSERT INTO sqlite_sequence VALUES('a','b','c')",
        ],
    );
}

/// AUTOINCREMENT needs an INTEGER PRIMARY KEY on a rowid table.
#[test]
fn without_rowid_rejects_autoincrement() {
    assert_case_expecting(
        "without_rowid",
        &["CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT) WITHOUT ROWID"],
        Some("AUTOINCREMENT not allowed on WITHOUT ROWID tables"),
    );
}

// ---------------------------------------------------------------------------
// ATTACH
// ---------------------------------------------------------------------------

/// An attached database keeps its own `sqlite_sequence`, readable and
/// writable through the schema qualifier.
#[test]
fn attached_sequence_is_readable_and_writable() {
    let dir = temp_dir("attach");
    let aux = dir.join("aux.db");

    let mut seed = Pager::open_or_create(&aux).expect("failed to open the aux database");
    executor::execute(
        &mut seed,
        "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT, v)",
    )
    .unwrap();
    executor::execute(&mut seed, "INSERT INTO a(v) VALUES('x'),('y')").unwrap();
    drop(seed);

    let main = dir.join("main.db");
    let mut pager = Pager::open_or_create(&main).expect("failed to open the main database");
    executor::execute(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)",
    )
    .unwrap();
    executor::execute(&mut pager, "INSERT INTO t DEFAULT VALUES").unwrap();
    executor::execute(&mut pager, &format!("ATTACH '{}' AS aux", aux.display())).unwrap();

    let main_rows =
        executor::execute(&mut pager, "SELECT rowid, name, seq FROM sqlite_sequence").unwrap();
    assert_eq!(render(&[main_rows]), "1|t|1");
    let aux_rows = executor::execute(
        &mut pager,
        "SELECT rowid, name, seq FROM aux.sqlite_sequence",
    )
    .unwrap();
    assert_eq!(render(&[aux_rows]), "1|a|2");

    // ATTACH is writable, so the aux database's sequence participates in
    // writes like the main one.
    executor::execute(&mut pager, "INSERT INTO aux.a(v) VALUES('z')").unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE aux.b(id INTEGER PRIMARY KEY AUTOINCREMENT)",
    )
    .unwrap();
    let aux_rows = executor::execute(
        &mut pager,
        "SELECT rowid, name, seq FROM aux.sqlite_sequence ORDER BY rowid",
    )
    .unwrap();
    assert_eq!(render(&[aux_rows]), "1|a|3");

    drop(pager);
    let _ = fs::remove_dir_all(dir);
}
