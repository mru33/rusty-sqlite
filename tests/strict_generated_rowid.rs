//! Differential test: STRICT type checking for generated columns that
//! reference an unassigned INTEGER PRIMARY KEY (rowid).
//!
//! SQLite evaluates generated columns before rowid allocation with the rowid
//! seen as NULL (not a synthetic -1), and must still enforce STRICT typing
//! against the final rowid-derived value once the rowid is known.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-strict-gen-rowid-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn our_exec(db: &Path, sql: &str) -> Result<(), String> {
    let mut pager = Pager::open_or_create(db).map_err(|e| e.to_string())?;
    executor::execute_all(&mut pager, sql).map_err(|e| e.to_string())?;
    Ok(())
}

fn our_query(db: &Path, sql: &str) -> Result<Vec<String>, String> {
    let mut pager = Pager::open_rw(db).map_err(|e| e.to_string())?;
    let result = executor::execute(&mut pager, sql).map_err(|e| e.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| format!("{v:?}"))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect())
}

fn oracle_exec(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn oracle_query(db: &Path, sql: &str) -> Result<Vec<String>, String> {
    let out = oracle_exec(db, sql)?;
    if out.is_empty() {
        return Ok(vec![]);
    }
    Ok(out.lines().map(std::string::ToString::to_string).collect())
}

fn assert_both_ok(oracle_db: &Path, our_db: &Path, sql: &str) {
    let o = oracle_exec(oracle_db, sql);
    let r = our_exec(our_db, sql);
    assert!(o.is_ok(), "oracle failed but should succeed for {sql}: {o:?}");
    assert!(r.is_ok(), "ours failed but oracle succeeded for {sql}: {r:?}");
}

fn assert_both_err_contains(oracle_db: &Path, our_db: &Path, sql: &str, needle: &str) {
    let o = oracle_exec(oracle_db, sql);
    let r = our_exec(our_db, sql);
    assert!(o.is_err(), "oracle should fail for {sql}, got {o:?}");
    let oerr = o.unwrap_err();
    assert!(
        oerr.contains(needle),
        "oracle error missing {needle:?} for {sql}: {oerr}"
    );
    assert!(r.is_err(), "ours should fail for {sql}, got {r:?}");
    let rerr = r.unwrap_err();
    assert!(
        rerr.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
        "our error missing {needle:?} for {sql}: {rerr}"
    );
}

fn setup_pair(dir: &Path, name: &str, schema: &str) -> (PathBuf, PathBuf) {
    let oracle_db = dir.join(format!("{name}-oracle.db"));
    let our_db = dir.join(format!("{name}-ours.db"));
    oracle_exec(&oracle_db, schema).expect("oracle schema");
    our_exec(&our_db, schema).expect("our schema");
    (oracle_db, our_db)
}

#[test]
fn strict_generated_rowid_unassigned_is_null_during_eval() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }
    let dir = temp_dir("null-eval");
    let (oracle_db, our_db) = setup_pair(
        &dir,
        "t1",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, x INT AS (CASE WHEN id IS NULL THEN 100 WHEN id < 0 THEN -1 ELSE id END)) STRICT;",
    );

    // The generated expression must see NULL (not -1) before rowid allocation.
    assert_both_ok(&oracle_db, &our_db, "INSERT INTO t DEFAULT VALUES;");
    let o = oracle_query(&oracle_db, "SELECT id, x FROM t;").unwrap();
    let r = our_query(&our_db, "SELECT id, x FROM t;").unwrap();
    // our_query formats with Debug; normalize by comparing oracle to oracle-shaped expectation via values
    assert_eq!(o, vec!["1|1".to_string()]);
    // our side: Integer(1)|Integer(1)
    assert_eq!(r, vec!["Integer(1)|Integer(1)".to_string()]);
}

#[test]
fn strict_generated_rowid_provisional_would_fail_but_final_ok() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }
    let dir = temp_dir("prov-fail-final-ok");
    let (oracle_db, our_db) = setup_pair(
        &dir,
        "t2",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, x INT AS (CASE WHEN id < 0 THEN 'bad' ELSE 42 END)) STRICT;",
    );

    // If evaluated with a synthetic -1 provisional rowid this would wrongly
    // produce TEXT for an INT STRICT column. SQLite sees NULL pre-allocation
    // and the final rowid makes the expression INT.
    assert_both_ok(&oracle_db, &our_db, "INSERT INTO t DEFAULT VALUES;");
    let o = oracle_query(&oracle_db, "SELECT id, x FROM t;").unwrap();
    let r = our_query(&our_db, "SELECT id, x FROM t;").unwrap();
    assert_eq!(o, vec!["1|42".to_string()]);
    assert_eq!(r, vec!["Integer(1)|Integer(42)".to_string()]);
}

#[test]
fn strict_generated_rowid_final_value_must_be_typechecked() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }
    let dir = temp_dir("final-typecheck");
    let (oracle_db, our_db) = setup_pair(
        &dir,
        "t3",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, x INT AS (CASE WHEN id < 0 THEN 42 ELSE 'bad' END)) STRICT;",
    );

    // Pre-allocation sees NULL so the expression yields 'bad' (TEXT) which is
    // invalid for INT. Oracle rejects; we must too.
    assert_both_err_contains(
        &oracle_db,
        &our_db,
        "INSERT INTO t DEFAULT VALUES;",
        "cannot store TEXT value in INT column t.x",
    );

    // Table must remain empty on both sides.
    let o = oracle_query(&oracle_db, "SELECT count(*) FROM t;").unwrap();
    let r = our_query(&our_db, "SELECT count(*) FROM t;").unwrap();
    assert_eq!(o, vec!["0".to_string()]);
    assert_eq!(r, vec!["Integer(0)".to_string()]);
}
