//! Differential test: scalar functions may not be used as window functions.

use std::{
    fs,
    path::Path,
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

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
    executor::execute(&mut pager, sql)
        .map(|r| {
            r.rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(rusty_sqlite::storage::record::Value::to_cli_string)
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .map_err(|e| e.to_string())
}

#[test]
fn scalar_function_over_clause_is_misuse() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-window-misuse-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).expect("open");
        executor::execute(&mut pager, "CREATE TABLE t(x);").expect("setup");
    }

    let cases = [
        "select date() over ();",
        "select abs() over ();",
        "select lower() over ();",
        "select * from t where date() over ();",
    ];
    let mut failures = Vec::new();
    for query in cases {
        let expected = oracle(&db, query);
        let actual = ours(&db, query);
        assert!(
            expected.is_err(),
            "reference accepted {query}: {expected:?}"
        );
        match &actual {
            Err(msg) => {
                if !msg.contains("may not be used as a window function")
                    && !msg.contains("misuse of window function")
                {
                    failures.push(format!("query: {query}\n  bad message: {msg}"));
                }
            }
            Ok(v) => failures.push(format!("query: {query}\n  unexpectedly accepted: {v:?}")),
        }
    }

    let _ = fs::remove_dir_all(dir);
    assert!(
        failures.is_empty(),
        "mismatches:\n{}",
        failures.join("\n\n")
    );
}
