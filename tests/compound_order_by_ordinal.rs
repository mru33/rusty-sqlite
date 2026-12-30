//! Differential test: compound ORDER BY integer ordinals must follow SQLite.
//!
//! SQLite treats integer ORDER BY terms in a compound select as 1-based result
//! column ordinals. Out-of-range ordinals (including negative ones written as a
//! unary expression) must report "Nth ORDER BY term out of range ...", and
//! non-matching expressions must report "does not match any column in the result
//! set" -- not a generic "not implemented" error.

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

#[derive(Debug)]
struct Outcome {
    success: bool,
    stdout: String,
    stderr: String,
}

fn oracle_run(db: &Path, sql: &str) -> Outcome {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    Outcome {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn ours_run(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => {
            let stdout = result
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(rusty_sqlite::storage::record::Value::to_cli_string)
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
                .join("\n");
            Outcome {
                success: true,
                stdout,
                stderr: String::new(),
            }
        }
        Err(error) => Outcome {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-compound-ord-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn seed(db: &Path, sql: &str) {
    let outcome = oracle_run(db, sql);
    assert!(
        outcome.success,
        "seeding failed: {}\nSQL: {sql}",
        outcome.stderr
    );
}

#[test]
fn compound_order_by_ordinal_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }

    let db = setup("ord");
    seed(&db, "CREATE TABLE t(x); INSERT INTO t VALUES(2),(1),(3);");

    // (sql, expected error fragment that must appear in BOTH engines)
    let error_cases: &[(&str, &str)] = &[
        (
            "SELECT 1 UNION SELECT 2 ORDER BY 0;",
            "1st ORDER BY term out of range - should be between 1 and 1",
        ),
        (
            "SELECT 1 UNION SELECT 2 ORDER BY 2;",
            "1st ORDER BY term out of range - should be between 1 and 1",
        ),
        (
            "SELECT 1 UNION SELECT 2 ORDER BY -1;",
            "1st ORDER BY term out of range - should be between 1 and 1",
        ),
        (
            "SELECT 1,2 UNION SELECT 3,4 ORDER BY 1, 0;",
            "2nd ORDER BY term out of range - should be between 1 and 2",
        ),
        (
            "SELECT 1 AS a UNION SELECT 2 ORDER BY a+1;",
            "1st ORDER BY term does not match any column in the result set",
        ),
    ];

    let mut problems = Vec::new();
    for (sql, fragment) in error_cases {
        let expected = oracle_run(&db, sql);
        let actual = ours_run(&db, sql);

        if expected.success {
            problems.push(format!("oracle unexpectedly accepted: {sql}"));
            continue;
        }
        if actual.success {
            problems.push(format!(
                "oracle rejected but ours accepted: {sql}\n  oracle stderr: {}",
                expected.stderr.trim()
            ));
            continue;
        }
        if !expected.stderr.contains(fragment) {
            problems.push(format!(
                "oracle stderr missing expected fragment for: {sql}\n  fragment: {fragment}\n  oracle stderr: {}",
                expected.stderr.trim()
            ));
        }
        if !actual.stderr.contains(fragment) {
            problems.push(format!(
                "ours stderr missing expected fragment for: {sql}\n  fragment: {fragment}\n  ours stderr: {}",
                actual.stderr.trim()
            ));
        }
    }

    // Sanity: valid ordinal ORDER BY still works (and matches oracle).
    let ok_cases: &[&str] = &[
        "SELECT x FROM t UNION SELECT 99 ORDER BY 1;",
        "SELECT x FROM t UNION SELECT 99 ORDER BY 1 DESC;",
        "SELECT 1 AS a, 2 AS b UNION SELECT 3, 4 ORDER BY 2, 1;",
    ];
    for sql in ok_cases {
        let expected = oracle_run(&db, sql);
        let actual = ours_run(&db, sql);
        match (expected.success, actual.success) {
            (true, true) if actual.stdout.trim_end() == expected.stdout.trim_end() => {}
            (true, true) => problems.push(format!(
                "output mismatch for: {sql}\n  ours:   {:?}\n  oracle: {:?}",
                actual.stdout, expected.stdout
            )),
            (true, false) => problems.push(format!(
                "oracle accepted but ours failed: {sql}\n  ours stderr: {}",
                actual.stderr
            )),
            (false, true) => problems.push(format!(
                "oracle rejected but ours accepted: {sql}\n  oracle stderr: {}",
                expected.stderr
            )),
            (false, false) => {}
        }
    }

    assert!(
        problems.is_empty(),
        "compound ORDER BY ordinal parity failures:\n{}",
        problems.join("\n")
    );
}
