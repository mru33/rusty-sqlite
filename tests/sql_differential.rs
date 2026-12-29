//! Differential SQL tests against the reference SQLite CLI in `no rust/`.
//!
//! Each query runs in our engine and in the official `sqlite3`, and the
//! rendered list-mode output must match exactly.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use rusty_sqlite::{
    exec::{executor, params::Params},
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

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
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
    // Tests in one binary run as threads, so the directory needs a per-call
    // serial number: two tests sharing one path would delete each other's
    // database while the other engine is reading it.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-sql-{}-{name}-{serial}",
        std::process::id()
    ));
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
         CREATE VIEW v_u AS SELECT id, v FROM u WHERE id > 1;\
         CREATE TABLE wr(a TEXT PRIMARY KEY, b TEXT UNIQUE) WITHOUT ROWID;\
         INSERT INTO wr VALUES ('k', 'u');\
         CREATE TABLE p(a TEXT DEFAULT CURRENT_TIMESTAMP);\
         CREATE TABLE nums(n INTEGER);\
         INSERT INTO nums VALUES (-3), (-2), (-1), (0), (1), (2), (3);\
         CREATE TABLE coll(s TEXT COLLATE NOCASE, r TEXT COLLATE RTRIM, b TEXT COLLATE BINARY);\
         INSERT INTO coll VALUES ('a', 'a', 'a'), ('A', 'A', 'A'), ('a ', 'a ', 'a '), ('b', 'b', 'b');\
         CREATE TABLE emp(id INTEGER, name TEXT, dept INTEGER);\
         INSERT INTO emp VALUES (1, 'ann', 10), (2, 'bob', 20), (3, 'cy', 10), (4, 'dee', NULL);\
         CREATE TABLE dept(id INTEGER, dname TEXT);\
         INSERT INTO dept VALUES (10, 'eng'), (20, 'ops'), (30, 'hr');\
         CREATE TABLE ix(a INTEGER, b TEXT);\
         INSERT INTO ix VALUES (1, 'x'), (2, 'y'), (3, 'z');\
         CREATE INDEX ix_a ON ix(a);\
         CREATE UNIQUE INDEX ix_b ON ix(b);\
         CREATE TABLE edge(i, r REAL, tx TEXT, bl BLOB);\
         INSERT INTO edge VALUES\
             (9223372036854775807, 1e308, '', x''),\
             (-9223372036854775808, -1e308, 'abc', x'00ff'),\
             (0, -0.0, '0', x'00'),\
             (1, 0.1, '1e3', x'61');\
         CREATE TABLE wr2(a TEXT PRIMARY KEY, b INTEGER, c REAL) WITHOUT ROWID;\
         INSERT INTO wr2 VALUES ('b', 2, 2.5), ('a', 1, 1.5), ('c', 3, NULL);\
         CREATE TABLE aff2(a INTEGER, b TEXT, c NUMERIC, d REAL);\
         INSERT INTO aff2 VALUES\
             ('10', '10', '10', '10'),\
             (10, 10, 10, 10),\
             (10.0, 10.0, 10.0, 10.0),\
             ('10.0', '10.0', '10.0', '10.0'),\
             ('abc', 'abc', 'abc', 'abc'),\
             (NULL, NULL, NULL, NULL);\
         CREATE TABLE tnull(x);\
         INSERT INTO tnull VALUES (NULL), (1), (2), (NULL), (2), (1.0), ('a');\
         CREATE TABLE w1(x, y);\
         INSERT INTO w1 VALUES (1, 10), (2, 20), (3, 30), (4, 40), (5, 50);\
         CREATE TABLE j1(a INTEGER, b TEXT);\
         INSERT INTO j1 VALUES (1, '1'), (2, '2'), (3, 'x');\
         CREATE TABLE j2(a TEXT, b INTEGER);\
         INSERT INTO j2 VALUES ('1', 1), ('2', 2), ('y', 3);\
         CREATE VIEW v_agg AS SELECT a % 2 AS p, count(*) AS n FROM t GROUP BY a % 2;\
         CREATE VIEW v_lim AS SELECT a FROM t ORDER BY a DESC LIMIT 2;",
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
    "SELECT 1 IN (SELECT y FROM cmp), 1 IN (SELECT x FROM cmp)",
    "SELECT '1' IN (SELECT x FROM cmp), '1' IN (SELECT y FROM cmp)",
    "SELECT '1' = (SELECT x FROM cmp), 1 = (SELECT y FROM cmp)",
    "SELECT 1 IN (SELECT '1'), '1' IN (SELECT 1)",
    "SELECT NULL IN (SELECT x FROM cmp WHERE 0), NULL NOT IN (SELECT x FROM cmp WHERE 0)",
    "SELECT 'A' IN (SELECT x FROM words), 'A' = (SELECT x FROM words LIMIT 1)",
    "SELECT 'A' IN (SELECT x FROM words LIMIT 1), 'A' IN (SELECT x FROM words WHERE 0)",
    "SELECT s IN (SELECT x FROM words) FROM coll ORDER BY rowid",
    "SELECT b IN (SELECT x FROM words) FROM coll ORDER BY rowid",
    "SELECT a FROM t ORDER BY (SELECT 2)",
    "SELECT a FROM t GROUP BY (SELECT 1) ORDER BY a",
    "SELECT a AS x FROM t WHERE (SELECT x) = 1",
    "SELECT a AS x FROM t GROUP BY (SELECT x) ORDER BY a",
    "SELECT a AS x FROM t ORDER BY (SELECT x) DESC",
    "SELECT 5 AS x FROM t WHERE (SELECT x) = 5",
    "SELECT t.a FROM t JOIN u ON t.a = (SELECT id FROM u WHERE id = 1) ORDER BY t.a",
    "SELECT a, row_number() OVER w FROM t WINDOW w AS (ORDER BY (SELECT 1)) ORDER BY a",
    "SELECT a FROM t UNION ALL SELECT id FROM u ORDER BY 1 LIMIT (SELECT 2) OFFSET (SELECT 1)",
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
    "PRAGMA index_list(wr)",
    "PRAGMA table_info(wr)",
    "PRAGMA table_info(p)",
    "PRAGMA index_info(sqlite_autoindex_wr_1)",
    "PRAGMA index_xinfo(sqlite_autoindex_wr_1)",
    "PRAGMA index_list(t)",
    "PRAGMA integrity_check",
    "PRAGMA quick_check",
    "PRAGMA wal_checkpoint",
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
    // Expressions, precedence and unary operators.
    "SELECT 1 + 2 * 3 - 4 / 2, (1 + 2) * 3, 2 * 3 % 4",
    "SELECT - - 5, - + 5, + - 5, -(2 + 3)",
    "SELECT 1 + 2 || 'x', 'a' || 'b' || 'c', 1 || 2 || 3",
    "SELECT 1 < 2 = 1, 1 = 1 < 2, 3 > 2 > 1",
    "SELECT 'a' || NULL, NULL || 'b', '' || 'x'",
    "SELECT 10 / 3, -10 / 3, 10 % 3, -10 % 3, 10 / -3",
    "SELECT 1e3, 1.5e2, 2e-2, typeof(1e3), typeof(2e-2)",
    // NULL logic and IS/IS NOT.
    "SELECT NULL AND 1, NULL OR 1, NULL AND 0, NULL OR 0",
    "SELECT NOT NULL, NOT 1, NOT 0, NOT 'x', NOT ''",
    "SELECT NULL IS NULL, NULL IS NOT NULL, 1 IS NOT NULL, NULL IS 1",
    "SELECT 1 IS 1, 1 IS 1.0, '1' IS 1, 1 IS NOT 2",
    "SELECT NULL == NULL, NULL != NULL, 1 != 2, 1 <> 2, 'a' == 'a'",
    "SELECT NULL = NULL, NULL < 1, NULL >= 1, NULL <> 1",
    // BETWEEN and IN lists.
    "SELECT 2 BETWEEN 1 AND 3, 2 NOT BETWEEN 1 AND 3, 2 BETWEEN 3 AND 1",
    "SELECT NULL BETWEEN 1 AND 3, 1 BETWEEN NULL AND 2, 1 BETWEEN 0 AND NULL",
    "SELECT 'b' BETWEEN 'a' AND 'c', 'B' BETWEEN 'a' AND 'c', 'B' COLLATE NOCASE BETWEEN 'a' AND 'c'",
    "SELECT 1 IN (1, 2, 3), 4 IN (1, 2, 3), 1 IN (NULL, 1), 1 IN (NULL), NULL IN (1)",
    "SELECT 1 NOT IN (2, 3), 1 NOT IN (NULL, 2), NULL NOT IN (1)",
    "SELECT 'a' IN ('A', 'b'), 'a' COLLATE NOCASE IN ('A', 'b')",
    "SELECT a FROM t WHERE a NOT IN (1, NULL) ORDER BY a",
    "SELECT a FROM t WHERE a IN (1, 2.0, '3') ORDER BY a",
    // LIKE, GLOB and ESCAPE.
    "SELECT 'hello' LIKE 'h_llo', 'hello' LIKE 'H_LLO', 'hello' NOT LIKE 'h%'",
    "SELECT 'a%b' LIKE 'a\\%b' ESCAPE '\\', 'a_b' LIKE 'a\\_b' ESCAPE '\\'",
    "SELECT 'ABC' LIKE 'abc', 'ABC' LIKE 'ab_', 'ABC' LIKE '%B%'",
    // Collations in comparisons and ORDER BY.
    "SELECT * FROM coll ORDER BY s, r, b, rowid",
    "SELECT * FROM coll ORDER BY b, r, s, rowid",
    "SELECT count(*) FROM coll WHERE s = 'A'",
    "SELECT count(*) FROM coll WHERE b = 'A'",
    "SELECT count(*) FROM coll WHERE r = 'a'",
    "SELECT s FROM coll WHERE s = 'a' ORDER BY rowid",
    "SELECT r FROM coll WHERE r = 'a' ORDER BY rowid",
    "SELECT 'a' = 'A' COLLATE NOCASE, 'a' = 'A', 'a ' = 'a' COLLATE RTRIM",
    "SELECT x FROM words WHERE x < 'B' ORDER BY x, rowid",
    "SELECT x FROM words ORDER BY x DESC, rowid",
    // Affinity and CAST combinations.
    "SELECT typeof(CAST('1' AS INTEGER)), CAST('1' AS INTEGER), CAST('1.9' AS INTEGER), CAST(-1.9 AS INTEGER)",
    "SELECT CAST(' 12 ' AS INTEGER), CAST('0x10' AS INTEGER), CAST('' AS INTEGER), CAST('12.9' AS INTEGER)",
    "SELECT CAST(1.5 AS INTEGER), CAST(-1.5 AS INTEGER), CAST(2.0 AS INTEGER), typeof(CAST(2.0 AS INTEGER))",
    "SELECT CAST('abc' AS NUMERIC), typeof(CAST('abc' AS NUMERIC)), CAST('12.0' AS NUMERIC), typeof(CAST('12.0' AS NUMERIC))",
    "SELECT CAST(123 AS TEXT), typeof(CAST(123 AS TEXT)), CAST(1.5 AS TEXT), CAST(NULL AS TEXT)",
    "SELECT CAST(x'6869' AS TEXT), CAST('hi' AS BLOB), typeof(CAST('hi' AS BLOB)), hex(CAST('hi' AS BLOB))",
    "SELECT typeof(CAST(1 AS BLOB)), CAST(1 AS BLOB), hex(CAST(1 AS BLOB))",
    "SELECT i, typeof(i), r, typeof(r), n, typeof(n), tx, typeof(tx), b, typeof(b) FROM aff ORDER BY rowid",
    "SELECT count(*) FROM aff WHERE i = '2'",
    "SELECT count(*) FROM aff WHERE n = 2",
    "SELECT count(*) FROM aff WHERE tx = 2",
    "SELECT i FROM aff WHERE i = 2 ORDER BY rowid",
    // CASE forms.
    "SELECT CASE 1 WHEN 1 THEN 'a' WHEN 1 THEN 'b' ELSE 'c' END",
    "SELECT CASE WHEN NULL THEN 'a' ELSE 'b' END",
    "SELECT CASE 'x' WHEN 'X' THEN 'match' ELSE 'no' END",
    "SELECT CASE WHEN 1 THEN NULL ELSE 'x' END",
    "SELECT CASE 1.0 WHEN 1 THEN 'int' ELSE 'no' END",
    "SELECT a, CASE a WHEN 1 THEN 'one' WHEN 2 THEN 'two' END FROM t ORDER BY a",
    "SELECT CASE WHEN a IS NULL THEN 'none' WHEN a > 2 THEN 'big' ELSE 'small' END FROM t ORDER BY a",
    // Scalar functions with edge values.
    "SELECT abs(-3.5), abs(NULL), abs(0), typeof(abs('x'))",
    "SELECT length(''), length(NULL), length('héllo'), length(x'000102')",
    "SELECT upper('hello world'), lower('HELLO WORLD'), upper(NULL), lower('')",
    "SELECT substr('hello', 0), substr('hello', -3, 2), substr('hello', 2, 0), substr('hello', 10)",
    "SELECT round(1.5), round(2.5), round(-2.5), round(2.567, 2)",
    "SELECT coalesce(NULL, NULL, 'x'), ifnull(1, 2), ifnull(NULL, NULL), nullif('a', 'a'), nullif('a', 'b')",
    "SELECT trim('xxhixx', 'x'), ltrim('xxhi', 'x'), rtrim('hixx', 'x'), trim('abcba', 'ab')",
    "SELECT replace('aaa', 'a', 'bb'), replace('abc', '', 'X'), instr('abcabc', 'bc'), instr('abc', 'z'), instr('abc', '')",
    "SELECT min(1, 2.5, '3'), max(1, 2.5, '3'), min(NULL, 1), max(1, NULL)",
    "SELECT quote('a''b'), quote(2.0), quote(x'00'), quote(NULL)",
    "SELECT hex(NULL), hex(123), hex('AB')",
    "SELECT iif(a > 2, 'big', 'small') FROM t ORDER BY a",
    "SELECT concat('a', NULL, 'b'), concat(1, 2.5, 'x')",
    "SELECT typeof(1 + 1), typeof(1 / 2), typeof(1 / 2.0), typeof(1.0 + 1), typeof('1' + 1)",
    // Aggregates, GROUP BY, HAVING and aggregate DISTINCT.
    "SELECT count(*), count(a), count(c), count(d) FROM t",
    "SELECT sum(a), sum(c), total(c), avg(c) FROM t",
    "SELECT min(b), max(b), min(c), max(c) FROM t",
    "SELECT group_concat(b) FROM t",
    "SELECT group_concat(a, ', ') FROM t",
    "SELECT b, count(a), sum(a) FROM t GROUP BY b ORDER BY b",
    "SELECT a % 2 AS p, count(*), sum(a) FROM t GROUP BY p HAVING sum(a) > 2 ORDER BY p",
    "SELECT b, group_concat(a) FROM t GROUP BY b HAVING count(*) > 1 ORDER BY b",
    "SELECT sum(a) FROM t GROUP BY a % 2 ORDER BY 1",
    "SELECT avg(a) FROM t WHERE a > 10",
    "SELECT count(*), sum(a) FROM t WHERE 1 = 0",
    "SELECT min(a), max(a), sum(a), avg(a), total(a), count(a) FROM (SELECT a FROM t WHERE a < 3)",
    "SELECT count(DISTINCT b) FROM t",
    "SELECT count(DISTINCT a % 2) FROM t",
    "SELECT b, count(DISTINCT a) FROM t GROUP BY b ORDER BY b",
    "SELECT total(a) FROM t WHERE a IS NULL",
    "SELECT sum(c) FROM t WHERE c < 0",
    "SELECT avg(a) FROM t WHERE a % 2 = 0",
    "SELECT count(*) FROM t GROUP BY b ORDER BY count(*), b",
    // Joins: comma, INNER, LEFT, CROSS, ON vs WHERE, rowid and self joins.
    "SELECT t.a, u.v FROM t CROSS JOIN u ORDER BY t.a, u.id",
    "SELECT t.a, u.v FROM t INNER JOIN u ON t.a = u.id ORDER BY t.a",
    "SELECT t.a, u.v FROM t LEFT JOIN u ON t.a = u.id WHERE u.id IS NULL ORDER BY t.a",
    "SELECT t.a, u.v FROM t LEFT JOIN u ON t.a = u.id WHERE u.v IS NOT NULL ORDER BY t.a",
    "SELECT count(*) FROM t LEFT JOIN u ON t.a = u.id",
    "SELECT t.a, u.id FROM t, u WHERE t.a = u.id + 1 ORDER BY t.a",
    "SELECT e.name, d.dname FROM emp e JOIN dept d ON e.dept = d.id ORDER BY e.id",
    "SELECT e.name, d.dname FROM emp e LEFT JOIN dept d ON e.dept = d.id ORDER BY e.id",
    "SELECT e.name, m.name FROM emp e LEFT JOIN emp m ON e.dept = m.dept AND m.id < e.id ORDER BY e.id, m.id",
    "SELECT a.id, b.id FROM u a JOIN u b ON a.id = b.id ORDER BY a.id",
    "SELECT t.a, s.n FROM t JOIN (SELECT a AS n FROM t WHERE a > 2) s ON t.a = s.n ORDER BY t.a",
    "SELECT u.id, q.id FROM u JOIN (SELECT id FROM u WHERE id > 1) AS q ON u.id = q.id ORDER BY u.id",
    "SELECT t.a, u.id FROM t LEFT JOIN u ON t.a = u.id AND t.a > 2 ORDER BY t.a",
    "SELECT t.rowid, u.rowid FROM t JOIN u ON t.a = u.id ORDER BY t.a",
    "SELECT count(*) FROM t, u WHERE t.a < u.id",
    "SELECT x.a, y.a FROM t x JOIN t y ON x.a + 1 = y.a ORDER BY x.a",
    "SELECT e.name, d.dname FROM emp e CROSS JOIN dept d ORDER BY e.id, d.id",
    "SELECT rowid, * FROM t WHERE rowid IN (1, 3) ORDER BY rowid",
    // Compound selects with ORDER BY and LIMIT.
    "SELECT 1 UNION SELECT 2 UNION SELECT 1 ORDER BY 1",
    "SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 ORDER BY 1",
    "SELECT a FROM t WHERE a < 3 UNION SELECT a FROM t WHERE a > 2 ORDER BY 1",
    "SELECT a FROM t INTERSECT SELECT a FROM t WHERE a > 1 ORDER BY 1",
    "SELECT a FROM t EXCEPT SELECT a FROM t WHERE a > 1 ORDER BY 1",
    "SELECT b FROM t UNION SELECT v FROM u ORDER BY 1 LIMIT 3 OFFSET 1",
    "SELECT 1, 'a' UNION SELECT 2, 'b' ORDER BY 1 DESC",
    "SELECT a FROM t UNION ALL SELECT id FROM u ORDER BY 1 DESC LIMIT 2",
    "SELECT a FROM t WHERE a > 100 UNION SELECT id FROM u ORDER BY 1",
    "SELECT NULL UNION SELECT NULL ORDER BY 1",
    "SELECT b FROM t EXCEPT SELECT b FROM t WHERE b IS NULL ORDER BY 1",
    // CTEs: multiple, forward references, shadowing, nested, reused.
    "WITH c AS (SELECT 1 AS n) SELECT n, n + 1 FROM c",
    "WITH c AS (SELECT a FROM t WHERE a < 3), d AS (SELECT a * 10 AS m FROM c) SELECT * FROM d ORDER BY 1",
    "WITH c AS (SELECT 1 AS n) SELECT * FROM c UNION ALL SELECT * FROM c ORDER BY 1",
    "WITH c AS (SELECT a FROM t) SELECT max(a) FROM c",
    "WITH c AS (SELECT a FROM t ORDER BY a LIMIT 2) SELECT * FROM c ORDER BY a",
    "WITH c AS (SELECT a FROM t) SELECT * FROM c WHERE a IN (1, 3) ORDER BY a",
    "WITH c AS (SELECT 1 AS n) SELECT * FROM (SELECT n FROM c) AS q",
    "WITH c AS (SELECT 2 AS n) SELECT (SELECT n FROM c) AS x",
    "WITH x AS (SELECT 1 AS n) SELECT * FROM x AS y JOIN x AS z ON y.n = z.n",
    "WITH c AS (SELECT a FROM t) SELECT count(*) FROM c JOIN u ON c.a = u.id",
    "WITH c AS (SELECT a FROM t) SELECT a FROM c WHERE a BETWEEN 2 AND 3 ORDER BY a",
    // Views and derived tables.
    "SELECT * FROM v_u ORDER BY id",
    "SELECT count(*) FROM v_t",
    "SELECT v FROM v_u ORDER BY v",
    "SELECT * FROM v_t WHERE a > 2 ORDER BY a",
    "SELECT max(a) FROM v_t",
    "SELECT * FROM v_t ORDER BY b, a",
    "SELECT * FROM (SELECT a AS x FROM t WHERE a % 2 = 0) ORDER BY x",
    "SELECT q.x, q.c FROM (SELECT a AS x, count(*) AS c FROM t GROUP BY a) q ORDER BY q.x",
    "SELECT * FROM (SELECT a FROM t ORDER BY a LIMIT 3) AS q ORDER BY q.a DESC",
    "SELECT * FROM (SELECT b, count(*) AS n FROM t GROUP BY b) WHERE n > 0 ORDER BY b",
    "SELECT outer_q.a FROM (SELECT a FROM (SELECT a FROM t WHERE a > 1)) AS outer_q ORDER BY outer_q.a",
    "SELECT count(*) FROM (SELECT DISTINCT b FROM t)",
    // ORDER BY expressions, aliases, ordinals and LIMIT/OFFSET forms.
    "SELECT a, b FROM t ORDER BY a DESC",
    "SELECT a FROM t ORDER BY a + 0 DESC",
    "SELECT a AS z FROM t ORDER BY z",
    "SELECT a AS z FROM t ORDER BY a % 2, z DESC",
    "SELECT a, b FROM t ORDER BY 2 DESC, 1",
    "SELECT a FROM t ORDER BY 1 DESC LIMIT 2",
    "SELECT a FROM t LIMIT 2 OFFSET 1",
    "SELECT a FROM t LIMIT 1, 2",
    "SELECT a FROM t ORDER BY a LIMIT 0",
    "SELECT a FROM t ORDER BY a DESC LIMIT 100 OFFSET 1",
    "SELECT a FROM t ORDER BY a IS NULL, a",
    "SELECT b FROM t ORDER BY b COLLATE NOCASE, rowid",
    // PRAGMA introspection on the existing schema.
    "PRAGMA table_info(aff)",
    "PRAGMA table_info(cmp)",
    "PRAGMA table_info(d)",
    "PRAGMA table_info(c)",
    "PRAGMA index_list(ix)",
    "PRAGMA index_info(ix_a)",
    "PRAGMA index_info(ix_b)",
    "PRAGMA index_xinfo(ix_a)",
    // Numeric formatting cases.
    "SELECT 1.0, 2.5, -0.5, 1e100, 1e-100",
    "SELECT 2.0 / 3.0, 10.0 / 4.0, 1.0 / 8.0",
    "SELECT 0.1 + 0.2, 1.5e10 + 0.0, 1.5e-10 + 0.0",
    "SELECT 123456789.5 + 0.0, -123456789.5 + 0.0, 9007199254740992.0 + 0.0",
    "SELECT 1 / 3.0 * 3.0, 0.0 = -0.0, typeof(0.0), typeof(-0.0)",
    "SELECT 9223372036854775807, 2.0, 2.499999999999999",
    "SELECT 100000000000000000000.0, 1e20 + 0.0",
    "SELECT CAST('1e3' AS INTEGER), CAST('12.9' AS INTEGER), CAST('  -5x' AS INTEGER), CAST('abc' AS INTEGER)",
    "SELECT round(1.2345, 3), round(2.567, 2), round(2.5), round(2.5, 0), round(-1.2345, 3), round(1.5), round(-1.5)",
    // Date and time functions. Only deterministic forms are compared exactly;
    // `now` is checked for shape and nullness instead.
    "SELECT date('2024-02-29','+1 year')",
    "SELECT date('2024-01-31','+1 month')",
    "SELECT date('2024-01-31','+1 month','floor')",
    "SELECT datetime('2024-05-17T13:45:12+02:00')",
    "SELECT strftime('%Y-%m-%d %H:%M:%S','2024-05-17 13:45:12')",
    "SELECT julianday('2000-01-01')",
    "SELECT unixepoch('2024-01-01')",
    "SELECT date(0)",
    "SELECT datetime(1704067200,'unixepoch')",
    "SELECT date('now') IS NOT NULL, time('now') IS NOT NULL, datetime('now') IS NOT NULL",
    "SELECT CURRENT_DATE IS NOT NULL, CURRENT_TIME IS NOT NULL, CURRENT_TIMESTAMP IS NOT NULL",
    "SELECT length(CURRENT_DATE), length(CURRENT_TIME), length(CURRENT_TIMESTAMP)",
    "SELECT date(NULL), time(NULL), datetime(NULL), julianday(NULL), unixepoch(NULL), strftime('%Y',NULL)",
    "SELECT date('not a date'), date('2024-13-01'), date('2024-02-30'), time('25:00')",
    "SELECT strftime('%j %W %U %w %u %s','2024-05-17 13:45:12')",
    "SELECT strftime('%f %J','2024-05-17 13:45:12.678')",
    "SELECT date('2024-05-17','start of month'), date('2024-05-17','start of year'), date('2024-05-17','weekday 0')",
    "SELECT datetime('2024-05-17 13:45:12','+1 day','-2 hours')",
    "SELECT time('2024-05-17 13:45:12.678'), time('2024-05-17 13:45:12.678','subsec')",
    "SELECT datetime('2024-05-17 13:45:12.678','subsec')",
    "SELECT unixepoch('2024-05-17 13:45:12'), unixepoch('2024-05-17 13:45:12.678','subsec')",
    "SELECT datetime(0,'unixepoch'), datetime(-1,'unixepoch')",
    "SELECT julianday('2024-05-17 13:45:12'), julianday('2024-05-17T13:45:12Z')",
    "SELECT date('2024-05-17T13:45:12Z'), datetime('2024-05-17 13:45:12+05:30'), date('2024-05-17 13:45:12-08:00')",
    "SELECT date(2460447.5), datetime(2460447.5), time(2460447.5)",
    "SELECT date('2024-05-17','+2024-01-01')",
    "SELECT date('2024-05-17','unixepoch'), datetime('2024-05-17','julianday')",
    "SELECT typeof(julianday('2024-05-17')), typeof(unixepoch('2024-05-17')), typeof(date('2024-05-17'))",
    "SELECT date('2024-05-17','bogus'), date('2024-05-17','+1 fortnight')",
    // Affinity in comparisons, joins, BETWEEN and IN.
    "SELECT a, typeof(a), b, typeof(b) FROM aff2 ORDER BY rowid",
    "SELECT count(*) FROM aff2 WHERE a = 10",
    "SELECT count(*) FROM aff2 WHERE b = 10",
    "SELECT count(*) FROM aff2 WHERE c = 10",
    "SELECT count(*) FROM aff2 WHERE d = 10",
    "SELECT count(*) FROM aff2 WHERE a = '10'",
    "SELECT count(*) FROM aff2 WHERE b = '10'",
    "SELECT count(*) FROM aff2 WHERE a BETWEEN 9 AND 11",
    "SELECT count(*) FROM aff2 WHERE b BETWEEN 9 AND 11",
    "SELECT a FROM aff2 WHERE a IN (10) ORDER BY rowid",
    "SELECT count(*) FROM aff2 WHERE a IN ('10', 10)",
    "SELECT j1.a, j2.a FROM j1 JOIN j2 ON j1.a = j2.a ORDER BY j1.a",
    "SELECT j1.b, j2.b FROM j1 JOIN j2 ON j1.b = j2.b ORDER BY j1.b",
    "SELECT count(*) FROM j1, j2 WHERE j1.a = j2.a",
    "SELECT count(*) FROM j1, j2 WHERE j1.b = j2.b",
    "SELECT count(*) FROM j1, j2 WHERE j1.b BETWEEN 1 AND 2",
    "SELECT count(*) FROM j1, j2 WHERE j1.b IN (j2.a)",
    // COLLATE in ORDER BY (GROUP BY/DISTINCT collation is a documented gap).
    "SELECT x FROM words ORDER BY x COLLATE NOCASE, x",
    "SELECT x FROM words ORDER BY x COLLATE RTRIM",
    "SELECT s FROM coll ORDER BY s COLLATE NOCASE, rowid",
    // NULL handling in aggregates, GROUP BY, DISTINCT, compounds and ORDER BY.
    "SELECT x FROM tnull ORDER BY x",
    "SELECT x FROM tnull ORDER BY x DESC",
    "SELECT count(*), count(x), sum(x), avg(x), min(x), max(x), total(x) FROM tnull",
    "SELECT x, count(*) FROM tnull GROUP BY x ORDER BY x",
    "SELECT DISTINCT x FROM tnull ORDER BY x",
    "SELECT min(x), max(x) FROM tnull WHERE 0",
    "SELECT x FROM tnull UNION SELECT x FROM tnull ORDER BY 1",
    "SELECT x FROM tnull UNION ALL SELECT NULL ORDER BY 1",
    "SELECT 1 UNION SELECT NULL ORDER BY 1",
    "SELECT NULL INTERSECT SELECT NULL",
    "SELECT NULL EXCEPT SELECT NULL",
    "SELECT x FROM tnull EXCEPT SELECT NULL ORDER BY 1",
    "SELECT sum(x), avg(x), total(x), count(x) FROM tnull WHERE x IS NULL",
    // Integer, real, blob and text boundaries.
    "SELECT 9223372036854775807 + 1",
    "SELECT -9223372036854775808 - 1",
    "SELECT 9223372036854775807 + 0.0",
    "SELECT typeof(9223372036854775807 + 0.0), 9223372036854775807 + 0.0",
    "SELECT 9223372036854775807 * 2",
    "SELECT 1e999, -1e999, typeof(1e999)",
    "SELECT -0.0, 0.0 = -0.0, typeof(-0.0)",
    "SELECT 1/0.0, -1/0.0, 0/0.0",
    "SELECT 1/0",
    "SELECT 0x7fffffffffffffff",
    "SELECT 0x8000000000000000",
    "SELECT x'61' = 'a', x'61' < 'a', x'61' > 'a'",
    "SELECT typeof(x'00'), length(x'00'), length(x'0000')",
    "SELECT x FROM (SELECT x'7a' AS x UNION ALL SELECT 'a' UNION ALL SELECT 1 UNION ALL SELECT 1.5 UNION ALL SELECT NULL) ORDER BY 1",
    "SELECT 1 = x'31', '1' = x'31', x'31' = 1",
    "SELECT i, typeof(i), r, typeof(r), tx, typeof(tx), typeof(bl), hex(bl) FROM edge ORDER BY rowid",
    "SELECT quote(i), quote(r), quote(tx), quote(bl) FROM edge ORDER BY rowid",
    // LIKE and ESCAPE variants (GLOB is a guarded gap below).
    "SELECT 'abc' LIKE 'a%c' ESCAPE 'x'",
    "SELECT 'a\\b' LIKE 'a\\b' ESCAPE '\\'",
    "SELECT 'A' LIKE 'a', 'A' LIKE 'A', 'abc' LIKE '%', '' LIKE '%', '' LIKE '_'",
    "SELECT 'abc' LIKE 'a%' AND 'abc' LIKE '%c', 'abc' LIKE 'a_c'",
    "SELECT x FROM words WHERE x LIKE 'a%' ORDER BY rowid",
    // CAST boundaries.
    "SELECT CAST(-0.0 AS INTEGER), CAST(0.5 AS INTEGER), CAST(-0.5 AS INTEGER), CAST(1.999 AS INTEGER)",
    "SELECT CAST('  -12.9abc' AS INTEGER), CAST('+5' AS INTEGER), CAST('1e3' AS REAL), CAST('0x10' AS INTEGER)",
    "SELECT CAST(9223372036854775807 AS REAL), CAST(9223372036854775807 AS TEXT)",
    "SELECT CAST(x'313233' AS INTEGER), CAST(x'313233' AS REAL), typeof(CAST(x'313233' AS NUMERIC))",
    "SELECT CAST('12.0' AS NUMERIC), typeof(CAST('12.0' AS NUMERIC)), CAST('12e0' AS NUMERIC), typeof(CAST('12e0' AS NUMERIC))",
    "SELECT CAST('  ' AS INTEGER), CAST('.' AS REAL), CAST('-.' AS REAL)",
    "SELECT CAST(1 AS TEXT), typeof(CAST(1 AS TEXT)), CAST(1.0 AS TEXT)",
    "SELECT CAST('' AS BLOB), typeof(CAST('' AS BLOB)), length(CAST('' AS BLOB))",
    "SELECT CAST(NULL AS INTEGER), typeof(CAST(NULL AS INTEGER))",
    "SELECT CAST(12.5 AS NUMERIC), typeof(CAST(12.5 AS NUMERIC))",
    "SELECT CAST(12 AS NUMERIC), typeof(CAST(12 AS NUMERIC))",
    "SELECT CAST(x'31' AS INTEGER), typeof(CAST(x'31' AS INTEGER))",
    // Date functions with modifiers.
    "SELECT date('2024-02-29','+1 day'), date('2024-02-29','+1 year')",
    "SELECT date('2024-01-31','+1 month','+1 day')",
    "SELECT date('2024-03-31','-1 month')",
    "SELECT datetime('2024-05-17 13:45:12','start of day')",
    "SELECT date('2024-05-17','weekday 1'), date('2024-05-17','weekday 6')",
    "SELECT time('2024-05-17 13:45:12','+90 minutes')",
    "SELECT datetime('2024-05-17 13:45:12','+1.5 seconds')",
    "SELECT date('2024-05-17','+1 day','-1 day')",
    "SELECT strftime('%Y-%m-%d %H:%M:%f','2024-05-17 13:45:12.345')",
    "SELECT strftime('%s','2024-05-17 13:45:12'), strftime('%s','1970-01-01')",
    "SELECT julianday('2024-05-17 13:45:12.678')",
    "SELECT unixepoch('2024-05-17 13:45:12.678')",
    "SELECT date('2024-05-17','+1000 years')",
    "SELECT date('2024-05-17','-1000 years')",
    "SELECT date('0000-01-01'), date('9999-12-31')",
    "SELECT datetime('2024-05-17 13:45:12','+1 month','+1 month')",
    "SELECT date('2024-05-17','+1 second','+1 minute')",
    "SELECT time('13:45:12','+1 hour','+1 minute')",
    "SELECT strftime('%Y %m %d','2024-05-17')",
    "SELECT date(1704067200, 'unixepoch', '+1 day')",
    "SELECT datetime(2460447.5, 'subsec')",
    // Window frames, partitions, ranking and EXCLUDE.
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w1 ORDER BY x",
    "SELECT x, count(*) OVER () FROM w1 ORDER BY x",
    "SELECT x, row_number() OVER (ORDER BY y DESC), rank() OVER (ORDER BY y), dense_rank() OVER (ORDER BY y) FROM w1 ORDER BY x",
    "SELECT x, lag(y) OVER (ORDER BY x), lead(y,2,-1) OVER (ORDER BY x) FROM w1 ORDER BY x",
    "SELECT x, first_value(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), last_value(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w1 ORDER BY x",
    "SELECT x, nth_value(y, 2) OVER (ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM w1 ORDER BY x",
    "SELECT x, sum(y) FILTER (WHERE y > 20) OVER (ORDER BY x) FROM w1 ORDER BY x",
    "SELECT x/2, x, sum(y) OVER (PARTITION BY x/2 ORDER BY x) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) FROM w1 ORDER BY x",
    "SELECT x, sum(y) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) FROM w1 ORDER BY x",
    // Recursive CTE edge cases.
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 5) SELECT * FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION SELECT n+1 FROM c WHERE n < 5) SELECT * FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 5) SELECT sum(n) FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c LIMIT 3) SELECT * FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT * FROM c LIMIT 5",
    "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<10) SELECT x FROM cnt ORDER BY x DESC LIMIT 3",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 3), d AS (SELECT n*10 AS m FROM c) SELECT * FROM d",
    "WITH RECURSIVE c(n) AS (SELECT 5 UNION ALL SELECT n-1 FROM c WHERE n > 0) SELECT group_concat(n) FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION SELECT (n % 3) + 1 FROM c) SELECT * FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 3) SELECT * FROM c ORDER BY n DESC",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 3) SELECT count(*) FROM c",
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 100) SELECT * FROM c ORDER BY n DESC LIMIT 3 OFFSET 1",
    // WITHOUT ROWID reads.
    "SELECT * FROM wr2 ORDER BY a",
    "SELECT * FROM wr2 WHERE a = 'b'",
    "SELECT * FROM wr2 WHERE b = 2",
    "SELECT a, b FROM wr2 ORDER BY b",
    "SELECT count(*) FROM wr2",
    "SELECT * FROM wr2 ORDER BY b DESC, a",
    "SELECT * FROM wr2 WHERE a BETWEEN 'a' AND 'b' ORDER BY a",
    "SELECT * FROM wr2 WHERE a IN ('a','c') ORDER BY a",
    // Views with aggregates and LIMIT, plus CTEs over views.
    "SELECT * FROM v_agg ORDER BY p",
    "SELECT * FROM v_lim ORDER BY a",
    "SELECT count(*) FROM v_agg",
    "WITH c AS (SELECT * FROM v_t) SELECT * FROM c ORDER BY 1",
    "SELECT * FROM (SELECT * FROM v_u ORDER BY id DESC LIMIT 2) ORDER BY id",
    "SELECT a, (SELECT count(*) FROM v_u WHERE v_u.id = v_t.a) FROM v_t ORDER BY a",
    // rowid aliases, ranges and ordering.
    "SELECT rowid, a FROM t ORDER BY rowid DESC",
    "SELECT _rowid_, oid FROM u ORDER BY id",
    "SELECT rowid, * FROM t WHERE rowid = 2",
    "SELECT rowid FROM t WHERE rowid BETWEEN 2 AND 3 ORDER BY rowid",
    "SELECT max(rowid), min(rowid) FROM t",
    "SELECT rowid FROM t ORDER BY rowid LIMIT 2 OFFSET 1",
    "SELECT rowid AS r FROM t ORDER BY r",
    "SELECT rowid + 0 FROM t ORDER BY 1",
    "SELECT rowid, a FROM t WHERE rowid IN (SELECT id FROM u) ORDER BY rowid",
    "SELECT t.rowid FROM t JOIN u ON t.rowid = u.id ORDER BY 1",
    // LIMIT/OFFSET forms.
    "SELECT n FROM nums ORDER BY n LIMIT -1",
    "SELECT n FROM nums ORDER BY n LIMIT -1 OFFSET 1",
    "SELECT n FROM nums ORDER BY n LIMIT 2 OFFSET -1",
    "SELECT n FROM nums ORDER BY n LIMIT '2'",
    "SELECT n FROM nums ORDER BY n LIMIT (SELECT 2)",
    "SELECT n FROM nums ORDER BY n LIMIT 2, -1",
    "SELECT n FROM nums ORDER BY n LIMIT 0 OFFSET 100",
    "SELECT n FROM nums ORDER BY n LIMIT 2.0",
    "SELECT a FROM t UNION ALL SELECT id FROM u ORDER BY 1 LIMIT 2 OFFSET 2",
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

/// Runs one query and returns either its rendered rows or the engine error.
fn ours_checked(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Ok(result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n")),
        Err(error) => Err(error.to_string()),
    }
}

/// Runs the reference CLI with the SQL on standard input, so the shell's
/// command-line argument parsing cannot reinterpret the text.
fn sqlite3_stdin(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .as_mut()
        .expect("stdin was piped")
        .write_all(format!("{sql};\n").as_bytes())
        .expect("failed to write SQL to sqlite3");
    let output = child.wait_with_output().expect("sqlite3 did not finish");
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

/// Cases that used to be known gaps and now match the reference engine:
/// GLOB and its character classes, NULLS FIRST/LAST, VALUES in CTEs,
/// COLLATE in GROUP BY/DISTINCT/compound selects and ORDER BY ordinals,
/// `CAST('inf' AS REAL)`, and numeric literals with underscores.
#[test]
fn resolved_gaps_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_select();
    let queries = [
        "SELECT DISTINCT x FROM words ORDER BY x",
        "SELECT x, count(*) FROM words GROUP BY x ORDER BY x",
        "SELECT s, count(*) FROM coll GROUP BY s ORDER BY s, rowid",
        "SELECT DISTINCT s FROM coll ORDER BY s",
        "SELECT s FROM coll UNION SELECT s FROM coll ORDER BY s",
        "SELECT s FROM coll UNION ALL SELECT s FROM coll ORDER BY s",
        "SELECT s FROM coll INTERSECT SELECT s FROM coll ORDER BY s",
        "SELECT s || 'z' FROM coll ORDER BY 1 COLLATE NOCASE",
        "SELECT s || 'z' FROM coll ORDER BY 1 COLLATE BINARY",
        "SELECT s FROM coll UNION ALL SELECT s FROM coll ORDER BY 1 COLLATE BINARY",
        "SELECT 'abc' GLOB 'a*', 'abc' GLOB 'A*', 'abc' GLOB 'a?c', 'abc' GLOB '[a-c]bc', 'abc' GLOB '[^a]bc'",
        "SELECT 'a*b' GLOB 'a[*]b', 'a[b' GLOB 'a[[]b'",
        "SELECT 'A' GLOB 'a', 'A' LIKE 'a'",
        "SELECT '' GLOB '*', '' GLOB '?', 'a' GLOB ''",
        "SELECT x FROM words WHERE x GLOB 'a*' ORDER BY rowid",
        "SELECT x FROM tnull ORDER BY x NULLS FIRST",
        "SELECT x FROM tnull ORDER BY x DESC NULLS LAST",
        "WITH RECURSIVE c(n) AS (VALUES(1) UNION ALL SELECT n*2 FROM c WHERE n < 100) SELECT * FROM c",
        "SELECT CAST('inf' AS REAL), CAST('-inf' AS REAL), CAST('Infinity' AS REAL)",
        "SELECT CAST('inf' AS REAL), CAST('INF' AS REAL), CAST('+inf' AS REAL), CAST(' inf' AS REAL)",
        "SELECT CAST('inf' AS NUMERIC), typeof(CAST('inf' AS NUMERIC)), 'inf' + 0, 'nan' + 0",
        "SELECT CAST('inf ' AS REAL), CAST('inf' AS INTEGER), CAST('1e' AS REAL), CAST('.' AS REAL)",
        "SELECT 1_000, 1_000.5",
    ];
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3_stdin(&db, query);
        match ours_checked(&db, query) {
            Ok(actual) if actual.trim_end() == expected.trim_end() => {}
            Ok(actual) => failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            )),
            Err(error) => failures.push(format!(
                "query: {query}\n  ours:     error: {error}\n  sqlite:   {expected:?}"
            )),
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "resolved-gap differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// Cases we know we do not match yet. Kept ignored instead of asserting the
/// wrong output, so enabling one is a deliberate act after fixing the gap.
/// See the known-gap notes in `docs/functional-parity-report.md`.
#[test]
#[ignore = "known gap: blob-to-text CAST of invalid UTF-8 keeps replacement characters instead of the raw byte string"]
fn known_gaps_differ_from_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_select();
    let queries = [
        // Blob-to-text CAST keeps invalid bytes instead of the raw byte string.
        "SELECT length(CAST(x'00ff' AS TEXT)), hex(CAST(x'00ff' AS TEXT)), typeof(CAST(x'00ff' AS TEXT))",
    ];
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3_stdin(&db, query);
        match ours_checked(&db, query) {
            Ok(actual) if actual.trim_end() == expected.trim_end() => {}
            Ok(actual) => failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            )),
            Err(error) => failures.push(format!(
                "query: {query}\n  ours:     error: {error}\n  sqlite:   {expected:?}"
            )),
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "known-gap differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// One parameter-binding case: SQL, bindings and the equivalent literal SQL.
type ParamCase<'a> = (&'a str, Vec<(Option<&'a str>, Value)>, &'a str);

/// Binding parameters must produce the same rows as the equivalent literals.
#[test]
#[allow(clippy::too_many_lines)]
fn bound_parameters_match_reference_literals() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("params");
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT);\
         INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, NULL);",
    );

    let text = |value: &str| Value::Text(value.to_owned());
    let cases: Vec<ParamCase> = vec![
        (
            "SELECT ?, ?",
            vec![(None, Value::Integer(1)), (None, text("x"))],
            "SELECT 1, 'x'",
        ),
        (
            "SELECT ?2, ?1",
            vec![(None, Value::Integer(1)), (None, text("x"))],
            "SELECT 'x', 1",
        ),
        (
            "SELECT a FROM t WHERE a = ?",
            vec![(None, Value::Integer(2))],
            "SELECT a FROM t WHERE a = 2",
        ),
        (
            "SELECT a FROM t WHERE a = ?",
            vec![(None, text("2"))],
            "SELECT a FROM t WHERE a = '2'",
        ),
        (
            "SELECT :x + @x + $x",
            vec![
                (Some(":x"), Value::Integer(1)),
                (Some("@x"), Value::Integer(2)),
                (Some("$x"), Value::Integer(3)),
            ],
            "SELECT 1 + 2 + 3",
        ),
        (
            "SELECT count(*) FROM t WHERE b IN (?, ?)",
            vec![(None, text("x")), (None, text("y"))],
            "SELECT count(*) FROM t WHERE b IN ('x', 'y')",
        ),
        (
            "SELECT ? IS NULL, ?9 IS NULL",
            vec![],
            "SELECT NULL IS NULL, NULL IS NULL",
        ),
        (
            "SELECT typeof(?), typeof(?)",
            vec![(None, Value::Integer(1)), (None, Value::Real(1.5))],
            "SELECT typeof(1), typeof(1.5)",
        ),
        (
            "SELECT hex(?)",
            vec![(None, Value::Blob(vec![0, 255]))],
            "SELECT hex(x'00ff')",
        ),
        (
            "SELECT b FROM t WHERE b = ? ORDER BY a",
            vec![(None, text("y"))],
            "SELECT b FROM t WHERE b = 'y' ORDER BY a",
        ),
        ("SELECT ? + 1", vec![(None, text("2"))], "SELECT '2' + 1"),
        (
            "SELECT a FROM t ORDER BY a LIMIT ?",
            vec![(None, Value::Integer(2))],
            "SELECT a FROM t ORDER BY a LIMIT 2",
        ),
    ];

    let mut pager = Pager::open(&db).expect("failed to open the database");
    let mut failures = Vec::new();
    for (param_sql, bindings, literal_sql) in cases {
        let mut params = Params::new();
        for (name, value) in bindings {
            match name {
                Some(name) => params.bind(name, value),
                None => params.push(value),
            }
        }
        let actual = executor::execute_with_params(&mut pager, param_sql, &params)
            .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {param_sql}"))
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let expected = sqlite3(&db, literal_sql);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "params: {param_sql}\n  literals: {literal_sql}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "parameter binding differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// Runs one statement read-write and renders its rows like the CLI.
fn ours_rw(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).expect("failed to open the database for writing");
    let results = executor::execute_all(&mut pager, sql).expect("statement failed");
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

#[test]
fn subquery_mutations_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("subquery_mutations_ref");
    let ours_db = setup("subquery_mutations_ours");
    let seed = "CREATE TABLE t(a INTEGER, b TEXT);\
         INSERT INTO t VALUES (1,'x'),(2,'y'),(3,'z');\
         CREATE TABLE u(n INTEGER);\
         INSERT INTO u VALUES (2);\
         CREATE TABLE p(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO p VALUES (1,'a');";
    for db in [&reference, &ours_db] {
        sqlite3(db, seed);
    }

    let script = [
        "UPDATE t SET b = (SELECT 'q') WHERE a = (SELECT n FROM u)",
        "SELECT * FROM t ORDER BY a",
        "UPDATE t SET b = (SELECT b FROM t WHERE a = 1) WHERE a = 2",
        "SELECT * FROM t ORDER BY a",
        "UPDATE t SET b = 'r' WHERE a = 3 RETURNING a, (SELECT 'k')",
        "INSERT INTO p VALUES (1,'b') ON CONFLICT(id) DO UPDATE SET v = (SELECT 'up') WHERE (SELECT 1) = 1",
        "SELECT * FROM p ORDER BY id",
        "INSERT INTO p VALUES (2, (SELECT 'v')) RETURNING id, v",
        "SELECT * FROM p ORDER BY id",
    ];

    let mut failures = Vec::new();
    for statement in script {
        let expected = sqlite3(&reference, statement);
        let actual = ours_rw(&ours_db, statement);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "statement: {statement}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "subquery mutation mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// Subqueries in every DML expression path are evaluated lazily with the same
/// row scope and result metadata as the SELECT path.
#[test]
fn subquery_dml_expressions_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("subquery_dml_ref");
    let ours_db = setup("subquery_dml_ours");
    let seed = "CREATE TABLE t(a INTEGER, b);\
         INSERT INTO t VALUES (1,0),(2,0);\
         CREATE TABLE m(a,b);\
         INSERT INTO m VALUES (1,2),(3,4);\
         CREATE TABLE c(a,b);\
         INSERT INTO c VALUES (1,0),(2,0),(3,0);\
         CREATE TABLE apples(color);\
         INSERT INTO apples VALUES ('green'),('red');\
         CREATE TABLE p(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO p VALUES (1,'a');\
         CREATE TABLE u(n INTEGER);";
    for db in [&reference, &ours_db] {
        sqlite3(db, seed);
    }

    let script = [
        // UPDATE SET keeps the subquery result's affinity.
        "UPDATE t SET b = '1' = (SELECT a FROM t WHERE a = 1)",
        "SELECT * FROM t ORDER BY a",
        // RETURNING keeps it too.
        "UPDATE t SET b = 0 RETURNING a, '1' = (SELECT a FROM t WHERE a = 1)",
        "SELECT * FROM t ORDER BY a",
        // A multi-column IN subquery is accepted.
        "UPDATE m SET b = (a,b) IN (SELECT a,b FROM m)",
        "SELECT * FROM m ORDER BY a",
        // A correlated subquery sees the row being updated.
        "UPDATE c SET b = 99 WHERE a > (SELECT max(x.a) FROM c x WHERE x.a < c.a)",
        "SELECT * FROM c ORDER BY a",
        // A subquery in an unevaluated CASE branch never runs.
        "UPDATE t SET b = CASE WHEN 1 THEN 7 ELSE (SELECT abs(-9223372036854775807 - 1)) END",
        "SELECT * FROM t ORDER BY a",
        // Nor does one short-circuited by WHERE.
        "UPDATE t SET b = 8 WHERE 0 AND (SELECT abs(-9223372036854775807 - 1)) IS NULL",
        "SELECT * FROM t ORDER BY a",
        // A select alias does not shadow a real column in the FROM scope.
        "SELECT count(*) AS color FROM apples WHERE (SELECT color) = 'green'",
        // DELETE RETURNING runs the subquery against the post-delete table.
        "DELETE FROM m WHERE a = 3 RETURNING a, (SELECT count(*) FROM m)",
        // INSERT VALUES and RETURNING evaluate their subqueries too.
        "INSERT INTO u VALUES ((SELECT max(a) FROM c)) RETURNING n, (SELECT count(*) FROM u)",
        // UPSERT SET and WHERE use the existing row and excluded scopes.
        "INSERT INTO p VALUES (1,'b') ON CONFLICT(id) DO UPDATE SET v = (SELECT 'up') WHERE (SELECT 1) = 1",
        "SELECT * FROM p ORDER BY id",
        "INSERT INTO p VALUES (1,'c') ON CONFLICT(id) DO UPDATE SET v = (SELECT p.v || excluded.v FROM p WHERE p.id = excluded.id)",
        "SELECT * FROM p ORDER BY id",
    ];

    let mut failures = Vec::new();
    for statement in script {
        let expected = sqlite3(&reference, statement);
        let actual = ours_rw(&ours_db, statement);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "statement: {statement}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "subquery DML mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn upsert_conflict_and_trigger_semantics_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("upsert_ref");
    let ours_db = setup("upsert_ours");
    let seed = "CREATE TABLE p(id INTEGER PRIMARY KEY, v TEXT, n INTEGER DEFAULT 0);\
         INSERT INTO p VALUES (1,'a',0),(2,'b',0);\
         CREATE TABLE log(id INTEGER PRIMARY KEY, op TEXT, old_v TEXT, new_v TEXT);\
         CREATE TRIGGER p_ai AFTER INSERT ON p BEGIN INSERT INTO log(op, old_v, new_v) VALUES ('ins', NULL, NEW.v); END;\
         CREATE TRIGGER p_au AFTER UPDATE ON p BEGIN INSERT INTO log(op, old_v, new_v) VALUES ('upd', OLD.v, NEW.v); END;\
         CREATE TRIGGER p_ad AFTER DELETE ON p BEGIN INSERT INTO log(op, old_v, new_v) VALUES ('del', OLD.v, NULL); END;\
         CREATE TRIGGER p_uov AFTER UPDATE OF v ON p BEGIN INSERT INTO log(op, old_v, new_v) VALUES ('uov', OLD.v, NEW.v); END;\
         CREATE TABLE c(a INTEGER PRIMARY KEY, b TEXT UNIQUE, c INTEGER);\
         INSERT INTO c VALUES (1,'x',10),(2,'y',20);";
    for db in [&reference, &ours_db] {
        sqlite3(db, seed);
    }

    let script = [
        // ON CONFLICT(id) sees both the stored row and `excluded`.
        "INSERT INTO p VALUES (1,'a2',5) ON CONFLICT(id) DO UPDATE SET v = excluded.v, n = p.n + excluded.n",
        "SELECT * FROM p ORDER BY id",
        // A bare ON CONFLICT catches any uniqueness violation.
        "INSERT INTO p VALUES (2,'b2',7) ON CONFLICT DO UPDATE SET v = excluded.v || '!'",
        "SELECT * FROM p ORDER BY id",
        // DO NOTHING leaves the existing row alone.
        "INSERT INTO p VALUES (3,'c',3) ON CONFLICT(id) DO NOTHING",
        "SELECT * FROM p ORDER BY id",
        "INSERT INTO p VALUES (3,'c2',4) ON CONFLICT(id) DO NOTHING",
        "SELECT * FROM p ORDER BY id",
        // A false DO UPDATE WHERE keeps the row unchanged.
        "INSERT INTO p VALUES (3,'c3',4) ON CONFLICT(id) DO UPDATE SET v='upd' WHERE excluded.n > 100",
        "SELECT * FROM p ORDER BY id",
        "INSERT INTO p VALUES (3,'c4',4) ON CONFLICT(id) DO UPDATE SET v='upd' WHERE excluded.n > 3",
        "SELECT * FROM p ORDER BY id",
        // Conflict target by unique column, then by rowid.
        "INSERT INTO c VALUES (3,'x',30) ON CONFLICT(b) DO UPDATE SET c = c.c + excluded.c",
        "SELECT * FROM c ORDER BY a",
        "INSERT INTO c VALUES (4,'y',40) ON CONFLICT DO UPDATE SET c = excluded.c",
        "SELECT * FROM c ORDER BY a",
        "INSERT INTO c VALUES (5,'z',50) ON CONFLICT(a) DO UPDATE SET b='zz'",
        "SELECT * FROM c ORDER BY a",
        // Conflict resolution algorithms.
        "INSERT OR IGNORE INTO c VALUES (1,'dup',99)",
        "SELECT * FROM c ORDER BY a",
        "INSERT OR REPLACE INTO c VALUES (1,'x',11)",
        "SELECT * FROM c ORDER BY a",
        // Triggers see OLD/NEW and UPDATE OF only fires for named columns.
        "UPDATE p SET n = n + 1 WHERE id = 1",
        "SELECT * FROM p ORDER BY id",
        "UPDATE p SET v = v || 'z' WHERE id = 1",
        "SELECT * FROM p ORDER BY id",
        "DELETE FROM p WHERE id = 2",
        "SELECT * FROM p ORDER BY id",
        "INSERT INTO p VALUES (2,'b',0)",
        "SELECT * FROM log ORDER BY id",
    ];

    let mut failures = Vec::new();
    for statement in script {
        let expected = sqlite3(&reference, statement);
        let actual = ours_rw(&ours_db, statement);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "statement: {statement}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "upsert/trigger differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn multi_column_in_subquery_is_rejected_without_rows() {
    let db = setup("multi_column_in");
    {
        let mut pager =
            Pager::open_or_create(&db).expect("failed to open the database for writing");
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 2)",
        )
        .expect("setup failed");
        assert!(
            executor::execute(&mut pager, "SELECT 1 IN (SELECT a, b FROM t WHERE 0)").is_err(),
            "a multi-column IN subquery must be rejected even when it returns no rows"
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn date_default_clause_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("date_default");
    sqlite3(
        &db,
        "CREATE TABLE dt(id INTEGER PRIMARY KEY, ts TEXT DEFAULT CURRENT_TIMESTAMP, d TEXT DEFAULT CURRENT_DATE);",
    );
    {
        let mut pager = Pager::open_rw(&db).expect("failed to open the database for writing");
        executor::execute(&mut pager, "INSERT INTO dt(id) VALUES (1)")
            .expect("insert with CURRENT_TIMESTAMP default failed");
        executor::execute(&mut pager, "INSERT INTO dt(id) VALUES (2)")
            .expect("insert with CURRENT_DATE default failed");
    }

    let mut failures = Vec::new();
    for query in [
        "SELECT typeof(ts), length(ts), typeof(d), length(d) FROM dt ORDER BY id",
        "SELECT substr(ts, 5, 1), substr(ts, 11, 1), substr(d, 5, 1) FROM dt ORDER BY id",
        "SELECT ts = d FROM dt ORDER BY id",
    ] {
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
        "date default differential mismatches:\n{}",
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

const CORRELATED_QUERIES: &[&str] = &[
    // Scope chain: inner wins, then falls through to enclosing scopes.
    "SELECT id, (SELECT id FROM inner_t WHERE inner_t.k = outer_t.g) FROM outer_t ORDER BY id",
    "SELECT id, (SELECT v FROM inner_t WHERE inner_t.id = outer_t.id) FROM outer_t ORDER BY id",
    "SELECT id, (SELECT outer_t.v FROM inner_t LIMIT 1) FROM outer_t ORDER BY id",
    "SELECT id, (SELECT v FROM inner_t LIMIT 1) FROM outer_t ORDER BY id",
    "SELECT id, (SELECT g FROM inner_t LIMIT 1) FROM outer_t ORDER BY id",
    // Scalar, EXISTS and IN results.
    "SELECT id, (SELECT count(*) FROM inner_t WHERE k = outer_t.g) FROM outer_t ORDER BY id",
    "SELECT id, EXISTS (SELECT 1 FROM inner_t WHERE k = outer_t.g) FROM outer_t ORDER BY id",
    "SELECT id, id IN (SELECT k FROM inner_t), id NOT IN (SELECT k FROM inner_t) FROM outer_t ORDER BY id",
    "SELECT (SELECT w FROM inner_t WHERE id = 99)",
    "SELECT (SELECT w FROM inner_t WHERE id = 1)",
    "SELECT (SELECT id FROM inner_t ORDER BY id DESC)",
    // Correlation in WHERE, SELECT, HAVING and ORDER BY.
    "SELECT id FROM outer_t WHERE EXISTS (SELECT 1 FROM inner_t WHERE k = outer_t.g) ORDER BY id",
    "SELECT id FROM outer_t WHERE id IN (SELECT k FROM inner_t WHERE w > outer_t.v) ORDER BY id",
    "SELECT g, count(*) FROM outer_t GROUP BY g HAVING count(*) > (SELECT count(*) FROM inner_t WHERE k = outer_t.g) ORDER BY g",
    "SELECT id FROM outer_t ORDER BY (SELECT count(*) FROM inner_t WHERE k = outer_t.g), id",
    // IN and NULL semantics.
    "SELECT 1 IN (SELECT NULL), 1 NOT IN (SELECT NULL)",
    "SELECT NULL IN (SELECT x FROM empty_t), NULL NOT IN (SELECT x FROM empty_t)",
    "SELECT 1 IN (SELECT k FROM inner_t), 2 IN (SELECT k FROM inner_t), 5 IN (SELECT k FROM inner_t)",
    "SELECT 5 NOT IN (SELECT k FROM inner_t)",
    "SELECT 10 IN (SELECT k FROM inner_t), NULL IN (SELECT k FROM inner_t)",
    // Multi-column IN.
    "SELECT (id, g) IN (SELECT id, k FROM inner_t) FROM outer_t ORDER BY id",
    "SELECT (id, g) NOT IN (SELECT id, k FROM inner_t) FROM outer_t ORDER BY id",
    "SELECT (1, 2) IN (SELECT id, k FROM inner_t WHERE 0)",
    "SELECT (1, NULL) IN (SELECT 1, 2)",
    "SELECT (1, 2) IN (SELECT 1, 2 UNION ALL SELECT 1, NULL)",
    "SELECT (1, 2) IN (SELECT 1, 2 UNION ALL SELECT 2, 3)",
    // Compound subqueries.
    "SELECT id FROM outer_t WHERE id IN (SELECT k FROM inner_t UNION SELECT id FROM inner_t) ORDER BY id",
    "SELECT (SELECT id FROM inner_t UNION SELECT id FROM outer_t ORDER BY 1 LIMIT 1)",
    "SELECT id, (SELECT max(x) FROM (SELECT id AS x FROM inner_t UNION ALL SELECT k FROM inner_t)) FROM outer_t ORDER BY id",
    // EXISTS honours its own LIMIT and OFFSET.
    "SELECT id, EXISTS (SELECT 1 FROM inner_t LIMIT 0) FROM outer_t ORDER BY id",
    "SELECT id, EXISTS (SELECT 1 FROM inner_t LIMIT 1 OFFSET 100) FROM outer_t ORDER BY id",
    "SELECT id, EXISTS (SELECT 1 FROM inner_t LIMIT -1 OFFSET 2) FROM outer_t ORDER BY id",
    // Laziness: short-circuiting never runs the subquery.
    "SELECT 1 OR (SELECT 1, 2)",
    "SELECT id FROM outer_t WHERE 0 AND (SELECT 1, 2) IS NULL ORDER BY id",
    "SELECT EXISTS (SELECT 1, 2 FROM inner_t)",
    "SELECT id FROM outer_t WHERE EXISTS (SELECT 1 FROM inner_t WHERE k = outer_t.g) OR 1 ORDER BY id",
    // Derived tables see the enclosing scope but not their siblings.
    "SELECT id, (SELECT d.n FROM (SELECT count(*) AS n FROM inner_t WHERE k = outer_t.g) d) FROM outer_t ORDER BY id",
];

#[test]
fn correlated_subqueries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("correlated");
    sqlite3(
        &db,
        "CREATE TABLE outer_t(id INTEGER, v TEXT, g INTEGER);\
         INSERT INTO outer_t VALUES (1,'a',10),(2,'b',10),(3,'c',20),(4,NULL,20);\
         CREATE TABLE inner_t(id INTEGER, k INTEGER, w TEXT);\
         INSERT INTO inner_t VALUES (1,10,'x'),(2,10,'y'),(3,20,'z'),(4,NULL,'n');\
         CREATE TABLE empty_t(x);",
    );

    let mut failures = Vec::new();
    for query in CORRELATED_QUERIES {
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
        "correlated differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn subqueries_are_lazy() {
    let db = setup("lazy");
    {
        let mut pager =
            Pager::open_or_create(&db).expect("failed to open the database for writing");
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);",
        )
        .expect("setup failed");
        let one = |pager: &mut Pager, sql: &str| {
            let result = executor::execute(pager, sql).expect("query failed");
            result.rows[0][0].clone()
        };
        // A multi-column subquery in a branch that is never taken must not
        // be executed.
        assert_eq!(
            one(&mut pager, "SELECT 1 OR (SELECT 1, 2)"),
            Value::Integer(1)
        );
        assert_eq!(
            one(
                &mut pager,
                "SELECT CASE WHEN 1 THEN 1 ELSE (SELECT 1, 2) END"
            ),
            Value::Integer(1)
        );
        // EXISTS ignores the subquery's columns.
        assert_eq!(
            one(&mut pager, "SELECT EXISTS (SELECT 1, 2 FROM t)"),
            Value::Integer(1)
        );
        // A WHERE clause that filters everything out never evaluates it.
        let rows = executor::execute(&mut pager, "SELECT a FROM t WHERE 0 AND (SELECT 1, 2)")
            .expect("query failed")
            .rows;
        assert_eq!(rows.len(), 0);
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn correlated_subquery_errors() {
    let db = setup("correlated_errors");
    {
        let mut pager =
            Pager::open_or_create(&db).expect("failed to open the database for writing");
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER, k INTEGER); INSERT INTO t VALUES (1, 2);\
             CREATE TABLE u(id INTEGER); INSERT INTO u VALUES (1);",
        )
        .expect("setup failed");
        let cases = [
            (
                "SELECT (SELECT id, k FROM t)",
                "sub-select returns 2 columns - expected 1",
            ),
            (
                "SELECT (SELECT id, k FROM t WHERE 0)",
                "sub-select returns 2 columns - expected 1",
            ),
            (
                "SELECT (id, k) IN (SELECT id FROM t) FROM t",
                "sub-select returns 1 columns - expected 2",
            ),
            ("SELECT (SELECT id FROM t, u)", "ambiguous column name"),
            ("SELECT (SELECT u.nope FROM u)", "no such column"),
            ("SELECT id FROM t LIMIT (SELECT id)", "no such column"),
        ];
        for (sql, expected) in cases {
            match executor::execute(&mut pager, sql) {
                Ok(result) => panic!("{sql} should fail, got {result:?}"),
                Err(error) => {
                    let message = error.to_string();
                    assert!(
                        message.contains(expected),
                        "{sql}: expected {expected:?}, got {message:?}"
                    );
                }
            }
        }
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
