//! Differential test: ALTER TABLE RENAME COLUMN preserves quoting of
//! identifier references in trigger SQL (oracle: ./no rust/sqlite3, 3.55.0).

use std::process::Command;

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

#[test]
fn rename_preserves_quoted_new_old_refs_in_trigger() {
    let sql = r#"CREATE TABLE t(a,b); CREATE TRIGGER tr AFTER UPDATE ON t BEGIN INSERT INTO t VALUES(NEW."a", OLD."b"); END; ALTER TABLE t RENAME COLUMN a TO c; SELECT sql FROM sqlite_master WHERE type='trigger';"#;
    let (o_out, o_code) = run_oracle(sql);
    let (r_out, r_code) = run_ours(sql);
    assert_eq!(
        (r_out.trim(), r_code),
        (o_out.trim(), o_code),
        "sql={sql:?}\noracle stdout={o_out:?} code={o_code}\nours stdout={r_out:?} code={r_code}"
    );
}
