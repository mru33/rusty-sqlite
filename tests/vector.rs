//! Differential test for the `RUSTY_VECTOR` switch: the same corpus runs
//! through the CLI with the vectorized path on and off, and the outputs must
//! match.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-vector-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("vector.db");
    let _ = std::fs::remove_file(&db);
    db
}

fn seed(db: &Path) {
    let mut pager = Pager::open_or_create(db).unwrap();
    executor::execute_all(
        &mut pager,
        "CREATE TABLE t(a INTEGER, b TEXT COLLATE NOCASE, c REAL);\
         INSERT INTO t VALUES\
             (1, 'Hello', 1.5), (2, 'world', -2.25), (3, NULL, NULL),\
             (4, 'hello', 3.75), (5, 'a', 0), (NULL, 'b', NULL), (1, 'dup', 2.0);",
    )
    .unwrap();
}

fn run(db: &Path, vector: &str, sql: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .env("RUSTY_VECTOR", vector)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the CLI");
    assert!(
        output.status.success(),
        "CLI failed for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn vector_and_scalar_cli_outputs_match() {
    let db = temp_db();
    seed(&db);
    let corpus = [
        "SELECT * FROM t",
        "SELECT a, b FROM t WHERE a > 1",
        "SELECT a + 1 FROM t WHERE a BETWEEN 1 AND 3",
        "SELECT b FROM t WHERE b LIKE 'h%'",
        "SELECT a FROM t WHERE a IN (1, 3)",
        "SELECT a FROM t WHERE a IS NULL",
        "SELECT count(*) FROM t",
        "SELECT count(*), sum(a), avg(a), min(b), max(b) FROM t",
        "SELECT a % 2, count(*), sum(a) FROM t GROUP BY a % 2",
        "SELECT b, count(*) FROM t GROUP BY b",
        "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1",
        "SELECT sum(a) FROM t HAVING sum(a) > 5",
        "SELECT a FROM t GROUP BY a",
        "SELECT count(*) FROM t WHERE a > 100",
        "SELECT a, count(*) FROM t WHERE a > 100 GROUP BY a",
        "SELECT a, b FROM t WHERE c > 1 OR b IS NULL",
        "SELECT lower(b) FROM t WHERE a = 1",
        // These are outside the fast path; the switch must not matter.
        "SELECT DISTINCT a FROM t",
        "SELECT a FROM t ORDER BY a",
        "SELECT a FROM t LIMIT 2",
    ];
    for sql in corpus {
        let on = run(&db, "on", sql);
        let off = run(&db, "off", sql);
        assert_eq!(on, off, "output differs for {sql}");
    }
}
