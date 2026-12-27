//! Differential CLI parity: `.headers on` with an empty result.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn run_stdout(cmd: &mut Command, input: &str) -> String {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("wait failed");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn headers_on_empty_result_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-cli-headers-empty-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("t.db");
    let _ = std::fs::remove_file(&db);

    // Prepare schema with the oracle so both tools read the same db.
    let setup = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(a,b);")
        .output()
        .expect("oracle setup");
    assert!(setup.status.success());

    for mode in ["list", "csv", "tabs", "quote"] {
        let input = format!(".headers on\n.mode {mode}\nSELECT * FROM t;\n");
        let ours = run_stdout(
            Command::new(env!("CARGO_BIN_EXE_rusty-sqlite")).arg(&db),
            &input,
        );
        let oracle = run_stdout(Command::new(SQLITE3).arg(&db), &input);
        assert_eq!(ours, oracle, "mode {mode}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
