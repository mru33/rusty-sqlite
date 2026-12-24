//! Differential tests for SQLite's compile-time limits.
//!
//! Every case runs in our engine and in the reference SQLite CLI in
//! `no rust/`. The reference build's limits are visible through
//! `PRAGMA compile_options`, so the boundary cases below are its defaults.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    sql::parser::parse_statement,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let base =
        std::env::var_os("CARGO_TARGET_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join(format!("rusty-sqlite-limits-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Outcome {
    success: bool,
    stdout: String,
    stderr: String,
}

fn oracle_run(db: &Path, sql: &str) -> Outcome {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(sql.as_bytes());
    }
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    Outcome {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn render(results: &[executor::QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_run(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    match executor::execute_all(&mut pager, sql) {
        Ok(results) => Outcome {
            success: true,
            stdout: render(&results),
            stderr: String::new(),
        },
        Err(error) => Outcome {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

/// Compares one stated SQLite limit case.
///
/// On success both engines must return the same rows. When both reject, the
/// oracle's error must contain `needle` and so must ours: SQLite prefixes
/// errors with its CLI location, so the message itself is the comparable
/// part.
fn compare_case(name: &str, dir: &Path, sql: &str, needle: Option<&str>) -> Option<String> {
    let reference_db = dir.join(format!("{name}-ref.db"));
    let ours_db = dir.join(format!("{name}-ours.db"));
    let _ = fs::remove_file(&reference_db);
    let _ = fs::remove_file(&ours_db);
    let expected = oracle_run(&reference_db, sql);
    let actual = ours_run(&ours_db, sql);
    match (expected.success, actual.success) {
        (true, true) if actual.stdout.trim_end() == expected.stdout.trim_end() => None,
        (true, true) => Some(format!(
            "{name}: output mismatch\n  ours:   {:?}\n  sqlite: {:?}",
            actual.stdout, expected.stdout
        )),
        (false, false) => {
            if let Some(needle) = needle {
                if !expected.stderr.contains(needle) {
                    return Some(format!(
                        "{name}: oracle did not report {needle:?}: {:?}",
                        expected.stderr
                    ));
                }
                if !actual.stderr.contains(needle) {
                    return Some(format!(
                        "{name}: expected {needle:?}, got {:?}",
                        actual.stderr
                    ));
                }
            }
            None
        }
        (true, false) => Some(format!(
            "{name}: reference accepted, ours failed: {}",
            actual.stderr
        )),
        (false, true) => Some(format!(
            "{name}: reference rejected ({}), ours accepted",
            expected.stderr
        )),
    }
}

fn repeat(unit: &str, count: usize, separator: &str) -> String {
    std::iter::repeat_n(unit, count)
        .collect::<Vec<_>>()
        .join(separator)
}

fn run_cases(title: &str, cases: &[(String, String, Option<&str>)]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(title);
    let mut failures = Vec::new();
    for (name, sql, needle) in cases {
        failures.extend(compare_case(name, &dir, sql, *needle));
    }
    let _ = fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "{title} mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn expression_depth_limits_match_reference_sqlite() {
    let cases = vec![
        // Prefix operators: NOT, minus and tilde count toward height.
        (
            "not_999".to_owned(),
            format!("SELECT {}1", "NOT ".repeat(999)),
            None,
        ),
        (
            "not_1000".to_owned(),
            format!("SELECT {}1", "NOT ".repeat(1000)),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        (
            "minus_999".to_owned(),
            format!("SELECT {}1", "- ".repeat(999)),
            None,
        ),
        (
            "minus_1000".to_owned(),
            format!("SELECT {}1", "- ".repeat(1000)),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        (
            "tilde_999".to_owned(),
            format!("SELECT {}1", "~".repeat(999)),
            None,
        ),
        (
            "tilde_1000".to_owned(),
            format!("SELECT {}1", "~".repeat(1000)),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        // Unary plus is a no-op in SQLite and does not count toward height.
        (
            "plus_1000".to_owned(),
            format!("SELECT {}1", "+ ".repeat(1000)),
            None,
        ),
        (
            "plus_2495".to_owned(),
            format!("SELECT {}1", "+ ".repeat(2495)),
            Some("Recursion limit"),
        ),
        // Binary chains.
        (
            "plus_1000".to_owned(),
            format!("SELECT {}", repeat("1", 1000, "+")),
            None,
        ),
        (
            "plus_1001".to_owned(),
            format!("SELECT {}", repeat("1", 1001, "+")),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        (
            "or_1000".to_owned(),
            format!("SELECT {}", repeat("1", 1000, " OR ")),
            None,
        ),
        (
            "or_1001".to_owned(),
            format!("SELECT {}", repeat("1", 1001, " OR ")),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        // Redundant parentheses are collapsed until SQLite's parser stack
        // limit.
        (
            "parens_2000".to_owned(),
            format!("SELECT {}1{}", "(".repeat(2000), ")".repeat(2000)),
            None,
        ),
        (
            "parens_2493".to_owned(),
            format!("SELECT {}1{}", "(".repeat(2493), ")".repeat(2493)),
            None,
        ),
        (
            "parens_2494".to_owned(),
            format!("SELECT {}1{}", "(".repeat(2494), ")".repeat(2494)),
            Some("Recursion limit"),
        ),
        (
            "parens_5000".to_owned(),
            format!("SELECT {}1{}", "(".repeat(5000), ")".repeat(5000)),
            Some("Recursion limit"),
        ),
        (
            "parens_around_select".to_owned(),
            format!("SELECT {}SELECT 1{}", "(".repeat(3), ")".repeat(3)),
            None,
        ),
        // Grouping parentheses that wrap real expressions.
        (
            "mixed_parens_999".to_owned(),
            format!("SELECT {}1{}", "(".repeat(999), "+1)".repeat(999)),
            None,
        ),
        (
            "mixed_parens_1000".to_owned(),
            format!("SELECT {}1{}", "(".repeat(1000), "+1)".repeat(1000)),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        // Subqueries in expressions contribute cumulatively to height.
        (
            "scalar_43".to_owned(),
            format!("SELECT {}1{}", "(SELECT ".repeat(43), ")".repeat(43)),
            None,
        ),
        (
            "scalar_44".to_owned(),
            format!("SELECT {}1{}", "(SELECT ".repeat(44), ")".repeat(44)),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        (
            "exists_43".to_owned(),
            format!("SELECT {}1{}", "EXISTS (SELECT ".repeat(43), ")".repeat(43)),
            None,
        ),
        (
            "exists_44".to_owned(),
            format!("SELECT {}1{}", "EXISTS (SELECT ".repeat(44), ")".repeat(44)),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        ("in_subquery_10".to_owned(), nested_in(10), None),
        (
            "in_subquery_44".to_owned(),
            nested_in(44),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
        // Nested function calls and CASE expressions reach the reference
        // parser stack before the expression height limit.
        (
            "abs_100".to_owned(),
            format!("SELECT {}1{}", "abs(".repeat(100), ")".repeat(100)),
            None,
        ),
        (
            "abs_832".to_owned(),
            format!("SELECT {}1{}", "abs(".repeat(832), ")".repeat(832)),
            Some("Recursion limit"),
        ),
        (
            "case_498".to_owned(),
            format!(
                "SELECT {}1{}",
                "CASE WHEN 1 THEN ".repeat(498),
                " END".repeat(498)
            ),
            None,
        ),
        (
            "case_499".to_owned(),
            format!(
                "SELECT {}1{}",
                "CASE WHEN 1 THEN ".repeat(499),
                " END".repeat(499)
            ),
            Some("Recursion limit"),
        ),
        (
            "cast_999".to_owned(),
            format!(
                "SELECT {}1{}",
                "CAST(".repeat(999),
                " AS INTEGER)".repeat(999)
            ),
            None,
        ),
        (
            "cast_1000".to_owned(),
            format!(
                "SELECT {}1{}",
                "CAST(".repeat(1000),
                " AS INTEGER)".repeat(1000)
            ),
            Some("Expression tree is too large (maximum depth 1000)"),
        ),
    ];
    run_cases("expression-limits", &cases);
}

fn nested_in(depth: usize) -> String {
    let mut sql = "SELECT 1".to_owned();
    for _ in 0..depth {
        sql = format!("SELECT 1 WHERE 1 IN ({sql})");
    }
    sql
}

#[test]
#[allow(clippy::too_many_lines)]
fn query_shape_and_column_limits_match_reference_sqlite() {
    let wide_table = |columns: usize| {
        format!(
            "CREATE TABLE wide({})",
            (0..columns)
                .map(|index| format!("c{index}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let pk_table = |columns: usize| {
        format!(
            "CREATE TABLE t({}, PRIMARY KEY({}))",
            (0..2000)
                .map(|index| format!("c{index}"))
                .collect::<Vec<_>>()
                .join(","),
            (0..columns)
                .map(|index| format!("c{index}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let unique_table = |columns: usize| {
        format!(
            "CREATE TABLE t({}, UNIQUE({}))",
            (0..2000)
                .map(|index| format!("c{index}"))
                .collect::<Vec<_>>()
                .join(","),
            (0..columns)
                .map(|index| format!("c{index}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let cases = vec![
        // Compound SELECT terms.
        (
            "compound_500".to_owned(),
            repeat("SELECT 1", 500, " UNION "),
            None,
        ),
        (
            "compound_501".to_owned(),
            repeat("SELECT 1", 501, " UNION "),
            Some("too many terms in compound SELECT"),
        ),
        // Tables in a join and FROM terms.
        (
            "join_64".to_owned(),
            format!("SELECT 1 FROM {}", repeat("sqlite_master", 64, ", ")),
            None,
        ),
        (
            "join_65".to_owned(),
            format!("SELECT 1 FROM {}", repeat("sqlite_master", 65, ", ")),
            Some("at most 64 tables in a join"),
        ),
        (
            "join_200".to_owned(),
            format!("SELECT 1 FROM {}", repeat("sqlite_master", 200, ", ")),
            Some("at most 64 tables in a join"),
        ),
        (
            "from_201".to_owned(),
            format!("SELECT 1 FROM {}", repeat("sqlite_master", 201, ", ")),
            Some("too many FROM clause terms, max: 200"),
        ),
        // Function arguments.
        (
            "function_args_1000".to_owned(),
            format!("SELECT max({})", repeat("1", 1000, ",")),
            None,
        ),
        (
            "function_args_1001".to_owned(),
            format!("SELECT max({})", repeat("1", 1001, ",")),
            Some("too many arguments on function max"),
        ),
        // Result columns, VALUES rows, table columns and index columns.
        (
            "select_columns_2000".to_owned(),
            format!("SELECT {}", repeat("1", 2000, ",")),
            None,
        ),
        (
            "select_columns_2001".to_owned(),
            format!("SELECT {}", repeat("1", 2001, ",")),
            Some("too many columns in result set"),
        ),
        (
            "values_columns_2000".to_owned(),
            format!("VALUES ({})", repeat("1", 2000, ",")),
            None,
        ),
        (
            "values_columns_2001".to_owned(),
            format!("VALUES ({})", repeat("1", 2001, ",")),
            Some("too many columns in result set"),
        ),
        ("table_columns_2000".to_owned(), wide_table(2000), None),
        (
            "table_columns_2001".to_owned(),
            wide_table(2001),
            Some("too many columns on wide"),
        ),
        (
            "index_columns_2000".to_owned(),
            format!(
                "CREATE TABLE t(a); CREATE INDEX i ON t({})",
                repeat("a", 2000, ",")
            ),
            None,
        ),
        (
            "index_columns_2001".to_owned(),
            format!(
                "CREATE TABLE t(a); CREATE INDEX i ON t({})",
                repeat("a", 2001, ",")
            ),
            Some("too many columns in index"),
        ),
        (
            "primary_key_columns_2001".to_owned(),
            pk_table(2001),
            Some("too many columns in index"),
        ),
        (
            "unique_columns_2001".to_owned(),
            unique_table(2001),
            Some("too many columns in index"),
        ),
        (
            "insert_values_2001".to_owned(),
            format!(
                "CREATE TABLE t(a); INSERT INTO t VALUES ({})",
                repeat("1", 2001, ",")
            ),
            Some("table t has 1 columns but 2001 values were supplied"),
        ),
        // Bound parameters.
        (
            "variable_32766".to_owned(),
            "SELECT ?32766".to_owned(),
            None,
        ),
        (
            "variable_32767".to_owned(),
            "SELECT ?32767".to_owned(),
            Some("variable number must be between ?1 and ?32766"),
        ),
        (
            "variable_zero".to_owned(),
            "SELECT ?0".to_owned(),
            Some("variable number must be between ?1 and ?32766"),
        ),
        (
            "variable_implicit_32767".to_owned(),
            format!("SELECT 1 WHERE 1 IN ({})", repeat("?", 32767, ",")),
            Some("too many SQL variables"),
        ),
        (
            "variable_named_32767".to_owned(),
            format!(
                "SELECT 1 WHERE 1 IN ({})",
                (0..32767)
                    .map(|index| format!(":a{index}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Some("too many SQL variables"),
        ),
        (
            "variable_explicit_then_implicit".to_owned(),
            "SELECT ?32766, ?".to_owned(),
            Some("too many SQL variables"),
        ),
        // FROM subqueries are limited by the parser stack, not by expression
        // height.
        (
            "from_subquery_100".to_owned(),
            format!(
                "{}SELECT 1{}",
                "SELECT * FROM (".repeat(100),
                ")".repeat(100)
            ),
            None,
        ),
        (
            "from_subquery_416".to_owned(),
            format!(
                "{}SELECT 1{}",
                "SELECT * FROM (".repeat(416),
                ")".repeat(416)
            ),
            Some("Recursion limit"),
        ),
        // CTE bodies have the same parser-stack limit.
        (
            "cte_10".to_owned(),
            format!(
                "{}SELECT 1{}",
                "WITH c AS (".repeat(10),
                ") SELECT * FROM c".repeat(10)
            ),
            None,
        ),
        (
            "cte_499".to_owned(),
            format!(
                "{}SELECT 1{}",
                "WITH c AS (".repeat(499),
                ") SELECT * FROM c".repeat(499)
            ),
            Some("Recursion limit"),
        ),
    ];
    run_cases("query-shape-limits", &cases);
}

#[test]
fn like_and_glob_pattern_limits_match_reference_sqlite() {
    let pattern = "a".repeat(50_001);
    let cases = vec![
        (
            "like_50000".to_owned(),
            format!("SELECT 'a' LIKE '{}'", "a".repeat(50_000)),
            None,
        ),
        (
            "like_50001".to_owned(),
            format!("SELECT 'a' LIKE '{pattern}'"),
            Some("LIKE or GLOB pattern too complex"),
        ),
        (
            "not_like_50001".to_owned(),
            format!("SELECT 'a' NOT LIKE '{pattern}'"),
            Some("LIKE or GLOB pattern too complex"),
        ),
        (
            "glob_50000".to_owned(),
            format!("SELECT 'a' GLOB '{}'", "a".repeat(50_000)),
            None,
        ),
        (
            "glob_50001".to_owned(),
            format!("SELECT 'a' GLOB '{pattern}'"),
            Some("LIKE or GLOB pattern too complex"),
        ),
        (
            "like_function_50001".to_owned(),
            format!("SELECT like('{pattern}', 'a')"),
            Some("LIKE or GLOB pattern too complex"),
        ),
        (
            "glob_function_50001".to_owned(),
            format!("SELECT glob('{pattern}', 'a')"),
            Some("LIKE or GLOB pattern too complex"),
        ),
        // The limit is measured in bytes, not characters.
        (
            "like_utf8_50000_bytes".to_owned(),
            format!("SELECT 'a' LIKE '{}'", "ä".repeat(25_000)),
            None,
        ),
        (
            "like_utf8_50002_bytes".to_owned(),
            format!("SELECT 'a' LIKE '{}'", "ä".repeat(25_001)),
            Some("LIKE or GLOB pattern too complex"),
        ),
    ];
    run_cases("like-limits", &cases);
}

#[test]
fn string_and_blob_length_limits_match_reference_sqlite() {
    let cases = vec![
        (
            "zeroblob_small".to_owned(),
            "SELECT length(zeroblob(10))".to_owned(),
            None,
        ),
        (
            "zeroblob_negative".to_owned(),
            "SELECT length(zeroblob(-1))".to_owned(),
            None,
        ),
        (
            "zeroblob_over".to_owned(),
            "SELECT length(zeroblob(1000000001))".to_owned(),
            Some("string or blob too big"),
        ),
        (
            "randomblob_over".to_owned(),
            "SELECT length(randomblob(1000000001))".to_owned(),
            Some("string or blob too big"),
        ),
        (
            "printf_width_over".to_owned(),
            "SELECT length(printf('%.*c', 1000000001, 'x'))".to_owned(),
            Some("string or blob too big"),
        ),
        (
            "format_width_over".to_owned(),
            "SELECT length(format('%.*c', 1000000001, 'x'))".to_owned(),
            Some("string or blob too big"),
        ),
        (
            "printf_precision_over".to_owned(),
            "SELECT length(printf('%.*d', 1000000001, 1))".to_owned(),
            Some("string or blob too big"),
        ),
        (
            "printf_static_width_over".to_owned(),
            "SELECT length(printf('%1000000001d', 1))".to_owned(),
            Some("string or blob too big"),
        ),
    ];
    run_cases("length-limits", &cases);
}

#[test]
fn numeric_limits_and_overflow_match_reference_sqlite() {
    let cases = vec![
        (
            "i64_min".to_owned(),
            "SELECT -9223372036854775808, typeof(-9223372036854775808)".to_owned(),
            None,
        ),
        (
            "i64_min_parenthesized".to_owned(),
            "SELECT -(9223372036854775808), typeof(-(9223372036854775808))".to_owned(),
            None,
        ),
        (
            "i64_min_double_parenthesized".to_owned(),
            "SELECT -((9223372036854775808))".to_owned(),
            None,
        ),
        (
            "positive_beyond_i64".to_owned(),
            "SELECT 9223372036854775808, typeof(9223372036854775808)".to_owned(),
            None,
        ),
        (
            "hex_wrap_min".to_owned(),
            "SELECT 0x8000000000000000, typeof(0x8000000000000000)".to_owned(),
            None,
        ),
        (
            "hex_neg_min".to_owned(),
            "SELECT -0x8000000000000000".to_owned(),
            Some("hex literal too big: -0x8000000000000000"),
        ),
        (
            "hex_neg_min_parenthesized".to_owned(),
            "SELECT -((0x8000000000000000))".to_owned(),
            Some("hex literal too big: -0x8000000000000000"),
        ),
        (
            "hex_over".to_owned(),
            "SELECT 0x10000000000000000".to_owned(),
            Some("hex literal too big: 0x10000000000000000"),
        ),
        (
            "hex_neg_over".to_owned(),
            "SELECT -0x10000000000000000".to_owned(),
            Some("hex literal too big: -0x10000000000000000"),
        ),
        (
            "hex_max".to_owned(),
            "SELECT 0xFFFFFFFFFFFFFFFF, typeof(0xFFFFFFFFFFFFFFFF)".to_owned(),
            None,
        ),
        (
            "add_overflow".to_owned(),
            "SELECT 9223372036854775807 + 1, typeof(9223372036854775807 + 1)".to_owned(),
            None,
        ),
        (
            "sub_overflow".to_owned(),
            "SELECT -9223372036854775808 - 1, typeof(-9223372036854775808 - 1)".to_owned(),
            None,
        ),
        (
            "mul_overflow".to_owned(),
            "SELECT 9223372036854775807 * 2, typeof(9223372036854775807 * 2)".to_owned(),
            None,
        ),
        (
            "div_overflow".to_owned(),
            "SELECT -9223372036854775808 / -1, typeof(-9223372036854775808 / -1)".to_owned(),
            None,
        ),
        (
            "mod_overflow".to_owned(),
            "SELECT -9223372036854775808 % -1, typeof(-9223372036854775808 % -1)".to_owned(),
            None,
        ),
        (
            "decimal_overflow_to_real".to_owned(),
            "SELECT 9223372036854775807 + 1 = 9223372036854775808".to_owned(),
            None,
        ),
    ];
    run_cases("numeric-limits", &cases);
}

#[test]
fn attach_limit_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("attach-limits");
    for count in [10, 11] {
        let reference_dir = dir.join(format!("ref-{count}"));
        let ours_dir = dir.join(format!("ours-{count}"));
        fs::create_dir_all(&reference_dir).unwrap();
        fs::create_dir_all(&ours_dir).unwrap();
        let script = |base: &Path| {
            let mut out = String::new();
            for index in 0..count {
                let _ = write!(
                    out,
                    "ATTACH '{}' AS a{index};",
                    base.join(format!("{index}.db")).display()
                );
            }
            out
        };
        let reference = oracle_run(&reference_dir.join("main.db"), &script(&reference_dir));
        let actual = ours_run(&ours_dir.join("main.db"), &script(&ours_dir));
        assert_eq!(
            reference.success, actual.success,
            "attach {count} differed: oracle {:?}, ours {:?}",
            reference.stderr, actual.stderr
        );
        if count == 11 {
            let needle = "too many attached databases - max 10";
            assert!(
                reference.stderr.contains(needle),
                "oracle said {:?}",
                reference.stderr
            );
            assert!(
                actual.stderr.contains(needle),
                "ours said {:?}",
                actual.stderr
            );
        }
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn page_count_and_trigger_depth_limits_match_reference_sqlite() {
    let cases = vec![
        (
            "max_page_count_default".to_owned(),
            "PRAGMA max_page_count".to_owned(),
            None,
        ),
        (
            "max_page_count_max".to_owned(),
            "PRAGMA max_page_count=4294967294".to_owned(),
            None,
        ),
        (
            "max_page_count_over".to_owned(),
            "PRAGMA max_page_count=4294967295".to_owned(),
            None,
        ),
        (
            "max_page_count_clamped".to_owned(),
            "PRAGMA max_page_count=9223372036854775807".to_owned(),
            None,
        ),
        (
            "max_page_count_negative".to_owned(),
            "PRAGMA max_page_count=-1".to_owned(),
            None,
        ),
        (
            "max_page_count_zero".to_owned(),
            "PRAGMA max_page_count=0".to_owned(),
            None,
        ),
        (
            "database_full".to_owned(),
            "PRAGMA max_page_count=3; CREATE TABLE t(x); INSERT INTO t VALUES(zeroblob(10000));"
                .to_owned(),
            Some("database or disk is full"),
        ),
        (
            "trigger_depth".to_owned(),
            "PRAGMA recursive_triggers=on;\
             CREATE TABLE t(n);\
             CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO t VALUES(NEW.n + 1); END;\
             INSERT INTO t VALUES(1);"
                .to_owned(),
            Some("triggers nested too deep"),
        ),
    ];
    run_cases("page-trigger-limits", &cases);
}

#[test]
fn deep_input_is_stack_safe() {
    // The caller's stack is deliberately tiny: deep statements must be
    // handled and rejected without overflowing it.
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let inputs = [
                format!("SELECT {}1{}", "(".repeat(10_000), ")".repeat(10_000)),
                format!("SELECT {}1", "NOT ".repeat(10_000)),
                format!("SELECT {}1", "abs(".repeat(10_000)),
                format!(
                    "{}SELECT 1{}",
                    "SELECT * FROM (".repeat(10_000),
                    ")".repeat(10_000)
                ),
                format!("{}1{}", "(SELECT ".repeat(10_000), ")".repeat(10_000)),
            ];
            for sql in inputs {
                let error = parse_statement(&sql).unwrap_err();
                assert_ne!(error.to_string(), "");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
