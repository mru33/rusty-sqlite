//! Differential parity tests for projected index/range/ordered scans and join
//! probes in `src/exec/query/from.rs` (commits b8d01c7 and dd31d3c).
//!
//! Every query is executed through both this crate's CLI (`rusty-sqlite`)
//! and the reference SQLite 3.55.0 CLI in `no rust/sqlite3`. Exact stdout
//! bytes and the process exit status must match. The fixtures live under
//! `/tmp/opencode`, are seeded by the reference engine and are removed when
//! the test finishes.
//!
//! The fixture reads cover:
//! * index range scans (`BETWEEN`, `=`, `<`, `>`, `<=`, `>=`, `IN`, `IS NULL`)
//! * index-ordered scans, including `DESC` and `LIMIT`/`OFFSET`
//! * explicit `INDEXED BY` and `NOT INDEXED` fallbacks
//! * covering-index scans (including rowid aliases supplied by the index)
//! * partial projections, `SELECT *`, aggregates, `GROUP BY`, `DISTINCT`
//! * joins whose probe/join keys are not projected
//! * defaults, `REAL` affinity, generated `STORED`/`VIRTUAL` columns,
//!   `INTEGER PRIMARY KEY` rowid aliases, NULLs, duplicate keys and mixed
//!   storage classes in an indexed column

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const TEMP_ROOT: &str = "/tmp/opencode";

fn oracle_available() -> bool {
    Path::new(SQLITE3).is_file()
}

fn run_cli(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.arg(db);
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
    let mut child = command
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
        .unwrap_or_else(|error| panic!("failed to write SQL to {program}: {error}"));
    child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}"))
}

fn describe(output: &Output) -> String {
    let preview_len = output.stdout.len().min(300);
    let preview = String::from_utf8_lossy(&output.stdout[..preview_len]);
    format!(
        "exit={:?} stdout_len={} stdout_prefix={:?} stderr={:?}",
        output.status.code(),
        output.stdout.len(),
        preview,
        String::from_utf8_lossy(&output.stderr),
    )
}

fn first_difference(expected: &[u8], actual: &[u8]) -> Option<usize> {
    expected
        .iter()
        .zip(actual)
        .position(|(a, b)| a != b)
        .or_else(|| {
            if expected.len() == actual.len() {
                None
            } else {
                Some(expected.len().min(actual.len()))
            }
        })
}

/// Runs every query against the oracle and against our CLI in the default
/// configuration, with the vector path forced off and forced on.
fn assert_parity(label: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!(
                "oracle failed for `{sql}`: {}",
                describe(&expected)
            ));
            continue;
        }
        for (mode, vector_env) in [
            ("default", None),
            ("off", Some("off")),
            ("on", Some("on")),
        ] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code() || expected.stdout != actual.stdout {
                failures.push(format!(
                    "mode={mode} query: {sql}\n  first differing stdout byte: {:?}\n  oracle: {}\n  ours:   {}",
                    first_difference(&expected.stdout, &actual.stdout),
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: projected index scan parity failures:\n{}",
        failures.join("\n\n")
    );
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-from-index-projection-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        assert!(
            output.status.success(),
            "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
            describe(&output)
        );
        assert!(
            output.stderr.is_empty(),
            "reference sqlite3 wrote to stderr while seeding `{name}`:\n{}",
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

const SEED: &str = "
CREATE TABLE items(
    id INTEGER PRIMARY KEY,
    k INTEGER DEFAULT 7,
    r REAL DEFAULT 1.5,
    s TEXT DEFAULT 'dflt',
    tag TEXT DEFAULT 'untagged',
    stored INTEGER GENERATED ALWAYS AS (coalesce(k, 0) * 2) STORED,
    virt TEXT GENERATED ALWAYS AS (coalesce(tag, 'none') || '/' || coalesce(s, 'null')) VIRTUAL,
    pad TEXT
);
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 100)
INSERT INTO items(id, k, r, s, tag, pad)
SELECT i,
    CASE WHEN i % 11 = 0 THEN NULL
         WHEN i % 13 = 0 THEN 5
         WHEN i % 17 = 0 THEN i % 7
         ELSE i % 10 END,
    CASE WHEN i % 7 = 0 THEN NULL ELSE (i % 10) * 0.5 END,
    CASE WHEN i % 9 = 0 THEN NULL WHEN i % 5 = 0 THEN 'set' ELSE 's' || (i % 4) END,
    CASE WHEN i % 6 = 0 THEN NULL WHEN i % 5 = 0 THEN 'red' ELSE 't' || (i % 3) END,
    CASE WHEN i % 4 = 0 THEN 'pad' || i ELSE NULL END
FROM n;
INSERT INTO items(id) VALUES (101);
CREATE INDEX items_k_idx ON items(k);
CREATE INDEX items_tag_idx ON items(tag);
CREATE INDEX items_r_idx ON items(r);

CREATE TABLE ledger(
    row_id INTEGER PRIMARY KEY,
    k INTEGER DEFAULT 7,
    r REAL DEFAULT 2.5,
    name TEXT DEFAULT 'anon',
    tag TEXT
);
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 100)
INSERT INTO ledger(row_id, k, r, name, tag)
SELECT i,
    CASE WHEN i % 10 = 0 THEN NULL
         WHEN i % 11 = 0 THEN 3
         WHEN i % 7 = 0 THEN i % 5
         ELSE i % 8 END,
    CASE WHEN i % 9 = 0 THEN NULL ELSE (i % 5) * 0.25 END,
    CASE WHEN i % 6 = 0 THEN NULL ELSE 'name' || (i % 12) END,
    CASE WHEN i % 4 = 0 THEN 'tag' || (i % 3) ELSE NULL END
FROM n;
INSERT INTO ledger(row_id) VALUES (101), (102);
CREATE INDEX ledger_k_idx ON ledger(k);
CREATE INDEX ledger_r_idx ON ledger(r);
CREATE INDEX ledger_name_idx ON ledger(name);
CREATE INDEX ledger_tag_k_idx ON ledger(tag, k);
CREATE INDEX ledger_covering_idx ON ledger(k, name);

CREATE TABLE cats(
    code TEXT PRIMARY KEY,
    label TEXT,
    rank INTEGER
);
INSERT INTO cats VALUES
    ('tag0', 'Tag Zero', 1),
    ('tag1', 'Tag One', 2),
    ('tag2', 'Tag Two', 2),
    ('c0', 'Cat 0', 0),
    ('c1', 'Cat 1', 1),
    ('c2', 'Cat 2', NULL),
    ('c3', 'Cat 3', 5),
    ('c4', 'Cat 4', 3),
    ('c5', 'Cat 5', 4),
    ('c6', 'Cat 6', 2),
    ('c7', 'Cat 7', NULL),
    ('c8', 'Cat 8', 6);
CREATE INDEX cats_rank_idx ON cats(rank);

CREATE TABLE links(
    id INTEGER PRIMARY KEY,
    ledger_id INTEGER,
    code TEXT,
    note TEXT DEFAULT 'none'
);
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 40)
INSERT INTO links(id, ledger_id, code, note)
SELECT i,
    CASE WHEN i % 9 = 0 THEN NULL ELSE ((i * 3) % 100) + 1 END,
    'c' || (i % 9),
    CASE WHEN i % 5 = 0 THEN NULL ELSE 'note' || i END
FROM n;
CREATE INDEX links_ledger_idx ON links(ledger_id);
CREATE INDEX links_code_idx ON links(code);

CREATE TABLE mixed(
    id INTEGER PRIMARY KEY,
    key_col DEFAULT 'fallback',
    payload TEXT
);
INSERT INTO mixed(id, key_col, payload) VALUES
    (1, 1, 'int1'),
    (2, 2.5, 'real2.5'),
    (3, '2', 'text2'),
    (4, '10', 'text10'),
    (5, NULL, 'null5'),
    (6, 'abc', 'textabc6'),
    (7, 0, 'zero'),
    (8, -3, 'neg'),
    (9, X'0102', 'blob'),
    (10, 'abc', 'textabc10'),
    (11, 1, 'dupint'),
    (12, '', 'empty'),
    (13, 1.0e20, 'big'),
    (14, 'B', 'upper'),
    (15, 'a', 'lower'),
    (16, NULL, 'null16'),
    (17, 1.5, 'real1.5'),
    (18, '2', 'text2dup'),
    (19, 0.0, 'realzero'),
    (20, X'01', 'blob2');
CREATE INDEX mixed_key_idx ON mixed(key_col);
";

#[test]
fn index_range_and_ordered_scans_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("range");
    assert_parity(
        "index range/ordering",
        fixture.db(),
        &[
            // Range scans in index order (no ORDER BY).
            "SELECT row_id, k FROM ledger WHERE k BETWEEN 2 AND 5",
            "SELECT row_id, k, name FROM ledger WHERE k BETWEEN 2 AND 5",
            "SELECT row_id, k FROM ledger WHERE k = 4 ORDER BY row_id",
            "SELECT row_id, k, name FROM ledger WHERE k = 4",
            "SELECT row_id, k FROM ledger WHERE k < 3",
            "SELECT row_id, k FROM ledger WHERE k > 5",
            // Explicit orderings, including DESC and LIMIT/OFFSET.
            "SELECT row_id, k FROM ledger WHERE k <= 2 ORDER BY k, row_id",
            "SELECT row_id, k FROM ledger WHERE k >= 6 ORDER BY k DESC, row_id DESC",
            "SELECT row_id, k FROM ledger WHERE k < 3 ORDER BY k DESC",
            "SELECT row_id, k FROM ledger WHERE k BETWEEN 2 AND 8 ORDER BY k",
            "SELECT row_id, k FROM ledger WHERE k BETWEEN 2 AND 8 ORDER BY k DESC",
            "SELECT row_id, k FROM ledger WHERE k BETWEEN 2 AND 8 ORDER BY k LIMIT 5",
            "SELECT row_id, k FROM ledger WHERE k BETWEEN 2 AND 8 ORDER BY k DESC LIMIT 4 OFFSET 3",
            "SELECT row_id FROM ledger ORDER BY k LIMIT 12",
            "SELECT row_id FROM ledger ORDER BY k DESC LIMIT 12 OFFSET 5",
            "SELECT row_id, k FROM ledger WHERE k > 3 ORDER BY k ASC LIMIT 5 OFFSET 2",
            "SELECT row_id, k FROM ledger WHERE name = 'name3' ORDER BY k DESC LIMIT 6",
            // Range on the REAL-affinity index and NULL handling.
            "SELECT row_id, k FROM ledger WHERE r BETWEEN 0.25 AND 1.0 ORDER BY r, row_id",
            "SELECT row_id, r FROM ledger WHERE r = 0.75 ORDER BY row_id",
            "SELECT row_id, k FROM ledger WHERE k IS NULL ORDER BY row_id",
            "SELECT row_id, k FROM ledger WHERE k IS NOT NULL ORDER BY k DESC LIMIT 8",
            // Disjunctive and IN ranges.
            "SELECT row_id, k FROM ledger WHERE k < 3 OR k > 6 ORDER BY k, row_id",
            "SELECT row_id, k FROM ledger WHERE k IN (1, 3, 7) ORDER BY k, row_id",
        ],
    );
}

#[test]
fn projection_aggregates_group_and_distinct_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("projection");
    assert_parity(
        "projection/aggregates",
        fixture.db(),
        &[
            // Projection drops columns that are only used by WHERE/ORDER BY.
            "SELECT name FROM ledger WHERE k = 4 ORDER BY row_id",
            "SELECT row_id FROM ledger WHERE name LIKE 'name1%' ORDER BY k, row_id",
            "SELECT tag FROM ledger WHERE k BETWEEN 1 AND 4 ORDER BY row_id",
            "SELECT name, tag FROM ledger WHERE r < 0.5 ORDER BY row_id",
            // Aggregates and GROUP BY with columns outside the output list.
            "SELECT k, count(*) FROM ledger GROUP BY k ORDER BY k",
            "SELECT tag, count(*) FROM ledger WHERE k BETWEEN 1 AND 4 GROUP BY tag ORDER BY tag",
            "SELECT k, count(*), sum(r), min(name), max(tag) FROM ledger GROUP BY k ORDER BY k",
            "SELECT count(*), sum(k), avg(r), total(r) FROM ledger WHERE k > 2",
            "SELECT tag, min(name), max(row_id) FROM ledger GROUP BY tag ORDER BY tag",
            // DISTINCT over indexed and non-indexed columns.
            "SELECT DISTINCT k FROM ledger ORDER BY k",
            "SELECT DISTINCT tag FROM ledger ORDER BY tag",
            "SELECT DISTINCT k, tag FROM ledger ORDER BY k, tag",
            "SELECT count(*) FROM ledger",
            "SELECT row_id, name FROM ledger ORDER BY name, row_id LIMIT 15",
        ],
    );
}

#[test]
fn index_choice_covering_and_not_indexed_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("index-choice");
    assert_parity(
        "index choice/covering",
        fixture.db(),
        &[
            // Explicit INDEXED BY selections.
            "SELECT row_id, k, name FROM ledger INDEXED BY ledger_k_idx WHERE k BETWEEN 1 AND 6",
            "SELECT row_id, k FROM ledger INDEXED BY ledger_k_idx WHERE k = 2 ORDER BY row_id",
            "SELECT row_id, name FROM ledger INDEXED BY ledger_covering_idx WHERE k = 2",
            "SELECT row_id, k, name FROM ledger INDEXED BY ledger_covering_idx WHERE k BETWEEN 2 AND 4 ORDER BY k DESC",
            "SELECT row_id, r FROM ledger INDEXED BY ledger_r_idx WHERE r < 1",
            "SELECT row_id, tag FROM ledger INDEXED BY ledger_tag_k_idx WHERE tag = 'tag1' AND k BETWEEN 1 AND 4 ORDER BY k, row_id",
            // Covering-index scans (only index columns are read).
            "SELECT k, name FROM ledger WHERE k = 3 ORDER BY name",
            "SELECT k, name FROM ledger WHERE k BETWEEN 2 AND 6 ORDER BY k, name",
            "SELECT k FROM ledger WHERE k BETWEEN 2 AND 6 ORDER BY k",
            "SELECT k FROM ledger ORDER BY k DESC LIMIT 5",
            // Rowid alias supplied by a covering index record.
            "SELECT row_id, k FROM ledger WHERE k = 5 ORDER BY row_id",
            "SELECT rowid FROM ledger WHERE k BETWEEN 1 AND 3 ORDER BY rowid",
            // NOT INDEXED forces the table/rowid scan path.
            "SELECT row_id, k, name FROM ledger NOT INDEXED WHERE k BETWEEN 2 AND 4",
            "SELECT row_id FROM ledger NOT INDEXED WHERE k = 3 ORDER BY row_id DESC",
            "SELECT row_id, k FROM ledger NOT INDEXED WHERE k = 3 LIMIT 4 OFFSET 1",
            // SELECT * and rowid alias / pseudo-rowid coverage.
            "SELECT * FROM ledger WHERE k = 3 ORDER BY row_id",
            "SELECT * FROM ledger WHERE row_id BETWEEN 20 AND 30 ORDER BY row_id",
            "SELECT name FROM ledger WHERE row_id = 42",
            "SELECT row_id FROM ledger WHERE row_id BETWEEN 5 AND 15 ORDER BY row_id DESC LIMIT 4",
            "SELECT row_id, k FROM ledger WHERE row_id < 10 ORDER BY row_id LIMIT 3",
            "SELECT row_id, tag FROM ledger WHERE row_id IN (1, 5, 50, 101) ORDER BY row_id",
            "SELECT rowid, row_id FROM ledger WHERE row_id BETWEEN 1 AND 3",
            "SELECT * FROM ledger WHERE row_id IN (1, 5, 50, 101)",
        ],
    );
}

#[test]
fn joins_with_index_probes_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("joins");
    assert_parity(
        "joins/index probes",
        fixture.db(),
        &[
            // Join keys are not in the SELECT list.
            "SELECT l.row_id FROM ledger l JOIN cats c ON c.code = l.tag ORDER BY l.row_id LIMIT 8",
            "SELECT l.row_id, c.label FROM ledger l JOIN cats c ON c.code = l.tag ORDER BY l.row_id, c.code",
            "SELECT l.row_id FROM ledger l JOIN cats c ON c.code = l.tag WHERE l.k BETWEEN 1 AND 3 ORDER BY l.row_id",
            "SELECT c.code, count(*) FROM ledger l JOIN cats c ON c.code = l.tag GROUP BY c.code ORDER BY c.code",
            "SELECT l.row_id, x.note FROM ledger l JOIN links x ON x.ledger_id = l.row_id WHERE l.k = 4 ORDER BY l.row_id, x.id",
            "SELECT l.id, c.rank FROM links l JOIN cats c USING(code) WHERE c.rank >= 2 ORDER BY l.id, c.code",
            "SELECT l.row_id, l.name, c.label FROM ledger l LEFT JOIN cats c ON c.code = l.tag WHERE l.row_id < 12 ORDER BY l.row_id",
            "SELECT l.row_id FROM ledger l JOIN ledger m ON m.row_id = l.k WHERE l.row_id < 8 ORDER BY l.row_id",
            "SELECT l.name, c.label FROM ledger l JOIN cats c ON c.rank = l.k WHERE l.row_id BETWEEN 1 AND 15 ORDER BY l.row_id, c.code",
            "SELECT l.row_id, count(*) FROM ledger l JOIN links x ON x.ledger_id = l.row_id WHERE l.k < 3 GROUP BY l.row_id ORDER BY l.row_id",
            "SELECT l.row_id, c.label FROM ledger l LEFT JOIN cats c ON c.code = l.tag WHERE l.k = 4 ORDER BY l.row_id",
            "SELECT l.row_id, c.label FROM ledger l JOIN cats c ON c.code = l.tag WHERE c.rank IS NULL ORDER BY l.row_id",
        ],
    );
}

#[test]
fn generated_defaults_real_affinity_and_mixed_types_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("generated-mixed");
    assert_parity(
        "generated/defaults/real/mixed",
        fixture.db(),
        &[
            // Generated STORED/VIRTUAL columns and table defaults.
            "SELECT * FROM items WHERE id BETWEEN 10 AND 20 ORDER BY id",
            "SELECT id, k, r, s, tag FROM items WHERE id BETWEEN 1 AND 20 ORDER BY id",
            "SELECT id, stored FROM items WHERE id BETWEEN 10 AND 20 ORDER BY id",
            "SELECT id, virt FROM items WHERE tag = 'red' ORDER BY id LIMIT 10",
            "SELECT id, k, stored, virt FROM items ORDER BY k, id LIMIT 15",
            "SELECT k, count(*), sum(stored) FROM items GROUP BY k ORDER BY k",
            "SELECT id FROM items WHERE stored BETWEEN 4 AND 8 ORDER BY id",
            "SELECT * FROM items WHERE id IN (1, 2, 99, 100, 101) ORDER BY id",
            "SELECT id, k, r, s, tag FROM items WHERE id = 101",
            "SELECT count(*), sum(r) FROM items WHERE r > 1.0",
            "SELECT id, r, typeof(r) FROM items WHERE r BETWEEN 0.5 AND 2.0 ORDER BY r, id LIMIT 12",
            // Defaults and REAL affinity on the projected table/index paths.
            "SELECT row_id, k, r, name, tag FROM ledger WHERE row_id IN (101, 102) ORDER BY row_id",
            "SELECT row_id, r, typeof(r) FROM ledger WHERE r = 1.0 ORDER BY row_id",
            "SELECT row_id, r, typeof(r) FROM ledger WHERE r BETWEEN 0.25 AND 0.5 ORDER BY row_id",
            "SELECT row_id FROM ledger WHERE r < 0.5 ORDER BY r, row_id",
            // Mixed storage classes and duplicate keys in an indexed column.
            "SELECT id, key_col, typeof(key_col) FROM mixed WHERE key_col = 1 ORDER BY id",
            "SELECT id, key_col FROM mixed WHERE key_col IS NULL ORDER BY id",
            "SELECT id, key_col FROM mixed WHERE key_col BETWEEN 0 AND 5 ORDER BY id",
            "SELECT key_col, count(*) FROM mixed GROUP BY key_col ORDER BY key_col",
            "SELECT id, key_col FROM mixed ORDER BY key_col, id",
            "SELECT id, key_col FROM mixed ORDER BY key_col DESC",
            "SELECT id, key_col FROM mixed WHERE key_col < 'b' ORDER BY key_col, id",
            "SELECT id, key_col FROM mixed INDEXED BY mixed_key_idx WHERE key_col > 1 ORDER BY id",
            "SELECT id, key_col FROM mixed NOT INDEXED ORDER BY id LIMIT 5",
            "SELECT id, key_col, payload FROM mixed WHERE key_col = 'abc' ORDER BY id",
            "SELECT id, key_col FROM mixed WHERE key_col = 2",
            "SELECT id, key_col FROM mixed WHERE key_col = '2'",
        ],
    );
}
