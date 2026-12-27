//! Differential test: ALTER TABLE RENAME COLUMN must not rename CTE column
//! names that merely share a name with the renamed table column. Only
//! references that resolve to the table column are rewritten.
//! (oracle: ./no rust/sqlite3, 3.55.0)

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
fn rename_does_not_rewrite_cte_column_name_list() {
    // The CTE column list names `a` as a CTE output column; that is not a
    // reference to t.a and must survive the rename. The body reference `a`
    // (from t) must be renamed, and the outer reference resolves to the CTE
    // column `a` so it must also survive.
    let sql = r#"CREATE TABLE t(a, b);
CREATE VIEW v AS WITH cte(a) AS (SELECT a FROM t) SELECT a FROM cte;
ALTER TABLE t RENAME a TO z;
SELECT sql FROM sqlite_schema WHERE name='v';"#;
    let (o_out, o_code) = run_oracle(sql);
    let (r_out, r_code) = run_ours(sql);
    assert_eq!(
        (r_out.trim(), r_code),
        (o_out.trim(), o_code),
        "sql={sql:?}\noracle stdout={o_out:?} code={o_code}\nours stdout={r_out:?} code={r_code}"
    );
}
