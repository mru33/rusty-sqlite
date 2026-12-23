//! ATTACH/DETACH phase 1: multi-database reads.
//!
//! Most cases run the same script through this engine and the reference
//! `sqlite3` and compare their output. Attached databases are read-only in
//! this phase, so a write there is checked against our own refusal instead.

use std::{
    fmt::Write as _,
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

/// Runs `sql` through the reference shell, returning stdout or stderr.
fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn oracle_ok(db: &Path, sql: &str) -> String {
    oracle(db, sql).unwrap_or_else(|err| panic!("reference sqlite3 failed: {err}\n{sql}"))
}

/// The message part of `sqlite3`'s `Error near line N: ...`.
fn oracle_error_message(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find(|line| {
            line.starts_with("Error") || line.starts_with("Parse error") || line.contains("error")
        })
        .unwrap_or(stderr)
        .trim();
    line.find(": ").map_or_else(
        || line.to_owned(),
        |colon| line[colon + 2..].trim().to_owned(),
    )
}

/// Renders query results the way the shell's list mode does.
fn render(results: &[executor::QueryResult]) -> String {
    let mut lines = Vec::new();
    for result in results {
        for row in &result.rows {
            lines.push(
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
    }
    let mut rendered = lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    rendered
}

/// Runs `sql` through this engine, returning the rendered rows or an error.
fn run(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|err| err.to_string())
}

struct Fixtures {
    dir: PathBuf,
    main: PathBuf,
    aux: PathBuf,
    aux2: PathBuf,
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Two databases built by the reference shell.
fn fixtures(tag: &str) -> Fixtures {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-attach-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");
    let aux2 = dir.join("aux2.db");

    oracle_ok(
        &main,
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2); \
         CREATE TABLE only_main(c); INSERT INTO only_main VALUES (5);",
    );
    oracle_ok(
        &aux,
        "CREATE TABLE t(a); INSERT INTO t VALUES (10), (20); \
         CREATE TABLE only_aux(b); INSERT INTO only_aux VALUES (99); \
         CREATE TABLE shared(x); INSERT INTO shared VALUES (100);",
    );
    oracle_ok(
        &aux2,
        "CREATE TABLE shared(x); INSERT INTO shared VALUES (200);",
    );

    Fixtures {
        dir,
        main,
        aux,
        aux2,
    }
}

/// Runs `script` through both engines and compares their output.
fn assert_matches_oracle(fixtures: &Fixtures, script: &str) {
    let expected = oracle_ok(&fixtures.main, script);
    let actual = run(&fixtures.main, script)
        .unwrap_or_else(|err| panic!("our engine failed: {err}\nscript:\n{script}"));
    assert_eq!(actual, expected, "script:\n{script}");
}

/// Runs a failing `script` through both engines and compares the message.
fn assert_error_matches_oracle(fixtures: &Fixtures, script: &str) {
    let stderr =
        oracle(&fixtures.main, script).expect_err("the reference engine unexpectedly succeeded");
    let expected = oracle_error_message(&stderr);
    let actual = run(&fixtures.main, script).expect_err("our engine unexpectedly succeeded");
    assert!(
        actual.contains(&expected),
        "expected an error containing {expected:?}, got {actual:?}\nscript:\n{script}"
    );
}

/// Runs a script that writes through both engines, each on its own copy of
/// the fixtures, and compares everything they print.
fn assert_write_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixtures(&format!("{tag}-reference"));
    let ours = fixtures(&format!("{tag}-ours"));
    let reference_script = script(&reference);
    let expected = oracle_ok(&reference.main, &reference_script);
    let ours_script = script(&ours);
    let actual = run(&ours.main, &ours_script)
        .unwrap_or_else(|err| panic!("our engine failed: {err}\nscript:\n{ours_script}"));
    assert_eq!(actual, expected, "script:\n{ours_script}");
}

#[test]
fn select_from_attached() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("select");
    let aux = fixtures.aux.display();
    assert_matches_oracle(
        &fixtures,
        &format!(
            "ATTACH DATABASE '{aux}' AS aux; \
             SELECT a FROM aux.t ORDER BY a; \
             SELECT b FROM only_aux; \
             SELECT count(*) FROM aux.sqlite_schema;"
        ),
    );
    // The filename is an expression, not only a string literal.
    assert_matches_oracle(
        &fixtures,
        &format!("ATTACH '{aux}' || '' AS aux; SELECT a FROM aux.t ORDER BY a;"),
    );
}

#[test]
fn cross_database_join() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("join");
    let aux = fixtures.aux.display();
    assert_matches_oracle(
        &fixtures,
        &format!(
            "ATTACH '{aux}' AS aux; \
             SELECT m.a, x.a FROM t AS m JOIN aux.t AS x ON m.a = 1 ORDER BY x.a; \
             SELECT t.a, o.b FROM t, aux.only_aux AS o WHERE t.a = 2; \
             SELECT (SELECT max(a) FROM aux.t);"
        ),
    );
}

#[test]
fn search_order_shadows_attached() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("shadow");
    let aux = fixtures.aux.display();
    let aux2 = fixtures.aux2.display();
    assert_matches_oracle(
        &fixtures,
        &format!(
            "ATTACH '{aux}' AS aux; \
             ATTACH '{aux2}' AS aux2; \
             SELECT * FROM t ORDER BY a; \
             SELECT * FROM main.t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             SELECT * FROM shared; \
             DETACH aux; \
             SELECT * FROM shared;"
        ),
    );
}

#[test]
fn attached_schema_and_pragmas() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("schema");
    let aux = fixtures.aux.display();
    assert_matches_oracle(
        &fixtures,
        &format!(
            "ATTACH '{aux}' AS aux; \
             SELECT type, name, tbl_name FROM aux.sqlite_schema ORDER BY name; \
             PRAGMA aux.table_info(t); \
             PRAGMA aux.page_count; \
             PRAGMA main.page_count; \
             PRAGMA database_list;"
        ),
    );
}

#[test]
fn attach_in_transaction_survives_rollback() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("transaction");
    let aux = fixtures.aux.display();
    assert_matches_oracle(
        &fixtures,
        &format!(
            "BEGIN; \
             ATTACH '{aux}' AS aux; \
             ROLLBACK; \
             SELECT a FROM aux.t ORDER BY a; \
             PRAGMA database_list;"
        ),
    );
}

#[test]
fn detach_removes_the_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("detach");
    let aux = fixtures.aux.display();
    assert_matches_oracle(
        &fixtures,
        &format!(
            "ATTACH DATABASE '{aux}' AS aux; \
             DETACH DATABASE aux; \
             PRAGMA database_list;"
        ),
    );
    assert_error_matches_oracle(
        &fixtures,
        &format!("ATTACH '{aux}' AS aux; DETACH aux; SELECT * FROM aux.t;"),
    );
}

#[test]
fn attach_name_errors() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("names");
    let aux = fixtures.aux.display();
    for script in [
        format!("ATTACH '{aux}' AS aux; ATTACH '{aux}' AS aux;"),
        format!("ATTACH '{aux}' AS main;"),
        format!("ATTACH '{aux}' AS temp;"),
        "DETACH main;".to_owned(),
        "DETACH nope;".to_owned(),
    ] {
        assert_error_matches_oracle(&fixtures, &script);
    }
}

#[test]
fn attached_limit() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("limit");
    // Each attach needs its own file: this pager keeps whole-file locks for
    // the lifetime of the connection, so the same file cannot be opened twice.
    let mut script = String::new();
    for index in 1..=11 {
        write!(
            script,
            "ATTACH '{}' AS a{index}; ",
            fixtures.dir.join(format!("limit{index}.db")).display()
        )
        .unwrap();
    }
    assert_error_matches_oracle(&fixtures, &script);
}

#[test]
fn unknown_database_errors() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("unknown");
    for script in [
        "CREATE TABLE nope.x(a);",
        "PRAGMA nope.page_count;",
        "SELECT * FROM nope.t;",
        "INSERT INTO nope.t VALUES (1);",
    ] {
        assert_error_matches_oracle(&fixtures, script);
    }
}

#[test]
fn ddl_defaults_to_main() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("ddl");
    let aux = fixtures.aux.display();
    assert_error_matches_oracle(
        &fixtures,
        &format!("ATTACH '{aux}' AS aux; CREATE INDEX i ON only_aux(b);"),
    );
}

#[test]
fn writes_to_attached() {
    assert_write_matches_oracle("writes", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; \
             INSERT INTO aux.t VALUES (3); \
             UPDATE aux.t SET a = a + 1 WHERE a >= 10; \
             DELETE FROM aux.t WHERE a = 3; \
             CREATE TABLE aux.fresh(x, y); \
             INSERT INTO aux.fresh VALUES (1, 'one'), (2, 'two'); \
             CREATE INDEX aux.fresh_x ON fresh(x); \
             SELECT * FROM aux.t ORDER BY a; \
             SELECT * FROM aux.fresh ORDER BY x; \
             SELECT type, name FROM aux.sqlite_schema ORDER BY name; \
             INSERT INTO only_aux VALUES (7); \
             UPDATE only_aux SET b = b + 1; \
             SELECT * FROM only_aux; \
             INSERT INTO t VALUES (99); \
             CREATE TABLE main.from_main(z); \
             INSERT INTO main.from_main VALUES (1); \
             SELECT * FROM from_main; \
             SELECT * FROM main.t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a;"
        )
    });
}
