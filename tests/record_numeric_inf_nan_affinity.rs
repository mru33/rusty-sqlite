//! Differential test: NUMERIC column affinity must not treat signed
//! inf/nan/infinity text tokens as numbers (Rust's f64 parser accepts
//! them, but SQLite does not). Numeric overflow like 1e309 must still
//! become a real Infinity.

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
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-record-affinity-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

const SCHEMA: &str = "\
    CREATE TABLE t(a NUMERIC);\
    INSERT INTO t VALUES('-inf');\
    INSERT INTO t VALUES('+inf');\
    INSERT INTO t VALUES('-infinity');\
    INSERT INTO t VALUES('+infinity');\
    INSERT INTO t VALUES('-nan');\
    INSERT INTO t VALUES('+nan');\
    INSERT INTO t VALUES('-NaN');\
    INSERT INTO t VALUES('+Infinity');\
    INSERT INTO t VALUES('1e309');\
    INSERT INTO t VALUES('-1e309');\
    INSERT INTO t VALUES('9e999');\
    INSERT INTO t VALUES('1e-999');";

#[test]
fn numeric_affinity_inf_nan_tokens_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("inf-nan");
    let schema = Command::new(SQLITE3)
        .arg(&db)
        .arg(SCHEMA)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        schema.status.success(),
        "failed to create the fixture: {}",
        String::from_utf8_lossy(&schema.stderr)
    );

    let sql = "SELECT typeof(a), CAST(a AS TEXT) FROM t ORDER BY rowid";
    let oracle = oracle(&db, sql).unwrap();
    let ours = ours(&db, sql).unwrap();
    assert_eq!(ours.trim_end(), oracle.trim_end(), "sql={sql}");
}
