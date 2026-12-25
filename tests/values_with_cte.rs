use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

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
        Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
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
    let mut pager = Pager::open(db).map_err(|error| error.to_string())?;
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(render(&result.rows)),
        Err(error) => Err(error.to_string()),
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-values-with-cte-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("values.db");
    let _ = fs::remove_file(&db);
    // Create a valid empty database file.
    oracle(&db, "CREATE TABLE _init(x); DROP TABLE _init;").expect("failed to initialize test database");
    db
}

#[test]
fn with_cte_visible_inside_values_rows() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("cte-visible");
    let queries = [
        "WITH t(x) AS (VALUES(1)) VALUES((SELECT x FROM t));",
        "WITH t(x) AS (SELECT 42) VALUES((SELECT x FROM t), ((SELECT x FROM t) + 1));",
        "WITH t(x) AS (VALUES(10),(20)) VALUES((SELECT sum(x) FROM t));",
        "WITH a(x) AS (VALUES(2)), b(y) AS (SELECT x + 3 FROM a) VALUES((SELECT y FROM b));",
    ];

    let mut failures = Vec::new();
    for query in queries {
        let expected = oracle(&db, query);
        let actual = ours(&db, query);
        match (&expected, &actual) {
            (Ok(e), Ok(a)) if e == a => {}
            (Err(_), Err(_)) => {}
            _ => failures.push(format!(
                "case: {query}\n  sqlite: {expected:?}\n  ours:   {actual:?}"
            )),
        }
    }
    assert!(failures.is_empty(), "VALUES/WITH mismatches:\n{}", failures.join("\n\n"));
}
