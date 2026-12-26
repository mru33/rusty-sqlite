//! Differential test: `string_agg(x, sep)` inside grouped expressions must
//! match oracle sqlite3.
//!
//! The vectorized grouped-query path rewrites aggregate calls to synthetic
//! columns. Its substitution must recognize `string_agg(x, sep)` the same way
//! as `group_concat(x, sep)`.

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

fn setup() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-grouped-string-agg-vector-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);

    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(g, x); INSERT INTO t VALUES(1,'a'); INSERT INTO t VALUES(1,'b'); INSERT INTO t VALUES(2,'c');")
        .status()
        .expect("failed to create the fixture database");
    assert!(status.success(), "oracle failed to create fixture db");

    db
}

#[test]
fn string_agg_in_grouped_expression_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} is not available");
        return;
    }

    let db = setup();
    let sql = "SELECT g, upper(string_agg(x, ',')) FROM t GROUP BY g ORDER BY g;";

    let oracle_result = oracle(&db, sql).unwrap();
    let our_result = ours(&db, sql).unwrap();

    assert_eq!(
        our_result.trim_end(), oracle_result.trim_end(),
        "string_agg(x, sep) inside grouped expression differs from oracle\noracle: {oracle_result:?}\nours:   {our_result:?}"
    );
}
