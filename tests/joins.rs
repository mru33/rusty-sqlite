//! Differential tests for RIGHT, FULL, NATURAL and USING joins against the
//! reference SQLite CLI in `no rust/`.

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
        "sqlite3 failed for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> rusty_sqlite::Result<String> {
    let mut pager = Pager::open(db)?;
    let result = executor::execute(&mut pager, sql)?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-joins-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("joins.db");
    let _ = fs::remove_file(&db);
    db
}

/// Runs every query against both engines and asserts they agree.
fn check_queries(db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(db, query);
        let actual = match ours(db, query) {
            Ok(actual) => actual,
            Err(err) => {
                failures.push(format!("query: {query}\n  ours errored: {err}"));
                continue;
            }
        };
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

fn seed(db: &Path) {
    sqlite3(
        db,
        "CREATE TABLE l(id INTEGER, k TEXT, v TEXT);\
         CREATE TABLE r(id INTEGER, k TEXT, w TEXT);\
         INSERT INTO l VALUES\
             (1, 'a', 'l1'), (2, 'b', 'l2'), (2, 'b', 'l2b'), (3, NULL, 'l3'), (4, 'd', 'l4');\
         INSERT INTO r VALUES\
             (10, 'b', 'r10'), (11, 'b', 'r11'), (12, 'c', 'r12'), (13, NULL, 'r13'), (14, 'e', 'r14');\
         CREATE TABLE ln(id INTEGER, k TEXT COLLATE NOCASE, v TEXT);\
         CREATE TABLE rn(id INTEGER, k TEXT, w TEXT);\
         INSERT INTO ln VALUES (1, 'Abc', 'n1'), (2, 'x', 'n2');\
         INSERT INTO rn VALUES (10, 'aBC', 'm1'), (11, 'X', 'm2'), (12, 'Qqq', 'm3');\
         CREATE TABLE t(id INTEGER, k TEXT, z TEXT);\
         INSERT INTO t VALUES (100, 'b', 't1'), (101, 'c', 't2'), (102, 'q', 't3');\
         CREATE TABLE dl(id INTEGER, k TEXT);\
         CREATE TABLE dr(id INTEGER, k TEXT);\
         INSERT INTO dl VALUES (1, 'z');\
         INSERT INTO dr VALUES (30, 'q'), (31, 'q'), (32, 'z');\
         CREATE TABLE m1(id INTEGER, k TEXT, a TEXT);\
         CREATE TABLE m2(id INTEGER, k TEXT, b TEXT);\
         INSERT INTO m1 VALUES (1, 'x', 'a1'), (2, 'y', 'a2'), (2, 'z', 'a3'), (3, NULL, 'a4');\
         INSERT INTO m2 VALUES (1, 'x', 'b1'), (2, 'y', 'b2'), (4, 'y', 'b4'), (5, NULL, 'b5');\
         CREATE TABLE el(id INTEGER, k TEXT);\
         CREATE TABLE er(id INTEGER, k TEXT);\
         CREATE VIEW lv AS SELECT id, k FROM l;\
         CREATE VIEW rv AS SELECT id, k FROM r;\
         CREATE TABLE at(id INTEGER, k TEXT);\
         CREATE TABLE an(id INTEGER, k INTEGER);\
         INSERT INTO at VALUES (1, '10'), (2, '20'), (3, 'x'), (4, NULL);\
         INSERT INTO an VALUES (10, 10), (20, 20), (30, 30), (40, NULL);\
         CREATE TABLE nt(id INTEGER, k NUMERIC);\
         INSERT INTO nt VALUES (1, '10'), (2, 'abc'), (3, 10.0), (4, NULL);\
         CREATE TABLE pl(id INTEGER PRIMARY KEY, k TEXT, v TEXT);\
         CREATE TABLE pr(id INTEGER PRIMARY KEY, k INTEGER, w TEXT);\
         CREATE INDEX pr_k ON pr(k);\
         CREATE TABLE pn(id INTEGER PRIMARY KEY, k TEXT COLLATE NOCASE);\
         CREATE INDEX pn_k ON pn(k);\
         CREATE TABLE pc(id INTEGER PRIMARY KEY, k TEXT);\
         CREATE INDEX pc_k ON pc(k);\
         CREATE TABLE pm(id INTEGER PRIMARY KEY, k TEXT COLLATE NOCASE);\
         CREATE TABLE pt(id INTEGER PRIMARY KEY, k TEXT);\
         INSERT INTO pl VALUES (1, '10', 'p1'), (2, '20', 'p2'), (3, NULL, 'p3'), (4, 'x', 'p4');\
         INSERT INTO pr VALUES (10, 10, 'r1'), (11, 20, 'r2'), (12, NULL, 'r3'), (13, 30, 'r4');\
         INSERT INTO pn VALUES (20, 'AbC'), (21, 'abc'), (22, 'Xyz'), (23, NULL);\
         INSERT INTO pc VALUES (30, '10'), (31, 'abc'), (32, 'x'), (33, NULL);\
         INSERT INTO pm VALUES (1, 'ABC'), (2, 'abc'), (3, 'xyz'), (4, NULL);\
         INSERT INTO pt VALUES (1, '10'), (2, '20'), (3, NULL), (4, 'abc');\
         CREATE TABLE a1(id INTEGER, x INTEGER, y TEXT);\
         CREATE TABLE a2(id INTEGER, x INTEGER, z TEXT);\
         CREATE TABLE a3(id INTEGER, x INTEGER, q TEXT);\
         INSERT INTO a1 VALUES (1, 10, 'y1');\
         INSERT INTO a2 VALUES (2, 20, 'z1');\
         INSERT INTO a3 VALUES (3, 10, 'q1'), (4, 20, 'q2'), (5, 30, 'q3');\
         CREATE TABLE rt(id INTEGER, k TEXT);\
         CREATE TABLE st(id INTEGER, k TEXT);\
         INSERT INTO rt VALUES (1, 'a'), (2, 'b');\
         INSERT INTO st VALUES (1, 'a'), (9, 'z');\
         CREATE TABLE oc1(k TEXT COLLATE NOCASE);\
         CREATE TABLE oc2(k TEXT);\
         INSERT INTO oc1 VALUES ('Xyz'), ('Mno');\
         INSERT INTO oc2 VALUES ('abc'), ('def');\
         CREATE TABLE bt(id INTEGER, k BLOB);\
         INSERT INTO bt VALUES (1, '10'), (2, X'3130'), (3, 10), (4, NULL), (5, 'x');\
         CREATE TABLE tp(id INTEGER PRIMARY KEY, k TEXT);\
         CREATE INDEX tp_k ON tp(k);\
         INSERT INTO tp VALUES (1, '10'), (2, '20'), (3, 'x'), (4, NULL);\
         CREATE TABLE wr(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;\
         INSERT INTO wr VALUES ('a', 'w1'), ('b', 'w2');",
    );
}

#[test]
fn joins_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("queries");
    seed(&db);
    let mut failures = Vec::new();

    for query in QUERIES {
        let expected = sqlite3(&db, query);
        let actual = match ours(&db, query) {
            Ok(actual) => actual,
            Err(err) => {
                failures.push(format!("query: {query}\n  ours errored: {err}"));
                continue;
            }
        };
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
fn join_errors_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("errors");
    seed(&db);

    for query in ERROR_QUERIES {
        let oracle = Command::new(SQLITE3).arg(&db).arg(query).output().unwrap();
        assert!(
            !oracle.status.success(),
            "oracle unexpectedly accepted {query}: {}",
            String::from_utf8_lossy(&oracle.stdout)
        );
        let ours = ours(&db, query);
        assert!(
            ours.is_err(),
            "our engine unexpectedly accepted {query}: {ours:?}"
        );
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn using_equality_applies_affinity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("using-affinity");
    seed(&db);
    check_queries(&db, USING_AFFINITY_QUERIES);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn index_probe_preserves_on_semantics() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("probe-on");
    seed(&db);
    check_queries(&db, PROBE_ON_QUERIES);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn using_ambiguity_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("using-ambiguity");
    seed(&db);

    for query in AMBIGUOUS_USING_QUERIES {
        let oracle = Command::new(SQLITE3).arg(&db).arg(query).output().unwrap();
        assert!(
            !oracle.status.success(),
            "oracle unexpectedly accepted {query}"
        );
        let stderr = String::from_utf8_lossy(&oracle.stderr);
        let expected = stderr
            .lines()
            .next()
            .and_then(|line| line.split_once(": "))
            .map(|(_, message)| message.trim())
            .unwrap_or_default()
            .to_owned();
        assert!(
            expected.contains("in USING()"),
            "unexpected oracle error for {query}: {stderr}"
        );
        let actual = ours(&db, query).unwrap_err();
        assert_eq!(actual.to_string(), expected, "query: {query}");
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

// The three tests below cover the remaining documented join gaps; each one
// compares against the oracle.

#[test]
fn right_using_metadata_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("right-using-metadata");
    seed(&db);
    check_queries(&db, RIGHT_USING_METADATA_QUERIES);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn null_extended_rowid_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("null-extended-rowid");
    seed(&db);
    check_queries(&db, NULL_EXTENDED_ROWID_QUERIES);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn order_by_ordinal_into_wildcard_collation_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("order-ordinal-collation");
    seed(&db);
    check_queries(&db, ORDER_ORDINAL_COLLATION_QUERIES);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
#[allow(clippy::too_many_lines)]
const QUERIES: &[&str] = &[
    // RIGHT JOIN ON: matched pairs in written order, then unmatched right rows.
    "SELECT * FROM l RIGHT JOIN r ON l.k = r.k",
    "SELECT * FROM l RIGHT OUTER JOIN r ON l.k = r.k ORDER BY r.id, l.id",
    "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k ORDER BY 2, 1",
    // FULL JOIN ON: left-major pairs, NULL-extended left rows in place, then
    // unmatched right rows.
    "SELECT * FROM l FULL JOIN r ON l.k = r.k",
    "SELECT * FROM l FULL OUTER JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k ORDER BY 2, 1",
    // ON controls NULL extension; WHERE can remove those rows.
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k WHERE r.id IS NULL",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k WHERE r.id IS NULL",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k WHERE l.id IS NULL",
    // NATURAL variants.
    "SELECT * FROM l NATURAL JOIN r",
    "SELECT * FROM l NATURAL LEFT JOIN r ORDER BY l.id, r.id",
    "SELECT * FROM l NATURAL RIGHT JOIN r ORDER BY r.id, l.id",
    "SELECT * FROM l NATURAL FULL JOIN r ORDER BY l.id, r.id",
    "SELECT * FROM l NATURAL CROSS JOIN r ORDER BY l.id, r.id",
    // USING merged value vs qualified columns.
    "SELECT * FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT k, l.k, r.k, l.id, r.id FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT * FROM l RIGHT JOIN r USING(k) ORDER BY r.id, l.id",
    "SELECT * FROM l FULL JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT k, l.k, r.k FROM l FULL JOIN r USING(k) ORDER BY l.id, r.id",
    // Chained USING with FULL coalesce.
    "SELECT * FROM l FULL JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    "SELECT k, l.k, r.k, t.k FROM l FULL JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    // Chained RIGHT keeps the newest right column.
    "SELECT * FROM l RIGHT JOIN r USING(k) RIGHT JOIN t USING(k) ORDER BY t.id, r.id, l.id",
    // Hidden columns stay out of * and unqualified lookup, qualified works.
    "SELECT r.k, k FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    // NOCASE merges use the left column's collation.
    "SELECT * FROM ln JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k, ln.k, rn.k FROM ln JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k FROM ln NATURAL JOIN rn",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k, ln.k, rn.k FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k = 'abc' FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k = 'abc' FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k = 'qqq' FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    // Duplicate unmatched right rows each appear once in the anti-pass.
    "SELECT * FROM dl RIGHT JOIN dr USING(k) ORDER BY dr.id",
    "SELECT * FROM dl FULL JOIN dr USING(k) ORDER BY dl.id, dr.id",
    "SELECT * FROM dl FULL JOIN dr ON dl.k = dr.k ORDER BY dl.id, dr.id",
    // Chained joins mix kinds without swapping the written table order.
    "SELECT * FROM l FULL JOIN r USING(k) LEFT JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l LEFT JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    // ORDER BY ordinals map through visible columns.
    "SELECT * FROM l FULL JOIN r USING(k) ORDER BY 1, 2, 3, 4",
    "SELECT * FROM l JOIN r USING(k) ORDER BY 2, 1",
    // Left-deep association.
    "SELECT l.id, r.id, t.id FROM l JOIN r USING(k) JOIN t USING(k) ORDER BY 1, 2, 3",
    "SELECT l.id, r.id, t.id FROM l LEFT JOIN r USING(k) LEFT JOIN t USING(k) ORDER BY 1, 2, 3",
    // CROSS and comma joins with ON behave like INNER.
    "SELECT * FROM l CROSS JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l, r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l CROSS JOIN r ORDER BY l.id, r.id LIMIT 5",
    // Plain and mixed joins.
    "SELECT * FROM l JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k RIGHT JOIN t ON r.k = t.k ORDER BY l.id, r.id, t.id",
    // Extended coverage: join kinds, USING/NATURAL variants, NULL extension, empty sides, multi-way mixes.
    "SELECT * FROM (SELECT * FROM l WHERE id > 1) d LEFT JOIN r USING(k) ORDER BY d.id, r.id",
    "SELECT * FROM (SELECT id, k FROM l) d JOIN r ON d.k = r.k ORDER BY d.id, r.id",
    "SELECT * FROM (SELECT k FROM l) u LEFT JOIN t USING(k) ORDER BY u.k, t.id",
    "SELECT * FROM el FULL JOIN er ON el.id = er.id",
    "SELECT * FROM el FULL JOIN l ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM el JOIN er USING(id)",
    "SELECT * FROM el JOIN l ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM el LEFT JOIN er USING(id)",
    "SELECT * FROM el LEFT JOIN l ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM el NATURAL FULL JOIN er",
    "SELECT * FROM el RIGHT JOIN l ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM l CROSS JOIN r JOIN t ON r.k = t.k ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l CROSS JOIN r ORDER BY l.id, r.id",
    "SELECT * FROM l CROSS JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT * FROM l FULL JOIN el ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k AND l.id IS NOT NULL ORDER BY l.id, r.id",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k LEFT JOIN t ON r.k = t.k ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k WHERE l.id IS NULL ORDER BY r.id",
    "SELECT * FROM l FULL JOIN r ON l.k = r.k WHERE r.id IS NULL ORDER BY l.id",
    "SELECT * FROM l FULL JOIN r USING(k) FULL JOIN t USING(k) ORDER BY 1, 2, 3, 4, 5, 6, 7",
    "SELECT * FROM l FULL JOIN r USING(k) RIGHT JOIN t USING(k) ORDER BY t.id, l.id, r.id",
    "SELECT * FROM l INNER JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l JOIN (SELECT k, count(*) c FROM r GROUP BY k) rc USING(k) ORDER BY l.id",
    "SELECT * FROM l JOIN r ON (l.k = r.k) = 1 ORDER BY l.id, r.id",
    "SELECT * FROM l JOIN r ON l.id + r.id = 12 ORDER BY l.id, r.id",
    "SELECT * FROM l JOIN r ON l.k = r.k AND l.id = 2 ORDER BY l.id, r.id",
    "SELECT * FROM l JOIN r ON l.k = r.k FULL JOIN t ON r.k = t.k ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l JOIN r ON l.k = r.k OR l.id = r.id ORDER BY l.id, r.id",
    "SELECT * FROM l JOIN r ON l.k = r.k WHERE l.id > 1 AND r.id < 12 ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN el ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM l LEFT JOIN r ON l.id = r.id + 8 ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k AND l.id > 1 ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k AND r.id > 10 ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k AND r.w LIKE 'r1%' ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k LEFT JOIN t ON r.k = t.k ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k LEFT JOIN t ON r.k = t.k WHERE t.id IS NULL ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k OR l.id = r.id ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k RIGHT JOIN t ON r.k = t.k ORDER BY t.id, l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k WHERE r.id IS NOT NULL ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT JOIN r ON l.k = r.k WHERE r.id IS NULL ORDER BY l.id",
    "SELECT * FROM l LEFT JOIN r USING(k) LEFT JOIN t USING(k) WHERE t.id IS NULL ORDER BY l.id, r.id",
    "SELECT * FROM l LEFT OUTER JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l NATURAL FULL JOIN r ORDER BY 1, 2, 3, 4",
    "SELECT * FROM l NATURAL JOIN r NATURAL JOIN t ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l NATURAL JOIN r ORDER BY l.id, r.id",
    "SELECT * FROM l NATURAL LEFT JOIN r NATURAL FULL JOIN t ORDER BY l.id, r.id, t.id",
    "SELECT * FROM l RIGHT JOIN el ON el.id = l.id ORDER BY l.id",
    "SELECT * FROM l RIGHT JOIN r ON l.k = r.k LEFT JOIN t ON r.k = t.k ORDER BY r.id, l.id, t.id",
    "SELECT * FROM l RIGHT JOIN r ON l.k = r.k ORDER BY r.id, l.id",
    "SELECT * FROM l RIGHT JOIN r ON l.k = r.k WHERE l.id IS NOT NULL ORDER BY r.id, l.id",
    "SELECT * FROM l RIGHT JOIN r ON l.k = r.k WHERE l.id IS NULL ORDER BY r.id",
    "SELECT * FROM l RIGHT JOIN r USING(k) FULL JOIN t USING(k) ORDER BY t.id, l.id, r.id",
    "SELECT * FROM l RIGHT JOIN r USING(k) ORDER BY 1, 2, 3, 4",
    "SELECT * FROM l, r ORDER BY l.id, r.id",
    "SELECT * FROM l, r WHERE l.k = r.k ORDER BY l.id, r.id",
    "SELECT * FROM l, r, t WHERE l.k = r.k AND r.k = t.k ORDER BY l.id, r.id, t.id",
    "SELECT * FROM ln FULL JOIN rn ON ln.k = rn.k ORDER BY ln.id, rn.id",
    "SELECT * FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT * FROM ln JOIN rn ON ln.k = rn.k ORDER BY ln.id, rn.id",
    "SELECT * FROM ln LEFT JOIN rn ON ln.k = rn.k ORDER BY ln.id, rn.id",
    "SELECT * FROM ln LEFT JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT * FROM ln NATURAL FULL JOIN rn ORDER BY ln.id, rn.id",
    "SELECT * FROM ln NATURAL JOIN rn ORDER BY ln.id, rn.id",
    "SELECT * FROM ln NATURAL LEFT JOIN rn ORDER BY ln.id, rn.id",
    "SELECT * FROM ln RIGHT JOIN rn ON ln.k = rn.k ORDER BY rn.id, ln.id",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id, ln.id",
    "SELECT * FROM lv FULL JOIN rv USING(k) ORDER BY lv.id, rv.id",
    "SELECT * FROM lv JOIN rv USING(k) ORDER BY lv.id, rv.id",
    "SELECT * FROM lv LEFT JOIN rv ON lv.k = rv.k ORDER BY lv.id, rv.id",
    "SELECT * FROM m1 FULL JOIN m2 USING(id, k) ORDER BY 1, 2, 3, 4",
    "SELECT * FROM m1 FULL JOIN m2 USING(id, k) ORDER BY m1.id, m2.id",
    "SELECT * FROM m1 JOIN m2 USING(id) ORDER BY m1.id, m1.k, m2.b",
    "SELECT * FROM m1 JOIN m2 USING(id, k) ORDER BY m1.id, m1.k, m2.b",
    "SELECT * FROM m1 JOIN m2 USING(k) ORDER BY m1.id, m1.k, m2.b",
    "SELECT * FROM m1 LEFT JOIN m2 USING(id, k) ORDER BY m1.id, m1.k, m2.b",
    "SELECT * FROM m1 NATURAL FULL JOIN m2 ORDER BY m1.id, m2.id",
    "SELECT * FROM m1 NATURAL JOIN m2 ORDER BY m1.id, m1.k, m2.b",
    "SELECT * FROM m1 NATURAL LEFT JOIN m2 ORDER BY m1.id, m1.k",
    "SELECT * FROM m1 RIGHT JOIN m2 USING(id, k) ORDER BY m2.id, m2.k, m1.a",
    "SELECT a.id, b.id FROM l a FULL JOIN l b ON a.id = b.id ORDER BY a.id, b.id",
    "SELECT a.id, b.id FROM l a JOIN l b ON a.k = b.k ORDER BY a.id, b.id",
    "SELECT a.id, b.id FROM l a LEFT JOIN l b ON a.k = b.k AND a.id < b.id ORDER BY a.id, b.id",
    "SELECT a.k, count(b.id) FROM l a LEFT JOIN l b ON a.k = b.k GROUP BY a.rowid ORDER BY a.rowid",
    "SELECT count(*) FROM el CROSS JOIN l",
    "SELECT dr.id, dl.id FROM dr FULL JOIN dl ON dr.k = dl.k ORDER BY dr.id, dl.id",
    "SELECT dr.id, dl.id FROM dr LEFT JOIN dl ON dr.k = dl.k ORDER BY dr.id",
    "SELECT dr.id, dl.id FROM dr RIGHT JOIN dl ON dr.k = dl.k ORDER BY dr.id",
    "SELECT id, k, m1.id, m2.id, m1.k, m2.k FROM m1 FULL JOIN m2 USING(id, k) ORDER BY m1.id, m2.id",
    "SELECT k = 'abc', ln.k = 'ABC', rn.k = 'abc' FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k = l.k, k = r.k FROM l FULL JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT k, l.k, r.k FROM l LEFT JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT k, l.k, r.k FROM l RIGHT JOIN r USING(k) ORDER BY r.id",
    "SELECT k, l.k, r.k, t.k FROM l FULL JOIN r USING(k) RIGHT JOIN t USING(k) ORDER BY t.id, l.id, r.id",
    "SELECT k, l.k, r.k, typeof(k) FROM l JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k ORDER BY r.id, l.id",
    "SELECT l.id, r.id, l.id IS NULL, r.id IS NULL FROM l FULL JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT l.id, r.id, l.v, r.w FROM l JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    "SELECT l.id, r.id, r.id IS NULL, coalesce(r.w, 'none'), coalesce(l.v, r.w, 'both') FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    // Merged-column metadata, chained USING and RIGHT/FULL output rules.
    "SELECT k = 'abc', ln.k = 'abc', rn.k = 'abc' FROM ln RIGHT JOIN rn USING(k) ORDER BY k, ln.id, rn.id",
    "SELECT typeof(k), typeof(ln.k), typeof(rn.k) FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k, typeof(k) FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k FROM ln RIGHT JOIN rn USING(k) WHERE k = 'abc' ORDER BY rn.id",
    "SELECT k, count(*) FROM ln RIGHT JOIN rn USING(k) GROUP BY k ORDER BY 1",
    "SELECT k || '' FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT * FROM ln NATURAL RIGHT JOIN rn ORDER BY rn.id",
    "SELECT k = 'abc', ln.k = 'abc', rn.k = 'abc' FROM ln NATURAL RIGHT JOIN rn ORDER BY rn.id",
    "SELECT k = 'abc', ln.k = 'abc', rn.k = 'abc' FROM ln RIGHT JOIN rn USING(k) FULL JOIN oc2 USING(k) ORDER BY ln.id, rn.id",
    "SELECT k = 'abc', ln.k = 'abc', rn.k = 'abc', oc2.k = 'abc' FROM ln RIGHT JOIN rn USING(k) LEFT JOIN oc2 USING(k) ORDER BY rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY 1",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY 1",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY k",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY 2",
    "SELECT k = 10, k = '10' FROM at RIGHT JOIN an USING(k) ORDER BY an.id",
    "SELECT k = 10, k = '10' FROM at FULL JOIN an USING(k) ORDER BY at.id, an.id",
    "SELECT k = 10, at.k = 10, an.k = 10 FROM at RIGHT JOIN an USING(k) ORDER BY an.id",
    "SELECT k = 10, at.k = 10, an.k = 10 FROM at FULL JOIN an USING(k) ORDER BY at.id, an.id",
    "SELECT k = 10, nt.k = 10, an.k = 10 FROM nt RIGHT JOIN an USING(k) ORDER BY an.id",
    "SELECT k = 10, nt.k = 10, an.k = 10 FROM nt FULL JOIN an USING(k) ORDER BY nt.id, an.id",
    "SELECT m1.id, m2.id, id, k FROM m1 RIGHT JOIN m2 USING(id, k) ORDER BY m2.id",
    "SELECT id, k, m1.id, m2.id, m1.k, m2.k FROM m1 RIGHT JOIN m2 USING(id, k) ORDER BY m2.id",
    "SELECT id, k, m1.id, m2.id, m1.k, m2.k FROM m1 FULL JOIN m2 USING(id, k) ORDER BY m1.id, m2.id",
    "SELECT m1.id, m2.id, k, m1.k, m2.k FROM m1 RIGHT JOIN m2 USING(id, k) RIGHT JOIN l USING(k) ORDER BY l.id",
    "SELECT m1.id, m2.id, k, m1.k, m2.k, l.k FROM m1 RIGHT JOIN m2 USING(id, k) FULL JOIN l USING(k) ORDER BY l.id, m2.id",
    "SELECT rt.rowid, st.rowid, rt.oid, st._rowid_ FROM rt FULL JOIN st ON rt.k = st.k ORDER BY rt.id, st.id",
    "SELECT st.rowid FROM rt RIGHT JOIN st ON rt.k = st.k ORDER BY st.id",
    "SELECT rt.rowid FROM rt LEFT JOIN st ON rt.k = st.k ORDER BY rt.id",
    "SELECT st.rowid = 1 FROM rt LEFT JOIN st ON rt.k = st.k ORDER BY rt.id",
    "SELECT st.rowid IS NULL FROM rt LEFT JOIN st ON rt.k = st.k ORDER BY rt.id",
    "SELECT l.rowid FROM l JOIN (SELECT * FROM r) d ON l.id = d.id ORDER BY l.id",
    "SELECT * FROM ln RIGHT JOIN rn ON ln.k = rn.k ORDER BY rn.id, ln.id",
    "SELECT * FROM ln LEFT JOIN rn ON ln.k = rn.k ORDER BY ln.id, rn.id",
    "SELECT * FROM ln FULL JOIN rn ON ln.k = rn.k ORDER BY ln.id, rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) WHERE ln.k = 'abc' ORDER BY rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) WHERE k = 'abc' ORDER BY rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY ln.k, rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.k, rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY k, rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY 1, rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY 2, rn.id",
    "SELECT k, ln.k, rn.k FROM ln RIGHT JOIN rn USING(k) ORDER BY 3, rn.id",
    "SELECT count(*), k FROM ln RIGHT JOIN rn USING(k) GROUP BY k ORDER BY 2",
    "SELECT k = 'ABC' FROM oc1 RIGHT JOIN oc2 USING(k) ORDER BY oc2.k",
    "SELECT k = 'ABC', oc1.k = 'ABC', oc2.k = 'ABC' FROM oc1 RIGHT JOIN oc2 USING(k) ORDER BY oc2.k",
    "SELECT k = 'ABC', oc1.k = 'ABC', oc2.k = 'ABC' FROM oc1 FULL JOIN oc2 USING(k) ORDER BY oc1.k, oc2.k",
    "SELECT * FROM oc1 RIGHT JOIN oc2 USING(k) ORDER BY 1",
    "SELECT * FROM oc1 FULL JOIN oc2 USING(k) ORDER BY 1 DESC",
    // Chained joins after RIGHT, merged metadata in ORDER BY/GROUP BY/IN,
    // rowid aliases and NULL extension.
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY 1",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY 2",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) ORDER BY 2 DESC",
    "SELECT k FROM ln RIGHT JOIN rn USING(k) ORDER BY k",
    "SELECT k FROM ln RIGHT JOIN rn USING(k) ORDER BY k DESC",
    "SELECT ln.id, rn.id, x.kk FROM ln RIGHT JOIN rn USING(k) JOIN (SELECT k AS kk FROM oc2) x ON k = x.kk ORDER BY rn.id",
    "SELECT ln.id, rn.id, x.kk FROM ln RIGHT JOIN rn USING(k) LEFT JOIN (SELECT k AS kk FROM oc2) x ON k = x.kk ORDER BY rn.id",
    "SELECT ln.id, rn.id, oc2.k FROM ln RIGHT JOIN rn USING(k) JOIN oc2 USING(k) ORDER BY rn.id",
    "SELECT ln.id, rn.id, oc2.k FROM ln RIGHT JOIN rn USING(k) NATURAL JOIN oc2 ORDER BY rn.id",
    "SELECT ln.id, rn.id, oc2.k FROM ln RIGHT JOIN rn USING(k) NATURAL LEFT JOIN oc2 ORDER BY rn.id",
    "SELECT ln.id, rn.id, oc2.k FROM ln FULL JOIN rn USING(k) RIGHT JOIN oc2 USING(k) ORDER BY oc2.k, rn.id",
    "SELECT ln.id, rn.id, oc2.k FROM ln LEFT JOIN rn USING(k) RIGHT JOIN oc2 USING(k) ORDER BY oc2.k, rn.id",
    "SELECT k, k IN ('abc', 'X') FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k, k IN ('abc', 'X') FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
    "SELECT k, k BETWEEN 'A' AND 'Z' FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k = 10, k = '10', k = 10.0 FROM at RIGHT JOIN an USING(k) ORDER BY an.id",
    "SELECT k = 10, k = '10', k = 10.0 FROM at FULL JOIN an USING(k) ORDER BY at.id, an.id",
    "SELECT k = 10, k = '10', k = 10.0 FROM nt RIGHT JOIN an USING(k) ORDER BY an.id",
    "SELECT k = 10, k = '10', k = 10.0 FROM nt FULL JOIN an USING(k) ORDER BY nt.id, an.id",
    "SELECT k FROM at RIGHT JOIN an USING(k) ORDER BY k",
    "SELECT k FROM nt RIGHT JOIN an USING(k) ORDER BY k",
    "SELECT ln.id, rn.id, m1.id, m2.id, ln.k, rn.k, m1.k, m2.k FROM ln RIGHT JOIN rn USING(k) RIGHT JOIN m1 ON m1.id = rn.id RIGHT JOIN m2 ON m2.id = m1.id ORDER BY m2.id",
    "SELECT ln.id, rn.id, m1.id, m2.id, ln.k, rn.k, m1.k, m2.k FROM ln RIGHT JOIN rn USING(k) FULL JOIN m1 ON m1.id = ln.id RIGHT JOIN m2 ON m2.id = m1.id ORDER BY m2.id",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) RIGHT JOIN oc2 USING(k) ORDER BY 1, 2",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) FULL JOIN oc2 USING(k) ORDER BY 1, 2",
    "SELECT * FROM ln RIGHT JOIN rn USING(k) FULL JOIN oc2 USING(k) ORDER BY oc2.k",
    "SELECT * FROM oc1 RIGHT JOIN oc2 USING(k) RIGHT JOIN ln USING(k) ORDER BY 1",
    "SELECT k = 'ABC', oc1.k = 'ABC', oc2.k = 'ABC', ln.k = 'ABC' FROM oc1 RIGHT JOIN oc2 USING(k) RIGHT JOIN ln USING(k) ORDER BY ln.id",
    "SELECT k = 'ABC', oc1.k = 'ABC', oc2.k = 'ABC', ln.k = 'ABC' FROM oc1 RIGHT JOIN oc2 USING(k) FULL JOIN ln USING(k) ORDER BY ln.id",
    "SELECT rt._rowid_, st.oid, rt.rowid, st.rowid FROM rt FULL JOIN st ON rt.k = st.k ORDER BY rt.id, st.id",
    "SELECT st._rowid_ FROM rt LEFT JOIN st ON rt.k = st.k ORDER BY rt.id",
    "SELECT st.oid IS NULL, st.rowid IS NULL FROM rt LEFT JOIN st ON rt.k = st.k ORDER BY rt.id",
    "SELECT rt.rowid = 1, st.rowid = 1 FROM rt FULL JOIN st ON rt.k = st.k ORDER BY rt.id, st.id",
    // BLOB (no-affinity) columns in USING/NATURAL and index probes.
    "SELECT * FROM bt JOIN at USING(k) ORDER BY bt.id, at.id",
    "SELECT * FROM bt JOIN at ON bt.k = at.k ORDER BY bt.id, at.id",
    "SELECT * FROM bt JOIN an USING(k) ORDER BY bt.id, an.id",
    "SELECT * FROM bt JOIN an ON bt.k = an.k ORDER BY bt.id, an.id",
    "SELECT * FROM bt LEFT JOIN at USING(k) ORDER BY bt.id, at.id",
    "SELECT * FROM bt RIGHT JOIN at USING(k) ORDER BY at.id, bt.id",
    "SELECT * FROM bt FULL JOIN at USING(k) ORDER BY bt.id, at.id",
    "SELECT * FROM bt NATURAL JOIN at ORDER BY bt.id, at.id",
    "SELECT * FROM bt NATURAL LEFT JOIN an ORDER BY bt.id, an.id",
    "SELECT bt.id, at.id, bt.k, at.k, bt.k = at.k FROM bt, at ORDER BY bt.id, at.id",
    "SELECT * FROM bt LEFT JOIN pr ON bt.k = pr.k ORDER BY bt.id, pr.id",
    "SELECT * FROM bt JOIN pr ON bt.k = pr.k ORDER BY bt.id, pr.id",
    "SELECT * FROM bt LEFT JOIN pn ON bt.k = pn.k ORDER BY bt.id, pn.id",
    "SELECT * FROM bt LEFT JOIN tp ON bt.k = tp.k ORDER BY bt.id, tp.id",
    "SELECT * FROM pl LEFT JOIN tp ON pl.k = tp.k ORDER BY pl.id, tp.id",
    "SELECT * FROM at LEFT JOIN tp ON at.k = tp.k ORDER BY at.id, tp.id",
    "SELECT * FROM an LEFT JOIN tp ON an.k = tp.k ORDER BY an.id, tp.id",
    "SELECT * FROM nt LEFT JOIN tp ON nt.k = tp.k ORDER BY nt.id, tp.id",
    "SELECT * FROM pm LEFT JOIN pn ON pm.k = pn.k ORDER BY pm.id, pn.id",
    "SELECT * FROM pt LEFT JOIN pn ON pt.k = pn.k ORDER BY pt.id, pn.id",
    "SELECT * FROM pt LEFT JOIN pc ON pt.k = pc.k ORDER BY pt.id, pc.id",
    "SELECT * FROM ln LEFT JOIN pn ON ln.k = pn.k ORDER BY ln.id, pn.id",
    "SELECT l.id, r.id, r.k IS NULL, l.k IS NULL FROM l FULL JOIN r USING(k) ORDER BY l.id, r.id",
    "SELECT l.id, r.id, t.id, coalesce(r.k, l.k), coalesce(t.k, r.k, l.k) FROM l FULL JOIN r USING(k) FULL JOIN t USING(k) ORDER BY l.id, r.id, t.id",
    "SELECT r.k, k, l.k FROM l JOIN r USING(k) ORDER BY l.id, r.id",
];

const ERROR_QUERIES: &[&str] = &[
    "SELECT * FROM l JOIN r USING(q)",
    "SELECT * FROM l NATURAL JOIN r ON l.k = r.k",
    "SELECT * FROM l NATURAL JOIN r USING(k)",
    "SELECT * FROM l JOIN r USING()",
    "SELECT * FROM l JOIN r USING(k) ON l.k = r.k",
    "SELECT * FROM a1 JOIN a2 ON 1 RIGHT JOIN a3 USING(x)",
    "SELECT * FROM a1 JOIN a2 ON 1 FULL JOIN a3 USING(x)",
    "SELECT * FROM a1 JOIN a2 ON 1 NATURAL RIGHT JOIN a3",
    "SELECT * FROM a1 JOIN a2 ON 1 NATURAL FULL JOIN a3",
    "SELECT wr.rowid FROM wr",
    "SELECT d.rowid FROM (SELECT 1 AS x) d",
    "SELECT rowid FROM rt LEFT JOIN st ON rt.k = st.k",
];

/// `USING`/`NATURAL` equality behaves like `left = right`: numeric affinity
/// wins, a text column converts a no-affinity operand, and NULL never matches.
const USING_AFFINITY_QUERIES: &[&str] = &[
    "SELECT * FROM at JOIN an USING(k) ORDER BY at.id, an.id",
    "SELECT * FROM at LEFT JOIN an USING(k) ORDER BY at.id, an.id",
    "SELECT * FROM at RIGHT JOIN an USING(k) ORDER BY an.id, at.id",
    "SELECT * FROM at FULL JOIN an USING(k) ORDER BY at.id, an.id",
    "SELECT * FROM at NATURAL JOIN an ORDER BY at.id, an.id",
    "SELECT * FROM at NATURAL LEFT JOIN an ORDER BY at.id, an.id",
    "SELECT * FROM at NATURAL FULL JOIN an ORDER BY at.id, an.id",
    "SELECT * FROM nt JOIN an USING(k) ORDER BY nt.id, an.id",
    "SELECT * FROM nt FULL JOIN an USING(k) ORDER BY nt.id, an.id",
    "SELECT at.k, an.k FROM at JOIN an ON at.k = an.k ORDER BY at.id, an.id",
    "SELECT at.k, an.k FROM at FULL JOIN an ON at.k = an.k ORDER BY at.id, an.id",
];

/// Queries whose join can probe an index (or an INTEGER PRIMARY KEY) on the
/// right side. They mix affinities, NULL keys, collations and a probe
/// expression that references the joined table.
const PROBE_ON_QUERIES: &[&str] = &[
    // TEXT key against an INTEGER index column: numeric affinity applies.
    "SELECT * FROM pt LEFT JOIN pr ON pt.k = pr.k ORDER BY pt.id, pr.id",
    "SELECT * FROM pt JOIN pr ON pt.k = pr.k ORDER BY pt.id, pr.id",
    "SELECT * FROM pt LEFT JOIN pr ON pr.k = pt.k ORDER BY pt.id, pr.id",
    // NULL keys never match, even against NULL index entries.
    "SELECT * FROM pt LEFT JOIN pr ON pt.k = pr.k ORDER BY pt.id, pr.id",
    "SELECT * FROM pt JOIN pr ON pt.k = pr.k ORDER BY pt.id, pr.id",
    // rowid probe: numeric affinity and integral reals.
    "SELECT * FROM pt LEFT JOIN pr ON pt.k = pr.id ORDER BY pt.id, pr.id",
    "SELECT * FROM pt LEFT JOIN pr ON pt.id = pr.id ORDER BY pt.id, pr.id",
    "SELECT * FROM pl LEFT JOIN pr ON pl.k = pr.k ORDER BY pl.id, pr.id",
    "SELECT * FROM pl LEFT JOIN pr ON pl.k + 0 = pr.id ORDER BY pl.id, pr.id",
    // A probe expression that references the joined table must not be
    // evaluated against the left rows alone.
    "SELECT * FROM pl JOIN pr ON pr.k * 1 = pr.k ORDER BY pl.id, pr.id",
    "SELECT * FROM pl JOIN pr ON pr.k = pr.k + pl.id ORDER BY pl.id, pr.id",
    // Collation: the index is only usable when it matches the comparison.
    "SELECT * FROM pm LEFT JOIN pn ON pm.k = pn.k ORDER BY pm.id, pn.id",
    "SELECT * FROM pm JOIN pn ON pn.k = pm.k ORDER BY pm.id, pn.id",
    "SELECT * FROM pt LEFT JOIN pn ON pt.k = pn.k ORDER BY pt.id, pn.id",
    "SELECT * FROM pl LEFT JOIN pc ON pl.k = pc.k ORDER BY pl.id, pc.id",
    // The USING probe path.
    "SELECT * FROM pt LEFT JOIN pr USING(k) ORDER BY pt.id, pr.id",
    "SELECT * FROM pt JOIN pr USING(k) ORDER BY pt.id, pr.id",
    "SELECT * FROM pm LEFT JOIN pn USING(k) ORDER BY pm.id, pn.id",
];

/// Names that appear twice on the left of a RIGHT/FULL join are ambiguous.
const AMBIGUOUS_USING_QUERIES: &[&str] = &[
    "SELECT * FROM a1 JOIN a2 ON 1 RIGHT JOIN a3 USING(x)",
    "SELECT * FROM a1 JOIN a2 ON 1 FULL JOIN a3 USING(x)",
    "SELECT * FROM a1 JOIN a2 ON 1 NATURAL RIGHT JOIN a3",
    "SELECT * FROM a1 JOIN a2 ON 1 NATURAL FULL JOIN a3",
];

/// A RIGHT join's merged column uses the right column's collation, while the
/// left column keeps its own.
const RIGHT_USING_METADATA_QUERIES: &[&str] = &[
    "SELECT k = 'abc', ln.k = 'abc', rn.k = 'abc' FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT typeof(k), typeof(ln.k), typeof(rn.k) FROM ln RIGHT JOIN rn USING(k) ORDER BY rn.id",
    "SELECT k = 'abc', ln.k = 'abc', rn.k = 'abc' FROM ln FULL JOIN rn USING(k) ORDER BY ln.id, rn.id",
];

/// A NULL-extended side still has a rowid: it reads as NULL, it is not an
/// unknown column.
const NULL_EXTENDED_ROWID_QUERIES: &[&str] = &[
    "SELECT rt.rowid, st.rowid FROM rt LEFT JOIN st ON rt.k = st.k ORDER BY rt.id",
    "SELECT rt.rowid, st.rowid FROM rt RIGHT JOIN st ON rt.k = st.k ORDER BY st.id",
    "SELECT rt.rowid, st.rowid FROM rt FULL JOIN st ON rt.k = st.k ORDER BY rt.id, st.id",
    "SELECT rt.rowid, st.rowid FROM rt LEFT JOIN st USING(k) ORDER BY rt.id",
];

/// An ORDER BY ordinal that points into `*` must sort the merged column with
/// the merged column's collation.
const ORDER_ORDINAL_COLLATION_QUERIES: &[&str] = &[
    "SELECT * FROM oc1 FULL JOIN oc2 USING(k) ORDER BY 1",
    "SELECT * FROM oc1 FULL JOIN oc2 USING(k) ORDER BY k",
    "SELECT * FROM oc1 FULL JOIN oc2 USING(k) ORDER BY 1 DESC",
    "SELECT * FROM ln FULL JOIN rn USING(k) ORDER BY 2",
    "SELECT * FROM ln LEFT JOIN rn USING(k) ORDER BY 2",
];
