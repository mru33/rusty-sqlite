//! Integration tests for the `STRICT_SUBTYPE` compile option and the
//! compile-option reporting surfaces, checked against SQLite 3.55.0.
//!
//! The C ABI entry points (`sqlite3_compileoption_used()` and
//! `sqlite3_compileoption_get()`) live in the separate `rusty-sqlite-ffi`
//! crate, which the root package does not depend on. The root test target
//! therefore exercises the SQL-level functions (`sqlite_compileoption_used`
//! and `sqlite_compileoption_get`, without the `sqlite3` prefix used by the
//! C API) and the CLI; the FFI crate covers the C entry points in
//! `crates/rusty-sqlite-ffi/tests/ffi_compile_options.rs`.
//!
//! Note: SQLite does not define a SQL function named
//! `sqlite3_compileoption_used`; that name belongs to the C API. The SQL
//! spelling is `sqlite_compileoption_used`, which is what these tests run.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The pinned SQLite 3.55.0 reference shell, resolved from the crate root.
const ORACLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");

/// All temporary databases live below this directory and are removed on drop.
const TEMP_ROOT: &str = "/tmp/opencode";

const STRICT_SUBTYPE: &str = "STRICT_SUBTYPE";

/// Options the reference build reports but this engine deliberately does not.
const ORACLE_ONLY_OPTIONS: [&str; 7] = [
    "COMPILER=gcc-13.3.0",
    "DIRECT_OVERFLOW_READ",
    "ENABLE_CARRAY",
    "ENABLE_EXPLAIN_COMMENTS",
    "MALLOC_SOFT_LIMIT=1024",
    "MAX_VDBE_OP=250000000",
    "MUTEX_PTHREADS",
];

fn ours() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

fn oracle_available() -> bool {
    Path::new(ORACLE).exists()
}

fn option_name(option: &str) -> &str {
    option.split('=').next().unwrap_or(option)
}

/// A temporary database directory under `/tmp/opencode`, cleaned up on drop.
struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-compile-options-subtype-parity-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        let path = dir.join("test.db");
        Self { dir, path }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs one SQL statement through a CLI binary against `db` and returns
/// stdout, trimmed of the trailing newline.
fn run_sql(program: &str, db: &Path, sql: &str) -> String {
    let output = Command::new(program)
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to start CLI");
    assert!(
        output.status.success(),
        "{program} failed on `{sql}`: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned()
}

/// Runs a script through a CLI binary's stdin against `db`.
fn run_script(program: &str, db: &Path, script: &str) -> String {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start CLI");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(script.as_bytes())
        .expect("failed to write script");
    let output = child.wait_with_output().expect("failed to wait for CLI");
    assert!(
        output.status.success(),
        "{program} script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The options reported by `PRAGMA compile_options;` for a CLI binary.
fn compile_options(program: &str, db: &Path) -> Vec<String> {
    run_sql(program, db, "PRAGMA compile_options;")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The result of `sqlite_compileoption_used(name)` through the CLI.
fn compileoption_used(program: &str, db: &Path, name: &str) -> String {
    run_sql(
        program,
        db,
        &format!("SELECT sqlite_compileoption_used('{name}');"),
    )
}

#[test]
fn strict_subtype_is_reported_by_pragma_compile_options() {
    let db = TempDb::new("pragma");
    let options = compile_options(ours(), &db.path);
    assert!(
        options.iter().any(|option| option == STRICT_SUBTYPE),
        "PRAGMA compile_options must contain the exact option `{STRICT_SUBTYPE}`; got: {options:?}"
    );
    assert_eq!(
        options
            .iter()
            .filter(|option| option.as_str() == STRICT_SUBTYPE)
            .count(),
        1,
        "STRICT_SUBTYPE must be reported exactly once"
    );
}

#[test]
fn sql_compileoption_used_reports_strict_subtype_with_and_without_prefix() {
    let db = TempDb::new("used");
    let result = run_sql(
        ours(),
        &db.path,
        "SELECT sqlite_compileoption_used('STRICT_SUBTYPE'), \
         sqlite_compileoption_used('SQLITE_STRICT_SUBTYPE');",
    );
    assert_eq!(result, "1|1");
}

#[test]
fn sql_compileoption_get_iterates_to_strict_subtype() {
    use rusty_sqlite::{exec::executor, storage::pager::Pager};

    let db = TempDb::new("get");
    let mut pager = Pager::open_or_create(&db.path).expect("failed to open temp database");

    let pragma_rows = executor::execute(&mut pager, "PRAGMA compile_options;")
        .expect("PRAGMA compile_options failed")
        .rows;
    let count = pragma_rows.len();
    assert!(count > 0, "PRAGMA compile_options returned no rows");

    let mut found_strict_subtype = false;
    for index in 0..count {
        let sql = format!("SELECT sqlite_compileoption_get({index});");
        let rows = executor::execute(&mut pager, &sql)
            .expect("sqlite_compileoption_get failed")
            .rows;
        assert_eq!(rows.len(), 1, "expected one row for index {index}");
        assert!(
            !rows[0][0].is_null(),
            "index {index} within the list must not be NULL"
        );
        let value = rows[0][0].to_cli_string();
        assert!(
            !value.is_empty(),
            "index {index} within the list must not be empty"
        );
        if value == STRICT_SUBTYPE {
            found_strict_subtype = true;
        }
    }
    assert!(
        found_strict_subtype,
        "sqlite_compileoption_get(0..{count}) did not include the exact option `{STRICT_SUBTYPE}`"
    );

    let rows = executor::execute(
        &mut pager,
        &format!("SELECT sqlite_compileoption_get({count});"),
    )
    .expect("sqlite_compileoption_get past the end failed")
    .rows;
    assert!(
        rows[0][0].is_null(),
        "sqlite_compileoption_get({count}) must be NULL past the end of the list"
    );
}

#[test]
fn oracle_only_options_are_not_reported_by_us() {
    let db = TempDb::new("honesty");

    let options = compile_options(ours(), &db.path);
    for forbidden in ORACLE_ONLY_OPTIONS {
        assert!(
            !options.iter().any(|option| option == forbidden),
            "we must not report `{forbidden}`; got: {options:?}"
        );
        if option_name(forbidden) != "COMPILER" {
            // For non-value options and valued limits, no variant of the
            // option name may be reported either.
            assert!(
                !options
                    .iter()
                    .any(|option| option_name(option) == option_name(forbidden)),
                "we must not report any `{}` option; got: {options:?}",
                option_name(forbidden)
            );
        }
        assert_eq!(
            compileoption_used(ours(), &db.path, forbidden),
            "0",
            "sqlite_compileoption_used('{forbidden}') must be 0"
        );
    }

    // The truthful STRICT_SUBTYPE marker is still present.
    assert_eq!(
        compileoption_used(ours(), &db.path, STRICT_SUBTYPE),
        "1"
    );
    assert_eq!(
        compileoption_used(ours(), &db.path, &format!("SQLITE_{STRICT_SUBTYPE}")),
        "1"
    );
}

#[test]
fn pragma_and_compileoption_surfaces_compare_with_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }

    let db = TempDb::new("oracle");
    let ours_options = compile_options(ours(), &db.path);
    let oracle_options = compile_options(ORACLE, &db.path);

    // The oracle really reports STRICT_SUBTYPE and all seven options that we
    // deliberately do not claim.
    assert!(
        oracle_options
            .iter()
            .any(|option| option == STRICT_SUBTYPE),
        "oracle must report {STRICT_SUBTYPE}"
    );
    for option in ORACLE_ONLY_OPTIONS {
        assert!(
            oracle_options.iter().any(|entry| entry == option),
            "oracle must report `{option}`; got: {oracle_options:?}"
        );
        assert!(
            !ours_options.iter().any(|entry| entry == option),
            "we must not falsely report `{option}`; got: {ours_options:?}"
        );
        assert_eq!(
            compileoption_used(ORACLE, &db.path, option),
            "1",
            "oracle sqlite_compileoption_used('{option}') must be 1"
        );
        assert_eq!(
            compileoption_used(ours(), &db.path, option),
            "0",
            "our sqlite_compileoption_used('{option}') must be 0"
        );
    }
    assert!(ours_options.iter().any(|option| option == STRICT_SUBTYPE));

    // The sets differ only on the seven known oracle-only options, plus the
    // COMPILER value (ours is rustc, the oracle's is gcc). No other option
    // may be missing from our list or added by us.
    let missing_from_ours: Vec<&str> = oracle_options
        .iter()
        .map(String::as_str)
        .filter(|option| !ours_options.iter().any(|entry| entry == option))
        .collect();
    assert_eq!(
        missing_from_ours, ORACLE_ONLY_OPTIONS,
        "the only options the oracle reports and we omit must be the seven known ones"
    );

    let extra_in_ours: Vec<&str> = ours_options
        .iter()
        .map(String::as_str)
        .filter(|option| !oracle_options.iter().any(|entry| entry == option))
        .collect();
    assert!(
        extra_in_ours
            .iter()
            .all(|option| option_name(option) == "COMPILER"),
        "the only option we report but the oracle does not must be our COMPILER value; got: {extra_in_ours:?}"
    );
    assert_eq!(
        extra_in_ours.len(),
        1,
        "expected exactly one differing COMPILER entry; got: {extra_in_ours:?}"
    );

    // Every option exactly shared with the oracle (including STRICT_SUBTYPE)
    // is reported as used by both, with and without the SQLITE_ prefix.
    let shared: Vec<&str> = ours_options
        .iter()
        .map(String::as_str)
        .filter(|option| oracle_options.iter().any(|entry| entry == option))
        .collect();
    assert!(
        shared.contains(&STRICT_SUBTYPE),
        "STRICT_SUBTYPE must be shared with the oracle"
    );

    let script = shared
        .iter()
        .map(|option| {
            let name = option_name(option);
            format!(
                "SELECT '{name}', sqlite_compileoption_used('{name}'), \
                 sqlite_compileoption_used('SQLITE_{name}');"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let ours_results = run_script(ours(), &db.path, &script);
    let oracle_results = run_script(ORACLE, &db.path, &script);
    assert_eq!(
        ours_results, oracle_results,
        "sqlite_compileoption_used results for shared options must match the oracle"
    );
    for line in ours_results.lines() {
        assert!(
            line.ends_with("|1|1"),
            "every shared option must be used with and without the SQLITE_ prefix: {line}"
        );
    }
}
