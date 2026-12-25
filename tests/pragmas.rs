//! Differential tests for `PRAGMA` setters and introspection.
//!
//! Each case runs the same script in our engine and in the reference SQLite
//! CLI and compares the rendered list-mode output, unless SQLite handles the
//! pragma differently; those cases assert our documented behaviour instead
//! and say why.

use std::{
    ffi::OsString,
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
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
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
fn schema_version_setter_is_ignored_like_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // SQLite 3.55 ignores `PRAGMA schema_version=N`; the cookie only moves
    // when the schema itself changes.
    assert_matches_oracle(
        "schema_version_setter",
        "PRAGMA schema_version;\
         CREATE TABLE t(a); PRAGMA schema_version;\
         PRAGMA schema_version=7; PRAGMA schema_version;\
         DROP TABLE t; PRAGMA schema_version;",
    );
}

#[test]
fn fresh_database_header_pragmas_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    assert_matches_oracle(
        "fresh_header",
        "PRAGMA schema_version; PRAGMA page_size; PRAGMA user_version;\
         PRAGMA application_id; PRAGMA auto_vacuum; PRAGMA encoding;\
         PRAGMA journal_mode; PRAGMA freelist_count;",
    );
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
fn journal_mode_off_is_refused_like_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // This SQLite build never switches to OFF: it reports the current mode.
    assert_matches_oracle(
        "journal_off",
        "PRAGMA journal_mode=off; PRAGMA journal_mode;",
    );
}

#[test]
fn switching_to_wal_round_trips() {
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

    let our_db = setup("wal_switch-ours");
    assert_eq!(ours(&our_db, "PRAGMA journal_mode=wal;"), "wal");
    // The log exists and the mode survives a new connection.
    assert!(wal_path(&our_db).exists(), "the WAL file was not created");
    assert_eq!(ours(&our_db, "PRAGMA journal_mode;"), "wal");
    // Data written in WAL mode is readable and durable.
    ours(&our_db, "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2);");
    assert_eq!(
        ours(&our_db, "PRAGMA journal_mode; SELECT x FROM t;"),
        "wal\n1\n2"
    );
    cleanup(&our_db);
}

#[test]
fn leaving_wal_checkpoints_and_removes_the_log() {
    let our_db = setup("wal_leave-ours");
    ours(
        &our_db,
        "PRAGMA journal_mode=wal; CREATE TABLE t(x); INSERT INTO t VALUES (1);",
    );
    assert!(wal_path(&our_db).exists());
    assert_eq!(ours(&our_db, "PRAGMA journal_mode=delete;"), "delete");
    assert!(
        !wal_path(&our_db).exists(),
        "the WAL file survived the switch"
    );
    // The data was checkpointed into the main database.
    assert_eq!(
        ours(&our_db, "PRAGMA journal_mode; SELECT x FROM t;"),
        "delete\n1"
    );
    cleanup(&our_db);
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
fn page_size_setter_applies_to_an_empty_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // On an empty database the new size takes effect at once; once a table
    // exists a later setter is ignored until VACUUM.
    assert_matches_oracle(
        "page_size_empty",
        "PRAGMA page_size=8192; PRAGMA page_size;\
         CREATE TABLE t(a); PRAGMA page_size;\
         PRAGMA page_size=1024; PRAGMA page_size;",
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
    /// Handled on purpose with no effect beyond storing the value, for a
    /// documented reason.
    ImplementedNoop,
}

use Status::{ImplementedNoop, ImplementedReal};

/// The pragma matrix: every name from the oracle's `PRAGMA pragma_list;`.
const MATRIX: &[(&str, Status)] = &[
    ("analysis_limit", ImplementedNoop), // stored; ANALYZE is not implemented
    ("application_id", ImplementedReal),
    ("auto_vacuum", ImplementedReal),
    ("automatic_index", ImplementedNoop), // stored; the planner never reads it
    ("busy_timeout", ImplementedNoop),    // stored; locks are taken at open
    ("cache_size", ImplementedReal),
    ("cache_spill", ImplementedNoop), // stored; the pager never spills early
    ("case_sensitive_like", ImplementedNoop), // stored; LIKE ignores it
    ("cell_size_check", ImplementedNoop), // debug builds only
    ("checkpoint_fullfsync", ImplementedNoop), // no effect on Linux
    ("collation_list", ImplementedReal),
    ("compile_options", ImplementedReal),
    ("count_changes", ImplementedNoop), // stored; result formatting is elsewhere
    ("data_version", ImplementedReal),
    ("database_list", ImplementedReal),
    ("default_cache_size", ImplementedReal),
    ("defer_foreign_keys", ImplementedReal),
    ("empty_result_callbacks", ImplementedNoop), // C-API callback flag
    ("encoding", ImplementedReal),
    ("foreign_key_check", ImplementedReal),
    ("foreign_key_list", ImplementedReal),
    ("foreign_keys", ImplementedReal),
    ("freelist_count", ImplementedReal),
    ("full_column_names", ImplementedNoop), // stored; column naming is elsewhere
    ("fullfsync", ImplementedNoop),         // no effect outside macOS
    ("function_list", ImplementedReal),
    ("hard_heap_limit", ImplementedNoop), // stored; no allocator hook
    ("ignore_check_constraints", ImplementedNoop), // stored; CHECK ignores it
    ("incremental_vacuum", ImplementedReal),
    ("index_info", ImplementedReal),
    ("index_list", ImplementedReal),
    ("index_xinfo", ImplementedReal),
    ("integrity_check", ImplementedReal),
    ("journal_mode", ImplementedReal),
    ("journal_size_limit", ImplementedReal), // caps a PERSIST-mode journal
    ("legacy_alter_table", ImplementedNoop), // stored; ALTER always rewrites
    ("locking_mode", ImplementedNoop),       // stored; locks are taken at open
    ("max_page_count", ImplementedReal),
    ("mmap_size", ImplementedNoop),   // no memory-mapped I/O
    ("module_list", ImplementedReal), // empty until virtual tables land
    ("optimize", ImplementedNoop),    // no ANALYZE statistics yet
    ("page_count", ImplementedReal),
    ("page_size", ImplementedReal),
    ("pragma_list", ImplementedReal),
    ("query_only", ImplementedReal),
    ("quick_check", ImplementedReal),
    ("read_uncommitted", ImplementedNoop), // stored; needs shared cache
    ("recursive_triggers", ImplementedReal),
    ("reverse_unordered_selects", ImplementedNoop), // stored; output order is elsewhere
    ("schema_version", ImplementedReal),
    ("secure_delete", ImplementedReal),
    ("short_column_names", ImplementedNoop), // stored; column naming is elsewhere
    ("shrink_memory", ImplementedNoop),      // our cache is already bounded
    ("soft_heap_limit", ImplementedNoop),    // stored; no allocator hook
    ("synchronous", ImplementedReal),
    ("table_info", ImplementedReal),
    ("table_list", ImplementedReal),
    ("table_xinfo", ImplementedReal),
    ("temp_store", ImplementedReal), // selects the TEMP database storage
    ("temp_store_directory", ImplementedReal), // where a FILE TEMP database lives
    ("threads", ImplementedNoop),    // single-threaded engine
    ("trusted_schema", ImplementedNoop), // stored; schema functions unguarded
    ("user_version", ImplementedReal),
    ("wal_autocheckpoint", ImplementedReal),
    ("wal_checkpoint", ImplementedReal),
    ("writable_schema", ImplementedNoop), // flag round-trips; no direct edits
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
    assert_eq!(count(ImplementedReal), 41);
    assert_eq!(count(ImplementedNoop), 25);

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
    assert_eq!(
        render(&collations),
        "0|decimal\n1|BINARY\n2|NOCASE\n3|RTRIM\n4|uint"
    );

    let modules = run(&db, "PRAGMA module_list;");
    assert_eq!(modules[0].columns, vec!["name".to_owned()]);
    let module_names: Vec<&str> = modules[0]
        .rows
        .iter()
        .filter_map(|row| match row.first() {
            Some(Value::Text(name)) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert!(module_names.contains(&"generate_series"));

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
fn auto_vacuum_setter_applies_only_to_an_empty_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // On an empty database the mode is stored immediately.
    assert_matches_oracle(
        "auto_vacuum_empty",
        "PRAGMA auto_vacuum=FULL; PRAGMA auto_vacuum;\
         PRAGMA auto_vacuum=INCREMENTAL; PRAGMA auto_vacuum;",
    );

    // Once the database holds pages, SQLite defers the change to VACUUM.
    let db = setup("auto_vacuum_nonempty");
    sqlite3(&db, "CREATE TABLE t(a);");
    assert_eq!(
        ours(&db, "PRAGMA auto_vacuum=FULL; PRAGMA auto_vacuum;"),
        "0"
    );
    cleanup(&db);
}

#[test]
fn mmap_size_and_threads_round_trip_like_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // mmap_size is only a hint (this engine never maps the file), but the
    // value round-trips exactly as SQLite reports it. threads is unused by
    // the single-threaded engine but is stored and echoed.
    assert_matches_oracle(
        "mmap_threads",
        "PRAGMA mmap_size; PRAGMA threads;\
         PRAGMA mmap_size=1000000; PRAGMA mmap_size;\
         PRAGMA mmap_size=-5; PRAGMA mmap_size;\
         PRAGMA threads=4; PRAGMA threads;",
    );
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
fn connection_setting_pragmas_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // Every connection setting, read then set then read. The oracle and this
    // engine run the same script on separate fresh databases.
    assert_matches_oracle(
        "connection_settings",
        "PRAGMA busy_timeout; PRAGMA busy_timeout=5000; PRAGMA busy_timeout;\
         PRAGMA busy_timeout=-5; PRAGMA busy_timeout;\
         PRAGMA cache_spill; PRAGMA cache_spill=0; PRAGMA cache_spill;\
         PRAGMA journal_size_limit; PRAGMA journal_size_limit=1000; PRAGMA journal_size_limit;\
         PRAGMA data_version;\
         PRAGMA query_only; PRAGMA query_only=1; PRAGMA query_only; PRAGMA query_only=0;\
         PRAGMA secure_delete; PRAGMA secure_delete=fast; PRAGMA secure_delete;\
         PRAGMA secure_delete=1; PRAGMA secure_delete; PRAGMA secure_delete=0;\
         PRAGMA temp_store; PRAGMA temp_store=2; PRAGMA temp_store; PRAGMA temp_store=5; PRAGMA temp_store;\
         PRAGMA wal_autocheckpoint; PRAGMA wal_autocheckpoint=500; PRAGMA wal_autocheckpoint;\
         PRAGMA wal_autocheckpoint=-5; PRAGMA wal_autocheckpoint;\
         PRAGMA locking_mode; PRAGMA locking_mode=exclusive; PRAGMA locking_mode;\
         PRAGMA locking_mode=bogus; PRAGMA locking_mode;\
         PRAGMA max_page_count; PRAGMA max_page_count=100; PRAGMA max_page_count;\
         PRAGMA max_page_count=0; PRAGMA max_page_count; PRAGMA max_page_count=1000;\
         PRAGMA read_uncommitted; PRAGMA read_uncommitted=1; PRAGMA read_uncommitted;\
         PRAGMA reverse_unordered_selects; PRAGMA reverse_unordered_selects=1; PRAGMA reverse_unordered_selects;\
         PRAGMA automatic_index; PRAGMA automatic_index=0; PRAGMA automatic_index;\
         PRAGMA count_changes; PRAGMA count_changes=1; PRAGMA count_changes;\
         PRAGMA full_column_names; PRAGMA full_column_names=1; PRAGMA full_column_names;\
         PRAGMA short_column_names; PRAGMA short_column_names=0; PRAGMA short_column_names;\
         PRAGMA empty_result_callbacks; PRAGMA empty_result_callbacks=1; PRAGMA empty_result_callbacks;\
         PRAGMA legacy_alter_table; PRAGMA legacy_alter_table=1; PRAGMA legacy_alter_table;\
         PRAGMA trusted_schema; PRAGMA trusted_schema=1; PRAGMA trusted_schema;\
         PRAGMA ignore_check_constraints; PRAGMA ignore_check_constraints=1; PRAGMA ignore_check_constraints;\
         PRAGMA cell_size_check; PRAGMA cell_size_check=1; PRAGMA cell_size_check;\
         PRAGMA fullfsync; PRAGMA fullfsync=1; PRAGMA fullfsync;\
         PRAGMA checkpoint_fullfsync; PRAGMA checkpoint_fullfsync=1; PRAGMA checkpoint_fullfsync;\
         PRAGMA analysis_limit; PRAGMA analysis_limit=100; PRAGMA analysis_limit;\
         PRAGMA hard_heap_limit; PRAGMA hard_heap_limit=1000000; PRAGMA hard_heap_limit;\
         PRAGMA soft_heap_limit; PRAGMA soft_heap_limit=1000000; PRAGMA soft_heap_limit;\
         PRAGMA writable_schema; PRAGMA writable_schema=1; PRAGMA writable_schema;\
         PRAGMA case_sensitive_like=1; PRAGMA case_sensitive_like;\
         PRAGMA temp_store_directory; PRAGMA temp_store_directory='/tmp'; PRAGMA temp_store_directory;\
         PRAGMA busy_timeout=abc; PRAGMA busy_timeout;\
         PRAGMA temp_store=-1; PRAGMA temp_store;\
         PRAGMA max_page_count=abc; PRAGMA max_page_count;\
         PRAGMA secure_delete=abc; PRAGMA secure_delete;\
         PRAGMA wal_autocheckpoint=abc; PRAGMA wal_autocheckpoint;\
         PRAGMA analysis_limit=-5; PRAGMA analysis_limit;\
         PRAGMA threads=-2; PRAGMA threads;",
    );
}

#[test]
fn memory_database_pragma_defaults_match_reference_sqlite() {
    let mut pager = Pager::open_memory().unwrap();
    let results = executor::execute_all(
        &mut pager,
        "PRAGMA cache_size; PRAGMA journal_mode; PRAGMA mmap_size;",
    )
    .unwrap();
    // SQLite reports -2000 KiB and the memory journal, and no mmap row at all
    // for an in-memory database.
    assert_eq!(render(&results), "-2000\nmemory");
}

#[test]
fn auto_vacuum_on_an_empty_database_survives_creation() {
    let db = setup("auto_vacuum_persist");
    let first = ours(
        &db,
        "PRAGMA auto_vacuum=INCREMENTAL;\
         CREATE TABLE t(a); INSERT INTO t VALUES (1);\
         PRAGMA auto_vacuum;",
    );
    assert_eq!(first.trim(), "2");
    // The mode is part of the file header, so a new connection sees it too.
    assert_eq!(
        ours(&db, "PRAGMA auto_vacuum; SELECT count(*) FROM t;"),
        "2\n1"
    );
    cleanup(&db);
}

#[test]
fn wal_autocheckpoint_bounds_the_log() {
    let db = setup("wal_autocheckpoint");
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute_all(
        &mut pager,
        "PRAGMA journal_mode=wal; CREATE TABLE t(a); INSERT INTO t VALUES (1);",
    )
    .unwrap();
    assert!(pager.wal_frame_count() > 0, "the WAL should hold frames");
    executor::execute_all(
        &mut pager,
        "PRAGMA wal_autocheckpoint=1; INSERT INTO t VALUES (2);",
    )
    .unwrap();
    assert_eq!(
        pager.wal_frame_count(),
        0,
        "the automatic checkpoint did not run"
    );
    drop(pager);
    cleanup(&db);
}

#[test]
fn wal_checkpoint_through_sql_checkpoints() {
    let db = setup("wal_checkpoint_sql");
    let mut pager = Pager::open_or_create(&db).unwrap();
    executor::execute_all(
        &mut pager,
        "PRAGMA journal_mode=wal; CREATE TABLE t(a); INSERT INTO t VALUES (1);",
    )
    .unwrap();
    assert!(pager.wal_frame_count() > 0);
    let results = executor::execute_all(&mut pager, "PRAGMA wal_checkpoint;").unwrap();
    let rendered = render(&results);
    assert!(
        rendered.starts_with("0|"),
        "checkpoint did not report success: {rendered}"
    );
    assert_eq!(pager.wal_frame_count(), 0, "the log was not checkpointed");
    assert_eq!(
        render(&executor::execute_all(&mut pager, "SELECT a FROM t;").unwrap()),
        "1"
    );
    drop(pager);
    cleanup(&db);
}

#[test]
fn query_only_refuses_writes() {
    let db = setup("query_only");
    let error = ours_try(
        &db,
        "CREATE TABLE t(a); PRAGMA query_only=1; INSERT INTO t VALUES (1);",
    )
    .unwrap_err();
    assert!(
        error.contains("attempt to write a readonly database"),
        "unexpected error: {error:?}"
    );
    // VACUUM writes too, and is refused the same way.
    let error = ours_try(&db, "PRAGMA query_only=1; VACUUM;").unwrap_err();
    assert!(
        error.contains("attempt to write a readonly database"),
        "unexpected error: {error:?}"
    );
    // Turning it back off allows the write.
    assert_eq!(
        ours(
            &db,
            "PRAGMA query_only=0; INSERT INTO t VALUES (2); SELECT * FROM t;"
        ),
        "2"
    );
    cleanup(&db);
}

#[test]
fn max_page_count_limits_growth() {
    let db = setup("max_page_count");
    let pages = ours(
        &db,
        "CREATE TABLE t(x); INSERT INTO t VALUES('a'); PRAGMA page_count;",
    );
    let pages: u32 = pages.trim().parse().unwrap();
    let error = ours_try(
        &db,
        &format!(
            "PRAGMA max_page_count={pages};\
             INSERT INTO t VALUES (hex(randomblob(5000)));"
        ),
    )
    .unwrap_err();
    assert!(
        error.contains("database or disk is full"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        ours(&db, "PRAGMA page_count; SELECT count(*) FROM t;"),
        format!("{pages}\n1")
    );
    cleanup(&db);
}

#[test]
fn journal_size_limit_caps_a_persistent_journal() {
    let db = setup("journal_size_limit");
    ours(
        &db,
        "PRAGMA journal_mode=persist;\
         PRAGMA journal_size_limit=512;\
         CREATE TABLE t(a); INSERT INTO t VALUES (1);",
    );
    let journal = PathBuf::from(format!("{}-journal", db.display()));
    let len = fs::metadata(&journal)
        .expect("persist keeps the journal")
        .len();
    assert_eq!(len, 512, "the journal was not truncated to the limit");
    cleanup(&db);
}

#[test]
fn secure_delete_zeroes_freed_pages() {
    let db = setup("secure_delete");
    let mut pager = Pager::open_or_create(&db).unwrap();
    pager.settings_mut().secure_delete = 1;
    let page = pager.allocate_page().unwrap();
    let page_size = pager.header().page_size as usize;
    pager.write_page(page, &vec![0xAB; page_size]).unwrap();
    pager.commit().unwrap();
    pager.free_page(page).unwrap();
    pager.commit().unwrap();
    let freed = pager.read_page(page).unwrap();
    assert!(
        freed.iter().all(|&byte| byte == 0),
        "secure_delete left old bytes on the freed page"
    );
    drop(pager);
    cleanup(&db);
}

#[test]
fn data_version_ignores_this_connections_own_writes() {
    let db = setup("data_version");
    let mut pager = Pager::open_or_create(&db).unwrap();
    let before = pager.data_version();
    executor::execute_all(&mut pager, "CREATE TABLE t(a); INSERT INTO t VALUES (1);").unwrap();
    assert_eq!(
        pager.data_version(),
        before,
        "own writes bumped data_version"
    );
    drop(pager);
    cleanup(&db);
}

#[test]
fn table_list_name_filter_uses_legacy_schema_table_name() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    // SQLite's PRAGMA table_list(name) filter matches the legacy schema-table
    // names (sqlite_master / sqlite_temp_master), not the canonical
    // sqlite_schema / sqlite_temp_schema names, even though the rows are
    // reported as sqlite_schema / sqlite_temp_schema.
    assert_matches_oracle(
        "table_list_name_filter",
        "CREATE TABLE t(x);\
         PRAGMA table_list('sqlite_schema');\
         PRAGMA table_list('sqlite_master');\
         PRAGMA table_list('sqlite_temp_schema');\
         PRAGMA table_list('sqlite_temp_master');\
         PRAGMA table_list('t');\
         PRAGMA table_list('T');\
         PRAGMA table_list('nosuch');",
    );
}
