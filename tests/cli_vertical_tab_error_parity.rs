//! Differential CLI parity for parse-error context lines containing a vertical
//! tab (0x0b). The reference shell folds whitespace in the echoed SQL line via
//! C `isspace`, which includes the vertical tab, while preserving the caret
//! column and the raw byte in the error message.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

fn run_stdin(program: &str, db: &Path, input: &[u8]) -> std::process::Output {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input)
        .expect("failed to write input");
    child.wait_with_output().expect("failed to wait")
}

fn assert_same_stdin(label: &str, input: &[u8]) {
    if !Path::new(REFERENCE_SHELL).exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let ours = run_stdin(cli(), Path::new(":memory:"), input);
    let reference = run_stdin(REFERENCE_SHELL, Path::new(":memory:"), input);
    assert_eq!(
        ours.status.code(),
        reference.status.code(),
        "{label}: exit code differs"
    );
    assert_eq!(
        ours.stdout, reference.stdout,
        "{label}: stdout differs (ours {:?}, reference {:?})",
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&reference.stdout)
    );
    assert_eq!(
        ours.stderr, reference.stderr,
        "{label}: stderr differs (ours {:?}, reference {:?})",
        String::from_utf8_lossy(&ours.stderr),
        String::from_utf8_lossy(&reference.stderr)
    );
}

#[test]
fn vertical_tab_in_error_context_is_echoed_as_space() {
    assert_same_stdin("vertical tab before 1", b"SELECT\x0b1;\n");
}

#[test]
fn vertical_tab_late_in_error_context_keeps_caret_column() {
    assert_same_stdin(
        "vertical tab after long select list",
        b"SELECT 1, 2, 3, 4, 5, 6, 7, 8, 9, 10\x0b;\n",
    );
}
