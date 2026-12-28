//! Differential parity for join + GROUP BY + aggregate queries against the
//! reference SQLite CLI in `no rust/sqlite3` (SQLite 3.55.0).
//!
//! Every query is run against a fixture created by the reference CLI and
//! compared verbatim with our engine. The cases specifically exercise the
//! single-key GROUP BY path over joins: INNER/LEFT/RIGHT/FULL joins with
//! ON/USING/NATURAL, NULL and NaN-ish keys, rowid aliases, GROUP BY
//! expressions, count/sum/avg/min/max/total, empty and all-NULL groups,
//! DISTINCT aggregate fallback, HAVING, ORDER BY, LIMIT/OFFSET, NOCASE
//! collations, and join keys that are not in the SELECT list.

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
        "rusty-sqlite-join-group-fastpath-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("parity.db");
    let _ = fs::remove_file(&db);
    db
}

const SCHEMA: &str = "\
    CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER, kt TEXT COLLATE NOCASE, va INTEGER);\
    INSERT INTO a VALUES\
        (1, 1, 'Alpha', 10),\
        (2, 2, 'beta', 20),\
        (3, NULL, 'Gamma', 30),\
        (4, 2, 'BETA', 40),\
        (5, 3, 'delta', 50),\
        (6, 4, 'alpha', NULL);\
    CREATE TABLE b(id INTEGER PRIMARY KEY, k INTEGER, kt TEXT COLLATE NOCASE, vb INTEGER);\
    INSERT INTO b VALUES\
        (10, 2, 'beta', 5),\
        (11, 4, 'ALPHA', 6),\
        (12, NULL, 'alpha', 7),\
        (13, 2, 'Beta', 8),\
        (14, 3, 'omega', 9),\
        (15, 5, 'Beta', NULL);\
    CREATE TABLE na(k INTEGER, va INTEGER);\
    INSERT INTO na VALUES (1, 10), (2, 20), (2, 21), (NULL, 30), (3, 40);\
    CREATE TABLE nb(k INTEGER, vb INTEGER);\
    INSERT INTO nb VALUES (2, 5), (2, 6), (4, 7), (NULL, 8), (3, 9);\
    CREATE TABLE empty(k INTEGER, v INTEGER);\
    CREATE TABLE allnull(k INTEGER, v INTEGER);\
    INSERT INTO allnull VALUES (NULL, 1), (NULL, NULL), (NULL, 3);\
    CREATE TABLE nan1(k REAL, v INTEGER);\
    INSERT INTO nan1 VALUES\
        (NULL, 1),\
        (0.0, 2),\
        (CAST('NaN' AS REAL), 3),\
        ('NaN', 4),\
        (0.0/0.0, 5),\
        (1.5, 6),\
        (-0.0, 7);\
    CREATE TABLE nan2(k REAL, w INTEGER);\
    INSERT INTO nan2 VALUES\
        (NULL, 100),\
        (0.0, 200),\
        (CAST('NaN' AS REAL), 300),\
        ('nan', 400),\
        (1.5, 500),\
        (-0.0, 600);\
    CREATE TABLE nc(k TEXT COLLATE NOCASE, v INTEGER);\
    INSERT INTO nc VALUES\
        ('Alpha', 1), ('alpha', 2), ('ALPHA', 3),\
        ('beta', 4), ('Beta', 5), (NULL, 6);\
    CREATE TABLE triple(k INTEGER, v INTEGER);\
    INSERT INTO triple VALUES (1, 1), (1, 2), (2, 3), (2, NULL), (3, 5);";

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
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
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
fn join_kind_matrix_with_grouped_aggregates() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("kinds");
    check_queries(
        &db,
        &[
            // INNER / JOIN, ON, all aggregates with a single GROUP BY key.
            "SELECT a.k, count(*), count(b.id), sum(a.va), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb), typeof(sum(b.vb)), typeof(total(b.vb)), typeof(avg(b.vb)) FROM a JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            "SELECT a.k, count(*), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a INNER JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            // LEFT JOIN: unmatched left rows still form groups; aggregates see
            // one row with NULL right columns.
            "SELECT a.k, count(*), count(b.id), count(b.vb), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb), typeof(total(b.vb)) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            "SELECT a.k, count(*), count(b.id), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a LEFT OUTER JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            // RIGHT JOIN: unmatched right rows land in the NULL-key group.
            "SELECT a.k, count(*), count(a.id), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a RIGHT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            "SELECT a.k, count(*), count(a.id), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a RIGHT OUTER JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            // FULL JOIN: both unmatched sides, with the NULL-key group combining
            // NULL-key left rows and unmatched right rows.
            "SELECT a.k, count(*), count(a.id), count(b.id), sum(a.va), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a FULL JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            "SELECT a.k, count(*), count(a.id), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a FULL OUTER JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            // Grouping by the right key as well shows the unmatched right keys
            // that are hidden when grouping only by a.k.
            "SELECT a.k, b.k, count(*), sum(a.va), sum(b.vb) FROM a FULL JOIN b ON a.k = b.k GROUP BY a.k, b.k ORDER BY a.k, b.k",
            // Qualified merged columns from USING under every join kind.
            "SELECT k, a.k, b.k, count(*), sum(a.va), sum(b.vb) FROM a JOIN b USING(k) GROUP BY k ORDER BY k",
            "SELECT k, a.k, b.k, count(*), sum(a.va), sum(b.vb) FROM a LEFT JOIN b USING(k) GROUP BY k ORDER BY k",
            "SELECT k, a.k, b.k, count(*), sum(a.va), sum(b.vb) FROM a RIGHT JOIN b USING(k) GROUP BY k ORDER BY k",
            "SELECT k, a.k, b.k, count(*), sum(a.va), sum(b.vb) FROM a FULL JOIN b USING(k) GROUP BY k ORDER BY k",
            // A three-table LEFT JOIN chain with aggregates over all sides.
            "SELECT a.k, count(*), sum(triple.v), total(triple.v), sum(nb.vb), max(na.va) FROM a LEFT JOIN b ON a.k = b.k LEFT JOIN na ON a.k = na.k LEFT JOIN nb ON b.k = nb.k LEFT JOIN triple ON a.id = triple.rowid GROUP BY a.k ORDER BY a.k",
        ],
    );
}

#[test]
fn using_and_natural_joins_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("using_natural");
    check_queries(
        &db,
        &[
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na JOIN nb USING(k) GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na LEFT JOIN nb USING(k) GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na RIGHT JOIN nb USING(k) GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na FULL JOIN nb USING(k) GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na NATURAL JOIN nb GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na NATURAL LEFT JOIN nb GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na NATURAL RIGHT JOIN nb GROUP BY k ORDER BY k",
            "SELECT k, count(*), sum(va), sum(vb), total(vb), avg(vb), min(vb), max(vb) FROM na NATURAL FULL JOIN nb GROUP BY k ORDER BY k",
            // NATURAL against the NOCASE text column collapses case variants.
            "SELECT kt, count(*), sum(a.va), sum(b.vb) FROM a NATURAL JOIN b GROUP BY kt ORDER BY kt",
            "SELECT count(*), sum(a.va), sum(b.vb) FROM a NATURAL LEFT JOIN b GROUP BY a.k ORDER BY min(a.id)",
        ],
    );
}

#[test]
fn null_and_nan_join_keys_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("null_nan");
    check_queries(
        &db,
        &[
            "SELECT quote(k), typeof(k), count(*), sum(v) FROM nan1 GROUP BY k ORDER BY k",
            "SELECT quote(k), typeof(k), count(*), sum(w) FROM nan2 GROUP BY k ORDER BY k",
            "SELECT quote(nan1.k), quote(nan2.k), count(*), sum(nan1.v), sum(nan2.w) FROM nan1 JOIN nan2 ON nan1.k = nan2.k GROUP BY nan1.k ORDER BY nan1.k",
            "SELECT quote(nan1.k), quote(nan2.k), count(*), sum(nan1.v), sum(nan2.w) FROM nan1 LEFT JOIN nan2 ON nan1.k = nan2.k GROUP BY nan1.k ORDER BY nan1.k",
            "SELECT quote(nan1.k), quote(nan2.k), count(*), sum(nan1.v), sum(nan2.w) FROM nan1 RIGHT JOIN nan2 ON nan1.k = nan2.k GROUP BY nan2.k ORDER BY nan2.k",
            "SELECT quote(nan1.k), quote(nan2.k), count(*), sum(nan1.v), sum(nan2.w) FROM nan1 FULL JOIN nan2 ON nan1.k = nan2.k GROUP BY nan1.k ORDER BY nan1.k",
            "SELECT quote(nan2.k), count(*), sum(nan1.v), sum(nan2.w) FROM nan1 FULL JOIN nan2 ON nan1.k = nan2.k GROUP BY nan2.k ORDER BY nan2.k",
            // Both sides of each join key are NULL in these groups; NULL keys
            // must not match each other, but all unmatched rows still group.
            "SELECT quote(na.k), count(*), sum(na.va) FROM na LEFT JOIN nb ON na.k = nb.k GROUP BY na.k ORDER BY na.k",
            "SELECT quote(nb.k), count(*), sum(nb.vb) FROM na RIGHT JOIN nb ON na.k = nb.k GROUP BY nb.k ORDER BY nb.k",
            "SELECT quote(na.k), quote(nb.k), count(*), sum(na.va), sum(nb.vb) FROM na FULL JOIN nb ON na.k = nb.k GROUP BY na.k, nb.k ORDER BY na.k, nb.k",
            "SELECT k, count(*) FROM nan1 GROUP BY k HAVING k IS NULL ORDER BY 1",
            "SELECT typeof(0.0/0.0), quote(0.0/0.0), count(*) FROM nan1 GROUP BY 0.0/0.0",
        ],
    );
}

#[test]
fn rowid_alias_and_hidden_keys_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("rowid");
    check_queries(
        &db,
        &[
            "SELECT id, rowid, _rowid_, oid, id = rowid FROM a ORDER BY id",
            "SELECT rowid, count(*), sum(v) FROM triple GROUP BY rowid ORDER BY rowid",
            "SELECT _rowid_, count(*), sum(v) FROM triple GROUP BY _rowid_ ORDER BY _rowid_",
            "SELECT oid, count(*), sum(v) FROM triple GROUP BY oid ORDER BY oid",
            "SELECT a.id, count(*), sum(triple.v) FROM a JOIN triple ON a.id = triple.rowid GROUP BY a.id ORDER BY a.id",
            "SELECT a.id, count(*), sum(triple.v) FROM a JOIN triple ON a.id = triple._rowid_ GROUP BY a.oid ORDER BY a.rowid",
            "SELECT a.id, count(*), sum(triple.v) FROM a LEFT JOIN triple ON a.rowid = triple.oid GROUP BY a.rowid ORDER BY a._rowid_",
            // The rowid alias and join key are both absent from the SELECT list.
            "SELECT count(*), sum(triple.v), total(triple.v) FROM a JOIN triple ON a.id = triple.rowid GROUP BY a.k ORDER BY min(a.id)",
            "SELECT min(a.id), max(a.id), count(*) FROM a LEFT JOIN triple ON a.id = triple.rowid GROUP BY a.k ORDER BY min(a.id)",
        ],
    );
}

#[test]
fn group_by_expressions_and_multiple_aggregates_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("expressions");
    check_queries(
        &db,
        &[
            "SELECT a.k % 2, count(*), sum(b.vb), total(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k % 2 ORDER BY 1",
            "SELECT a.k * 2 + 1, count(*), avg(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k * 2 + 1 ORDER BY 1",
            "SELECT CASE WHEN b.vb IS NULL THEN 'none' ELSE 'some' END, count(*), total(b.vb), min(b.vb), max(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY b.vb IS NULL ORDER BY 1",
            "SELECT typeof(b.vb), count(*), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY typeof(b.vb) ORDER BY 1",
            "SELECT a.k = b.k, count(*), sum(a.va), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k = b.k ORDER BY 1",
            "SELECT coalesce(a.k, b.k), count(*), count(a.id), count(b.id), sum(a.va), sum(b.vb), total(b.vb), avg(b.vb), min(b.vb), max(b.vb) FROM a FULL JOIN b ON a.k = b.k GROUP BY coalesce(a.k, b.k) ORDER BY 1",
            "SELECT lower(a.kt), upper(b.kt), count(*), sum(a.va), sum(b.vb) FROM a LEFT JOIN b ON a.kt = b.kt GROUP BY lower(a.kt), upper(b.kt) ORDER BY 1, 2",
            "SELECT a.k % 2, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k % 2 HAVING count(*) > 1 ORDER BY 1",
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY 1 ORDER BY 1",
            "SELECT count(*), sum(b.vb) FROM a JOIN b ON a.k = b.k",
        ],
    );
}

#[test]
fn empty_and_all_null_groups_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("empty_null");
    check_queries(
        &db,
        &[
            "SELECT count(*), count(v), sum(v), total(v), avg(v), min(v), max(v) FROM empty",
            "SELECT count(*), count(v), sum(v), total(v), avg(v), min(v), max(v) FROM allnull",
            "SELECT k, count(*), count(v), sum(v), total(v), avg(v), min(v), max(v) FROM empty GROUP BY k",
            "SELECT k, count(*), count(v), sum(v), total(v), avg(v), min(v), max(v) FROM allnull GROUP BY k",
            "SELECT count(*), sum(allnull.v) FROM empty JOIN allnull ON empty.k = allnull.k GROUP BY empty.k",
            "SELECT na.k, count(*), count(empty.v), sum(empty.v), total(empty.v), avg(empty.v), min(empty.v), max(empty.v) FROM na LEFT JOIN empty ON na.k = empty.k GROUP BY na.k ORDER BY na.k",
            "SELECT na.k, count(*), count(empty.v), sum(empty.v), total(empty.v), avg(empty.v), min(empty.v), max(empty.v) FROM na JOIN empty ON na.k = empty.k GROUP BY na.k ORDER BY na.k",
            "SELECT empty.k, count(*), sum(na.va), total(na.va) FROM empty LEFT JOIN na ON empty.k = na.k GROUP BY empty.k",
            "SELECT na.k, count(*), sum(empty.v) FROM empty RIGHT JOIN na ON empty.k = na.k GROUP BY na.k ORDER BY na.k",
            "SELECT na.k, count(*), sum(empty.v) FROM empty FULL JOIN na ON empty.k = na.k GROUP BY na.k ORDER BY na.k",
            "SELECT allnull.k, count(*), sum(na.va), total(na.va) FROM allnull LEFT JOIN na ON allnull.k = na.k GROUP BY allnull.k",
            "SELECT count(*), sum(na.va) FROM na FULL JOIN allnull ON na.k = allnull.k GROUP BY na.k ORDER BY na.k",
        ],
    );
}

#[test]
fn distinct_having_order_limit_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("distinct_having_order_limit");
    check_queries(
        &db,
        &[
            // DISTINCT aggregates force the scalar fallback path.
            "SELECT a.k, count(DISTINCT b.vb), sum(DISTINCT b.vb), total(DISTINCT b.vb), avg(DISTINCT b.vb), min(DISTINCT b.vb), max(DISTINCT b.vb) FROM a JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            "SELECT a.k, count(DISTINCT b.vb), sum(DISTINCT b.vb), total(DISTINCT b.vb), avg(DISTINCT b.vb), min(DISTINCT b.vb), max(DISTINCT b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k",
            "SELECT k, count(DISTINCT v), sum(DISTINCT v), total(DISTINCT v), avg(DISTINCT v), min(DISTINCT v), max(DISTINCT v) FROM allnull GROUP BY k",
            "SELECT k, count(DISTINCT v), sum(DISTINCT v), total(DISTINCT v), avg(DISTINCT v), min(DISTINCT v), max(DISTINCT v) FROM empty GROUP BY k",
            "SELECT a.k, count(DISTINCT b.vb), count(*) FROM a JOIN b ON a.k = b.k GROUP BY a.k HAVING count(DISTINCT b.vb) > 1 ORDER BY a.k",
            // HAVING over each aggregate, including aggregates not in SELECT.
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING count(*) > 1 ORDER BY a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING sum(b.vb) > 10 ORDER BY a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING total(b.vb) >= 8.0 ORDER BY a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING avg(b.vb) > 5 ORDER BY a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING min(b.vb) IS NULL ORDER BY a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING max(b.vb) = 8 ORDER BY a.k",
            "SELECT a.k, count(*) AS c FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING c > 1 ORDER BY a.k",
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k HAVING count(*) > 1 AND sum(b.vb) > 10 ORDER BY a.k",
            "SELECT k, count(*) FROM nc GROUP BY k HAVING count(*) > 1 ORDER BY k",
            "SELECT k, count(*) FROM allnull GROUP BY k HAVING count(*) = 3",
            "SELECT k, count(*) FROM empty GROUP BY k HAVING count(*) > 0",
            "SELECT count(*), sum(b.vb) FROM a JOIN b ON a.k = b.k HAVING count(*) > 2",
            "SELECT count(*), sum(b.vb) FROM a JOIN b ON a.k = b.k HAVING count(*) > 100",
            // ORDER BY key, aggregate, alias, expression, NULLS FIRST/LAST.
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k DESC",
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k ASC NULLS LAST",
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k DESC NULLS FIRST",
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY count(*) DESC, a.k ASC",
            "SELECT a.k, count(*) AS c FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY c DESC, a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY sum(b.vb), a.k",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k LIMIT 2",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k LIMIT 2 OFFSET 1",
            "SELECT a.k, count(*) FROM a JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k LIMIT 0",
            "SELECT a.k, count(*) FROM a JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k LIMIT 5 OFFSET 10",
            "SELECT a.k, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k LIMIT -1 OFFSET 2",
            "SELECT k, count(*) FROM nc GROUP BY k ORDER BY k LIMIT 1 OFFSET 1",
            "SELECT k, count(*) FROM allnull GROUP BY k LIMIT 1 OFFSET 0",
            "SELECT a.k, count(*), sum(b.vb) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k ORDER BY a.k LIMIT 3 OFFSET 2",
        ],
    );
}

#[test]
fn collations_and_unselected_join_keys_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_fixture("collation_projection");
    check_queries(
        &db,
        &[
            // Declared NOCASE on the GROUP BY key collapses case variants.
            "SELECT k, count(*), sum(v) FROM nc GROUP BY k ORDER BY k",
            "SELECT k COLLATE NOCASE, count(*), sum(v) FROM nc GROUP BY k COLLATE NOCASE ORDER BY k COLLATE NOCASE",
            "SELECT k, count(*), sum(v) FROM nc GROUP BY k COLLATE BINARY ORDER BY k COLLATE BINARY",
            "SELECT k, count(*) FROM nc GROUP BY k ORDER BY k COLLATE BINARY",
            "SELECT k, count(*) FROM nc GROUP BY k ORDER BY k COLLATE NOCASE",
            "SELECT k, count(*) FROM nc GROUP BY k HAVING k = 'alpha'",
            "SELECT min(k), max(k), count(*), sum(v) FROM nc GROUP BY k ORDER BY k",
            // Join and GROUP BY on a NOCASE text key.
            "SELECT count(*), sum(a.va), sum(b.vb) FROM a JOIN b ON a.kt = b.kt GROUP BY a.kt ORDER BY min(a.id)",
            "SELECT count(*), sum(a.va), sum(b.vb) FROM a LEFT JOIN b ON a.kt = b.kt GROUP BY a.kt ORDER BY min(a.id)",
            "SELECT count(*), sum(a.va), sum(b.vb) FROM a RIGHT JOIN b ON a.kt = b.kt GROUP BY b.kt ORDER BY min(b.id)",
            "SELECT count(*), sum(a.va), sum(b.vb) FROM a FULL JOIN b ON a.kt = b.kt GROUP BY a.kt ORDER BY count(*), sum(a.va), sum(b.vb)",
            "SELECT kt, count(*), sum(a.va), sum(b.vb) FROM a JOIN b USING(kt) GROUP BY kt ORDER BY kt",
            "SELECT kt, count(*), sum(a.va), sum(b.vb) FROM a FULL JOIN b USING(kt) GROUP BY kt ORDER BY kt",
            "SELECT a.kt COLLATE BINARY AS bk, count(*), sum(b.vb) FROM a JOIN b ON a.kt = b.kt GROUP BY a.kt COLLATE BINARY ORDER BY bk",
            // Join keys (integer, text and rowid) are not in the SELECT list.
            "SELECT count(*), sum(na.va), sum(nb.vb) FROM na JOIN nb ON na.k = nb.k GROUP BY na.k ORDER BY min(na.va), count(*)",
            "SELECT min(na.va), max(nb.vb), count(*), total(nb.vb) FROM na LEFT JOIN nb ON na.k = nb.k GROUP BY na.k ORDER BY min(na.va)",
            "SELECT count(*) FROM na JOIN nb USING(k) GROUP BY k ORDER BY count(*)",
            "SELECT count(*), sum(nb.vb) FROM na FULL JOIN nb ON na.k = nb.k GROUP BY coalesce(na.k, nb.k) ORDER BY coalesce(na.k, nb.k)",
            "SELECT count(*), sum(triple.v) FROM a JOIN triple ON a.id = triple.rowid GROUP BY a.k ORDER BY min(a.id)",
            "SELECT count(*), sum(b.vb) FROM a JOIN b ON a.kt = b.kt GROUP BY a.kt ORDER BY count(*)",
        ],
    );
}
