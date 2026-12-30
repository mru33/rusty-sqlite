//! Differential test: `.sha3sum --schema` must hash multiple tables as one
//! concatenated `sha3_query()` input, matching the reference shell.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REFERENCE_SHELL: &str = "no rust/sqlite3";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-sha3sum-schema-concat-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(program: &str, db: &Path, input: &str) -> (bool, String, String) {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the process");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child.wait_with_output().expect("failed to wait");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, input: &str) -> (bool, String, String) {
    run(env!("CARGO_BIN_EXE_rusty-sqlite"), db, input)
}

fn run_ref(db: &Path, input: &str) -> (bool, String, String) {
    run(REFERENCE_SHELL, db, input)
}

fn assert_same(db: &Path, commands: &str) {
    let (cli_ok, cli_out, cli_err) = run_cli(db, commands);
    let (ref_ok, ref_out, ref_err) = run_ref(db, commands);
    assert_eq!(
        (cli_ok, &cli_out, &cli_err),
        (ref_ok, &ref_out, &ref_err),
        "different results for {commands:?}"
    );
}

#[test]
fn sha3sum_schema_hashes_concatenated_queries() {
    let dir = temp_dir("basic");
    let db = dir.join("sample.db");
    // Create the database with the reference shell so the stored schema SQL
    // text is identical; this test targets multi-table sha3sum concatenation.
    let (ok, _, err) = run_ref(
        &db,
        "CREATE TABLE t(a);\nINSERT INTO t VALUES(-1),(0),(1),(-9223372036854775808);\n",
    );
    assert!(ok, "reference setup failed: {err}");

    for command in [
        ".sha3sum\n",
        ".sha3sum --schema\n",
        ".sha3sum --sha3-256 --schema\n",
    ] {
        assert_same(&db, command);
    }
}
