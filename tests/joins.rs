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
        "sqlite3 failed: {}",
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
         CREATE VIEW rv AS SELECT id, k FROM r;",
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
];
