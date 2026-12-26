use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-batch-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

fn run_oracle(sql: &str) -> (String, i32) {
    let out = Command::new("./no rust/sqlite3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("run oracle");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn run_ours(sql: &str) -> (String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("run ours");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn assert_oracle_parity(name: &str, sql: &str) {
    let (o_out, o_code) = run_oracle(sql);
    let (r_out, r_code) = run_ours(sql);
    assert_eq!(
        (r_out.trim(), r_code),
        (o_out.trim(), o_code),
        "case={name} sql={sql:?}\noracle stdout={o_out:?} code={o_code}\nours stdout={r_out:?} code={r_code}"
    );
}

#[test]
fn batch_executes_all_statements_in_order() {
    // Multiple statements, including identifiers that look like trigger-body
    // keywords, must execute as separate statements in order.
    assert_oracle_parity(
        "idents",
        "CREATE TABLE t(trigger integer, begin integer); INSERT INTO t VALUES(1,2); SELECT * FROM t;",
    );
}

#[test]
fn batch_stops_on_error_after_prior_side_effects() {
    // Batch execution stops at the first error, but earlier statements have
    // already taken effect (same as sqlite3_exec).
    let dir = temp_dir("stop");
    let db = dir.join("t.db");
    let sql = "CREATE TABLE t(x); INSERT INTO t VALUES(1); INSERT INTO t VALUES(no_such_col); INSERT INTO t VALUES(2);";
    let o = Command::new("./no rust/sqlite3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .arg(&db)
        .arg(sql)
        .output()
        .expect("oracle");
    let o_sel = Command::new("./no rust/sqlite3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .arg(&db)
        .arg("SELECT * FROM t;")
        .output()
        .expect("oracle select");
    let _ = fs::remove_file(&db);

    let r = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .arg(sql)
        .output()
        .expect("ours");
    let r_sel = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .arg("SELECT * FROM t;")
        .output()
        .expect("ours select");

    let o_out = String::from_utf8_lossy(&o_sel.stdout).into_owned();
    let r_out = String::from_utf8_lossy(&r_sel.stdout).into_owned();
    assert_ne!(o.status.code().unwrap_or(-1), 0, "oracle should error");
    assert_ne!(r.status.code().unwrap_or(-1), 0, "ours should error");
    assert_eq!(
        r_out.trim(),
        o_out.trim(),
        "side effects differ: oracle={o_out:?} ours={r_out:?}"
    );
    cleanup(&dir);
}
