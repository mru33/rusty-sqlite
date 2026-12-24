//! Views in attached schemas and name resolution in routed statements.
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
        "rusty-sqlite-attach-views-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");

    oracle_ok(
        &main,
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2); \
         CREATE TABLE u(b); INSERT INTO u VALUES (100);",
    );
    oracle_ok(
        &aux,
        "CREATE TABLE u(b TEXT COLLATE NOCASE); INSERT INTO u VALUES ('Aux'), ('Other'); \
         CREATE VIEW v AS SELECT b FROM u; \
         CREATE VIEW vexpr AS SELECT b, b || '!' AS c, length(b) AS n FROM u; \
         CREATE VIEW vcte AS WITH picked AS (SELECT b FROM u WHERE b = 'Aux') SELECT b FROM picked; \
         CREATE VIEW vsub AS SELECT b, (SELECT count(*) FROM u) AS total FROM u; \
         CREATE VIEW valias(p, q) AS SELECT b, upper(b) FROM u; \
         CREATE TABLE log(x); \
         CREATE VIEW vw AS SELECT b FROM u; \
         CREATE TRIGGER vw_ins INSTEAD OF INSERT ON vw BEGIN INSERT INTO log VALUES ('ins:' || new.b); INSERT INTO u VALUES (new.b); END; \
         CREATE TRIGGER vw_upd INSTEAD OF UPDATE ON vw BEGIN INSERT INTO log VALUES ('upd:' || old.b || '>' || new.b); END; \
         CREATE TRIGGER vw_del INSTEAD OF DELETE ON vw BEGIN INSERT INTO log VALUES ('del:' || old.b); END;",
    );
    Fixtures { dir, main, aux }
}

/// Runs `script` through both engines on separate fixture copies.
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

#[test]
fn views_in_attached_schemas() {
    assert_matches_oracle("views", |f| {
        format!(
            "ATTACH '{}' AS aux; \
             SELECT * FROM aux.v ORDER BY 1; \
             SELECT * FROM aux.vexpr ORDER BY 1; \
             SELECT * FROM aux.vcte; \
             SELECT * FROM aux.vsub ORDER BY 1; \
             SELECT * FROM aux.valias ORDER BY 1; \
             SELECT b FROM aux.v WHERE b = 'aux' ORDER BY 1;",
            f.aux.display()
        )
    });
}

#[test]
fn attached_view_names_stay_in_its_database() {
    assert_matches_oracle("shadow", |f| {
        // `main.u` and `aux.u` both exist: the view's unqualified `u` must
        // mean aux's, while a main query keeps meaning main's.
        format!(
            "ATTACH '{}' AS aux; \
             SELECT * FROM aux.v ORDER BY 1; \
             SELECT * FROM u ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1;",
            f.aux.display()
        )
    });
}

#[test]
fn views_join_across_databases() {
    assert_matches_oracle("join", |f| {
        format!(
            "ATTACH '{}' AS aux; \
             SELECT t.a, v.b FROM t JOIN aux.v v ON length(v.b) > t.a ORDER BY 2, 1; \
             SELECT count(*) FROM t, aux.vexpr;",
            f.aux.display()
        )
    });
}

#[test]
fn instead_of_triggers_on_attached_views() {
    assert_matches_oracle("triggers", |f| {
        format!(
            "ATTACH '{}' AS aux; \
             INSERT INTO aux.vw VALUES ('New'); \
             UPDATE aux.vw SET b = 'Changed' WHERE b = 'Aux'; \
             DELETE FROM aux.vw WHERE b = 'Other'; \
             SELECT * FROM aux.log ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1;",
            f.aux.display()
        )
    });
}

#[test]
fn routed_statement_subqueries_see_the_whole_connection() {
    assert_matches_oracle("routed", |f| {
        format!(
            "ATTACH '{}' AS aux; \
             INSERT INTO aux.u VALUES ((SELECT max(a) FROM main.t)); \
             SELECT group_concat(b) FROM (SELECT b FROM aux.u ORDER BY 1); \
             UPDATE aux.u SET b = b || '+' || (SELECT max(a) FROM t) WHERE b IN (SELECT min(a) FROM t); \
             SELECT group_concat(b) FROM (SELECT b FROM aux.u ORDER BY 1); \
             WITH c AS (SELECT min(a) AS m FROM t) DELETE FROM aux.u WHERE b = (SELECT m FROM c); \
             SELECT group_concat(b) FROM (SELECT b FROM aux.u ORDER BY 1); \
             INSERT INTO aux.u VALUES (99) RETURNING b, (SELECT max(a) FROM t);",
            f.aux.display()
        )
    });
}

#[test]
fn routed_update_uses_one_subquery_result_per_statement() {
    assert_matches_oracle("once", |f| {
        format!(
            "ATTACH '{}' AS aux; \
             CREATE TABLE aux.c(x); INSERT INTO aux.c VALUES (1), (2), (3); \
             UPDATE aux.c SET x = x + (SELECT max(x) FROM aux.c); \
             SELECT group_concat(x) FROM (SELECT x FROM aux.c ORDER BY 1); \
             DELETE FROM aux.c WHERE x < (SELECT count(*) FROM aux.c); \
             SELECT group_concat(x) FROM (SELECT x FROM aux.c ORDER BY 1);",
            f.aux.display()
        )
    });
}

#[test]
fn attached_view_target_of_dml_uses_its_triggers() {
    assert_matches_oracle("dml", |f| {
        format!(
            "ATTACH '{}' AS aux; \
             BEGIN; \
             INSERT INTO aux.vw VALUES ('One'), ('Two'); \
             UPDATE aux.vw SET b = 'Two' WHERE b = 'One'; \
             DELETE FROM aux.vw WHERE b = 'Two'; \
             COMMIT; \
             SELECT * FROM aux.log ORDER BY 1; \
             SELECT * FROM aux.u ORDER BY 1;",
            f.aux.display()
        )
    });
}
