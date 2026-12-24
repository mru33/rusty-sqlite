//! Differential tests for explicit `CREATE UNIQUE INDEX`: creation,
//! enforcement on every write path, conflict resolution, NULL and collation
//! rules, WITHOUT ROWID tables and index usage for reads.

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
        .as_mut()
        .expect("stdin was piped")
        .write_all(format!("{sql};\n").as_bytes())
        .expect("failed to write SQL");
    let output = child.wait_with_output().expect("sqlite3 did not finish");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text.trim_end().to_owned()
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(render(&result.rows)),
        Err(error) => Err(error.to_string()),
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-unique-index-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("unique.db");
    let _ = fs::remove_file(&db);
    db
}

/// Runs each statement in both engines on identical databases and compares
/// either the rows or the error text.
fn check(name: &str, seed: &str, statements: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup(name);
    let reference = db.with_file_name("reference.db");
    let _ = fs::remove_file(&reference);
    // Build both sides with the oracle first, then let each engine run the
    // statements.
    sqlite3_stdin(&reference, seed);
    {
        let mut pager = Pager::open_or_create(&db).expect("failed to create database");
        for statement in seed.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            executor::execute(&mut pager, statement)
                .unwrap_or_else(|error| panic!("seed failed for {statement:?}: {error}"));
        }
    }
    let mut failures = Vec::new();
    for statement in statements {
        let expected = sqlite3_stdin(&reference, statement);
        let expected_ok = !expected.contains("constraint failed");
        let actual = ours(&db, statement);
        match (actual, expected_ok) {
            (Ok(actual), true) => {
                if actual.trim_end() != expected.trim_end() {
                    failures.push(format!(
                        "{statement}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
                    ));
                }
            }
            (Err(error), false) => {
                let needle = expected
                    .rsplit_once(": ")
                    .map_or(expected.as_str(), |(_, rest)| rest);
                if !error.contains(needle) {
                    failures.push(format!(
                        "{statement}\n  ours:   {error:?}\n  sqlite: {expected:?}"
                    ));
                }
            }
            (Ok(actual), false) => failures.push(format!(
                "{statement}\n  ours accepted: {actual:?}\n  sqlite: {expected:?}"
            )),
            (Err(error), true) => failures.push(format!(
                "{statement}\n  ours failed: {error:?}\n  sqlite: {expected:?}"
            )),
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "unique index mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn unique_index_enforces_and_resolves_conflicts() {
    check(
        "conflicts",
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'x'), (2, 'y'); CREATE UNIQUE INDEX ui ON t(a);",
        &[
            "SELECT * FROM t ORDER BY a",
            "INSERT INTO t VALUES (1, 'z')",
            "INSERT INTO t VALUES (3, 'z')",
            "INSERT OR IGNORE INTO t VALUES (1, 'q')",
            "SELECT * FROM t ORDER BY a",
            "INSERT OR REPLACE INTO t VALUES (2, 'w')",
            "SELECT * FROM t ORDER BY a",
            "UPDATE t SET a = 3 WHERE a = 1",
            "UPDATE OR IGNORE t SET a = 3 WHERE a = 2",
            "SELECT * FROM t ORDER BY a",
            "INSERT INTO t VALUES (4, 'k') ON CONFLICT(a) DO UPDATE SET b = 'u'",
            "INSERT INTO t VALUES (4, 'm') ON CONFLICT(a) DO UPDATE SET b = 'v'",
            "SELECT * FROM t ORDER BY a",
            "DELETE FROM t WHERE a = 4",
            "SELECT * FROM t ORDER BY a",
        ],
    );
}

#[test]
fn unique_index_handles_nulls_collations_and_composite_keys() {
    check(
        "nulls_collation",
        "CREATE TABLE t(a TEXT COLLATE NOCASE, b);
         INSERT INTO t VALUES ('a', 1);
         CREATE UNIQUE INDEX ui ON t(a, b);",
        &[
            "INSERT INTO t VALUES ('A', 1)",
            "INSERT INTO t VALUES (NULL, 1), (NULL, 1)",
            "INSERT INTO t VALUES ('a', 2)",
            "SELECT * FROM t ORDER BY a IS NULL, a, b",
            "UPDATE t SET b = 2 WHERE b = 1",
            "SELECT * FROM t ORDER BY a IS NULL, a, b",
        ],
    );
}

#[test]
fn unique_index_on_without_rowid_table() {
    check(
        "without_rowid",
        "CREATE TABLE t(k TEXT PRIMARY KEY, v) WITHOUT ROWID;
         INSERT INTO t VALUES ('a', 1), ('b', 2);
         CREATE UNIQUE INDEX ui ON t(v);",
        &[
            "INSERT INTO t VALUES ('c', 1)",
            "INSERT OR REPLACE INTO t VALUES ('c', 2)",
            "SELECT * FROM t ORDER BY k",
            "UPDATE t SET v = 1 WHERE k = 'b'",
            "SELECT * FROM t ORDER BY k",
            "SELECT * FROM t WHERE v = 1",
        ],
    );
}

#[test]
fn unique_index_creation_on_duplicates_fails() {
    check(
        "create_duplicate",
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'x'), (1, 'y'), (2, 'z');",
        &[
            "CREATE UNIQUE INDEX ui ON t(a)",
            "SELECT count(*) FROM t",
            "PRAGMA index_list(t)",
            "CREATE UNIQUE INDEX ui2 ON t(a, b)",
            "PRAGMA index_list(t)",
            "INSERT INTO t VALUES (1, 'w')",
        ],
    );
}

#[test]
fn unique_index_is_used_for_reads_and_drop_releases_it() {
    check(
        "reads",
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z'); CREATE UNIQUE INDEX ui ON t(a);",
        &[
            "SELECT * FROM t WHERE a = 2",
            "SELECT b FROM t WHERE a = 3",
            "DROP INDEX ui",
            "INSERT INTO t VALUES (1, 'dup')",
            "SELECT count(*) FROM t",
            "PRAGMA index_list(t)",
        ],
    );
}
