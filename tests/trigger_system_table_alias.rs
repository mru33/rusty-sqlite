//! Triggers must not be creatable on schema-table aliases such as
//! `sqlite_temp_master` / `sqlite_temp_schema`. The error must match the
//! oracle, not degrade to "no such table".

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

fn oracle_error(db: &Path, sql: &str) -> String {
    let stderr = oracle(db, sql).expect_err("the reference engine unexpectedly succeeded");
    let line = stderr
        .lines()
        .find(|line| line.starts_with("Error") || line.starts_with("Parse error"))
        .unwrap_or(&stderr)
        .trim();
    line.find(": ").map_or_else(
        || line.to_owned(),
        |colon| line[colon + 2..].trim().to_owned(),
    )
}

fn run_error(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .expect_err("engine unexpectedly succeeded")
        .to_string()
}

struct Fx {
    dir: PathBuf,
    main: PathBuf,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fx(tag: &str) -> Fx {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-trigger-system-alias-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    // Seed via oracle so both sides start from an identical file.
    let output = Command::new(SQLITE3)
        .arg(&main)
        .arg("CREATE TABLE t(x);")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(output.status.success());
    Fx { dir, main }
}

fn assert_error_matches(tag: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let f = fx(tag);
    let oracle = oracle_error(&f.main, sql);
    let mine = run_error(&f.main, sql);
    assert_eq!(mine, oracle, "sql: {sql}");
}

#[test]
fn create_trigger_on_sqlite_temp_master_is_system_table_error() {
    assert_error_matches(
        "temp-master",
        "CREATE TRIGGER tr AFTER INSERT ON sqlite_temp_master BEGIN SELECT 1; END;",
    );
}

#[test]
fn create_trigger_on_sqlite_temp_schema_is_system_table_error() {
    assert_error_matches(
        "temp-schema",
        "CREATE TRIGGER tr AFTER INSERT ON sqlite_temp_schema BEGIN SELECT 1; END;",
    );
}

#[test]
fn create_temp_trigger_on_sqlite_temp_master_is_system_table_error() {
    assert_error_matches(
        "temp-trig-temp-master",
        "CREATE TEMP TRIGGER tr AFTER INSERT ON sqlite_temp_master BEGIN SELECT 1; END;",
    );
}

#[test]
fn create_temp_trigger_on_sqlite_master_is_system_table_error() {
    assert_error_matches(
        "temp-trig-master",
        "CREATE TEMP TRIGGER tr AFTER INSERT ON sqlite_master BEGIN SELECT 1; END;",
    );
}
