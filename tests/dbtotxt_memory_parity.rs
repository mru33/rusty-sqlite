//! Differential test: `.dbtotxt` on `:memory:` should be a no-op, matching the
//! oracle SQLite shell (which only dumps on-disk database files).

use std::{
    path::{Path, PathBuf},
    process::Command,
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(SQLITE3)
}

fn our_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/rusty-sqlite")
}

fn run(bin: &Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()));
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn dbtotxt_memory_is_noop_like_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let (o_ok, o_out, o_err) = run(&sqlite3_bin(), &[":memory:", ".dbtotxt"]);
    let (r_ok, r_out, r_err) = run(&our_bin(), &[":memory:", ".dbtotxt"]);

    assert_eq!(o_ok, r_ok, "exit status differs\noracle stderr: {o_err}\nours stderr: {r_err}");
    assert_eq!(
        r_out, o_out,
        "stdout differs for .dbtotxt on :memory:\nours stdout:\n{r_out}\noracle stdout:\n{o_out}"
    );
    assert_eq!(
        r_err, o_err,
        "stderr differs for .dbtotxt on :memory:\nours stderr:\n{r_err}\noracle stderr:\n{o_err}"
    );
}
