//! Differential SQL tests against the reference SQLite CLI in `no rust/`.
//!
//! Each query runs in our engine and in the official `sqlite3`, and the
//! rendered list-mode output must match exactly.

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

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-sql-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn setup_select() -> PathBuf {
    let db = setup("select");
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT, c REAL, d TEXT);\
         INSERT INTO t VALUES\
             (1, 'hello', 1.5, NULL),\
             (2, 'world', -2.25, 'x'),\
             (3, NULL, NULL, 'tail'),\
             (4, 'Hello', 3.75, '');\
         CREATE TABLE u(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO u(v) VALUES ('a'), ('b'), ('c');\
         CREATE TABLE words(x TEXT COLLATE NOCASE);\
         INSERT INTO words VALUES ('a'), ('A'), ('b'), ('B'), ('ä'), ('Ä'), ('a '), ('ab');\
         CREATE TABLE aff(i INTEGER, r REAL, n NUMERIC, tx TEXT, b BLOB);\
         INSERT INTO aff VALUES ('2.0', '2.0', '2.0', '2.0', '2.0'),\
                               (2.0, 2.0, 2.0, 2.0, 2.0),\
                               ('abc', 'abc', 'abc', 'abc', 'abc'),\
                               (1, 1, 1, 1, 1);\
         CREATE TABLE cmp(x INTEGER, y TEXT);\
         INSERT INTO cmp VALUES ('1', 1);\
         CREATE TABLE c(n);\
         INSERT INTO c VALUES (3);\
         CREATE TABLE d(x);\
         INSERT INTO d VALUES (1), (1.0), ('1'), (NULL), (2), (2.0), (2), (NULL), ('a'), ('A'), (0), (0.0);\
         CREATE VIEW v_t AS SELECT a, b FROM t;\
         CREATE VIEW v_u AS SELECT id, v FROM u WHERE id > 1;",
    );
    db
}

const QUERIES: &[&str] = &[
    "SELECT * FROM t ORDER BY rowid",
    "SELECT a, b FROM t ORDER BY a",
    "SELECT a FROM t WHERE a > 1 ORDER BY a",
    "SELECT b FROM t WHERE b = 'hello'",
    "SELECT a + 1 FROM t ORDER BY a",
    "SELECT a * 2 - 1 FROM t ORDER BY a",
    "SELECT b || '!' FROM t ORDER BY a",
    "SELECT * FROM t WHERE c IS NULL ORDER BY rowid",
    "SELECT * FROM t WHERE c IS NOT NULL ORDER BY rowid",
    "SELECT a FROM t WHERE a BETWEEN 2 AND 3 ORDER BY a",
    "SELECT a FROM t WHERE a IN (1, 3) ORDER BY a",
    "SELECT b FROM t WHERE b LIKE 'h%' ORDER BY b",
    "SELECT b FROM t WHERE b NOT LIKE 'h%' ORDER BY rowid",
    "SELECT * FROM t ORDER BY b",
    "SELECT * FROM t ORDER BY c DESC, a",
    "SELECT * FROM t ORDER BY b LIMIT 2 OFFSET 1",
    "SELECT a FROM t LIMIT 2",
    "SELECT 1 + 2 * 3",
    "SELECT NULL = NULL, 1 = NULL, 1 IS NULL, NULL IS NULL, 1 IS 1.0",
    "SELECT 'a' < 'b', 2 < 'x', 1 = 1.0",
    "SELECT 7 / 2, 7 % 2, 7 / 2.0",
    "SELECT NOT 0, NOT NULL, 1 AND 0, 1 OR NULL, 0 AND NULL",
    "SELECT -2, +3, -'5'",
    "SELECT 1 + NULL",
    "SELECT * FROM u ORDER BY id",
    "SELECT v FROM u WHERE id = 2",
    "SELECT rowid FROM u ORDER BY rowid",
    "SELECT a AS x FROM t ORDER BY x DESC",
    "SELECT a, b FROM t ORDER BY 2, 1",
    "SELECT a, a * 2 FROM t ORDER BY a DESC LIMIT 2",
    "SELECT * FROM t WHERE b IS NOT NULL AND a > 1 ORDER BY a",
    "SELECT a FROM t WHERE NOT (a = 1) ORDER BY a",
    "SELECT 1 WHERE 1 = 1",
    "SELECT 0 WHERE 0",
    "SELECT NULL WHERE NULL",
    "SELECT count(*) FROM t",
    "SELECT count(b) FROM t",
    "SELECT count(*) FROM t WHERE a > 2",
    "SELECT sum(a), avg(a), min(a), max(a), total(a) FROM t",
    "SELECT count(*), sum(a) FROM t WHERE 0",
    "SELECT total(a) FROM t WHERE 0",
    "SELECT b, count(*) FROM t GROUP BY b ORDER BY b",
    "SELECT b, count(*) FROM t GROUP BY b HAVING count(*) > 0 ORDER BY b",
    "SELECT a % 2, count(*) FROM t GROUP BY a % 2 ORDER BY 1",
    "SELECT DISTINCT b FROM t ORDER BY b",
    "SELECT DISTINCT a % 2 FROM t ORDER BY 1",
    "SELECT abs(-5), length('hello'), upper('abc'), lower('ABC')",
    "SELECT substr('abcdef', 2, 3), substr('abcdef', -2), substr('abcdef', 0, 2)",
    "SELECT round(2.567, 2), round(2.5)",
    "SELECT coalesce(NULL, 1, 2), ifnull(NULL, 'x'), nullif(1, 1), nullif(1, 2)",
    "SELECT typeof(1), typeof(1.5), typeof('x'), typeof(NULL), typeof(x'00')",
    "SELECT trim('  x  '), ltrim('  x'), rtrim('x  '), replace('abcabc', 'bc', 'X')",
    "SELECT instr('hello', 'll'), min(3, 1, 2), max(3, 1, 2)",
    "SELECT count(*) FROM u",
    "SELECT sum(id), avg(id) FROM u",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a",
    "SELECT count(*) FROM t HAVING count(*) > 0",
    "SELECT b FROM t GROUP BY b HAVING b IS NOT NULL ORDER BY b",
    "SELECT avg(a) FROM t WHERE a IS NULL",
    "SELECT * FROM t, u ORDER BY t.rowid, u.id",
    "SELECT t.a, u.v FROM t JOIN u ON t.a = u.id ORDER BY t.a",
    "SELECT t.b, u.v FROM t LEFT JOIN u ON t.a = u.id ORDER BY t.a",
    "SELECT t.a, u.id FROM t LEFT JOIN u ON t.a = u.id AND u.id > 100 ORDER BY t.a",
    "SELECT count(*) FROM t, u",
    "SELECT u.v, count(*) FROM t JOIN u ON t.a = u.id GROUP BY u.v ORDER BY u.v",
    "SELECT x.a FROM t AS x WHERE x.a = 2",
    "SELECT * FROM t JOIN u ON t.a = u.id",
    "SELECT t.a, u.id FROM t, u WHERE t.a = u.id ORDER BY t.a",
    "SELECT u.v FROM u JOIN t ON u.id = t.a ORDER BY u.v",
    "SELECT a FROM t UNION SELECT id FROM u ORDER BY 1",
    "SELECT a FROM t UNION ALL SELECT id FROM u ORDER BY 1",
    "SELECT a FROM t INTERSECT SELECT id FROM u ORDER BY 1",
    "SELECT a FROM t EXCEPT SELECT id FROM u ORDER BY 1",
    "SELECT b FROM t UNION SELECT v FROM u ORDER BY 1",
    "SELECT a FROM t UNION SELECT id FROM u ORDER BY 1 DESC LIMIT 3",
    "SELECT a FROM t WHERE a IN (SELECT id FROM u) ORDER BY a",
    "SELECT a FROM t WHERE a NOT IN (SELECT id FROM u) ORDER BY a",
    "SELECT a FROM t WHERE a IN (SELECT id FROM u WHERE id > 1) ORDER BY a",
    "SELECT a FROM t WHERE a NOT IN (SELECT id FROM u WHERE id > 1) ORDER BY a",
    "SELECT a, (SELECT max(id) FROM u) AS m FROM t ORDER BY a",
    "SELECT (SELECT count(*) FROM u) AS c",
    "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u) ORDER BY a",
    "SELECT a FROM t WHERE (SELECT count(*) FROM u) > 2 ORDER BY a",
    "SELECT (SELECT v FROM u WHERE id = 1) AS x",
    "SELECT 'abc' = 'ABC'",
    "SELECT 'abc' = 'ABC' COLLATE NOCASE",
    "SELECT 'abc' = 'ABC ' COLLATE NOCASE",
    "SELECT 'a' = 'A' COLLATE NOCASE COLLATE BINARY",
    "SELECT 'a' = 'A' COLLATE BINARY COLLATE NOCASE",
    "SELECT 'Ä' = 'ä' COLLATE NOCASE",
    "SELECT 'abc' = 'abc ' COLLATE RTRIM",
    "SELECT '' = '   ' COLLATE RTRIM",
    "SELECT 'a' = 'a\t' COLLATE RTRIM",
    "SELECT 'abc' < 'abd'",
    "SELECT 'Z' < 'a'",
    "SELECT 'a' < 'ä'",
    "SELECT 'a' < 'B' COLLATE NOCASE",
    "SELECT 'a' < 'B' COLLATE RTRIM",
    "SELECT 1 = '1' COLLATE NOCASE",
    "SELECT 2 < '1' COLLATE NOCASE",
    "SELECT 'a' = x'61' COLLATE NOCASE",
    "SELECT x'41' = x'61' COLLATE NOCASE",
    "SELECT NULL = NULL COLLATE NOCASE",
    "SELECT NULL IS NULL COLLATE NOCASE",
    "SELECT 'B' BETWEEN 'a' AND 'c'",
    "SELECT 'B' COLLATE NOCASE BETWEEN 'a' AND 'c'",
    "SELECT 'A' IN ('a', 'b')",
    "SELECT 'A' COLLATE NOCASE IN ('a', 'b')",
    "SELECT 'A' IN ('a' COLLATE NOCASE)",
    "SELECT x FROM words ORDER BY x, x COLLATE BINARY",
    "SELECT x FROM words ORDER BY x COLLATE BINARY, x",
    "SELECT x FROM words ORDER BY x COLLATE RTRIM, x",
    "SELECT count(*) FROM words WHERE x = 'A'",
    "SELECT count(*) FROM words WHERE x = 'A' COLLATE BINARY",
    "SELECT count(*) FROM words WHERE x = 'a ' COLLATE RTRIM",
    "SELECT * FROM aff ORDER BY rowid",
    "SELECT typeof(i), i, typeof(r), r, typeof(n), n, typeof(tx), tx, typeof(b), b FROM aff ORDER BY rowid",
    "SELECT count(*) FROM cmp WHERE x = '1'",
    "SELECT count(*) FROM cmp WHERE x = 1",
    "SELECT count(*) FROM cmp WHERE y = 1",
    "SELECT count(*) FROM cmp WHERE y = '1'",
    "SELECT CAST('12abc' AS INTEGER), CAST(12.9 AS INTEGER), CAST('12.5' AS REAL), CAST(12 AS TEXT), CAST('abc' AS NUMERIC), CAST(x'6162' AS TEXT), typeof(CAST(1 AS BLOB))",
    "SELECT typeof(CAST(2.0 AS NUMERIC)), CAST(2.0 AS NUMERIC), typeof(CAST(2 AS REAL)), CAST(2 AS REAL)",
    "SELECT CASE WHEN 1 THEN 'a' ELSE 'b' END",
    "SELECT CASE WHEN 0 THEN 'a' END",
    "SELECT CASE 2 WHEN 1 THEN 'one' WHEN 2 THEN 'two' ELSE 'many' END",
    "SELECT CASE NULL WHEN NULL THEN 'null' ELSE 'other' END",
    "SELECT a, CASE WHEN a % 2 = 0 THEN 'even' ELSE 'odd' END FROM t ORDER BY a",
    "SELECT CASE WHEN a > 2 THEN b ELSE d END FROM t ORDER BY a",
    "SELECT sum(CASE WHEN a > 2 THEN a ELSE 0 END) FROM t",
    "SELECT CASE WHEN b IS NULL THEN 'none' ELSE b END FROM t ORDER BY a",
    "SELECT quote(1), quote(1.5), quote('it''s'), quote(NULL), quote(x'00ff')",
    "SELECT hex('abc'), hex(x'00ff')",
    "SELECT iif(1, 'yes', 'no'), iif(0, 'yes', 'no'), iif(NULL, 'yes', 'no')",
    "SELECT concat('a', 'b', 'c'), concat(1, 2, 3)",
    "SELECT group_concat(a, '-') FROM t",
    "SELECT b, group_concat(a, ':') FROM t GROUP BY b ORDER BY b",
    "SELECT type, name FROM sqlite_schema WHERE type = 'table' ORDER BY name",
    "SELECT count(*) FROM sqlite_master WHERE type = 'index'",
    "SELECT name FROM sqlite_schema WHERE name LIKE 't%' ORDER BY name",
    "SELECT lower('Ä'), upper('ä'), lower('ABC'), upper('abc')",
    "SELECT length(trim('\tx\t')), trim('  x  ')",
    "SELECT trim('x', NULL), replace(NULL, 'a', 'b'), lower(NULL)",
    "SELECT * FROM (SELECT a, b FROM t WHERE a > 1) AS s ORDER BY a",
    "SELECT * FROM (SELECT a, b FROM t) JOIN u ON a = id ORDER BY a",
    "SELECT s.a, u.v FROM (SELECT a, b FROM t WHERE a > 1) AS s JOIN u ON s.a = u.id ORDER BY s.a",
    "SELECT * FROM (SELECT a FROM t ORDER BY a DESC LIMIT 2) ORDER BY a",
    "SELECT * FROM t LEFT JOIN (SELECT id, v FROM u WHERE id > 1) AS d ON t.a = d.id ORDER BY t.a",
    "SELECT * FROM (SELECT * FROM (SELECT a FROM t) AS i) AS o ORDER BY a",
    "SELECT s.a FROM (SELECT t.a FROM t) AS s ORDER BY 1",
    "SELECT a FROM (SELECT t.a FROM t) ORDER BY 1",
    "SELECT * FROM (SELECT b, count(*) AS n FROM t GROUP BY b HAVING n >= 1) ORDER BY b",
    "SELECT * FROM (SELECT a, c FROM t WHERE c IS NOT NULL) AS s WHERE s.c > 0 ORDER BY s.a",
    "SELECT * FROM (SELECT a FROM t) AS s, u WHERE s.a = u.id ORDER BY 1",
    "SELECT count(*) FROM (SELECT * FROM t)",
    "SELECT * FROM (SELECT a AS x FROM t) WHERE x BETWEEN 2 AND 3 ORDER BY x",
    "SELECT count(DISTINCT x) FROM d",
    "SELECT sum(DISTINCT x) FROM d",
    "SELECT total(DISTINCT x) FROM d",
    "SELECT group_concat(DISTINCT x) FROM d",
    "SELECT min(DISTINCT x), max(DISTINCT x) FROM d",
    "SELECT count(DISTINCT x % 2) FROM d",
    "SELECT count(DISTINCT x) FROM d WHERE 0",
    "SELECT sum(DISTINCT x) FROM d WHERE 0",
    "SELECT avg(DISTINCT x) FROM d",
    "SELECT 'abc' LIKE 'a%' ESCAPE '!'",
    "SELECT 'a%c' LIKE 'a!%c' ESCAPE '!'",
    "SELECT 'a!c' LIKE 'a!!c' ESCAPE '!'",
    "SELECT 'a_c' LIKE 'a!_c' ESCAPE '!'",
    "SELECT 'abc' LIKE 'a_c' ESCAPE '!'",
    "SELECT 'a1c' LIKE 'a!1c' ESCAPE '!'",
    "SELECT 'abc' LIKE 'a!' ESCAPE '!'",
    "SELECT '' LIKE '!' ESCAPE '!'",
    "SELECT 'a%b' LIKE 'a%!%' ESCAPE '!'",
    "SELECT 'ab' LIKE 'a%!' ESCAPE '!'",
    "SELECT 'a' LIKE 'a' ESCAPE NULL",
    "SELECT 'a1' LIKE 'a_' ESCAPE 1",
    "SELECT '%' LIKE '%%' ESCAPE '%'",
    "SELECT '_' LIKE '__' ESCAPE '_'",
    "SELECT 'A' LIKE 'a' ESCAPE '!'",
    "SELECT 'a' NOT LIKE 'b' ESCAPE '!'",
    "SELECT 'ä!' LIKE 'ä!!' ESCAPE '!'",
    "SELECT 'a§b' LIKE 'a!§b' ESCAPE '!'",
    "SELECT x'61' LIKE 'a' ESCAPE '!'",
    "SELECT 'a.b' LIKE 'a.b' ESCAPE '.'",
    "SELECT 'a' LIKE 'a' ESCAPE '!' = '!'",
    "SELECT 'a' LIKE 'a' ESCAPE '!' AND 0",
    "SELECT round(2.567, 2), round(2.5)",
    "SELECT 1e15 + 0.0, 1e-5 + 0.0, 1.5/2.0",
    "SELECT CAST(1e15 AS TEXT), 1234567890123445.0 + 0.0",
    "SELECT 9007199254740993 = 9007199254740992.0",
    "SELECT abs('12'), typeof(abs('12')), abs('abc'), typeof(abs('abc'))",
    "SELECT 7.5 % 2, typeof(7.5 % 2)",
    "SELECT 'abc' + 1, typeof('abc' + 1)",
    "SELECT substr('abcdef', 3, -1), substr('abcdef', 2, -10)",
    "SELECT max(NULL, 1), min(1, NULL)",
    "SELECT 1 LIMIT 5.0",
    "PRAGMA user_version",
    "PRAGMA application_id",
    "PRAGMA page_size",
    "PRAGMA page_count",
    "PRAGMA freelist_count",
    "PRAGMA encoding",
    "PRAGMA journal_mode",
    "PRAGMA synchronous",
    "PRAGMA foreign_keys",
    "PRAGMA cache_size",
    "PRAGMA table_info(t)",
    "PRAGMA table_xinfo(t)",
    "PRAGMA table_info(u)",
    "PRAGMA table_info(words)",
    "PRAGMA table_info(nope)",
    "PRAGMA index_list(t)",
    "PRAGMA integrity_check",
    "PRAGMA quick_check",
    "SELECT * FROM v_t ORDER BY a",
    "SELECT v_t.a FROM v_t WHERE v_t.b IS NOT NULL ORDER BY 1",
    "SELECT * FROM v_t JOIN u ON v_t.a = u.id ORDER BY 1",
    "SELECT count(*) FROM v_u",
    "SELECT * FROM (SELECT * FROM v_t WHERE a < 3) AS q ORDER BY 1",
    "SELECT * FROM v_t WHERE a IN (SELECT id FROM u) ORDER BY 1",
    "WITH c AS (SELECT a FROM t) SELECT * FROM c ORDER BY 1",
    "WITH c(p, q) AS (SELECT a, b FROM t) SELECT p, q FROM c ORDER BY 1",
    "WITH c AS (SELECT 1 AS n), d AS (SELECT n + 1 AS m FROM c) SELECT * FROM d",
    "WITH d AS (SELECT n + 1 AS m FROM c), c AS (SELECT 1 AS n) SELECT * FROM d",
    "WITH c AS (SELECT 5) SELECT (SELECT * FROM c)",
    "WITH c AS (SELECT a FROM t LIMIT 2) SELECT * FROM c ORDER BY 1",
    "WITH c AS (SELECT a FROM t) SELECT * FROM c AS q WHERE q.a > 1 ORDER BY 1",
    "WITH outer1 AS (SELECT 42) SELECT * FROM (WITH inner1 AS (SELECT * FROM outer1) SELECT * FROM inner1)",
    "WITH c AS (SELECT 1) SELECT * FROM (WITH c AS (SELECT 2) SELECT * FROM c)",
    "WITH c AS (SELECT a FROM t) SELECT * FROM c UNION ALL SELECT * FROM c ORDER BY 1",
    "WITH c AS (SELECT a FROM t) SELECT count(*) FROM c",
    "WITH c AS (SELECT a FROM t) SELECT * FROM c JOIN c AS c2 ON c.a = c2.a ORDER BY 1",
    "WITH x AS (SELECT * FROM x) SELECT 1",
    "SELECT * FROM (WITH c AS (SELECT 1) SELECT * FROM c) AS q",
    "SELECT (WITH c AS (SELECT 2) SELECT * FROM c)",
    "WITH c AS (SELECT 1 AS n) SELECT a FROM t ORDER BY a LIMIT (SELECT n FROM c)",
    "WITH c AS (SELECT 1 AS n) SELECT a FROM t ORDER BY a LIMIT 2 OFFSET (SELECT n FROM c)",
];

#[test]
fn queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_select();
    let mut failures = Vec::new();

    for query in QUERIES {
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
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn derived_table_rowid_is_rejected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("rowid_error");
    sqlite3(&db, "CREATE TABLE t(a); INSERT INTO t VALUES (1);");

    let mut pager = Pager::open(&db).unwrap();
    assert!(
        executor::execute(&mut pager, "SELECT rowid FROM (SELECT a FROM t)").is_err(),
        "rowid on a derived table should not resolve"
    );
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn indexed_queries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("indexed");
    let values: Vec<String> = (0..300)
        .map(|i| format!("({i}, 'name {i}', {i}.5)"))
        .collect();
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE t(a INTEGER, b TEXT, c REAL);\
             CREATE INDEX i_a ON t(a);\
             CREATE INDEX i_b ON t(b);\
             INSERT INTO t VALUES {};",
            values.join(", ")
        ),
    );

    let queries = [
        "SELECT * FROM t WHERE a = 5 ORDER BY rowid",
        "SELECT b FROM t WHERE b = 'name 7'",
        "SELECT a + 1 FROM t WHERE a = 42",
        "SELECT * FROM t WHERE a = 9999",
        "SELECT * FROM t WHERE a = 5 AND b LIKE 'name%' ORDER BY rowid",
        "SELECT * FROM t WHERE b = 'name 10' ORDER BY a",
        "SELECT * FROM t WHERE a IN (1, 2) ORDER BY a",
        "SELECT * FROM t WHERE a > 295 ORDER BY a",
        "PRAGMA index_list(t)",
        "PRAGMA index_info(i_a)",
        "PRAGMA index_xinfo(i_b)",
    ];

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
        "indexed differential mismatches:\n{}",
        failures.join("\n\n")
    );
}
