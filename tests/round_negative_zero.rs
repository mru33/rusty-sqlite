use std::path::{Path, PathBuf};
use std::process::Command;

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
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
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
        "rusty-sqlite-round-negzero-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("failed to create temp dir");
    dir.join("test.db")
}

fn cleanup(db: &Path) {
    let _ = std::fs::remove_file(db);
    let _ = std::fs::remove_file(db.with_extension("db-journal"));
    let _ = std::fs::remove_file(db.with_extension("db-wal"));
}

fn assert_match(name: &str, sql: &str) {
    let db = setup(name);
    cleanup(&db);
    let o = oracle(&db, sql).unwrap_or_else(|e| format!("ERR:{e}"));
    cleanup(&db);
    let r = ours(&db, sql).unwrap_or_else(|e| format!("ERR:{e}"));
    cleanup(&db);
    assert_eq!(r.trim_end(), o.trim_end(), "mismatch for: {sql}");
}

#[test]
fn round_negative_zero_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }
    // round() must not return negative zero; sqlite returns +0.0.
    // Differential (CLI-visible) cases:
    assert_match(
        "negzero",
        "SELECT round(-0.0), round(-0.4), round(-0.4999), round(-0.0, 2), round(-0.001, 2);",
    );

    // The -0.0 sign is not visible via to_cli_string(), so also check the
    // actual Value to ensure we don't produce negative zero (unlike oracle).
    let db = setup("negzero-sign");
    cleanup(&db);
    let mut pager = Pager::open_or_create(&db).expect("failed to open the database");
    let result = executor::execute(
        &mut pager,
        "SELECT round(-0.0), round(-0.4), round(-0.001, 2);",
    )
    .expect("execute failed");
    cleanup(&db);
    for (i, v) in result.rows[0].iter().enumerate() {
        match v {
            Value::Real(f) => {
                assert_eq!(*f, 0.0, "column {i} should be 0.0");
                assert!(
                    !f.is_sign_negative(),
                    "column {i} returned negative zero: {f:?} (sign negative)"
                );
            }
            other => panic!("column {i} expected Real(0.0), got {other:?}"),
        }
    }
}
