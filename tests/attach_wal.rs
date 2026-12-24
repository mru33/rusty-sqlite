//! WAL-mode attached databases: detection from the file header, transactions,
//! detach/checkpoint and reopening.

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

fn oracle_error(db: &Path, sql: &str) -> String {
    let stderr = oracle(db, sql).expect_err("the reference engine unexpectedly succeeded");
    let line = stderr
        .lines()
        .find(|line| line.starts_with("Error") || line.starts_with("Parse error"))
        .unwrap_or(&stderr)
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
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixtures(tag: &str) -> Fixtures {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-attach-wal-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");

    oracle_ok(&main, "CREATE TABLE t(a); INSERT INTO t VALUES (1);");
    oracle_ok(
        &aux,
        "PRAGMA journal_mode=WAL; \
         CREATE TABLE u(a); INSERT INTO u VALUES (10),(20);",
    );
    Fixtures { dir, main, aux }
}

fn assert_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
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
    let expected = expected.replace(&reference.dir.display().to_string(), "<dir>");
    let actual = actual.replace(&ours.dir.display().to_string(), "<dir>");
    assert_eq!(actual, expected, "script:\n{ours_script}");
}

fn assert_error_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixtures(&format!("{tag}-reference"));
    let ours = fixtures(&format!("{tag}-ours"));
    let expected = oracle_error(&reference.main, &script(&reference));
    let actual = run(&ours.main, &script(&ours)).expect_err("our engine unexpectedly succeeded");
    assert!(
        actual.contains(&expected),
        "expected an error containing {expected:?}, got {actual:?}"
    );
}

#[test]
fn wal_attached_database_round_trips() {
    assert_matches_oracle("wal-roundtrip", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             SELECT * FROM aux.u ORDER BY 1; \
             INSERT INTO aux.u VALUES (30); \
             SELECT * FROM aux.u ORDER BY 1; \
             PRAGMA aux.journal_mode; \
             DETACH aux; \
             ATTACH '{aux}' AS aux; \
             SELECT * FROM aux.u ORDER BY 1; \
             PRAGMA aux.journal_mode;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn wal_main_and_attached_transactions() {
    assert_matches_oracle("wal-txn", |f| {
        format!(
            "PRAGMA journal_mode=WAL; \
             ATTACH '{aux}' AS aux; \
             BEGIN; \
             INSERT INTO aux.u VALUES (30); \
             INSERT INTO main.t VALUES (2); \
             ROLLBACK; \
             SELECT * FROM aux.u ORDER BY 1; \
             SELECT * FROM main.t ORDER BY 1; \
             BEGIN; \
             INSERT INTO aux.u VALUES (40); \
             INSERT INTO main.t VALUES (3); \
             SAVEPOINT s; \
             INSERT INTO aux.u VALUES (50); \
             ROLLBACK TO s; \
             RELEASE s; \
             COMMIT; \
             SELECT * FROM aux.u ORDER BY 1; \
             SELECT * FROM main.t ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn engine_switches_attached_database_to_wal() {
    assert_matches_oracle("wal-create", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA aux.journal_mode=wal; \
             CREATE TABLE aux.newt(x); \
             INSERT INTO aux.newt VALUES (1); \
             SELECT * FROM aux.newt; \
             DETACH aux; \
             ATTACH '{aux}' AS aux; \
             PRAGMA aux.journal_mode; \
             SELECT * FROM aux.newt;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn wal_attached_database_opens_read_only_by_uri() {
    assert_matches_oracle("wal-ro", |f| {
        format!(
            "ATTACH 'file:{aux}?mode=ro' AS aux; \
             SELECT * FROM aux.u ORDER BY 1; \
             PRAGMA aux.journal_mode; \
             DETACH aux;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn detach_after_reading_wal_in_transaction_is_locked() {
    assert_error_matches_oracle("wal-detach-locked", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             BEGIN; \
             SELECT * FROM aux.u; \
             DETACH aux; \
             COMMIT;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn detach_from_wal_database_checkpoints_its_frames() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fx = fixtures("wal-checkpoint");
    let mut pager = Pager::open_rw(&fx.main).unwrap();
    executor::execute_all(
        &mut pager,
        &format!(
            "ATTACH '{}' AS aux; INSERT INTO aux.u VALUES (30); DETACH aux;",
            fx.aux.display()
        ),
    )
    .unwrap();
    drop(pager);

    // DETACH checkpointed the WAL into the main file, so the reference engine
    // sees the inserted row without the log.
    assert_eq!(
        oracle_ok(&fx.aux, "SELECT * FROM u ORDER BY 1;"),
        "10\n20\n30\n"
    );
}

#[test]
fn detach_with_an_active_reader_leaves_wal_data_readable() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fx = fixtures("wal-reader");
    let mut pager = Pager::open_rw(&fx.main).unwrap();
    executor::execute_all(
        &mut pager,
        &format!(
            "ATTACH '{}' AS aux; INSERT INTO aux.u VALUES (30);",
            fx.aux.display()
        ),
    )
    .unwrap();
    let reader = Pager::open(&fx.aux).expect("a read-only reader should open the WAL database");
    executor::execute(&mut pager, "DETACH aux").expect("DETACH should succeed with a reader");
    drop(reader);
    executor::execute(
        &mut pager,
        &format!("ATTACH '{}' AS aux;", fx.aux.display()),
    )
    .unwrap();
    let result = executor::execute(&mut pager, "SELECT * FROM aux.u ORDER BY 1").unwrap();
    assert_eq!(render(&[result]), "10\n20\n30\n");
}
