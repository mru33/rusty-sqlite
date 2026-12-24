//! Table-valued PRAGMA functions (`SELECT * FROM pragma_table_info('t')`)
//! and non-reserved keywords used as identifiers.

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

fn sqlite3_stdin(db: &Path, sql: &str) -> (bool, String) {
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
    (output.status.success(), text)
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n")),
        Err(error) => Err(error.to_string()),
    }
}

fn setup(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-pragma-functions-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let ours = dir.join("ours.db");
    let oracle = dir.join("oracle.db");
    let _ = fs::remove_file(&ours);
    let _ = fs::remove_file(&oracle);
    (ours, oracle)
}

fn seed(ours: &Path, oracle: &Path, sql: &str) {
    sqlite3_stdin(oracle, sql);
    let mut pager = Pager::open_or_create(ours).expect("failed to create the database");
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        executor::execute(&mut pager, statement)
            .unwrap_or_else(|error| panic!("seed failed for {statement:?}: {error}"));
    }
}

/// Runs one query on both engines over identical databases and compares the
/// rows, or the error message when both fail.
fn compare(ours_db: &Path, oracle_db: &Path, query: &str) {
    let (oracle_ok, expected) = sqlite3_stdin(oracle_db, query);
    let actual = ours(ours_db, query);
    match (actual, oracle_ok) {
        (Ok(actual), true) => assert_eq!(
            actual.trim_end(),
            expected.trim_end(),
            "output mismatch for {query}"
        ),
        (Err(error), false) => {
            let expected_message = expected
                .lines()
                .find(|line| line.to_ascii_lowercase().contains("error"))
                .and_then(|line| line.rsplit_once(": "))
                .map_or("", |(_, rest)| rest);
            assert!(
                !expected_message.is_empty() && error.contains(expected_message),
                "error mismatch for {query}: ours {error:?}, oracle {expected:?}"
            );
        }
        (Ok(actual), false) => {
            panic!("oracle rejected {query} ({expected}) but ours returned {actual:?}")
        }
        (Err(error), true) => {
            panic!("ours rejected {query} ({error}) but oracle returned {expected:?}")
        }
    }
}

const SEED: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT NOT NULL DEFAULT 'x');
CREATE TABLE u(k, v, FOREIGN KEY(k) REFERENCES t(a));
INSERT INTO t VALUES (1, 'one'), (2, 'two');
CREATE INDEX i ON t(b);
CREATE VIEW v AS SELECT a, b FROM t;";

#[test]
fn pragma_table_and_index_functions_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (ours_db, oracle_db) = setup("table");
    seed(&ours_db, &oracle_db, SEED);
    for query in [
        "SELECT * FROM pragma_table_info('t')",
        "SELECT * FROM pragma_table_info('t', 'main')",
        "SELECT * FROM pragma_table_xinfo('t')",
        "SELECT * FROM pragma_table_info('u')",
        "SELECT * FROM pragma_table_info('v')",
        "SELECT * FROM pragma_table_info('missing')",
        "SELECT * FROM pragma_index_list('t')",
        "SELECT * FROM pragma_index_xinfo('i')",
        "SELECT * FROM pragma_index_info('i')",
        "SELECT * FROM pragma_foreign_key_list('u')",
        "SELECT schema, name, type, ncol, wr, strict FROM pragma_table_list WHERE name IN ('t', 'u', 'v') ORDER BY name",
        "SELECT name FROM pragma_table_list WHERE name = 't'",
        "SELECT * FROM pragma_foreign_key_check",
        "SELECT seq, name FROM pragma_database_list",
    ] {
        compare(&ours_db, &oracle_db, query);
    }
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

#[test]
fn zero_argument_pragma_functions_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (ours_db, oracle_db) = setup("zero");
    seed(&ours_db, &oracle_db, SEED);
    for query in [
        "SELECT count(*) > 0 FROM pragma_function_list",
        "SELECT count(*) FROM pragma_pragma_list",
        "SELECT count(*) FROM pragma_collation_list",
        "SELECT count(*) > 0 FROM pragma_module_list",
        "SELECT count(*) > 0 FROM pragma_compile_options",
        "SELECT name FROM pragma_pragma_list WHERE name = 'table_info'",
        "SELECT * FROM pragma_integrity_check",
        "SELECT * FROM pragma_quick_check",
        "SELECT * FROM pragma_user_version",
        "SELECT * FROM pragma_page_size",
    ] {
        compare(&ours_db, &oracle_db, query);
    }
    compare(&ours_db, &oracle_db, "SELECT * FROM pragma_no_such_pragma");
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

#[test]
fn pragma_functions_support_aliases_and_joins() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (ours_db, oracle_db) = setup("alias");
    seed(&ours_db, &oracle_db, SEED);
    for query in [
        "SELECT p.name, p.type FROM pragma_table_info('t') AS p ORDER BY p.cid",
        "SELECT t.name, count(*) FROM pragma_table_list AS t GROUP BY t.name ORDER BY t.name",
        "SELECT column.name FROM pragma_table_info('t') AS column ORDER BY column.cid",
        "SELECT * FROM pragma_table_info('t') WHERE name = 'b'",
        "SELECT * FROM pragma_table_info('t') ORDER BY name DESC",
        "SELECT * FROM pragma_table_info('t', 'temp')",
    ] {
        compare(&ours_db, &oracle_db, query);
    }
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

#[test]
fn non_reserved_keywords_work_as_identifiers() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (ours_db, oracle_db) = setup("keywords");
    let sql =
        "CREATE TABLE strict(temp, view, generated, pragma, asc, desc, begin, end, if, like, glob);
INSERT INTO strict VALUES (1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11);";
    seed(&ours_db, &oracle_db, sql);
    for query in [
        "SELECT strict, temp, view, generated, pragma, asc, desc, begin, end, if, like, glob FROM strict",
        "SELECT strict + temp FROM strict",
        "SELECT * FROM strict WHERE strict = 1 AND temp = 2",
        "SELECT strict AS \"end\" FROM strict ORDER BY strict",
        "CREATE TABLE u(strict INTEGER DEFAULT 5, temp TEXT)",
        "SELECT strict FROM u",
        "SELECT strict FROM no_such_table",
    ] {
        compare(&ours_db, &oracle_db, query);
    }
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}
