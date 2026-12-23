//! Differential tests for expression evaluation against the reference CLI.
//!
//! Successful scripts must render identical rows in both engines. Error
//! cases compare the engine message inside the CLI's wrapper text.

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

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    } else {
        Err(error_text(&String::from_utf8_lossy(&output.stderr)))
    }
}

/// The engine message inside the CLI's error wrapper.
fn error_text(stderr: &str) -> String {
    let Some(line) = stderr.lines().find(|line| !line.trim().is_empty()) else {
        return String::new();
    };
    let line = line.trim();
    for marker in ["argument: ", "near line 1: "] {
        if let Some(position) = line.find(marker) {
            return line[position + marker.len()..].trim().to_owned();
        }
    }
    line.to_owned()
}

fn setup(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-expr-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let oracle_db = dir.join("oracle.db");
    let ours_db = dir.join("ours.db");
    for db in [&oracle_db, &ours_db] {
        let _ = fs::remove_file(db);
        let _ = Command::new(SQLITE3)
            .arg(db)
            .arg("CREATE TABLE _seed(x); DROP TABLE _seed;")
            .output();
    }
    (oracle_db, ours_db)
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

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).map_err(|error| error.to_string())?;
    let results = executor::execute_all(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(results
        .iter()
        .map(render)
        .filter(|rendered| !rendered.is_empty())
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Runs each script in both engines and reports every mismatch at once.
fn check(name: &str, scripts: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut failures = Vec::new();
    for (index, script) in scripts.iter().enumerate() {
        let (oracle_db, ours_db) = setup(&format!("{name}-{index}"));
        let expected = oracle(&oracle_db, script);
        let actual = ours(&ours_db, script);
        let _ = fs::remove_dir_all(oracle_db.parent().unwrap());
        match (actual, expected) {
            (Ok(actual), Ok(expected)) if actual == expected => {}
            (Ok(actual), Ok(expected)) => failures.push(format!(
                "script: {script}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            )),
            (Err(actual), Err(expected)) if actual == expected => {}
            (Err(actual), Err(expected)) => failures.push(format!(
                "script: {script}\n  ours error:   {actual:?}\n  sqlite error: {expected:?}"
            )),
            (actual, expected) => failures.push(format!(
                "script: {script}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            )),
        }
    }
    assert!(
        failures.is_empty(),
        "expression mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// `->` and `->>` over text and JSONB documents.
#[test]
fn json_arrow_operators_match_reference() {
    check(
        "json-arrow",
        &[
            "SELECT quote('{\"a\":1}' -> 'a'), quote('{\"a\":1}' ->> 'a');",
            "SELECT quote('{\"a\":1}' -> '$.a'), quote('{\"a\":1}' ->> '$.a');",
            "SELECT quote('{\"a\":[1,2]}' -> '$.a[1]'), quote('[[7]]' -> '$[0][0]');",
            "SELECT quote('[1,2]' -> 1), quote('[1,2]' -> -1), quote('[1,2]' -> '1');",
            "SELECT quote('[1,2]' -> '$[#-1]'), quote('[1,2]' -> '$[#-5]');",
            "SELECT quote('{\"a\":1}' -> NULL), quote(NULL -> 'a');",
            "SELECT quote('{\"a\":1}' -> '$'), quote('{\"a\":1}' -> '$.\"a\"');",
            "SELECT quote('{\"a b\":1}' -> 'a b'), quote('{\"a\":1}' -> 'a.b');",
            "SELECT quote('[[5]]' -> '[0]'), quote('{\"a\":1}' -> '[$]');",
            "SELECT quote('{\"a\":\"x\"}' -> '$.a'), quote('{\"a\":\"x\"}' ->> '$.a');",
            "SELECT quote('{\"a\":true}' -> '$.a'), quote('{\"a\":null}' -> '$.a');",
            "SELECT quote('{\"a\":1.0}' -> '$.a'), quote('{\"a\":1.0}' ->> '$.a');",
            "SELECT quote('{\"a\":[1,{\"b\":2}]}' -> '$.a'), quote('{\"a\":[1,{\"b\":2}]}' ->> '$.a');",
            "SELECT typeof('{\"a\":1}' -> '$.a'), typeof('{\"a\":1}' ->> '$.a');",
            "SELECT hex(jsonb('{\"a\":\"x\"}') -> '$.a'), typeof(jsonb('{\"a\":\"x\"}') -> '$.a');",
            "SELECT quote(jsonb('{\"a\":1}') -> 'a'), quote(jsonb('{\"a\":\"x\"}') ->> '$.a');",
            "SELECT quote(x'00' -> 'a');",
            // Error cases.
            "SELECT quote('bad' -> 'a');",
            "SELECT quote('bad' -> NULL);",
            "SELECT quote('{\"a\":1}' -> '$bad');",
            "SELECT quote('{\"a\":1}' -> 'a\"b');",
            "SELECT quote('{\"a\":1}' -> '');",
            "SELECT quote('{\"a\":1}' -> x'00');",
            "SELECT quote('[1]' -> '$[x]');",
            "SELECT quote('[]' -> '$[#1]');",
            "SELECT quote('{\"a\":1}' -> '$.');",
        ],
    );
}

/// `json_extract` shares the same lazy path walk.
#[test]
fn json_extract_paths_match_reference() {
    check(
        "json-extract",
        &[
            "SELECT quote(json_extract('{\"a\":1}', '$[x]'));",
            "SELECT quote(json_extract('{\"a\":1}', NULL));",
            "SELECT quote(json_extract('{\"a\":1}', '$[x]', '$.a'));",
            "SELECT quote(json_extract('{\"a\":1}', '$.a', '$[x]'));",
            "SELECT quote(json_extract('{\"a\":[1,2]}', '$.a[1]'));",
            "SELECT quote(json_extract('[1,2,3]', '$[#-1]'));",
            "SELECT quote(json_extract('[1]', '$[x]'));",
            "SELECT quote(json_extract('{\"a\":1}', ''));",
            "SELECT quote(json_type('{\"a\":1}', '$[x]')), quote(json_type('{\"a\":1}', 'a'));",
            "SELECT quote(json_type('[1]', '$[x]'));",
            "SELECT quote(json_array_length('{\"a\":[1]}', '$[x]')), quote(json_array_length('[1,2]', '$[x]'));",
        ],
    );
}

/// MATCH without an FTS module is an unusable overload.
#[test]
fn match_without_module_matches_reference() {
    check(
        "match",
        &[
            "SELECT 'a' MATCH 'a';",
            "SELECT 'a' match NULL;",
            "SELECT 1 WHERE 'a' MATCH 'a';",
            "CREATE TABLE t(a); INSERT INTO t VALUES('x'); SELECT * FROM t WHERE a MATCH 'x';",
        ],
    );
}

/// Aggregate `FILTER` and `ORDER BY`.
#[test]
fn aggregate_filter_and_order_by_match_reference() {
    let rows = "WITH t(a,b) AS (VALUES (3,'c'),(1,'a'),(2,'b'),(NULL,'z'),(2,'d')) ";
    check(
        "aggregate-filter",
        &[
            &format!("{rows} SELECT count(*) FILTER (WHERE a>1) FROM t;"),
            &format!(
                "{rows} SELECT count(*) FILTER (WHERE 0), count(*) FILTER (WHERE NULL) FROM t;"
            ),
            &format!(
                "{rows} SELECT sum(a) FILTER (WHERE b<'d'), sum(DISTINCT a) FILTER (WHERE a IS NOT NULL) FROM t;"
            ),
            &format!("{rows} SELECT group_concat(a,'-') FILTER (WHERE a IS NOT NULL) FROM t;"),
            &format!("{rows} SELECT group_concat(a ORDER BY a DESC) FROM t;"),
            &format!("{rows} SELECT group_concat(b ORDER BY a, b) FROM t;"),
            &format!("{rows} SELECT group_concat(DISTINCT a ORDER BY a) FROM t;"),
            &format!("{rows} SELECT json_group_array(a ORDER BY a) FROM t;"),
            &format!("{rows} SELECT json_group_object(b, a ORDER BY b) FROM t;"),
            &format!(
                "{rows} SELECT max(a) FILTER (WHERE b='a'), min(a) FILTER (WHERE b='c') FROM t;"
            ),
            &format!(
                "{rows} SELECT a, count(*) FILTER (WHERE b<'c') FROM t GROUP BY a ORDER BY a;"
            ),
            &format!("{rows} SELECT count(*) FROM t HAVING count(*) FILTER (WHERE a=2)>0;"),
            &format!("{rows} SELECT count(*) FROM t HAVING count(*) FILTER (WHERE a=9)>0;"),
            &format!(
                "{rows} SELECT group_concat(b ORDER BY a DESC) FILTER (WHERE a IS NOT NULL) FROM t;"
            ),
            &format!("{rows} SELECT sum(a ORDER BY b), avg(a ORDER BY a) FROM t;"),
            &format!("{rows} SELECT min(a ORDER BY b), max(a ORDER BY b) FROM t;"),
            &format!("{rows} SELECT count(DISTINCT a ORDER BY a) FROM t;"),
            &format!("{rows} SELECT json_group_array(a ORDER BY b DESC) FROM t;"),
            "WITH t(b) AS (VALUES ('B'),('a'),('C')) SELECT group_concat(b ORDER BY b), group_concat(b ORDER BY b COLLATE NOCASE) FROM t;",
            "WITH t(a) AS (VALUES (2),(NULL),(1)) SELECT group_concat(a ORDER BY a DESC NULLS FIRST), group_concat(a ORDER BY a NULLS LAST) FROM t;",
            &format!("{rows} SELECT a, group_concat(b ORDER BY b) FROM t GROUP BY a ORDER BY a;"),
            &format!(
                "{rows} SELECT median(a) FILTER (WHERE a>1), percentile(a,50) FILTER (WHERE a IS NOT NULL) FROM t;"
            ),
            &format!(
                "{rows} SELECT sum(a) FILTER (WHERE b IN (SELECT b FROM t WHERE a>1)) FROM t;"
            ),
            &format!("{rows} SELECT count(*) FILTER (WHERE sum(a)>0) FROM t;"),
            "SELECT count(*) FILTER (WHERE 1) FROM (SELECT 1);",
            "SELECT abs(1) FILTER (WHERE 1);",
            "SELECT count(*) FILTER (WHERE 1) OVER ();",
        ],
    );
}

/// `IN table`, `IN table_function(args)` and row-valued `IN`.
#[test]
fn in_table_and_row_values_match_reference() {
    let setup = "CREATE TABLE t(a,b); INSERT INTO t VALUES (1,2),(3,NULL),(4,5); ";
    check(
        "in-table",
        &[
            &format!("{setup} SELECT 1 IN t, 4 IN t, 9 IN t;"),
            &format!("{setup} SELECT (1,2) IN t, (3,NULL) IN t, (3,4) IN t, (9,9) IN t;"),
            &format!("{setup} SELECT (1,2) NOT IN t, (3,4) NOT IN t, (9,9) NOT IN t;"),
            &format!("{setup} SELECT 1 NOT IN t, 9 NOT IN t;"),
            "SELECT 2 IN generate_series(1,3), 5 NOT IN generate_series(1,3);",
            "SELECT 2 IN generate_series(1,5,2), 3 NOT IN generate_series(1,5,2);",
            &format!("{setup} SELECT 1 IN main.t, (4,5) IN main.t;"),
            "CREATE TABLE u(x); SELECT 1 IN u, (1,2) IN u, 1 NOT IN u;",
            "CREATE TABLE c(x TEXT COLLATE NOCASE); INSERT INTO c VALUES('A'); SELECT 'a' IN c, 'b' IN c;",
            "CREATE TABLE i(x INTEGER); INSERT INTO i VALUES('1'); SELECT '1' IN i, 1 IN i;",
            "SELECT (1,2) IN (VALUES (1,2),(3,4)), (1,5) IN (VALUES (1,2),(3,4));",
            "SELECT (1,2) IN (SELECT * FROM (VALUES (1,2),(3,4)));",
            "SELECT (2,4) IN (SELECT 1,2 UNION ALL SELECT 2,4);",
            "SELECT (1,2) IN ((1,2),(3,4)), (1,5) IN ((1,2),(3,4));",
            "SELECT (1,NULL) IN ((1,2)), (1,2) IN ((1,NULL)), (1,2) NOT IN ((1,NULL));",
            "SELECT 1 IN (), 1 NOT IN ();",
            "SELECT NULL IN (1,2), NULL NOT IN (1,2), NULL IN (1,NULL);",
            "SELECT (1,2) IN (SELECT 1);",
        ],
    );
}

/// GLOB character classes, ranges, negation and non-text operands.
#[test]
fn glob_details_match_reference() {
    check(
        "glob",
        &[
            "SELECT 'a' GLOB '[a-c]', 'd' GLOB '[a-c]', 'b' GLOB '[^a]', 'a' GLOB '[^a]';",
            "SELECT ']' GLOB '[]]', 'a' GLOB '[]a]', '^' GLOB '[^^]';",
            "SELECT '-' GLOB '[a-]', 'a' GLOB '[a-]', '-' GLOB '[-a]', 'b' GLOB '[-a]';",
            "SELECT 'b' GLOB '[a-b-c]', 'c' GLOB '[a-b-c]', 'd' GLOB '[a-b-c]';",
            "SELECT '[' GLOB '[', 'a' GLOB '[a', '[' GLOB '[[]';",
            "SELECT '*' GLOB '[*]', '?' GLOB '[?]', 'x' GLOB '[*]';",
            "SELECT 'abc' GLOB 'a*c', 'abc' GLOB 'a?c', 'ac' GLOB 'a?c';",
            "SELECT 'b*' GLOB '*b[', 'xb*' GLOB '*b[', '*b*' GLOB '*b[';",
            "SELECT 'abc' GLOB '*[b]c', 'abc' GLOB '*[a]bc', 'abc' GLOB '*[c]';",
            "SELECT 'a\\\\b' GLOB 'a\\\\b', 'ab' GLOB 'a\\\\b';",
            "SELECT 123 GLOB '1*', 123 GLOB '2*', 1.5 GLOB '1*';",
            "SELECT x'61' GLOB 'a', x'61' GLOB 'b';",
            "SELECT NULL GLOB 'a', 'a' GLOB NULL;",
        ],
    );
}

/// LIKE with non-text operands, ESCAPE and case folding.
#[test]
fn like_details_match_reference() {
    check(
        "like",
        &[
            "SELECT 123 LIKE '1%', 123 LIKE '2%', 1.5 LIKE '1.%', 1.5 LIKE '1%';",
            "SELECT x'61' LIKE 'a', x'61' LIKE 'A%', x'61' LIKE '_';",
            "SELECT NULL LIKE 'a', 'a' LIKE NULL;",
            "SELECT 'a%' LIKE 'a\\%' ESCAPE '\\', 'ab' LIKE 'a\\%' ESCAPE '\\';",
            "SELECT 'a' LIKE 'a' ESCAPE NULL;",
            "SELECT 'a' LIKE 'a' ESCAPE 'ab';",
            "SELECT 'A' LIKE 'a', 'abc' LIKE 'A_C', 'ä' LIKE 'Ä';",
            "SELECT 'abc' LIKE 'a%c', 'abc' LIKE 'a_c', 'ac' LIKE 'a_c';",
        ],
    );
}

/// REGEXP has no engine in this build; the oracle CLI ships one as an
/// extension, so this asserts SQLite's missing-function message directly.
#[test]
fn regexp_without_engine_reports_missing_function() {
    let (_, ours_db) = setup("regexp");
    let mut pager = Pager::open_or_create(&ours_db).unwrap();
    let error = executor::execute(&mut pager, "SELECT 'a' REGEXP 'a'").unwrap_err();
    assert_eq!(error.to_string(), "no such function: REGEXP");
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

/// Integer-literal edges, unary operator precedence and bitwise NOT.
#[test]
fn integer_literals_and_unary_precedence_match_reference() {
    check(
        "literals",
        &[
            "SELECT quote(-9223372036854775807 - 1), typeof(-9223372036854775807 - 1);",
            "SELECT quote(9223372036854775807 + 1);",
            "SELECT abs(-9223372036854775807 - 1);",
            "SELECT -2 * 3, - 2 + 3, 2 + -3, - - 2;",
            "SELECT ~1 + 2, ~2 * 3, ~0, ~-1;",
            "SELECT -2 || 3, typeof(-2 || 3);",
            "SELECT 1 << 2 + 1, 1 + 2 << 1;",
            "SELECT -2 / 3, -2 % 3, 2 / -3, 2 % -3;",
        ],
    );
}

/// `IS [NOT] DISTINCT FROM` edge cases: NULLs, affinity and collation.
#[test]
fn is_distinct_from_matches_reference() {
    let table = "CREATE TABLE t(a INTEGER, b TEXT COLLATE NOCASE); \
                 INSERT INTO t VALUES ('1','A'), (1,'a'), (NULL,NULL), (2,'b'); ";
    check(
        "distinct-from",
        &[
            "SELECT 1 IS DISTINCT FROM 2, 1 IS NOT DISTINCT FROM 1;",
            "SELECT NULL IS DISTINCT FROM NULL, NULL IS DISTINCT FROM 1, 1 IS DISTINCT FROM NULL;",
            "SELECT '1' IS DISTINCT FROM 1, '1' IS NOT DISTINCT FROM 1;",
            "SELECT 'A' IS DISTINCT FROM 'a' COLLATE NOCASE, 'A' IS DISTINCT FROM 'a';",
            &format!("{table} SELECT a IS DISTINCT FROM b, a IS NOT DISTINCT FROM b FROM t;"),
            &format!("{table} SELECT a IS DISTINCT FROM 1 FROM t;"),
            "SELECT (1 IS DISTINCT FROM 2) = 1, 1 IS DISTINCT FROM 2 = 0;",
            "SELECT 1 IS DISTINCT FROM 2 AND 0, 1 IS NOT DISTINCT FROM 1 OR 0;",
        ],
    );
}

/// SQLite's `SQLITE_MAX_EXPR_DEPTH`: a tree of 1000 nodes is allowed and one
/// more is an error.
#[test]
fn expression_depth_limit_matches_reference() {
    // The engine's recursive analysis passes need more stack than the test
    // harness gives a thread to reach SQLite's 1000-node limit.
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            let chain = |terms: usize| format!("SELECT {}", vec!["1"; terms].join("+"));
            let nots = |count: usize| format!("SELECT {}1", "NOT ".repeat(count));
            check(
                "depth",
                &[&chain(1000), &chain(1001), &nots(999), &nots(1000)],
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
