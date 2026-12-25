//! View column-list count must match the query result when the view is expanded.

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

fn render(results: &[executor::QueryResult]) -> String {
    let mut lines = Vec::new();
    for result in results {
        for row in &result.rows {
            lines.push(
                row.iter()
                    .map(rusty_sqlite::storage::record::Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
    }
    let mut rendered = lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    rendered
}

fn run(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|err| err.to_string())
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-view-colcount-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("main.db");
    // Initialize a valid database file for both engines.
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE IF NOT EXISTS __init(x); DROP TABLE __init;")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "failed to initialize fixture db: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Fixture { dir, db }
}

fn core_error(err: &str) -> String {
    // sqlite3 CLI prefixes like "Parse error in 2nd command line argument: ..."
    err.trim()
        .rsplit(": ")
        .next()
        .unwrap_or(err.trim())
        .trim()
        .to_owned()
}

fn assert_matches_oracle(tag: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixture(&format!("{tag}-ref"));
    let ours = fixture(&format!("{tag}-ours"));
    let expected = oracle(&reference.db, sql).map_err(|e| core_error(&e));
    let actual = run(&ours.db, sql).map_err(|e| core_error(&e));
    let normalize = |r: Result<String, String>| match r {
        Ok(out) => format!("ok:{out}"),
        Err(err) => format!("err:{err}"),
    };
    assert_eq!(normalize(actual), normalize(expected), "sql:\n{sql}");
}

#[test]
fn view_column_list_too_few_names() {
    // SQLite accepts the CREATE but rejects expansion when queried.
    assert_matches_oracle(
        "too-few",
        "CREATE VIEW v(a) AS SELECT 1,2; SELECT * FROM v;",
    );
}

#[test]
fn view_column_list_too_many_names() {
    assert_matches_oracle(
        "too-many",
        "CREATE VIEW v(a,b,c) AS SELECT 1,2; SELECT * FROM v;",
    );
}

#[test]
fn view_column_list_matches() {
    assert_matches_oracle(
        "match",
        "CREATE VIEW v(a,b) AS SELECT 1 AS x, 2 AS y; SELECT * FROM v; SELECT a, b FROM v;",
    );
}
