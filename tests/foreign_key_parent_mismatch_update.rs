//! Differential test: a mismatched foreign-key reference must not block an
//! UPDATE of the parent that does not touch a resolvable parent key.
//!
//! SQLite reports "foreign key mismatch" when a child-side check or a parent
//! DELETE must resolve the referenced parent key, but an UPDATE of the parent
//! is a no-op for such an FK when no parent key columns can be identified.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .map(|results| {
            results
                .iter()
                .flat_map(|result| {
                    result.rows.iter().map(|row| {
                        row.iter()
                            .map(Value::to_cli_string)
                            .collect::<Vec<_>>()
                            .join("|")
                    })
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .map_err(|e| e.to_string())
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-fk-mismatch-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

fn run_case(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping {name}: reference sqlite3 not found");
        return;
    }
    let db_oracle = setup(&format!("{name}-oracle"));
    let db_ours = setup(&format!("{name}-ours"));

    let o = oracle(&db_oracle, sql);
    let r = ours(&db_ours, sql);

    match (&o, &r) {
        (Ok(o_out), Ok(r_out)) => assert_eq!(o_out.trim(), r_out.trim(), "mismatch for case {name}\nsql:\n{sql}"),
        (Err(o_err), Err(r_err)) => {
            // Both must reject; the key signal is the mismatch being reported
            // (or not) consistently. Normalize by checking the core message.
            let o_lower = o_err.to_lowercase();
            let r_lower = r_err.to_lowercase();
            let o_has = o_lower.contains("foreign key mismatch");
            let r_has = r_lower.contains("foreign key mismatch");
            assert_eq!(o_has, r_has, "error-kind mismatch for case {name}\noracle: {o_err}\nours: {r_err}\nsql:\n{sql}");
        }
        (Ok(o_out), Err(r_err)) => panic!("oracle succeeded but ours failed for case {name}\noracle:\n{o_out}\nours error:\n{r_err}\nsql:\n{sql}"),
        (Err(o_err), Ok(r_out)) => panic!("oracle failed but ours succeeded for case {name}\noracle error:\n{o_err}\nours:\n{r_out}\nsql:\n{sql}"),
    }
}

#[test]
fn update_parent_with_unresolvable_fk_parent_key_is_allowed() {
    // No parent columns named, parent table has no PRIMARY KEY: UPDATE is ok,
    // DELETE must report the mismatch.
    run_case(
        "update_no_pk",
        "PRAGMA foreign_keys=ON;
CREATE TABLE p(a INTEGER);
CREATE TABLE c(x INTEGER REFERENCES p);
INSERT INTO p VALUES(1);
UPDATE p SET a=2;
SELECT * FROM p;",
    );

    run_case(
        "delete_no_pk",
        "PRAGMA foreign_keys=ON;
CREATE TABLE p(a INTEGER);
CREATE TABLE c(x INTEGER REFERENCES p);
INSERT INTO p VALUES(1);
DELETE FROM p;",
    );

    // Explicit parent columns name a non-existent column: same distinction.
    run_case(
        "update_bad_parent_col",
        "PRAGMA foreign_keys=ON;
CREATE TABLE p(a INTEGER PRIMARY KEY);
CREATE TABLE c(x INTEGER REFERENCES p(nosuch));
INSERT INTO p VALUES(1);
UPDATE p SET a=2;
SELECT * FROM p;",
    );

    run_case(
        "delete_bad_parent_col",
        "PRAGMA foreign_keys=ON;
CREATE TABLE p(a INTEGER PRIMARY KEY);
CREATE TABLE c(x INTEGER REFERENCES p(nosuch));
INSERT INTO p VALUES(1);
DELETE FROM p;",
    );
}
