//! Differential test: ALTER TABLE RENAME COLUMN must rewrite column names
//! in UPSERT ON CONFLICT / DO UPDATE clauses inside trigger bodies.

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
fn rename_column_rewrites_upsert_conflict_in_trigger() {
    let sql = "\
CREATE TABLE t(a INTEGER PRIMARY KEY, b);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN
  INSERT INTO t(a,b) VALUES(1,2) ON CONFLICT(a) DO UPDATE SET b=excluded.b+1 WHERE b>0;
END;
ALTER TABLE t RENAME COLUMN a TO c;
ALTER TABLE t RENAME COLUMN b TO d;
SELECT sql FROM sqlite_master WHERE type='trigger' AND name='tr';
";
    let (o_out, o_code) = run_oracle(sql);
    let (r_out, r_code) = run_ours(sql);
    assert_eq!(
        (r_out.trim(), r_code),
        (o_out.trim(), o_code),
        "oracle stdout={o_out:?} code={o_code}\nours stdout={r_out:?} code={r_code}"
    );
}
