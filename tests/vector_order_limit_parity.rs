//! Differential parity tests for the vectorized `ORDER BY ... LIMIT/OFFSET`
//! path added in commit 76ace4c.
//!
//! The oracle is the reference SQLite CLI in `no rust/sqlite3` (3.55.0).
//! Each query is sent to both CLIs and the exact stdout bytes and process exit
//! status are compared.  The fixture is always created by the oracle so both
//! engines read the same database file.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = "no rust/sqlite3";
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn run_cli(program: &str, db: &Path, sql: &str) -> Output {
    let mut child = Command::new(program)
        .arg(db)
        // Keep the vector path enabled even when the caller's shell disables it.
        .env_remove("RUSTY_VECTOR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start {program}: {error}"));
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL to stdin");
    child.wait_with_output().expect("failed to wait for CLI")
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str, seed: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-vector-order-limit-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("fixture.db");
        let output = run_cli(SQLITE3, &db, seed);
        assert!(
            output.status.success(),
            "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self { dir, db }
    }

    fn db(&self) -> &Path {
        &self.db
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_parity(name: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql);
        let actual = run_cli(OURS, db, sql);
        let expected_code = expected.status.code();
        let actual_code = actual.status.code();
        if expected_code != actual_code || expected.stdout != actual.stdout {
            failures.push(format!(
                "{name}: mismatch for `{sql}`\n  oracle status: {:?}, stdout: {:?}\n  ours status:   {:?}, stdout: {:?}\n  oracle stderr: {:?}\n  ours stderr:   {:?}",
                expected_code,
                String::from_utf8_lossy(&expected.stdout),
                actual_code,
                String::from_utf8_lossy(&actual.stdout),
                String::from_utf8_lossy(&expected.stderr),
                String::from_utf8_lossy(&actual.stderr),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{name}: vector ORDER BY/LIMIT parity failures:\n{}",
        failures.join("\n")
    );
}

/// 1300 rows with nullable `g`/`v` and many duplicate key values.  The size is
/// above the 1024-row boundary used by the vector top-N heap.
const BIG_SEED: &str = "
CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, v INTEGER, s TEXT);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1300)
INSERT INTO t(id, g, v, s)
SELECT i * 2,
       CASE WHEN i % 9 = 0 THEN NULL ELSE (i * 3) % 7 END,
       CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 17) % 101 END,
       printf('row%03d', (i * 13) % 211)
FROM seq;
";

#[test]
fn plain_columns_aliases_ordinals_and_limit_edges() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new("plain", BIG_SEED);
    let db = fixture.db();
    assert_parity(
        "plain",
        db,
        &[
            // Plain columns, ASC/DESC, small heap windows.
            "SELECT id, g, v, s FROM t ORDER BY v LIMIT 5;\n",
            "SELECT id, g, v, s FROM t ORDER BY v ASC LIMIT 5 OFFSET 3;\n",
            "SELECT id, g, v, s FROM t ORDER BY v DESC LIMIT 5;\n",
            "SELECT id, g, v, s FROM t ORDER BY v DESC LIMIT 5 OFFSET 3;\n",
            "SELECT * FROM t ORDER BY v DESC LIMIT 4 OFFSET 2;\n",
            // Ordinals, including ordinals over a wildcard.
            "SELECT id, v FROM t ORDER BY 1 LIMIT 6;\n",
            "SELECT id, v FROM t ORDER BY 2 DESC LIMIT 6;\n",
            "SELECT id, g, v FROM t ORDER BY 3 ASC, 1 DESC LIMIT 7 OFFSET 4;\n",
            "SELECT id FROM t ORDER BY 1 DESC LIMIT 3;\n",
            "SELECT * FROM t ORDER BY 2 DESC LIMIT 4;\n",
            "SELECT t.* FROM t ORDER BY 2 DESC LIMIT 4 OFFSET 1;\n",
            // Output aliases, including an alias shadowing a real column.
            "SELECT v AS score, id AS ident FROM t ORDER BY score DESC LIMIT 5;\n",
            "SELECT v AS score, id FROM t ORDER BY score, id DESC LIMIT 5 OFFSET 2;\n",
            "SELECT s AS v, v AS s FROM t ORDER BY v LIMIT 5;\n",
            "SELECT v + 1 AS v FROM t ORDER BY v LIMIT 4;\n",
            // Qualified columns: table name, mixed case and a table alias.
            "SELECT t.id, t.v FROM t ORDER BY t.v DESC LIMIT 4;\n",
            "SELECT t.id, t.v FROM t ORDER BY T.V ASC LIMIT 4 OFFSET 2;\n",
            "SELECT x.id, x.v FROM t AS x ORDER BY x.v DESC LIMIT 4;\n",
            "SELECT x.id, x.v FROM t AS x ORDER BY x.v DESC, x.id LIMIT 4 OFFSET 2;\n",
            "SELECT id, v FROM t ORDER BY V DESC LIMIT 4;\n",
            // Multiple keys with mixed direction.
            "SELECT id, g, v FROM t ORDER BY g DESC, v ASC, id DESC LIMIT 8 OFFSET 5;\n",
            // LIMIT 0, negative LIMIT, OFFSET beyond rows, LIMIT x,y forms.
            "SELECT id, v FROM t ORDER BY v LIMIT 0;\n",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 0 OFFSET 100;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 0 OFFSET 5000;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT -1 OFFSET 1295;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT -2 OFFSET 1290;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 1301;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 5000;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 2, 4;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 1290, 20;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 9223372036854775807 OFFSET 1298;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 8192 OFFSET 10;\n",
            // WHERE filters still use the vector ORDER BY/LIMIT path.
            "SELECT id, v FROM t WHERE id > 1000 ORDER BY v DESC LIMIT 5;\n",
            "SELECT id, v FROM t WHERE v IS NOT NULL ORDER BY v LIMIT 8 OFFSET 5;\n",
            "SELECT id, v FROM t WHERE g = 2 ORDER BY v DESC LIMIT 5 OFFSET 1100;\n",
            "SELECT id, v FROM t WHERE id > 999999 ORDER BY v LIMIT 5;\n",
        ],
    );
}

#[test]
fn nulls_first_last_and_defaults() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new("nulls", BIG_SEED);
    let db = fixture.db();
    assert_parity(
        "nulls",
        db,
        &[
            // Default: ASC puts NULLs first, DESC puts NULLs last.
            "SELECT id, g, v FROM t ORDER BY v LIMIT 6;\n",
            "SELECT id, g, v FROM t ORDER BY v ASC LIMIT 6 OFFSET 5;\n",
            "SELECT id, g, v FROM t ORDER BY v DESC LIMIT 6;\n",
            "SELECT id, g, v FROM t ORDER BY v DESC LIMIT 6 OFFSET 5;\n",
            "SELECT id, g FROM t ORDER BY g DESC LIMIT 6;\n",
            // Explicit NULLS FIRST/LAST in both directions.
            "SELECT id, v FROM t ORDER BY v NULLS FIRST LIMIT 6;\n",
            "SELECT id, v FROM t ORDER BY v NULLS LAST LIMIT 6;\n",
            "SELECT id, v FROM t ORDER BY v DESC NULLS FIRST LIMIT 6;\n",
            "SELECT id, v FROM t ORDER BY v DESC NULLS LAST LIMIT 6;\n",
            "SELECT id, v FROM t ORDER BY v ASC NULLS FIRST LIMIT 4 OFFSET 12;\n",
            "SELECT id, v FROM t ORDER BY v ASC NULLS LAST LIMIT 4 OFFSET 12;\n",
            "SELECT id, v FROM t ORDER BY v DESC NULLS FIRST LIMIT 4 OFFSET 12;\n",
            "SELECT id, v FROM t ORDER BY v DESC NULLS LAST LIMIT 4 OFFSET 12;\n",
            // Explicit NULLS placement through the large-window path.
            "SELECT id, v FROM t ORDER BY v ASC NULLS LAST LIMIT 5 OFFSET 1100;\n",
            "SELECT id, v FROM t ORDER BY v DESC NULLS FIRST LIMIT 5 OFFSET 1100;\n",
            // Multiple keys, each with its own NULL placement and direction.
            "SELECT id, g, v FROM t ORDER BY g ASC NULLS FIRST, v DESC NULLS LAST, id LIMIT 7 OFFSET 3;\n",
            "SELECT id, g, v FROM t ORDER BY g ASC NULLS LAST, v DESC NULLS FIRST, id LIMIT 7 OFFSET 1100;\n",
            "SELECT id, g, v FROM t ORDER BY g DESC NULLS FIRST, v ASC NULLS LAST, id DESC LIMIT 7 OFFSET 1100;\n",
        ],
    );
}

#[test]
fn collations_binary_nocase_rtrim_and_explicit() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new(
        "collations",
        "
CREATE TABLE c(id INTEGER PRIMARY KEY, s TEXT COLLATE NOCASE, r TEXT COLLATE RTRIM, b TEXT COLLATE BINARY);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1100)
INSERT INTO c(id, s, r, b)
SELECT i,
       CASE WHEN i % 13 = 0 THEN NULL
            WHEN i % 3 = 0 THEN printf('Alpha%02d', i % 17)
            WHEN i % 3 = 1 THEN printf('alpha%02d', i % 17)
            ELSE printf('ALPHA%02d', i % 17) END,
       CASE WHEN i % 17 = 0 THEN NULL
            ELSE printf('r%02d', i % 11) || substr('   ', 1, i % 4) END,
       CASE WHEN i % 19 = 0 THEN NULL ELSE printf('B%02d', i % 13) END
FROM seq;
",
    );
    let db = fixture.db();
    assert_parity(
        "collations",
        db,
        &[
            // Schema-declared NOCASE.
            "SELECT id, s FROM c ORDER BY s LIMIT 6;\n",
            "SELECT id, s FROM c ORDER BY s DESC LIMIT 6 OFFSET 2;\n",
            "SELECT id, s FROM c ORDER BY s COLLATE NOCASE LIMIT 6;\n",
            "SELECT id, s FROM c ORDER BY s LIMIT 6 OFFSET 1090;\n",
            "SELECT id, s FROM c ORDER BY s DESC LIMIT 6 OFFSET 1090;\n",
            // Explicit BINARY overriding the declared NOCASE collation.
            "SELECT id, s FROM c ORDER BY s COLLATE BINARY LIMIT 6;\n",
            "SELECT id, s FROM c ORDER BY s COLLATE BINARY DESC LIMIT 6 OFFSET 2;\n",
            "SELECT id, s FROM c ORDER BY s COLLATE BINARY LIMIT 6 OFFSET 1090;\n",
            // Explicit RTRIM over a NOCASE column.
            "SELECT id, s FROM c ORDER BY s COLLATE RTRIM LIMIT 6;\n",
            // Schema-declared RTRIM.
            "SELECT id, r FROM c ORDER BY r LIMIT 6;\n",
            "SELECT id, r FROM c ORDER BY r DESC LIMIT 6 OFFSET 2;\n",
            "SELECT id, r FROM c ORDER BY r COLLATE RTRIM LIMIT 6;\n",
            "SELECT id, r FROM c ORDER BY r COLLATE BINARY LIMIT 6 OFFSET 1;\n",
            "SELECT id, r FROM c ORDER BY r LIMIT 6 OFFSET 1090;\n",
            // Schema-declared BINARY and explicit NOCASE.
            "SELECT id, b FROM c ORDER BY b LIMIT 6;\n",
            "SELECT id, b FROM c ORDER BY b COLLATE NOCASE DESC LIMIT 6;\n",
            "SELECT id, b FROM c ORDER BY b COLLATE BINARY LIMIT 6 OFFSET 1090;\n",
            // Mixed collations, directions and large offsets.
            "SELECT id, s, r, b FROM c ORDER BY s COLLATE NOCASE, r COLLATE RTRIM DESC, b COLLATE BINARY, id LIMIT 8 OFFSET 4;\n",
            "SELECT id, s, r, b FROM c ORDER BY s COLLATE BINARY DESC, r COLLATE NOCASE ASC, id DESC LIMIT 8 OFFSET 1090;\n",
            // Explicit COLLATE with a qualified column and explicit NULLS.
            "SELECT id, s FROM c ORDER BY c.s COLLATE BINARY DESC LIMIT 4;\n",
            "SELECT id, s FROM c ORDER BY s DESC NULLS LAST LIMIT 5 OFFSET 1095;\n",
            // Aliases and ordinals carrying explicit COLLATE clauses.
            "SELECT s AS name, id FROM c ORDER BY name COLLATE BINARY DESC LIMIT 6;\n",
            "SELECT id, s FROM c ORDER BY 2 COLLATE NOCASE DESC LIMIT 5;\n",
            // Collation name is case-insensitive; an unknown one is an error.
            "SELECT id, s FROM c ORDER BY s COLLATE nocase LIMIT 4;\n",
            "SELECT id FROM c ORDER BY s COLLATE NO_SUCH_COLLATION LIMIT 5;\n",
        ],
    );
}

#[test]
fn mixed_storage_classes_sort_order() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new(
        "mixed",
        "
CREATE TABLE mixed(id INTEGER PRIMARY KEY, m);
INSERT INTO mixed VALUES
 (1, 42), (2, 3.5), (3, 'apple'), (4, x'0102'), (5, NULL),
 (6, -7), (7, x'00'), (8, 'Z'), (9, 42.0), (10, 1e300),
 (11, ''), (12, x'ff00'), (13, 'é'), (14, -0.0), (15, '10'),
 (16, 10), (17, 'apple'), (18, x'61'), (19, 0.0000001), (20, 'Apple'),
 (21, NULL), (22, x'610062'), (23, '  space'), (24, 9007199254740993),
 (25, -1e300), (26, x''), (27, 'é'), (28, 0), (29, '0'), (30, 3.5),
 (31, x'610a7c62');
",
    );
    let db = fixture.db();
    assert_parity(
        "mixed",
        db,
        &[
            "SELECT id, m FROM mixed ORDER BY m LIMIT 12;\n",
            "SELECT id, m FROM mixed ORDER BY m DESC LIMIT 12;\n",
            "SELECT id, m FROM mixed ORDER BY m ASC LIMIT 10 OFFSET 5;\n",
            "SELECT id, m FROM mixed ORDER BY m DESC LIMIT 10 OFFSET 5;\n",
            "SELECT id, m FROM mixed ORDER BY m LIMIT -1;\n",
            "SELECT id, m FROM mixed ORDER BY m LIMIT -1 OFFSET 10;\n",
            // NULL placement combined with mixed storage classes.
            "SELECT id, m FROM mixed ORDER BY m NULLS FIRST LIMIT 8;\n",
            "SELECT id, m FROM mixed ORDER BY m NULLS LAST LIMIT 8;\n",
            "SELECT id, m FROM mixed ORDER BY m DESC NULLS FIRST LIMIT 8;\n",
            "SELECT id, m FROM mixed ORDER BY m DESC NULLS LAST LIMIT 8;\n",
            // Rendering the actual storage class and quoted value.
            "SELECT id, typeof(m), quote(m) FROM mixed ORDER BY m LIMIT 12;\n",
            // Collation only affects text values; mixed classes still sort.
            "SELECT id, m FROM mixed ORDER BY m COLLATE NOCASE LIMIT 12;\n",
            // Ties (42/42.0, duplicate text and 3.5) keep rowid order.
            "SELECT id, m FROM mixed ORDER BY m, id DESC LIMIT 15;\n",
            "SELECT id, m FROM mixed ORDER BY m DESC, id LIMIT 15 OFFSET 8;\n",
        ],
    );
}

#[test]
fn top_n_heap_and_large_window_selection() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new("window", BIG_SEED);
    let db = fixture.db();
    assert_parity(
        "window",
        db,
        &[
            // Small LIMIT/OFFSET sums use the bounded top-N heap.
            "SELECT id, v FROM t ORDER BY v LIMIT 1;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 2;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 50;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 1023;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 1024;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 20 OFFSET 1004;\n",
            // LIMIT + OFFSET just above the heap boundary selects a window.
            "SELECT id, v FROM t ORDER BY v LIMIT 1025;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 1100 OFFSET 0;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 2000;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 1100;\n",
            // Window with offset: many remaining rows, then few remaining rows.
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 20 OFFSET 1020;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 20 OFFSET 1280;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 1298;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 1299;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 1300;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 1 OFFSET 1100;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 1 OFFSET 1299;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 5 OFFSET 5000;\n",
            // Window selection with ties and multiple keys.
            "SELECT id, g, v FROM t ORDER BY g, id DESC LIMIT 5 OFFSET 1100;\n",
            "SELECT id, g, v FROM t ORDER BY g DESC, v ASC, id LIMIT 1025 OFFSET 0;\n",
            "SELECT id, v FROM t ORDER BY v DESC, id DESC LIMIT 1025;\n",
            // LIMIT/OFFSET edges through the window selector.
            "SELECT id, v FROM t ORDER BY v LIMIT 1025 OFFSET 5000;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 0 OFFSET 2000;\n",
            "SELECT id, v FROM t ORDER BY v LIMIT 9223372036854775807 OFFSET 0;\n",
        ],
    );
}

#[test]
fn tiny_table_limit_and_offset_edges() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new(
        "tiny",
        "
CREATE TABLE tiny(id INTEGER PRIMARY KEY, v INTEGER, s TEXT);
INSERT INTO tiny VALUES
 (1,5,'e'),(2,2,'b'),(3,8,'h'),(4,1,'a'),(5,5,'e2'),
 (6,3,'c'),(7,NULL,'n1'),(8,7,'g'),(9,2,'b2'),(10,4,'d'),
 (11,6,'f'),(12,NULL,'n2'),(13,1,'a2'),(14,9,'i'),(15,3,'c2'),
 (16,8,'h2'),(17,5,'e3'),(18,0,'z'),(19,4,'d2'),(20,6,'f2');
",
    );
    let db = fixture.db();
    assert_parity(
        "tiny",
        db,
        &[
            "SELECT id, v FROM tiny ORDER BY v LIMIT 0;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 0 OFFSET 5;\n",
            "SELECT id, v FROM tiny ORDER BY v DESC LIMIT 0;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT -1;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT -7;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT -1 OFFSET 5;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT -1 OFFSET 100;\n",
            // OFFSET equal to or past the row count, with small LIMIT (heap path).
            "SELECT id, v FROM tiny ORDER BY v LIMIT 5 OFFSET 20;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 5 OFFSET 21;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 5 OFFSET 100;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 3 OFFSET -4;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 100 OFFSET 0;\n",
            // LIMIT x, y syntax.
            "SELECT id, v FROM tiny ORDER BY v LIMIT 4, 5;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 0, 5;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 5, 0;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 100, 5;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT -1 OFFSET -3;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 9223372036854775807 OFFSET 15;\n",
            // Invalid LIMIT/OFFSET values must fail the same way.
            "SELECT id, v FROM tiny ORDER BY v LIMIT 'x';\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 5 OFFSET NULL;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT NULL;\n",
            "SELECT id, v FROM tiny ORDER BY v LIMIT 1 OFFSET 'x';\n",
        ],
    );
}

#[test]
fn fallback_rowid_expressions_distinct_window_aggregate_and_joins() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let fixture = Fixture::new(
        "fallback",
        "
CREATE TABLE q(id INTEGER PRIMARY KEY, g INTEGER, v INTEGER, s TEXT);
INSERT INTO q VALUES
 (1,1,10,'a'),(2,2,30,'b'),(3,1,20,'c'),(4,3,5,'d'),
 (5,2,40,'e'),(6,1,15,'f'),(7,3,25,'g'),(8,2,NULL,'h'),
 (9,1,5,'i'),(10,3,35,'j'),(11,2,10,'k'),(12,1,45,'l'),
 (13,3,15,'m'),(14,2,30,'n'),(15,1,NULL,'o'),(16,3,20,'p'),
 (17,2,5,'q'),(18,1,35,'r'),(19,3,40,'s'),(20,2,25,'t'),
 (21,1,30,'u'),(22,3,10,'v'),(23,2,45,'w'),(24,1,20,'x');
CREATE TABLE p(id INTEGER PRIMARY KEY, qid INTEGER, w INTEGER, label TEXT);
INSERT INTO p VALUES
 (101,1,70,'p1'),(102,2,60,'p2'),(103,3,50,'p3'),(104,4,40,'p4'),
 (105,1,90,'p5'),(106,5,20,'p6'),(107,6,10,'p7'),(108,7,80,'p8'),
 (109,2,30,'p9'),(110,3,45,'p10'),(111,4,55,'p11'),(112,8,65,'p12'),
 (113,1,15,'p13'),(114,9,85,'p14'),(115,10,25,'p15'),(116,11,35,'p16');
CREATE TABLE w(id INTEGER PRIMARY KEY, g INTEGER, v INTEGER) WITHOUT ROWID;
INSERT INTO w VALUES (1,1,10),(2,2,20),(3,3,30);
CREATE TABLE nc(id INTEGER PRIMARY KEY, s TEXT COLLATE NOCASE);
INSERT INTO nc(s) VALUES ('a'),('A'),('b'),('B'),('a '),('A '),('c'),(NULL),('beta'),('BETA');
",
    );
    let db = fixture.db();
    assert_parity(
        "fallback",
        db,
        &[
            // Unqualified and qualified rowid pseudo-columns (fallback).
            "SELECT id, v FROM q ORDER BY rowid LIMIT 4;\n",
            "SELECT id, v FROM q ORDER BY rowid DESC LIMIT 4 OFFSET 2;\n",
            "SELECT id, v FROM q ORDER BY _rowid_ LIMIT 4;\n",
            "SELECT id, v FROM q ORDER BY oid DESC LIMIT 4;\n",
            "SELECT rowid, v FROM q ORDER BY rowid LIMIT 4 OFFSET 3;\n",
            "SELECT id, v FROM q ORDER BY rowid, v DESC LIMIT 6;\n",
            "SELECT q.id, q.v FROM q ORDER BY q.rowid DESC LIMIT 4;\n",
            "SELECT x.id, x.v FROM q AS x ORDER BY x.rowid DESC LIMIT 4;\n",
            // WITHOUT ROWID table has no rowid pseudo-column.
            "SELECT id FROM w ORDER BY rowid LIMIT 2;\n",
            // Expressions in ORDER BY (fallback).
            "SELECT id, v FROM q ORDER BY -v LIMIT 4;\n",
            "SELECT id, v FROM q ORDER BY abs(v - 6) DESC LIMIT 4 OFFSET 2;\n",
            "SELECT id, v, s FROM q ORDER BY lower(s) DESC, id LIMIT 5;\n",
            "SELECT id, v FROM q ORDER BY (v % 5) DESC, id ASC LIMIT 4 OFFSET 1;\n",
            "SELECT id, v FROM q ORDER BY coalesce(v * 2, -1) LIMIT 4;\n",
            "SELECT id, v FROM q ORDER BY length(s) DESC, id LIMIT 5 OFFSET 3;\n",
            "SELECT id, v FROM q ORDER BY CASE WHEN v IS NULL THEN 1 ELSE 0 END, v LIMIT 5;\n",
            // Parenthesized plain column is still a plain vector key; arithmetic is not.
            "SELECT id, v FROM q ORDER BY (v) DESC LIMIT 4;\n",
            "SELECT id, v FROM q ORDER BY (v + 0) LIMIT 3;\n",
            "SELECT id, v FROM q ORDER BY 1 + 0 LIMIT 3;\n",
            "SELECT id, v FROM q ORDER BY 'constant' LIMIT 3;\n",
            "SELECT id FROM q ORDER BY count(*) LIMIT 1;\n",
            // DISTINCT (fallback).
            "SELECT DISTINCT g FROM q ORDER BY g LIMIT 4;\n",
            "SELECT DISTINCT g FROM q ORDER BY g DESC LIMIT 4 OFFSET 1;\n",
            "SELECT DISTINCT g, s FROM q ORDER BY g, s LIMIT 5 OFFSET 2;\n",
            "SELECT DISTINCT g % 3 AS m FROM q ORDER BY m DESC LIMIT 3;\n",
            "SELECT DISTINCT s FROM nc ORDER BY s LIMIT 4;\n",
            "SELECT DISTINCT s FROM nc ORDER BY s COLLATE BINARY LIMIT 5;\n",
            "SELECT DISTINCT g FROM q ORDER BY 1 DESC LIMIT 2;\n",
            // Window functions (fallback).
            "SELECT id, v, row_number() OVER (ORDER BY v) AS rn FROM q ORDER BY rn LIMIT 5;\n",
            "SELECT id, v, row_number() OVER (ORDER BY v) AS rn FROM q ORDER BY rn DESC LIMIT 5 OFFSET 2;\n",
            "SELECT id, g, rank() OVER (PARTITION BY g ORDER BY v DESC) AS rk FROM q ORDER BY g, rk LIMIT 7 OFFSET 1;\n",
            "SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running FROM q ORDER BY running DESC LIMIT 4 OFFSET 2;\n",
            // Aggregate queries (fallback).
            "SELECT g, count(*) AS n FROM q GROUP BY g ORDER BY n DESC, g LIMIT 3;\n",
            "SELECT g, sum(v) AS total FROM q GROUP BY g HAVING count(*) > 1 ORDER BY total DESC LIMIT 3 OFFSET 1;\n",
            "SELECT count(*), sum(v), avg(v), min(s), max(s) FROM q ORDER BY 1 LIMIT 1;\n",
            "SELECT count(*) FROM q ORDER BY 1 LIMIT 1 OFFSET 1;\n",
            "SELECT g, count(*) FROM q GROUP BY g ORDER BY 2 DESC, 1 LIMIT 2 OFFSET 1;\n",
            // Joins and derived tables (fallback).
            "SELECT q.id, p.id, p.w FROM q JOIN p ON p.qid = q.id ORDER BY p.w DESC LIMIT 5;\n",
            "SELECT q.id, p.id FROM q JOIN p ON p.qid = q.id ORDER BY q.v ASC, p.w DESC LIMIT 5 OFFSET 2;\n",
            "SELECT q.id, p.label FROM q LEFT JOIN p ON p.qid = q.id ORDER BY p.w DESC NULLS LAST, q.id LIMIT 6;\n",
            "SELECT x.id, y.id FROM q AS x JOIN q AS y ON y.g = x.g ORDER BY x.v DESC, y.id LIMIT 7 OFFSET 3;\n",
            "SELECT q.id, p.id FROM q, p WHERE p.qid = q.id ORDER BY p.w LIMIT 4;\n",
            "SELECT q.id, p.id FROM q JOIN p ON p.qid = q.id ORDER BY q.rowid DESC, p.rowid LIMIT 3;\n",
            "SELECT sub.id, sub.v FROM (SELECT id, v FROM q) AS sub ORDER BY sub.v DESC LIMIT 4 OFFSET 1;\n",
            // Errors that must match in exit status and stdout.
            "SELECT id FROM q ORDER BY missing LIMIT 1;\n",
            "SELECT id FROM q ORDER BY s COLLATE NOPE DESC LIMIT 2 OFFSET 1;\n",
            "SELECT id FROM q ORDER BY v LIMIT 'x';\n",
            "SELECT id FROM q ORDER BY v LIMIT 1 OFFSET 'x';\n",
            "SELECT id FROM q ORDER BY v LIMIT 1 OFFSET NULL;\n",
            "SELECT id FROM q ORDER BY 5 LIMIT 1;\n",
            "SELECT id FROM q ORDER BY 0 LIMIT 1;\n",
            "SELECT id FROM q JOIN p ORDER BY id LIMIT 1;\n",
        ],
    );
}
