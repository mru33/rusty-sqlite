//! Differential tests for the scalar functions we implement.
//!
//! Every query runs in our engine and in the reference `sqlite3` CLI, and the
//! rendered list-mode output must match exactly. Cases are split into pure
//! expressions, nested/chained calls, and calls used in `WHERE`/`ORDER BY`/
//! `GROUP BY` over a small table.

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

/// Creates a valid empty database file so our pager can open it.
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

fn ours_try(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(render(&result)),
        Err(error) => Err(error.to_string()),
    }
}

fn sqlite3_try(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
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

/// Edge values for the single-argument and variadic scalar functions.
const SCALAR_QUERIES: &[&str] = &[
    // length: text (multibyte, NUL), blob, integer, real, NULL
    "SELECT length('hello'), length('héllo'), length('日本語'), length('😀ab')",
    "SELECT length(''), length(x'00ff'), length(x'')",
    "SELECT length(12345), length(0), length(-12), length(1.5), length(NULL)",
    "SELECT length(1e100), length(-0.0)",
    // lower / upper: ASCII, non-ASCII, numbers, NULL
    "SELECT lower('ABC'), upper('abc'), lower('ÄÖÜ'), upper('äöü')",
    "SELECT lower('MiXeD 123!'), upper('MiXeD 123!')",
    "SELECT lower('日本語'), upper('日本語'), lower('İ')",
    "SELECT lower(NULL), upper(NULL)",
    "SELECT lower(123), upper(1.5)",
    "SELECT lower(x'414243'), upper(x'616263')",
    // substr / substring: negative/zero start, negative length, out of range
    "SELECT substr('abcdef', 2, 3), substr('abcdef', -2), substr('abcdef', 0, 2)",
    "SELECT substr('abcdef', 0), substr('abcdef', 1, 0), substr('abcdef', -1, 1)",
    "SELECT substr('abcdef', 3, -1), substr('abcdef', 2, -10), \
     substr('abcdef', 10)",
    "SELECT substr('abcdef', -10), substr('abcdef', -7), substr('abcdef', -6)",
    "SELECT substr('abcdef', 2, -2), substr('abcdef', -3, -2), substr('abcdef', -1, -5)",
    "SELECT substr('héllo', 2, 3), substr('日本語abc', 2, 2), substr('😀😁😂', 2, 1)",
    "SELECT substr(NULL, 1, 2), substr('abc', NULL), substr('abc', 1, NULL)",
    "SELECT substring('abcdef', 2, 3), substring('日本語', -1)",
    "SELECT substr(123456, 2, 3), substr(3.14159, 2, 3)",
    "SELECT substr('abcdef', 2.9, 2.9), substr('abcdef', '2', '2')",
    // trim / ltrim / rtrim: one and two arguments, NULL characters, multibyte
    "SELECT trim('  x  '), ltrim('  x  '), rtrim('  x  ')",
    "SELECT trim('xxabcxx', 'x'), ltrim('xxabcxx', 'x'), rtrim('xxabcxx', 'x')",
    "SELECT trim('abc', 'ac'), trim('abc', 'ca'), ltrim('abc', 'ab')",
    "SELECT trim('xyx', ''), trim('', 'x'), ltrim('', '')",
    "SELECT trim(NULL), trim('x', NULL), trim(NULL, 'x')",
    "SELECT trim('  héllo  '), trim('--日本語--', '-'), trim('äöä', 'ä')",
    "SELECT trim(' ab ', ' '), trim(123), trim(x'2020')",
    "SELECT trim('abcba', 'ab'), ltrim('aabbcc', 'ab'), rtrim('aabbcc', 'bc')",
    // replace: empty needle, multibyte, NULL
    "SELECT replace('abcabc', 'bc', 'X'), replace('aaa', 'a', ''), replace('abc', '', 'X')",
    "SELECT replace('héllo', 'é', 'e'), replace('日本語', '本', 'X')",
    "SELECT replace(NULL, 'a', 'b'), replace('a', NULL, 'b'), replace('a', 'b', NULL)",
    "SELECT replace('abc', 'abc', 'xy'), replace('aaaa', 'aa', 'b')",
    "SELECT replace(12321, '2', '9'), replace(x'616263', 'b', 'X')",
    // instr: missing, empty needle, multibyte
    "SELECT instr('hello', 'll'), instr('hello', 'z'), instr('hello', '')",
    "SELECT instr('héllo', 'llo'), instr('日本語', '本'), instr('日本語', '語')",
    "SELECT instr('abc', 'abc'), instr('', ''), instr('', 'a')",
    "SELECT instr(NULL, 'a'), instr('a', NULL)",
    "SELECT instr('aaa', 'a'), instr(12345, 34), instr('abc', 'abcd')",
    // abs: int, real, text, blob, NULL
    "SELECT abs(-5), abs(5), abs(-5.5), abs(0), abs(-0.0)",
    "SELECT abs('-12.5'), abs('abc'), typeof(abs('12')), typeof(abs('abc'))",
    "SELECT abs(NULL), typeof(abs(-5)), typeof(abs(-5.5))",
    "SELECT abs(x'ff'), typeof(abs(x'ff'))",
    // round: 0/1/2 args, negative digits, halfway values
    "SELECT round(2.5), round(-2.5), round(3.5), round(2.4)",
    "SELECT round(2.567, 2), round(2.565, 2), round(2.675, 2), round(1.005, 2)",
    "SELECT round(123.456, -1), round(123.456, -2), round(-123.456, -1)",
    "SELECT round(2.5, 0), round(-2.5, 0), round(2.55, 1)",
    "SELECT round('2.5'), round('abc'), round(NULL), round(5)",
    "SELECT round(5, 1), round(5.0), typeof(round(5)), typeof(round(5, 1))",
    "SELECT round(0.5), round(1.5), round(-0.5), round(-1.5)",
    "SELECT round(1.23456789, 30), round(1.5, 100)",
    // typeof of every value type
    "SELECT typeof(NULL), typeof(1), typeof(1.5), typeof('x'), typeof(x'00')",
    "SELECT typeof(1+1), typeof(1/2), typeof(1/2.0), typeof('1'+0), \
     typeof(CAST('1' AS BLOB))",
    "SELECT typeof(abs(-1)), typeof(length('a')), typeof(min(1,2)), typeof(concat('a'))",
    "SELECT typeof(0), typeof(-0.0), typeof(''), typeof(x'')",
    // hex: text, blob, integer, real, NULL
    "SELECT hex('abc'), hex(x'00ff'), hex('')",
    "SELECT hex(255), hex(-1), hex(0), hex(1.5)",
    "SELECT hex(NULL), hex('日本語'), hex(x'')",
    "SELECT hex(12345), hex(-9223372036854775807 - 1)",
    // quote: text, blob, real, NULL
    "SELECT quote(1), quote(1.5), quote('it''s'), quote(NULL), quote(x'00ff')",
    "SELECT quote(''), quote(x''), quote(-0.0), quote(1e100)",
    "SELECT quote(1234567890123456789), quote(1.0), quote(-1.5)",
    "SELECT quote(0.1), quote(0.5), quote(1.25)",
    // coalesce / ifnull / nullif: NULLs and mixed types
    "SELECT coalesce(NULL, 1, 2), coalesce(NULL, NULL), coalesce(1, 2)",
    "SELECT ifnull(NULL, 'x'), ifnull(1, 'x'), ifnull(NULL, NULL)",
    "SELECT nullif(1, 1), nullif(1, 2), nullif(NULL, 1), nullif(1, NULL), nullif('1', 1)",
    "SELECT typeof(coalesce(NULL, 1.5)), typeof(ifnull(NULL, x'00'))",
    "SELECT coalesce(NULL, 'a', 'b'), coalesce('', 'b'), ifnull(0, 9)",
    // min / max scalar: 2+ args, mixed types, NULL first arg
    "SELECT min(3,1,2), max(3,1,2)",
    "SELECT min('b','a','c'), max('b','a','c')",
    "SELECT min(1,'2'), max(1,'2'), min(1,2.5), max(1,2.5)",
    "SELECT min(NULL, 1), max(NULL, 1), min(1, NULL), max(1,NULL)",
    "SELECT min(1, NULL, 0), max(1, NULL, 0)",
    "SELECT min(x'42', x'41'), max(x'42', x'41')",
    "SELECT min(2, 'a', x'41'), max(2, 'a', x'41')",
    "SELECT typeof(min(1,2.0)), typeof(max(1,2.0)), min(1, '1'), max(1, '1')",
    // iif: true/false/NULL condition, type of branch
    "SELECT iif(1, 'yes', 'no'), iif(0, 'yes', 'no'), iif(NULL, 'yes', 'no')",
    "SELECT iif('', 'a', 'b'), iif('x', 'a', 'b'), iif(0.0, 'a', 'b'), iif(2, 'a', 'b')",
    "SELECT typeof(iif(1, 1, 2.0)), typeof(iif(0, 1, 2.0))",
    // concat: NULLs and numbers
    "SELECT concat('a','b','c'), concat(1,2,3)",
    "SELECT concat('a', NULL, 'b'), concat(NULL, NULL)",
    "SELECT concat(1.5, 'x', x'41')",
    "SELECT concat('x', 42, 3.5), concat('', '')",
];

/// Chained and nested calls.
const NESTED_QUERIES: &[&str] = &[
    "SELECT upper(substr(trim('  hello  '), 2, 3))",
    "SELECT length(replace('banana', 'an', 'X'))",
    "SELECT coalesce(NULL, upper(lower('AbC')), 'x')",
    "SELECT max(length('abc'), length('de'), abs(-1))",
    "SELECT iif(length('abc') > 2, substr('abcdef', -2), 'no')",
    "SELECT round(abs(-2.567), 2)",
    "SELECT instr(lower('ABC'), 'b')",
    "SELECT typeof(concat('a', 1, NULL))",
    "SELECT quote(iif(1, x'00ff', 'x'))",
    "SELECT hex(quote('a''b'))",
    "SELECT trim(hex(123), '03')",
    "SELECT length(hex(x'00ff')), substr(hex(x'00ff'), 2, 2)",
    "SELECT min(max(1, 2), max(3, 0)), max(min(1, 2), min(3, 0))",
    "SELECT nullif(trim('  x  '), 'y'), ifnull(nullif(1,1), 'fallback')",
    "SELECT upper(hex(255)) = '323535'",
];

/// Table used to exercise the functions in `WHERE`, `ORDER BY` and `GROUP BY`.
const CLAUSE_SEED: &str = "CREATE TABLE f(id INTEGER, s TEXT, n INTEGER);\
     INSERT INTO f VALUES\
         (1, 'apple', -3),\
         (2, 'Banana', NULL),\
         (3, 'cherry', 5),\
         (4, 'date', -1),\
         (5, 'Éclair', 2),\
         (6, NULL, 0);";

const CLAUSE_QUERIES: &[&str] = &[
    "SELECT id FROM f WHERE length(s) > 5 ORDER BY id",
    "SELECT id FROM f WHERE upper(s) = 'BANANA' ORDER BY id",
    "SELECT id, s FROM f ORDER BY length(s), id",
    "SELECT substr(s,1,1), count(*) FROM f GROUP BY substr(s,1,1) ORDER BY 1",
    "SELECT coalesce(n, 99) AS c, count(*) FROM f GROUP BY c ORDER BY c",
    "SELECT id FROM f WHERE instr(s,'a') > 0 ORDER BY id",
    "SELECT id, max(n, 0), min(n, 0) FROM f ORDER BY id",
    "SELECT id, typeof(n) FROM f ORDER BY id",
    "SELECT id FROM f WHERE iif(n > 0, 1, 0) ORDER BY id",
    "SELECT id, quote(s) FROM f ORDER BY id",
    "SELECT id FROM f ORDER BY hex(s), id",
    "SELECT id FROM f WHERE replace(lower(s), 'a', '') = 'pp' ORDER BY id",
    "SELECT id, length(coalesce(s, '')) FROM f ORDER BY id",
    "SELECT n, count(*) FROM f GROUP BY abs(n) ORDER BY 1",
    "SELECT id FROM f ORDER BY upper(s) DESC, id",
];

#[test]
fn scalar_functions_match_reference_sqlite() {
    check_queries("scalar", EMPTY_SEED, SCALAR_QUERIES);
}

#[test]
fn nested_functions_match_reference_sqlite() {
    check_queries("nested", EMPTY_SEED, NESTED_QUERIES);
}

#[test]
fn functions_in_clauses_match_reference_sqlite() {
    check_queries("clauses", CLAUSE_SEED, CLAUSE_QUERIES);
}

#[test]
fn abs_of_min_integer_errors_like_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("abs_min");
    sqlite3(&db, EMPTY_SEED);
    let sql = "SELECT abs(-9223372036854775807 - 1)";
    let reference = sqlite3_try(&db, sql);
    let actual = ours_try(&db, sql);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        reference.is_err(),
        "reference sqlite3 unexpectedly succeeded: {reference:?}"
    );
    assert!(
        actual.is_err(),
        "our engine unexpectedly succeeded: {actual:?}"
    );
}

/// New string/misc functions: char, unicode, `octet_length`, `concat_ws`, unistr,
/// `unistr_quote`, unhex, glob, like.
const NEW_STRING_QUERIES: &[&str] = &[
    // char
    "SELECT char(72,105,33), char(), char(0x20ac), char(65.9)",
    "SELECT hex(char(0)), hex(char(0,65)), typeof(char())",
    "SELECT char(-1), char(1114112), hex(char(NULL, 65))",
    // unicode
    "SELECT unicode('A'), unicode('héllo'), unicode('日本語'), unicode('')",
    "SELECT unicode(NULL), unicode(65), unicode(1.5), unicode(x'4100')",
    // octet_length
    "SELECT octet_length(''), octet_length('héllo'), octet_length(x'00ff')",
    "SELECT octet_length(NULL), octet_length(123), octet_length(1.5), octet_length(char(0,1))",
    // concat_ws
    "SELECT concat_ws('-', 'a', 'b', 'c'), concat_ws('', 'a', 'b')",
    "SELECT concat_ws('-', NULL, 'a', NULL), concat_ws('-', NULL), concat_ws(NULL, 'a')",
    "SELECT concat_ws(123, 'a', 'b'), concat_ws('-', 1, 2.5, x'41')",
    // unistr
    r"SELECT unistr('a\u00e9b'), unistr('a\0041b'), unistr('a\\b'), unistr('a\+000041b')",
    r"SELECT unistr(''), unistr(NULL), unistr(65), unistr('plain'), hex(unistr('\u0000'))",
    // unistr_quote
    "SELECT unistr_quote('plain'), unistr_quote('it''s'), unistr_quote('')",
    "SELECT unistr_quote(char(10)), unistr_quote(char(1)), unistr_quote(char(9))",
    "SELECT unistr_quote(x'41'), unistr_quote(x'00ff'), unistr_quote(1.5), unistr_quote(NULL)",
    "SELECT unistr_quote(5), typeof(unistr_quote(5)), unistr_quote(1e100)",
    // unhex
    "SELECT unhex('414243'), hex(unhex('414243')), typeof(unhex('414243'))",
    "SELECT unhex('414'), unhex('zz'), unhex('0x41'), unhex('41 42'), unhex('')",
    "SELECT unhex(NULL), hex(unhex(x'3431')), unhex(65), hex(unhex('4a4b'))",
];

/// printf / format conversions.
const PRINTF_QUERIES: &[&str] = &[
    "SELECT printf('%d %s %x %X %o', 42, 'hi', 255, 255, 8)",
    "SELECT printf('%q', 'a''b'), printf('%Q', 'a''b'), printf('%q', NULL), printf('%Q', NULL)",
    "SELECT printf('%q', 5), printf('%Q', 5), printf('%q', x'41'), printf('%Q', x'41')",
    "SELECT printf('%w', 'a\"b'), printf('%w', NULL), printf('%z', NULL), printf('%z', 'ab')",
    "SELECT printf('%c', 'abc'), printf('%c', 65), printf('%c', NULL), printf('%c', '')",
    "SELECT printf('%s', NULL), printf('%s', x'41'), printf('%s', 1.5), printf('%d', 'abc')",
    "SELECT printf('%d', 3.9), printf('%d', -3.9), printf('%u', -1), printf('%x', -1), printf('%o', -1)",
    "SELECT printf('%f', 3.14159), printf('%.2f', 3.14159), printf('%e', 1234.5), printf('%E', 1234.5)",
    "SELECT printf('%g', 100000), printf('%g', 0.00001234), printf('%G', 0.00001234)",
    "SELECT printf('%10s|', 'ab'), printf('%-10s|', 'ab'), printf('%.2s|', 'abcd')",
    "SELECT printf('%*d|', 5, 42), printf('%.*f|', 2, 3.14159), printf('%05d', 42)",
    "SELECT printf('%+d % d', 5, 5), printf('%+d % d', -5, -5), printf('%#x %#o', 255, 8)",
    "SELECT printf('%08.2f', 3.14159), printf('%10.3f', -3.14159), printf('%.3d', 5)",
    "SELECT printf('%.0d', 0), printf('%.0f', 2.5), printf('%d %d', 1), printf('%d', 1, 2)",
    "SELECT printf('no args'), printf('%%'), printf(NULL), printf()",
    "SELECT printf('%,d', 1234567), printf('%,d', -1234567), printf('%!d', 1234567)",
    "SELECT printf('%b', x'4142'), printf('%b', 'abc'), printf('%b', NULL)",
    "SELECT format('%d', 3), format('%s', 3), format('%!.2f', 3.14159), format('%,d', 1234567)",
];

#[test]
fn new_string_functions_match_reference_sqlite() {
    check_queries("new_string", EMPTY_SEED, NEW_STRING_QUERIES);
}

#[test]
fn printf_matches_reference_sqlite() {
    check_queries("printf", EMPTY_SEED, PRINTF_QUERIES);
}
