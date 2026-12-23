//! DML modifiers on WITHOUT ROWID tables, differential against the reference
//! SQLite CLI.
//!
//! A review found that the WITHOUT ROWID write paths silently ignore the
//! conflict clauses (`OR IGNORE`, `OR REPLACE`, UPSERT), the UPSERT target
//! validation and `RETURNING`. These tests pin the current behaviour so the
//! gap is documented rather than lost: every case below asserts what the
//! reference SQLite does *and* what this engine does today.
//!
//! Current behaviour summary (all are known gaps):
//!
//! | case                                  | reference SQLite      | this engine today            |
//! |---------------------------------------|-----------------------|------------------------------|
//! | INSERT OR IGNORE (duplicate PK)       | ignores the row       | UNIQUE constraint error      |
//! | INSERT OR REPLACE (duplicate PK)      | replaces the row      | UNIQUE constraint error      |
//! | INSERT ... ON CONFLICT DO UPDATE      | updates the row       | UNIQUE constraint error      |
//! | INSERT ... ON CONFLICT(nope)          | no such column: nope  | target ignored, insert runs  |
//! | INSERT/UPDATE/DELETE ... RETURNING    | returns affected rows | returns no rows              |
//! | UPDATE OR IGNORE (UNIQUE conflict)    | ignores the update    | UNIQUE constraint error      |
//! | UPDATE OR REPLACE (UNIQUE conflict)   | replaces the other row| UNIQUE constraint error      |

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

const SCHEMA: &str = "CREATE TABLE w(a INT PRIMARY KEY, v TEXT UNIQUE) WITHOUT ROWID;";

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

/// Runs SQL through the reference CLI and returns its stderr. Statements are
/// split onto separate lines so the CLI keeps going after an error.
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

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-wr-modifiers-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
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

fn select(pager: &mut Pager, sql: &str) -> String {
    render(&executor::execute(pager, sql).unwrap().rows)
}

fn open_ours(dir: &Path) -> Pager {
    Pager::open_or_create(dir.join("ours.db")).expect("failed to open the database")
}

// INSERT OR IGNORE on a duplicate primary key: SQLite drops the row, this
// engine raises the UNIQUE error because the conflict clause is ignored.
#[test]
fn insert_or_ignore_duplicate_pk() {
    let dir = temp_dir("or-ignore");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x');\
             INSERT OR IGNORE INTO w VALUES(1,'y');\
             SELECT * FROM w;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|x",
            "reference INSERT OR IGNORE"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x')").unwrap();
    // KNOWN GAP: the WITHOUT ROWID insert path never consults `OR IGNORE`.
    let err = executor::execute(&mut pager, "INSERT OR IGNORE INTO w VALUES(1,'y')").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: w.a"
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x");
    let _ = fs::remove_dir_all(dir);
}

// INSERT OR REPLACE on a duplicate primary key: SQLite replaces the row, this
// engine raises the UNIQUE error because the conflict clause is ignored.
#[test]
fn insert_or_replace_duplicate_pk() {
    let dir = temp_dir("or-replace");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x');\
             INSERT OR REPLACE INTO w VALUES(1,'y');\
             SELECT * FROM w;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|y",
            "reference INSERT OR REPLACE"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x')").unwrap();
    // KNOWN GAP: the WITHOUT ROWID insert path never consults `OR REPLACE`.
    let err = executor::execute(&mut pager, "INSERT OR REPLACE INTO w VALUES(1,'y')").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: w.a"
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x");
    let _ = fs::remove_dir_all(dir);
}

// INSERT ... ON CONFLICT(a) DO UPDATE: SQLite updates the conflicting row,
// this engine raises the UNIQUE error because the UPSERT clause is ignored.
#[test]
fn insert_on_conflict_do_update() {
    let dir = temp_dir("upsert-update");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x');\
             INSERT INTO w VALUES(1,'y') ON CONFLICT(a) DO UPDATE SET v=excluded.v;\
             SELECT * FROM w;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|y",
            "reference UPSERT DO UPDATE"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x')").unwrap();
    // KNOWN GAP: the WITHOUT ROWID insert path never consults `upserts`.
    let err = executor::execute(
        &mut pager,
        "INSERT INTO w VALUES(1,'y') ON CONFLICT(a) DO UPDATE SET v=excluded.v",
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: w.a"
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x");
    let _ = fs::remove_dir_all(dir);
}

// INSERT ... ON CONFLICT(nope): SQLite rejects the unknown target column,
// this engine ignores the target entirely and performs a plain insert.
#[test]
fn insert_on_conflict_unknown_target() {
    let dir = temp_dir("upsert-bad-target");
    let sql = format!(
        "{SCHEMA}INSERT INTO w VALUES(1,'x');\
         INSERT INTO w VALUES(2,'y') ON CONFLICT(nope) DO NOTHING;"
    );
    if oracle_available() {
        let error = sqlite3_error(&dir.join("ref.db"), &sql);
        assert!(
            error.contains("no such column: nope"),
            "reference error: {error:?}"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x')").unwrap();
    // KNOWN GAP: the UPSERT target is never validated on WITHOUT ROWID, so
    // the statement succeeds where SQLite reports "no such column: nope".
    executor::execute(
        &mut pager,
        "INSERT INTO w VALUES(2,'y') ON CONFLICT(nope) DO NOTHING",
    )
    .unwrap();
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x\n2|y");
    let _ = fs::remove_dir_all(dir);
}

// INSERT ... RETURNING: SQLite returns the inserted row, this engine returns
// an empty result set (the WITHOUT ROWID insert path has no RETURNING).
#[test]
fn insert_returning() {
    let dir = temp_dir("insert-returning");
    if oracle_available() {
        let sql = format!("{SCHEMA}INSERT INTO w VALUES(1,'x') RETURNING a, v;");
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|x",
            "reference INSERT RETURNING"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    // KNOWN GAP: RETURNING is dropped for WITHOUT ROWID inserts.
    let result =
        executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x') RETURNING a, v").unwrap();
    assert!(
        result.rows.is_empty(),
        "expected no rows, got {:?}",
        result.rows
    );
    let _ = fs::remove_dir_all(dir);
}

// UPDATE ... RETURNING: SQLite returns the updated row, this engine returns
// an empty result set (the WITHOUT ROWID update path has no RETURNING).
#[test]
fn update_returning() {
    let dir = temp_dir("update-returning");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x');\
             UPDATE w SET v='z' WHERE a=1 RETURNING a, v;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|z",
            "reference UPDATE RETURNING"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x')").unwrap();
    // KNOWN GAP: RETURNING is dropped for WITHOUT ROWID updates.
    let result =
        executor::execute(&mut pager, "UPDATE w SET v='z' WHERE a=1 RETURNING a, v").unwrap();
    assert!(
        result.rows.is_empty(),
        "expected no rows, got {:?}",
        result.rows
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|z");
    let _ = fs::remove_dir_all(dir);
}

// DELETE ... RETURNING: SQLite returns the deleted row, this engine returns
// an empty result set (the WITHOUT ROWID delete path has no RETURNING).
#[test]
fn delete_returning() {
    let dir = temp_dir("delete-returning");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x');\
             DELETE FROM w WHERE a=1 RETURNING a, v;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|x",
            "reference DELETE RETURNING"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x')").unwrap();
    // KNOWN GAP: RETURNING is dropped for WITHOUT ROWID deletes.
    let result = executor::execute(&mut pager, "DELETE FROM w WHERE a=1 RETURNING a, v").unwrap();
    assert!(
        result.rows.is_empty(),
        "expected no rows, got {:?}",
        result.rows
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "");
    let _ = fs::remove_dir_all(dir);
}

// UPDATE OR IGNORE hitting a UNIQUE conflict: SQLite skips the row, this
// engine raises the UNIQUE error because the conflict clause is ignored.
#[test]
fn update_or_ignore_unique_conflict() {
    let dir = temp_dir("update-or-ignore");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x'),(2,'y');\
             UPDATE OR IGNORE w SET v='y' WHERE a=1;\
             SELECT * FROM w;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|x\n2|y",
            "reference UPDATE OR IGNORE"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x'),(2,'y')").unwrap();
    // KNOWN GAP: the WITHOUT ROWID update path never consults `OR IGNORE`.
    let err = executor::execute(&mut pager, "UPDATE OR IGNORE w SET v='y' WHERE a=1").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: w.v"
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x\n2|y");
    let _ = fs::remove_dir_all(dir);
}

// UPDATE OR REPLACE hitting a UNIQUE conflict: SQLite deletes the conflicting
// row and updates this one, this engine raises the UNIQUE error.
#[test]
fn update_or_replace_unique_conflict() {
    let dir = temp_dir("update-or-replace");
    if oracle_available() {
        let sql = format!(
            "{SCHEMA}INSERT INTO w VALUES(1,'x'),(2,'y');\
             UPDATE OR REPLACE w SET v='y' WHERE a=1;\
             SELECT * FROM w;"
        );
        assert_eq!(
            sqlite3_stdin(&dir.join("ref.db"), &sql).trim_end(),
            "1|y",
            "reference UPDATE OR REPLACE"
        );
    }

    let mut pager = open_ours(&dir);
    executor::execute(&mut pager, SCHEMA).unwrap();
    executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x'),(2,'y')").unwrap();
    // KNOWN GAP: the WITHOUT ROWID update path never consults `OR REPLACE`.
    let err = executor::execute(&mut pager, "UPDATE OR REPLACE w SET v='y' WHERE a=1").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: w.v"
    );
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x\n2|y");
    let _ = fs::remove_dir_all(dir);
}
