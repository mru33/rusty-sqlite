//! Parity coverage for the shared CLI SELECT validation used by both shell
//! statement pre-validation and `.expert`.
//!
//! The reference SQLite CLI in `no rust/sqlite3` is the oracle for the shell
//! paths, and the same validation cases are also checked through `.expert` so
//! the two callers cannot drift apart.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const SQLITE3: &str = "no rust/sqlite3";
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");

fn run(program: &str, db: &Path, args: &[&str]) -> Output {
    Command::new(program)
        .arg(db)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"))
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
    aux: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-validation-dedup-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("main.db");
        let aux = dir.join("aux.db");
        let seed = "\
            CREATE TABLE t(\
                id INTEGER PRIMARY KEY, \
                a INTEGER, \
                b INTEGER, \
                g INTEGER GENERATED ALWAYS AS (a + b) STORED, \
                v INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL\
            );\
            INSERT INTO t(id, a, b) VALUES(1, 2, 3), (2, 4, 5);\
            CREATE TABLE u(id INTEGER PRIMARY KEY, a INTEGER);\
            INSERT INTO u VALUES(1, 9);\
            CREATE TABLE j1(k INTEGER, s TEXT);\
            INSERT INTO j1 VALUES(1, 'x'), (2, 'y');\
            CREATE TABLE j2(k INTEGER, s TEXT, z INTEGER);\
            INSERT INTO j2 VALUES(1, 'x', 10), (2, 'y', 20);\
            CREATE VIEW tv AS SELECT id, a, g FROM t;";
        let output = run(SQLITE3, &db, &[seed]);
        assert!(
            output.status.success(),
            "failed to seed fixture with {SQLITE3}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let aux_output = run(
            SQLITE3,
            &aux,
            &["CREATE TABLE aa(x); INSERT INTO aa VALUES(7);"],
        );
        assert!(
            aux_output.status.success(),
            "failed to seed attached fixture with {SQLITE3}: {}",
            String::from_utf8_lossy(&aux_output.stderr)
        );
        Self { dir, db, aux }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_same(label: &str, db: &Path, args: &[&str]) {
    let expected = run(SQLITE3, db, args);
    let actual = run(OURS, db, args);
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label}: exit status differs for {args:?}\nours stderr: {}\nref stderr: {}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "{label}: stdout differs for {args:?}\nours: {:?}\nref:  {:?}",
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    assert_eq!(
        actual.stderr,
        expected.stderr,
        "{label}: stderr differs for {args:?}\nours: {:?}\nref:  {:?}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
}

#[test]
fn cli_validation_matches_reference_across_shared_features() {
    if !Path::new(SQLITE3).exists() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new("cli");
    let db = fixture.db();
    for sql in [
        // Generated STORED and VIRTUAL columns, including case-insensitivity.
        "SELECT g, v FROM t ORDER BY id;",
        "SELECT G, V FROM T ORDER BY ID;",
        "SELECT t.g, t.v FROM t ORDER BY t.id;",
        // Output aliases are accepted in ORDER BY.
        "SELECT a AS z FROM t ORDER BY z;",
        // Qualified and unqualified rowid aliases.
        "SELECT rowid, _rowid_, oid FROM t ORDER BY rowid;",
        "SELECT t.rowid FROM t WHERE t.rowid = 2;",
        "SELECT x.rowid FROM t AS x WHERE x.rowid = 1;",
        // Merged right-hand columns from USING and NATURAL joins.
        "SELECT k, j1.k, j2.k FROM j1 JOIN j2 USING(k) ORDER BY j1.k;",
        "SELECT k, s FROM j1 NATURAL JOIN j2 ORDER BY k;",
        // SELECT * and a view.
        "SELECT * FROM t ORDER BY id;",
        "SELECT id, a, g FROM tv ORDER BY id;",
        // Error paths.
        "SELECT nope FROM t;",
        "SELECT a FROM t, u;",
        "SELECT nofunc(a) FROM t;",
        "SELECT a FROM t WHERE nope = 1;",
        // TEMP tables, including a main-table query while TEMP exists and a
        // TEMP shadow of a main table.
        "CREATE TEMP TABLE tmp(x); SELECT g FROM t ORDER BY id;",
        "CREATE TEMP TABLE tmp(x); SELECT nope FROM t;",
        "CREATE TEMP TABLE t(x); SELECT x FROM t;",
        "CREATE TEMP TABLE t(x); SELECT a FROM t;",
        "CREATE TEMP TABLE t(x); SELECT nope FROM t;",
    ] {
        assert_same("cli", db, &[sql]);
    }

    for sql in [
        format!("ATTACH '{}' AS aux; SELECT g FROM t ORDER BY id;", fixture.aux.display()),
        format!("ATTACH '{}' AS aux; SELECT x FROM aux.aa;", fixture.aux.display()),
        format!("ATTACH '{}' AS aux; SELECT nope FROM aux.aa;", fixture.aux.display()),
        format!("ATTACH '{}' AS aux; SELECT aa.x FROM aa;", fixture.aux.display()),
    ] {
        assert_same("attached cli", db, &[&sql]);
    }
}

#[test]
fn expert_and_cli_validation_agree_on_generated_columns_and_errors() {
    if !Path::new(SQLITE3).exists() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new("expert");
    let db = fixture.db();

    // Simple generated-column queries have identical `.expert` output too.
    for sql in ["SELECT g FROM t;", "SELECT g, v FROM t;"] {
        assert_same("expert generated", db, &[".expert", sql]);
    }

    // Validation succeeds for merged columns and rowid aliases in `.expert`;
    // candidate output for joins depends on planner details, so only the
    // validation outcome is checked here.
    for sql in [
        "SELECT G FROM T;",
        "SELECT t.g FROM t;",
        "SELECT k, j1.k, j2.k FROM j1 JOIN j2 USING(k);",
        "SELECT k, s FROM j1 NATURAL JOIN j2;",
        "SELECT rowid, _rowid_, oid FROM t;",
        "SELECT a AS z FROM t ORDER BY z;",
    ] {
        let output = run(OURS, db, &[".expert", sql]);
        assert!(
            output.status.success(),
            ".expert rejected valid query `{sql}`: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            ".expert wrote stderr for valid query `{sql}`: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Validation errors match the reference exactly through `.expert`.
    for sql in [
        "SELECT nope FROM t;",
        "SELECT a FROM t, u;",
        "SELECT nofunc(a) FROM t;",
        "SELECT a FROM t WHERE nope = 1;",
    ] {
        assert_same("expert errors", db, &[".expert", sql]);
    }
}

#[test]
fn cli_validation_reports_errors_with_temp_and_attached_schemas() {
    let fixture = Fixture::new("errors");
    let db = fixture.db();
    let temp = run(
        OURS,
        db,
        &["CREATE TEMP TABLE shadow(x); SELECT a FROM shadow;"],
    );
    assert!(!temp.status.success());
    assert!(
        String::from_utf8_lossy(&temp.stderr).contains("no such column: a"),
        "unexpected temp error: {}",
        String::from_utf8_lossy(&temp.stderr)
    );

    let attached_sql = format!(
        "ATTACH '{}' AS aux; SELECT missing FROM aux.aa;",
        fixture.aux.display()
    );
    let attached = run(OURS, db, &[&attached_sql]);
    assert!(!attached.status.success());
    assert!(
        String::from_utf8_lossy(&attached.stderr).contains("no such column: missing"),
        "unexpected attached error: {}",
        String::from_utf8_lossy(&attached.stderr)
    );

    // A TEMP table with the same name wins over the main table, while a
    // generated column on the main table still resolves when TEMP exists.
    let shadow = run(
        OURS,
        db,
        &["CREATE TEMP TABLE t(x); SELECT x FROM t; SELECT a FROM t;"],
    );
    assert!(!shadow.status.success());
    assert!(
        String::from_utf8_lossy(&shadow.stderr).contains("no such column: a"),
        "unexpected shadow error: {}",
        String::from_utf8_lossy(&shadow.stderr)
    );
    let generated = run(
        OURS,
        db,
        &["CREATE TEMP TABLE tmp(x); SELECT g FROM t ORDER BY id;"],
    );
    assert!(
        generated.status.success(),
        "generated column rejected while TEMP exists: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&generated.stdout), "5\n9\n");
}

impl Fixture {
    fn db(&self) -> &Path {
        &self.db
    }
}
