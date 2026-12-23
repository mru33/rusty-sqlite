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

/// Quotes `text` as an SQL string literal.
fn quote_sql(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    render(&result)
}

/// Runs a multi-statement script in our engine, rendering each statement's
/// rows the way the CLI prints them.
fn ours_all(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    let results = executor::execute_all(&mut pager, sql)
        .unwrap_or_else(|error| panic!("script failed: {error}\nSQL: {sql}"));
    results
        .iter()
        .map(render)
        .filter(|rendered| !rendered.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs a multi-statement script in the reference CLI.
fn sqlite3_all(db: &Path, sql: &str) -> String {
    sqlite3(db, sql)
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
    // unknown is an argument marker that always yields NULL
    "SELECT quote(unknown(5)), quote(unknown('x')), quote(unknown(NULL)), typeof(unknown(1))",
    // subtype reports the JSON subtype; plain values have none (0)
    "SELECT subtype(NULL), subtype(1), subtype('a'), subtype(1.5), subtype(x'00')",
    // sqlite_log is a no-op in a release build
    "SELECT quote(sqlite_log(1,'msg')), quote(sqlite_log(NULL,'x'))",
    // sqlite_offset is NULL for anything that is not a table column
    "SELECT quote(sqlite_offset(1)), quote(sqlite_offset('a')), quote(sqlite_offset(NULL))",
    // compile options both builds share
    "SELECT quote(sqlite_compileoption_used('DEFAULT_PAGE_SIZE')), quote(sqlite_compileoption_used('DEFAULT_PAGE_SIZE=4096')), quote(sqlite_compileoption_used('bogus')), quote(sqlite_compileoption_used('default_page_size'))",
    "SELECT quote(sqlite_compileoption_get(-1)), quote(sqlite_compileoption_get(1000)), typeof(sqlite_compileoption_get(0))",
    // timediff
    "SELECT timediff('2024-03-01','2024-01-01'), timediff('2024-01-01','2024-03-01'), timediff('2024-01-01 10:00:00','2024-01-01 08:30:00')",
    "SELECT timediff('2024-01-01','2024-01-01'), timediff('2024-01-01 00:00:00.500','2024-01-01 00:00:00.250')",
    "SELECT quote(timediff(NULL,'2024-01-01')), quote(timediff('bad','2024-01-01'))",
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
    "SELECT json_array_insert('[1,2,3]','$[1]',9), json_array_insert('[1,2,3]','$[0]',9), json_array_insert('[1,2,3]','$[3]',9), json_array_insert('[1,2,3]','$[5]',9)",
    "SELECT json_array_insert('[1,2,3]','$[#-1]',9), json_array_insert('{\"a\":[1,2]}','$.a[1]',9), json_array_insert('{}','$.a[0]',1)",
    "SELECT json_array_insert('[1,2]','$[0]',NULL), json_array_insert(NULL,'$[0]',9), json_array_insert('[1,2]',NULL,9)",
    // JSONB: compare the encoded bytes
    "SELECT hex(jsonb('{\"a\":1,\"b\":[true,null,\"x\"]}'))",
    "SELECT hex(jsonb('[1,2.5,-3,1e2]'))",
    "SELECT hex(jsonb('\"abc\"')), hex(jsonb('\"a\\nb\"')), hex(jsonb('null')), hex(jsonb('true'))",
    "SELECT quote(jsonb_extract('{\"a\":1,\"b\":[2,3]}','$.a')), typeof(jsonb_extract('{\"a\":1}','$.a'))",
    "SELECT hex(jsonb_extract('{\"a\":1,\"b\":[2,3]}','$.b')), hex(jsonb_extract('{\"a\":1,\"b\":[2,3]}','$.b[0]'))",
    "SELECT hex(jsonb_array(1,'a',NULL)), hex(jsonb_object('a',1))",
    "SELECT hex(jsonb_set('{\"a\":1}','$.a',2)), hex(jsonb_set('{\"a\":1}','$.b',2))",
    "SELECT hex(jsonb_insert('{\"a\":1}','$.a',2)), hex(jsonb_replace('{\"a\":1}','$.a',2))",
    "SELECT hex(jsonb_remove('{\"a\":1,\"b\":2}','$.a'))",
    "SELECT hex(jsonb_patch('{\"a\":1}','{\"a\":2,\"b\":3}'))",
    "SELECT hex(jsonb_array_insert('[1,2]','$[1]',9))",
    "SELECT hex(jsonb_group_array(x)) FROM (SELECT 1 AS x UNION ALL SELECT 'a' UNION ALL SELECT NULL UNION ALL SELECT 2.5)",
    "SELECT hex(jsonb_group_object(k,v)) FROM (SELECT 'a' AS k, 1 AS v UNION ALL SELECT 'b','x')",
    "SELECT hex(jsonb_extract('{\"a\":1,\"b\":[2,3]}','$.a','$.b','$.x')), hex(jsonb_extract('{\"a\":1}','$'))",
    "SELECT hex(jsonb_set('{\"a\":1}','$.a.b',2)), hex(jsonb_set('{}','$.a[0]',1))",
    "SELECT hex(jsonb_remove('{\"a\":1,\"b\":2,\"c\":3}','$.a','$.c'))",
    "SELECT hex(jsonb_insert('[1,3]','$[1]',2)), hex(jsonb_insert('{\"a\":1}','$.b',2))",
    "SELECT hex(jsonb_array_insert('[1,2,3]','$[#-1]',9)), hex(jsonb_array_insert('{}','$.a[0]',1))",
    "SELECT hex(jsonb_object('a\"b',1)), hex(jsonb_array('a'||char(10)||'b'))",
    "SELECT hex(jsonb_group_array(x)) FROM (SELECT 'a\"b' AS x UNION ALL SELECT 'c')",
    "SELECT quote(jsonb_extract('{\"a\":\"x\\ny\"}','$.a'))",
    // JSONB blobs are accepted by the text JSON functions too
    "SELECT quote(json(x'00')), quote(json_type(x'00')), json_array_length(x'4B13311332')",
    "SELECT json_extract(jsonb('{\"a\":1,\"b\":[2]}'),'$.b')",
    "SELECT json_group_array(x) FROM (SELECT x'00' AS x)",
    "SELECT json_group_array(x) FROM (SELECT jsonb('[1]') AS x)",
    // NB: replacing a larger element with a smaller one can leave a widened
    // header in SQLite's output; this engine always writes the minimal
    // header, so such cases are not compared.
    "SELECT hex(jsonb_patch('{\"a\":{\"b\":1}}','{\"a\":{\"c\":2}}'))",
];

#[test]
fn json_functions_match_reference_sqlite() {
    check_queries("json", EMPTY_SEED, JSON_QUERIES);
}

/// Aggregate functions added after the first scalar batch.
const AGGREGATE_QUERIES: &[&str] = &[
    // string_agg is group_concat with a mandatory separator
    "SELECT string_agg(x,'-') FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT NULL UNION ALL SELECT 3)",
    "SELECT quote(string_agg(x,'-')) FROM (SELECT x FROM (SELECT 1 AS x) WHERE 0)",
    "SELECT string_agg(x,'') FROM (SELECT 'a' AS x UNION ALL SELECT 'b')",
    // median
    "SELECT median(x) FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3)",
    "SELECT median(x) FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)",
    "SELECT median(x) FROM (SELECT 4 AS x UNION ALL SELECT 1 UNION ALL SELECT NULL UNION ALL SELECT 3)",
    "SELECT quote(median(x)) FROM (SELECT 1 AS x WHERE 0)",
    "SELECT median(-2.5), median(7), median(NULL)",
    // percentile family
    "SELECT percentile(x,0), percentile(x,25), percentile(x,50), percentile(x,100) FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)",
    "SELECT percentile_cont(x,0), percentile_cont(x,0.25), percentile_cont(x,0.5), percentile_cont(x,1) FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)",
    "SELECT percentile_disc(x,0), percentile_disc(x,0.25), percentile_disc(x,0.5), percentile_disc(x,1) FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)",
    "SELECT quote(percentile(x,50)), quote(percentile_cont(x,0.5)), quote(percentile_disc(x,0.5)) FROM (SELECT x FROM (SELECT 1 AS x) WHERE 0)",
    "SELECT percentile(x,'50'), percentile_cont(x,'0.5'), percentile_disc(x,0.5) FROM (SELECT 1 AS x UNION ALL SELECT 2)",
    // json aggregates
    "SELECT json_group_array(x) FROM (SELECT 1 AS x UNION ALL SELECT 'a' UNION ALL SELECT NULL UNION ALL SELECT 2.5)",
    "SELECT json_group_array(x) FROM (SELECT 1 AS x WHERE 0)",
    "SELECT json_group_object(k,v) FROM (SELECT 'a' AS k, 1 AS v UNION ALL SELECT 'b', 'x' UNION ALL SELECT 'a', 2)",
    "SELECT json_group_object(k,v) FROM (SELECT 1 AS k, 1 AS v)",
    "SELECT json_group_object(k,v) FROM (SELECT 'a' AS k, NULL AS v)",
    "SELECT json_group_object(k,v) FROM (SELECT NULL AS k, 1 AS v)",
];

#[test]
fn aggregate_functions_match_reference_sqlite() {
    check_queries("aggregate", EMPTY_SEED, AGGREGATE_QUERIES);
}

/// The connection counters need several statements in one session, so each
/// engine runs the whole script against its own copy of the database.
#[test]
fn connection_counters_match_reference_sqlite() {
    const SCRIPT: &str = "
CREATE TABLE t(x);
INSERT INTO t VALUES(1),(2),(3);
SELECT changes(), total_changes();
UPDATE t SET x=x+1 WHERE x>1;
SELECT changes(), total_changes();
DELETE FROM t WHERE x>100;
SELECT changes(), total_changes();
INSERT INTO t VALUES(9);
SELECT last_insert_rowid(), changes(), total_changes();
INSERT INTO t(rowid,x) VALUES(100,5);
SELECT last_insert_rowid(), changes(), total_changes();
CREATE TABLE u(a PRIMARY KEY, b) WITHOUT ROWID;
INSERT INTO u VALUES('k',1),('j',2);
SELECT changes(), total_changes();
UPDATE u SET b=9 WHERE a='k';
SELECT changes(), total_changes();
DELETE FROM u WHERE a='j';
SELECT changes(), total_changes();
";
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let oracle_db = setup("counters-oracle");
    let our_db = setup("counters-ours");
    sqlite3(&oracle_db, EMPTY_SEED);
    sqlite3(&our_db, EMPTY_SEED);
    assert_eq!(
        ours_all(&our_db, SCRIPT),
        sqlite3_all(&oracle_db, SCRIPT).trim_end()
    );
}

/// Functions whose result depends on the build, so there is no oracle value
/// to compare: they must be consistent with this engine's own state instead.
#[test]
fn build_identity_functions() {
    let db = setup("identity");
    // `ours` opens read-only, so the database file has to exist first.
    drop(Pager::open_or_create(&db).unwrap());
    assert_eq!(
        ours(
            &db,
            "SELECT typeof(sqlite_source_id()), length(sqlite_source_id()) > 0"
        ),
        "text|1"
    );
    // compileoption_get/used expose the same list as PRAGMA compile_options.
    let mut pager = Pager::open_or_create(&db).unwrap();
    let options = executor::execute(&mut pager, "PRAGMA compile_options").unwrap();
    // Release the database lock before reopening it through `ours`.
    drop(pager);
    assert_ne!(options.rows.len(), 0);
    for (index, row) in options.rows.iter().enumerate() {
        let option = row[0].to_cli_string();
        assert_eq!(
            ours(&db, &format!("SELECT sqlite_compileoption_get({index})")),
            option
        );
        assert_eq!(
            ours(
                &db,
                &format!("SELECT sqlite_compileoption_used({})", quote_sql(&option))
            ),
            "1"
        );
    }
    assert_eq!(
        ours(
            &db,
            &format!(
                "SELECT sqlite_compileoption_get({}) IS NULL",
                options.rows.len()
            )
        ),
        "1"
    );
    // Loading a shared library is not supported.
    let mut pager = Pager::open_or_create(&db).unwrap();
    assert!(executor::execute(&mut pager, "SELECT load_extension('x')").is_err());
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
