//! Differential test for dbstat aggregate mode parity with oracle sqlite3.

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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-dbstat-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dbstat.db");
    let _ = fs::remove_file(&db);
    db
}

fn render_row(row: &[Value]) -> String {
    row.iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() && output.stderr.is_empty() {
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let line = stderr.lines().next().unwrap_or("").to_owned();
        Err(line
            .split_once(": ")
            .map_or(line.clone(), |(_, rest)| rest.to_owned()))
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).map_err(|error| error.to_string())?;
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| render_row(row))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn compare_script(name: &str, statements: &[&str], queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup(&format!("{name}_ref"));
    let ours_db = setup(&format!("{name}_ours"));
    Pager::open_or_create(&ours_db).expect("failed to create the database");
    let _ = oracle(&reference, "SELECT 1");
    let mut failures = Vec::new();
    for statement in statements {
        let expected = oracle(&reference, statement);
        let actual = ours(&ours_db, statement);
        if expected != actual {
            failures.push(format!("statement: {statement}\n  expected: {expected:?}\n    actual: {actual:?}"));
        }
    }
    for query in queries {
        let expected = oracle(&reference, query);
        let actual = ours(&ours_db, query);
        if expected != actual {
            failures.push(format!("query: {query}\n  expected: {expected:?}\n    actual: {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "dbstat parity failures:\n{}", failures.join("\n"));
}

#[test]
fn dbstat_aggregate_matches_oracle() {
    compare_script(
        "aggregate",
        &[
            "CREATE TABLE t(a);",
            "INSERT INTO t VALUES(1);",
            "INSERT INTO t VALUES(2);",
        ],
        &[
            "SELECT name, quote(path), pageno, quote(pagetype), ncell, payload, unused, mx_payload, quote(pgoffset), pgsize, aggregate FROM dbstat WHERE aggregate=TRUE ORDER BY name;",
            "SELECT name, quote(path), pageno, quote(pagetype), ncell, payload, unused, mx_payload, quote(pgoffset), pgsize, aggregate FROM dbstat WHERE aggregate=0 ORDER BY name, pageno;",
            "SELECT name, quote(path), pageno, quote(pagetype), ncell FROM dbstat WHERE schema='main' AND aggregate=1 ORDER BY name;",
        ],
    );
}
