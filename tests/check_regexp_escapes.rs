//! Differential test: `.check --regexp` recognizes `\n` and `\t` escapes
//! in patterns, matching oracle `./no rust/sqlite3`.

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
fn check_regexp_accepts_newline_and_tab_escapes() {
    let script = b"\
.testcase newline
select 'a' || char(10) || 'b';
.check --regexp 'a\\nb'
.testcase tab
select 'a' || char(9) || 'b';
.check --regexp 'a\\tb'
";
    let (o_out, o_err, o_code) = run_oracle_stdin(script);
    let (r_out, r_err, r_code) = run_ours_stdin(script);
    assert_eq!(
        (r_out.trim(), r_err.trim(), r_code),
        (o_out.trim(), o_err.trim(), o_code),
        "oracle stdout={o_out:?} stderr={o_err:?} code={o_code}\nours stdout={r_out:?} stderr={r_err:?} code={r_code}"
    );
}
