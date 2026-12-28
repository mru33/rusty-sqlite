//! Differential tests for table scans, projection, filtering and aggregates.
//!
//! Every query runs against both this engine and the reference CLI in
//! `no rust/sqlite3` (SQLite 3.55.0). The fixture database is created by the
//! reference engine, then each side must produce byte-identical rendered rows
//! (SQLite's default `|`-separated list mode).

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

const FIXTURE: &str = "\
CREATE TABLE items(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    qty INTEGER DEFAULT 7,
    price REAL,
    tag TEXT DEFAULT 'untagged',
    status TEXT DEFAULT 'active',
    doubled INTEGER GENERATED ALWAYS AS (qty * 2) STORED,
    label TEXT GENERATED ALWAYS AS (name || ':' || coalesce(tag, 'missing')) VIRTUAL
);
INSERT INTO items(id, name, qty, price, tag) VALUES
    (1, 'apple', 3, 1.5, 'fruit'),
    (2, 'banana', 12, 0.25, 'fruit'),
    (3, 'cherry', 0, NULL, NULL),
    (4, 'date', 7, 2.0, 'dried'),
    (5, 'elderberry', 20, 10.75, 'fruit'),
    (6, 'fig', NULL, 3.125, 'fresh'),
    (7, 'grape', 2, 0.0, ''),
    (8, 'honey', NULL, NULL, NULL);
INSERT INTO items(id, name) VALUES (9, 'kiwi');

CREATE TABLE defaults_demo(
    id INTEGER PRIMARY KEY,
    a TEXT DEFAULT 'fallback',
    b INTEGER DEFAULT -42,
    c REAL DEFAULT 1.5,
    d BLOB
);
INSERT INTO defaults_demo(id) VALUES (1);
INSERT INTO defaults_demo(id, a, b, c) VALUES (2, NULL, NULL, NULL);
INSERT INTO defaults_demo(id, a) VALUES (3, 'set');

CREATE TABLE measurements(
    id INTEGER PRIMARY KEY,
    r REAL,
    n NUMERIC,
    t TEXT
);
INSERT INTO measurements VALUES
    (1, 1, 1, '1'),
    (2, '2.5', '2.5', 2.5),
    (3, 'abc', 'abc', 'abc'),
    (4, NULL, NULL, NULL),
    (5, 1e20, 1e20, 1e20),
    (6, 0.0, 0.0, '0.0'),
    (7, 1.5, 1.5, 1.5),
    (8, '  4.250  ', '  4.250  ', '  4.250  ');

CREATE TABLE categories(
    code TEXT PRIMARY KEY,
    label TEXT,
    rank INTEGER
);
INSERT INTO categories VALUES
    ('fruit', 'Fruit', 1),
    ('dried', 'Dried', 2),
    ('fresh', 'Fresh', 3),
    ('unused', 'Unused', 4);

CREATE TABLE extras(
    item_id INTEGER,
    note TEXT
);
INSERT INTO extras VALUES
    (1, 'red'),
    (1, 'crisp'),
    (2, 'yellow'),
    (4, 'sweet'),
    (9, 'seedless'),
    (99, 'orphan');
";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .unwrap_or_else(|error| panic!("failed to run reference sqlite3: {error}"));
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).map_err(|error| error.to_string())?;
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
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
        "rusty-sqlite-scan-projection-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("fixture.db");
    match sqlite3(&db, FIXTURE) {
        Ok(_) => {}
        Err(stderr) => panic!("failed to seed fixture with the reference sqlite3:\n{stderr}"),
    }
    db
}

fn check_queries(suite: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let expected = match sqlite3(db, query) {
            Ok(output) => output,
            Err(stderr) => {
                failures.push(format!(
                    "query: {query}\n  reference sqlite3 rejected it: {stderr}"
                ));
                continue;
            }
        };
        let actual = match ours(db, query) {
            Ok(output) => output,
            Err(error) => {
                failures.push(format!("query: {query}\n  our engine errored: {error}"));
                continue;
            }
        };
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{suite}: differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn table_scan_and_projection_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("scan");
    check_queries(
        "scan/projection",
        &db,
        &[
            // SELECT * across tables, including generated columns.
            "SELECT * FROM items ORDER BY id",
            "SELECT * FROM defaults_demo ORDER BY id",
            "SELECT * FROM measurements ORDER BY id",
            "SELECT * FROM categories ORDER BY code",
            "SELECT * FROM extras ORDER BY item_id, note",
            // Single column projection and table-order recovery.
            "SELECT name FROM items ORDER BY id",
            "SELECT price FROM items ORDER BY id",
            // Multi-column projection order, including repeated columns.
            "SELECT tag, id, price, name FROM items ORDER BY id",
            "SELECT label, doubled, id FROM items ORDER BY id",
            "SELECT qty, qty, name, id FROM items ORDER BY id",
            "SELECT id, name, status FROM items ORDER BY id DESC",
            // Expressions and scalar functions in the select list.
            "SELECT id, qty + 1, price * 2, upper(name), length(name) FROM items ORDER BY id",
            "SELECT id, coalesce(price, -1.0), ifnull(tag, '<null>'), name || '/' || tag FROM items ORDER BY id",
            "SELECT id, CASE WHEN price IS NULL THEN 'missing' WHEN price < 1 THEN 'cheap' ELSE 'other' END FROM items ORDER BY id",
            "SELECT 1 + 2 * 3, 10 / 4, 10 % 4, 1.0 / 4, -5 + 2",
            // Rowid aliases and projection alongside real columns.
            "SELECT rowid, id, name FROM items ORDER BY rowid",
            "SELECT _rowid_, oid, rowid, id FROM items ORDER BY id",
            "SELECT rowid AS rid, name FROM items WHERE rowid > 3 ORDER BY rowid",
            "SELECT rowid, * FROM items ORDER BY rowid",
            // DISTINCT with NULL, empty string and numeric values.
            "SELECT DISTINCT tag FROM items ORDER BY tag",
            "SELECT DISTINCT qty FROM items ORDER BY qty",
            "SELECT DISTINCT status FROM items ORDER BY status",
        ],
    );
}

#[test]
fn where_filters_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("where");
    check_queries(
        "WHERE filters",
        &db,
        &[
            "SELECT id, qty FROM items WHERE qty >= 3 AND price < 4 ORDER BY id",
            "SELECT id, name FROM items WHERE tag = 'dried' OR price IS NULL ORDER BY id",
            "SELECT id, tag FROM items WHERE NOT (tag = 'fruit') ORDER BY id",
            "SELECT id, qty FROM items WHERE qty BETWEEN 3 AND 12 ORDER BY id",
            "SELECT id, qty FROM items WHERE qty NOT BETWEEN 3 AND 12 ORDER BY id",
            "SELECT id, name FROM items WHERE name LIKE 'b%' OR name LIKE '%e%' ORDER BY id",
            "SELECT id, name FROM items WHERE name NOT LIKE '%a%' ORDER BY id",
            "SELECT id, name FROM items WHERE name LIKE 'e%' ESCAPE '!' ORDER BY id",
            "SELECT id FROM items WHERE (qty BETWEEN 1 AND 10 OR price IS NULL) AND NOT name LIKE 'f%' ORDER BY id",
            "SELECT id, price FROM items WHERE price * qty > 5 ORDER BY id",
            "SELECT id, name FROM items WHERE price IS NULL ORDER BY id",
            "SELECT id, name FROM items WHERE price IS NOT NULL ORDER BY id",
            "SELECT id FROM items WHERE price = NULL",
            "SELECT id FROM items WHERE tag = '' ORDER BY id",
            "SELECT id FROM items WHERE qty IN (0, 2, 20) ORDER BY id",
            "SELECT id FROM items WHERE qty NOT IN (0, 2, 20) ORDER BY id",
            "SELECT id, r, typeof(r) FROM measurements WHERE r BETWEEN 0 AND 2 ORDER BY id",
            "SELECT id, name FROM items WHERE id BETWEEN 2 AND 5 ORDER BY id DESC",
            "SELECT id, doubled, label FROM items WHERE doubled > 5 AND label LIKE '%:%' ORDER BY id",
        ],
    );
}

#[test]
fn aggregates_and_null_handling_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("aggregates");
    check_queries(
        "aggregates",
        &db,
        &[
            "SELECT COUNT(*), COUNT(price), COUNT(tag), COUNT(qty) FROM items",
            "SELECT COUNT(*), SUM(qty), AVG(qty), MIN(qty), MAX(qty), TOTAL(qty) FROM items",
            "SELECT SUM(price), AVG(price), MIN(price), MAX(price), TOTAL(price) FROM items",
            "SELECT MIN(name), MAX(name), TOTAL(qty * price) FROM items",
            // Empty input: COUNT and TOTAL return 0, the others return NULL.
            "SELECT COUNT(*), SUM(qty), AVG(qty), MIN(qty), MAX(qty), TOTAL(qty) FROM items WHERE id < 0",
            // All-NULL input: COUNT is 0, other aggregates are NULL except TOTAL.
            "SELECT COUNT(qty), SUM(qty), AVG(qty), MIN(qty), MAX(qty), TOTAL(qty) FROM items WHERE qty IS NULL",
            // GROUP BY over a nullable column; NULL sorts first.
            "SELECT tag, COUNT(*), SUM(qty), AVG(price), MIN(id), MAX(id), TOTAL(price) FROM items GROUP BY tag ORDER BY tag",
            "SELECT tag, COUNT(*) FROM items GROUP BY tag HAVING COUNT(*) > 1 ORDER BY tag",
            "SELECT COUNT(DISTINCT tag), COUNT(DISTINCT price), COUNT(DISTINCT qty) FROM items",
            // NULL comparisons and typeof reports.
            "SELECT id, price, tag, price IS NULL, tag IS NULL FROM items ORDER BY id",
            "SELECT id, typeof(price), typeof(tag), typeof(doubled), typeof(label) FROM items ORDER BY id",
            "SELECT id, price = NULL, price <> NULL, price IS NULL FROM items ORDER BY id",
            "SELECT id, quote(price), quote(tag), quote(name) FROM items ORDER BY id",
            "SELECT id, qty + NULL, coalesce(qty, 0) FROM items ORDER BY id",
        ],
    );
}

#[test]
fn generated_columns_defaults_and_real_affinity_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("generated");
    check_queries(
        "generated/defaults/affinity",
        &db,
        &[
            // Generated STORED and VIRTUAL columns in every projection form.
            "SELECT id, qty, doubled, label FROM items ORDER BY id",
            "SELECT doubled, label FROM items ORDER BY id",
            "SELECT id FROM items WHERE doubled IS NULL ORDER BY id",
            "SELECT id, label FROM items WHERE label LIKE '%missing%' ORDER BY id",
            "SELECT id, coalesce(doubled, -1) FROM items ORDER BY id",
            // Defaults applied on omitted columns and explicit NULL overriding them.
            "SELECT id, a, b, c, d, typeof(a), typeof(b), typeof(c), typeof(d) FROM defaults_demo ORDER BY id",
            "SELECT id, a FROM defaults_demo WHERE a IS NULL ORDER BY id",
            "SELECT id, b, c FROM defaults_demo WHERE b = -42 AND c = 1.5 ORDER BY id",
            // REAL affinity: stored values and their reported types.
            "SELECT id, r, typeof(r), n, typeof(n), t, typeof(t) FROM measurements ORDER BY id",
            "SELECT id, r + 0, r * 2, quote(r) FROM measurements ORDER BY id",
            "SELECT id, CAST(r AS INTEGER), CAST(t AS REAL) FROM measurements ORDER BY id",
            "SELECT r FROM measurements ORDER BY r, id",
            "SELECT typeof(1.0), typeof(1), typeof('1.0'), typeof(CAST('1' AS REAL))",
            "SELECT 1.0, 2.50, 1e3, 1e-3, -0.0",
            "SELECT id, r = 1, r = '1', r = 1.0 FROM measurements ORDER BY id",
        ],
    );
}

#[test]
fn joins_distinct_order_limit_offset_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("joins");
    check_queries(
        "joins/order/limit",
        &db,
        &[
            // INNER JOIN, LEFT JOIN, RIGHT JOIN and multi-table joins.
            "SELECT i.id, i.name, c.label FROM items i JOIN categories c ON i.tag = c.code ORDER BY i.id, c.label",
            "SELECT i.id, i.name, c.label FROM items i LEFT JOIN categories c ON i.tag = c.code ORDER BY i.id",
            "SELECT i.id, c.code FROM items i RIGHT JOIN categories c ON i.tag = c.code ORDER BY c.code, i.id",
            "SELECT i.id, i.name, c.label, e.note FROM items i JOIN categories c ON i.tag = c.code JOIN extras e ON e.item_id = i.id ORDER BY i.id, e.note",
            "SELECT i.id, e.note FROM items i LEFT JOIN extras e ON e.item_id = i.id ORDER BY i.id, e.note",
            "SELECT c.label, COUNT(i.id), SUM(i.qty), TOTAL(i.price) FROM categories c LEFT JOIN items i ON i.tag = c.code GROUP BY c.code ORDER BY c.code",
            "SELECT a.id, b.id FROM items a JOIN items b ON a.qty = b.qty AND a.id < b.id ORDER BY a.id, b.id",
            "SELECT DISTINCT c.label FROM items i JOIN categories c ON i.tag = c.code ORDER BY c.label",
            // ORDER BY: plain, DESC, expressions, ordinals, aliases and NULL placement.
            "SELECT id, name FROM items ORDER BY name",
            "SELECT id, name FROM items ORDER BY name DESC",
            "SELECT id, price, qty FROM items ORDER BY price IS NULL, price DESC, id ASC",
            "SELECT id, price FROM items ORDER BY price ASC, id DESC",
            "SELECT id, price FROM items ORDER BY price DESC, id DESC",
            "SELECT name AS n, qty AS q FROM items ORDER BY q DESC, n ASC",
            "SELECT id, qty FROM items ORDER BY 2 DESC, 1 ASC",
            "SELECT id, name || ':' || coalesce(tag, '?') AS k FROM items ORDER BY k",
            // LIMIT / OFFSET variants, including LIMIT -1 and comma syntax.
            "SELECT id, name FROM items ORDER BY id LIMIT 3",
            "SELECT id, name FROM items ORDER BY id LIMIT 3 OFFSET 2",
            "SELECT id, name FROM items ORDER BY id LIMIT 2, 4",
            "SELECT id, name FROM items ORDER BY id LIMIT 0",
            "SELECT id, name FROM items ORDER BY id LIMIT -1 OFFSET 7",
            "SELECT id, name FROM items ORDER BY id LIMIT 100 OFFSET 20",
            "SELECT id, name FROM items ORDER BY name DESC LIMIT 4 OFFSET 3",
            "SELECT DISTINCT tag FROM items ORDER BY tag LIMIT 3 OFFSET 1",
            "SELECT id, qty FROM items WHERE qty IS NOT NULL ORDER BY qty DESC, id ASC LIMIT 5 OFFSET 2",
        ],
    );
}
