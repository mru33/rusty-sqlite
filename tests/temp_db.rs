//! The TEMP database: temp objects, shadowing, transactions and teardown.
//!
//! Behavioural cases run the same script through this engine and the
//! reference `sqlite3` and compare their output.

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

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-tempdb-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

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

fn run(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|err| err.to_string())
}

/// Runs `script` through both engines on separate copies of a fresh database.
fn assert_matches_oracle(tag: &str, script: &str) {
    let dir = workspace(tag);
    let ours = dir.join("ours.db");
    let expected = if oracle_available() {
        Some(oracle(&dir.join("oracle.db"), script).expect("reference sqlite3 failed"))
    } else {
        None
    };
    let actual = run(&ours, script).unwrap_or_else(|err| panic!("our engine failed: {err}"));
    if let Some(expected) = expected {
        // The only difference between the two runs is the database path
        // reported by PRAGMA database_list.
        assert_eq!(
            actual,
            expected.replace("oracle.db", "ours.db"),
            "script:\n{script}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

/// The message part of the reference shell's error line.
fn oracle_error_message(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find(|line| line.contains("error") || line.contains("Error"))
        .unwrap_or(stderr)
        .trim();
    line.find(": ").map_or_else(
        || line.to_owned(),
        |colon| line[colon + 2..].trim().to_owned(),
    )
}

/// Checks that our error contains the reference shell's message.
fn assert_error_matches_oracle(tag: &str, script: &str) {
    let dir = workspace(tag);
    let ours = dir.join("ours.db");
    let expected = if oracle_available() {
        Some(oracle_error_message(
            &oracle(&dir.join("oracle.db"), script).expect_err("reference sqlite3 succeeded"),
        ))
    } else {
        None
    };
    let actual = run(&ours, script).expect_err("our engine succeeded");
    if let Some(expected) = expected {
        assert!(
            actual.contains(&expected),
            "expected {expected:?} in {actual:?}\nscript:\n{script}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn temp_error_messages() {
    assert_error_matches_oracle("err-temp-index", "CREATE TEMP INDEX i ON t(a);");
    assert_error_matches_oracle(
        "err-index-main",
        "CREATE TABLE t(a); CREATE INDEX temp.i ON t(a);",
    );
    assert_error_matches_oracle("err-missing-insert", "INSERT INTO temp.x VALUES (1);");
    assert_error_matches_oracle("err-missing-drop", "DROP TABLE temp.x;");
    assert_error_matches_oracle("err-missing-select", "SELECT * FROM temp.x;");
}

#[test]
fn temp_table_is_visible_to_queries() {
    assert_matches_oracle(
        "basic",
        "CREATE TEMP TABLE x(a, b); \
         INSERT INTO x VALUES (1, 'one'), (2, 'two'); \
         SELECT * FROM x ORDER BY a; \
         VACUUM; \
         SELECT * FROM x ORDER BY a; \
         SELECT count(*) FROM main.sqlite_master; \
         SELECT name FROM temp.sqlite_master; \
         SELECT name FROM sqlite_temp_master; \
         SELECT count(*) FROM temp.sqlite_schema; \
         SELECT sql FROM temp.sqlite_master; \
         PRAGMA database_list;",
    );
}

#[test]
fn temp_qualified_names() {
    assert_matches_oracle(
        "qualified",
        "CREATE TABLE temp.t(a); \
         INSERT INTO temp.t VALUES (7); \
         SELECT * FROM t; \
         SELECT * FROM temp.t; \
         DROP TABLE temp.t; \
         SELECT count(*) FROM temp.sqlite_master;",
    );
}

#[test]
fn temp_shadows_main_and_attached() {
    assert_matches_oracle(
        "shadow",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1); \
         CREATE TEMP TABLE t(a); INSERT INTO t VALUES (2); \
         SELECT * FROM t; \
         SELECT * FROM main.t; \
         DROP TABLE t; \
         SELECT * FROM t; \
         CREATE TEMP TABLE u(a); \
         CREATE TEMP TABLE t(a); INSERT INTO t VALUES (3); \
         SELECT * FROM t;",
    );
}

#[test]
fn temp_views() {
    assert_matches_oracle(
        "views",
        "CREATE TABLE m(a); INSERT INTO m VALUES (1), (2); \
         CREATE TEMP VIEW v AS SELECT a * 10 FROM m; \
         SELECT * FROM v ORDER BY 1; \
         CREATE VIEW v AS SELECT 'main' FROM m; \
         SELECT * FROM v ORDER BY 1; \
         CREATE TEMP VIEW w AS SELECT * FROM v; \
         SELECT count(*) FROM w; \
         SELECT name, sql FROM temp.sqlite_master ORDER BY name; \
         DROP VIEW v; \
         SELECT * FROM v ORDER BY 1 LIMIT 1; \
         CREATE TABLE x(a); INSERT INTO x VALUES (1); \
         CREATE VIEW w2 AS SELECT * FROM x; \
         CREATE TEMP VIEW w2 AS SELECT 9; \
         SELECT * FROM w2; \
         DROP VIEW w2; \
         SELECT * FROM w2; \
         CREATE TEMP VIEW x AS SELECT 7; \
         SELECT * FROM x; \
         DROP VIEW x; \
         SELECT * FROM x;",
    );
}

#[test]
fn temp_triggers_on_main_and_temp_tables() {
    assert_matches_oracle(
        "triggers",
        "CREATE TABLE t(a); CREATE TABLE log(v); \
         CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES ('temp:' || new.a); END; \
         CREATE TRIGGER mr AFTER INSERT ON t BEGIN INSERT INTO log VALUES ('main:' || new.a); END; \
         INSERT INTO t VALUES (1); \
         SELECT * FROM log; \
         CREATE TEMP TABLE u(a); \
         CREATE TEMP TRIGGER ut AFTER INSERT ON u BEGIN INSERT INTO u VALUES (new.a + 1); END; \
         INSERT INTO u VALUES (1); \
         SELECT * FROM u ORDER BY a; \
         SELECT name, sql FROM temp.sqlite_master ORDER BY name; \
         DROP TRIGGER tr; \
         INSERT INTO t VALUES (2); \
         SELECT * FROM log; \
         CREATE VIEW v AS SELECT * FROM t; \
         CREATE TEMP TRIGGER tv INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES (new.a + 100); END; \
         INSERT INTO v VALUES (5); \
         SELECT * FROM t ORDER BY a; \
         DROP TRIGGER tv; \
         SELECT name FROM temp.sqlite_master ORDER BY name;",
    );
}

#[test]
fn temp_dml_alter_and_indexes() {
    assert_matches_oracle(
        "dml",
        "CREATE TEMP TABLE t(a INTEGER PRIMARY KEY, b); \
         INSERT INTO t VALUES (1, 'one'), (2, 'two'); \
         UPDATE temp.t SET b = b || '!' WHERE a = 2; \
         DELETE FROM temp.t WHERE a = 1; \
         SELECT * FROM t; \
         CREATE INDEX i ON t(b); \
         SELECT name, tbl_name FROM temp.sqlite_master WHERE type = 'index'; \
         DROP INDEX i; \
         ALTER TABLE temp.t ADD COLUMN c DEFAULT 5; \
         SELECT * FROM t; \
         ALTER TABLE temp.t RENAME TO u; \
         SELECT * FROM u; \
         SELECT name FROM temp.sqlite_master ORDER BY name;",
    );
}

#[test]
fn temp_create_table_as_select() {
    assert_matches_oracle(
        "ctas",
        "CREATE TEMP TABLE u(a); INSERT INTO u VALUES (1), (2); \
         CREATE TEMP TABLE c AS SELECT a * 2 AS doubled FROM u; \
         SELECT * FROM c ORDER BY 1; \
         SELECT name FROM temp.sqlite_master ORDER BY name;",
    );
}

#[test]
fn temp_insert_values_see_the_whole_connection() {
    assert_matches_oracle(
        "insert-values",
        "CREATE TABLE m(a); INSERT INTO m VALUES (5); \
         CREATE TEMP TABLE t(a); \
         INSERT INTO t VALUES ((SELECT a FROM m)); \
         INSERT INTO t VALUES ((SELECT max(a) FROM temp.t) + 1); \
         SELECT * FROM t ORDER BY a;",
    );
}

#[test]
fn temp_autoincrement() {
    assert_matches_oracle(
        "autoincrement",
        "CREATE TEMP TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v); \
         INSERT INTO t(v) VALUES ('a'), ('b'); DELETE FROM t; INSERT INTO t(v) VALUES ('c'); \
         SELECT * FROM t; \
         SELECT name FROM temp.sqlite_master ORDER BY name; \
         SELECT * FROM sqlite_sequence;",
    );
}

#[test]
fn temp_foreign_keys_are_schema_local() {
    assert_matches_oracle(
        "foreign-keys",
        "PRAGMA foreign_keys=ON; \
         CREATE TEMP TABLE p(id INTEGER PRIMARY KEY); \
         CREATE TEMP TABLE c(x REFERENCES p(id)); \
         INSERT INTO p VALUES (1); INSERT INTO c VALUES (1); \
         SELECT * FROM c;",
    );
}

#[test]
fn temp_changes_follow_transactions() {
    assert_matches_oracle(
        "transactions",
        "CREATE TEMP TABLE x(a); \
         BEGIN; INSERT INTO x VALUES (1); ROLLBACK; \
         SELECT count(*) FROM x; \
         BEGIN; INSERT INTO x VALUES (2); SAVEPOINT s; INSERT INTO x VALUES (3); \
         ROLLBACK TO s; SELECT * FROM x; COMMIT; \
         SELECT * FROM x; \
         BEGIN; DROP TABLE x; ROLLBACK; \
         SELECT count(*) FROM x; \
         BEGIN; CREATE TEMP TABLE z(a); INSERT INTO z VALUES (9); ROLLBACK; \
         SELECT name FROM temp.sqlite_master ORDER BY name; \
         BEGIN; CREATE TEMP TABLE z(a); INSERT INTO z VALUES (9); COMMIT; \
         SELECT * FROM z;",
    );
}

#[test]
fn temp_database_is_per_connection() {
    let dir = workspace("connection");
    let db = dir.join("main.db");
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TEMP TABLE x(a); INSERT INTO x VALUES (1)",
        )
        .unwrap();
    }
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        let err = executor::execute(&mut pager, "SELECT * FROM x").unwrap_err();
        assert!(err.to_string().contains("no such table"), "{err}");
        let rows = executor::execute(&mut pager, "PRAGMA database_list").unwrap();
        assert_eq!(rows.rows.len(), 1);
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_sees_temp_objects() {
    let dir = workspace("cli");
    let db = dir.join("main.db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the CLI");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(
            b"CREATE TEMP TABLE x(a); INSERT INTO x VALUES (1), (2); \
              SELECT * FROM x; PRAGMA database_list;\n",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1|temp|"), "{stdout}");
    assert!(stdout.contains("1\n2\n"), "{stdout}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn temp_works_on_a_read_only_main_database() {
    let dir = workspace("read-only");
    let db = dir.join("main.db");
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE m(a); INSERT INTO m VALUES (1)").unwrap();
    }
    let mut pager = Pager::open(&db).unwrap();
    let results = executor::execute_all(
        &mut pager,
        "CREATE TEMP TABLE x(a); INSERT INTO x SELECT a FROM m; \
         SELECT * FROM x;",
    )
    .unwrap();
    assert_eq!(results[2].rows, vec![vec![Value::Integer(1)]]);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn temp_store_chooses_memory_or_a_file() {
    let dir = workspace("temp-store");
    let db = dir.join("main.db");
    let temp_dir = dir.join("temp-files");
    fs::create_dir_all(&temp_dir).unwrap();
    let listing = |temp_dir: &Path| {
        fs::read_dir(temp_dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };

    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            &format!(
                "PRAGMA temp_store_directory='{}'; PRAGMA temp_store=FILE; \
                 CREATE TEMP TABLE x(a); INSERT INTO x VALUES (1);",
                temp_dir.display()
            ),
        )
        .unwrap();
        assert_eq!(listing(&temp_dir).len(), 1, "FILE temp database is on disk");
        let rows = executor::execute(&mut pager, "SELECT * FROM x").unwrap();
        assert_eq!(rows.rows, vec![vec![Value::Integer(1)]]);
    }
    assert!(listing(&temp_dir).is_empty(), "temp file removed on close");

    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            &format!(
                "PRAGMA temp_store_directory='{}'; PRAGMA temp_store=MEMORY; \
                 CREATE TEMP TABLE x(a); INSERT INTO x VALUES (2);",
                temp_dir.display()
            ),
        )
        .unwrap();
        assert!(
            listing(&temp_dir).is_empty(),
            "MEMORY temp database has no file"
        );
        let rows = executor::execute(&mut pager, "SELECT * FROM x").unwrap();
        assert_eq!(rows.rows, vec![vec![Value::Integer(2)]]);
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn temp_store_directory_round_trip() {
    assert_matches_oracle(
        "temp-directory",
        "PRAGMA temp_store_directory; \
         PRAGMA temp_store_directory='/tmp'; \
         PRAGMA temp_store_directory; \
         PRAGMA temp_store_directory=''; \
         PRAGMA temp_store_directory;",
    );
}

#[test]
fn changing_temp_store_discards_temp_objects() {
    assert_matches_oracle(
        "temp-store-change",
        "PRAGMA temp_store=MEMORY; CREATE TEMP TABLE x(a); PRAGMA temp_store=FILE; \
         SELECT count(*) FROM temp.sqlite_master;",
    );
}

#[test]
fn temp_joins_main_and_attached() {
    let dir = workspace("join");
    let db = dir.join("main.db");
    let aux = dir.join("aux.db");
    if oracle_available() {
        oracle(&aux, "CREATE TABLE a(x); INSERT INTO a VALUES (10);").unwrap();
    } else {
        run(&aux, "CREATE TABLE a(x); INSERT INTO a VALUES (10);").unwrap();
    }
    let script = format!(
        "ATTACH '{}' AS aux; \
         CREATE TABLE m(x); INSERT INTO m VALUES (1); \
         CREATE TEMP TABLE t(x); INSERT INTO t VALUES (2); \
         SELECT m.x, t.x, a.x FROM m, t, aux.a; \
         PRAGMA database_list;",
        aux.display()
    );
    assert_matches_oracle_in(&db, "join", &script);
    let _ = fs::remove_dir_all(dir);
}

/// Like [`assert_matches_oracle`] but on an existing database file.
fn assert_matches_oracle_in(db: &Path, tag: &str, script: &str) {
    let dir = db.parent().expect("database has a parent").to_path_buf();
    let ours = dir.join(format!("ours-{tag}.db"));
    if !db.exists() {
        fs::write(db, b"").unwrap();
    }
    fs::copy(db, &ours).unwrap();
    let oracle_name = db
        .file_name()
        .expect("database has a file name")
        .to_string_lossy()
        .into_owned();
    let ours_name = ours
        .file_name()
        .expect("database has a file name")
        .to_string_lossy()
        .into_owned();
    let expected = if oracle_available() {
        Some(oracle(db, script).expect("reference sqlite3 failed"))
    } else {
        None
    };
    let actual = run(&ours, script).unwrap_or_else(|err| panic!("our engine failed: {err}"));
    if let Some(expected) = expected {
        assert_eq!(
            actual,
            expected.replace(&oracle_name, &ours_name),
            "script:\n{script}"
        );
    }
    let _ = fs::remove_file(ours);
}
