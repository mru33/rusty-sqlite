//! Differential test: select aliases inside subqueries must still resolve when
//! the subquery FROM contains sources whose columns are not statically known
//! (table-valued functions, joins).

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
        "rusty-sqlite-subq-alias-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sqlite3_stdin(db: &Path, sql: &str) -> (String, String) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    (
        String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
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
    let mut pager = Pager::open_or_create(db).map_err(|error| error.to_string())?;
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|error| error.to_string())
}

fn check_script(dir: &Path, name: &str, sql: &str, failures: &mut Vec<String>) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let case = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (expected, stderr) = sqlite3_stdin(&dir.join(format!("ref-{name}-{case}.db")), sql);
    let actual = ours_script(&dir.join(format!("ours-{name}-{case}.db")), sql);
    match (stderr.trim().is_empty(), actual) {
        (true, Ok(actual)) => {
            if actual.trim_end() != expected.trim_end() {
                failures.push(format!(
                    "{name}: {sql}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
                ));
            }
        }
        (false, Err(_)) => {}
        (true, Err(error)) => {
            failures.push(format!("{name}: {sql}\n  ours failed: {error}"));
        }
        (false, Ok(actual)) => {
            failures.push(format!(
                "{name}: {sql}\n  ours:   {actual:?}\n  sqlite error: {}",
                stderr.trim_end()
            ));
        }
    }
}

#[test]
fn select_aliases_resolve_through_table_valued_functions_and_joins() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} is not available");
        return;
    }
    let dir = temp_dir("tvf-join");
    let mut failures = Vec::new();

    // Table-valued function in the subquery FROM should not prevent outer
    // alias resolution inside that subquery.
    check_script(
        &dir,
        "pragma_table_info",
        "CREATE TABLE t(a);\nINSERT INTO t VALUES(1);\nSELECT a+0 AS x FROM t WHERE (SELECT x FROM pragma_table_info('t') LIMIT 1) IS NOT NULL;\n",
        &mut failures,
    );
    check_script(
        &dir,
        "pragma_table_info_name",
        "CREATE TABLE t(a);\nINSERT INTO t VALUES(1);\nSELECT a+0 AS x FROM t WHERE x = (SELECT 1 FROM pragma_table_info('t') WHERE name='a' AND x=1);\n",
        &mut failures,
    );

    // A join in the subquery FROM reuses the outer table name and must not
    // skip outer alias substitution.
    check_script(
        &dir,
        "join_reuses_outer_table",
        "CREATE TABLE t(a);\nCREATE TABLE s(b);\nINSERT INTO t VALUES(1),(2);\nINSERT INTO s VALUES(1);\nSELECT a+0 AS x FROM t WHERE (SELECT x FROM t JOIN s ON t.a = s.b);\n",
        &mut failures,
    );
    check_script(
        &dir,
        "join_reuses_outer_table_order",
        "CREATE TABLE t(a);\nCREATE TABLE s(b);\nINSERT INTO t VALUES(2),(1);\nINSERT INTO s VALUES(1),(2);\nSELECT a+0 AS x FROM t ORDER BY (SELECT x FROM t AS t2 JOIN s ON s.b = t2.a WHERE t2.a = t.a LIMIT 1);\n",
        &mut failures,
    );

    let _ = fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
