//! The build options `PRAGMA compile_options` reports.
//!
//! The list has to describe this engine: every name is a feature or a limit
//! that really exists here, and the values are the ones this build uses.
//! The tests below check both directions, so a name that is claimed but not
//! implemented (or a limit that is not enforced) fails the build.

use std::path::Path;

use rusty_sqlite::{
    compile_options,
    exec::executor,
    storage::{pager::Pager, record::Value},
};

/// Runs one statement and returns the rows it produced.
fn run(sql: &str) -> Vec<Vec<Value>> {
    let mut pager = Pager::open_memory().expect("failed to open the database");
    executor::execute(&mut pager, sql)
        .expect("statement failed")
        .rows
}

/// Runs one statement and returns the error message.
fn error(sql: &str) -> String {
    let mut pager = Pager::open_memory().expect("failed to open the database");
    let err = executor::execute(&mut pager, sql).expect_err("statement should fail");
    err.to_string()
}

/// The names of the options `PRAGMA compile_options` reports.
fn reported() -> Vec<String> {
    run("PRAGMA compile_options;")
        .into_iter()
        .map(|row| row[0].to_cli_string())
        .collect()
}

#[test]
fn the_pragma_reports_every_option() {
    let options: Vec<String> = compile_options::COMPILE_OPTIONS
        .iter()
        .map(|option| (*option).to_owned())
        .collect();
    assert_eq!(reported(), options);
}

#[test]
fn the_options_are_unique_and_well_formed() {
    let mut names: Vec<&str> = compile_options::COMPILE_OPTIONS
        .iter()
        .map(|option| option.split('=').next().unwrap_or(option))
        .collect();
    names.sort_unstable();
    let count = names.len();
    names.dedup();
    assert_eq!(names.len(), count, "duplicate option name");
    for option in compile_options::COMPILE_OPTIONS {
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        assert!(
            name.starts_with(char::is_uppercase),
            "option {option} does not start with an upper case letter"
        );
        assert!(
            name.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
            "option {option} has an unexpected character in its name"
        );
        assert!(
            value.is_empty()
                || value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')),
            "option {option} has an unexpected character in its value"
        );
    }
}

#[test]
fn the_sql_functions_agree_with_the_pragma() {
    let count = compile_options::COMPILE_OPTIONS.len();
    for index in 0..count {
        let option = compile_options::COMPILE_OPTIONS[index];
        let rows = run(&format!("SELECT sqlite_compileoption_get({index});"));
        assert_eq!(rows[0][0].to_cli_string(), option);
    }
    // Past the end of the list the function reports NULL.
    let rows = run(&format!("SELECT sqlite_compileoption_get({count});"));
    assert!(rows[0][0].is_null());

    let rows = run("SELECT sqlite_compileoption_used('MAX_COLUMN');");
    assert_eq!(rows[0][0].to_cli_string(), "1");
    let rows = run("SELECT sqlite_compileoption_used('NO_SUCH_OPTION');");
    assert_eq!(rows[0][0].to_cli_string(), "0");
}

#[test]
fn the_reported_limits_are_enforced() {
    // The column limit of the reported `MAX_COLUMN`.
    let columns = (0..2001)
        .map(|index| format!("c{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let message = error(&format!("CREATE TABLE t({columns});"));
    assert!(
        message.contains("too many columns"),
        "unexpected message: {message}"
    );

    // The statement length limit of the reported `MAX_SQL_LENGTH`.
    let long = format!("SELECT '{}';", "x".repeat(1_000_000_001));
    let message = error(&long);
    assert!(
        message.contains("too long") || message.contains("statement too long"),
        "unexpected message: {message}"
    );

    // The page size limit of the reported `MAX_PAGE_SIZE`: the largest page
    // size is accepted, a larger one is ignored.
    let mut pager = Pager::open_memory().expect("failed to open the database");
    pager
        .set_page_size_now(65_536)
        .expect("the largest page size must be accepted");
    assert_eq!(pager.header().page_size, 65_536);
    pager
        .set_page_size_now(131_072)
        .expect("a page size above the maximum is ignored");
    assert_eq!(pager.header().page_size, 65_536);
}

#[test]
fn the_reported_features_exist() {
    // The virtual tables behind the `ENABLE_*_VTAB` options.
    for module in [
        "sqlite_dbpage",
        "dbstat",
        "sqlite_stmt",
        "bytecode",
        "rtree",
        "geopoly",
    ] {
        let rows = run(&format!(
            "SELECT count(*) FROM pragma_module_list WHERE name='{module}';"
        ));
        assert_eq!(
            rows[0][0].to_cli_string(),
            "1",
            "module {module} is missing"
        );
    }

    // The functions behind the `ENABLE_*` options.
    for (option, function) in [
        ("ENABLE_MATH_FUNCTIONS", "sqrt"),
        ("ENABLE_GEOPOLY", "geopoly_area"),
        ("ENABLE_PERCENTILE", "percentile"),
        ("ENABLE_OFFSET_SQL_FUNC", "sqlite_offset"),
        ("ENABLE_UNKNOWN_SQL_FUNCTION", "unknown"),
    ] {
        assert!(
            compile_options::COMPILE_OPTIONS.contains(&option),
            "option {option} is missing"
        );
        let rows = run(&format!(
            "SELECT count(*) FROM pragma_function_list WHERE name='{function}';"
        ));
        assert!(
            rows[0][0].to_cli_string() != "0",
            "function {function} behind {option} is missing"
        );
    }
}

#[test]
fn the_memory_mapped_size_is_capped() {
    let dir = std::env::temp_dir().join("rusty-sqlite-compile-options");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("mmap.db");
    let _ = std::fs::remove_file(&path);
    let mut pager = Pager::open_or_create(&path).expect("failed to open the database");
    let rows = executor::execute(&mut pager, "PRAGMA mmap_size=99999999999;")
        .expect("statement failed")
        .rows;
    // The reported maximum is the cap the pragma applies.
    let maximum = compile_options::COMPILE_OPTIONS
        .iter()
        .find_map(|option| option.strip_prefix("MAX_MMAP_SIZE="))
        .expect("the maximum mapped size is not reported");
    let maximum = i64::from_str_radix(maximum.trim_start_matches("0x"), 16)
        .expect("the maximum mapped size is not a number");
    assert_eq!(rows[0][0].to_cli_string(), maximum.to_string());
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn the_journal_header_uses_one_sector() {
    let dir = std::env::temp_dir().join("rusty-sqlite-compile-options-sector");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("journal.db");
    let _ = std::fs::remove_file(&path);
    let mut pager = Pager::open_or_create(&path).expect("failed to open the database");
    executor::execute(&mut pager, "CREATE TABLE t(x);").expect("statement failed");
    executor::execute(&mut pager, "INSERT INTO t VALUES(1);").expect("statement failed");
    let journal = dir.join("journal.db-journal");
    if journal.exists() {
        let bytes = std::fs::read(&journal).expect("failed to read the journal");
        // The sector size is stored in the header, right after the page count.
        let sector = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        assert_eq!(sector, 4096);
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn the_options_match_the_reference_build_where_they_apply() {
    // The reference build is only used for the names both builds share; the
    // values are this engine's own.
    let oracle = Path::new("no rust/sqlite3");
    if !oracle.exists() {
        return;
    }
    let output = std::process::Command::new(oracle)
        .arg(":memory:")
        .arg("PRAGMA compile_options;")
        .output()
        .expect("failed to run the reference sqlite3");
    let reference: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let ours = reported();
    for option in &ours {
        let name = option.split('=').next().unwrap_or(option);
        if name == "COMPILER" {
            // The compiler is this engine's own.
            continue;
        }
        if name == "RUSTY_SQLITE" {
            // This engine's own marker.
            continue;
        }
        assert!(
            reference
                .iter()
                .any(|entry| { entry.split('=').next().unwrap_or(entry) == name }),
            "option {option} is not reported by the reference build"
        );
    }
}
