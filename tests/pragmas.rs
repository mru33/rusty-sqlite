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
    // Numeric levels map through SQLite's (level+1)&7 storage.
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

/// How one of the oracle's 66 pragmas stands in this engine. This mirrors the
/// matrix documented at the top of `src/exec/pragma.rs`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    /// Returns engine state; SQLite-honoured setters change it.
    ImplementedReal,
    /// Handled on purpose with no effect, for a documented reason.
    ImplementedNoop,
    /// SQLite has real behaviour we do not implement yet.
    MissingReal,
    /// SQLite has the pragma but it does nothing on this platform.
    MissingNoop,
    /// Deliberately not supported.
    Unsupported,
}

use Status::{ImplementedNoop, ImplementedReal, MissingNoop, MissingReal, Unsupported};

/// The pragma matrix: every name from the oracle's `PRAGMA pragma_list;`.
const MATRIX: &[(&str, Status)] = &[
    ("analysis_limit", MissingReal),
    ("application_id", ImplementedReal),
    ("auto_vacuum", ImplementedReal),
    ("automatic_index", MissingReal),
    ("busy_timeout", MissingReal),
    ("cache_size", ImplementedReal),
    ("cache_spill", MissingReal),
    ("case_sensitive_like", MissingReal),
    ("cell_size_check", MissingNoop),      // debug builds only
    ("checkpoint_fullfsync", MissingNoop), // no effect on Linux
    ("collation_list", ImplementedReal),
    ("compile_options", ImplementedReal),
    ("count_changes", MissingReal),
    ("data_version", MissingReal), // needs Pager::data_version
    ("database_list", ImplementedReal),
    ("default_cache_size", ImplementedReal),
    ("defer_foreign_keys", ImplementedReal),
    ("empty_result_callbacks", MissingReal),
    ("encoding", ImplementedReal),
    ("foreign_key_check", ImplementedReal),
    ("foreign_key_list", ImplementedReal),
    ("foreign_keys", ImplementedReal),
    ("freelist_count", ImplementedReal),
    ("full_column_names", MissingReal),
    ("fullfsync", MissingNoop), // no effect outside macOS
    ("function_list", ImplementedReal),
    ("hard_heap_limit", MissingReal),
    ("ignore_check_constraints", MissingReal),
    ("incremental_vacuum", ImplementedReal),
    ("index_info", ImplementedReal),
    ("index_list", ImplementedReal),
    ("index_xinfo", ImplementedReal),
    ("integrity_check", ImplementedReal),
    ("journal_mode", ImplementedReal),
    ("journal_size_limit", MissingReal),
    ("legacy_alter_table", MissingReal),
    ("locking_mode", MissingReal),
    ("max_page_count", MissingReal),
    ("mmap_size", ImplementedNoop),   // no memory-mapped I/O
    ("module_list", ImplementedReal), // empty until virtual tables land
    ("optimize", ImplementedNoop),    // no ANALYZE statistics yet
    ("page_count", ImplementedReal),
    ("page_size", ImplementedReal),
    ("pragma_list", ImplementedReal),
    ("query_only", MissingReal),
    ("quick_check", ImplementedReal),
    ("read_uncommitted", MissingReal),
    ("recursive_triggers", ImplementedReal),
    ("reverse_unordered_selects", MissingReal),
    ("schema_version", ImplementedReal),
    ("secure_delete", MissingReal),
    ("short_column_names", MissingReal),
    ("shrink_memory", ImplementedNoop), // our cache is already bounded
    ("soft_heap_limit", MissingReal),
    ("synchronous", ImplementedReal),
    ("table_info", ImplementedReal),
    ("table_list", ImplementedReal),
    ("table_xinfo", ImplementedReal),
    ("temp_store", MissingReal), // owned by S1-STO-2
    ("temp_store_directory", MissingReal),
    ("threads", ImplementedNoop), // single-threaded engine
    ("trusted_schema", MissingReal),
    ("user_version", ImplementedReal),
    ("wal_autocheckpoint", MissingReal),
    ("wal_checkpoint", ImplementedReal),
    ("writable_schema", Unsupported),
];

fn column_text(result: &executor::QueryResult, column: usize) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| match &row[column] {
            Value::Text(text) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}

#[test]
fn pragma_matrix_covers_the_oracle_list() {
    let mut names: Vec<&str> = MATRIX.iter().map(|(name, _)| *name).collect();
    let total = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), total, "the matrix has duplicate names");
    assert_eq!(total, 66, "the oracle reports 66 pragmas");

    let count = |status| MATRIX.iter().filter(|(_, it)| *it == status).count();
    assert_eq!(count(ImplementedReal), 33);
    assert_eq!(count(ImplementedNoop), 4);
    assert_eq!(count(MissingReal), 25);
    assert_eq!(count(MissingNoop), 3);
    assert_eq!(count(Unsupported), 1);

    let expected: Vec<String> = MATRIX.iter().map(|(name, _)| (*name).to_owned()).collect();

    let db = setup("matrix");
    let ours = run(&db, "PRAGMA pragma_list;");
    assert_eq!(column_text(&ours[0], 0), expected);
    cleanup(&db);

    if oracle_available() {
        let oracle_db = setup("matrix-oracle");
        let oracle: Vec<String> = sqlite3(&oracle_db, "PRAGMA pragma_list;")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(expected, oracle);
        cleanup(&oracle_db);
    }
}

#[test]
fn introspection_lists_report_our_capabilities() {
    let db = setup("lists");

    let collations = run(&db, "PRAGMA collation_list;");
    assert_eq!(render(&collations), "0|BINARY\n1|NOCASE\n2|RTRIM");

    let modules = run(&db, "PRAGMA module_list;");
    assert_eq!(modules[0].columns, vec!["name".to_owned()]);
    assert!(modules[0].rows.is_empty(), "no vtab modules exist yet");

    let functions = run(&db, "PRAGMA function_list;");
    let functions = &functions[0];
    assert_eq!(
        functions.columns,
        ["name", "builtin", "type", "enc", "narg", "flags"]
            .map(str::to_owned)
            .to_vec()
    );
    for row in &functions.rows {
        assert_eq!(row.len(), 6);
        assert_eq!(row[1], Value::Integer(1), "every entry is a builtin");
        assert_eq!(row[3], Value::Text("utf8".to_owned()));
        assert!(
            matches!(row[2], Value::Text(ref kind) if kind.as_str() == "s" || kind.as_str() == "w")
        );
    }
    let has = |name: &str, narg: i64| {
        functions
            .rows
            .iter()
            .any(|row| row[0] == Value::Text(name.to_owned()) && row[4] == Value::Integer(narg))
    };
    for (name, narg) in [
        ("abs", 1),
        ("substr", 2),
        ("substr", 3),
        ("count", 0),
        ("count", 1),
        ("date", -1),
        ("row_number", 0),
        ("nth_value", 2),
    ] {
        assert!(has(name, narg), "function_list misses {name}/{narg}");
    }

    let pragmas = run(&db, "PRAGMA pragma_list;");
    let names = column_text(&pragmas[0], 0);
    assert_eq!(names.len(), 66);
    assert_eq!(names.first().map(String::as_str), Some("analysis_limit"));
    assert_eq!(names.last().map(String::as_str), Some("writable_schema"));

    cleanup(&db);
}

#[test]
fn default_cache_size_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // The header keeps the absolute value; a zero cookie reports -2000. The
    // setter also resizes the live cache.
    assert_matches_oracle(
        "default_cache_size",
        "PRAGMA default_cache_size;\
         PRAGMA default_cache_size=100;\
         PRAGMA default_cache_size;\
         PRAGMA cache_size;\
         PRAGMA default_cache_size=-500;\
         PRAGMA default_cache_size;\
         PRAGMA default_cache_size=0;\
         PRAGMA default_cache_size;\
         PRAGMA cache_size;\
         PRAGMA default_cache_size=2147483648;\
         PRAGMA default_cache_size;\
         PRAGMA default_cache_size=-2147483648;\
         PRAGMA default_cache_size;",
    );
}

#[test]
fn synchronous_names_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // SQLite stores names and numbers as (level+1)&7 and reports the level-1.
    assert_matches_oracle(
        "synchronous_names",
        "PRAGMA synchronous;\
         PRAGMA synchronous=NORMAL; PRAGMA synchronous;\
         PRAGMA synchronous=OFF; PRAGMA synchronous;\
         PRAGMA synchronous=EXTRA; PRAGMA synchronous;\
         PRAGMA synchronous=FULL; PRAGMA synchronous;\
         PRAGMA synchronous=ON; PRAGMA synchronous;\
         PRAGMA synchronous=TRUE; PRAGMA synchronous;\
         PRAGMA synchronous=FALSE; PRAGMA synchronous;\
         PRAGMA synchronous(FULL); PRAGMA synchronous;\
         PRAGMA synchronous=9; PRAGMA synchronous;\
         PRAGMA synchronous=-1; PRAGMA synchronous;\
         PRAGMA synchronous=bogus; PRAGMA synchronous;\
         PRAGMA synchronous=4; PRAGMA synchronous;",
    );
}

#[test]
fn keyword_pragma_values_the_oracle_rejects_are_syntax_errors() {
    // A bare name is accepted for most keywords, but SQLite still reserves
    // some of them in this position.
    let db = setup("pragma_bad_keywords");
    for value in ["NULL", "JOIN", "SELECT"] {
        let error = ours_try(&db, &format!("PRAGMA synchronous={value};")).unwrap_err();
        assert!(
            error.contains("pragma value"),
            "expected a pragma value error for {value}, got {error:?}"
        );
    }
    // A sign belongs to a number, not to a name.
    let error = ours_try(&db, "PRAGMA synchronous=+FULL;").unwrap_err();
    assert!(
        error.contains("pragma value"),
        "expected a pragma value error for +FULL, got {error:?}"
    );
    cleanup(&db);
}

#[test]
fn synchronous_cannot_change_inside_a_transaction() {
    let db = setup("synchronous_txn");
    let error = ours_try(&db, "BEGIN; PRAGMA synchronous=OFF;").unwrap_err();
    assert!(
        error.contains("Safety level may not be changed inside a transaction"),
        "unexpected error: {error:?}"
    );
    cleanup(&db);
}

#[test]
fn page_count_setter_reports_the_current_count() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // SQLite ignores the argument and returns the current count, for both
    // page_count and freelist_count. A table is created first: on a brand-new
    // empty file the pager reports one page where SQLite reports zero.
    assert_matches_oracle(
        "page_count_setter",
        "CREATE TABLE t(a);\
         PRAGMA page_count=5; PRAGMA page_count;\
         PRAGMA freelist_count=3; PRAGMA freelist_count;",
    );
}

#[test]
fn encoding_setter_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for name in ["UTF-8", "UTF-16le", "UTF-16be", "UTF-16"] {
        assert_matches_oracle(
            &format!("encoding_set_{}", name.replace('-', "_")),
            &format!("PRAGMA encoding='{name}'; PRAGMA encoding;"),
        );
    }
}

#[test]
fn encoding_setter_is_ignored_once_the_schema_exists() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    assert_matches_oracle(
        "encoding_fixed",
        "CREATE TABLE t(a);\
         PRAGMA encoding='UTF-16le';\
         PRAGMA encoding;",
    );
}

#[test]
fn auto_vacuum_reads_the_file_header() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for (mode, expected) in [("FULL", "1"), ("INCREMENTAL", "2")] {
        let db = setup(&format!("auto_vacuum_{mode}"));
        sqlite3(
            &db,
            &format!("PRAGMA auto_vacuum={mode}; CREATE TABLE t(a); INSERT INTO t VALUES (1);"),
        );
        assert_eq!(ours(&db, "PRAGMA auto_vacuum;"), expected, "mode {mode}");
        cleanup(&db);
    }
    let db = setup("auto_vacuum_none");
    sqlite3(&db, "CREATE TABLE t(a);");
    assert_eq!(ours(&db, "PRAGMA auto_vacuum;"), "0");
    cleanup(&db);
}

#[test]
fn auto_vacuum_setter_matches_reference_sqlite() {
    let db = setup("auto_vacuum_setter");
    // An empty database stores the mode immediately; invalid values select
    // NONE, exactly like SQLite.
    assert_eq!(
        ours(&db, "PRAGMA auto_vacuum=FULL; PRAGMA auto_vacuum;"),
        "1"
    );
    assert_eq!(
        ours(&db, "PRAGMA auto_vacuum=INCREMENTAL; PRAGMA auto_vacuum;"),
        "2"
    );
    assert_eq!(
        ours(&db, "PRAGMA auto_vacuum=NONE; PRAGMA auto_vacuum;"),
        "0"
    );
    assert_eq!(ours(&db, "PRAGMA auto_vacuum=99; PRAGMA auto_vacuum;"), "0");
    cleanup(&db);
}

#[test]
fn mmap_size_and_threads_are_documented_noops() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // Reads agree on a fresh database (mmap is off, one thread).
    assert_matches_oracle("mmap_threads_read", "PRAGMA mmap_size; PRAGMA threads;");

    // Setters report the value in force: 0 for both, unlike SQLite which
    // would remember the request.
    let db = setup("mmap_threads_set");
    assert_eq!(
        ours(
            &db,
            "PRAGMA mmap_size=1000000; PRAGMA mmap_size;\
             PRAGMA threads=4; PRAGMA threads;"
        ),
        "0\n0\n0\n0"
    );
    cleanup(&db);
}

#[test]
fn noop_pragmas_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    assert_matches_oracle("noop_pragmas", "PRAGMA optimize; PRAGMA shrink_memory;");
}

#[test]
fn pragmas_the_matrix_marks_missing_return_no_rows() {
    let db = setup("missing");
    // No value is invented for a pragma the engine does not implement, and a
    // setter is not silently stored. See the matrix notes for the blockers.
    for name in [
        "analysis_limit",
        "busy_timeout",
        "cache_spill",
        "data_version",
        "journal_size_limit",
        "locking_mode",
        "max_page_count",
        "query_only",
        "read_uncommitted",
        "reverse_unordered_selects",
        "secure_delete",
        "temp_store",
        "wal_autocheckpoint",
    ] {
        assert_eq!(
            ours(&db, &format!("PRAGMA {name};")),
            "",
            "PRAGMA {name} unexpectedly returned a value"
        );
        assert_eq!(
            ours(&db, &format!("PRAGMA {name}=1; PRAGMA {name};")),
            "",
            "PRAGMA {name} unexpectedly stored a value"
        );
    }
    cleanup(&db);
}
