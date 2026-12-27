//! Differential test: `.expert` must suggest indexes for DELETE/UPDATE
//! WHERE clauses, not only SELECTs.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const SQLITE3: &str = "no rust/sqlite3";
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-expert-dml-{name}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn run_expert(bin: &str, db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(bin)
        .arg(db)
        .arg(".expert")
        .arg(sql)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {bin}: {e}"));
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn setup_db() -> PathBuf {
    let db = setup("basic");
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t1(a,b,c);")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "failed to create the fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    db
}

const CASES: &[&str] = &[
    "DELETE FROM t1 WHERE a=?",
    "UPDATE t1 SET b=1 WHERE a=?",
    "DELETE FROM t1 WHERE a=? AND b=?",
    "UPDATE t1 SET c=1 WHERE b=? AND a=?",
];

#[test]
fn expert_suggests_indexes_for_dml_where() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_db();
    for &sql in CASES {
        let oracle = run_expert(SQLITE3, &db, sql).expect("oracle .expert failed");
        let ours = run_expert(OURS, &db, sql).unwrap_or_else(|e| panic!("ours failed for {sql}: {e}"));
        assert_eq!(
            ours, oracle,
            "expert output mismatch for: {sql}\n--- ours ---\n{ours}\n--- oracle ---\n{oracle}"
        );
    }
}
