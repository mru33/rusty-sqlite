//! Differential edge cases for rowid join probes.
//!
//! Every query is checked against the reference SQLite CLI in `no rust/`
//! (3.55.0). The fixture deliberately has out-of-order left keys, duplicate
//! keys, gaps, NULL/NaN keys, negative/zero rowids, rowid aliases and declared
//! `INTEGER PRIMARY KEY` columns named `rowid`, `_rowid_` and `oid`.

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
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-rowid-join-probe-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("probe.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(db.with_extension("db-wal"));
    let _ = fs::remove_file(db.with_extension("db-shm"));
    db
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

const SCHEMA: &str = "\
    CREATE TABLE l(
        id INTEGER PRIMARY KEY,
        k INTEGER,
        kr REAL,
        kt TEXT,
        va INTEGER,
        pad TEXT
    );\
    INSERT INTO l VALUES
        (1, 3, 3.0, '3', 3, 'L1'),
        (2, 1, 1.0, '1', 1, 'L2'),
        (3, 3, 3.0, '3', 9, 'L3'),
        (4, 7, 7.0, '7', 7, 'L4'),
        (5, NULL, NULL, NULL, 5, 'L5'),
        (6, -1, -1.0, '-1', 6, 'L6'),
        (7, 2, 2.0, '2', 2, 'L7'),
        (8, 2, CAST('NaN' AS REAL), 'NaN', 8, 'L8'),
        (9, 0, 0.0, '0', 9, 'L9'),
        (10, 2, 2.0, '2.0', 2, 'L10'),
        (11, 2.5, 2.5, '2.5', 11, 'L11'),
        (12, '5', 5.0, '5', 12, 'L12');\
    CREATE TABLE r(id INTEGER PRIMARY KEY, v TEXT);\
    INSERT INTO r VALUES
        (3, 'r3'),
        (-1, 'r-1'),
        (10, 'r10'),
        (0, 'r0'),
        (2, 'r2'),
        (5, 'r5'),
        (1, 'r1');\
    CREATE TABLE r_rowid(rowid INTEGER PRIMARY KEY, v TEXT);\
    INSERT INTO r_rowid VALUES (2, 'a2'), (1, 'a1'), (4, 'a4');\
    CREATE TABLE r_under(_rowid_ INTEGER PRIMARY KEY, v TEXT);\
    INSERT INTO r_under VALUES (2, 'b2'), (3, 'b3');\
    CREATE TABLE r_oid(oid INTEGER PRIMARY KEY, v TEXT);\
    INSERT INTO r_oid VALUES (1, 'c1'), (3, 'c3'), (5, 'c5');\
    CREATE TABLE l_shadow(rowid INTEGER, v TEXT);\
    INSERT INTO l_shadow VALUES (3, 's3'), (1, 's1'), (3, 's3b'), (NULL, 'sn');\
    CREATE TABLE lu(seq INTEGER PRIMARY KEY, id INTEGER, tag TEXT);\
    INSERT INTO lu(id, tag) VALUES
        (3, 'a'), (1, 'b'), (3, 'c'), (NULL, 'd'),
        (2, 'e'), (10, 'f'), (4, 'g');\
    CREATE TABLE ln(id INTEGER, v TEXT, tag TEXT);\
    INSERT INTO ln VALUES
        (1, 'r1', 'x'), (2, 'other', 'y'), (5, 'r5', 'z'), (NULL, 'r0', 'w');\
    CREATE TABLE rn(id INTEGER PRIMARY KEY, v TEXT, extra TEXT);\
    INSERT INTO rn VALUES
        (1, 'r1', 'e1'), (2, 'r2', 'e2'), (5, 'r5', 'e5');";

fn setup_fixture(name: &str) -> PathBuf {
    let db = setup(name);
    sqlite3(&db, SCHEMA);
    db
}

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

#[test]
fn rowid_probe_join_kinds_and_key_shapes() {
    if !oracle_available() {
        return;
    }
    let db = setup_fixture("kinds");
    check_queries(
        &db,
        &[
            // INNER/LEFT/plain joins use the probe-safe path; RIGHT/FULL must
            // still agree even though they take the nested-loop path.
            "SELECT l.id, l.k, r.v FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.id, l.k, r.v FROM l INNER JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.id, l.k, r.v FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.id, l.k, r.v FROM l RIGHT JOIN r ON l.k = r.id ORDER BY r.id, l.id",
            "SELECT l.id, l.k, r.v FROM l FULL JOIN r ON l.k = r.id ORDER BY l.id IS NULL, l.id, r.id",
            // Right table on the left-hand side of the equality.
            "SELECT l.id, r.v FROM l JOIN r ON r.id = l.k ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON r.id = l.k ORDER BY l.id",
            // Reversed table order (the right table is not the rowid probe).
            "SELECT r.id, l.id FROM r JOIN l ON r.id = l.k ORDER BY r.id, l.id",
            "SELECT r.id, l.id FROM r LEFT JOIN l ON r.id = l.k ORDER BY r.id, l.id",
            // Duplicate keys, gaps, and out-of-order left keys.
            "SELECT l.k, r.v FROM l JOIN r ON l.k = r.id ORDER BY l.k, l.id",
            "SELECT l.k, r.v FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.k, r.id FROM l RIGHT JOIN r ON l.k = r.id ORDER BY r.id, l.id",
            // REAL key with NULL/NaN-ish values.
            "SELECT l.id, l.kr, r.v FROM l JOIN r ON l.kr = r.id ORDER BY l.id",
            "SELECT l.id, l.kr, r.v FROM l LEFT JOIN r ON l.kr = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON CAST('NaN' AS REAL) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON 0.0/0.0 = r.id ORDER BY l.id",
            // TEXT key with numeric strings and non-numeric strings.
            "SELECT l.id, l.kt, r.v FROM l JOIN r ON l.kt = r.id ORDER BY l.id",
            "SELECT l.id, l.kt, r.v FROM l LEFT JOIN r ON l.kt = r.id ORDER BY l.id",
            // NULL key never matches, even in LEFT/FULL joins.
            "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.id WHERE l.k IS NULL ORDER BY l.id",
            "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k IS r.id ORDER BY l.id",
            "SELECT l.id, r.id FROM l FULL JOIN r ON l.k IS r.id ORDER BY l.id, r.id",
            // Additional WHERE predicates around the probe.
            "SELECT l.id, r.v FROM l JOIN r ON l.k = r.id WHERE r.id = 2 ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.k = r.id WHERE l.k = 2 ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.k = r.id WHERE r.id IS NULL ORDER BY l.id",
            // rowid aliases on the left key.
            "SELECT l.id, r.v FROM l JOIN r ON l.rowid = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l._rowid_ = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.oid = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.rowid = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l._rowid_ = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.oid = r.id ORDER BY l.id",
            // Right-side rowid aliases.
            "SELECT l.id, r.v FROM l JOIN r ON l.k = r.rowid ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.k = r._rowid_ ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.k = r.oid ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.rowid = r.rowid ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l._rowid_ = r.oid ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.oid = r._rowid_ ORDER BY l.id",
        ],
    );
    cleanup(&db);
}

#[test]
fn rowid_probe_alias_names_and_declared_alias_columns() {
    if !oracle_available() {
        return;
    }
    let db = setup_fixture("aliases");
    check_queries(
        &db,
        &[
            // Declared INTEGER PRIMARY KEY named rowid.
            "SELECT l.id, x.v FROM l JOIN r_rowid x ON l.k = x.rowid ORDER BY l.id",
            "SELECT l.id, x.v FROM l LEFT JOIN r_rowid x ON l.k = x.rowid ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_rowid x ON x.rowid = l.k ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_rowid x ON l.k = x._rowid_ ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_rowid x ON l.k = x.oid ORDER BY l.id",
            // Declared INTEGER PRIMARY KEY named _rowid_.
            "SELECT l.id, x.v FROM l JOIN r_under x ON l.k = x._rowid_ ORDER BY l.id",
            "SELECT l.id, x.v FROM l LEFT JOIN r_under x ON l.k = x._rowid_ ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_under x ON l.k = x.rowid ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_under x ON l.k = x.oid ORDER BY l.id",
            // Declared INTEGER PRIMARY KEY named oid.
            "SELECT l.id, x.v FROM l JOIN r_oid x ON l.k = x.oid ORDER BY l.id",
            "SELECT l.id, x.v FROM l LEFT JOIN r_oid x ON l.k = x.oid ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_oid x ON l.k = x.rowid ORDER BY l.id",
            "SELECT l.id, x.v FROM l JOIN r_oid x ON l.k = x._rowid_ ORDER BY l.id",
            // A left table with a real column shadowing rowid; _rowid_ and oid
            // still mean the hidden rowid.
            "SELECT s.rowid, s.v, r.v FROM l_shadow s JOIN r ON s.rowid = r.id ORDER BY s.v",
            "SELECT s.rowid, s.v, r.v FROM l_shadow s LEFT JOIN r ON s.rowid = r.id ORDER BY s.v",
            "SELECT s._rowid_, s.rowid, s.v, r.v FROM l_shadow s LEFT JOIN r ON s._rowid_ = r.id ORDER BY s.v",
            "SELECT s.rowid, s.oid, s.v, r.v FROM l_shadow s LEFT JOIN r ON s.oid = r.id ORDER BY s.v",
        ],
    );
    cleanup(&db);
}

#[test]
fn rowid_probe_expression_keys_qualified_using_natural() {
    if !oracle_available() {
        return;
    }
    let db = setup_fixture("exprs");
    check_queries(
        &db,
        &[
            // Left key is an expression instead of a plain column: these take
            // the non-direct rowid lookup path.
            "SELECT l.id, r.v FROM l JOIN r ON l.k + 0 = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.k + 0 = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON CAST(l.k AS INTEGER) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON CAST(l.k AS INTEGER) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON +l.k = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON abs(l.k) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON coalesce(l.k, 0) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON coalesce(l.k, 0) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.k * 1 = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.rowid + 0 = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r ON l.rowid + 0 = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON CAST(l.kt AS INTEGER) = r.id ORDER BY l.id",
            "SELECT l.id, r.v FROM l JOIN r ON l.id + 1 = r.id ORDER BY l.id",
            // Unqualified and qualified columns, including table aliases.
            "SELECT l.id, r.v FROM l JOIN r ON k = r.id ORDER BY l.id",
            "SELECT s.rowid, s.v, r.v FROM l_shadow s JOIN r ON s.rowid = id ORDER BY s.rowid, s.v",
            "SELECT s.rowid, s.v, r.v FROM l_shadow s LEFT JOIN r ON s.rowid = id ORDER BY s.rowid, s.v",
            "SELECT a.id, b.v FROM l AS a JOIN r AS b ON a.k = b.id ORDER BY a.id",
            "SELECT a.id, b.v FROM l a JOIN r b ON a.k = b.id ORDER BY a.id",
            "SELECT a.id, b.v FROM l a LEFT JOIN r b ON a.k = b.id ORDER BY a.id",
            // USING on a right INTEGER PRIMARY KEY alias.
            "SELECT l.id, r.v FROM l JOIN r USING(id) ORDER BY l.id",
            "SELECT l.id, r.v FROM l LEFT JOIN r USING(id) ORDER BY l.id",
            "SELECT l.id, r.v FROM l RIGHT JOIN r USING(id) ORDER BY l.id, r.id",
            "SELECT l.id, r.v FROM l FULL JOIN r USING(id) ORDER BY l.id, r.id",
            "SELECT id, l.id, r.id, r.v FROM l RIGHT JOIN r USING(id) ORDER BY id",
            "SELECT lu.seq, lu.tag, r.v FROM lu JOIN r USING(id) ORDER BY lu.seq",
            "SELECT lu.seq, lu.tag, r.v FROM lu LEFT JOIN r USING(id) ORDER BY lu.seq",
            "SELECT lu.seq, lu.tag, r.v FROM lu RIGHT JOIN r USING(id) ORDER BY r.id, lu.seq",
            "SELECT lu.seq, r.v FROM lu FULL JOIN r USING(id) ORDER BY lu.seq, r.id",
            // NATURAL with one common column probes; two common columns cannot.
            "SELECT lu.seq, r.v FROM lu NATURAL JOIN r ORDER BY lu.seq",
            "SELECT lu.seq, r.v FROM lu NATURAL LEFT JOIN r ORDER BY lu.seq",
            "SELECT ln.id, ln.v, rn.extra FROM ln NATURAL JOIN rn ORDER BY ln.id",
            "SELECT ln.id, ln.v, rn.extra FROM ln NATURAL LEFT JOIN rn ORDER BY ln.id",
        ],
    );
    cleanup(&db);
}

#[test]
fn rowid_probe_composite_on_conjuncts() {
    if !oracle_available() {
        return;
    }
    let db = setup_fixture("composite");
    check_queries(
        &db,
        &[
            // Extra equality conjuncts on the same right rowid column.
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND l.va = r.id ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON l.k = r.id AND l.va = r.id ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.va = r.id AND l.k = r.id ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON l.va = r.id AND l.k = r.id ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND r.id = l.va ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON r.id = l.k AND r.id = l.va ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND l.va = r.rowid ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON l.k = r.id AND l.va = r.rowid ORDER BY l.id",
            // Extra equality against a different right column, or a constant.
            "SELECT l.id, l.k, l.pad, r.v FROM l JOIN r ON l.k = r.id AND l.pad = r.v ORDER BY l.id",
            "SELECT l.id, l.k, l.pad, r.v FROM l LEFT JOIN r ON l.k = r.id AND l.pad = r.v ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND r.id = 2 ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON l.k = r.id AND r.id = 2 ORDER BY l.id",
            "SELECT l.id, l.k, r.v FROM l JOIN r ON l.k = r.id AND r.v = 'r2' ORDER BY l.id",
            // Control cases that must fall back to the full ON evaluation.
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND l.va = 2 ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON l.k = r.id AND l.va = 2 ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND l.va > 5 ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id AND l.k = l.va ORDER BY l.id",
            // The same extra predicate in WHERE is not dropped.
            "SELECT l.id, l.k, l.va, r.v FROM l JOIN r ON l.k = r.id WHERE l.va = r.id ORDER BY l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l LEFT JOIN r ON l.k = r.id WHERE l.va = r.id ORDER BY l.id",
            // RIGHT/FULL take the nested-loop path and must still be correct.
            "SELECT l.id, l.k, l.va, r.v FROM l RIGHT JOIN r ON l.k = r.id AND l.va = r.id ORDER BY r.id, l.id",
            "SELECT l.id, l.k, l.va, r.v FROM l FULL JOIN r ON l.k = r.id AND l.va = r.id ORDER BY l.id, r.id",
        ],
    );
    cleanup(&db);
}

#[test]
fn rowid_probe_projection_count_group_order() {
    if !oracle_available() {
        return;
    }
    let db = setup_fixture("projection");
    check_queries(
        &db,
        &[
            // Only some columns projected, including join keys outside SELECT.
            "SELECT r.v FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.pad FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.pad, r.v FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT r.v FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.pad, r.v FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.pad, r.rowid FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.pad, r._rowid_, r.oid FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT r.id, r.v FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT r.id FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.id FROM l JOIN r ON l.k = r.id ORDER BY l.id",
            "SELECT l.pad || ':' || r.v FROM l LEFT JOIN r ON l.k = r.id ORDER BY l.id",
            // count(*) and other counts with joins.
            "SELECT count(*) FROM l JOIN r ON l.k = r.id",
            "SELECT count(*) FROM l LEFT JOIN r ON l.k = r.id",
            "SELECT count(*) FROM l RIGHT JOIN r ON l.k = r.id",
            "SELECT count(*) FROM l FULL JOIN r ON l.k = r.id",
            "SELECT count(r.id), count(r.rowid), count(r.v), count(*) FROM l LEFT JOIN r ON l.k = r.id",
            // GROUP BY / ORDER BY over joins.
            "SELECT l.k, count(*), count(r.id), sum(r.id) FROM l LEFT JOIN r ON l.k = r.id GROUP BY l.k ORDER BY l.k",
            "SELECT l.k, count(*), sum(r.id) FROM l JOIN r ON l.k = r.id GROUP BY l.k ORDER BY l.k",
            "SELECT r.id, count(*) FROM l JOIN r ON l.k = r.id GROUP BY r.id ORDER BY r.id",
            "SELECT r.id, count(*) FROM l LEFT JOIN r ON l.k = r.id GROUP BY r.id ORDER BY r.id",
            "SELECT l.pad, count(r.v) FROM l LEFT JOIN r ON l.k = r.id GROUP BY l.pad ORDER BY l.pad",
            "SELECT r.v, count(*) FROM l JOIN r ON l.k = r.id GROUP BY r.v ORDER BY r.v",
            "SELECT l.k, group_concat(r.v, ',') FROM l LEFT JOIN r ON l.k = r.id GROUP BY l.k ORDER BY l.k",
            "SELECT count(*) FROM l JOIN r ON l.k = r.id GROUP BY r.id ORDER BY count(*), r.id",
            "SELECT l.k, r.v, count(*) FROM l JOIN r ON l.k = r.id GROUP BY l.k, r.v ORDER BY l.k, r.v",
            "SELECT l.k, count(*) FROM l JOIN r ON l.k = r.id GROUP BY l.k HAVING count(*) > 1 ORDER BY l.k",
            "SELECT l.k, count(*) FROM l JOIN r ON l.k = r.id GROUP BY l.k ORDER BY count(*) DESC, l.k LIMIT 3",
            "SELECT max(r.id), min(r.id), sum(r.id), avg(r.id), total(r.id) FROM l JOIN r ON l.k = r.id",
            // GROUP BY on an expression of the probed right rowid.
            "SELECT r.id + 1, count(*) FROM l JOIN r ON l.k = r.id GROUP BY r.id + 1 ORDER BY 1",
        ],
    );
    cleanup(&db);
}
