//! Differential test: PRAGMA `module_list` preserves registration/internal order,
//! not alphabetical order. Oracle returns `generate_series` before `bytecode`
//! even though `bytecode` sorts first alphabetically.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn ours_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rusty-sqlite"))
}

fn run(bin: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(bin)
        .args([":memory:", sql])
        .output()
        .expect("failed to run binary");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("output is not UTF-8"))
    } else {
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        let out = String::from_utf8_lossy(&output.stdout).into_owned();
        Err(format!("{err}{out}"))
    }
}

fn names(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn index_of(names: &[String], needle: &str) -> Option<usize> {
    names.iter().position(|name| name == needle)
}

#[test]
fn pragma_module_list_order_matches_oracle_for_non_alpha_pair() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let sql = "SELECT name FROM pragma_module_list;";
    let oracle = run(Path::new(SQLITE3), sql).expect("oracle should run");
    let ours = run(&ours_bin(), sql).expect("our binary should run");

    let oracle_names = names(&oracle);
    let our_names = names(&ours);

    let oracle_gs = index_of(&oracle_names, "generate_series")
        .expect("oracle should list generate_series");
    let oracle_bc = index_of(&oracle_names, "bytecode").expect("oracle should list bytecode");
    assert!(
        oracle_gs < oracle_bc,
        "test precondition: oracle should list generate_series before bytecode, got: {oracle_names:?}"
    );

    let our_gs = index_of(&our_names, "generate_series")
        .expect("our engine should list generate_series");
    let our_bc = index_of(&our_names, "bytecode").expect("our engine should list bytecode");
    assert!(
        our_gs < our_bc,
        "pragma_module_list order mismatch: expected generate_series before bytecode like oracle\n  oracle: {oracle_names:?}\n  ours:   {our_names:?}"
    );
}
