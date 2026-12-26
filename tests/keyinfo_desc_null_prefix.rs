//! Differential test: DESC index ordering with NULLs and prefix probes.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{
        pager::Pager,
        record::Value,
    },
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-keyinfo-desc-null-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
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

fn select(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).unwrap();
    render(&executor::execute(&mut pager, sql).unwrap().rows)
}

fn assert_matches_oracle(db: &Path, sql: &str) {
    let expected = sqlite3(db, sql);
    assert_eq!(select(db, sql), expected.trim_end(), "query: {sql}");
}

#[test]
fn desc_index_nulls_and_prefix_ranges_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("desc-null");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a, b);\
         CREATE INDEX i ON t(a DESC, b DESC);\
         INSERT INTO t VALUES (NULL, 1), (NULL, NULL), (1, NULL), (1, 2), (1, 1), (2, 3), (2, NULL);",
    );

    for sql in [
        "SELECT rowid, a, b FROM t ORDER BY a DESC, b DESC, rowid;",
        "SELECT rowid, a, b FROM t WHERE a IS NULL ORDER BY rowid;",
        "SELECT rowid, a, b FROM t WHERE a = 1 ORDER BY rowid;",
        "SELECT rowid, a, b FROM t WHERE a = 1 AND b IS NULL ORDER BY rowid;",
        "SELECT rowid, a, b FROM t WHERE a = 1 AND b = 2 ORDER BY rowid;",
        "SELECT rowid, a, b FROM t WHERE a IS NULL AND b IS NULL ORDER BY rowid;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
