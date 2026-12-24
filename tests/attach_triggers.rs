//! Cross-database triggers, including TEMP triggers attached to attached
//! tables and views.
//!
//! Scripts run through this engine and the reference `sqlite3`, each on its
//! own freshly built copy of the same fixtures, and everything they print is
//! compared.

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
        "rusty-sqlite-attach-triggers-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");

    oracle_ok(
        &main,
        "CREATE TABLE t(a); INSERT INTO t VALUES (1); \
         CREATE TABLE only_main(v); INSERT INTO only_main VALUES (7); \
         CREATE TABLE log(x);",
    );
    oracle_ok(
        &aux,
        "CREATE TABLE u(a TEXT, b); INSERT INTO u VALUES ('A',1),('b',2); \
         CREATE TABLE t(a); INSERT INTO t VALUES (100); \
         CREATE TABLE log(x); \
         CREATE VIEW vw AS SELECT a, b FROM u;",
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
fn temp_triggers_on_attached_tables() {
    assert_matches_oracle("temp-aux", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE log(x); \
             CREATE TEMP TRIGGER ti AFTER INSERT ON aux.u BEGIN INSERT INTO temp.log VALUES ('i:'||new.a); END; \
             CREATE TEMP TRIGGER tu AFTER UPDATE OF b ON aux.u BEGIN INSERT INTO temp.log VALUES (old.b||'>'||new.b); END; \
             CREATE TEMP TRIGGER td AFTER DELETE ON aux.u BEGIN INSERT INTO temp.log VALUES ('d:'||old.a); END; \
             INSERT INTO aux.u VALUES ('c',3); \
             UPDATE aux.u SET b = 9 WHERE a = 'c'; \
             DELETE FROM aux.u WHERE a = 'c'; \
             SELECT * FROM temp.log ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_triggers_resolve_the_whole_connection() {
    assert_matches_oracle("temp-resolve", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE log(x); \
             CREATE TEMP TRIGGER tr AFTER INSERT ON aux.u BEGIN \
                 INSERT INTO log VALUES ((SELECT count(*) FROM t)); \
                 INSERT INTO t VALUES (new.b); \
             END; \
             INSERT INTO aux.u VALUES ('z',4); \
             SELECT * FROM temp.log; \
             SELECT * FROM main.t ORDER BY 1; \
             SELECT * FROM aux.t ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_trigger_target_binding_is_per_database() {
    assert_matches_oracle("binding", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE log(x); \
             CREATE TEMP TRIGGER tr AFTER INSERT ON aux.t BEGIN INSERT INTO log VALUES ('aux:'||new.a); END; \
             INSERT INTO aux.t VALUES (11); \
             INSERT INTO main.t VALUES (2); \
             CREATE TEMP TRIGGER trm AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES ('main:'||new.a); END; \
             INSERT INTO main.t VALUES (3); \
             INSERT INTO aux.t VALUES (12); \
             SELECT * FROM temp.log ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_trigger_cross_database_writes() {
    assert_matches_oracle("cross-writes", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE log(x); \
             CREATE TEMP TRIGGER tr AFTER INSERT ON aux.u BEGIN \
                 INSERT INTO log VALUES (new.a); \
                 INSERT INTO main.t VALUES (new.b); \
                 UPDATE aux.u SET b = 99 WHERE a = new.a; \
             END; \
             INSERT INTO aux.u VALUES ('z',5); \
             SELECT * FROM temp.log; \
             SELECT * FROM main.t ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_instead_of_triggers_on_attached_views() {
    assert_matches_oracle("temp-view", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE log(x); \
             CREATE TEMP TRIGGER tv_i INSTEAD OF INSERT ON aux.vw BEGIN \
                 INSERT INTO temp.log VALUES ('i:'||new.a); \
                 INSERT INTO main.t VALUES (new.b); \
             END; \
             CREATE TEMP TRIGGER tv_u INSTEAD OF UPDATE ON aux.vw BEGIN \
                 INSERT INTO temp.log VALUES ('u:'||old.a||'>'||new.a); \
             END; \
             CREATE TEMP TRIGGER tv_d INSTEAD OF DELETE ON aux.vw BEGIN \
                 INSERT INTO temp.log VALUES ('d:'||old.a); \
             END; \
             INSERT INTO aux.vw VALUES ('Z',7); \
             UPDATE aux.vw SET a = 'Y' WHERE a = 'A'; \
             DELETE FROM aux.vw WHERE a = 'b'; \
             SELECT * FROM temp.log ORDER BY 1; \
             SELECT * FROM main.t ORDER BY 1; \
             SELECT * FROM aux.vw ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn triggers_in_attached_databases_are_scoped() {
    assert_matches_oracle("scoped-ok", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TRIGGER aux.tr AFTER INSERT ON aux.u BEGIN \
                 INSERT INTO log VALUES (new.a); \
             END; \
             INSERT INTO aux.u VALUES ('q',8); \
             SELECT * FROM aux.log ORDER BY 1; \
             SELECT * FROM main.log ORDER BY 1;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("scoped-missing", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TRIGGER aux.tr AFTER INSERT ON aux.u BEGIN \
                 INSERT INTO only_main VALUES (new.a); \
             END; \
             INSERT INTO aux.u VALUES ('q',8);",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("qualified-body", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TRIGGER aux.tr AFTER INSERT ON aux.u BEGIN \
                 INSERT INTO main.t VALUES (new.a); \
             END;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("cross-target", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TRIGGER main.tr AFTER INSERT ON aux.u BEGIN SELECT 1; END;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn attached_view_instead_of_triggers_created_by_engine() {
    assert_matches_oracle("engine-view", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE VIEW aux.vw2 AS SELECT a, b FROM u; \
             CREATE TABLE aux.vlog(x); \
             CREATE TRIGGER aux.ti INSTEAD OF INSERT ON vw2 BEGIN \
                 INSERT INTO vlog VALUES ('i:'||new.a); \
                 INSERT INTO u VALUES (new.a, new.b); \
             END; \
             CREATE TRIGGER aux.tu INSTEAD OF UPDATE ON vw2 BEGIN \
                 INSERT INTO vlog VALUES ('u:'||old.a||'>'||new.a); \
             END; \
             CREATE TRIGGER aux.td INSTEAD OF DELETE ON vw2 BEGIN \
                 INSERT INTO vlog VALUES ('d:'||old.a); \
             END; \
             INSERT INTO aux.vw2 VALUES ('N',9); \
             UPDATE aux.vw2 SET a = 'M' WHERE a = 'N'; \
             DELETE FROM aux.vw2 WHERE a = 'M'; \
             SELECT * FROM aux.vlog ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1; \
             SELECT type, name, sql FROM aux.sqlite_schema WHERE name IN ('vw2','ti','tu','td') ORDER BY name; \
             DETACH aux; \
             ATTACH '{aux}' AS aux; \
             INSERT INTO aux.vw2 VALUES ('R',10); \
             SELECT * FROM aux.vlog ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}
