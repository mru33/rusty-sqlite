//! Differential tests for `PRAGMA` setters and introspection.
//!
//! Each case runs the same script in our engine and in the reference SQLite
//! CLI and compares the rendered list-mode output, unless SQLite handles the
//! pragma differently; those cases assert our documented behaviour instead
//! and say why.

use std::{
    ffi::OsString,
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
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn sqlite3_stdin(db: &Path, sql: &str) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| &result.rows)
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn run(db: &Path, sql: &str) -> Vec<executor::QueryResult> {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql).expect("statement failed")
}

fn ours(db: &Path, sql: &str) -> String {
    render(&run(db, sql))
}

fn ours_try(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).map_err(|error| error.to_string())?;
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|error| error.to_string())
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-pragmas-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("pragma.db");
    let _ = fs::remove_file(&db);
    db
}

fn wal_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push("-wal");
    PathBuf::from(name)
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

/// Runs one case in both engines on separate databases and asserts that the
/// rendered output is identical.
fn assert_matches_oracle(name: &str, sql: &str) {
    let oracle_db = setup(&format!("{name}-oracle"));
    let our_db = setup(&format!("{name}-ours"));
    let expected = sqlite3(&oracle_db, sql);
    let actual = ours(&our_db, sql);
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "pragma mismatch for {sql:?}"
    );
    cleanup(&oracle_db);
    cleanup(&our_db);
}

#[test]
fn header_integer_pragmas_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // Two's complement values within i32 round-trip; anything outside i32 is
    // stored as 0, exactly like SQLite.
    assert_matches_oracle(
        "header_integers",
        "PRAGMA user_version;\
         PRAGMA application_id;\
         PRAGMA user_version=-1;\
         PRAGMA application_id=-1;\
         PRAGMA user_version;\
         PRAGMA application_id;\
         PRAGMA user_version=2147483648;\
         PRAGMA application_id=4294967295;\
         PRAGMA user_version;\
         PRAGMA application_id;",
    );
}

#[test]
fn header_integer_pragmas_persist_across_reopen() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let oracle_db = setup("header_persist-oracle");
    let our_db = setup("header_persist-ours");
    for (db, oracle) in [(&oracle_db, true), (&our_db, false)] {
        // Each helper call opens and closes a connection, so every read below
        // observes the value written by the previous call.
        let _ = sql_or_ours(
            db,
            "PRAGMA user_version=-1; PRAGMA application_id=-1;",
            oracle,
        );
        let read = sql_or_ours(db, "PRAGMA user_version; PRAGMA application_id;", oracle);
        assert_eq!(read.trim_end(), "-1\n-1");
        let _ = sql_or_ours(
            db,
            "PRAGMA user_version=2147483648; PRAGMA application_id=4294967295;",
            oracle,
        );
        let read = sql_or_ours(db, "PRAGMA user_version; PRAGMA application_id;", oracle);
        assert_eq!(read.trim_end(), "0\n0");
    }
    cleanup(&oracle_db);
    cleanup(&our_db);
}

/// Runs `sql` in the reference engine when `oracle` is true, otherwise in ours.
fn sql_or_ours(db: &Path, sql: &str, oracle: bool) -> String {
    if oracle {
        sqlite3(db, sql)
    } else {
        ours(db, sql)
    }
}

#[test]
fn schema_version_setter_invalidates_the_schema_cache() {
    let db = setup("schema_version");
    // The setter is not a no-op: it stores the new cookie and drops the cached
    // schema, so the reload after it still sees the tables created earlier.
    let first = ours(
        &db,
        "CREATE TABLE t(a);\
         CREATE TABLE u(b);\
         PRAGMA schema_version=7;\
         PRAGMA schema_version;\
         SELECT name FROM sqlite_schema WHERE name IN ('t', 'u') ORDER BY name;",
    );
    assert_eq!(first, "7\nt\nu");

    // The cookie is in the header, so a fresh connection reads it back.
    let reopened = ours(&db, "PRAGMA schema_version; SELECT count(*) FROM t;");
    assert_eq!(reopened, "7\n0");

    // A dropped table disappears on the reload that follows the next set.
    let dropped = ours(
        &db,
        "DROP TABLE u;\
         PRAGMA schema_version=9;\
         PRAGMA schema_version;\
         SELECT name FROM sqlite_schema WHERE name IN ('t', 'u') ORDER BY name;",
    );
    assert_eq!(dropped, "9\nt");

    cleanup(&db);
}

#[test]
fn synchronous_levels_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // Our parser only accepts numeric levels: SQLite's FULL/OFF/NORMAL names
    // are rejected (reported as a gap).
    assert_matches_oracle(
        "synchronous",
        "PRAGMA synchronous;\
         PRAGMA synchronous=2;\
         PRAGMA synchronous;\
         PRAGMA synchronous=0;\
         PRAGMA synchronous;\
         PRAGMA synchronous=1;\
         PRAGMA synchronous;\
         PRAGMA synchronous=3;\
         PRAGMA synchronous;",
    );
}

#[test]
fn cache_size_setter_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    assert_matches_oracle(
        "cache_size",
        "PRAGMA cache_size; PRAGMA cache_size=-100; PRAGMA cache_size;",
    );
}

#[test]
fn journal_modes_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // Each mode runs on a fresh connection so the previous mode's (mostly
    // non-persistent) setting does not change what SQLite accepts.
    for mode in ["truncate", "persist", "memory"] {
        assert_matches_oracle(
            &format!("journal_{mode}"),
            &format!("PRAGMA journal_mode={mode}; PRAGMA journal_mode;"),
        );
    }
}

#[test]
fn journal_mode_off_is_accepted_and_echoed() {
    // SQLite only accepts OFF in some pager states (it refuses to leave
    // PERSIST/TRUNCATE and refuses on a brand-new file), and OFF is never
    // persistent. We accept it per connection and echo it back. This
    // divergence from SQLite is not documented in COMPAT.md yet.
    let db = setup("journal_off");
    assert_eq!(
        ours(&db, "PRAGMA journal_mode=off; PRAGMA journal_mode;"),
        "off\noff"
    );
    cleanup(&db);
}

#[test]
fn switching_to_wal_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let oracle_db = setup("wal_switch-oracle");
    assert_eq!(
        sqlite3(&oracle_db, "PRAGMA journal_mode=wal;").trim(),
        "wal"
    );
    cleanup(&oracle_db);

    // We can read and write existing WAL databases, but do not switch a
    // rollback-journal database into WAL mode (see COMPAT.md's WAL note).
    let our_db = setup("wal_switch-ours");
    let error = ours_try(&our_db, "PRAGMA journal_mode=wal;").unwrap_err();
    assert!(
        error.contains("WAL"),
        "expected a WAL refusal, got {error:?}"
    );
    cleanup(&our_db);
}

#[test]
fn leaving_wal_is_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = setup("wal_leave");
    let dir = dir.parent().unwrap().to_path_buf();
    let database = dir.join("oracle.db");
    let copy = dir.join("copy.db");
    let _ = fs::remove_file(&database);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(wal_path(&copy));
    // Snapshot the database and its WAL while the oracle connection is still
    // open, so the copy really is a live WAL database (the oracle deletes the
    // log when its last connection closes).
    sqlite3_stdin(
        &database,
        &format!(
            "PRAGMA journal_mode=wal;\n\
             CREATE TABLE t(x);\n\
             INSERT INTO t VALUES (1);\n\
             .shell cp {database} {copy}\n\
             .shell cp {database}-wal {copy}-wal\n",
            database = database.display(),
            copy = copy.display(),
        ),
    );

    assert_eq!(ours(&copy, "PRAGMA journal_mode;"), "wal");
    let error = ours_try(&copy, "PRAGMA journal_mode=delete;").unwrap_err();
    assert!(
        error.contains("WAL"),
        "expected a WAL refusal, got {error:?}"
    );

    cleanup(&copy);
}

#[test]
fn page_size_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // A setter is only a request: VACUUM applies it. Values that are not a
    // power of two between 512 and 65536 are ignored.
    assert_matches_oracle(
        "page_size",
        "PRAGMA page_size;\
         PRAGMA page_size=8192;\
         VACUUM;\
         PRAGMA page_size;\
         PRAGMA page_size=1234;\
         VACUUM;\
         PRAGMA page_size;",
    );
}

#[test]
fn encoding_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    assert_matches_oracle("encoding", "PRAGMA encoding;");
}

#[test]
fn introspection_pragmas_have_the_expected_shape() {
    let db = setup("shape");
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute_all(
        &mut pager,
        "CREATE TABLE t(a, b); CREATE VIEW v AS SELECT a FROM t;",
    )
    .unwrap();
    drop(pager);

    let database_list = run(&db, "PRAGMA database_list;");
    let database_list = &database_list[0];
    assert_eq!(
        database_list.columns,
        vec!["seq".to_owned(), "name".to_owned(), "file".to_owned()]
    );
    assert_eq!(database_list.rows.len(), 1);
    assert_eq!(database_list.rows[0][0], Value::Integer(0));
    assert_eq!(database_list.rows[0][1], Value::Text("main".to_owned()));

    let table_list = run(&db, "PRAGMA table_list;");
    let table_list = &table_list[0];
    assert_eq!(
        table_list.columns,
        ["schema", "name", "type", "ncol", "wr", "strict"]
            .map(str::to_owned)
            .to_vec()
    );
    let names: Vec<&str> = table_list
        .rows
        .iter()
        .map(|row| match &row[1] {
            Value::Text(name) => name.as_str(),
            other => panic!("table_list name is not text: {other:?}"),
        })
        .collect();
    for expected in ["t", "v", "sqlite_schema"] {
        assert!(names.contains(&expected), "table_list misses {expected}");
    }

    let compile_options = run(&db, "PRAGMA compile_options;");
    let compile_options = &compile_options[0];
    assert_eq!(compile_options.columns, vec!["compile_options".to_owned()]);
    // The exact options differ between engines; ours must still be non-empty.
    assert_ne!(compile_options.rows.len(), 0);
    assert!(compile_options.rows.iter().all(|row| row.len() == 1));

    cleanup(&db);
}

#[test]
fn foreign_keys_setter_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // The setting is per connection and cannot change inside a transaction.
    assert_matches_oracle(
        "foreign_keys",
        "PRAGMA foreign_keys;\
         PRAGMA foreign_keys=ON;\
         PRAGMA foreign_keys;\
         BEGIN;\
         PRAGMA foreign_keys=OFF;\
         PRAGMA foreign_keys;\
         COMMIT;\
         PRAGMA foreign_keys;\
         PRAGMA foreign_keys=OFF;\
         PRAGMA foreign_keys;",
    );
}

#[test]
fn defer_foreign_keys_in_a_transaction_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // Inside a transaction the setting is mutable and is reset by COMMIT.
    // (Outside one, our implicit statement transaction resets it right away,
    // while SQLite keeps it until the next transaction ends: reported gap.)
    assert_matches_oracle(
        "defer_foreign_keys",
        "PRAGMA defer_foreign_keys;\
         BEGIN;\
         PRAGMA defer_foreign_keys=ON;\
         PRAGMA defer_foreign_keys;\
         PRAGMA defer_foreign_keys=OFF;\
         PRAGMA defer_foreign_keys;\
         COMMIT;\
         PRAGMA defer_foreign_keys;",
    );
}

#[test]
fn integrity_checks_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // The (N) argument caps the number of reported problems; a valid database
    // still reports a single "ok" row.
    assert_matches_oracle(
        "integrity",
        "CREATE TABLE t(a);\
         INSERT INTO t VALUES (1);\
         PRAGMA integrity_check;\
         PRAGMA integrity_check(1);\
         PRAGMA quick_check;\
         PRAGMA quick_check(5);",
    );
}
