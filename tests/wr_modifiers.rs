//! DML modifiers on WITHOUT ROWID tables: conflict clauses (`OR IGNORE`,
//! `OR REPLACE`), UPSERT, target validation and `RETURNING`, checked against
//! the reference SQLite CLI where it is available.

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

// INSERT OR IGNORE on a duplicate primary key drops the row.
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
    executor::execute(&mut pager, "INSERT OR IGNORE INTO w VALUES(1,'y')").unwrap();
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x");
    let _ = fs::remove_dir_all(dir);
}

// INSERT OR REPLACE on a duplicate primary key replaces the row.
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
    executor::execute(&mut pager, "INSERT OR REPLACE INTO w VALUES(1,'y')").unwrap();
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|y");
    let _ = fs::remove_dir_all(dir);
}

// INSERT ... ON CONFLICT(a) DO UPDATE updates the conflicting row.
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
    executor::execute(
        &mut pager,
        "INSERT INTO w VALUES(1,'y') ON CONFLICT(a) DO UPDATE SET v=excluded.v",
    )
    .unwrap();
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|y");
    let _ = fs::remove_dir_all(dir);
}

// INSERT ... ON CONFLICT(nope): the target column does not exist.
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
    let err = executor::execute(
        &mut pager,
        "INSERT INTO w VALUES(2,'y') ON CONFLICT(nope) DO NOTHING",
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "no such column: nope");
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x");
    let _ = fs::remove_dir_all(dir);
}

// INSERT ... RETURNING returns the inserted row.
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
    let result =
        executor::execute(&mut pager, "INSERT INTO w VALUES(1,'x') RETURNING a, v").unwrap();
    assert_eq!(render(&result.rows), "1|x");
    let _ = fs::remove_dir_all(dir);
}

// UPDATE ... RETURNING returns the updated row.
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
    let result =
        executor::execute(&mut pager, "UPDATE w SET v='z' WHERE a=1 RETURNING a, v").unwrap();
    assert_eq!(render(&result.rows), "1|z");
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|z");
    let _ = fs::remove_dir_all(dir);
}

// DELETE ... RETURNING returns the deleted row.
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
    let result = executor::execute(&mut pager, "DELETE FROM w WHERE a=1 RETURNING a, v").unwrap();
    assert_eq!(render(&result.rows), "1|x");
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "");
    let _ = fs::remove_dir_all(dir);
}

// UPDATE OR IGNORE hitting a UNIQUE conflict skips the row.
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
    executor::execute(&mut pager, "UPDATE OR IGNORE w SET v='y' WHERE a=1").unwrap();
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|x\n2|y");
    let _ = fs::remove_dir_all(dir);
}

// UPDATE OR REPLACE hitting a UNIQUE conflict deletes the other row.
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
    executor::execute(&mut pager, "UPDATE OR REPLACE w SET v='y' WHERE a=1").unwrap();
    assert_eq!(select(&mut pager, "SELECT * FROM w"), "1|y");
    let _ = fs::remove_dir_all(dir);
}
