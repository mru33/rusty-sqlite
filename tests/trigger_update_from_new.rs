//! Trigger body `UPDATE ... FROM` must see NEW/OLD references the same way
//! as the reference sqlite3.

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

fn oracle_ok(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if !output.status.success() {
        panic!(
            "reference sqlite3 failed: {}\n{sql}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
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

fn run(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql)
        .unwrap_or_else(|err| panic!("rusty-sqlite failed: {err}\n{sql}"));
    render(&results)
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
        "rusty-sqlite-trigger-update-from-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("main.db");
    oracle_ok(
        &db,
        "CREATE TABLE t(x); CREATE TABLE dst(v); INSERT INTO dst VALUES(0); \
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
           UPDATE dst SET v = s.v FROM (SELECT NEW.x AS v) AS s; \
         END;",
    );
    Fixture { dir, db }
}

#[test]
fn trigger_update_from_sees_new() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let o = fixture("oracle");
    let r = fixture("rusty");

    let sql = "INSERT INTO t VALUES(99); SELECT v FROM dst;";
    assert_eq!(oracle_ok(&o.db, sql), run(&r.db, sql));
}
