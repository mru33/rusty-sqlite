//! Differential test: `.check --regexp` must recognize `\d` as a digit class.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const SQLITE3: &str = "no rust/sqlite3";

fn run_ref(db: &Path, input: &str) -> (bool, String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child
        .wait_with_output()
        .expect("failed to wait for the reference sqlite3");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, input: &str) -> (bool, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the CLI");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child.wait_with_output().expect("failed to wait for the CLI");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-cli-regex-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn check_regexp_recognizes_digit_escape() {
    let dir = temp_dir("digit");
    let db_ref = dir.join("ref.db");
    let db_cli = dir.join("cli.db");
    let _ = std::fs::remove_file(&db_ref);
    let _ = std::fs::remove_file(&db_cli);

    let input = ".testcase t1\nSELECT 'abc123';\n.check --regexp 'abc\\d+'\n";
    let (ref_ok, ref_out, ref_err) = run_ref(&db_ref, input);
    let (cli_ok, cli_out, cli_err) = run_cli(&db_cli, input);

    assert_eq!(
        ref_ok, cli_ok,
        "exit mismatch\nref stdout: {ref_out}\nref stderr: {ref_err}\ncli stdout: {cli_out}\ncli stderr: {cli_err}"
    );
    assert_eq!(
        ref_out, cli_out,
        "stdout mismatch\nref stderr: {ref_err}\ncli stderr: {cli_err}"
    );
}
