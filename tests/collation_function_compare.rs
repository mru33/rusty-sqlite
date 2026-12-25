//! Scalar function comparisons must respect argument collations.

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
        "rusty-sqlite-coll-fn-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

const SCHEMA: &str = "\
    CREATE TABLE t(a TEXT COLLATE NOCASE, b TEXT COLLATE BINARY);\
    INSERT INTO t VALUES('Apple','Apple');";

#[test]
fn nullif_and_scalar_minmax_respect_collation() {
    if !oracle_available() {
        eprintln!("skipping: oracle {SQLITE3} not found");
        return;
    }
    let db = setup("nullif-minmax");
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg(SCHEMA)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "failed to create fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let cases = [
        "SELECT nullif('A' COLLATE NOCASE, 'a');",
        "SELECT nullif('A', 'a');",
        "SELECT nullif(a, 'apple') FROM t;",
        "SELECT nullif('apple', a) FROM t;",
        "SELECT nullif(a, b) FROM t;",
        "SELECT min('B' COLLATE NOCASE, 'a');",
        "SELECT min('B', 'a');",
        "SELECT max('B' COLLATE NOCASE, 'a');",
        "SELECT min(a, 'apple') FROM t;",
    ];

    for sql in cases {
        let o = oracle(&db, sql).map(|s| s.trim_end().to_owned());
        let r = ours(&db, sql).map(|s| s.trim_end().to_owned());
        assert_eq!(r, o, "mismatch for: {sql}");
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
