//! `file::memory:` is a URI spelling of an in-memory database, not a file path.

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
    render(&executor::execute_all(&mut pager, sql).unwrap_or_else(|err| {
        panic!("our engine failed: {err}\n{sql}")
    }))
}

struct Fixture {
    dir: PathBuf,
    main: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-attach-uri-memory-name-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    oracle_ok(&main, "CREATE TABLE t(x); INSERT INTO t VALUES (1);");
    Fixture { dir, main }
}

#[test]
fn file_memory_uri_attaches_private_in_memory_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixture("reference");
    let ours = fixture("ours");
    let script = "ATTACH 'file::memory:' AS aux;\n\
         CREATE TABLE aux.t(x);\n\
         INSERT INTO aux.t VALUES (7);\n\
         SELECT * FROM aux.t;\n\
         SELECT name, file FROM pragma_database_list WHERE name='aux';\n";
    let expected = oracle_ok(&reference.main, script);
    let actual = run(&ours.main, script);
    assert_eq!(actual, expected, "script:\n{script}");
}
