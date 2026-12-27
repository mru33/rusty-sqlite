//! Differential test: SQL input with a leading UTF-8 BOM is accepted,
//! matching oracle `./no rust/sqlite3` (SQLite 3.55.0).

use std::io::Write;
use std::process::{Command, Stdio};

fn run_oracle_stdin(sql_bytes: &[u8]) -> (String, String, i32) {
    let mut child = Command::new("./no rust/sqlite3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oracle");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(sql_bytes)
        .expect("write oracle stdin");
    let out = child.wait_with_output().expect("wait oracle");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn run_ours_stdin(sql_bytes: &[u8]) -> (String, String, i32) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ours");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(sql_bytes)
        .expect("write ours stdin");
    let out = child.wait_with_output().expect("wait ours");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn leading_utf8_bom_before_select_is_accepted() {
    // UTF-8 BOM + SQL
    let sql = b"\xEF\xBB\xBFselect 99;\n";
    let (o_out, o_err, o_code) = run_oracle_stdin(sql);
    let (r_out, r_err, r_code) = run_ours_stdin(sql);
    assert_eq!(
        (r_out.trim(), r_err.trim(), r_code),
        (o_out.trim(), o_err.trim(), o_code),
        "oracle stdout={o_out:?} stderr={o_err:?} code={o_code}\nours stdout={r_out:?} stderr={r_err:?} code={r_code}"
    );
}
