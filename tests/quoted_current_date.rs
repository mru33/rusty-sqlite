//! Quoted "`current_date/time/timestamp`" must not be treated as the keyword
//! function in token-slice parsed contexts (e.g. DEFAULT expressions).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> std::process::Output {
    Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3")
}

fn oracle_out(db: &Path, sql: &str) -> (bool, String, String) {
    let out = sqlite3(db, sql);
    (
        out.status.success(),
        String::from_utf8(out.stdout).expect("utf8"),
        String::from_utf8(out.stderr).expect("utf8"),
    )
}

fn ours_out(db: &Path, sql: &str) -> (bool, String) {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => {
            let text = result
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(rusty_sqlite::storage::record::Value::to_cli_string)
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
                .join("\n");
            (true, text)
        }
        Err(e) => (false, e.to_string()),
    }
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-quoted-current-date-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("t.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn quoted_current_date_as_expression_still_errors_like_oracle() {
    assert!(oracle_available(), "reference sqlite3 not found");

    let o_db = setup("oracle-select");
    let (o_ok, _o_stdout, o_stderr) = oracle_out(&o_db, "select \"current_date\";");
    assert!(
        !o_ok,
        "oracle should reject quoted current_date as unknown column"
    );

    let r_db = setup("rust-select");
    let (r_ok, r_err) = ours_out(&r_db, "select \"current_date\";");
    assert!(
        !r_ok,
        "rust should reject quoted current_date as unknown column"
    );
    assert!(
        o_stderr.contains("no such column"),
        "oracle stderr: {o_stderr}"
    );
    assert!(
        r_err.to_ascii_lowercase().contains("no such column"),
        "rust err: {r_err}"
    );
}
