//! Differential savepoint tests: the same script runs on our engine and on the
//! reference SQLite, and the two resulting databases are compared with full
//! dumps (schema plus every table's rows).

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-savepoints-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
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

/// Runs `sql` through a single sqlite3 connection. Unlike `write_path`'s helper
/// this does not require success: savepoint cases deliberately provoke errors,
/// which the CLI reports on stderr while still executing the remaining
/// statements. Returns whatever the CLI wrote to stderr.
fn sqlite3_script(db: &Path, sql: &str) -> String {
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
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A full logical dump: the schema (without root page numbers, which are an
/// allocation detail) and every ordinary table's rows in rowid order.
fn dump(db: &Path) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "== schema ==");
    out.push_str(&sqlite3(
        db,
        "SELECT type, name, tbl_name, ifnull(sql, '') FROM sqlite_schema \
         ORDER BY type, name, tbl_name;",
    ));
    let tables = sqlite3(
        db,
        "SELECT name FROM sqlite_schema \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name;",
    );
    for table in tables.lines() {
        let _ = writeln!(out, "== table {table} ==");
        out.push_str(&sqlite3(
            db,
            &format!("SELECT * FROM \"{table}\" ORDER BY rowid;"),
        ));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Ok,
    Err,
}

struct Step {
    sql: String,
    expect: Expect,
}

fn ok(sql: impl Into<String>) -> Step {
    Step {
        sql: sql.into(),
        expect: Expect::Ok,
    }
}

fn err(sql: impl Into<String>) -> Step {
    Step {
        sql: sql.into(),
        expect: Expect::Err,
    }
}

/// Runs `setup` on two fresh databases (with the reference), then runs `steps`
/// on both: through our pager on one and through the reference CLI on the other.
/// Finally compares full dumps and the integrity check.
fn run_case(name: &str, setup: &str, steps: &[Step]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let reference = dir.join("reference.db");
    let ours = dir.join("ours.db");
    let _ = fs::remove_file(&reference);
    let _ = fs::remove_file(&ours);

    let initial = if setup.trim().is_empty() {
        "PRAGMA user_version = 0;"
    } else {
        setup
    };
    sqlite3_script(&reference, initial);
    sqlite3_script(&ours, initial);

    let mut script = String::new();
    {
        let mut pager = Pager::open_rw(&ours).unwrap();
        for step in steps {
            let _ = writeln!(script, "{};", step.sql);
            let result = executor::execute(&mut pager, &step.sql);
            match step.expect {
                Expect::Ok => {
                    result.unwrap_or_else(|error| {
                        panic!("{name}: expected success from {:?}: {error}", step.sql)
                    });
                }
                Expect::Err => assert!(
                    result.is_err(),
                    "{name}: expected an error from {:?}",
                    step.sql
                ),
            }
        }
        assert!(
            !pager.in_transaction(),
            "{name}: the script should end outside a transaction"
        );
        assert_eq!(
            pager.savepoint_count(),
            0,
            "{name}: the script should end without open savepoints"
        );
    }
    sqlite3_script(&reference, &script);

    assert_eq!(
        dump(&ours),
        dump(&reference),
        "{name}: database dumps differ"
    );
    assert_eq!(
        sqlite3(&ours, "PRAGMA integrity_check;").trim(),
        "ok",
        "{name}: integrity check failed"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nested_savepoints_with_the_same_name_roll_back_to_the_innermost() {
    let steps = [
        ok("CREATE TABLE t(x)"),
        ok("BEGIN"),
        ok("INSERT INTO t VALUES (0)"),
        ok("SAVEPOINT s"),
        ok("INSERT INTO t VALUES (1)"),
        ok("SAVEPOINT s"),
        ok("INSERT INTO t VALUES (2)"),
        // The innermost `s` is rolled back, so only 2 disappears.
        ok("ROLLBACK TO s"),
        ok("INSERT INTO t VALUES (3)"),
        ok("RELEASE s"),
        ok("INSERT INTO t VALUES (4)"),
        ok("RELEASE s"),
        ok("INSERT INTO t VALUES (5)"),
        ok("COMMIT"),
    ];
    run_case("same_name", "", &steps);
}

#[test]
fn releasing_a_nested_savepoint_and_then_all_of_them() {
    let steps = [
        ok("CREATE TABLE t(x)"),
        ok("BEGIN"),
        ok("INSERT INTO t VALUES (1)"),
        ok("SAVEPOINT a"),
        ok("INSERT INTO t VALUES (2)"),
        ok("SAVEPOINT b"),
        ok("INSERT INTO t VALUES (3)"),
        ok("SAVEPOINT c"),
        ok("INSERT INTO t VALUES (4)"),
        // RELEASE b also releases the nested c, keeping all its rows.
        ok("RELEASE b"),
        ok("INSERT INTO t VALUES (5)"),
        // RELEASE a releases the outermost savepoint.
        ok("RELEASE a"),
        ok("INSERT INTO t VALUES (6)"),
        ok("COMMIT"),
    ];
    run_case("release", "", &steps);
}

#[test]
fn savepoints_around_ddl_roll_back_schema_and_rows() {
    let steps = [
        ok("CREATE TABLE t(x)"),
        ok("INSERT INTO t VALUES (1)"),
        ok("BEGIN"),
        ok("SAVEPOINT s"),
        ok("CREATE TABLE extra(y)"),
        ok("INSERT INTO extra VALUES (10)"),
        ok("ALTER TABLE t ADD COLUMN z"),
        ok("CREATE INDEX i ON t(x)"),
        ok("DROP TABLE extra"),
        ok("ROLLBACK TO s"),
        ok("INSERT INTO t VALUES (2)"),
        ok("RELEASE s"),
        ok("COMMIT"),
    ];
    run_case("ddl", "", &steps);
}

#[test]
fn a_failed_statement_inside_a_savepoint_leaves_no_partial_effects() {
    let steps = [
        ok("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT UNIQUE)"),
        ok("INSERT INTO t VALUES (1, 'a'), (2, 'b')"),
        ok("BEGIN"),
        ok("INSERT INTO t VALUES (3, 'c')"),
        ok("SAVEPOINT s"),
        // The first row is inserted, then the second violates UNIQUE.
        err("INSERT INTO t (id, v) VALUES (10, 'z'), (11, 'b')"),
        ok("ROLLBACK TO s"),
        ok("INSERT INTO t VALUES (12, 'q')"),
        ok("RELEASE s"),
        ok("COMMIT"),
    ];
    run_case("failed_statement", "", &steps);
}

#[test]
fn a_savepoint_outside_begin_starts_a_transaction_and_release_commits() {
    let steps = [
        ok("CREATE TABLE t(x)"),
        // A savepoint on its own opens a transaction...
        ok("SAVEPOINT s"),
        ok("INSERT INTO t VALUES (1)"),
        // ...and releasing it commits.
        ok("RELEASE s"),
        ok("SAVEPOINT s2"),
        ok("INSERT INTO t VALUES (2)"),
        ok("ROLLBACK TO s2"),
        ok("INSERT INTO t VALUES (3)"),
        ok("RELEASE s2"),
        // The connection is usable again after the implicit transaction.
        ok("BEGIN"),
        ok("INSERT INTO t VALUES (4)"),
        ok("COMMIT"),
    ];
    run_case("outside_begin", "", &steps);
}

#[test]
fn rollback_to_after_a_trigger_raise_rollback() {
    let steps = [
        ok("CREATE TABLE t(x)"),
        ok("CREATE TRIGGER tr AFTER INSERT ON t WHEN new.x < 0 \
            BEGIN SELECT RAISE(ROLLBACK, 'nope'); END"),
        ok("INSERT INTO t VALUES (1)"),
        ok("BEGIN"),
        ok("INSERT INTO t VALUES (2)"),
        ok("SAVEPOINT s"),
        ok("INSERT INTO t VALUES (3)"),
        // This aborts the whole transaction, not just the statement.
        err("INSERT INTO t VALUES (-1)"),
        // The savepoint is gone with the transaction.
        err("ROLLBACK TO s"),
        ok("INSERT INTO t VALUES (4)"),
    ];
    run_case("raise_rollback", "", &steps);
}

#[test]
fn savepoints_with_indexed_updates_and_deletes_stay_consistent() {
    let values: Vec<String> = (1..=300)
        .map(|id| format!("({id}, {}, 'v{id}')", (id * 37) % 300))
        .collect();
    let steps = [
        ok("CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER, b TEXT)"),
        ok("CREATE INDEX i_a ON t(a)"),
        ok(format!(
            "INSERT INTO t(id, a, b) VALUES {}",
            values.join(", ")
        )),
        ok("BEGIN"),
        ok("SAVEPOINT s"),
        ok("UPDATE t SET a = a + 1000 WHERE id % 2 = 0"),
        ok("DELETE FROM t WHERE id % 3 = 0"),
        ok("ROLLBACK TO s"),
        ok("UPDATE t SET a = a + 5 WHERE id < 20"),
        ok("DELETE FROM t WHERE id = 42"),
        ok("RELEASE s"),
        ok("COMMIT"),
    ];
    run_case("indexed", "", &steps);
}

#[test]
fn savepoints_inside_wal_mode_restore_rows() {
    let setup = "PRAGMA journal_mode = wal;\
                 CREATE TABLE t(x);\
                 INSERT INTO t VALUES (1), (2), (3);";
    let steps = [
        ok("BEGIN"),
        ok("INSERT INTO t VALUES (4)"),
        ok("SAVEPOINT s"),
        ok("INSERT INTO t VALUES (5)"),
        ok("INSERT INTO t VALUES (6)"),
        ok("ROLLBACK TO s"),
        ok("INSERT INTO t VALUES (7)"),
        ok("RELEASE s"),
        ok("COMMIT"),
    ];
    run_case("wal", setup, &steps);
}

#[test]
fn interleaved_savepoints_and_inserts_commit_the_expected_state() {
    let steps = [
        ok("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)"),
        ok("BEGIN"),
        ok("SAVEPOINT a"),
        ok("INSERT INTO t VALUES (1, 'a')"),
        ok("SAVEPOINT b"),
        ok("INSERT INTO t VALUES (2, 'b')"),
        ok("INSERT INTO t VALUES (3, 'c')"),
        // Rolling back to `a` also discards the nested `b`.
        ok("ROLLBACK TO a"),
        ok("INSERT INTO t VALUES (4, 'd')"),
        ok("SAVEPOINT b"),
        ok("INSERT INTO t VALUES (5, 'e')"),
        ok("RELEASE b"),
        ok("INSERT INTO t VALUES (6, 'f')"),
        ok("RELEASE a"),
        ok("COMMIT"),
    ];
    run_case("interleaved", "", &steps);
}

#[test]
fn release_outermost_savepoint_checks_deferred_foreign_keys() {
    let steps = [
        ok("PRAGMA foreign_keys=ON"),
        ok("CREATE TABLE p(id INTEGER PRIMARY KEY)"),
        ok("CREATE TABLE c(id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)"),
        ok("SAVEPOINT s1"),
        ok("INSERT INTO c VALUES(1,99)"),
        err("RELEASE s1"),
        ok("INSERT INTO p VALUES(99)"),
        ok("RELEASE s1"),
    ];
    run_case("release_fk", "", &steps);
}

#[test]
fn autocommit_statement_release_checks_deferred_foreign_keys() {
    // An INSERT in autocommit mode is wrapped in a statement savepoint that
    // commits on success; deferred FK violations must be caught then.
    let steps = [
        ok("PRAGMA foreign_keys=ON"),
        ok("CREATE TABLE p(id INTEGER PRIMARY KEY)"),
        ok("CREATE TABLE c(id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)"),
        err("INSERT INTO c VALUES(1,99)"),
    ];
    run_case("autocommit_fk", "", &steps);
}
