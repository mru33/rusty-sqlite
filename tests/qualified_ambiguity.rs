//! Qualified column lookup ambiguity, differential against the reference SQLite CLI.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-qualified-ambiguity-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_script(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).map_err(|e| e.to_string())?;
    match executor::execute_all(&mut pager, sql) {
        Ok(results) => Ok(render(&results)),
        Err(e) => Err(e.to_string()),
    }
}

fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn sqlite3");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .expect("failed to write sql");
    let out = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    (
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    )
}

fn assert_same(name: &str, sql: &str) {
    assert!(oracle_available(), "oracle sqlite3 not found at {SQLITE3}");
    let dir = temp_dir(name);
    let ours = ours_script(&dir.join("ours.db"), sql);
    let (ref_out, ref_err) = sqlite3_stdin(&dir.join("ref.db"), sql);
    let ref_result = if ref_err.is_empty() {
        Ok(ref_out)
    } else {
        Err(ref_err)
    };

    match (&ours, &ref_result) {
        (Ok(o), Ok(r)) => assert_eq!(o, r, "output mismatch\nsql:\n{sql}"),
        (Err(o), Err(r)) => {
            assert!(
                r.contains("ambiguous column name") && o.to_lowercase().contains("ambiguous"),
                "error mismatch\nours: {o}\nref: {r}\nsql:\n{sql}"
            );
        }
        _ => panic!("ok/err mismatch\nours: {ours:?}\nref: {ref_result:?}\nsql:\n{sql}"),
    }
}

#[test]
fn qualified_same_named_sources_is_ambiguous() {
    assert_same("ambiguous", "create table t(x);\nselect t.x from t, t;\n");
}

#[test]
fn qualified_distinct_alias_not_ambiguous() {
    assert_same(
        "distinct-alias",
        "create table t(x);\ncreate table t2(x);\ninsert into t values(1);\ninsert into t2 values(2);\nselect t.x from t, t as t2;\n",
    );
}
