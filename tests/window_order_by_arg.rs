//! Differential test: ORDER BY inside a window function's argument list is
//! rejected by SQLite ("may not be used with non-aggregate ...()").
//! Oracle: ./no rust/sqlite3 (3.55.0)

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

fn sqlite3_err(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        !output.status.success(),
        "sqlite3 unexpectedly succeeded for: {sql}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut text = String::from_utf8_lossy(&output.stderr).to_string();
    if text.is_empty() {
        text = String::from_utf8_lossy(&output.stdout).to_string();
    }
    text.trim().to_string()
}

fn ours_err(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => panic!(
            "expected an error for {sql}, got {} rows",
            result.rows.len()
        ),
        Err(err) => err.to_string(),
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-window-order-arg-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("t.db");
    let _ = fs::remove_file(&db);
    db
}

const SETUP: &str = "\
CREATE TABLE t(x TEXT, n INTEGER);
INSERT INTO t VALUES('b',3),('a',1),('c',2);";

#[test]
fn window_function_arg_order_by_rejected_like_oracle() {
    if !oracle_available() {
        return;
    }
    let db = setup("reject");
    let output = Command::new(SQLITE3).arg(&db).arg(SETUP).output().unwrap();
    assert!(
        output.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let cases: &[(&str, &str)] = &[
        (
            "SELECT group_concat(x ORDER BY x) OVER (ORDER BY n) FROM t;",
            "ORDER BY may not be used with non-aggregate group_concat()",
        ),
        (
            "SELECT sum(n ORDER BY n) OVER () FROM t;",
            "ORDER BY may not be used with non-aggregate sum()",
        ),
        (
            "SELECT ntile(1 ORDER BY n) OVER (ORDER BY n) FROM t;",
            "ORDER BY may not be used with non-aggregate ntile()",
        ),
    ];

    for (sql, expected_msg) in cases {
        let oracle = sqlite3_err(&db, sql);
        let mine = ours_err(&db, sql);
        assert!(
            oracle.contains(expected_msg),
            "oracle should reject with expected message: {sql}\noracle: {oracle}"
        );
        assert!(
            mine.contains(expected_msg),
            "ours should reject with expected message: {sql}\nours: {mine}\noracle: {oracle}"
        );
    }
}
