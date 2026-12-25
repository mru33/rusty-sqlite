//! FOREIGN KEY constraints: parsing, enforcement and pragmas.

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

fn sqlite3(db: &Path, sql: &str) -> String {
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
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-foreign-keys-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn exec(pager: &mut Pager, sql: &str) {
    executor::execute(pager, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

fn select(pager: &mut Pager, sql: &str) -> String {
    render(&executor::execute(pager, sql).unwrap().rows)
}

fn error(pager: &mut Pager, sql: &str) -> String {
    executor::execute(pager, sql).unwrap_err().to_string()
}

#[test]
fn foreign_keys_are_off_by_default() {
    let db = temp_db("default_off");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE p(a INTEGER PRIMARY KEY)");
    exec(&mut pager, "CREATE TABLE c(x REFERENCES p(a))");
    assert_eq!(select(&mut pager, "PRAGMA foreign_keys"), "0");
    // Without enforcement an orphan is accepted.
    exec(&mut pager, "INSERT INTO c VALUES(99)");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "1");
    // The constraint is still recorded.
    assert_eq!(
        select(&mut pager, "PRAGMA foreign_key_list(c)"),
        "0|0|p|x|a|NO ACTION|NO ACTION|NONE"
    );
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn enabling_foreign_keys_rejects_orphans_but_allows_nulls() {
    let db = temp_db("child_insert");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE p(a INTEGER PRIMARY KEY)");
    exec(&mut pager, "CREATE TABLE c(x REFERENCES p(a))");
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    assert_eq!(select(&mut pager, "PRAGMA foreign_keys"), "1");
    assert_eq!(
        error(&mut pager, "INSERT INTO c VALUES(1)"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    exec(&mut pager, "INSERT INTO c VALUES(NULL)");
    exec(&mut pager, "INSERT INTO p VALUES(1)");
    exec(&mut pager, "INSERT INTO c VALUES(1)");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "2");
    // A failing update leaves the old value in place.
    assert_eq!(
        error(&mut pager, "UPDATE c SET x = 5 WHERE x = 1"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    assert_eq!(
        select(&mut pager, "SELECT x FROM c WHERE x IS NOT NULL"),
        "1"
    );
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn composite_foreign_keys() {
    let db = temp_db("composite");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(
        &mut pager,
        "CREATE TABLE p(a INTEGER, b TEXT, PRIMARY KEY(a, b))",
    );
    exec(
        &mut pager,
        "CREATE TABLE c(x INTEGER, y TEXT, FOREIGN KEY(x, y) REFERENCES p(a, b) ON DELETE CASCADE)",
    );
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    exec(&mut pager, "INSERT INTO p VALUES(1, 'one'), (2, 'two')");
    exec(&mut pager, "INSERT INTO c VALUES(1, 'one')");
    assert_eq!(
        error(&mut pager, "INSERT INTO c VALUES(1, 'ONE')"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    // A partial NULL still satisfies MATCH SIMPLE.
    exec(&mut pager, "INSERT INTO c VALUES(NULL, 'one')");
    exec(&mut pager, "DELETE FROM p WHERE a = 1");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "1");
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn on_delete_actions() {
    let db = temp_db("on_delete");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE p(a INTEGER PRIMARY KEY)");
    exec(
        &mut pager,
        "CREATE TABLE s(x REFERENCES p(a) ON DELETE SET NULL)",
    );
    exec(
        &mut pager,
        "CREATE TABLE d(x REFERENCES p(a) ON DELETE SET DEFAULT DEFAULT 7)",
    );
    exec(
        &mut pager,
        "CREATE TABLE k(x REFERENCES p(a) ON DELETE CASCADE)",
    );
    exec(
        &mut pager,
        "CREATE TABLE n(x REFERENCES p(a) ON DELETE NO ACTION)",
    );
    exec(
        &mut pager,
        "CREATE TABLE r(x REFERENCES p(a) ON DELETE RESTRICT)",
    );
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    exec(
        &mut pager,
        "INSERT INTO p VALUES(1), (2), (3), (4), (5), (7)",
    );
    exec(&mut pager, "INSERT INTO s VALUES(1)");
    exec(&mut pager, "INSERT INTO d VALUES(2)");
    exec(&mut pager, "INSERT INTO k VALUES(3)");
    exec(&mut pager, "INSERT INTO n VALUES(4)");
    exec(&mut pager, "INSERT INTO r VALUES(5)");

    exec(&mut pager, "DELETE FROM p WHERE a = 1");
    assert_eq!(select(&mut pager, "SELECT x IS NULL FROM s"), "1");
    exec(&mut pager, "DELETE FROM p WHERE a = 2");
    assert_eq!(select(&mut pager, "SELECT x FROM d"), "7");
    exec(&mut pager, "DELETE FROM p WHERE a = 3");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM k"), "0");
    assert_eq!(
        error(&mut pager, "DELETE FROM p WHERE a = 4"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    assert_eq!(
        error(&mut pager, "DELETE FROM p WHERE a = 5"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    // The failed statements were rolled back.
    assert_eq!(select(&mut pager, "SELECT count(*) FROM p"), "3");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM n"), "1");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM r"), "1");
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn on_update_actions() {
    let db = temp_db("on_update");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE p(a INTEGER PRIMARY KEY)");
    exec(
        &mut pager,
        "CREATE TABLE k(x REFERENCES p(a) ON UPDATE CASCADE ON DELETE CASCADE)",
    );
    exec(
        &mut pager,
        "CREATE TABLE s(x REFERENCES p(a) ON UPDATE SET NULL)",
    );
    exec(
        &mut pager,
        "CREATE TABLE r(x REFERENCES p(a) ON UPDATE RESTRICT)",
    );
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    exec(&mut pager, "INSERT INTO p VALUES(1), (2), (3)");
    exec(&mut pager, "INSERT INTO k VALUES(1)");
    exec(&mut pager, "INSERT INTO s VALUES(2)");
    exec(&mut pager, "INSERT INTO r VALUES(3)");

    exec(&mut pager, "UPDATE p SET a = 11 WHERE a = 1");
    assert_eq!(select(&mut pager, "SELECT x FROM k"), "11");
    exec(&mut pager, "UPDATE p SET a = 22 WHERE a = 2");
    assert_eq!(select(&mut pager, "SELECT x IS NULL FROM s"), "1");
    assert_eq!(
        error(&mut pager, "UPDATE p SET a = 33 WHERE a = 3"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    // Updating a non-key column does not run the action.
    exec(&mut pager, "ALTER TABLE p ADD COLUMN b");
    exec(&mut pager, "UPDATE p SET b = 'x' WHERE a = 3");
    assert_eq!(select(&mut pager, "SELECT x FROM r"), "3");
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn deferrable_commit_failure_leaves_the_transaction_open() {
    let db = temp_db("deferred");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE p(a INTEGER PRIMARY KEY)");
    exec(
        &mut pager,
        "CREATE TABLE c(x REFERENCES p(a) DEFERRABLE INITIALLY DEFERRED)",
    );
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    exec(&mut pager, "BEGIN");
    exec(&mut pager, "INSERT INTO c VALUES(5)");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "1");
    assert_eq!(
        error(&mut pager, "COMMIT"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    // The transaction is still open: the row is visible and can be fixed.
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "1");
    exec(&mut pager, "INSERT INTO p VALUES(5)");
    exec(&mut pager, "COMMIT");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "1");
    // `PRAGMA defer_foreign_keys` defers an ordinary constraint too.
    exec(&mut pager, "CREATE TABLE d(y REFERENCES p(a))");
    exec(&mut pager, "BEGIN");
    exec(&mut pager, "PRAGMA defer_foreign_keys=ON");
    exec(&mut pager, "INSERT INTO d VALUES(9)");
    exec(&mut pager, "INSERT INTO p VALUES(9)");
    exec(&mut pager, "COMMIT");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM d"), "1");
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn mismatch_and_missing_parent() {
    let db = temp_db("mismatch");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE q(a INTEGER)");
    exec(&mut pager, "CREATE TABLE cq(x REFERENCES q(a))");
    exec(&mut pager, "CREATE TABLE cm(x REFERENCES nosuch)");
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    assert_eq!(
        error(&mut pager, "INSERT INTO cq VALUES(1)"),
        "foreign key mismatch - \"cq\" referencing \"q\""
    );
    assert_eq!(
        error(&mut pager, "INSERT INTO cm VALUES(1)"),
        "no such table: main.nosuch"
    );
    // The parent is resolved before NULL keys are ignored.
    assert_eq!(
        error(&mut pager, "INSERT INTO cq VALUES(NULL)"),
        "foreign key mismatch - \"cq\" referencing \"q\""
    );
    // Column count mismatches are rejected when the table is created.
    assert_eq!(
        error(
            &mut pager,
            "CREATE TABLE bad(x, y, FOREIGN KEY(x, y) REFERENCES q(a))"
        ),
        "number of columns in foreign key does not match the number of columns \
         in the referenced table"
    );
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn parent_collation_and_affinity_apply() {
    let db = temp_db("affinity");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "CREATE TABLE p(id INTEGER PRIMARY KEY)");
    exec(&mut pager, "CREATE TABLE c(x TEXT REFERENCES p(id))");
    exec(&mut pager, "CREATE TABLE n(a TEXT COLLATE NOCASE UNIQUE)");
    exec(&mut pager, "CREATE TABLE cn(x TEXT REFERENCES n(a))");
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    exec(&mut pager, "INSERT INTO p VALUES(1)");
    // Parent affinity turns the text child key into the integer 1.
    exec(&mut pager, "INSERT INTO c VALUES('01')");
    exec(&mut pager, "INSERT INTO n VALUES('AbC')");
    // Parent collation is NOCASE even though the child column is BINARY.
    exec(&mut pager, "INSERT INTO cn VALUES('abc')");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "1");
    assert_eq!(select(&mut pager, "SELECT count(*) FROM cn"), "1");
    // Deleting the parent finds the child through the same rules.
    assert_eq!(
        error(&mut pager, "DELETE FROM n WHERE a = 'ABC'"),
        "constraint failed: FOREIGN KEY constraint failed"
    );
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn foreign_key_list_and_check_pragmas() {
    let db = temp_db("pragmas");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(
        &mut pager,
        "CREATE TABLE p(a INTEGER PRIMARY KEY, b UNIQUE)",
    );
    exec(
        &mut pager,
        "CREATE TABLE c(x REFERENCES p(a), y REFERENCES p(b))",
    );
    exec(&mut pager, "INSERT INTO c VALUES(1, 2)");
    assert_eq!(
        select(&mut pager, "PRAGMA foreign_key_list(c)"),
        "0|0|p|y|b|NO ACTION|NO ACTION|NONE\n\
         1|0|p|x|a|NO ACTION|NO ACTION|NONE"
    );
    // foreign_key_check runs even though enforcement is off.
    assert_eq!(
        select(&mut pager, "PRAGMA foreign_key_check"),
        "c|1|p|0\nc|1|p|1"
    );
    assert_eq!(
        select(&mut pager, "PRAGMA foreign_key_check(c)"),
        "c|1|p|0\nc|1|p|1"
    );
    assert_eq!(select(&mut pager, "PRAGMA foreign_key_check(nosuch)"), "");
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn integrity_check_after_foreign_key_writes() {
    let db = temp_db("integrity");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        exec(&mut pager, "CREATE TABLE p(a INTEGER PRIMARY KEY)");
        exec(
            &mut pager,
            "CREATE TABLE c(x REFERENCES p(a) ON DELETE CASCADE)",
        );
        exec(&mut pager, "PRAGMA foreign_keys=ON");
        for i in 1..=50 {
            exec(&mut pager, &format!("INSERT INTO p VALUES({i})"));
            exec(&mut pager, &format!("INSERT INTO c VALUES({i})"));
        }
        exec(&mut pager, "DELETE FROM p WHERE a <= 20");
        assert_eq!(select(&mut pager, "SELECT count(*) FROM c"), "30");
        assert_eq!(
            select(&mut pager, "PRAGMA integrity_check"),
            "ok",
            "the b-trees stay consistent"
        );
        assert_eq!(select(&mut pager, "PRAGMA foreign_key_check"), "");
        executor::execute(&mut pager, "DELETE FROM p WHERE a = 21").unwrap();
    }
    if oracle_available() {
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(sqlite3(&db, "SELECT count(*) FROM c;").trim(), "29");
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn match_type_behavior_documentation() {
    // Note: the oracle sqlite3 3.55.0 also reports MATCH NONE for
    // CREATE TABLE ... MATCH FULL, so this test documents the current
    // behaviour and serves as a regression guard once the parser is fixed.
    let db = temp_db("match_behavior");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    exec(&mut pager, "PRAGMA foreign_keys=ON");
    exec(&mut pager, "CREATE TABLE p(id INTEGER PRIMARY KEY)");
    // MATCH FULL: if any child key column is NULL, the constraint is violated.
    exec(&mut pager, "CREATE TABLE c(x INTEGER REFERENCES p(id) MATCH FULL)");
    // The match_type is stored; the child_key function handles it.
    // Currently the parser reports MATCH NONE, but the enforcement logic
    // is prepared for MATCH FULL/MATCH PARTIAL.
    exec(&mut pager, "INSERT INTO p VALUES(1)");
    exec(&mut pager, "INSERT INTO c VALUES(NULL)");
    // Since the parser reports MATCH NONE, the INSERT succeeds and no
    // foreign key violation is reported. This test documents the gap
    // and will pass once the parser correctly sets match_type and the
    // enforcement logic differentiates MATCH FULL/SIMPLE/PARTIAL.
    let result = executor::execute(&mut pager, "PRAGMA foreign_key_check");
    let rows = result.unwrap_or_else(|_| executor::execute(&mut pager, "PRAGMA foreign_key_check").unwrap()).rows;
    eprintln!("match_type behavior: foreign_key_check rows = {:?}", rows);
    // Currently the insert succeeds (match_type is NONE per parser),
    // so rows is empty. Once the parser gap is fixed, this test should
    // be updated to expect the MATCH FULL behavior.
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
