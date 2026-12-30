//! Differential parity for non-indexed equality joins (the hash-join path in
//! `src/exec/query/join.rs`, commit 933160b) against the reference SQLite CLI
//! in `no rust/` (3.55.0).
//!
//! No indexes are created anywhere in this file, so every plain equality
//! join, `USING`, and `NATURAL` join on these tables exercises the hash-join
//! path. Additional ON conjuncts, expressions, explicit `COLLATE`, and rowid
//! terms exercise the nested-loop fallback.
//!
//! Each query compares both the reference CLI's exit status and its exact
//! stdout bytes with our engine's output. Fixtures are created by the
//! reference CLI and live under `/tmp/opencode`; each test removes its
//! directory on drop.

use std::fmt::Write as _;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

struct TempDb {
    path: PathBuf,
}

impl TempDb {
    fn new(name: &str) -> Self {
        let dir = Path::new("/tmp/opencode").join(format!(
            "rusty-hash-join-parity-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self {
            path: dir.join("parity.db"),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}

fn seed(db: &Path, sql: &str) {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed to seed {}: {}",
        db.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ours_output(db: &Path, sql: &str) -> rusty_sqlite::Result<String> {
    let mut pager = Pager::open(db)?;
    let result = executor::execute(&mut pager, sql)?;
    let mut output = String::new();
    for row in &result.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                output.push('|');
            }
            output.push_str(&value.to_cli_string());
        }
        output.push('\n');
    }
    Ok(output)
}

fn check_queries(db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let expected = Command::new(SQLITE3)
            .arg(db)
            .arg(query)
            .output()
            .expect("failed to run the reference sqlite3");
        let expected_stdout = String::from_utf8_lossy(&expected.stdout);
        match ours_output(db, query) {
            Ok(actual) => {
                if !expected.status.success() || actual.as_bytes() != expected.stdout.as_slice() {
                    failures.push(format!(
                        "query: {query}\n  expected: status={:?} stdout={expected_stdout:?} stderr={:?}\n  actual:   status=0 stdout={actual:?}",
                        expected.status.code(),
                        String::from_utf8_lossy(&expected.stderr)
                    ));
                }
            }
            Err(err) => {
                failures.push(format!(
                    "query: {query}\n  expected: status={:?} stdout={expected_stdout:?} stderr={:?}\n  actual:   error={err}",
                    expected.status.code(),
                    String::from_utf8_lossy(&expected.stderr)
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "differential mismatches ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn join_kinds_duplicates_nulls_and_empty_tables() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("kinds");
    seed(
        db.path(),
        "\
        CREATE TABLE l(id INTEGER, k INTEGER, kr REAL, v TEXT);\
        INSERT INTO l VALUES\
            (1, 1, 1.0, 'l1'),\
            (2, 1, 1.0, 'l2'),\
            (3, 2, 2.0, 'l3'),\
            (4, NULL, NULL, 'l4'),\
            (5, 9, 9.0, 'l5'),\
            (6, 1, 1.0, 'l6'),\
            (7, 0, 0.0, 'l7');\
        CREATE TABLE r(id INTEGER, k INTEGER, kr REAL, w TEXT);\
        INSERT INTO r VALUES\
            (10, 1, 1.0, 'r10'),\
            (11, 1, 1.0, 'r11'),\
            (12, 2, 2.0, 'r12'),\
            (13, NULL, NULL, 'r13'),\
            (14, 3, 3.0, 'r14'),\
            (15, 1, 1.0, 'r15'),\
            (16, 0, -0.0, 'r16');\
        CREATE TABLE empty_l(id INTEGER, k INTEGER);\
        CREATE TABLE empty_r(id INTEGER, k INTEGER);\
        CREATE TABLE empty_nat(k INTEGER, z TEXT);\
        CREATE TABLE null_l(id INTEGER, k INTEGER);\
        INSERT INTO null_l VALUES (1, NULL), (2, NULL);\
        CREATE TABLE null_r(id INTEGER, k INTEGER);\
        INSERT INTO null_r VALUES (10, NULL), (11, NULL);",
    );
    check_queries(
        db.path(),
        &[
            // INNER / LEFT / RIGHT / FULL, natural row order.
            "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l INNER JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l LEFT OUTER JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l RIGHT OUTER JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k",
            "SELECT l.id, r.id FROM l FULL OUTER JOIN r ON l.k = r.k",
            // Duplicate matches and multiple matches per key, ordered.
            "SELECT l.id, r.id, l.k FROM l JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            "SELECT l.id, r.id, l.k FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            "SELECT l.id, r.id, r.k FROM l RIGHT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            "SELECT l.id, r.id, l.k, r.k FROM l FULL JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            // Wildcard rows and null-extension of every column.
            "SELECT * FROM l JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            "SELECT * FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            "SELECT * FROM l RIGHT JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            "SELECT * FROM l FULL JOIN r ON l.k = r.k ORDER BY l.id, r.id",
            // NULL keys never match, including NULL against NULL.
            "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k WHERE l.k IS NULL OR r.k IS NULL",
            "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k WHERE l.id = 4",
            "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k WHERE r.id = 13",
            "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k WHERE l.id IS NULL OR r.id IS NULL ORDER BY l.id, r.id",
            "SELECT null_l.id, null_r.id FROM null_l JOIN null_r ON null_l.k = null_r.k",
            "SELECT null_l.id, null_r.id FROM null_l LEFT JOIN null_r ON null_l.k = null_r.k ORDER BY null_l.id",
            "SELECT null_l.id, null_r.id FROM null_l RIGHT JOIN null_r ON null_l.k = null_r.k ORDER BY null_r.id",
            "SELECT null_l.id, null_r.id FROM null_l FULL JOIN null_r ON null_l.k = null_r.k ORDER BY null_l.id, null_r.id",
            // Empty tables on either/both sides of every join kind.
            "SELECT empty_l.id, l.id FROM empty_l JOIN l ON empty_l.k = l.k",
            "SELECT l.id, empty_r.id FROM l JOIN empty_r ON l.k = empty_r.k",
            "SELECT empty_l.id, l.id FROM empty_l LEFT JOIN l ON empty_l.k = l.k",
            "SELECT empty_l.id, l.id FROM empty_l RIGHT JOIN l ON empty_l.k = l.k ORDER BY l.id",
            "SELECT l.id, empty_r.id FROM l LEFT JOIN empty_r ON l.k = empty_r.k ORDER BY l.id",
            "SELECT l.id, empty_r.id FROM l RIGHT JOIN empty_r ON l.k = empty_r.k",
            "SELECT l.id, empty_r.id FROM l FULL JOIN empty_r ON l.k = empty_r.k ORDER BY l.id",
            "SELECT empty_l.id, l.id FROM empty_l FULL JOIN l ON empty_l.k = l.k ORDER BY l.id",
            "SELECT count(*) FROM empty_l FULL JOIN empty_r ON empty_l.k = empty_r.k",
            "SELECT empty_l.id, l.id FROM empty_l RIGHT JOIN l USING(k) ORDER BY l.id",
            "SELECT l.id FROM empty_nat NATURAL RIGHT JOIN l ORDER BY l.id",
            "SELECT l.id FROM empty_nat NATURAL FULL JOIN l ORDER BY l.id",
        ],
    );
}

#[test]
fn composite_keys_using_and_natural_joins() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("composite");
    seed_composite_tables(&db);
    composite_on_and_using_queries(&db);
    composite_natural_and_collation_queries(&db);
}

fn seed_composite_tables(db: &TempDb) {
    seed(
        db.path(),
        "\
        CREATE TABLE ca(id INTEGER, k INTEGER, s TEXT, v TEXT);\
        INSERT INTO ca VALUES\
            (1, 1, 'a', 'ca1'),\
            (2, 1, 'a', 'ca2'),\
            (3, 1, 'b', 'ca3'),\
            (4, 2, 'a', 'ca4'),\
            (5, NULL, 'a', 'ca5'),\
            (6, 1, NULL, 'ca6'),\
            (7, 2, 'b', 'ca7');\
        CREATE TABLE cb(id INTEGER, k INTEGER, s TEXT, w TEXT);\
        INSERT INTO cb VALUES\
            (10, 1, 'a', 'cb10'),\
            (11, 1, 'a', 'cb11'),\
            (12, 1, 'b', 'cb12'),\
            (13, 2, 'a', 'cb13'),\
            (14, NULL, 'a', 'cb14'),\
            (15, 1, NULL, 'cb15'),\
            (16, 3, 'a', 'cb16');\
        CREATE TABLE na(aid INTEGER, k INTEGER, s TEXT, v TEXT);\
        INSERT INTO na VALUES\
            (1, 1, 'a', 'na1'),\
            (2, 1, 'a', 'na2'),\
            (3, 1, 'b', 'na3'),\
            (4, 2, 'a', 'na4'),\
            (5, NULL, 'a', 'na5'),\
            (6, 1, NULL, 'na6');\
        CREATE TABLE nb(bid INTEGER, k INTEGER, s TEXT, w TEXT);\
        INSERT INTO nb VALUES\
            (10, 1, 'a', 'nb10'),\
            (11, 1, 'a', 'nb11'),\
            (12, 1, 'b', 'nb12'),\
            (13, 2, 'a', 'nb13'),\
            (14, NULL, 'a', 'nb14'),\
            (15, 1, NULL, 'nb15'),\
            (16, 3, 'a', 'nb16');\
        CREATE TABLE cn_l(lid INTEGER, k TEXT COLLATE NOCASE, s TEXT, v TEXT);\
        INSERT INTO cn_l VALUES\
            (1, 'Ab', 'x', 'n1'),\
            (2, 'ab', 'X', 'n2'),\
            (3, 'AB', 'x', 'n3'),\
            (4, NULL, 'x', 'n4'),\
            (5, 'zz', NULL, 'n5');\
        CREATE TABLE cn_r(rid INTEGER, k TEXT, s TEXT COLLATE NOCASE, w TEXT);\
        INSERT INTO cn_r VALUES\
            (10, 'AB', 'X', 'm10'),\
            (11, 'ab', 'x', 'm11'),\
            (12, 'Ab', 'x', 'm12'),\
            (13, 'aa', 'x', 'm13'),\
            (14, 'zz', 'q', 'm14');",
    );
}

fn composite_on_and_using_queries(db: &TempDb) {
    check_queries(
        db.path(),
        &[
            // Composite equality keys through ON, every join kind.
            "SELECT ca.id, cb.id FROM ca JOIN cb ON ca.k = cb.k AND ca.s = cb.s",
            "SELECT ca.id, cb.id FROM ca LEFT JOIN cb ON ca.k = cb.k AND ca.s = cb.s",
            "SELECT ca.id, cb.id FROM ca RIGHT JOIN cb ON ca.k = cb.k AND ca.s = cb.s",
            "SELECT ca.id, cb.id FROM ca FULL JOIN cb ON ca.k = cb.k AND ca.s = cb.s",
            "SELECT ca.id, cb.id FROM ca JOIN cb ON ca.k = cb.k AND ca.s = cb.s ORDER BY ca.id, cb.id",
            "SELECT ca.id, cb.id FROM ca LEFT JOIN cb ON ca.k = cb.k AND ca.s = cb.s ORDER BY ca.id, cb.id",
            "SELECT ca.id, cb.id FROM ca RIGHT JOIN cb ON ca.k = cb.k AND ca.s = cb.s ORDER BY ca.id, cb.id",
            "SELECT ca.id, cb.id FROM ca FULL JOIN cb ON ca.k = cb.k AND ca.s = cb.s ORDER BY ca.id, cb.id",
            // Reversed conjunct order.
            "SELECT ca.id, cb.id FROM ca JOIN cb ON ca.s = cb.s AND ca.k = cb.k ORDER BY ca.id, cb.id",
            "SELECT ca.id, cb.id FROM ca FULL JOIN cb ON ca.s = cb.s AND ca.k = cb.k ORDER BY ca.id, cb.id",
            // NULL in either component never matches.
            "SELECT ca.id, cb.id FROM ca LEFT JOIN cb ON ca.k = cb.k AND ca.s = cb.s WHERE ca.k IS NULL OR ca.s IS NULL ORDER BY ca.id",
            "SELECT ca.id, cb.id FROM ca FULL JOIN cb ON ca.k = cb.k AND ca.s = cb.s WHERE ca.id IS NULL OR cb.id IS NULL ORDER BY ca.id, cb.id",
            // USING(k, s), all join kinds, natural and ordered.
            "SELECT ca.id, cb.id FROM ca JOIN cb USING(k, s)",
            "SELECT ca.id, cb.id FROM ca LEFT JOIN cb USING(k, s)",
            "SELECT ca.id, cb.id FROM ca RIGHT JOIN cb USING(k, s)",
            "SELECT ca.id, cb.id FROM ca FULL JOIN cb USING(k, s)",
            "SELECT k, s, ca.id, cb.id FROM ca FULL JOIN cb USING(k, s) ORDER BY k, s, ca.id, cb.id",
            "SELECT ca.id, cb.id FROM ca JOIN cb USING(s, k) ORDER BY ca.id, cb.id",
            "SELECT ca.id, cb.id FROM ca FULL JOIN cb USING(s, k) ORDER BY ca.id, cb.id",
        ],
    );
}

fn composite_natural_and_collation_queries(db: &TempDb) {
    check_queries(
        db.path(),
        &[
            // NATURAL JOIN merges all common columns (k, s).
            "SELECT na.aid, nb.bid FROM na NATURAL JOIN nb",
            "SELECT na.aid, nb.bid FROM na NATURAL LEFT JOIN nb",
            "SELECT na.aid, nb.bid FROM na NATURAL RIGHT JOIN nb",
            "SELECT na.aid, nb.bid FROM na NATURAL FULL JOIN nb",
            "SELECT na.aid, nb.bid FROM na NATURAL JOIN nb ORDER BY na.aid, nb.bid",
            "SELECT na.aid, nb.bid FROM na NATURAL FULL JOIN nb ORDER BY na.aid, nb.bid",
            // Collation resolution with composite keys: left k is NOCASE,
            // left s is BINARY.
            "SELECT cn_l.lid, cn_r.rid FROM cn_l JOIN cn_r ON cn_l.k = cn_r.k AND cn_l.s = cn_r.s ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l LEFT JOIN cn_r ON cn_l.k = cn_r.k AND cn_l.s = cn_r.s ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l FULL JOIN cn_r ON cn_l.k = cn_r.k AND cn_l.s = cn_r.s ORDER BY cn_l.lid, cn_r.rid",
            // Reversed operands: left k is BINARY, left s is NOCASE.
            "SELECT cn_l.lid, cn_r.rid FROM cn_l JOIN cn_r ON cn_r.k = cn_l.k AND cn_r.s = cn_l.s ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l LEFT JOIN cn_r ON cn_r.k = cn_l.k AND cn_r.s = cn_l.s ORDER BY cn_l.lid, cn_r.rid",
            // USING/NATURAL composite collations use the left table's rules.
            "SELECT cn_l.lid, cn_r.rid FROM cn_l JOIN cn_r USING(k, s) ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l LEFT JOIN cn_r USING(k, s) ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l RIGHT JOIN cn_r USING(k, s) ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l FULL JOIN cn_r USING(k, s) ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l JOIN cn_r USING(s, k) ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l JOIN cn_r USING(k, s) ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l NATURAL JOIN cn_r ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l NATURAL LEFT JOIN cn_r ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l NATURAL RIGHT JOIN cn_r ORDER BY cn_l.lid, cn_r.rid",
            "SELECT cn_l.lid, cn_r.rid FROM cn_l NATURAL FULL JOIN cn_r ORDER BY cn_l.lid, cn_r.rid",
        ],
    );
}

#[test]
fn affinity_mixed_numeric_and_blob_keys() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("affinity");
    seed_affinity_numeric_tables(&db);
    seed_affinity_text_blob_tables(&db);
    affinity_numeric_queries(&db);
    affinity_text_and_blob_queries(&db);
}

fn seed_affinity_numeric_tables(db: &TempDb) {
    seed(
        db.path(),
        "\
        CREATE TABLE ti(id INTEGER, k INTEGER);\
        INSERT INTO ti VALUES\
            (1, 0),\
            (2, 1),\
            (3, -1),\
            (4, 42),\
            (5, 9223372036854775807),\
            (6, -9223372036854775808),\
            (7, NULL),\
            (8, 9223372036854774784);\
        CREATE TABLE tr(id INTEGER, k REAL);\
        INSERT INTO tr VALUES\
            (10, 0.0),\
            (11, -0.0),\
            (12, 1.0),\
            (13, -1.0),\
            (14, 42.0),\
            (15, 2.5),\
            (16, NULL),\
            (17, 9223372036854775808.0),\
            (18, -9223372036854775808.0),\
            (19, 1e999),\
            (20, -1e999),\
            (21, 9223372036854774784.0);\
        CREATE TABLE tr2(id INTEGER, k REAL);\
        INSERT INTO tr2 VALUES\
            (30, 1e999),\
            (31, -1e999),\
            (32, 0.0),\
            (33, NULL);\
        ",
    );
}

fn seed_affinity_text_blob_tables(db: &TempDb) {
    seed(
        db.path(),
        "\
        CREATE TABLE tt(id INTEGER, k TEXT);\
        INSERT INTO tt VALUES\
            (1, '1'),\
            (2, '01'),\
            (3, '1.0'),\
            (4, ' 1 '),\
            (5, 'x'),\
            (6, ''),\
            (7, NULL),\
            (8, '42');\
        CREATE TABLE tn(id INTEGER, k NUMERIC);\
        INSERT INTO tn VALUES\
            (1, '1'),\
            (2, '1.0'),\
            (3, '01'),\
            (4, 'x'),\
            (5, 2.0),\
            (6, NULL),\
            (7, '2.50');\
        CREATE TABLE tt2(id INTEGER, k TEXT);\
        INSERT INTO tt2 VALUES\
            (10, '1'),\
            (11, '1.0'),\
            (12, '2'),\
            (13, '2.5'),\
            (14, 'x'),\
            (15, NULL);\
        CREATE TABLE tbl(id INTEGER, k BLOB);\
        INSERT INTO tbl VALUES\
            (1, X'31'),\
            (2, X'00'),\
            (3, X'61'),\
            (4, X''),\
            (5, NULL);\
        CREATE TABLE tbl2(id INTEGER, k BLOB);\
        INSERT INTO tbl2 VALUES\
            (10, X'31'),\
            (11, X'61'),\
            (12, X'00'),\
            (13, X'');\
        CREATE TABLE ttx(id INTEGER, k TEXT);\
        INSERT INTO ttx VALUES\
            (10, '1'),\
            (11, 'a'),\
            (12, ''),\
            (13, NULL),\
            (14, CAST(X'6100' AS TEXT));\
        CREATE TABLE tnone(id INTEGER, k);\
        INSERT INTO tnone VALUES\
            (1, '1'),\
            (2, 1),\
            (3, 1.0),\
            (4, NULL);",
    );
}

fn affinity_numeric_queries(db: &TempDb) {
    check_queries(
        db.path(),
        &[
            // Mixed INTEGER/REAL equality: 1 = 1.0, 0 = -0.0, boundaries, Inf.
            "SELECT ti.id, tr.id FROM ti JOIN tr ON ti.k = tr.k",
            "SELECT ti.id, tr.id FROM ti JOIN tr ON ti.k = tr.k ORDER BY ti.id, tr.id",
            "SELECT ti.id, tr.id FROM ti LEFT JOIN tr ON ti.k = tr.k ORDER BY ti.id, tr.id",
            "SELECT ti.id, tr.id FROM ti RIGHT JOIN tr ON ti.k = tr.k ORDER BY ti.id, tr.id",
            "SELECT ti.id, tr.id FROM ti FULL JOIN tr ON ti.k = tr.k ORDER BY ti.id, tr.id",
            "SELECT ti.id, tr.id FROM ti JOIN tr ON ti.k = tr.k WHERE ti.k = 0 ORDER BY ti.id, tr.id",
            "SELECT ti.id, tr.id FROM tr JOIN ti ON tr.k = ti.k ORDER BY ti.id, tr.id",
            "SELECT tr.id, tr2.id FROM tr JOIN tr2 ON tr.k = tr2.k ORDER BY tr.id, tr2.id",
            "SELECT tr.id, tr2.id FROM tr LEFT JOIN tr2 ON tr.k = tr2.k ORDER BY tr.id, tr2.id",
            "SELECT tr.id, tr2.id FROM tr FULL JOIN tr2 ON tr.k = tr2.k ORDER BY tr.id, tr2.id",
            // TEXT/INTEGER affinity conversions in both directions.
            "SELECT tt.id, ti.id FROM tt JOIN ti ON tt.k = ti.k ORDER BY tt.id, ti.id",
            "SELECT tt.id, ti.id FROM ti JOIN tt ON ti.k = tt.k ORDER BY tt.id, ti.id",
            "SELECT tt.id, ti.id FROM tt JOIN ti ON ti.k = tt.k ORDER BY tt.id, ti.id",
            "SELECT tt.id, ti.id FROM tt LEFT JOIN ti ON tt.k = ti.k ORDER BY tt.id, ti.id",
            "SELECT tt.id, ti.id FROM tt RIGHT JOIN ti ON tt.k = ti.k ORDER BY ti.id, tt.id",
            "SELECT tt.id, ti.id FROM tt FULL JOIN ti ON tt.k = ti.k ORDER BY tt.id, ti.id",
            "SELECT tt.id, ti.id FROM tt JOIN ti USING(k) ORDER BY tt.id, ti.id",
            "SELECT tt.id, ti.id FROM tt FULL JOIN ti USING(k) ORDER BY tt.id, ti.id",
            "SELECT tt.id, tt2.id FROM tt JOIN tt2 ON tt.k = tt2.k ORDER BY tt.id, tt2.id",
        ],
    );
}

fn affinity_text_and_blob_queries(db: &TempDb) {
    check_queries(
        db.path(),
        &[
            // NUMERIC/TEXT affinity conversions in both directions.
            "SELECT tn.id, tt2.id FROM tn JOIN tt2 ON tn.k = tt2.k ORDER BY tn.id, tt2.id",
            // Reversed table order: the NUMERIC conversion belongs to the TEXT column
            // even though that operand is written on the right of the equality.
            "SELECT tn.id, tt2.id FROM tt2 JOIN tn ON tn.k = tt2.k ORDER BY tn.id, tt2.id",
            "SELECT tn.id, tt2.id FROM tn LEFT JOIN tt2 ON tn.k = tt2.k ORDER BY tn.id, tt2.id",
            "SELECT tn.id, tt2.id FROM tn FULL JOIN tt2 ON tn.k = tt2.k ORDER BY tn.id, tt2.id",
            // BLOB keys never equal TEXT keys, and BLOB/BLOB equality is exact.
            "SELECT tbl.id, tt.id FROM tbl JOIN tt ON tbl.k = tt.k",
            "SELECT tbl.id, ttx.id FROM tbl JOIN ttx ON tbl.k = ttx.k",
            "SELECT tbl.id, tbl2.id FROM tbl JOIN tbl2 ON tbl.k = tbl2.k ORDER BY tbl.id, tbl2.id",
            "SELECT tbl.id, tbl2.id FROM tbl LEFT JOIN tbl2 ON tbl.k = tbl2.k ORDER BY tbl.id, tbl2.id",
            "SELECT tbl.id, tbl2.id FROM tbl FULL JOIN tbl2 ON tbl.k = tbl2.k ORDER BY tbl.id, tbl2.id",
            // A column with no declared type has BLOB affinity (no conversions).
            "SELECT tnone.id, ti.id FROM tnone JOIN ti ON tnone.k = ti.k ORDER BY tnone.id, ti.id",
            "SELECT tnone.id, ti.id FROM tnone LEFT JOIN ti ON tnone.k = ti.k ORDER BY tnone.id, ti.id",
            "SELECT tnone.id, ti.id FROM tnone FULL JOIN ti ON tnone.k = ti.k ORDER BY tnone.id, ti.id",
        ],
    );
}

#[test]
fn null_and_nan_like_keys_never_match() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("null-nan");
    seed(
        db.path(),
        "\
        CREATE TABLE nl(lid INTEGER, k REAL);\
        INSERT INTO nl VALUES\
            (1, NULL),\
            (2, 0.0),\
            (3, CAST('NaN' AS REAL)),\
            (4, 'NaN'),\
            (5, 0.0/0.0),\
            (6, 1.5),\
            (7, -0.0),\
            (8, 'nan');\
        CREATE TABLE nr(rid INTEGER, k REAL);\
        INSERT INTO nr VALUES\
            (10, NULL),\
            (11, 0.0),\
            (12, CAST('NaN' AS REAL)),\
            (13, 'nan'),\
            (14, 0.0/0.0),\
            (15, 1.5),\
            (16, -0.0);",
    );
    check_queries(
        db.path(),
        &[
            "SELECT quote(k), typeof(k), count(*) FROM nl GROUP BY k ORDER BY k, typeof(k)",
            "SELECT quote(k), typeof(k), count(*) FROM nr GROUP BY k ORDER BY k, typeof(k)",
            "SELECT nl.lid, nr.rid FROM nl JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl LEFT JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl RIGHT JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl FULL JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl JOIN nr ON nl.k = nr.k WHERE nl.k IS NULL OR nr.k IS NULL",
            "SELECT nl.lid, nr.rid FROM nl LEFT JOIN nr ON nl.k = nr.k WHERE nl.k IS NULL ORDER BY nl.lid",
            "SELECT nl.lid, nr.rid FROM nl RIGHT JOIN nr ON nl.k = nr.k WHERE nr.k IS NULL ORDER BY nr.rid",
            "SELECT nl.lid, nr.rid FROM nl FULL JOIN nr ON nl.k = nr.k WHERE nl.lid IS NULL OR nr.rid IS NULL ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl FULL JOIN nr USING(k) ORDER BY nl.lid, nr.rid",
        ],
    );
}

#[test]
fn collations_binary_nocase_and_rtrim() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("collations");
    seed(
        db.path(),
        "\
        CREATE TABLE bl(id INTEGER, k TEXT);\
        INSERT INTO bl VALUES\
            (1, 'Abc'), (2, 'abc'), (3, 'ABC'), (4, 'x'), (5, NULL),\
            (6, 'É'), (7, 'é'), (8, '');\
        CREATE TABLE br(id INTEGER, k TEXT COLLATE NOCASE);\
        INSERT INTO br VALUES\
            (10, 'ABC'), (11, 'abc'), (12, 'Abc'), (13, 'X'), (14, NULL),\
            (15, 'é'), (16, 'É'), (17, '');\
        CREATE TABLE nl(lid INTEGER, k TEXT COLLATE NOCASE);\
        INSERT INTO nl VALUES\
            (1, 'Abc'), (2, 'abc'), (3, 'ABC'), (4, 'x'), (5, NULL),\
            (6, 'É'), (7, 'é');\
        CREATE TABLE nr(rid INTEGER, k TEXT);\
        INSERT INTO nr VALUES\
            (10, 'ABC'), (11, 'abc'), (12, 'Abc'), (13, 'X'), (14, NULL),\
            (15, 'é'), (16, 'É');\
        CREATE TABLE rl(lid INTEGER, k TEXT COLLATE RTRIM);\
        INSERT INTO rl VALUES\
            (1, 'a'), (2, 'a '), (3, 'a  '), (4, 'a' || char(9)),\
            (5, 'b'), (6, NULL), (7, ' ');\
        CREATE TABLE rr(rid INTEGER, k TEXT);\
        INSERT INTO rr VALUES\
            (10, 'a'), (11, 'a '), (12, 'a   '), (13, 'a' || char(9)),\
            (14, 'b '), (15, NULL), (16, '');",
    );
    check_queries(
        db.path(),
        &[
            // Left BINARY vs right NOCASE: left BINARY wins.
            "SELECT bl.id, br.id FROM bl JOIN br ON bl.k = br.k",
            "SELECT bl.id, br.id FROM bl JOIN br ON bl.k = br.k ORDER BY bl.id, br.id",
            "SELECT bl.id, br.id FROM bl LEFT JOIN br ON bl.k = br.k ORDER BY bl.id, br.id",
            "SELECT bl.id, br.id FROM bl RIGHT JOIN br ON bl.k = br.k ORDER BY bl.id, br.id",
            "SELECT bl.id, br.id FROM bl FULL JOIN br ON bl.k = br.k ORDER BY bl.id, br.id",
            // Left NOCASE vs right BINARY: left NOCASE wins.
            "SELECT br.id, bl.id FROM br JOIN bl ON br.k = bl.k",
            "SELECT br.id, bl.id FROM br JOIN bl ON br.k = bl.k ORDER BY br.id, bl.id",
            "SELECT br.id, bl.id FROM br LEFT JOIN bl ON br.k = bl.k ORDER BY br.id, bl.id",
            "SELECT br.id, bl.id FROM br RIGHT JOIN bl ON br.k = bl.k ORDER BY br.id, bl.id",
            "SELECT br.id, bl.id FROM br FULL JOIN bl ON br.k = bl.k ORDER BY br.id, bl.id",
            // Declared NOCASE on the left column, BINARY on the right.
            "SELECT nl.lid, nr.rid FROM nl JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl LEFT JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl RIGHT JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl FULL JOIN nr ON nl.k = nr.k ORDER BY nl.lid, nr.rid",
            // Reverse operand order picks the right column's BINARY collation.
            "SELECT nr.rid, nl.lid FROM nr JOIN nl ON nr.k = nl.k ORDER BY nr.rid, nl.lid",
            "SELECT nr.rid, nl.lid FROM nr LEFT JOIN nl ON nr.k = nl.k ORDER BY nr.rid, nl.lid",
            // USING and NATURAL use the left table's column collation.
            "SELECT nl.lid, nr.rid FROM nl JOIN nr USING(k) ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl LEFT JOIN nr USING(k) ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl RIGHT JOIN nr USING(k) ORDER BY nl.lid, nr.rid",
            "SELECT nl.lid, nr.rid FROM nl FULL JOIN nr USING(k) ORDER BY nl.lid, nr.rid",
            "SELECT nr.rid, nl.lid FROM nr JOIN nl USING(k) ORDER BY nr.rid, nl.lid",
            "SELECT nl.lid, nr.rid FROM nl NATURAL JOIN nr ORDER BY nl.lid, nr.rid",
            "SELECT nr.rid, nl.lid FROM nr NATURAL JOIN nl ORDER BY nr.rid, nl.lid",
            // RTRIM: trailing spaces collapse, tabs do not.
            "SELECT rl.lid, rr.rid FROM rl JOIN rr ON rl.k = rr.k ORDER BY rl.lid, rr.rid",
            "SELECT rl.lid, rr.rid FROM rl LEFT JOIN rr ON rl.k = rr.k ORDER BY rl.lid, rr.rid",
            "SELECT rl.lid, rr.rid FROM rl RIGHT JOIN rr ON rl.k = rr.k ORDER BY rl.lid, rr.rid",
            "SELECT rl.lid, rr.rid FROM rl FULL JOIN rr ON rl.k = rr.k ORDER BY rl.lid, rr.rid",
            "SELECT rr.rid, rl.lid FROM rr JOIN rl ON rr.k = rl.k ORDER BY rr.rid, rl.lid",
            "SELECT rl.lid, rr.rid FROM rl JOIN rr USING(k) ORDER BY rl.lid, rr.rid",
            "SELECT rl.lid, rr.rid FROM rl FULL JOIN rr USING(k) ORDER BY rl.lid, rr.rid",
            "SELECT rl.lid, rr.rid FROM rl NATURAL JOIN rr ORDER BY rl.lid, rr.rid",
            "SELECT rl.lid, rr.rid FROM rl NATURAL FULL JOIN rr ORDER BY rl.lid, rr.rid",
        ],
    );
}

#[test]
fn fallback_on_conjuncts_expressions_and_rowid_joins() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("fallback");
    seed(
        db.path(),
        "\
        CREATE TABLE fl(id INTEGER, k INTEGER, t TEXT COLLATE NOCASE, a INTEGER, b TEXT);\
        INSERT INTO fl VALUES\
            (1, 1, 'Abc', 1, 'x'),\
            (2, 1, 'abc', 2, 'y'),\
            (3, 2, 'ABC', 1, 'x'),\
            (4, NULL, 'zzz', 2, 'z'),\
            (5, 3, 'abc', 3, 'x'),\
            (6, 0, 'X', 0, 'y'),\
            (7, 1, 'Abc', 1, 'z');\
        CREATE TABLE fr(id INTEGER, k INTEGER, t TEXT COLLATE NOCASE, a INTEGER, b TEXT);\
        INSERT INTO fr VALUES\
            (10, 1, 'ABC', 1, 'x'),\
            (11, 1, 'abc', 2, 'y'),\
            (12, 2, 'abc', 1, 'x'),\
            (13, NULL, 'qqq', 2, 'z'),\
            (14, 3, 'ABC', 3, 'x'),\
            (15, 4, 'Abc', 4, 'w'),\
            (16, 0, 'x', 0, 'y');\
        CREATE TABLE rp(id INTEGER PRIMARY KEY, k INTEGER, v TEXT);\
        INSERT INTO rp VALUES (1, 10, 'rp1'), (3, 30, 'rp3'), (7, 70, 'rp7');\
        CREATE TABLE rk(id INTEGER, k INTEGER, v TEXT);\
        INSERT INTO rk VALUES\
            (10, 1, 'rk10'), (20, 2, 'rk20'), (30, 3, 'rk30'),\
            (70, 7, 'rk70'), (5, 1, 'rk5');",
    );
    check_queries(
        db.path(),
        &[
            // Conjunction of equalities stays on the hash path.
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.b = fr.b ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl LEFT JOIN fr ON fl.k = fr.k AND fl.b = fr.b ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl FULL JOIN fr ON fl.k = fr.k AND fl.b = fr.b ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.t = fr.t ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.a = fr.a AND fl.b = fr.b ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.k = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fr.k = fl.k ORDER BY fl.id, fr.id",
            // Additional ON conjuncts force the nested-loop fallback.
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.a > fr.a ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl LEFT JOIN fr ON fl.k = fr.k AND fl.a > fr.a ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl RIGHT JOIN fr ON fl.k = fr.k AND fl.a > fr.a ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl FULL JOIN fr ON fl.k = fr.k AND fl.a > fr.a ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.b <> fr.b ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND (fl.b = fr.b OR fl.a = 3) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k OR fl.id = fr.id ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fr.k IS NOT NULL ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.id % 2 = fr.a % 2 ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl LEFT JOIN fr ON fl.k = fr.k AND fr.id > 10 ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl FULL JOIN fr ON fl.k = fr.k AND fl.a = fr.a ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k AND fl.t = fr.t COLLATE BINARY ORDER BY fl.id, fr.id",
            // Expressions on either side force the fallback.
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k + 0 = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl LEFT JOIN fr ON fl.k + 0 = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl RIGHT JOIN fr ON fl.k + 0 = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl FULL JOIN fr ON fl.k + 0 = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = fr.k * 1 ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON abs(fl.k) = abs(fr.k) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON coalesce(fl.k, 0) = coalesce(fr.k, -1) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON lower(fl.t) = lower(fr.t) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON +fl.k = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON CAST(fl.k AS TEXT) = CAST(fr.k AS TEXT) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.t || '' = fr.t ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON (fl.k) = (fr.k) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl JOIN fr ON fl.k = (SELECT max(fr2.k) FROM fr AS fr2) ORDER BY fl.id, fr.id",
            "SELECT fl.id, fr.id FROM fl LEFT JOIN fr ON fl.k = (SELECT max(fr2.k) FROM fr AS fr2) ORDER BY fl.id, fr.id",
            // Rowid joins fall back, through every rowid spelling and alias.
            "SELECT fl.id, rp.id, rp.v FROM fl JOIN rp ON fl.rowid = rp.rowid ORDER BY fl.id",
            "SELECT fl.id, rp.id, rp.v FROM fl JOIN rp ON fl._rowid_ = rp._rowid_ ORDER BY fl.id",
            "SELECT fl.id, rp.id, rp.v FROM fl JOIN rp ON fl.oid = rp.oid ORDER BY fl.id",
            "SELECT fl.id, rp.id, rp.v FROM fl JOIN rp ON fl.rowid = rp.id ORDER BY fl.id",
            "SELECT fl.id, rp.id, rp.v FROM fl JOIN rp ON rp.rowid = fl.rowid ORDER BY fl.id",
            "SELECT fl.id, rp.id, rp.v FROM fl LEFT JOIN rp ON fl.rowid = rp.rowid ORDER BY fl.id",
            "SELECT fl.id, rp.id, rp.v FROM fl RIGHT JOIN rp ON fl.rowid = rp.rowid ORDER BY fl.id, rp.id",
            "SELECT fl.id, rp.id, rp.v FROM fl FULL JOIN rp ON fl.rowid = rp.rowid ORDER BY fl.id, rp.id",
            "SELECT fl.id, rp.id, rp.v FROM fl FULL JOIN rp ON fl.rowid = rp.rowid",
            "SELECT fl.id, rp.id FROM fl JOIN rp ON fl.rowid = rp.id AND fl.k = rp.k ORDER BY fl.id",
            "SELECT fl.id, rk.id, rk.v FROM fl JOIN rk ON fl.rowid = rk.k ORDER BY fl.id, rk.id",
            "SELECT fl.id, rk.id, rk.v FROM fl LEFT JOIN rk ON fl.rowid = rk.k ORDER BY fl.id, rk.id",
            "SELECT fl.id, rk.id, rk.v FROM fl RIGHT JOIN rk ON fl.rowid = rk.k ORDER BY fl.id, rk.id",
            "SELECT fl.id, rk.id, rk.v FROM fl FULL JOIN rk ON fl.rowid = rk.k ORDER BY fl.id, rk.id",
            "SELECT fl.id, rk.id FROM fl JOIN rk ON fl.k = rk.rowid ORDER BY fl.id, rk.id",
            // Rowid projection and NULL extension.
            "SELECT fl.rowid, fr.rowid FROM fl LEFT JOIN fr ON fl.k = fr.k",
            "SELECT fl.rowid, fr.rowid FROM fl RIGHT JOIN fr ON fl.k = fr.k",
            "SELECT fl.rowid, fr.rowid FROM fl FULL JOIN fr ON fl.k = fr.k",
            "SELECT fl.rowid, fr.rowid FROM fl FULL JOIN fr ON fl.k = fr.k ORDER BY fl.id, fr.id",
            "SELECT fl.id, rp.rowid, rp._rowid_, rp.oid, rp.rowid IS NULL FROM fl FULL JOIN rp ON fl.k = rp.k ORDER BY fl.id, rp.id",
            "SELECT fl.id, fr.id, fl.rowid IS NULL, fr.rowid IS NULL FROM fl FULL JOIN fr ON fl.k = fr.k ORDER BY fl.id, fr.id",
        ],
    );
}

#[test]
fn multiway_where_group_aggregate_limit_offset() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("multiway");
    seed(
        db.path(),
        "\
        CREATE TABLE t1(id INTEGER, k INTEGER, v INTEGER);\
        INSERT INTO t1 VALUES\
            (1, 1, 10), (2, 1, 20), (3, 2, 30), (4, NULL, 40), (5, 3, 50), (6, 1, 60);\
        CREATE TABLE t2(id INTEGER, k INTEGER, v INTEGER);\
        INSERT INTO t2 VALUES\
            (10, 1, 100), (11, 1, 200), (12, 2, 300), (13, NULL, 400),\
            (14, 4, 500), (15, 1, 600);\
        CREATE TABLE t3(id INTEGER, k INTEGER, v INTEGER);\
        INSERT INTO t3 VALUES\
            (100, 1, 1000), (101, 2, 2000), (102, 1, 3000),\
            (103, NULL, 4000), (104, 5, 5000);",
    );
    check_queries(
        db.path(),
        &[
            // WHERE + GROUP BY + aggregates + HAVING + ORDER BY + LIMIT/OFFSET.
            "SELECT t1.k, count(*), sum(t1.v), sum(t2.v), min(t2.v), max(t2.v) FROM t1 JOIN t2 ON t1.k = t2.k GROUP BY t1.k ORDER BY t1.k",
            "SELECT t1.k, count(*), sum(t1.v), sum(t2.v), min(t2.v), max(t2.v) FROM t1 LEFT JOIN t2 ON t1.k = t2.k GROUP BY t1.k ORDER BY t1.k",
            "SELECT t1.k, count(*), sum(t1.v), sum(t2.v), min(t2.v), max(t2.v) FROM t1 RIGHT JOIN t2 ON t1.k = t2.k GROUP BY t1.k ORDER BY t1.k",
            "SELECT t1.k, count(*), count(t1.id), count(t2.id), sum(t1.v), sum(t2.v) FROM t1 FULL JOIN t2 ON t1.k = t2.k GROUP BY t1.k ORDER BY t1.k",
            "SELECT t1.id, t2.id FROM t1 LEFT JOIN t2 ON t1.k = t2.k WHERE t2.id IS NULL ORDER BY t1.id",
            "SELECT t1.id, t2.id FROM t1 FULL JOIN t2 ON t1.k = t2.k WHERE t1.id IS NULL OR t2.id IS NULL ORDER BY t1.id, t2.id",
            "SELECT t1.k, count(*) FROM t1 JOIN t2 ON t1.k = t2.k GROUP BY t1.k HAVING count(*) > 1 ORDER BY count(*) DESC, t1.k LIMIT 2 OFFSET 0",
            "SELECT t1.k, count(*) FROM t1 JOIN t2 ON t1.k = t2.k GROUP BY t1.k ORDER BY t1.k LIMIT 1 OFFSET 1",
            "SELECT t1.id, t2.id FROM t1 JOIN t2 ON t1.k = t2.k ORDER BY t1.id, t2.id LIMIT 3 OFFSET 2",
            "SELECT DISTINCT t1.k FROM t1 FULL JOIN t2 ON t1.k = t2.k ORDER BY t1.k LIMIT -1 OFFSET 1",
            "SELECT count(*) FROM t1 FULL JOIN t2 ON t1.k = t2.k",
            "SELECT group_concat(t2.id) FROM t1 JOIN t2 ON t1.k = t2.k GROUP BY t1.k ORDER BY t1.k",
            "SELECT t1.k, count(*), sum(t2.v) FROM t1 LEFT JOIN t2 ON t1.k = t2.k WHERE t1.k IS NOT NULL GROUP BY t1.k ORDER BY t1.k LIMIT 2 OFFSET 1",
            // Three-table INNER joins.
            "SELECT t1.id, t2.id, t3.id FROM t1 JOIN t2 ON t1.k = t2.k JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            "SELECT t1.id, t2.id, t3.id FROM t1 LEFT JOIN t2 ON t1.k = t2.k LEFT JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            "SELECT t1.id, t2.id, t3.id FROM t1 RIGHT JOIN t2 ON t1.k = t2.k RIGHT JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            "SELECT t1.id, t2.id, t3.id FROM t1 FULL JOIN t2 ON t1.k = t2.k FULL JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            "SELECT t1.id, t2.id, t3.id FROM t1 LEFT JOIN t2 ON t1.k = t2.k RIGHT JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            "SELECT t1.id, t2.id, t3.id FROM t1 RIGHT JOIN t2 ON t1.k = t2.k LEFT JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            "SELECT t1.id, t2.id, t3.id FROM t1 FULL JOIN t2 ON t1.k = t2.k JOIN t3 ON t2.k = t3.k ORDER BY t1.id, t2.id, t3.id",
            // Three-table USING/NATURAL joins.
            "SELECT k, t1.id, t2.id, t3.id FROM t1 JOIN t2 USING(k) JOIN t3 USING(k) ORDER BY 1, 2, 3, 4",
            "SELECT k, t1.id, t2.id, t3.id FROM t1 LEFT JOIN t2 USING(k) LEFT JOIN t3 USING(k) ORDER BY 1, 2, 3, 4",
            "SELECT k, t1.id, t2.id, t3.id FROM t1 RIGHT JOIN t2 USING(k) RIGHT JOIN t3 USING(k) ORDER BY 1, 2, 3, 4",
            "SELECT k, t1.id, t2.id, t3.id FROM t1 FULL JOIN t2 USING(k) FULL JOIN t3 USING(k) ORDER BY 1, 2, 3, 4",
            "SELECT t1.id, t2.id, t3.id FROM t1 NATURAL JOIN t2 NATURAL JOIN t3 ORDER BY 1, 2, 3",
            "SELECT t1.id, t2.id, t3.id FROM t1 NATURAL LEFT JOIN t2 NATURAL LEFT JOIN t3 ORDER BY 1, 2, 3",
            "SELECT t1.id, t2.id, t3.id FROM t1 NATURAL FULL JOIN t2 NATURAL FULL JOIN t3 ORDER BY 1, 2, 3",
            // Three-table aggregates with WHERE, LIMIT/OFFSET.
            "SELECT t1.k, count(*), sum(t3.v) FROM t1 LEFT JOIN t2 ON t1.k = t2.k LEFT JOIN t3 ON t2.k = t3.k WHERE t1.k IS NOT NULL GROUP BY t1.k ORDER BY t1.k LIMIT 5 OFFSET 0",
            "SELECT t1.k, count(t2.id), count(t3.id), sum(t2.v), sum(t3.v) FROM t1 FULL JOIN t2 ON t1.k = t2.k FULL JOIN t3 ON t2.k = t3.k GROUP BY t1.k ORDER BY t1.k LIMIT 3 OFFSET 1",
            "SELECT t1.id, t2.id, t3.id FROM t1 JOIN t2 ON t1.k = t2.k JOIN t3 ON t2.k = t3.k WHERE t3.v > 1000 ORDER BY t1.id LIMIT 5 OFFSET 1",
        ],
    );
}

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn range(&mut self, bound: u64) -> u64 {
        (self.next() >> 33) % bound
    }
}

fn generated_sql() -> String {
    let ks_pool = ["Alpha", "alpha", "BETA", "beta", "Gamma", "gamma", ""];
    let mut sql = String::new();
    sql.push_str(
        "CREATE TABLE gl(id INTEGER, k INTEGER, kr REAL, ks TEXT COLLATE NOCASE, d INTEGER, v INTEGER);\
         INSERT INTO gl VALUES ",
    );
    let mut rng = Lcg::new(0x0bad_f00d_cafe_1234);
    for i in 0..100u64 {
        if i > 0 {
            sql.push(',');
        }
        let k = if i % 11 == 5 {
            "NULL".to_owned()
        } else {
            (rng.range(9) as i64 - 4).to_string()
        };
        let kr = if i % 13 == 7 {
            "NULL".to_owned()
        } else {
            format!("{:.1}", (rng.range(13) as i64 - 6) as f64 / 2.0)
        };
        let ks = if i % 17 == 9 {
            "NULL".to_owned()
        } else {
            format!("'{}'", ks_pool[rng.range(ks_pool.len() as u64) as usize])
        };
        let d = rng.range(3);
        let v = rng.range(1000);
        sql.write_fmt(format_args!("({i},{k},{kr},{ks},{d},{v})"))
            .expect("write to String cannot fail");
    }
    sql.push(';');
    sql.push_str(
        "CREATE TABLE gr(id INTEGER, k INTEGER, kr REAL, ks TEXT COLLATE NOCASE, d INTEGER, w INTEGER);\
         INSERT INTO gr VALUES ",
    );
    let mut rng = Lcg::new(0x1357_9bdf_2468_ace0);
    for i in 0..100u64 {
        if i > 0 {
            sql.push(',');
        }
        let k = if i % 19 == 8 {
            "NULL".to_owned()
        } else {
            (rng.range(9) as i64 - 4).to_string()
        };
        let kr = if i % 23 == 11 {
            "NULL".to_owned()
        } else {
            format!("{:.1}", (rng.range(13) as i64 - 6) as f64 / 2.0)
        };
        let ks = if i % 13 == 4 {
            "NULL".to_owned()
        } else {
            format!("'{}'", ks_pool[rng.range(ks_pool.len() as u64) as usize])
        };
        let d = rng.range(3);
        let w = rng.range(1000);
        sql.write_fmt(format_args!("({i},{k},{kr},{ks},{d},{w})"))
            .expect("write to String cannot fail");
    }
    sql.push(';');
    sql.push_str(
        "CREATE TABLE g3(id INTEGER, k INTEGER, w INTEGER);\
         INSERT INTO g3 VALUES ",
    );
    let mut rng = Lcg::new(0xfeed_face_dead_beef);
    for i in 0..20u64 {
        if i > 0 {
            sql.push(',');
        }
        let k = if i % 7 == 3 {
            "NULL".to_owned()
        } else {
            (rng.range(9) as i64 - 4).to_string()
        };
        let w = rng.range(100);
        sql.write_fmt(format_args!("({},{k},{w})", i + 1000))
            .expect("write to String cannot fail");
    }
    sql.push(';');
    sql
}

#[test]
fn pseudo_random_generated_data_parity() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("generated");
    seed(db.path(), &generated_sql());
    check_queries(
        db.path(),
        &[
            // Natural order on 100-row tables with duplicates, NULLs, and blanks.
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.k = gr.k",
            "SELECT gl.id, gr.id FROM gl LEFT JOIN gr ON gl.k = gr.k",
            "SELECT gl.id, gr.id FROM gl RIGHT JOIN gr ON gl.k = gr.k",
            "SELECT gl.id, gr.id FROM gl FULL JOIN gr ON gl.k = gr.k",
            // Deterministic ordered outputs for all join kinds.
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.k = gr.k ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl LEFT JOIN gr ON gl.k = gr.k ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl RIGHT JOIN gr ON gl.k = gr.k ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl FULL JOIN gr ON gl.k = gr.k ORDER BY gl.id, gr.id",
            // Composite equality keys.
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.k = gr.k AND gl.d = gr.d ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl LEFT JOIN gr ON gl.k = gr.k AND gl.d = gr.d ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl RIGHT JOIN gr ON gl.d = gr.d AND gl.k = gr.k ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl FULL JOIN gr ON gl.k = gr.k AND gl.d = gr.d ORDER BY gl.id, gr.id",
            // Mixed INTEGER/REAL equality in both orientations.
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.k = gr.kr ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl LEFT JOIN gr ON gl.k = gr.kr ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.kr = gr.k ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl FULL JOIN gr ON gl.kr = gr.k ORDER BY gl.id, gr.id",
            // Declared NOCASE text keys and composite text keys.
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.ks = gr.ks ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl LEFT JOIN gr ON gl.ks = gr.ks ORDER BY gl.id, gr.id",
            "SELECT gl.id, gr.id FROM gl RIGHT JOIN gr ON gl.k = gr.k AND gl.ks = gr.ks ORDER BY gl.id, gr.id",
            "SELECT gl.ks, count(*), sum(gr.w) FROM gl LEFT JOIN gr ON gl.ks = gr.ks GROUP BY gl.ks ORDER BY gl.ks",
            "SELECT gl.ks, count(*) FROM gl FULL JOIN gr USING(ks) GROUP BY gl.ks ORDER BY gl.ks",
            "SELECT gl.k, gl.d, count(*) FROM gl FULL JOIN gr USING(k, d) GROUP BY gl.k, gl.d ORDER BY gl.k, gl.d",
            // GROUP BY / aggregates / WHERE / ORDER BY / LIMIT / OFFSET.
            "SELECT gl.k, count(*), sum(gl.v), sum(gr.w), min(gr.w), max(gr.w) FROM gl LEFT JOIN gr ON gl.k = gr.k GROUP BY gl.k ORDER BY gl.k",
            "SELECT gl.k, count(*), sum(gr.w) FROM gl RIGHT JOIN gr ON gl.k = gr.k GROUP BY gl.k ORDER BY gl.k",
            "SELECT gl.k, gr.k, count(*), coalesce(sum(gr.w), 0) FROM gl FULL JOIN gr ON gl.k = gr.k GROUP BY gl.k, gr.k ORDER BY gl.k, gr.k",
            "SELECT gl.d, count(*), total(gr.w) FROM gl JOIN gr ON gl.k = gr.k AND gl.d = gr.d GROUP BY gl.d ORDER BY gl.d",
            "SELECT gl.k, count(*) FROM gl LEFT JOIN gr ON gl.k = gr.k WHERE gr.id IS NULL GROUP BY gl.k ORDER BY gl.k LIMIT 10",
            "SELECT gl.id, gr.id FROM gl JOIN gr ON gl.k = gr.k ORDER BY gl.id, gr.id LIMIT 12 OFFSET 7",
            "SELECT DISTINCT gl.k FROM gl FULL JOIN gr ON gl.k = gr.k ORDER BY 1 LIMIT 5 OFFSET 1",
            // Three-table joins over generated data.
            "SELECT gl.id, gr.id, g3.id FROM gl JOIN gr ON gl.k = gr.k JOIN g3 ON gr.k = g3.k ORDER BY gl.id, gr.id, g3.id LIMIT 40",
            "SELECT gl.id, gr.id, g3.id FROM gl LEFT JOIN gr ON gl.k = gr.k LEFT JOIN g3 ON gr.k = g3.k ORDER BY gl.id, gr.id, g3.id LIMIT 40 OFFSET 10",
            "SELECT gl.id, gr.id, g3.id FROM gl FULL JOIN gr ON gl.k = gr.k FULL JOIN g3 ON gr.k = g3.k ORDER BY gl.id, gr.id, g3.id LIMIT 40 OFFSET 20",
            "SELECT gl.k, count(*), sum(g3.w) FROM gl LEFT JOIN gr ON gl.k = gr.k LEFT JOIN g3 ON gr.k = g3.k GROUP BY gl.k ORDER BY gl.k LIMIT 9 OFFSET 1",
            "SELECT count(*) FROM gl JOIN gr ON gl.k = gr.k JOIN g3 ON gr.k = g3.k",
        ],
    );
}

#[test]
fn nul_and_control_character_keys() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = TempDb::new("nul");
    seed(
        db.path(),
        "\
        CREATE TABLE nul_l(\
            lid INTEGER,\
            kb TEXT,\
            kn TEXT COLLATE NOCASE,\
            kr TEXT COLLATE RTRIM\
        );\
        INSERT INTO nul_l VALUES\
            (1, 'a' || char(0) || 'b', 'a' || char(0) || 'b', 'a' || char(0) || ' '),\
            (2, 'a' || char(0) || 'c', 'a' || char(0) || 'c', 'a' || char(0)),\
            (3, 'a' || char(0), 'A' || char(0), 'a'),\
            (4, 'a', 'a', 'a '),\
            (5, char(1) || 'x', char(1) || 'x', char(1)),\
            (6, char(9) || 'y', char(9) || 'y', char(9) || ' '),\
            (7, char(10) || 'z', char(10) || 'z', char(10)),\
            (8, char(13) || 'w', char(13) || 'w', char(13) || '  '),\
            (9, char(31) || 'q', char(31) || 'q', char(31)),\
            (10, char(127) || 'p', char(127) || 'p', char(127)),\
            (11, NULL, NULL, NULL);\
        CREATE TABLE nul_r(\
            rid INTEGER,\
            kb TEXT,\
            kn TEXT COLLATE NOCASE,\
            kr TEXT COLLATE RTRIM\
        );\
        INSERT INTO nul_r VALUES\
            (101, 'a' || char(0) || 'b', 'A' || char(0) || 'B', 'a' || char(0) || ' '),\
            (102, 'a' || char(0) || 'C', 'a' || char(0) || 'B', 'a' || char(0)),\
            (103, 'A' || char(0) || 'b', 'a' || char(0) || 'c', 'a'),\
            (104, 'a' || char(0), 'a' || char(0), 'a '),\
            (105, 'a', 'a', 'a'),\
            (106, char(1) || 'x', char(1) || 'X', char(1)),\
            (107, char(9) || 'y', char(9) || 'y', char(9) || '  '),\
            (108, char(10) || 'z', char(10) || 'z', char(10) || ' '),\
            (109, char(13) || 'w', char(13) || 'W', char(13)),\
            (110, char(31) || 'q', char(31) || 'q', char(31) || ' '),\
            (111, char(127) || 'p', char(127) || 'p', char(127)),\
            (112, NULL, NULL, NULL);",
    );
    check_queries(
        db.path(),
        &[
            // BINARY keys containing NUL and control characters.
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kb), hex(nul_r.kb) FROM nul_l JOIN nul_r ON nul_l.kb = nul_r.kb ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kb), hex(nul_r.kb) FROM nul_l LEFT JOIN nul_r ON nul_l.kb = nul_r.kb ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kb), hex(nul_r.kb) FROM nul_l RIGHT JOIN nul_r ON nul_l.kb = nul_r.kb ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kb), hex(nul_r.kb) FROM nul_l FULL JOIN nul_r ON nul_l.kb = nul_r.kb ORDER BY nul_l.lid, nul_r.rid",
            // NOCASE keys containing NUL and control characters.
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kn), hex(nul_r.kn) FROM nul_l JOIN nul_r ON nul_l.kn = nul_r.kn ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kn), hex(nul_r.kn) FROM nul_l LEFT JOIN nul_r ON nul_l.kn = nul_r.kn ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kn), hex(nul_r.kn) FROM nul_l FULL JOIN nul_r ON nul_l.kn = nul_r.kn ORDER BY nul_l.lid, nul_r.rid",
            // Mixed BINARY/NOCASE declared collations select the left operand's rule.
            "SELECT nul_l.lid, nul_r.rid FROM nul_l JOIN nul_r ON nul_l.kb = nul_r.kn ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid FROM nul_l JOIN nul_r ON nul_l.kn = nul_r.kb ORDER BY nul_l.lid, nul_r.rid",
            // RTRIM keys containing NUL, control characters, and trailing spaces.
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kr), hex(nul_r.kr) FROM nul_l JOIN nul_r ON nul_l.kr = nul_r.kr ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kr), hex(nul_r.kr) FROM nul_l LEFT JOIN nul_r ON nul_l.kr = nul_r.kr ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid, hex(nul_l.kr), hex(nul_r.kr) FROM nul_l FULL JOIN nul_r ON nul_l.kr = nul_r.kr ORDER BY nul_l.lid, nul_r.rid",
            // USING and NATURAL over NUL/control-character keys.
            "SELECT nul_l.lid, nul_r.rid FROM nul_l JOIN nul_r USING(kb) ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid FROM nul_l FULL JOIN nul_r USING(kn) ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid FROM nul_l LEFT JOIN nul_r USING(kr) ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid FROM nul_l NATURAL JOIN nul_r ORDER BY nul_l.lid, nul_r.rid",
            "SELECT nul_l.lid, nul_r.rid FROM nul_l NATURAL FULL JOIN nul_r ORDER BY nul_l.lid, nul_r.rid",
        ],
    );
}
