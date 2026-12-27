//! Differential test: `.dbtotxt` on an in-memory database should dump the
//! database (named `unk.db`) like the oracle, not fail silently.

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
fn dbtotxt_memory_uses_unk_db_name() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    let args = [
        ":memory:",
        "create table t(x); insert into t values(1);",
        ".dbtotxt",
    ];

    let (o_ok, o_out, o_err) = run(&sqlite3_bin(), &args);
    let (r_ok, r_out, r_err) = run(&our_bin(), &args);

    assert!(o_ok, "oracle should succeed: stdout={o_out}\nstderr={o_err}");
    assert!(r_ok, "our .dbtotxt on :memory: should succeed like oracle: stdout={r_out}\nstderr={r_err}");

    // Oracle names in-memory dumps `unk.db`; we must match.
    let o_first = o_out.lines().next().unwrap_or("");
    let r_first = r_out.lines().next().unwrap_or("");
    assert!(
        o_first.contains("filename unk.db"),
        "oracle first line should name unk.db: {o_first}"
    );
    assert!(
        r_first.contains("filename unk.db"),
        "our first line should name unk.db like oracle: {r_first}\noracle: {o_first}"
    );

    let o_last = o_out.lines().last().unwrap_or("");
    let r_last = r_out.lines().last().unwrap_or("");
    assert_eq!(o_last, "| end unk.db", "oracle should end with unk.db: {o_last}");
    assert_eq!(r_last, o_last, "our end line should match oracle: ours={r_last} oracle={o_last}");

    // Both should actually dump page content, not just headers.
    assert!(o_out.contains("| page 1 offset 0"), "oracle should dump page 1");
    assert!(r_out.contains("| page 1 offset 0"), "our output should dump page 1 like oracle");
}
