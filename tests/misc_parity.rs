//! Oracle-backed tests for small SQLite parity gaps: name resolution and
//! scope, PRAGMA introspection and CLI completion.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-misc-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("misc.db");
    let _ = fs::remove_file(&db);
    db
}

fn render_row(row: &[Value]) -> String {
    row.iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() && output.stderr.is_empty() {
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let line = stderr.lines().next().unwrap_or("").to_owned();
        Err(line
            .split_once(": ")
            .map_or(line.clone(), |(_, rest)| rest.to_owned()))
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).map_err(|error| error.to_string())?;
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| render_row(row))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Runs `statements` against a fresh pair of databases and compares every
/// statement's outcome, then compares each query's output.
fn compare_script(name: &str, statements: &[&str], queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup(&format!("{name}_ref"));
    let ours_db = setup(&format!("{name}_ours"));
    Pager::open_or_create(&ours_db).expect("failed to create the database");
    let _ = oracle(&reference, "SELECT 1");
    let mut failures = Vec::new();
    for statement in statements {
        let expected = oracle(&reference, statement);
        let actual = ours(&ours_db, statement);
        if expected != actual {
            failures.push(format!(
                "statement: {statement}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    for query in queries {
        let expected = oracle(&reference, query);
        let actual = ours(&ours_db, query);
        if expected != actual {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "misc parity mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn qualified_lookup_requires_a_unique_match() {
    compare_script(
        "qualified",
        &["CREATE TABLE t(a, b)", "INSERT INTO t VALUES(1, 2)"],
        &[
            "SELECT t.a FROM t, t",
            "SELECT t.b FROM t, t",
            "SELECT t.rowid FROM t, t",
            "SELECT t.a FROM (SELECT 1 AS a) AS t JOIN (SELECT 2 AS a) AS t",
            "SELECT t.b FROM (SELECT 1 AS b) AS t JOIN (SELECT 2 AS a) AS t",
            "SELECT t.rowid FROM t JOIN (SELECT 2 AS a) AS t",
            "SELECT t.b FROM t, t AS u",
        ],
    );
}

#[test]
fn rowid_pseudo_column_has_integer_affinity() {
    compare_script(
        "rowid_affinity",
        &[
            "CREATE TABLE t(a)",
            "INSERT INTO t VALUES('one'),('two'),('three')",
        ],
        &[
            "SELECT rowid FROM t WHERE rowid = '1'",
            "SELECT rowid FROM t WHERE rowid = '01'",
            "SELECT rowid FROM t WHERE rowid IN ('1', '3')",
            "SELECT rowid = '2' FROM t ORDER BY rowid",
            "SELECT rowid FROM t WHERE rowid > '1' ORDER BY rowid",
            "SELECT _rowid_ FROM t WHERE _rowid_ = '2'",
            "SELECT oid FROM t WHERE oid = '3'",
            "SELECT t.rowid FROM t WHERE t.rowid = '1'",
            "SELECT rowid, a FROM t WHERE rowid < '2.5' ORDER BY rowid",
        ],
    );
}

#[test]
fn view_bodies_resolve_independently_of_the_enclosing_scope() {
    compare_script(
        "view_scope",
        &[
            "CREATE TABLE t(a)",
            "INSERT INTO t VALUES(1)",
            "CREATE VIEW v1 AS SELECT a + z FROM t",
            "CREATE VIEW v2 AS SELECT a FROM t WHERE a = z",
            "CREATE VIEW v3 AS SELECT a AS z FROM t",
        ],
        &[
            "SELECT (SELECT * FROM v1) FROM (SELECT 42 AS z)",
            "SELECT (SELECT * FROM v2) FROM (SELECT 1 AS z)",
            "SELECT (SELECT * FROM v3) FROM (SELECT 42 AS z)",
            // The view body's own alias still resolves.
            "SELECT z FROM v3",
            // A real FROM subquery in the same place is still correlated.
            "SELECT (SELECT * FROM (SELECT z)) FROM (SELECT 42 AS z)",
        ],
    );
}

fn run_combined_ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to create the database");
    let results = executor::execute_all(&mut pager, sql).expect("combined script failed");
    results
        .iter()
        .flat_map(|result| &result.rows)
        .map(|row| render_row(row))
        .collect::<Vec<_>>()
        .join("\n")
}

fn run_combined_oracle(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

fn sorted_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

#[test]
fn table_list_includes_temp_virtual_and_shadow_tables() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("table_list_ref");
    let ours_db = setup("table_list_ours");
    let script = "CREATE TABLE a(x);\
         CREATE VIEW v AS SELECT 1;\
         CREATE VIRTUAL TABLE vt USING rtree(id,minX,maxX);\
         CREATE VIRTUAL TABLE d USING dbstat;\
         CREATE TEMP TABLE tt(y);\
         CREATE TEMP VIEW tv AS SELECT 2;\
         PRAGMA table_list;";
    let expected = run_combined_oracle(&reference, script);
    let actual = run_combined_ours(&ours_db, script);
    assert_eq!(sorted_lines(&actual), sorted_lines(&expected));
    for line in [
        "main|vt|virtual|3|0|0",
        "main|vt_node|shadow|2|0|0",
        "main|d|virtual|12|0|0",
        "temp|tt|table|1|0|0",
        "temp|tv|view|1|0|0",
    ] {
        assert!(
            actual.lines().any(|row| row == line),
            "table_list missing {line}:\n{actual}"
        );
    }
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

#[test]
fn index_list_reports_partial_indexes() {
    compare_script(
        "index_list_partial",
        &[
            "CREATE TABLE t(a, b)",
            "CREATE INDEX i1 ON t(a)",
            "CREATE INDEX i2 ON t(a) WHERE a > 0",
            "CREATE INDEX i3 ON t(b) WHERE a IS NOT NULL AND b <> ''",
        ],
        &[
            "PRAGMA index_list(t)",
            "SELECT name, partial FROM pragma_index_list('t') ORDER BY name",
        ],
    );

    if !oracle_available() {
        return;
    }
    let reference = setup("index_list_temp_ref");
    let ours_db = setup("index_list_temp_ours");
    let script = "CREATE TEMP TABLE tt(x);\
         CREATE INDEX ti ON tt(x) WHERE x = 1;\
         PRAGMA index_list(tt);";
    let expected = run_combined_oracle(&reference, script);
    let actual = run_combined_ours(&ours_db, script);
    assert_eq!(sorted_lines(&actual), sorted_lines(&expected));
    assert_eq!(actual.trim(), "0|ti|0|c|1");
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

fn run_stdin(program: &str, db: &Path, input: &str) -> (bool, String, String) {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for the shell");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn sql_complete_ignores_case_end_inside_a_trigger() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("complete_ref");
    let ours_db = setup("complete_ours");
    let input = "CREATE TABLE t(a);\n\
         CREATE TRIGGER tr AFTER INSERT ON t\n\
         BEGIN\n\
         SELECT CASE WHEN 1 THEN 2 ELSE 3 END;\n\
         SELECT 4;\n\
         END;\n\
         INSERT INTO t VALUES(1);\n\
         SELECT count(*) FROM t;\n\
         SELECT CASE WHEN 1 THEN 2 END;\n";
    let expected = run_stdin(SQLITE3, &reference, input);
    let actual = run_stdin(env!("CARGO_BIN_EXE_rusty-sqlite"), &ours_db, input);
    assert!(expected.0, "reference failed: {}", expected.2);
    assert_eq!(actual.0, expected.0, "stderr: {}", actual.2);
    assert_eq!(actual.1, expected.1, "stderr: {}", actual.2);
    assert_eq!(actual.2, expected.2);
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

#[test]
fn dump_matches_reference_schema_ddl() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("dump_ref");
    let ours_db = setup("dump_ours");
    let script = "CREATE TABLE plain(a, b);\
         INSERT INTO plain VALUES(1, 'x');\
         CREATE TABLE \"odd name\"(x);\
         INSERT INTO \"odd name\" VALUES(2);\
         CREATE VIEW v AS SELECT a FROM plain;\
         CREATE TRIGGER tr AFTER INSERT ON plain BEGIN SELECT 1; END;";
    let seed = run_stdin(
        env!("CARGO_BIN_EXE_rusty-sqlite"),
        &ours_db,
        &format!("{script}\n"),
    );
    assert!(seed.0, "seeding ours failed: {}", seed.2);
    let seed_ref = run_stdin(SQLITE3, &reference, &format!("{script}\n"));
    assert!(seed_ref.0, "seeding reference failed: {}", seed_ref.2);

    let expected = run_stdin(SQLITE3, &reference, ".dump\n");
    let actual = run_stdin(env!("CARGO_BIN_EXE_rusty-sqlite"), &ours_db, ".dump\n");
    assert!(expected.0, "reference dump failed: {}", expected.2);
    assert!(actual.0, "our dump failed: {}", actual.2);
    assert_eq!(actual.1, expected.1);
    assert!(
        actual.1.contains("CREATE TABLE plain(a, b);"),
        "{}",
        actual.1
    );
    assert!(
        actual
            .1
            .contains("CREATE TABLE IF NOT EXISTS \"odd name\"(x);"),
        "{}",
        actual.1
    );
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

#[test]
fn trigger_pseudo_table_error_text_matches_reference() {
    compare_script(
        "trigger_pseudo",
        &[
            "CREATE TABLE t1(a)",
            "CREATE TABLE t2(a)",
            "CREATE TABLE t3(a)",
            "CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN SELECT new.b; END",
            "INSERT INTO t1 VALUES(1)",
            "CREATE TRIGGER tr2 AFTER INSERT ON t2 BEGIN SELECT OLD.c; END",
            "INSERT INTO t2 VALUES(1)",
            "CREATE TRIGGER tr3 AFTER INSERT ON t3 BEGIN SELECT New.d; END",
            "INSERT INTO t3 VALUES(1)",
        ],
        &[],
    );
}

#[test]
fn wrong_argument_counts_report_the_reference_message() {
    compare_script(
        "arity",
        &[],
        &[
            "SELECT abs(1,2)",
            "SELECT abs()",
            "SELECT upper()",
            "SELECT count(1,2)",
            "SELECT sum()",
            "SELECT group_concat()",
            "SELECT coalesce(1)",
            "SELECT ifnull(1)",
            "SELECT ifnull(1,2,3)",
            "SELECT concat()",
            "SELECT instr()",
            "SELECT replace('a')",
            "SELECT likelihood(NULL)",
            "SELECT nosuchfunction(1)",
        ],
    );
}

#[test]
fn conditional_functions_accept_the_reference_arity() {
    compare_script(
        "conditional",
        &[],
        &[
            "SELECT if(1,2,3)",
            "SELECT if(0,2,3)",
            "SELECT if(1,2)",
            "SELECT if(1,2,3,4)",
            "SELECT iif(1,2)",
            "SELECT iif(1,2,3)",
            "SELECT iif(0,2,3)",
            "SELECT iif(1,2,3,4)",
        ],
    );
}
