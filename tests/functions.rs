//! Differential tests for the math, misc and connection-independent functions.
//!
//! Each query runs in our engine and in the reference `sqlite3` CLI; the
//! rendered list-mode output must match exactly. Cases with non-deterministic
//! results (`random`, `randomblob`) only compare their type and length.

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

const EMPTY_SEED: &str = "PRAGMA user_version = 0;";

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

fn render(result: &executor::QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    render(&result)
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-functions-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

/// Runs each query in both engines and reports every mismatch at once.
fn check_queries(name: &str, seed: &str, queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup(name);
    if !seed.is_empty() {
        sqlite3(&db, seed);
    }
    let mut failures = Vec::new();

    for query in queries {
        let expected = sqlite3(&db, query);
        let actual = ours(&db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches for {name}:\n{}",
        failures.join("\n\n")
    );
}

/// Rounding, domain and type edges for the math functions.
const MATH_QUERIES: &[&str] = &[
    // rounding family: always REAL, NULL for non-numeric input
    "SELECT ceil(1.2), ceil(-1.2), ceiling(1.2), floor(1.8), floor(-1.8), trunc(1.8), trunc(-1.8)",
    "SELECT ceil(2), floor(2), trunc(2), ceil('12'), ceil(' 12 '), ceil('12abc')",
    "SELECT ceil('abc'), ceil(x'3132'), ceil(NULL), trunc(NULL), typeof(ceil(1.2))",
    // pi
    "SELECT pi(), typeof(pi()), pi() > 3.14 AND pi() < 3.15",
    // sqrt / exp / ln / log family (rounded where the decimal expansion is
    // not exactly representable, since the shell's REAL rendering is another lane)
    "SELECT sqrt(4), round(sqrt(2), 9), sqrt(0), sqrt(-1), sqrt('16')",
    "SELECT exp(0), round(exp(1), 9), exp(-1000), ln(1), ln(0), ln(-1)",
    "SELECT round(log(8), 9), log(100), log(1), log(0), log(2, 8), log(10, 1000)",
    "SELECT log(1, 8), log(0, 8), log(2, 0), log(2, -1)",
    "SELECT log10(100), log10(0), log2(8), log2(0), log10(-5)",
    // pow / power / mod
    "SELECT pow(2, 10), round(pow(2, 0.5), 9), power(2, 3), pow(-1, 0.5), pow(0, -1)",
    "SELECT mod(7, 3), mod(-7, 3), mod(7, -3), mod(7, 0), mod(7.5, 2), mod('abc', 2)",
    // degrees / radians and trig
    "SELECT round(degrees(pi()), 9), round(radians(180), 9), degrees(0), radians(0)",
    "SELECT sin(0), cos(0), tan(0), asin(0), acos(1), atan(0)",
    "SELECT asin(2), acos(2), round(atan2(1, 1), 9), round(atan2(0, -1), 9), atan2(-1, 0)",
    "SELECT sinh(0), cosh(0), tanh(0), asinh(0), acosh(1), acosh(0), atanh(0), atanh(2)",
    "SELECT typeof(sin(0)), typeof(atan2(1,1)), typeof(pi())",
];

/// Misc scalar functions and the constant connection functions.
const MISC_QUERIES: &[&str] = &[
    // if / iif (the `if` spelling is blocked by the parser treating it as a
    // keyword, so only `iif` is exercised here)
    "SELECT iif(1, 'yes', 'no'), iif(0, 'yes', 'no'), iif(NULL, 'yes', 'no')",
    "SELECT typeof(iif(1, 1, 2.0)), typeof(iif(0, 1, 2.0)), iif('', 'a', 'b'), iif('x', 'a', 'b')",
    // sign
    "SELECT sign(3), sign(-3), sign(0), sign(0.0), sign(-0.0)",
    "SELECT sign('5'), sign('5.5'), sign('abc'), sign(''), sign(x'35'), sign(NULL)",
    "SELECT typeof(sign(3)), typeof(sign('5')), typeof(sign('abc'))",
    // zeroblob
    "SELECT length(zeroblob(5)), typeof(zeroblob(5)), length(zeroblob(0)), length(zeroblob(-1))",
    "SELECT hex(zeroblob(3)), length(zeroblob('3'))",
    // likelihood / likely / unlikely return their argument
    "SELECT likelihood(5, 0.5), likely(5), unlikely(5), likelihood(NULL, 0.5)",
    "SELECT typeof(likelihood(5, 0.5)), likelihood('abc', 0.5), likely('x')",
    // version
    "SELECT sqlite_version()",
    // non-deterministic functions: only compare stable properties
    "SELECT typeof(random()), typeof(randomblob(5)), length(randomblob(5)), typeof(zeroblob(2))",
    "SELECT length(randomblob(0)), length(randomblob(-1)), typeof(randomblob(0))",
];

#[test]
fn math_functions_match_reference_sqlite() {
    check_queries("math", EMPTY_SEED, MATH_QUERIES);
}

#[test]
fn misc_functions_match_reference_sqlite() {
    check_queries("misc", EMPTY_SEED, MISC_QUERIES);
}

/// JSON scalar functions (the `jsonb_*` variants and the `->`/`->>`
/// operators are other lanes; subtypes are not modelled, so these cases avoid
/// feeding one JSON function's output into another).
const JSON_QUERIES: &[&str] = &[
    "SELECT json('  { \"a\" : 1 , \"b\" : [ true, null ] } ')",
    "SELECT json('1.0'), json('1e2'), json('1E+2'), json('0.5'), json('123456789012345678901234567890')",
    "SELECT json('\"a\"'), json('null'), json('[ ]'), json('{ }')",
    "SELECT json_valid('{\"a\":1}'), json_valid('{a:1}'), json_valid('1'), json_valid(''), json_valid(NULL), json_valid('[1,]')",
    "SELECT json_type('{\"a\":[1,true,null]}'), json_type('{\"a\":[1,true,null]}','$.a'), json_type('{\"a\":1}','$.a'), json_type('{\"a\":1}','$.b')",
    "SELECT json_type('1'), json_type('1.5'), json_type('\"x\"'), json_type('true'), json_type('null'), json_type('[]'), json_type('{}')",
    "SELECT json_type('1e2'), json_type('1.0'), json_type('-3')",
    "SELECT json_array(), json_array(1,'a',NULL,1.5)",
    "SELECT json_object(), json_object('a',1,'b','x')",
    "SELECT json_quote(1), json_quote('a\"b'), json_quote(NULL), json_quote('[1]')",
    "SELECT json_quote(1.5), json_quote('it''s')",
    "SELECT json_extract('{\"a\":{\"b\":[10,20]}}','$.a.b[1]'), json_extract('[1,2,3]','$[#-1]'), json_extract('{\"a\":1}','$.a','$.b')",
    "SELECT json_extract('{\"a\":1}'), json_extract('[1,2]','$[0]')",
    "SELECT json_set('{\"a\":1}','$.a',2), json_set('{\"a\":1}','$.b',3), json_insert('{\"a\":1}','$.a',2), json_replace('{\"a\":1}','$.a',2)",
    "SELECT json_remove('{\"a\":1,\"b\":2}','$.a'), json_remove('[1,2,3]','$[1]')",
    "SELECT json_patch('{\"a\":1,\"b\":2}','{\"a\":3,\"c\":4}'), json_patch('{\"a\":1}','{\"a\":null}')",
    "SELECT json_pretty('{\"a\":1,\"b\":[1,2]}'), json_pretty('[1,2]', '  ')",
    "SELECT json_error_position('{\"a\":1}'), json_error_position('x')",
    "SELECT json_array_length('[1,2,3]'), json_array_length('{\"a\":[1,2]}','$.a'), json_array_length('{\"a\":1}')",
    "SELECT json_set('[1,2]','$[0]',9), json_set('[1,2]','$[5]',9), json_insert('[1,2]','$[2]',9), json_insert('[1,2]','$[0]',9)",
    "SELECT json_set('{}','$.a.b',1), json_set('{\"a\":{}}','$.a.b',1), json_set('{\"a\":1}','$.a.b',1)",
    "SELECT json_patch('{\"a\":{\"b\":1}}','{\"a\":{\"c\":2}}'), json_patch('[1,2]','[3]')",
];

#[test]
fn json_functions_match_reference_sqlite() {
    check_queries("json", EMPTY_SEED, JSON_QUERIES);
}
