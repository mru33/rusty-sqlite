//! Differential parity tests for vectorized table-scan projection and
//! decoding, including the handling of undecoded source columns.
//!
//! Every case runs through both this crate's CLI (`rusty-sqlite`) and the
//! reference SQLite 3.55.0 CLI in `no rust/sqlite3`, against the same fixture
//! database. Process exit status, stdout bytes and stderr bytes must match
//! exactly. Each test owns a fresh database under `/tmp/opencode` and removes
//! it on drop.
//!
//! Coverage:
//! * wide tables with mixed INTEGER / REAL / TEXT / BLOB / NULL values,
//!   defaults, REAL-affinity integer values, an `INTEGER PRIMARY KEY` rowid
//!   alias, and generated `STORED` / `VIRTUAL` columns
//! * partial single-column, out-of-order, repeated and expression projections
//! * aggregates that reference only some columns, WHERE filters on columns
//!   that are not projected, GROUP BY / ORDER BY aliases, `SELECT *`,
//!   `LIMIT` / `OFFSET`, joins and `DISTINCT`
//! * projections where unused columns hold expensive TEXT, BLOB or NULL
//!   values that would corrupt output if the decode mask or output indexes
//!   were misaligned, including exact expected-output checks

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");
const TEMP_ROOT: &str = "/tmp/opencode";

fn oracle_available() -> bool {
    Path::new(SQLITE3).is_file()
}

fn run_cli(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.current_dir(REPO_ROOT).arg(db);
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
        .expect("failed to write SQL to stdin");
    child.wait_with_output().expect("failed to wait for CLI")
}

fn describe(output: &Output) -> String {
    format!(
        "exit={:?} stdout={:?} stderr={:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

/// Compares each query's exact stdout bytes, stderr bytes and exit status
/// against the reference CLI.
fn assert_parity(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!("oracle failed for `{sql}`: {}", describe(&expected)));
            continue;
        }
        let actual = run_cli(OURS, db, sql, None);
        if expected.status.code() != actual.status.code()
            || expected.stdout != actual.stdout
            || expected.stderr != actual.stderr
        {
            failures.push(format!(
                "query: {sql}\n  oracle: {}\n  ours:   {}",
                describe(&expected),
                describe(&actual),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector scan projection parity failures:\n{}",
        failures.join("\n\n")
    );
}

/// Compares exact stdout, stderr and exit status against both the reference
/// CLI and an explicit expected stdout, and also checks `RUSTY_VECTOR=off`
/// agrees with the reference.
fn assert_parity_with_expected(label: &str, db: &Path, cases: &[(&str, &[u8])]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &(sql, expected_stdout) in cases {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!("oracle failed for `{sql}`: {}", describe(&expected)));
            continue;
        }
        if expected.stdout != expected_stdout {
            failures.push(format!(
                "oracle stdout differs from the expected bytes for `{sql}`:\n  \
                 expected: {expected_stdout:?}\n  oracle:   {:?}",
                expected.stdout
            ));
        }
        for (mode, vector_env) in [("default", None), ("off", Some("off"))] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code()
                || expected.stdout != actual.stdout
                || expected.stderr != actual.stderr
            {
                failures.push(format!(
                    "query ({mode}): {sql}\n  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: expected-output projection failures:\n{}",
        failures.join("\n\n")
    );
}

/// Checks the default vector path and `RUSTY_VECTOR=off` both match the
/// reference CLI.
fn assert_parity_on_and_off(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if !expected.status.success() {
            failures.push(format!("oracle failed for `{sql}`: {}", describe(&expected)));
            continue;
        }
        for (mode, vector_env) in [("on", None), ("off", Some("off"))] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code()
                || expected.stdout != actual.stdout
                || expected.stderr != actual.stderr
            {
                failures.push(format!(
                    "query ({mode}): {sql}\n  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: vector on/off projection parity failures:\n{}",
        failures.join("\n\n")
    );
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        assert!(
            oracle_available(),
            "reference sqlite3 not found at {SQLITE3}"
        );
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-vector-scan-projection-parity-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, SEED, None);
        assert!(
            output.status.success(),
            "failed to seed fixture `{name}`: {}",
            describe(&output)
        );
        assert!(
            output.stderr.is_empty(),
            "unexpected seed stderr for fixture `{name}`: {:?}",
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

const SEED: &str = r#"
-- Wide table with 22 columns of mixed storage classes. `id` is a rowid
-- alias, `r_*` have REAL affinity but are seeded with plain integers on some
-- rows, several columns have defaults, and expensive TEXT/BLOB columns sit
-- between and after cheap columns so any decode/index misalignment is visible.
CREATE TABLE wide(
    id INTEGER PRIMARY KEY,
    i_a INTEGER DEFAULT 17,
    r_a REAL DEFAULT 2.5,
    t_a TEXT DEFAULT 'alpha-default',
    b_a BLOB DEFAULT x'dead01',
    i_b INTEGER DEFAULT -23,
    r_b REAL DEFAULT -1.75,
    t_b TEXT DEFAULT 'beta-default',
    b_b BLOB DEFAULT x'0000ff',
    u_a DEFAULT 'u-default',
    expensive TEXT DEFAULT 'expensive-default',
    i_c INTEGER DEFAULT 9,
    r_c REAL DEFAULT 0.125,
    t_c TEXT DEFAULT 'gamma-default',
    b_c BLOB DEFAULT x'10',
    u_b DEFAULT 0,
    expensive2 BLOB DEFAULT x'0102030405',
    i_d INTEGER DEFAULT 5,
    r_d REAL DEFAULT 1e10,
    t_d TEXT DEFAULT 'delta-default',
    b_d BLOB DEFAULT x'ff',
    tail TEXT DEFAULT 'tail-default'
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1050)
INSERT INTO wide(
    id, i_a, r_a, t_a, b_a, i_b, r_b, t_b, b_b, u_a, expensive,
    i_c, r_c, t_c, b_c, u_b, expensive2, i_d, r_d, t_d, b_d, tail
)
SELECT
    i * 3,
    CASE
        WHEN i % 13 = 0 THEN NULL
        WHEN i % 17 = 0 THEN i
        WHEN i % 11 = 0 THEN -i
        ELSE (i % 37) - 18
    END,
    CASE
        WHEN i % 7 = 0 THEN NULL
        WHEN i % 5 = 0 THEN i
        WHEN i % 3 = 0 THEN i * 0.5
        ELSE (i % 19) * 0.25
    END,
    CASE i % 12
        WHEN 0 THEN NULL
        WHEN 1 THEN 'row-' || i
        WHEN 2 THEN 'Ünïcødé-' || i
        WHEN 3 THEN 'nul' || char(0) || 'end'
        WHEN 4 THEN ''
        WHEN 5 THEN 'quote''s-' || i
        ELSE 't' || (i % 23)
    END,
    CASE i % 8
        WHEN 0 THEN NULL
        WHEN 1 THEN x'00'
        WHEN 2 THEN x''
        ELSE x'0102030405060708'
    END,
    CASE
        WHEN i % 11 = 0 THEN NULL
        WHEN i % 6 = 0 THEN i * -2
        ELSE (i % 29) - 14
    END,
    CASE
        WHEN i % 9 = 0 THEN NULL
        WHEN i % 6 = 0 THEN i
        WHEN i % 4 = 0 THEN -i * 0.5
        ELSE (i % 17) * 0.5
    END,
    CASE i % 7
        WHEN 0 THEN NULL
        WHEN 1 THEN 'B-' || i
        WHEN 2 THEN 'nul' || char(0) || 'b'
        WHEN 3 THEN ''
        ELSE 'tb' || (i % 19)
    END,
    CASE i % 6
        WHEN 0 THEN NULL
        WHEN 1 THEN x''
        WHEN 2 THEN x'0000'
        ELSE x'ff00ff'
    END,
    CASE i % 5
        WHEN 0 THEN NULL
        WHEN 1 THEN 'u-default'
        ELSE 'u-' || i
    END,
    CASE i % 10
        WHEN 0 THEN NULL
        WHEN 1 THEN 'expensive-' || hex(zeroblob(32))
        WHEN 2 THEN 'expensive-' || hex(zeroblob(64))
        WHEN 3 THEN 'expensive-nul' || char(0) || 'end-' || i
        ELSE printf('expensive-%d-%s', i, hex(zeroblob(8)))
    END,
    CASE
        WHEN i % 12 = 0 THEN NULL
        WHEN i % 5 = 0 THEN i * 7
        ELSE (i % 41) - 20
    END,
    CASE
        WHEN i % 8 = 0 THEN NULL
        WHEN i % 7 = 0 THEN i
        ELSE (i % 23) * 0.125
    END,
    CASE i % 10
        WHEN 0 THEN NULL
        WHEN 1 THEN 'tc-' || i
        WHEN 2 THEN ''
        ELSE 'tc' || (i % 13)
    END,
    CASE i % 5
        WHEN 0 THEN NULL
        WHEN 1 THEN x'10'
        WHEN 2 THEN x'10203040'
        ELSE x'ff'
    END,
    CASE i % 4
        WHEN 0 THEN NULL
        WHEN 1 THEN 0
        WHEN 2 THEN i
        ELSE -i
    END,
    CASE i % 4
        WHEN 0 THEN NULL
        WHEN 1 THEN zeroblob(16)
        WHEN 2 THEN x'0102030405060708'
        ELSE x''
    END,
    CASE
        WHEN i % 10 = 0 THEN NULL
        ELSE (i % 7) * 3
    END,
    CASE
        WHEN i % 8 = 0 THEN i * 100
        WHEN i % 5 = 0 THEN i * 0.5
        ELSE (i % 11) * 1.25
    END,
    CASE i % 9
        WHEN 0 THEN NULL
        WHEN 1 THEN 'td-' || i
        ELSE 'td' || (i % 11)
    END,
    CASE i % 7
        WHEN 0 THEN NULL
        WHEN 1 THEN x''
        WHEN 2 THEN x'aa00bb'
        ELSE x'55'
    END,
    CASE i % 6
        WHEN 0 THEN NULL
        ELSE 'tail-' || (i % 7)
    END
FROM seq;

INSERT INTO wide(
    id, i_a, r_a, t_a, b_a, i_b, r_b, t_b, b_b, u_a, expensive,
    i_c, r_c, t_c, b_c, u_b, expensive2, i_d, r_d, t_d, b_d, tail
) VALUES
    (-7, 1, 4, 'neg-id', x'00', 2, 9, 'neg-b', x'ff', 'u-neg',
     'expensive-neg', -3, 6, 'tc-neg', x'0a', 1, x'0102', -4, 7,
     'td-neg', x'', 'tail-neg'),
    (2, 999, 999, 'row-two', x'ff', -999, 999, 'two-b', x'00', 'u-two',
     'expensive-two', 999, 999, 'tc-two', x'ff', 999, x'ffff', 999, 999,
     'td-two', x'aa', 'tail-two');

-- Added columns with defaults: rows 1-3 are older records whose trailing
-- columns are absent on disk and must be filled from the schema defaults.
CREATE TABLE defaults_t(
    id INTEGER PRIMARY KEY,
    a INTEGER,
    b TEXT
);
INSERT INTO defaults_t VALUES
    (1, 10, 'one'),
    (2, 20, 'two'),
    (3, NULL, NULL);
ALTER TABLE defaults_t ADD COLUMN c INTEGER DEFAULT 77;
ALTER TABLE defaults_t ADD COLUMN d TEXT DEFAULT 'added-d';
ALTER TABLE defaults_t ADD COLUMN e REAL DEFAULT 2.5;
ALTER TABLE defaults_t ADD COLUMN f BLOB DEFAULT x'0a0b';
INSERT INTO defaults_t(id, a, b) VALUES
    (4, 40, 'four'),
    (5, -1, 'five');
INSERT INTO defaults_t(id, a, b, c) VALUES
    (6, 60, 'six', NULL);
UPDATE defaults_t SET c = 100 WHERE id = 5;

-- Table with generated STORED and VIRTUAL columns (forces the general path,
-- but must still agree exactly for projected subsets and SELECT *).
CREATE TABLE gen(
    id INTEGER PRIMARY KEY,
    qty INTEGER DEFAULT 3,
    price REAL DEFAULT 1.5,
    label TEXT DEFAULT 'item',
    stored_total INTEGER GENERATED ALWAYS AS (qty * CAST(price * 10 AS INTEGER)) STORED,
    virt_label TEXT GENERATED ALWAYS AS (label || ':' || qty) VIRTUAL,
    stored_tag TEXT GENERATED ALWAYS AS (CASE WHEN qty IS NULL THEN 'null' ELSE 'q' || qty END) STORED,
    pad TEXT DEFAULT 'gen-pad'
);
INSERT INTO gen(id, qty, price, label, pad) VALUES
    (1, 2, 1.5, 'alpha', 'p1'),
    (2, 0, 0.0, 'zero', NULL),
    (3, NULL, 2.0, 'nolabel', 'p3'),
    (4, 5, 2, 'four', 'p4'),
    (5, -2, 0.25, '', 'p5'),
    (7, 4, 3, NULL, 'p7');
INSERT INTO gen(id) VALUES (6);

-- Join fixtures with gaps, NULLs and unmatched keys.
CREATE TABLE items(
    id INTEGER PRIMARY KEY,
    sku TEXT,
    color TEXT DEFAULT 'unknown',
    weight REAL DEFAULT 1.0,
    note TEXT,
    pad BLOB
);
INSERT INTO items VALUES
    (1, 'S1', 'red', 1, 'item one', x'01'),
    (2, 'S2', 'blue', 2.5, 'item two', x'0203'),
    (3, 'S3', 'red', 3, NULL, NULL),
    (4, 'S4', 'green', 4.25, 'item four', x''),
    (5, 'S5', 'blue', 5, 'item five', x'ff'),
    (7, 'S7', NULL, 7.5, 'item seven', x'00ff'),
    (9, 'S9', 'red', 9, NULL, x'deadbeef');
CREATE TABLE orders(
    id INTEGER PRIMARY KEY,
    item_id INTEGER,
    qty INTEGER DEFAULT 1,
    price REAL DEFAULT 0.5,
    note TEXT DEFAULT 'order-default',
    blob_col BLOB
);
INSERT INTO orders VALUES
    (1, 1, 2, 1.5, 'first', x'01'),
    (2, 2, 1, 2, 'second', x'02'),
    (3, 2, 3, 3, 'third', NULL),
    (4, 3, 1, 4.5, NULL, x'0304'),
    (5, 5, 5, 5, 'fifth', x'05'),
    (6, NULL, 2, 6.25, 'orphan', x''),
    (7, 7, 4, 7, 'seventh', x'07'),
    (8, 9, 1, 8, 'eighth', NULL),
    (9, 1, 2, 9, 'ninth', x'09'),
    (10, 999, 1, 10, 'unmatched', x'0a');

-- Small alignment fixture with distinct values per column.
CREATE TABLE alignment(
    id INTEGER PRIMARY KEY,
    a INTEGER DEFAULT 11,
    b TEXT DEFAULT 'b-default',
    c BLOB DEFAULT x'00',
    d REAL DEFAULT 1.25,
    e TEXT DEFAULT 'e-default',
    f INTEGER DEFAULT 66,
    g TEXT DEFAULT 'g-default'
);
INSERT INTO alignment(id, a, b, c, d, e, f, g) VALUES
    (1, 101, 'B1', x'0102', 1.5, 'E1', 201, 'G1'),
    (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
    (3, 303, 'B3', x'', 3.5, 'E3', 403, 'G3'),
    (4, -4, 'null-like', x'00ff', 4, 'E4', -44, 'G4'),
    (5, 505, 'B5', x'deadbeef', 5.25, 'E5', 605, 'G5');

CREATE TABLE empty_wide(
    id INTEGER PRIMARY KEY,
    a INTEGER DEFAULT 1,
    b TEXT DEFAULT 'b',
    c REAL DEFAULT 1.5,
    d BLOB DEFAULT x'00',
    e TEXT DEFAULT 'e'
);
CREATE TABLE allnull_wide(
    id INTEGER PRIMARY KEY,
    a INTEGER DEFAULT 1,
    b TEXT DEFAULT 'b',
    c REAL DEFAULT 1.5,
    d BLOB DEFAULT x'00',
    e TEXT DEFAULT 'e'
);
INSERT INTO allnull_wide(id, a, b, c, d, e) VALUES
    (1, NULL, NULL, NULL, NULL, NULL),
    (2, NULL, NULL, NULL, NULL, NULL),
    (10, NULL, NULL, NULL, NULL, NULL);
"#;

#[test]
fn wide_projection_subsets_order_and_expressions() {
    let fixture = Fixture::new("wide_projection");
    let db = fixture.db();
    assert_parity(
        "wide_projection",
        db,
        &[
            // Single columns, including the first, last and expensive middle
            // columns.
            "SELECT id FROM wide ORDER BY id;",
            "SELECT i_a FROM wide ORDER BY id;",
            "SELECT r_a FROM wide ORDER BY id;",
            "SELECT t_a FROM wide ORDER BY id;",
            "SELECT b_a FROM wide ORDER BY id;",
            "SELECT u_a FROM wide ORDER BY id;",
            "SELECT expensive FROM wide ORDER BY id;",
            "SELECT expensive2 FROM wide ORDER BY id;",
            "SELECT i_d FROM wide ORDER BY id;",
            "SELECT t_d FROM wide ORDER BY id;",
            "SELECT tail FROM wide ORDER BY id;",
            // Two-column slices at the beginning, middle and end; these cross
            // the 1024-row batch boundary on the second batch.
            "SELECT id, tail FROM wide ORDER BY id;",
            "SELECT id, expensive FROM wide ORDER BY id;",
            // Out-of-order and repeated projections.
            "SELECT tail, id, t_b, i_a, b_c FROM wide ORDER BY id;",
            "SELECT id, id, t_a, t_a, id FROM wide ORDER BY id;",
            "SELECT t_d, i_b, b_b, r_c, u_b, id FROM wide ORDER BY id;",
            "SELECT b_a, i_c, expensive, t_c, r_b FROM wide ORDER BY id;",
            "SELECT expensive2, tail, expensive2, tail FROM wide ORDER BY id;",
            // Expressions over selected columns while other columns remain
            // undecoded.
            "SELECT id, t_a || '|' || i_c, typeof(r_a), typeof(i_a), length(expensive), hex(substr(b_a, 1, 2)) FROM wide WHERE id BETWEEN -7 AND 12 ORDER BY id;",
            "SELECT id, coalesce(t_a, '<NULL>'), coalesce(expensive, '<NULL>'), coalesce(u_b, -1), coalesce(r_c, 0.0) FROM wide WHERE id IN (-7, 2, 3, 6, 9) ORDER BY id;",
            "SELECT id, i_a + i_c, r_a * 2, abs(i_b), upper(t_b), printf('%s:%d', tail, id) FROM wide WHERE id % 6 = 0 ORDER BY id LIMIT 20;",
            "SELECT id, CASE WHEN t_a IS NULL THEN 'missing' WHEN length(t_a) = 0 THEN 'empty' ELSE substr(t_a, 1, 4) END, CASE typeof(b_a) WHEN 'blob' THEN length(b_a) ELSE -1 END, CASE WHEN r_c > 2 THEN 'big' ELSE 'small' END FROM wide ORDER BY id LIMIT 30;",
            "SELECT id, i_d, i_d, t_c AS alias_c, t_c FROM wide WHERE id < 30 ORDER BY alias_c, id;",
            "SELECT id, quote(t_a), quote(b_a), quote(u_a), quote(r_a), quote(expensive) FROM wide WHERE id IN (-7, 2, 3, 4, 5) ORDER BY id;",
            "SELECT id, nullif(t_d, 'td1'), ifnull(b_b, x'00'), hex(coalesce(b_d, x'ff')) FROM wide WHERE id IN (2, 3, 6, 9) ORDER BY id;",
            "SELECT id, typeof(i_a), typeof(r_b), typeof(t_c), typeof(b_d), typeof(u_b), typeof(expensive2) FROM wide WHERE id IN (-7, 2, 3) ORDER BY id;",
            // Constants without reading any declared column.
            "SELECT 1, 'x' FROM wide WHERE id < 15;",
            // LIMIT / OFFSET with and without ORDER BY.
            "SELECT id, tail FROM wide ORDER BY id LIMIT 10;",
            "SELECT id, tail FROM wide ORDER BY id LIMIT 10 OFFSET 1045;",
            "SELECT id, i_a, tail FROM wide ORDER BY id LIMIT 12 OFFSET 1018;",
            "SELECT id, t_a, i_a FROM wide ORDER BY t_a DESC, id DESC LIMIT 15;",
            "SELECT id, i_a FROM wide WHERE i_a IS NOT NULL ORDER BY i_a, id LIMIT 25 OFFSET 7;",
            "SELECT * FROM wide ORDER BY id LIMIT 12;",
            // SELECT * over specific special rows and the wide shape.
            "SELECT * FROM wide WHERE id IN (2, 3) ORDER BY id;",
            "SELECT wide.* FROM wide WHERE id = -7;",
            "SELECT wide.*, id AS id_again FROM wide WHERE id IN (-7, 2) ORDER BY id;",
        ],
    );
}

#[test]
fn wide_aggregates_filters_group_order_aliases_and_distinct() {
    let fixture = Fixture::new("wide_aggregates");
    let db = fixture.db();
    assert_parity(
        "wide_aggregates",
        db,
        &[
            // Aggregates that reference only some columns, including count(*)
            // which reads no column at all.
            "SELECT count(*) FROM wide;",
            "SELECT count(*), count(i_a), count(r_a), count(t_a), count(b_a), count(expensive) FROM wide;",
            "SELECT sum(i_a), total(r_a), avg(r_c), min(t_b), max(t_d), min(b_a), max(expensive) FROM wide;",
            "SELECT sum(i_b), avg(i_b), min(i_b), max(i_b), count(i_b), total(i_a) FROM wide WHERE i_b IS NOT NULL;",
            "SELECT count(DISTINCT i_a), count(DISTINCT t_a), count(DISTINCT expensive) FROM wide;",
            // GROUP BY and ORDER BY aliases.
            "SELECT i_a AS grp, count(*) AS c, sum(i_c) AS s, min(t_a) AS mn, max(expensive) AS mx FROM wide GROUP BY grp ORDER BY grp;",
            "SELECT i_a % 7 AS bucket, count(*) AS c, total(r_c) AS total_r, max(b_a) AS max_blob FROM wide GROUP BY bucket ORDER BY bucket;",
            "SELECT coalesce(t_a, '<null>') AS label, count(*) AS n, sum(i_b) AS s FROM wide GROUP BY label ORDER BY n DESC, label LIMIT 15;",
            "SELECT i_d AS g, count(*) AS c, avg(r_a) AS avg_r FROM wide GROUP BY g HAVING c > 50 ORDER BY avg_r DESC, g;",
            "SELECT i_a AS k, count(*) AS c, sum(i_c) AS s FROM wide GROUP BY k ORDER BY s DESC, k LIMIT 10;",
            "SELECT t_a AS label, count(*) AS n FROM wide GROUP BY label ORDER BY n DESC, label LIMIT 12;",
            "SELECT id, i_a AS k FROM wide WHERE i_a IS NOT NULL ORDER BY k, id LIMIT 20;",
            "SELECT i_a AS k, count(*) AS c FROM wide GROUP BY k ORDER BY c DESC, k LIMIT 10;",
            // WHERE filters on columns that are not projected.
            "SELECT id, tail FROM wide WHERE i_a = 5 ORDER BY id;",
            "SELECT t_a FROM wide WHERE i_c BETWEEN 3 AND 6 AND r_a >= 1.0 ORDER BY id LIMIT 40;",
            "SELECT id FROM wide WHERE expensive IS NOT NULL AND t_a IS NULL ORDER BY id;",
            "SELECT id, id FROM wide WHERE b_a IS NULL AND i_b < 0 ORDER BY id;",
            "SELECT id, t_c FROM wide WHERE t_b LIKE 't1%' ORDER BY id;",
            "SELECT id FROM wide WHERE i_d IN (5, 9, 17) AND r_d > 100 ORDER BY id LIMIT 30;",
            "SELECT id, u_a FROM wide WHERE u_b = 0 ORDER BY id LIMIT 20;",
            "SELECT id, u_a FROM wide WHERE u_a = 'u-default' ORDER BY id LIMIT 20;",
            "SELECT count(*) FROM wide WHERE i_a = 5;",
            "SELECT count(*) FROM wide WHERE t_a = 'row-3';",
            "SELECT count(*) FROM wide WHERE expensive IS NULL;",
            "SELECT id, expensive FROM wide WHERE r_a = 5.0 ORDER BY id LIMIT 20;",
            // DISTINCT projections, including mixed storage classes.
            "SELECT DISTINCT i_a FROM wide ORDER BY i_a;",
            "SELECT DISTINCT typeof(r_a), typeof(b_a) FROM wide ORDER BY 1, 2;",
            "SELECT DISTINCT t_a FROM wide ORDER BY t_a LIMIT 20;",
            "SELECT DISTINCT i_a, i_d FROM wide ORDER BY 1, 2 LIMIT 30;",
            "SELECT DISTINCT t_d, b_d FROM wide ORDER BY 1, 2 LIMIT 25;",
            // More WHERE / GROUP BY interactions on subset columns.
            "SELECT i_c % 3 AS mod3, count(*) AS n, min(t_d) AS mn, max(t_d) AS mx FROM wide WHERE b_c IS NOT NULL GROUP BY mod3 ORDER BY mod3;",
            "SELECT i_a < 0 AS negative, count(*), sum(i_b), avg(r_c) FROM wide GROUP BY negative ORDER BY negative;",
            "SELECT tail, count(*), total(r_d) FROM wide GROUP BY tail ORDER BY tail;",
        ],
    );
}

#[test]
fn defaults_real_affinity_rowid_alias_and_generated_columns() {
    let fixture = Fixture::new("defaults_generated");
    let db = fixture.db();
    assert_parity(
        "defaults_generated",
        db,
        &[
            // Defaults on columns added after earlier rows were stored.
            "SELECT * FROM defaults_t ORDER BY id;",
            "SELECT id, f FROM defaults_t ORDER BY id;",
            "SELECT f, e, d, c FROM defaults_t ORDER BY id;",
            "SELECT id, b, d, e FROM defaults_t WHERE d = 'added-d' ORDER BY id;",
            "SELECT id, c FROM defaults_t WHERE c IS NULL ORDER BY id;",
            "SELECT count(*), count(c), count(d), count(e), count(f), sum(c) FROM defaults_t;",
            // Rowid aliases.
            "SELECT id, rowid, _rowid_, oid FROM wide WHERE id IN (-7, 2, 3, 6, 9) ORDER BY id;",
            "SELECT rowid, id FROM wide ORDER BY rowid LIMIT 5;",
            "SELECT rowid, id FROM wide WHERE rowid > 3130 ORDER BY rowid;",
            "SELECT id, rowid FROM wide WHERE id = -7;",
            "SELECT id FROM wide WHERE rowid = 2;",
            "SELECT id, rowid FROM wide WHERE rowid IN (2, 3, 3135) ORDER BY rowid;",
            // REAL affinity applied to integer-looking stored values and
            // integer values in other REAL-affinity columns.
            "SELECT id, r_a, typeof(r_a), r_b, typeof(r_b), r_c, typeof(r_c), r_d, typeof(r_d) FROM wide WHERE id IN (-7, 2, 3, 4, 5, 6, 7, 8) ORDER BY id;",
            "SELECT id, r_a FROM wide WHERE r_a = 5.0 ORDER BY id LIMIT 10;",
            "SELECT sum(r_a), total(r_a), avg(r_a), min(r_a), max(r_a) FROM wide WHERE r_a BETWEEN 0.0 AND 5.0;",
            "SELECT typeof(r_a), count(*) FROM wide GROUP BY typeof(r_a) ORDER BY 1;",
            "SELECT id, r_a, typeof(r_a) FROM wide WHERE typeof(r_a) = 'real' AND r_a = CAST(r_a AS INTEGER) ORDER BY id LIMIT 15;",
            "SELECT id, r_d, typeof(r_d) FROM wide WHERE id IN (40, 80, 120, 160) ORDER BY id;",
            // Generated STORED / VIRTUAL columns.
            "SELECT * FROM gen ORDER BY id;",
            "SELECT id, stored_total FROM gen ORDER BY id;",
            "SELECT id, virt_label FROM gen ORDER BY id;",
            "SELECT id, stored_tag FROM gen ORDER BY id;",
            "SELECT id, virt_label, stored_total, label, qty, price FROM gen ORDER BY id;",
            "SELECT id, pad, stored_total FROM gen WHERE stored_total > 20 ORDER BY id;",
            "SELECT label, count(*), sum(stored_total), min(virt_label), max(stored_tag) FROM gen GROUP BY label ORDER BY label;",
            "SELECT id, stored_total + qty FROM gen ORDER BY id LIMIT 3 OFFSET 2;",
            "SELECT count(*), sum(stored_total), total(price), min(virt_label), max(stored_tag) FROM gen;",
        ],
    );
}

#[test]
fn joins_distinct_limit_offset_empty_and_all_null() {
    let fixture = Fixture::new("joins_empty");
    let db = fixture.db();
    assert_parity(
        "joins_empty",
        db,
        &[
            // Joins projecting subsets of columns, including columns not
            // used by the join condition.
            "SELECT o.id, i.sku, o.qty FROM orders o JOIN items i ON i.id = o.item_id ORDER BY o.id;",
            "SELECT i.sku, o.note, o.blob_col FROM orders o JOIN items i ON i.id = o.item_id WHERE o.qty >= 2 ORDER BY o.id;",
            "SELECT o.id, i.pad, o.blob_col FROM orders o JOIN items i ON i.id = o.item_id WHERE i.color = 'red' ORDER BY o.id;",
            "SELECT i.sku, count(*), sum(o.qty), total(o.price), min(o.note), max(i.note) FROM orders o JOIN items i ON i.id = o.item_id GROUP BY i.sku ORDER BY i.sku;",
            "SELECT i.color AS color, count(*) AS n, sum(o.qty) AS q FROM orders o JOIN items i ON i.id = o.item_id GROUP BY color ORDER BY q DESC, color;",
            "SELECT o.id, o.note, i.sku FROM orders o LEFT JOIN items i ON i.id = o.item_id ORDER BY o.id;",
            "SELECT o.id, i.note FROM items i LEFT JOIN orders o ON o.item_id = i.id ORDER BY i.id, o.id;",
            "SELECT o.id, i.sku FROM orders o JOIN items i ON i.id = o.item_id WHERE i.note IS NULL ORDER BY o.id;",
            "SELECT o.id, i.sku FROM orders o JOIN items i ON i.id = o.item_id ORDER BY o.id LIMIT 4 OFFSET 2;",
            "SELECT DISTINCT i.color FROM orders o JOIN items i ON i.id = o.item_id ORDER BY i.color;",
            "SELECT o.id, o.qty * o.price, coalesce(i.note, '-') FROM orders o LEFT JOIN items i ON i.id = o.item_id ORDER BY o.id;",
            "SELECT i.sku, o.id, i.pad FROM orders o JOIN items i ON i.id = o.item_id WHERE i.pad IS NOT NULL ORDER BY o.id;",
            // DISTINCT + LIMIT/OFFSET.
            "SELECT DISTINCT i_a FROM wide ORDER BY i_a LIMIT 5 OFFSET 3;",
            // Empty table projections, aggregates and filters.
            "SELECT * FROM empty_wide;",
            "SELECT id, a, b, c, d, e FROM empty_wide ORDER BY id;",
            "SELECT count(*) FROM empty_wide;",
            "SELECT count(*), count(a), sum(a), total(c), min(b), max(e), min(d) FROM empty_wide;",
            "SELECT id, e FROM empty_wide WHERE a = 1 ORDER BY id;",
            // All-NULL data columns with non-NULL rowid alias.
            "SELECT * FROM allnull_wide ORDER BY id;",
            "SELECT id, e, a FROM allnull_wide ORDER BY id;",
            "SELECT count(*), count(a), count(b), count(c), count(d), count(e), sum(a), total(c), min(b), max(e), min(d) FROM allnull_wide;",
            "SELECT id, coalesce(a, -1), coalesce(b, '<null>'), coalesce(c, 0.0), coalesce(e, 'none') FROM allnull_wide ORDER BY id;",
            "SELECT id FROM allnull_wide ORDER BY id LIMIT 2 OFFSET 1;",
            "SELECT DISTINCT a FROM allnull_wide ORDER BY a;",
            "SELECT a, count(*) FROM allnull_wide GROUP BY a ORDER BY a;",
            "SELECT id, b FROM allnull_wide WHERE b IS NULL ORDER BY id;",
        ],
    );
}

#[test]
fn unused_and_expensive_columns_keep_alignment() {
    let fixture = Fixture::new("alignment");
    let db = fixture.db();
    let cases: &[(&str, &[u8])] = &[
        (
            "SELECT id, g FROM alignment ORDER BY id;",
            b"1|G1\n2|\n3|G3\n4|G4\n5|G5\n",
        ),
        (
            "SELECT g, id FROM alignment ORDER BY id;",
            b"G1|1\n|2\nG3|3\nG4|4\nG5|5\n",
        ),
        (
            "SELECT id, d, f FROM alignment ORDER BY id;",
            b"1|1.5|201\n2||\n3|3.5|403\n4|4.0|-44\n5|5.25|605\n",
        ),
        (
            "SELECT b, a, c, e FROM alignment ORDER BY id;",
            b"B1|101|^A^B|E1\n|||\nB3|303||E3\nnull-like|-4|^@\xff|E4\nB5|505|\xde\xad\xbe\xef|E5\n",
        ),
        (
            "SELECT id, f FROM alignment WHERE b IS NULL OR a < 0 ORDER BY id;",
            b"2|\n4|-44\n",
        ),
        (
            "SELECT count(*), count(a), sum(f), min(g), max(g) FROM alignment;",
            b"5|4|1165|G1|G5\n",
        ),
        (
            "SELECT id, b, g, a FROM alignment ORDER BY id LIMIT 3 OFFSET 1;",
            b"2|||\n3|B3|G3|303\n4|null-like|G4|-4\n",
        ),
        (
            "SELECT id, g FROM alignment ORDER BY g DESC;",
            b"5|G5\n4|G4\n3|G3\n1|G1\n2|\n",
        ),
        (
            "SELECT id, quote(e) FROM alignment WHERE id IN (2, 4) ORDER BY id;",
            b"2|NULL\n4|'E4'\n",
        ),
        (
            "SELECT id, c FROM alignment ORDER BY id;",
            b"1|^A^B\n2|\n3|\n4|^@\xff\n5|\xde\xad\xbe\xef\n",
        ),
        (
            "SELECT id, a, b, c, d, e, f, g FROM alignment ORDER BY id;",
            b"1|101|B1|^A^B|1.5|E1|201|G1\n2|||||||\n3|303|B3||3.5|E3|403|G3\n4|-4|null-like|^@\xff|4.0|E4|-44|G4\n5|505|B5|\xde\xad\xbe\xef|5.25|E5|605|G5\n",
        ),
    ];
    assert_parity_with_expected("alignment_expected", db, cases);

    // Additional wide-table projections where the unused columns hold long
    // TEXT, NUL-containing TEXT, BLOB and NULL values.
    assert_parity(
        "alignment_wide",
        db,
        &[
            "SELECT id, tail FROM wide WHERE id >= 3135 ORDER BY id;",
            "SELECT id, expensive FROM wide WHERE id IN (-7, 2, 3, 6) ORDER BY id;",
            "SELECT id, length(expensive), length(expensive2), t_d FROM wide WHERE id IN (-7, 2, 3, 6, 9, 12) ORDER BY id;",
            "SELECT id, b_a, expensive, tail FROM wide WHERE id IN (2, 3, 4, 5) ORDER BY id;",
            "SELECT id, expensive2, b_d FROM wide WHERE id IN (3, 6, 9, 12) ORDER BY id;",
            "SELECT id, tail FROM wide WHERE expensive IS NOT NULL AND expensive2 IS NOT NULL ORDER BY id LIMIT 20;",
            "SELECT id, t_d FROM wide WHERE expensive LIKE 'expensive-1%' ORDER BY id LIMIT 20;",
            "SELECT id, t_d FROM wide WHERE expensive IS NULL ORDER BY id LIMIT 20;",
            "SELECT id, t_d FROM wide WHERE expensive2 IS NULL AND b_d IS NULL ORDER BY id LIMIT 20;",
            "SELECT id, i_a FROM wide WHERE tail = 'tail-default' AND t_c = 'gamma-default' ORDER BY id LIMIT 20;",
            "SELECT id, expensive FROM wide ORDER BY id DESC LIMIT 7;",
        ],
    );

    assert_parity_on_and_off(
        "alignment_on_off",
        db,
        &[
            "SELECT id, g FROM alignment ORDER BY id;",
            "SELECT b, a, c, e FROM alignment ORDER BY id;",
            "SELECT id, tail FROM wide WHERE id >= 3135 ORDER BY id;",
            "SELECT id, expensive FROM wide WHERE id IN (-7, 2, 3, 6) ORDER BY id;",
            "SELECT id, b_a, expensive, tail FROM wide WHERE id IN (2, 3, 4, 5) ORDER BY id;",
            "SELECT sum(i_a), total(r_a), avg(r_c), min(t_b), max(t_d), min(b_a), max(expensive) FROM wide;",
            "SELECT i_a % 7 AS bucket, count(*) AS c, total(r_c) AS total_r, max(b_a) AS max_blob FROM wide GROUP BY bucket ORDER BY bucket;",
            "SELECT id, t_a FROM wide WHERE i_c BETWEEN 3 AND 6 LIMIT 5;",
            "SELECT id, a, b, c, d, e, f, g FROM alignment ORDER BY id LIMIT 4;",
        ],
    );
}
