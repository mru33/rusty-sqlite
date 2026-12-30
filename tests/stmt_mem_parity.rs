//! Differential parity: `sqlite_stmt.mem` is non-zero for the running statement.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn run_program(program: &str, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, sql: &str) -> (bool, String, String) {
    run_program(
        env!("CARGO_BIN_EXE_rusty-sqlite"),
        &[&db.to_string_lossy(), sql],
    )
}

fn run_oracle(db: &Path, sql: &str) -> (bool, String, String) {
    run_program("no rust/sqlite3", &[&db.to_string_lossy(), sql])
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-stmt-mem-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

#[test]
fn sqlite_stmt_mem_is_nonzero_like_oracle() {
    // Use a file-backed DB path style consistent with existing differential
    // tests; the query itself is in-memory in effect but exercises the CLI.
    let db = temp_db("mem");
    let query = "SELECT mem > 0 FROM sqlite_stmt;";
    let (ours_ok, ours_out, ours_err) = run_cli(&db, query);
    let (oracle_ok, oracle_out, oracle_err) = run_oracle(&db, query);
    assert!(ours_ok, "{query}: {ours_err}");
    assert!(oracle_ok, "{query}: {oracle_err}");
    assert_eq!(ours_out, oracle_out, "{query}");
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
