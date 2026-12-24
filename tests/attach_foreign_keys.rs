//! Foreign keys and cross-database trigger effects on attached databases.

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
        "rusty-sqlite-attach-fk-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");

    oracle_ok(
        &main,
        "CREATE TABLE mp(id INTEGER PRIMARY KEY); INSERT INTO mp VALUES (1); \
         CREATE TABLE mc(id, pid REFERENCES mp(id));",
    );
    oracle_ok(
        &aux,
        "CREATE TABLE p(id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1),(2); \
         CREATE TABLE c(id, pid REFERENCES p(id) ON UPDATE CASCADE ON DELETE CASCADE); \
         INSERT INTO c VALUES (10,1),(20,2); \
         CREATE TABLE d(id, pid REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED);",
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
fn foreign_keys_are_enforced_in_attached_databases() {
    assert_matches_oracle("fk-actions", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             UPDATE aux.p SET id = 11 WHERE id = 1; \
             SELECT * FROM aux.p ORDER BY 1; \
             SELECT * FROM aux.c ORDER BY 1; \
             DELETE FROM aux.p WHERE id = 2; \
             SELECT * FROM aux.p ORDER BY 1; \
             SELECT * FROM aux.c ORDER BY 1; \
             PRAGMA aux.foreign_key_list(c); \
             PRAGMA aux.foreign_key_check;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("fk-violation", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             INSERT INTO aux.c VALUES (30, 99);",
            aux = f.aux.display()
        )
    });
}

#[test]
fn deferred_foreign_keys_across_attached_databases() {
    assert_matches_oracle("fk-deferred", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             BEGIN; \
             INSERT INTO aux.d VALUES (1, 99); \
             INSERT INTO aux.p VALUES (99); \
             COMMIT; \
             SELECT * FROM aux.d ORDER BY 1;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("fk-deferred-implicit", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             PRAGMA defer_foreign_keys=ON; \
             INSERT INTO aux.d VALUES (1, 99);",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("fk-deferred-commit", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             BEGIN; \
             INSERT INTO aux.d VALUES (1, 99); \
             COMMIT;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn foreign_keys_pragma_is_connection_wide() {
    assert_matches_oracle("fk-pragma", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             PRAGMA foreign_keys; \
             PRAGMA aux.foreign_keys; \
             PRAGMA main.foreign_keys; \
             PRAGMA aux.foreign_keys=OFF; \
             PRAGMA foreign_keys; \
             PRAGMA aux.foreign_keys;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_trigger_cross_database_writes_join_foreign_keys() {
    assert_matches_oracle("fk-trigger", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             CREATE TEMP TRIGGER tr AFTER INSERT ON aux.p BEGIN \
                 INSERT INTO main.mc VALUES (new.id, 1); \
             END; \
             INSERT INTO aux.p VALUES (5); \
             SELECT * FROM main.mc ORDER BY 1;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("fk-trigger-violation", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA foreign_keys=ON; \
             CREATE TEMP TRIGGER tr AFTER INSERT ON aux.p BEGIN \
                 INSERT INTO main.mc VALUES (new.id, 99); \
             END; \
             INSERT INTO aux.p VALUES (5);",
            aux = f.aux.display()
        )
    });
}
