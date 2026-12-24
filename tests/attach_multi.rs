//! Writable ATTACH and multi-database transactions.
//!
//! Write scripts run through this engine and the reference `sqlite3`, each on
//! its own freshly built copy of the same fixtures, and everything they print
//! is compared.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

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

fn render(results: &[executor::QueryResult]) -> String {
    let mut lines = Vec::new();
    for result in results {
        for row in &result.rows {
            lines.push(
                row.iter()
                    .map(rusty_sqlite::storage::record::Value::to_cli_string)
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

fn fixtures(tag: &str) -> Fixtures {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-attach-multi-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");
    let aux2 = dir.join("aux2.db");

    oracle_ok(&main, "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);");
    oracle_ok(&aux, "CREATE TABLE t(a); INSERT INTO t VALUES (10), (20);");
    oracle_ok(&aux2, "CREATE TABLE t(a); INSERT INTO t VALUES (100);");
    Fixtures {
        dir,
        main,
        aux,
        aux2,
    }
}

/// Runs `script` through both engines on separate fixture copies.
fn assert_write_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixtures(&format!("{tag}-reference"));
    let ours = fixtures(&format!("{tag}-ours"));
    let expected = oracle_ok(&reference.main, &script(&reference));
    let ours_script = script(&ours);
    let actual = run(&ours.main, &ours_script)
        .unwrap_or_else(|err| panic!("our engine failed: {err}\nscript:\n{ours_script}"));
    let expected = normalize_paths(&expected, &reference);
    let actual = normalize_paths(&actual, &ours);
    assert_eq!(actual, expected, "script:\n{ours_script}");
}

/// Replaces the fixture directory in output so the two engines' absolute
/// paths compare equal.
fn normalize_paths(text: &str, fixtures: &Fixtures) -> String {
    text.replace(&fixtures.dir.display().to_string(), "<dir>")
}

fn assert_error_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixtures(&format!("{tag}-reference"));
    let ours = fixtures(&format!("{tag}-ours"));
    let stderr = oracle(&reference.main, &script(&reference))
        .expect_err("the reference engine unexpectedly succeeded");
    let expected = oracle_error_message(&stderr);
    let actual = run(&ours.main, &script(&ours)).expect_err("our engine unexpectedly succeeded");
    assert!(
        actual.contains(&expected),
        "expected an error containing {expected:?}, got {actual:?}"
    );
}

#[test]
fn insert_select_across_schemas() {
    assert_write_matches_oracle("insert-select", |fixtures| {
        let aux = fixtures.aux.display();
        let aux2 = fixtures.aux2.display();
        format!(
            "ATTACH '{aux}' AS aux; ATTACH '{aux2}' AS aux2; \
             INSERT INTO aux.t SELECT a + 1000 FROM main.t; \
             INSERT INTO aux.t SELECT a FROM aux2.t; \
             INSERT INTO aux.t SELECT max(a) FROM t; \
             INSERT INTO aux.t SELECT 7 RETURNING a; \
             INSERT INTO aux.t SELECT a FROM aux.t WHERE a > 100 ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             SELECT * FROM main.t ORDER BY a; \
             SELECT * FROM aux2.t ORDER BY a;"
        )
    });
}

#[test]
fn multi_database_transactions() {
    assert_write_matches_oracle("txn", |fixtures| {
        let aux = fixtures.aux.display();
        let aux2 = fixtures.aux2.display();
        format!(
            "ATTACH '{aux}' AS aux; ATTACH '{aux2}' AS aux2; \
             BEGIN; \
             INSERT INTO t VALUES (3); \
             INSERT INTO aux.t VALUES (30); \
             INSERT INTO aux2.t VALUES (300); \
             UPDATE aux.t SET a = a + 1; \
             ROLLBACK; \
             SELECT * FROM t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             SELECT * FROM aux2.t ORDER BY a; \
             BEGIN; \
             INSERT INTO t VALUES (4); \
             INSERT INTO aux.t VALUES (40); \
             INSERT INTO aux2.t VALUES (400); \
             COMMIT; \
             SELECT * FROM t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             SELECT * FROM aux2.t ORDER BY a;"
        )
    });
}

#[test]
fn savepoints_across_databases() {
    assert_write_matches_oracle("savepoint", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; \
             BEGIN; \
             INSERT INTO t VALUES (3); \
             INSERT INTO aux.t VALUES (30); \
             SAVEPOINT s; \
             INSERT INTO t VALUES (4); \
             INSERT INTO aux.t VALUES (40); \
             ROLLBACK TO s; \
             SELECT * FROM t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             INSERT INTO aux.t VALUES (50); \
             RELEASE s; \
             COMMIT; \
             SELECT * FROM t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             SAVEPOINT sp_outer; \
             INSERT INTO aux.t VALUES (60); \
             ROLLBACK TO sp_outer; \
             RELEASE sp_outer; \
             SELECT * FROM aux.t ORDER BY a;"
        )
    });
}

#[test]
fn attaching_after_a_savepoint_mirrors_it() {
    assert_write_matches_oracle("late-attach", |fixtures| {
        let aux = fixtures.aux.display();
        let aux2 = fixtures.aux2.display();
        format!(
            "ATTACH '{aux}' AS aux; BEGIN; \
             INSERT INTO aux.t VALUES (500); \
             SAVEPOINT s; \
             ATTACH '{aux2}' AS late; \
             INSERT INTO late.t VALUES (501); \
             ROLLBACK TO s; \
             SELECT * FROM late.t ORDER BY a; \
             SELECT * FROM aux.t ORDER BY a; \
             RELEASE s; \
             COMMIT; \
             SELECT * FROM aux.t ORDER BY a;"
        )
    });
}

#[test]
fn detach_after_rollback() {
    assert_write_matches_oracle("detach-rollback", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; BEGIN; INSERT INTO aux.t VALUES (1); ROLLBACK; \
             DETACH aux; PRAGMA database_list;"
        )
    });
}

#[test]
fn attach_inside_transaction_joins_it() {
    assert_write_matches_oracle("attach-txn", |fixtures| {
        let aux = fixtures.aux.display();
        let aux2 = fixtures.aux2.display();
        format!(
            "BEGIN; \
             ATTACH '{aux}' AS aux; \
             INSERT INTO aux.t VALUES (55); \
             ROLLBACK; \
             SELECT * FROM aux.t ORDER BY a; \
             BEGIN; \
             INSERT INTO aux.t VALUES (56); \
             COMMIT; \
             SELECT * FROM aux.t ORDER BY a; \
             BEGIN; \
             ATTACH '{aux2}' AS again; \
             INSERT INTO again.t VALUES (57); \
             COMMIT; \
             SELECT * FROM again.t ORDER BY a;"
        )
    });
}

#[test]
fn detach_rules() {
    assert_write_matches_oracle("detach", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; \
             BEGIN; \
             DETACH aux; \
             ROLLBACK; \
             PRAGMA database_list;"
        )
    });
    assert_error_matches_oracle("detach-locked", |fixtures| {
        let aux = fixtures.aux.display();
        format!("ATTACH '{aux}' AS aux; BEGIN; INSERT INTO aux.t VALUES (1); DETACH aux;")
    });
}

#[test]
fn detach_after_reading_in_a_transaction_is_locked() {
    assert_error_matches_oracle("detach-read-locked", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; \
             BEGIN; \
             SELECT * FROM aux.t; \
             DETACH aux; \
             COMMIT;"
        )
    });
    assert_write_matches_oracle("detach-read-release", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; \
             BEGIN; \
             SELECT * FROM aux.t; \
             ROLLBACK; \
             DETACH aux; \
             PRAGMA database_list;"
        )
    });
}

#[test]
fn memory_and_empty_attach() {
    assert_write_matches_oracle("memory", |_fixtures| {
        "ATTACH ':memory:' AS mem; \
         CREATE TABLE mem.x(a, b); \
         INSERT INTO mem.x VALUES (1, 'one'), (2, 'two'); \
         UPDATE mem.x SET b = b || '!' WHERE a = 2; \
         DELETE FROM mem.x WHERE a = 1; \
         SELECT * FROM mem.x; \
         SELECT name FROM mem.sqlite_schema ORDER BY name; \
         ATTACH '' AS scratch; \
         CREATE TABLE scratch.y(z); \
         INSERT INTO scratch.y VALUES (7); \
         SELECT * FROM scratch.y; \
         BEGIN; \
         INSERT INTO scratch.y VALUES (8); \
         ROLLBACK; \
         SELECT * FROM scratch.y; \
         BEGIN; \
         INSERT INTO scratch.y VALUES (9); \
         COMMIT; \
         SELECT * FROM scratch.y; \
         DETACH mem; \
         PRAGMA database_list;"
            .to_owned()
    });
}

#[test]
fn per_schema_schema_queries() {
    assert_write_matches_oracle("schema", |fixtures| {
        let aux = fixtures.aux.display();
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TABLE aux.extra(a INTEGER PRIMARY KEY, b TEXT); \
             CREATE INDEX aux.extra_b ON extra(b); \
             SELECT type, name, tbl_name FROM aux.sqlite_schema ORDER BY name; \
             SELECT name FROM aux.sqlite_master ORDER BY name; \
             SELECT count(*) FROM main.sqlite_schema; \
             PRAGMA aux.table_info(extra); \
             PRAGMA aux.index_list(extra);"
        )
    });
}

#[test]
fn attach_sequences_and_duplicates() {
    assert_write_matches_oracle("sequence", |fixtures| {
        let aux = fixtures.aux.display();
        let aux2 = fixtures.aux2.display();
        format!(
            "ATTACH '{aux}' AS aux; ATTACH '{aux2}' AS aux2; PRAGMA database_list; DETACH aux; \
             PRAGMA database_list;"
        )
    });
    assert_error_matches_oracle("duplicate", |fixtures| {
        let aux = fixtures.aux.display();
        format!("ATTACH '{aux}' AS aux; ATTACH '{aux}' AS aux;")
    });
    assert_error_matches_oracle("too-many", |fixtures| {
        let mut script = String::new();
        for index in 1..=11 {
            write!(
                script,
                "ATTACH '{}' AS a{index}; ",
                fixtures.dir.join(format!("many{index}.db")).display()
            )
            .unwrap();
        }
        script
    });
}

#[test]
fn attaching_a_locked_database_reports_busy() {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-attach-locked-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");
    let mut pager = Pager::open_or_create(&main).unwrap();
    drop(Pager::open_or_create(&aux).unwrap());
    let holder = Pager::open_rw(&aux).unwrap();
    let err = executor::execute(&mut pager, &format!("ATTACH '{}' AS aux", aux.display()))
        .expect_err("a locked database must not attach");
    assert!(
        err.to_string().contains("database is locked"),
        "unexpected error: {err}"
    );
    drop(pager);
    drop(holder);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn attached_database_with_a_different_page_size() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("pagesize");
    // Rebuild aux with 512-byte pages so its journal differs from main's.
    oracle_ok(
        &fixtures.aux,
        "PRAGMA page_size=512; VACUUM; CREATE TABLE small(s); INSERT INTO small VALUES (1);",
    );
    let mut pager = Pager::open_rw(&fixtures.main).unwrap();
    executor::execute_all(
        &mut pager,
        &format!(
            "ATTACH '{}' AS aux; BEGIN; INSERT INTO aux.small VALUES (2); \
             INSERT INTO t VALUES (3); COMMIT;",
            fixtures.aux.display()
        ),
    )
    .unwrap();
    drop(pager);
    assert_eq!(oracle_ok(&fixtures.aux, "PRAGMA page_size;").trim(), "512");
    assert_eq!(
        oracle_ok(&fixtures.aux, "SELECT group_concat(s) FROM small;").trim(),
        "1,2"
    );
    assert_eq!(
        oracle_ok(&fixtures.main, "PRAGMA integrity_check;").trim(),
        "ok"
    );
}

#[test]
fn writable_attach_from_a_read_only_main_database() {
    let fixtures_no_oracle = std::env::temp_dir().join(format!(
        "rusty-sqlite-attach-ro-main-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&fixtures_no_oracle);
    fs::create_dir_all(&fixtures_no_oracle).unwrap();
    let main = fixtures_no_oracle.join("main.db");
    let aux = fixtures_no_oracle.join("aux.db");
    {
        let mut pager = Pager::open_or_create(&main).unwrap();
        executor::execute(&mut pager, "CREATE TABLE m(x)").unwrap();
        executor::execute_all(
            &mut pager,
            &format!(
                "ATTACH '{}' AS aux; CREATE TABLE aux.a(y); INSERT INTO aux.a VALUES (1);",
                aux.display()
            ),
        )
        .unwrap();
        executor::execute(&mut pager, "DETACH aux").unwrap();
    }

    let mut reader = Pager::open(&main).unwrap();
    assert!(!reader.is_writable());
    executor::execute_all(
        &mut reader,
        &format!(
            "ATTACH '{}' AS aux; INSERT INTO aux.a VALUES (2);",
            aux.display()
        ),
    )
    .unwrap();
    drop(reader);

    let mut reopened = Pager::open_rw(&aux).unwrap();
    let rows = executor::execute(&mut reopened, "SELECT y FROM a ORDER BY y")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![
            vec![rusty_sqlite::storage::record::Value::Integer(1)],
            vec![rusty_sqlite::storage::record::Value::Integer(2)],
        ]
    );
    drop(reopened);
    let _ = fs::remove_dir_all(&fixtures_no_oracle);
}

#[test]
fn attach_creates_a_new_database_file() {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-attach-new-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let fresh = dir.join("fresh.db");
    let mut pager = Pager::open_or_create(&main).unwrap();
    executor::execute_all(
        &mut pager,
        &format!(
            "ATTACH '{}' AS fresh; CREATE TABLE fresh.t(a); INSERT INTO fresh.t VALUES (1);",
            fresh.display()
        ),
    )
    .unwrap();
    executor::execute(&mut pager, "DETACH fresh").unwrap();
    drop(pager);

    let mut reopened = Pager::open_rw(&fresh).unwrap();
    let result = executor::execute(&mut reopened, "SELECT a FROM t").unwrap();
    assert_eq!(
        result.rows,
        vec![vec![rusty_sqlite::storage::record::Value::Integer(1)]]
    );
    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
}
