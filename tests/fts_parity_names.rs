//! Differential parity checks for FTS function/module name availability.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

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

fn sqlite3_ok(db: &Path, sql: &str) -> String {
    let output = sqlite3(db, sql);
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_err(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(_) => panic!("expected error for SQL: {sql}"),
        Err(err) => err.to_string(),
    }
}

fn setup(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = PathBuf::from("target").join("tests").join("fts_parity_names");
    fs::create_dir_all(&dir).expect("failed to create the temp test directory");
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{name}-{id}.db"));
    let _ = fs::remove_file(&path);
    path
}

#[test]
fn function_list_exposes_missing_fts_names() {
    let db = setup("function-list");
    let names = [
        "bm25",
        "fts3_tokenizer",
        "fts5",
        "fts5_get_locale",
        "fts5_insttoken",
        "fts5_locale",
        "fts5_source_id",
        "highlight",
        "matchinfo",
        "offsets",
        "snippet",
    ];
    let mut pager = Pager::open_or_create(&db).expect("open");
    for name in names {
        let sql = format!("SELECT count(*) FROM pragma_function_list WHERE name = '{name}';");
        let result = executor::execute(&mut pager, &sql).expect("query");
        let count = match result.rows[0][0] {
            Value::Integer(n) => n,
            ref other => panic!("unexpected count for {name}: {other:?}"),
        };
        assert!(count > 0, "missing function name in function_list: {name}");
    }
}

#[test]
fn module_list_exposes_fts3tokenize_and_fts4aux() {
    let db = setup("module-list");
    let mut pager = Pager::open_or_create(&db).expect("open");
    for name in ["fts3tokenize", "fts4aux"] {
        let sql = format!("SELECT count(*) FROM pragma_module_list WHERE name = '{name}';");
        let result = executor::execute(&mut pager, &sql).expect("query");
        let count = match result.rows[0][0] {
            Value::Integer(n) => n,
            ref other => panic!("unexpected count for {name}: {other:?}"),
        };
        assert!(count > 0, "missing module name in module_list: {name}");
    }
}

#[test]
fn fts_aux_functions_report_context_error_like_oracle() {
    if !oracle_available() {
        return;
    }
    let db_oracle = setup("context-error-oracle");
    let oracle = sqlite3(&db_oracle, "SELECT bm25('x');");
    assert!(!oracle.status.success());
    let oracle_err = String::from_utf8_lossy(&oracle.stderr);
    assert!(
        oracle_err.contains("unable to use function bm25 in the requested context"),
        "unexpected oracle error: {oracle_err}"
    );

    let db = setup("context-error-ours");
    let err = ours_err(&db, "SELECT bm25('x');");
    assert!(
        err.contains("unable to use function bm25 in the requested context"),
        "unexpected error: {err}"
    );
}

#[test]
fn fts3_tokenizer_simple_lookup_matches_oracle() {
    if !oracle_available() {
        return;
    }
    let db_oracle = setup("fts3-tokenizer-oracle");
    let oracle = sqlite3_ok(&db_oracle, "SELECT fts3_tokenizer('simple') IS NULL;");

    let db = setup("fts3-tokenizer-ours");
    let mine = ours(&db, "SELECT fts3_tokenizer('simple') IS NULL;");
    assert_eq!(mine, oracle.trim(), "fts3_tokenizer(simple) mismatch");
}

#[test]
fn fts3tokenize_virtual_table_tokenizes_like_oracle() {
    if !oracle_available() {
        return;
    }
    let db_oracle = setup("fts3tokenize-vtab-oracle");
    let setup_sql = "CREATE VIRTUAL TABLE t USING fts3tokenize('simple');";
    let query_sql = "SELECT token, start, \"end\", position FROM t WHERE input='hello world';";
    let oracle = sqlite3_ok(&db_oracle, &format!("{setup_sql}\n{query_sql}"));

    let db = setup("fts3tokenize-vtab-ours");
    let mut pager = Pager::open_or_create(&db).expect("open");
    executor::execute(&mut pager, setup_sql).expect("create vtab");
    let result = executor::execute(&mut pager, query_sql).expect("query");
    let mine = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(mine, oracle.trim(), "fts3tokenize mismatch");
}
