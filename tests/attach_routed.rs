//! Name resolution in DML statements routed to attached and TEMP databases.
//!
//! Write scripts run through this engine and the reference `sqlite3`, each on
//! its own freshly built copy of the same fixtures, and everything they print
//! is compared.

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
    aux2: PathBuf,
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixtures(tag: &str) -> Fixtures {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-attach-routed-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");
    let aux2 = dir.join("aux2.db");

    oracle_ok(
        &main,
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1,'m1'),(2,'m2'); \
         CREATE TABLE shared(v); INSERT INTO shared VALUES (100); \
         CREATE TABLE log(x);",
    );
    oracle_ok(
        &aux,
        "CREATE TABLE u(a, b); INSERT INTO u VALUES (10,'a1'),(20,'a2'); \
         CREATE TABLE shared(v); INSERT INTO shared VALUES (10); \
         CREATE TABLE log(x); \
         CREATE VIEW vw AS SELECT a, b FROM u;",
    );
    oracle_ok(&aux2, "CREATE TABLE w(a); INSERT INTO w VALUES (50);");
    Fixtures {
        dir,
        main,
        aux,
        aux2,
    }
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

#[test]
fn correlated_subqueries_in_routed_updates_and_deletes() {
    assert_matches_oracle("corr", |f| {
        format!(
            "ATTACH '{aux}' AS aux; ATTACH '{aux2}' AS aux2; \
             UPDATE aux.u SET a = a + (SELECT max(a) FROM main.t WHERE main.t.a < aux.u.a/10) WHERE a IN (10,20); \
             SELECT * FROM aux.u ORDER BY 1; \
             UPDATE aux.u SET a = (SELECT max(x) FROM (SELECT t.a * 100 AS x FROM t WHERE t.a < u.a/100)); \
             SELECT * FROM aux.u ORDER BY 1; \
             UPDATE aux.u SET b = t.b FROM main.t t WHERE t.a = aux.u.a/100; \
             SELECT * FROM aux.u ORDER BY 1; \
             DELETE FROM aux.u WHERE EXISTS (SELECT 1 FROM main.t WHERE main.t.a = aux.u.a/100 - 1); \
             SELECT * FROM aux.u ORDER BY 1; \
             UPDATE aux.u SET a = a + (SELECT max(w.a) FROM aux2.w); \
             SELECT * FROM aux.u ORDER BY 1;",
            aux = f.aux.display(),
            aux2 = f.aux2.display()
        )
    });
}

#[test]
fn returning_and_ctes_in_routed_statements() {
    assert_matches_oracle("returning", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             INSERT INTO aux.u VALUES (30,'z') RETURNING a, (SELECT count(*) FROM main.t WHERE main.t.a < u.a); \
             UPDATE aux.u SET a = a + 1 WHERE a = 30 RETURNING a, (SELECT max(a) FROM main.t); \
             DELETE FROM aux.u WHERE a = 31 RETURNING a, (SELECT min(a) FROM main.t); \
             WITH c AS (SELECT a * 2 AS x FROM main.t) \
             UPDATE aux.u SET a = a + (SELECT max(x) FROM c) WHERE a = 10; \
             SELECT * FROM aux.u ORDER BY 1; \
             WITH c AS (SELECT max(a) AS mx FROM main.t) \
             DELETE FROM aux.u WHERE a = 10 + (SELECT mx FROM c); \
             SELECT * FROM aux.u ORDER BY 1; \
             INSERT INTO aux.u SELECT a + 100, b FROM main.t WHERE a > 0 ORDER BY a DESC RETURNING a, b; \
             SELECT * FROM aux.u ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn shadowed_names_follow_connection_search_order() {
    assert_matches_oracle("shadow", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             UPDATE aux.u SET a = a + (SELECT max(a) FROM t); \
             SELECT * FROM aux.u ORDER BY 1; \
             UPDATE aux.u SET b = shared.v FROM main.shared \
             WHERE main.shared.v = 100 AND aux.u.a = 12; \
             SELECT * FROM aux.u ORDER BY 1; \
             CREATE TEMP TABLE tt(z); INSERT INTO tt VALUES (999); \
             UPDATE aux.u SET a = a + (SELECT max(z) FROM tt) WHERE a = 22; \
             SELECT * FROM aux.u ORDER BY 1; \
             CREATE TEMP TABLE u(a, b); INSERT INTO temp.u VALUES (1, 2); \
             UPDATE aux.u SET a = a + (SELECT max(a) FROM u) WHERE a = 12; \
             SELECT * FROM aux.u ORDER BY 1; \
             SELECT * FROM temp.u ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn temp_statements_see_the_whole_connection() {
    assert_matches_oracle("temp", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TEMP TABLE tu(a, b); INSERT INTO tu VALUES (10,'x'),(30,'y'); \
             UPDATE temp.tu SET a = a + (SELECT max(u.a) FROM aux.u WHERE u.a <= tu.a); \
             SELECT * FROM temp.tu ORDER BY 1; \
             DELETE FROM temp.tu WHERE a IN (SELECT u.a FROM aux.u WHERE u.a = tu.a); \
             SELECT * FROM temp.tu ORDER BY 1; \
             INSERT INTO temp.tu VALUES (10, 'r') \
             RETURNING a, (SELECT count(*) FROM aux.u WHERE aux.u.a <= tu.a); \
             INSERT INTO temp.tu SELECT a + 5, b FROM aux.u ORDER BY a; \
             SELECT * FROM temp.tu ORDER BY 1, 2;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn routed_statements_inside_transactions_roll_back() {
    assert_matches_oracle("txn", |f| {
        format!(
            "ATTACH '{aux}' AS aux; BEGIN; \
             INSERT INTO main.t VALUES (3,'m3'); \
             INSERT INTO aux.u VALUES (30,'a3'); \
             UPDATE aux.u SET b = (SELECT group_concat(b,',') FROM main.t) WHERE a = 30; \
             SELECT * FROM aux.u ORDER BY 1; \
             ROLLBACK; \
             SELECT * FROM aux.u ORDER BY 1; \
             SELECT * FROM main.t ORDER BY 1;",
            aux = f.aux.display()
        )
    });
}

#[test]
fn upsert_and_default_returning_resolve_across_databases() {
    assert_matches_oracle("upsert", |f| {
        format!(
            "ATTACH '{aux}' AS aux; \
             CREATE TABLE aux.k(id PRIMARY KEY, v); \
             INSERT INTO aux.k VALUES (1, 10); \
             INSERT INTO aux.k VALUES (1, 0) ON CONFLICT(id) DO UPDATE \
             SET v = v + (SELECT max(a) FROM main.t WHERE main.t.a <= k.id + 1) RETURNING id, v; \
             SELECT * FROM aux.k; \
             CREATE TABLE aux.d(id INTEGER PRIMARY KEY DEFAULT 7, v DEFAULT 'd'); \
             INSERT INTO aux.d DEFAULT VALUES RETURNING *, (SELECT max(a) FROM main.t); \
             INSERT INTO aux.d VALUES (7, 'q') ON CONFLICT(id) DO NOTHING; \
             SELECT * FROM aux.d ORDER BY id;",
            aux = f.aux.display()
        )
    });
}
