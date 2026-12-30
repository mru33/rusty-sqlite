//! CLI regression parity tests for the six bug fixes in commit `1effcb8`.
//!
//! Every case runs the same SQL through the pinned reference shell
//! (`no rust/sqlite3`, SQLite 3.55.0) and the `rusty-sqlite` CLI and compares
//! exact stdout bytes, stderr bytes and exit status. Each case also asserts
//! the oracle's exact expected output/error, so the locked-in behavior is
//! explicit in the assertions as well as in the differential check.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// The reference SQLite 3.55.0 shell, resolved from the crate root.
const ORACLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
/// Approved temporary directory for databases created by these tests.
const TEST_ROOT: &str = "/tmp/opencode";

fn ours() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

fn oracle_available() -> bool {
    Path::new(ORACLE).exists()
}

/// Temporary directory under `/tmp/opencode` that is always removed on drop,
/// including when an assertion panics.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let _ = fs::create_dir_all(TEST_ROOT);
        let path = Path::new(TEST_ROOT).join(format!(
            "rusty-bughunt-regression-parity-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Raw result of one CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Outcome {
    fn from_output(output: Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Expected exact result that both the oracle and our CLI must produce.
#[derive(Clone)]
struct Expect {
    code: i32,
    stdout: String,
    stderr: String,
}

fn ok(stdout: &str) -> Expect {
    Expect {
        code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

fn fail(stderr: &str) -> Expect {
    Expect {
        code: 1,
        stdout: String::new(),
        stderr: stderr.to_owned(),
    }
}

fn bad_json_path(path: &str) -> Expect {
    fail(&format!(
        "Error in 2nd command line argument: bad JSON path: '{path}'\n"
    ))
}

fn run_cli(program: &str, db: &Path, sql: &str) -> Outcome {
    let output = Command::new(program)
        .arg(db)
        .arg(sql)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

/// Runs optional setup statements on fresh databases, then runs `sql` through
/// both CLIs and asserts exact exit-status/stdout/stderr parity plus the
/// expected oracle result.
fn check_case(dir: &Path, name: &str, setup: &[&str], sql: &str, expect: &Expect) {
    let case_dir = dir.join(name);
    fs::create_dir_all(&case_dir).expect("failed to create case dir");
    let oracle_db = case_dir.join("oracle.db");
    let ours_db = case_dir.join("ours.db");

    for statement in setup {
        let oracle_setup = run_cli(ORACLE, &oracle_db, statement);
        let ours_setup = run_cli(ours(), &ours_db, statement);
        assert_eq!(
            oracle_setup.code,
            Some(0),
            "oracle setup failed for {name} {statement:?}: {}",
            oracle_setup.stderr_text()
        );
        assert_eq!(
            ours_setup, oracle_setup,
            "setup parity differs for {name} {statement:?}"
        );
    }

    let oracle = run_cli(ORACLE, &oracle_db, sql);
    let ours = run_cli(ours(), &ours_db, sql);

    assert_eq!(
        ours.code, oracle.code,
        "exit status differs for {name} {sql:?}\noracle: {oracle:?}\nours: {ours:?}"
    );
    assert_eq!(
        ours.stdout,
        oracle.stdout,
        "stdout differs for {name} {sql:?}\noracle: {:?}\nours: {:?}",
        oracle.stdout_text(),
        ours.stdout_text()
    );
    assert_eq!(
        ours.stderr,
        oracle.stderr,
        "stderr differs for {name} {sql:?}\noracle: {:?}\nours: {:?}",
        oracle.stderr_text(),
        ours.stderr_text()
    );

    assert_eq!(
        oracle.code,
        Some(expect.code),
        "unexpected oracle exit status for {name} {sql:?}: {oracle:?}"
    );
    assert_eq!(
        oracle.stdout_text(),
        expect.stdout,
        "unexpected oracle stdout for {name} {sql:?}"
    );
    assert_eq!(
        oracle.stderr_text(),
        expect.stderr,
        "unexpected oracle stderr for {name} {sql:?}"
    );
}

// ---------------------------------------------------------------------------
// 1. generate_series hidden-column WHERE constraints
// ---------------------------------------------------------------------------

#[test]
fn generate_series_hidden_column_where_constraints_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {ORACLE}");
        return;
    }
    let dir = TempDir::new("generate_series");
    let missing_start = "Parse error in 2nd command line argument: first argument to \"generate_series()\" missing or unusable\n";

    generate_series_bound_cases(dir.path());
    generate_series_unbound_and_null_cases(dir.path(), missing_start);
}

fn generate_series_bound_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        (
            "baseline_args",
            r"SELECT * FROM generate_series(5,10,2);",
            ok("5\n7\n9\n"),
        ),
        (
            "where_start_bound_is_post_filter",
            r"SELECT * FROM generate_series(5,10,2) WHERE start=5;",
            ok("5\n7\n9\n"),
        ),
        (
            "where_start_bound_mismatch_is_post_filter",
            r"SELECT * FROM generate_series(5,10,2) WHERE start=6;",
            ok(""),
        ),
        (
            "where_stop_bound_mismatch_is_post_filter",
            r"SELECT * FROM generate_series(5,10,2) WHERE stop=8;",
            ok(""),
        ),
        (
            "where_value_is_post_filter",
            r"SELECT * FROM generate_series(5,10,2) WHERE value=7;",
            ok("7\n"),
        ),
        (
            "where_start_and_step_post_filter",
            r"SELECT * FROM generate_series(5,10,2) WHERE start=5 AND step=2;",
            ok("5\n7\n9\n"),
        ),
        (
            "where_step_and_start_post_filter",
            r"SELECT * FROM generate_series(5,10,2) WHERE step=2 AND start=5;",
            ok("5\n7\n9\n"),
        ),
        (
            "where_step_unbound_supplies_argument",
            r"SELECT * FROM generate_series(1,5) WHERE step=2;",
            ok("1\n3\n5\n"),
        ),
        (
            "where_step_and_stop_unbound",
            r"SELECT * FROM generate_series(1,5) WHERE step=2 AND stop=5;",
            ok("1\n3\n5\n"),
        ),
        (
            "where_stop_bound_value",
            r"SELECT * FROM generate_series(1,5) WHERE stop=5 ORDER BY 1;",
            ok("1\n2\n3\n4\n5\n"),
        ),
        (
            "where_start_and_stop_unbound",
            r"SELECT * FROM generate_series WHERE stop=3 AND start=1 ORDER BY 1;",
            ok("1\n2\n3\n"),
        ),
        (
            "where_start_and_stop_unbound_with_limit",
            r"SELECT * FROM generate_series WHERE stop=3 AND start=1 ORDER BY 1 LIMIT 2;",
            ok("1\n2\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn generate_series_unbound_and_null_cases(dir: &Path, missing_start: &str) {
    let cases: &[(&str, &str, Expect)] = &[
        (
            "where_start_then_stop_order",
            r"SELECT * FROM generate_series WHERE start=1 AND stop=3 ORDER BY 1;",
            ok("1\n2\n3\n"),
        ),
        (
            "where_all_bound_reversed_args",
            r"SELECT * FROM generate_series(5,1,-2) WHERE start=5 AND stop=1 AND step=-2 ORDER BY 1;",
            ok("1\n3\n5\n"),
        ),
        (
            "where_start_and_step_bound",
            r"SELECT * FROM generate_series(5,10,2) WHERE step=2 AND start=5;",
            ok("5\n7\n9\n"),
        ),
        (
            "missing_start_error_text",
            r"SELECT * FROM generate_series WHERE step=2;",
            fail(missing_start),
        ),
        (
            "missing_start_with_null_filter_error_text",
            r"SELECT * FROM generate_series WHERE start IS NULL AND stop=3 AND step=1;",
            fail(missing_start),
        ),
        (
            "where_start_eq_null",
            r"SELECT * FROM generate_series(1,3) WHERE start=NULL;",
            ok(""),
        ),
        (
            "where_start_is_null",
            r"SELECT * FROM generate_series(1,3) WHERE start IS NULL;",
            ok(""),
        ),
        (
            "where_step_is_null",
            r"SELECT * FROM generate_series(1,5,2) WHERE step IS NULL;",
            ok(""),
        ),
        (
            "where_stop_is_null",
            r"SELECT * FROM generate_series(1,5,2) WHERE stop IS NULL;",
            ok(""),
        ),
        (
            "where_start_or_step_is_null",
            r"SELECT * FROM generate_series(1,5,2) WHERE start IS NULL OR step IS NULL;",
            ok(""),
        ),
        (
            "null_step_argument",
            r"SELECT * FROM generate_series(1,5,NULL) LIMIT 3;",
            ok(""),
        ),
        (
            "null_start_argument",
            r"SELECT * FROM generate_series(NULL,5,2) LIMIT 3;",
            ok(""),
        ),
        (
            "null_stop_argument",
            r"SELECT * FROM generate_series(1,NULL,2) LIMIT 3;",
            ok(""),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

// ---------------------------------------------------------------------------
// 2. JSON/JSONB phantom containers and lazy malformed paths
// ---------------------------------------------------------------------------

#[test]
fn json_edit_phantom_containers_and_lazy_paths_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {ORACLE}");
        return;
    }
    let dir = TempDir::new("json_edit");
    json_edit_text_cases(dir.path());
    jsonb_rendered_cases(dir.path());
    jsonb_hex_cases(dir.path());
    json_lazy_ignored_cases(dir.path());
    json_lazy_error_cases(dir.path());
}

fn json_edit_text_cases(dir: &Path) {
    let cases = json_edit_text_case_table();

    for (name, sql, expect) in &cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn json_edit_text_cases_a() -> Vec<(&'static str, &'static str, Expect)> {
    vec![
        // JSON edit functions: no phantom containers when the final step
        // cannot be applied.
        (
            "json_insert_missing_parent_index",
            r#"SELECT json_insert('{"a":1}','$.b[5]',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_insert_creates_missing_array",
            r"SELECT json_insert('{}','$.a[0]',1);",
            ok("{\"a\":[1]}\n"),
        ),
        (
            "json_insert_missing_deep_from_end",
            r#"SELECT json_insert('{"a":1}','$.b.c[#-1]',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_set_missing_parent_index",
            r#"SELECT json_set('{"a":1}','$.b[5]',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_replace_missing_parent_index",
            r#"SELECT json_replace('{"a":1}','$.b[5]',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_array_insert_missing_parent_index",
            r#"SELECT json_array_insert('{"a":1}','$.b[5]',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_array_insert_missing_parent_valid",
            r"SELECT json_array_insert('{}','$.a[0]',1);",
            ok("{\"a\":[1]}\n"),
        ),
        (
            "json_array_insert_nested_valid",
            r"SELECT json_array_insert('{}','$.a[0][0]',1);",
            ok("{\"a\":[[1]]}\n"),
        ),
        (
            "json_insert_nested_valid",
            r"SELECT json_insert('{}','$.a[0][0]',1);",
            ok("{\"a\":[[1]]}\n"),
        ),
        (
            "json_insert_existing_array_out_of_range",
            r#"SELECT json_insert('{"a":[1]}','$.a[5]',99);"#,
            ok("{\"a\":[1]}\n"),
        ),
        (
            "json_insert_existing_array_append_index",
            r#"SELECT json_insert('{"a":[1]}','$.a[1]',99);"#,
            ok("{\"a\":[1,99]}\n"),
        ),
    ]
}

fn json_edit_text_cases_b() -> Vec<(&'static str, &'static str, Expect)> {
    vec![
        (
            "json_insert_from_end_existing",
            r#"SELECT json_insert('{"a":[1]}','$.a[#-1]',99);"#,
            ok("{\"a\":[1]}\n"),
        ),
        (
            "json_insert_from_end_out_of_range",
            r#"SELECT json_insert('{"a":[1]}','$.a[#-5]',99);"#,
            ok("{\"a\":[1]}\n"),
        ),
        (
            "json_insert_from_end_empty",
            r#"SELECT json_insert('{"a":[]}','$.a[#-1]',99);"#,
            ok("{\"a\":[]}\n"),
        ),
        (
            "json_array_insert_existing_array_out_of_range",
            r#"SELECT json_array_insert('{"a":[1]}','$.a[5]',99);"#,
            ok("{\"a\":[1]}\n"),
        ),
        (
            "json_array_insert_existing_array_append_index",
            r#"SELECT json_array_insert('{"a":[1]}','$.a[1]',99);"#,
            ok("{\"a\":[1,99]}\n"),
        ),
        (
            "json_array_insert_scalar_target",
            r#"SELECT json_array_insert('{"a":1}','$.a[5]',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_array_insert_array_out_of_range",
            r"SELECT json_array_insert('[1]','$[5]',99);",
            ok("[1]\n"),
        ),
        (
            "json_insert_array_out_of_range",
            r"SELECT json_insert('[1]','$[5]',99);",
            ok("[1]\n"),
        ),
        (
            "json_set_array_out_of_range",
            r"SELECT json_set('[1]','$[5]',99);",
            ok("[1]\n"),
        ),
        (
            "json_replace_array_out_of_range",
            r"SELECT json_replace('[1]','$[5]',99);",
            ok("[1]\n"),
        ),
        (
            "json_insert_append_hash_valid",
            r#"SELECT json_insert('{"a":[1,2]}','$.a[#]',3);"#,
            ok("{\"a\":[1,2,3]}\n"),
        ),
    ]
}

fn json_edit_text_case_table() -> Vec<(&'static str, &'static str, Expect)> {
    let mut cases = json_edit_text_cases_a();
    cases.extend(json_edit_text_cases_b());
    cases
}


fn jsonb_rendered_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        // JSONB equivalents, rendered through json().
        (
            "jsonb_insert_missing_parent_index",
            r#"SELECT json(jsonb_insert(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_set_missing_parent_index",
            r#"SELECT json(jsonb_set(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_replace_missing_parent_index",
            r#"SELECT json(jsonb_replace(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_array_insert_missing_parent_index",
            r#"SELECT json(jsonb_array_insert(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_array_insert_missing_parent_valid",
            r"SELECT json(jsonb_array_insert(jsonb('{}'),'$.a[0]',1));",
            ok("{\"a\":[1]}\n"),
        ),
        (
            "jsonb_set_missing_parent_valid",
            r"SELECT json(jsonb_set(jsonb('{}'),'$.a[0]',1));",
            ok("{\"a\":[1]}\n"),
        ),
        (
            "jsonb_insert_missing_deep_from_end",
            r#"SELECT json(jsonb_insert(jsonb('{"a":1}'),'$.b.c[#-1]',99));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_insert_array_out_of_range",
            r"SELECT json(jsonb_insert(jsonb('[1]'),'$[5]',99));",
            ok("[1]\n"),
        ),
        (
            "jsonb_set_array_out_of_range",
            r"SELECT json(jsonb_set(jsonb('[1]'),'$[5]',99));",
            ok("[1]\n"),
        ),
        (
            "jsonb_array_insert_array_out_of_range",
            r"SELECT json(jsonb_array_insert(jsonb('[1]'),'$[5]',99));",
            ok("[1]\n"),
        ),
        (
            "jsonb_array_insert_array_append_index",
            r"SELECT json(jsonb_array_insert(jsonb('[1]'),'$[1]',99));",
            ok("[1,99]\n"),
        ),
        (
            "jsonb_insert_append_hash_valid",
            r#"SELECT json(jsonb_insert(jsonb('{"a":[1,2]}'),'$.a[#]',3));"#,
            ok("{\"a\":[1,2,3]}\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn jsonb_hex_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        // JSONB equivalents, compared via exact hex oracle output.
        (
            "jsonb_insert_missing_parent_index_hex",
            r#"SELECT hex(jsonb_insert(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_set_missing_parent_index_hex",
            r#"SELECT hex(jsonb_set(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_replace_missing_parent_index_hex",
            r#"SELECT hex(jsonb_replace(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_array_insert_missing_parent_index_hex",
            r#"SELECT hex(jsonb_array_insert(jsonb('{"a":1}'),'$.b[5]',99));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_insert_missing_deep_from_end_hex",
            r#"SELECT hex(jsonb_insert(jsonb('{"a":1}'),'$.b.c[#-1]',99));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_array_insert_missing_parent_valid_hex",
            r"SELECT hex(jsonb_array_insert(jsonb('{}'),'$.a[0]',1));",
            ok("5C1A612B1331\n"),
        ),
        (
            "jsonb_insert_array_out_of_range_hex",
            r"SELECT hex(jsonb_insert(jsonb('[1]'),'$[5]',99));",
            ok("2B1331\n"),
        ),
        (
            "jsonb_set_array_out_of_range_hex",
            r"SELECT hex(jsonb_set(jsonb('[1]'),'$[5]',99));",
            ok("2B1331\n"),
        ),
        (
            "jsonb_array_insert_array_out_of_range_hex",
            r"SELECT hex(jsonb_array_insert(jsonb('[1]'),'$[5]',99));",
            ok("2B1331\n"),
        ),
        (
            "jsonb_array_insert_array_append_index_hex",
            r"SELECT hex(jsonb_array_insert(jsonb('[1]'),'$[1]',99));",
            ok("5B1331233939\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn json_lazy_ignored_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        // Lazy malformed paths: ignored when a container type mismatch stops
        // the walk before the malformed step.
        (
            "lazy_extract_missing_key_bracket_hash",
            r#"SELECT json_extract('{"a":1}','$.b[#1]');"#,
            ok("\n"),
        ),
        (
            "lazy_extract_scalar_value_bracket_hash",
            r#"SELECT json_extract('{"a":1}','$.a[#1]');"#,
            ok("\n"),
        ),
        (
            "lazy_extract_object_root_bracket_hash",
            r#"SELECT json_extract('{"a":1}','$[#1]');"#,
            ok("\n"),
        ),
        (
            "lazy_extract_missing_key_malformed",
            r#"SELECT json_extract('{"a":1}','$.b.c[bad]');"#,
            ok("\n"),
        ),
        (
            "lazy_extract_scalar_element_malformed",
            r#"SELECT json_extract('{"a":[1]}','$.a[0][bad]');"#,
            ok("\n"),
        ),
        (
            "lazy_extract_object_root_bad",
            r#"SELECT json_extract('{"a":1}','$[bad]');"#,
            ok("\n"),
        ),
        (
            "lazy_set_scalar_target_malformed",
            r#"SELECT json_set('{"a":1}','$.a[bad]',2);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "lazy_set_scalar_target_unterminated",
            r#"SELECT json_set('{"a":1}','$.a[1',2);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "lazy_set_object_target_malformed",
            r#"SELECT json_set('{"a":{}}','$.a[bad]',2);"#,
            ok("{\"a\":{}}\n"),
        ),
        (
            "lazy_set_object_root_unterminated",
            r#"SELECT json_set('{"a":1}','$[1',99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "lazy_insert_scalar_target_bracket_hash",
            r#"SELECT json_insert('{"a":1}','$.a[#1]',2);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "lazy_jsonb_set_object_root_unterminated",
            r#"SELECT json(jsonb_set(jsonb('{"a":1}'),'$[1',2));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "lazy_jsonb_set_scalar_target_malformed",
            r#"SELECT json(jsonb_set(jsonb('{"a":1}'),'$.a[bad]',2));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "lazy_jsonb_set_element_malformed",
            r#"SELECT json(jsonb_set(jsonb('{"a":[1]}'),'$.a[0][bad]',2));"#,
            ok("{\"a\":[1]}\n"),
        ),
        (
            "lazy_jsonb_extract_object_root_bracket_hash",
            r#"SELECT json(jsonb_extract(jsonb('{"a":1}'),'$[#1]'));"#,
            ok("\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn json_lazy_error_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        // Lazy malformed paths: errors once the walk reaches the malformed
        // step on the matching container type.
        (
            "error_extract_array_bracket_hash",
            r"SELECT json_extract('[1,2,3]','$[#1]');",
            bad_json_path("$[#1]"),
        ),
        (
            "error_set_missing_key_malformed",
            r#"SELECT json_set('{"a":1}','$.b[bad]',2);"#,
            bad_json_path("$.b[bad]"),
        ),
        (
            "error_set_array_target_malformed",
            r#"SELECT json_set('{"a":[1]}','$.a[bad]',2);"#,
            bad_json_path("$.a[bad]"),
        ),
        (
            "error_set_array_root_bad",
            r"SELECT json_set('[1]','$[bad]',2);",
            bad_json_path("$[bad]"),
        ),
        (
            "error_set_array_root_unterminated",
            r"SELECT json_set('[1]','$[1',2);",
            bad_json_path("$[1"),
        ),
        (
            "error_insert_array_root_bad",
            r"SELECT json_insert('[1]','$[bad]',2);",
            bad_json_path("$[bad]"),
        ),
        (
            "error_insert_array_root_unterminated",
            r"SELECT json_insert('[1]','$[1',2);",
            bad_json_path("$[1"),
        ),
        (
            "error_set_deep_malformed",
            r#"SELECT json_set('{"a":[1]}','$.a[bad][0]',2);"#,
            bad_json_path("$.a[bad][0]"),
        ),
        (
            "error_insert_missing_key_bracket_hash",
            r#"SELECT json_insert('{"a":1}','$.b[#1]',2);"#,
            bad_json_path("$.b[#1]"),
        ),
        (
            "error_insert_array_target_bracket_hash",
            r#"SELECT json_insert('{"a":[]}','$.a[#1]',2);"#,
            bad_json_path("$.a[#1]"),
        ),
        (
            "error_jsonb_set_missing_key_malformed",
            r#"SELECT json(jsonb_set(jsonb('{"a":1}'),'$.b[bad]',2));"#,
            bad_json_path("$.b[bad]"),
        ),
        (
            "error_jsonb_set_array_target_malformed",
            r#"SELECT json(jsonb_set(jsonb('{"a":[1]}'),'$.a[bad]',2));"#,
            bad_json_path("$.a[bad]"),
        ),
        (
            "error_jsonb_extract_array_bracket_hash",
            r"SELECT json(jsonb_extract(jsonb('[1]'),'$[#1]'));",
            bad_json_path("$[#1]"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

// ---------------------------------------------------------------------------
// 3. Multiple CHECK constraints
// ---------------------------------------------------------------------------

#[test]
fn multiple_check_constraints_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {ORACLE}");
        return;
    }
    let dir = TempDir::new("multiple_check");
    let cases: &[(&str, &str, Expect)] = &[
        (
            "unnamed_second_check_fails",
            r"CREATE TABLE t(a CHECK(a>0) CHECK(a<10)); INSERT INTO t VALUES(20);",
            fail("Error in 2nd command line argument: CHECK constraint failed: a<10\n"),
        ),
        (
            "unnamed_first_check_fails",
            r"CREATE TABLE t(a CHECK(a>0) CHECK(a<10)); INSERT INTO t VALUES(-1);",
            fail("Error in 2nd command line argument: CHECK constraint failed: a>0\n"),
        ),
        (
            "unnamed_valid_value_succeeds",
            r"CREATE TABLE t(a CHECK(a>0) CHECK(a<10)); INSERT INTO t VALUES(5); SELECT * FROM t;",
            ok("5\n"),
        ),
        (
            "named_second_check_fails",
            r"CREATE TABLE t(a CONSTRAINT c1 CHECK(a>0) CONSTRAINT c2 CHECK(a<10)); INSERT INTO t VALUES(20);",
            fail("Error in 2nd command line argument: CHECK constraint failed: c2\n"),
        ),
        (
            "named_first_check_fails",
            r"CREATE TABLE t(a CONSTRAINT c1 CHECK(a>0) CONSTRAINT c2 CHECK(a<10)); INSERT INTO t VALUES(-1);",
            fail("Error in 2nd command line argument: CHECK constraint failed: c1\n"),
        ),
        (
            "named_valid_value_succeeds",
            r"CREATE TABLE t(a CONSTRAINT c1 CHECK(a>0) CONSTRAINT c2 CHECK(a<10)); INSERT INTO t VALUES(5); SELECT * FROM t;",
            ok("5\n"),
        ),
        (
            "alter_add_column_second_check_fails",
            r"CREATE TABLE t(a); ALTER TABLE t ADD COLUMN b CHECK(b>0) CHECK(b<10); INSERT INTO t VALUES(1,20);",
            fail("Error in 2nd command line argument: CHECK constraint failed: b<10\n"),
        ),
        (
            "alter_add_column_first_check_fails",
            r"CREATE TABLE t(a); ALTER TABLE t ADD COLUMN b CHECK(b>0) CHECK(b<10); INSERT INTO t VALUES(1,-1);",
            fail("Error in 2nd command line argument: CHECK constraint failed: b>0\n"),
        ),
        (
            "alter_add_column_valid_value_succeeds",
            r"CREATE TABLE t(a); ALTER TABLE t ADD COLUMN b CHECK(b>0) CHECK(b<10); INSERT INTO t VALUES(1,5); SELECT * FROM t;",
            ok("1|5\n"),
        ),
        (
            "multi_row_insert_second_check_fails",
            r"CREATE TABLE t(a CHECK(a>0) CHECK(a<10)); INSERT INTO t VALUES(5),(20);",
            fail("Error in 2nd command line argument: CHECK constraint failed: a<10\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir.path(), name, &[], sql, expect);
    }

    // UPDATE against the second and first CHECK, and a valid UPDATE.
    let update_setup = &["CREATE TABLE t(a CHECK(a>0) CHECK(a<10)); INSERT INTO t VALUES(5);"];
    let update_cases: &[(&str, &str, Expect)] = &[
        (
            "update_second_check_fails",
            "UPDATE t SET a=20;",
            fail("Error in 2nd command line argument: CHECK constraint failed: a<10\n"),
        ),
        (
            "update_first_check_fails",
            "UPDATE t SET a=-1;",
            fail("Error in 2nd command line argument: CHECK constraint failed: a>0\n"),
        ),
        (
            "update_valid_value_succeeds",
            "UPDATE t SET a=8; SELECT * FROM t;",
            ok("8\n"),
        ),
    ];
    for (name, sql, expect) in update_cases {
        check_case(dir.path(), name, update_setup, sql, expect);
    }
}

// ---------------------------------------------------------------------------
// 4. Inner-join forward ON references
// ---------------------------------------------------------------------------

#[test]
fn join_forward_on_reference_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {ORACLE}");
        return;
    }
    let dir = TempDir::new("join_forward_on");
    let setup = &[
        "CREATE TABLE a(id INTEGER, k INTEGER);",
        "CREATE TABLE b(id INTEGER, k INTEGER);",
        "CREATE TABLE c(id INTEGER, k INTEGER);",
        "INSERT INTO a VALUES(1,1),(2,2);",
        "INSERT INTO b VALUES(1,6),(5,6),(6,6),(2,2);",
        "INSERT INTO c VALUES(6,6),(7,7);",
    ];

    check_case(
        dir.path(),
        "inner_join_forward_on_limited",
        setup,
        r"SELECT a.id,b.id,c.id FROM a JOIN b ON b.k=c.k JOIN c ON 1 ORDER BY 1,2,3 LIMIT 3;",
        &ok("1|1|6\n1|5|6\n1|6|6\n"),
    );
    check_case(
        dir.path(),
        "inner_join_forward_on_all_rows",
        setup,
        r"SELECT a.id,b.id,c.id FROM a JOIN b ON b.k=c.k JOIN c ON 1 ORDER BY 1,2,3;",
        &ok("1|1|6\n1|5|6\n1|6|6\n2|1|6\n2|5|6\n2|6|6\n"),
    );
    check_case(
        dir.path(),
        "inner_join_forward_on_repeated_condition",
        setup,
        r"SELECT a.id,b.id,c.id FROM a JOIN b ON b.k=c.k JOIN c ON c.k=b.k ORDER BY 1,2,3;",
        &ok("1|1|6\n1|5|6\n1|6|6\n2|1|6\n2|5|6\n2|6|6\n"),
    );
    check_case(
        dir.path(),
        "inner_join_forward_on_with_where",
        setup,
        r"SELECT a.id,b.id,c.id FROM a JOIN b ON b.k=c.k JOIN c ON 1 WHERE a.id=1 ORDER BY 1,2,3 LIMIT 2;",
        &ok("1|1|6\n1|5|6\n"),
    );
    let forward_on_error =
        "Parse error in 2nd command line argument: ON clause references tables to its right\n";
    check_case(
        dir.path(),
        "left_join_forward_on_error",
        setup,
        r"SELECT a.id,b.id,c.id FROM a LEFT JOIN b ON b.k=c.k LEFT JOIN c ON 1;",
        &fail(forward_on_error),
    );
    check_case(
        dir.path(),
        "right_join_forward_on_error",
        setup,
        r"SELECT a.id,b.id,c.id FROM a RIGHT JOIN b ON b.k=c.k RIGHT JOIN c ON 1;",
        &fail(forward_on_error),
    );
    check_case(
        dir.path(),
        "full_join_forward_on_error",
        setup,
        r"SELECT a.id,b.id,c.id FROM a FULL JOIN b ON b.k=c.k FULL JOIN c ON 1;",
        &fail(forward_on_error),
    );
}

// ---------------------------------------------------------------------------
// 5. Invalid trailing ON CONFLICT
// ---------------------------------------------------------------------------

#[test]
fn trailing_on_conflict_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {ORACLE}");
        return;
    }
    let dir = TempDir::new("on_conflict");
    let check_on_conflict_error = concat!(
        "Parse error in 2nd command line argument: near \"ON\": syntax error\n",
        "  CREATE TABLE t(a CHECK(a>0) ON CONFLICT FAIL);\n",
        "                error here ---^\n",
    );
    let default_on_conflict_error = concat!(
        "Parse error in 2nd command line argument: near \"ON\": syntax error\n",
        "  CREATE TABLE t(a DEFAULT 1 ON CONFLICT FAIL);\n",
        "               error here ---^\n",
    );
    let bare_on_conflict_error = concat!(
        "Parse error in 2nd command line argument: near \"ON\": syntax error\n",
        "  CREATE TABLE t(a ON CONFLICT FAIL);\n",
        "                   ^--- error here\n",
    );

    let cases: &[(&str, &str, Expect)] = &[
        (
            "check_then_on_conflict",
            r"CREATE TABLE t(a CHECK(a>0) ON CONFLICT FAIL);",
            fail(check_on_conflict_error),
        ),
        (
            "default_then_on_conflict",
            r"CREATE TABLE t(a DEFAULT 1 ON CONFLICT FAIL);",
            fail(default_on_conflict_error),
        ),
        (
            "bare_column_then_on_conflict",
            r"CREATE TABLE t(a ON CONFLICT FAIL);",
            fail(bare_on_conflict_error),
        ),
        (
            "primary_key_on_conflict_valid",
            r"CREATE TABLE t(a PRIMARY KEY ON CONFLICT FAIL); SELECT 1;",
            ok("1\n"),
        ),
        (
            "not_null_on_conflict_valid",
            r"CREATE TABLE t(a NOT NULL ON CONFLICT FAIL); SELECT 1;",
            ok("1\n"),
        ),
        (
            "unique_on_conflict_valid",
            r"CREATE TABLE t(a UNIQUE ON CONFLICT FAIL); SELECT 1;",
            ok("1\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir.path(), name, &[], sql, expect);
    }
}

// ---------------------------------------------------------------------------
// 6. Invalid JSON path $[#1]
// ---------------------------------------------------------------------------

#[test]
fn invalid_json_hash_index_path_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {ORACLE}");
        return;
    }
    let dir = TempDir::new("json_hash_path");
    let bad_path = bad_json_path("$[#1]");
    invalid_json_non_array_cases(dir.path());
    invalid_json_jsonb_cases(dir.path());
    invalid_json_array_cases(dir.path(), &bad_path);
}

fn invalid_json_non_array_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        // Non-array JSON documents return the document unchanged (or NULL for
        // extraction).
        (
            "json_set_object_unchanged",
            r#"SELECT json_set('{"a":1}', '$[#1]', 99);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_insert_object_unchanged",
            r#"SELECT json_insert('{"a":1}', '$[#1]', 2);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_replace_object_unchanged",
            r#"SELECT json_replace('{"a":1}', '$[#1]', 2);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_array_insert_object_unchanged",
            r#"SELECT json_array_insert('{"a":1}', '$[#1]', 2);"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "json_extract_object_null",
            r#"SELECT json_extract('{"a":1}', '$[#1]');"#,
            ok("\n"),
        ),
        (
            "json_set_nested_object_unchanged",
            r#"SELECT json_set('{"a":{"b":1}}', '$.a[#1]', 2);"#,
            ok("{\"a\":{\"b\":1}}\n"),
        ),
        (
            "json_insert_nested_object_unchanged",
            r#"SELECT json_insert('{"a":{"b":1}}', '$.a[#1]', 2);"#,
            ok("{\"a\":{\"b\":1}}\n"),
        ),
        (
            "json_array_insert_nested_object_unchanged",
            r#"SELECT json_array_insert('{"a":{"b":1}}', '$.a[#1]', 2);"#,
            ok("{\"a\":{\"b\":1}}\n"),
        ),
        (
            "json_extract_scalar_null",
            r"SELECT json_extract('1', '$[#1]');",
            ok("\n"),
        ),
        (
            "json_set_scalar_unchanged",
            r"SELECT json_set('1', '$[#1]', 2);",
            ok("1\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn invalid_json_jsonb_cases(dir: &Path) {
    let cases: &[(&str, &str, Expect)] = &[
        // Non-array JSONB documents.
        (
            "jsonb_set_object_unchanged",
            r#"SELECT json(jsonb_set(jsonb('{"a":1}'), '$[#1]', 99));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_set_object_unchanged_hex",
            r#"SELECT hex(jsonb_set(jsonb('{"a":1}'), '$[#1]', 99));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_insert_object_unchanged",
            r#"SELECT json(jsonb_insert(jsonb('{"a":1}'), '$[#1]', 2));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_insert_object_unchanged_hex",
            r#"SELECT hex(jsonb_insert(jsonb('{"a":1}'), '$[#1]', 2));"#,
            ok("4C17611331\n"),
        ),
        (
            "jsonb_replace_object_unchanged",
            r#"SELECT json(jsonb_replace(jsonb('{"a":1}'), '$[#1]', 2));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_array_insert_object_unchanged",
            r#"SELECT json(jsonb_array_insert(jsonb('{"a":1}'), '$[#1]', 2));"#,
            ok("{\"a\":1}\n"),
        ),
        (
            "jsonb_extract_object_null",
            r#"SELECT json(jsonb_extract(jsonb('{"a":1}'), '$[#1]'));"#,
            ok("\n"),
        ),
        (
            "jsonb_extract_object_null_hex",
            r#"SELECT hex(jsonb_extract(jsonb('{"a":1}'), '$[#1]'));"#,
            ok("\n"),
        ),
        (
            "jsonb_set_scalar_unchanged",
            r"SELECT json(jsonb_set(jsonb('1'), '$[#1]', 2));",
            ok("1\n"),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}

fn invalid_json_array_cases(dir: &Path, bad_path: &Expect) {
    let bad_path = bad_path.clone();
    let cases: &[(&str, &str, Expect)] = &[
        // Array documents error exactly.
        (
            "json_set_array_error",
            r"SELECT json_set('[1,2,3]', '$[#1]', 99);",
            bad_path.clone(),
        ),
        (
            "json_insert_array_error",
            r"SELECT json_insert('[1]', '$[#1]', 2);",
            bad_path.clone(),
        ),
        (
            "json_insert_empty_array_error",
            r"SELECT json_insert('[]', '$[#1]', 2);",
            bad_path.clone(),
        ),
        (
            "json_replace_array_error",
            r"SELECT json_replace('[1]', '$[#1]', 2);",
            bad_path.clone(),
        ),
        (
            "json_array_insert_array_error",
            r"SELECT json_array_insert('[1]', '$[#1]', 2);",
            bad_path.clone(),
        ),
        (
            "json_extract_array_error",
            r"SELECT json_extract('[1,2,3]', '$[#1]');",
            bad_path.clone(),
        ),
        (
            "jsonb_insert_array_error",
            r"SELECT json(jsonb_insert(jsonb('[1]'), '$[#1]', 2));",
            bad_path.clone(),
        ),
        (
            "jsonb_insert_array_error_hex",
            r"SELECT hex(jsonb_insert(jsonb('[1]'), '$[#1]', 2));",
            bad_path.clone(),
        ),
        (
            "jsonb_insert_array_raw_error",
            r"SELECT jsonb_insert(jsonb('[1]'), '$[#1]', 2);",
            bad_path.clone(),
        ),
        (
            "jsonb_set_array_error",
            r"SELECT json(jsonb_set(jsonb('[1]'), '$[#1]', 99));",
            bad_path.clone(),
        ),
        (
            "jsonb_set_array_error_hex",
            r"SELECT hex(jsonb_set(jsonb('[1]'), '$[#1]', 99));",
            bad_path.clone(),
        ),
        (
            "jsonb_replace_array_error",
            r"SELECT json(jsonb_replace(jsonb('[1]'), '$[#1]', 2));",
            bad_path.clone(),
        ),
        (
            "jsonb_array_insert_array_error",
            r"SELECT json(jsonb_array_insert(jsonb('[1]'), '$[#1]', 2));",
            bad_path.clone(),
        ),
        (
            "jsonb_extract_array_error",
            r"SELECT json(jsonb_extract(jsonb('[1]'), '$[#1]'));",
            bad_path.clone(),
        ),
        (
            "jsonb_extract_array_error_hex",
            r"SELECT hex(jsonb_extract(jsonb('[1]'), '$[#1]'));",
            bad_path.clone(),
        ),
    ];

    for (name, sql, expect) in cases {
        check_case(dir, name, &[], sql, expect);
    }
}
