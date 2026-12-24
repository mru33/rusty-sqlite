//! View metadata, per-schema pragmas and attached schema persistence.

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
        "rusty-sqlite-attach-metadata-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");

    oracle_ok(
        &main,
        "CREATE TABLE t(a INTEGER, b TEXT); INSERT INTO t VALUES (1,'m1'); \
         CREATE TABLE shared(m INTEGER); INSERT INTO shared VALUES (100);",
    );
    oracle_ok(
        &aux,
        "CREATE TABLE u(a TEXT COLLATE NOCASE, b INTEGER, c REAL, d, e); \
         INSERT INTO u VALUES ('A',1,2.5,x'00',5), ('b',2,3.5,x'01',6); \
         CREATE TABLE p(id INTEGER PRIMARY KEY); \
         CREATE TABLE c(id, pid REFERENCES p(id)); \
         CREATE INDEX iu ON u(a); \
         CREATE TABLE shared(m INTEGER); INSERT INTO shared VALUES (10);",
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
fn view_metadata_reports_names_types_and_collations() {
    assert_matches_oracle("view-meta", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE VIEW aux.v AS SELECT a, b, c, d, e, b+1 AS plus, \
                 CAST(c AS INTEGER) AS ci, a||'x' AS cat FROM u; \
             CREATE VIEW aux.v2 AS SELECT a, b, plus FROM v; \
             CREATE TABLE aux.w(x TEXT, y INTEGER); \
             CREATE VIEW aux.vu AS SELECT a, b FROM u UNION ALL SELECT x, y FROM w; \
             PRAGMA aux.table_info(v); \
             PRAGMA aux.table_xinfo(v); \
             PRAGMA table_info(v2); \
             PRAGMA aux.table_info(vu); \
             SELECT * FROM pragma_table_info('v', 'aux'); \
             SELECT a FROM aux.v WHERE a = 'a'; \
             SELECT a FROM aux.v ORDER BY a; \
             SELECT count(*) FROM aux.v WHERE a = 'A' GROUP BY a; \
             SELECT count(*) FROM aux.v2 WHERE a = 'B';",
            aux = f.aux.display()
        )
    });
}

#[test]
fn pragmas_search_all_attached_schemas() {
    assert_matches_oracle("pragma-search", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             PRAGMA table_info(u); \
             PRAGMA table_xinfo(u); \
             PRAGMA index_list(u); \
             PRAGMA index_info(iu); \
             PRAGMA index_xinfo(iu); \
             PRAGMA foreign_key_list(c); \
             PRAGMA aux.table_info(u); \
             PRAGMA aux.table_info(v); \
             PRAGMA aux.index_list(u); \
             PRAGMA aux.index_info(iu); \
             PRAGMA aux.foreign_key_list(c); \
             SELECT schema, name, type, ncol, wr, \"strict\" \
                 FROM pragma_table_list ORDER BY schema, name; \
             SELECT schema, name, type, ncol, wr, \"strict\" \
                 FROM pragma_table_list WHERE schema = 'aux' ORDER BY name; \
             SELECT seq, name FROM pragma_database_list ORDER BY seq;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_and_attached_tables_report_their_own_metadata() {
    assert_matches_oracle("temp-meta", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE u(z REAL, w TEXT); \
             INSERT INTO temp.u VALUES (1.5, 'x'); \
             PRAGMA table_info(u); \
             PRAGMA aux.table_info(u); \
             PRAGMA temp.table_info(u); \
             PRAGMA table_xinfo(u); \
             SELECT schema, name, type, ncol FROM pragma_table_list \
                 WHERE name = 'u' ORDER BY schema;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn views_are_scoped_to_their_own_database() {
    assert_matches_oracle("view-scope", |f| {
        format!(
            "CREATE TABLE main.u(a INTEGER); INSERT INTO main.u VALUES (1); \
             ATTACH '{aux}' AS aux; \
             CREATE TEMP VIEW v AS SELECT a+100 AS a FROM main.u; \
             SELECT * FROM temp.v; \
             SELECT * FROM main.u; \
             CREATE VIEW aux.v2 AS SELECT a FROM aux.u; \
             SELECT * FROM aux.v2 ORDER BY 1;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("main-view-unqualified-aux", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE VIEW main.v AS SELECT * FROM u; \
             SELECT * FROM main.v;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn cross_database_view_references_are_rejected() {
    assert_error_matches_oracle("main-to-aux", |f| {
        format!(
            "ATTACH '{aux}' AS aux; CREATE VIEW main.v AS SELECT * FROM aux.u;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("aux-to-main", |f| {
        format!(
            "ATTACH '{aux}' AS aux; CREATE VIEW aux.v AS SELECT * FROM main.t;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("main-to-temp", |f| {
        format!(
            "CREATE TEMP TABLE tt(a); ATTACH '{aux}' AS aux; \
             CREATE VIEW main.v AS SELECT * FROM temp.tt;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn view_cycles_are_detected_per_database() {
    assert_matches_oracle("view-cycles", |f| {
        format!(
            "CREATE TABLE main.u(a); INSERT INTO main.u VALUES (1); \
             CREATE VIEW main.v AS SELECT a FROM main.u; \
             ATTACH '{aux}' AS aux; \
             CREATE TEMP VIEW v AS SELECT a+100 AS a FROM main.v; \
             SELECT * FROM temp.v; \
             SELECT * FROM main.v; \
             CREATE TEMP VIEW tv AS SELECT a FROM aux.u; \
             SELECT * FROM temp.tv ORDER BY 1;",
            aux = f.aux.display()
        )
    });
    assert_error_matches_oracle("view-self-cycle", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE VIEW aux.cv AS SELECT * FROM cv; \
             SELECT * FROM aux.cv;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn attached_ddl_round_trips_through_sqlite_and_reopen() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fx = fixtures("reopen");
    let script = format!(
        "ATTACH '{aux}' AS aux; \
         CREATE TABLE aux.extra(x TEXT, y INTEGER); \
         INSERT INTO aux.extra VALUES ('a',1),('q',2); \
         CREATE VIEW aux.vextra AS SELECT x, y FROM extra; \
         CREATE INDEX aux.iextra ON extra(x); \
         CREATE TRIGGER aux.textra AFTER INSERT ON extra BEGIN \
             INSERT INTO extra VALUES (upper(new.x), new.y + 10); \
         END; \
         DETACH aux;",
        aux = fx.aux.display()
    );
    run(&fx.main, &script).expect("creating objects in the attached database failed");

    // The reference sqlite3 can read and validate the attached database file.
    assert_eq!(oracle_ok(&fx.aux, "PRAGMA integrity_check;"), "ok\n");
    let expected = oracle_ok(
        &fx.aux,
        "SELECT x, y FROM vextra ORDER BY 1; PRAGMA table_info(vextra);",
    );

    let mut pager = Pager::open_rw(&fx.aux).expect("failed to reopen the attached database");
    let results = executor::execute_all(
        &mut pager,
        "SELECT x, y FROM vextra ORDER BY 1; PRAGMA table_info(vextra);",
    )
    .expect("reopened attached database failed");
    assert_eq!(render(&results), expected);
}
