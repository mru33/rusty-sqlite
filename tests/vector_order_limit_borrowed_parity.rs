//! Differential parity tests for the borrowed raw ORDER BY heap path added in
//! commit 3e5febd ("Compare ORDER BY heap keys from borrowed record fields")
//! in `src/exec/query/select.rs`.
//!
//! The oracle is the reference SQLite 3.55.0 CLI in `no rust/sqlite3`.  Every
//! query is sent to both CLIs against the same fixture database and the exact
//! stdout bytes, stderr bytes and process exit status are compared.  Fixtures
//! are seeded by the oracle, live under `/tmp/opencode`, and are removed when
//! the fixture is dropped.
//!
//! The borrowed heap path is selected only for small `LIMIT + OFFSET` windows
//! (`1..=1024`) over direct stored columns with BINARY collation, UTF-8 text,
//! no WHERE filter, no column defaults, no generated columns, no REAL
//! affinity, and without decoding a rowid-alias column.  The tests below cover
//! both that path and the surrounding fallbacks.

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
            // Keep the vector path in its default (enabled) state even when
            // the caller's shell disables it.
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
    format!(
        "exit={:?} stdout_len={} stdout={:?} stderr_len={} stderr={:?}",
        output.status.code(),
        output.stdout.len(),
        String::from_utf8_lossy(&output.stdout),
        output.stderr.len(),
        String::from_utf8_lossy(&output.stderr),
    )
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str, seed: &str) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-vector-order-limit-borrowed-{}-{id}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, seed, None);
        if !output.status.success() || !output.stderr.is_empty() {
            let _ = fs::remove_dir_all(&dir);
            panic!(
                "failed to seed fixture `{name}` with the reference sqlite3:\n{}",
                describe(&output)
            );
        }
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

/// Replaces one exact byte sequence in a database file.  Used to store a real
/// IEEE-754 NaN in a REAL record, which SQLite SQL alone normalizes to NULL.
fn patch_bytes(db: &Path, needle: &[u8], replacement: &[u8]) {
    assert_eq!(
        needle.len(),
        replacement.len(),
        "replacement must have the same length"
    );
    let mut bytes = fs::read(db).expect("failed to read database for patching");
    let mut positions = Vec::new();
    if needle.len() <= bytes.len() {
        for (index, window) in bytes.windows(needle.len()).enumerate() {
            if window == needle {
                positions.push(index);
            }
        }
    }
    assert_eq!(
        positions.len(),
        1,
        "expected exactly one occurrence of the stored REAL value in {db:?}"
    );
    let start = positions[0];
    bytes[start..start + replacement.len()].copy_from_slice(replacement);
    fs::write(db, bytes).expect("failed to write patched database");
}

fn nan_fixture() -> Fixture {
    let fixture = Fixture::new("nan", NAN_SEED);
    patch_bytes(
        fixture.db(),
        &1.234_567_890_123_456e-200_f64.to_be_bytes(),
        &f64::NAN.to_be_bytes(),
    );
    fixture
}

/// Compares exact exit status, stdout bytes and stderr bytes in both the
/// default vector configuration and with the vector path disabled.
fn assert_parity(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        for (mode, vector_env) in [("default", None), ("off", Some("off"))] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code()
                || expected.stdout != actual.stdout
                || expected.stderr != actual.stderr
            {
                failures.push(format!(
                    "{label}: mismatch (mode={mode}) for SQL:\n{sql}  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: {} vector ORDER BY/LIMIT borrowed parity failure(s):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// Like [`assert_parity`] but requires the oracle to reject the query, and
/// still compares the exact failing exit status, stdout and stderr bytes.
fn assert_error_parity(label: &str, db: &Path, queries: &[&str]) {
    assert!(
        oracle_available(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = run_cli(SQLITE3, db, sql, None);
        if expected.status.success() {
            failures.push(format!(
                "{label}: oracle unexpectedly succeeded for SQL:\n{sql}  oracle: {}",
                describe(&expected),
            ));
            continue;
        }
        for (mode, vector_env) in [("default", None), ("off", Some("off"))] {
            let actual = run_cli(OURS, db, sql, vector_env);
            if expected.status.code() != actual.status.code()
                || expected.stdout != actual.stdout
                || expected.stderr != actual.stderr
            {
                failures.push(format!(
                    "{label}: error mismatch (mode={mode}) for SQL:\n{sql}  oracle: {}\n  ours:   {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: {} vector ORDER BY/LIMIT borrowed error parity failure(s):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// 1300 generated rows plus two tails.  Integer primary key is a rowid alias,
/// so borrowed-path queries deliberately project other columns.  TEXT, BLOB,
/// INTEGER, REAL and NULL storage classes are present in `m`; `s` contains
/// Unicode, embedded NUL and case variants; `extra` is added without a DEFAULT
/// so older rows have a missing trailing field.
const MAIN_SEED: &str = "
CREATE TABLE main_t(
    id INTEGER PRIMARY KEY,
    tag TEXT,
    g INTEGER,
    v INTEGER,
    s TEXT COLLATE BINARY,
    u TEXT,
    m,
    b BLOB
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1300)
INSERT INTO main_t(id, tag, g, v, s, u, m, b)
SELECT i,
       printf('row%04d', i),
       CASE WHEN i % 9 = 0 THEN NULL ELSE (i * 3) % 7 END,
       CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 17) % 101 END,
       CASE WHEN i % 13 = 0 THEN NULL
            WHEN i % 17 = 0 THEN 'Z' || printf('%02d', i % 5)
            WHEN i % 19 = 0 THEN 'é' || printf('%02d', i % 7)
            WHEN i % 23 = 0 THEN 'A' || char(0) || 'B' || printf('%02d', i % 3)
            ELSE printf('s%03d', (i * 13) % 211) END,
       CASE WHEN i % 5 = 0 THEN 'MiXeD' || printf('%02d', i % 11)
            WHEN i % 7 = 0 THEN 'mixed' || printf('%02d', i % 11)
            ELSE NULL END,
       CASE WHEN i % 8 = 0 THEN (i / 3.0)
            WHEN i % 4 = 0 THEN 'T' || printf('%03d', i % 37)
            WHEN i % 6 = 0 THEN i - 650
            WHEN i % 10 = 0 THEN NULL
            ELSE CAST(i % 29 AS BLOB) END,
       CASE WHEN i % 3 = 0 THEN x'00ff10'
            WHEN i % 5 = 0 THEN x''
            WHEN i % 7 = 0 THEN x'610062'
            WHEN i % 11 = 0 THEN x'00'
            ELSE NULL END
FROM seq;
ALTER TABLE main_t ADD COLUMN extra TEXT;
INSERT INTO main_t(id, tag, g, v, s, u, m, b, extra)
VALUES (1301, 'tail1', 4, 7, 'é', 'MiXeD01', -99, x'61', 'present'),
       (1302, 'tail2', 0, 100, 'A' || char(0) || 'B', 'mixed02', 'last', NULL, 'present');
";

const MISSING_SEED: &str = "
CREATE TABLE missing_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER);
INSERT INTO missing_t VALUES
 (1,'a',5),(2,'b',1),(3,'c',5),(4,'d',NULL),(5,'e',2),(6,'f',1);
ALTER TABLE missing_t ADD COLUMN extra TEXT;
INSERT INTO missing_t VALUES
 (7,'g',3,'present'),(8,'h',1,'z'),(9,'i',NULL,'present');
";

const MIXED_SEED: &str = "
CREATE TABLE mixed(id INTEGER PRIMARY KEY, tag TEXT, m, k);
INSERT INTO mixed VALUES
 (1,'int',42,1),
 (2,'real',3.5,2),
 (3,'text','apple',3),
 (4,'blob',x'0102',4),
 (5,'null',NULL,5),
 (6,'negint',-7,6),
 (7,'blobnul',x'00',7),
 (8,'textZ','Z',8),
 (9,'realint',42.0,9),
 (10,'posinf',1e999,10),
 (11,'emptytext','',11),
 (12,'blobff',x'ff00',12),
 (13,'unicode','é',13),
 (14,'negzero',-0.0,14),
 (15,'text10','10',15),
 (16,'int10',10,16),
 (17,'textapple2','apple',17),
 (18,'texta',x'61',18),
 (19,'tiny',0.0000001,19),
 (20,'capA','Apple',20),
 (21,'null2',NULL,21),
 (22,'embnul',x'610062',22),
 (23,'space','  space',23),
 (24,'bigint',9007199254740993,24),
 (25,'neginf',-1e999,25),
 (26,'emptyblob',x'',26),
 (27,'unicode2','é',27),
 (28,'zero',0,28),
 (29,'text0','0',29),
 (30,'real35',3.5,30),
 (31,'blobmix',x'610a7c62',31),
 (32,'embnultext','a'||char(0)||'b',32),
 (33,'negreal',-123.5,33),
 (34,'inftext','Inf',34);
";

const NAN_SEED: &str = "
CREATE TABLE nan_t(id INTEGER PRIMARY KEY, tag TEXT, m);
INSERT INTO nan_t VALUES
 (1,'int',-5),
 (2,'zero',0),
 (3,'nan',1.234567890123456e-200),
 (4,'posinf',1e999),
 (5,'neginf',-1e999),
 (6,'negzero',-0.0),
 (7,'text','é'||char(0)||'tail'),
 (8,'blob',x'00ff'),
 (9,'null',NULL),
 (10,'real',2.5);
";

const COLL_SEED: &str = "
CREATE TABLE coll_t(
    id INTEGER PRIMARY KEY,
    tag TEXT,
    s TEXT COLLATE NOCASE,
    r TEXT COLLATE RTRIM,
    b TEXT COLLATE BINARY
);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 1100)
INSERT INTO coll_t(id, tag, s, r, b)
SELECT i,
       printf('c%04d', i),
       CASE WHEN i % 13 = 0 THEN NULL
            WHEN i % 3 = 0 THEN printf('Alpha%02d', i % 17)
            WHEN i % 3 = 1 THEN printf('alpha%02d', i % 17)
            ELSE printf('ALPHA%02d', i % 17) END,
       CASE WHEN i % 17 = 0 THEN NULL
            ELSE printf('r%02d', i % 11) || substr('   ', 1, i % 4) END,
       CASE WHEN i % 19 = 0 THEN NULL
            WHEN i % 5 = 0 THEN 'A' || char(0) || 'B'
            ELSE printf('B%02d', i % 13) END
FROM seq;
";

const FALLBACK_SEED: &str = "
CREATE TABLE q(id INTEGER PRIMARY KEY, tag TEXT, g INTEGER, v INTEGER, s TEXT, m);
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 60)
INSERT INTO q(id, tag, g, v, s, m)
SELECT i,
       printf('r%02d', i),
       i % 3,
       CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 7) % 23 END,
       CASE WHEN i % 5 = 0 THEN 'Text' || printf('%02d', i % 4)
            WHEN i % 7 = 0 THEN 'text' || printf('%02d', i % 4)
            ELSE 't' || printf('%02d', i) END,
       CASE WHEN i % 4 = 0 THEN i - 30 ELSE 'v' || printf('%02d', i % 9) END
FROM seq;
CREATE TABLE p(id INTEGER PRIMARY KEY, qid INTEGER, w INTEGER, label TEXT);
INSERT INTO p VALUES
 (101,1,70,'p1'),(102,2,60,'p2'),(103,3,50,'p3'),(104,4,40,'p4'),
 (105,5,90,'p5'),(106,6,20,'p6'),(107,7,10,'p7'),(108,8,80,'p8'),
 (109,9,30,'p9'),(110,10,45,'p10'),(111,11,55,'p11'),(112,12,65,'p12'),
 (113,13,15,'p13'),(114,14,85,'p14'),(115,15,25,'p15'),(116,16,35,'p16');
CREATE TABLE real_t(id INTEGER PRIMARY KEY, tag TEXT, r REAL, v INTEGER);
INSERT INTO real_t VALUES
 (1,'one',1,3),
 (2,'onehalf',1.5,1),
 (3,'text','2.5',2),
 (4,'null',NULL,NULL),
 (5,'neg',-3.25,5),
 (6,'inf',1e999,4),
 (7,'big',123456789.5,6),
 (8,'zero',-0.0,0);
CREATE TABLE defaults_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER, note TEXT DEFAULT 'fallback');
INSERT INTO defaults_t(id, tag, v, note) VALUES
 (1,'a',3,'stored'),(2,'b',1,'stored'),(3,'c',2,'stored'),
 (4,'d',1,'stored'),(5,'e',3,'stored');
CREATE TABLE defaults_null_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER, dflt TEXT DEFAULT NULL);
INSERT INTO defaults_null_t(id, tag, v, dflt) VALUES
 (1,'a',2,'x'),(2,'b',1,'y'),(3,'c',2,'z'),(4,'d',1,'w');
CREATE TABLE added_default_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER);
INSERT INTO added_default_t VALUES (1,'a',3),(2,'b',1),(3,'c',2),(4,'d',1),(5,'e',2);
ALTER TABLE added_default_t ADD COLUMN extra TEXT DEFAULT 'filled';
INSERT INTO added_default_t VALUES (6,'f',4,'explicit');
CREATE TABLE gen_t(
  id INTEGER PRIMARY KEY,
  tag TEXT,
  v INTEGER,
  doubled INTEGER GENERATED ALWAYS AS (v * 2) VIRTUAL,
  stored_doubled INTEGER GENERATED ALWAYS AS (v * 3) STORED
);
INSERT INTO gen_t(id, tag, v) VALUES
 (1,'a',3),(2,'b',1),(3,'c',2),(4,'d',1),(5,'e',3);
";

#[test]
fn direct_binary_order_limit_heap_large_windows_ties_and_nulls() {
    let fixture = Fixture::new("direct", MAIN_SEED);
    let db = fixture.db();
    assert_parity(
        "direct",
        db,
        &[
            // Single-column direct BINARY keys, ASC/DESC, small heap windows.
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 5;\n",
            "SELECT tag, v FROM main_t ORDER BY v ASC LIMIT 5;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC LIMIT 5;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC LIMIT 7 OFFSET 3;\n",
            "SELECT tag, s FROM main_t ORDER BY s LIMIT 8;\n",
            "SELECT tag, s FROM main_t ORDER BY s DESC LIMIT 8 OFFSET 2;\n",
            "SELECT tag, m FROM main_t ORDER BY m LIMIT 10;\n",
            "SELECT tag, m FROM main_t ORDER BY m DESC LIMIT 10;\n",
            "SELECT tag, b FROM main_t ORDER BY b LIMIT 8;\n",
            "SELECT tag, b FROM main_t ORDER BY b DESC LIMIT 8 OFFSET 2;\n",
            // Ties: few `g` values, many `v` duplicates, and scan-order stability.
            "SELECT tag, g, v FROM main_t ORDER BY g LIMIT 12;\n",
            "SELECT tag, g, v FROM main_t ORDER BY g DESC LIMIT 12;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 12;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC LIMIT 12 OFFSET 4;\n",
            "SELECT tag, g, v FROM main_t ORDER BY g, v LIMIT 10;\n",
            "SELECT tag, g, v FROM main_t ORDER BY g DESC, v ASC LIMIT 10 OFFSET 6;\n",
            // Multi-column direct keys with mixed direction, text, Unicode,
            // embedded NUL, case variants and mixed storage classes.
            "SELECT tag, g, v, s FROM main_t ORDER BY g DESC, v ASC, s DESC LIMIT 8 OFFSET 5;\n",
            "SELECT tag, u, s, v FROM main_t ORDER BY u ASC, s DESC, v LIMIT 9 OFFSET 4;\n",
            "SELECT tag, m, g FROM main_t ORDER BY m DESC, g DESC LIMIT 10 OFFSET 7;\n",
            "SELECT tag, s, m, b FROM main_t ORDER BY s ASC, m DESC, b LIMIT 9 OFFSET 3;\n",
            // Default NULL placement: ASC first, DESC last.
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 6;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC LIMIT 6;\n",
            "SELECT tag, s FROM main_t ORDER BY s LIMIT 6;\n",
            "SELECT tag, s FROM main_t ORDER BY s DESC LIMIT 6;\n",
            // Explicit NULLS FIRST/LAST in both directions, including the
            // borrowed heap path with offset.
            "SELECT tag, v FROM main_t ORDER BY v ASC NULLS FIRST LIMIT 6;\n",
            "SELECT tag, v FROM main_t ORDER BY v ASC NULLS LAST LIMIT 6;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC NULLS FIRST LIMIT 6;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC NULLS LAST LIMIT 6;\n",
            "SELECT tag, v FROM main_t ORDER BY v ASC NULLS FIRST LIMIT 5 OFFSET 12;\n",
            "SELECT tag, v FROM main_t ORDER BY v ASC NULLS LAST LIMIT 5 OFFSET 12;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC NULLS FIRST LIMIT 5 OFFSET 12;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC NULLS LAST LIMIT 5 OFFSET 12;\n",
            "SELECT tag, g, v FROM main_t ORDER BY g ASC NULLS LAST, v DESC NULLS FIRST LIMIT 7 OFFSET 3;\n",
            "SELECT tag, u, s FROM main_t ORDER BY u ASC NULLS FIRST, s DESC NULLS LAST LIMIT 8 OFFSET 6;\n",
            // Heap boundary and large LIMIT/OFFSET windows.
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 1;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 50;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 1024;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 20 OFFSET 1004;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 20 OFFSET 1005;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 1025;\n",
            "SELECT tag, v FROM main_t ORDER BY v DESC LIMIT 15 OFFSET 1287;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 5 OFFSET 1298;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 5 OFFSET 5000;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 0;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 0 OFFSET 100;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT -1 OFFSET 1298;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 6, 5;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 1019, 5;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 1020, 5;\n",
            "SELECT tag, v FROM main_t ORDER BY v LIMIT 9223372036854775807 OFFSET 1298;\n",
        ],
    );
}

#[test]
fn qualified_aliases_ordinals_collate_and_missing_trailing_fields() {
    let main = Fixture::new("main_refs", MAIN_SEED);
    assert_parity(
        "main_refs",
        main.db(),
        &[
            // Qualified columns and a table alias.
            "SELECT main_t.tag, main_t.v FROM main_t ORDER BY main_t.v DESC LIMIT 6;\n",
            "SELECT MAIN_T.tag, MAIN_T.s FROM main_t ORDER BY MAIN_T.s ASC LIMIT 6 OFFSET 3;\n",
            "SELECT main_t.tag, main_t.b FROM main_t ORDER BY main_t.b LIMIT 6;\n",
            "SELECT x.tag, x.v FROM main_t AS x ORDER BY x.v DESC, x.tag ASC LIMIT 6;\n",
            "SELECT x.tag, x.g FROM main_t AS x ORDER BY x.g DESC LIMIT 5 OFFSET 2;\n",
            // Output aliases, including alias shadowing.
            "SELECT v AS score, tag FROM main_t ORDER BY score DESC LIMIT 5;\n",
            "SELECT v AS score, g AS grp, tag FROM main_t ORDER BY grp ASC, score DESC LIMIT 7 OFFSET 2;\n",
            "SELECT v AS tag, tag AS v FROM main_t ORDER BY v DESC LIMIT 5;\n",
            "SELECT s AS name, tag FROM main_t ORDER BY name COLLATE BINARY DESC LIMIT 5;\n",
            "SELECT v + 0 AS v, tag FROM main_t ORDER BY v LIMIT 5;\n",
            // Ordinals, including explicit BINARY/NOCASE collation.
            "SELECT tag, v, g FROM main_t ORDER BY 2 DESC LIMIT 5;\n",
            "SELECT tag, v, g FROM main_t ORDER BY 3 ASC, 2 DESC LIMIT 7 OFFSET 3;\n",
            "SELECT tag, s FROM main_t ORDER BY 2 COLLATE BINARY DESC LIMIT 6;\n",
            "SELECT tag, s FROM main_t ORDER BY 2 COLLATE NOCASE DESC LIMIT 6;\n",
            // Explicit COLLATE on direct columns: BINARY keeps the borrowed
            // path; NOCASE/RTRIM force the collation-aware fallback.
            "SELECT tag, s FROM main_t ORDER BY s COLLATE BINARY LIMIT 6;\n",
            "SELECT tag, s FROM main_t ORDER BY s COLLATE BINARY DESC LIMIT 6 OFFSET 2;\n",
            "SELECT tag, s FROM main_t ORDER BY s COLLATE NOCASE LIMIT 8;\n",
            "SELECT tag, s FROM main_t ORDER BY s COLLATE RTRIM LIMIT 8;\n",
            "SELECT tag, m FROM main_t ORDER BY m COLLATE BINARY LIMIT 10;\n",
            "SELECT tag, u FROM main_t ORDER BY u COLLATE NOCASE DESC LIMIT 8;\n",
            "SELECT tag, g, v FROM main_t ORDER BY g DESC, v COLLATE BINARY ASC LIMIT 6;\n",
            "SELECT tag, s FROM main_t ORDER BY s COLLATE nocase LIMIT 4;\n",
            // Rowid alias included in the projection disables the borrowed
            // path, while excluding it enables it.
            "SELECT tag, v FROM main_t ORDER BY v DESC LIMIT 5 OFFSET 1;\n",
            "SELECT id, tag, v FROM main_t ORDER BY v DESC LIMIT 5 OFFSET 1;\n",
            "SELECT id, tag FROM main_t ORDER BY id DESC LIMIT 5;\n",
            "SELECT * FROM main_t ORDER BY v LIMIT 4;\n",
            // Missing trailing fields from ALTER TABLE ADD COLUMN without a
            // DEFAULT in both main_t and a small dedicated table.
            "SELECT tag, extra FROM main_t ORDER BY extra DESC LIMIT 6;\n",
            "SELECT tag, extra FROM main_t ORDER BY extra ASC, tag LIMIT 6 OFFSET 1298;\n",
        ],
    );

    let missing = Fixture::new("missing", MISSING_SEED);
    assert_parity(
        "missing",
        missing.db(),
        &[
            "SELECT tag, v, extra FROM missing_t ORDER BY v LIMIT 4;\n",
            "SELECT tag, v, extra FROM missing_t ORDER BY v DESC LIMIT 4 OFFSET 2;\n",
            "SELECT tag, v, extra FROM missing_t ORDER BY extra, v DESC LIMIT 5;\n",
            "SELECT tag, extra FROM missing_t ORDER BY extra DESC NULLS LAST LIMIT 5;\n",
            "SELECT tag, extra FROM missing_t ORDER BY extra ASC NULLS FIRST LIMIT 5;\n",
            "SELECT tag, extra FROM missing_t ORDER BY extra COLLATE BINARY DESC LIMIT 5 OFFSET 2;\n",
            "SELECT tag, v, extra FROM missing_t ORDER BY v DESC LIMIT 100;\n",
            "SELECT id, tag, extra FROM missing_t ORDER BY extra LIMIT 5;\n",
            "SELECT tag, typeof(extra), extra FROM missing_t ORDER BY v LIMIT 5;\n",
        ],
    );
}

#[test]
fn mixed_storage_classes_and_stored_nan_real() {
    let mixed = Fixture::new("mixed", MIXED_SEED);
    assert_parity(
        "mixed",
        mixed.db(),
        &[
            // Projection excludes the rowid alias, so these use the borrowed
            // heap path with NULL/INTEGER/REAL/TEXT/BLOB keys.
            "SELECT tag, m FROM mixed ORDER BY m LIMIT 12;\n",
            "SELECT tag, m FROM mixed ORDER BY m DESC LIMIT 12;\n",
            "SELECT tag, m FROM mixed ORDER BY m ASC LIMIT 10 OFFSET 5;\n",
            "SELECT tag, m FROM mixed ORDER BY m DESC LIMIT 10 OFFSET 5;\n",
            "SELECT tag, m FROM mixed ORDER BY m NULLS FIRST LIMIT 8;\n",
            "SELECT tag, m FROM mixed ORDER BY m NULLS LAST LIMIT 8;\n",
            "SELECT tag, m FROM mixed ORDER BY m DESC NULLS FIRST LIMIT 8;\n",
            "SELECT tag, m FROM mixed ORDER BY m DESC NULLS LAST LIMIT 8;\n",
            "SELECT tag, m FROM mixed ORDER BY m COLLATE BINARY LIMIT 12;\n",
            "SELECT tag, m, k FROM mixed ORDER BY m, k DESC LIMIT 15;\n",
            "SELECT tag, m, k FROM mixed ORDER BY m DESC, k ASC LIMIT 15 OFFSET 8;\n",
            "SELECT tag, m FROM mixed ORDER BY m LIMIT 1;\n",
            "SELECT tag, m FROM mixed ORDER BY m LIMIT -1;\n",
            // Fallbacks: projection expressions, rowid alias, wildcard.
            "SELECT tag, typeof(m), quote(m), hex(m) FROM mixed ORDER BY m LIMIT 15;\n",
            "SELECT id, tag, m FROM mixed ORDER BY m LIMIT 12;\n",
            "SELECT * FROM mixed ORDER BY m LIMIT 12;\n",
        ],
    );

    let nan = nan_fixture();
    assert_parity(
        "nan",
        nan.db(),
        &[
            // Stored IEEE-754 NaN is NULL for ordering, including ties with a
            // real NULL row and explicit NULLS placement.
            "SELECT tag, m FROM nan_t ORDER BY m LIMIT 5;\n",
            "SELECT tag, m FROM nan_t ORDER BY m DESC LIMIT 5;\n",
            "SELECT tag, m FROM nan_t ORDER BY m NULLS FIRST LIMIT 10;\n",
            "SELECT tag, m FROM nan_t ORDER BY m NULLS LAST LIMIT 10;\n",
            "SELECT tag, m FROM nan_t ORDER BY m DESC NULLS FIRST LIMIT 10;\n",
            "SELECT tag, m FROM nan_t ORDER BY m DESC NULLS LAST LIMIT 10;\n",
            "SELECT tag, m FROM nan_t ORDER BY m LIMIT 3 OFFSET 2;\n",
            "SELECT tag, m FROM nan_t ORDER BY m COLLATE BINARY LIMIT 4 OFFSET 1;\n",
            "SELECT tag, m FROM nan_t ORDER BY m, tag LIMIT 10;\n",
            "SELECT tag, m FROM nan_t ORDER BY m DESC, tag DESC LIMIT 10;\n",
            // Fallbacks that render the stored class/value.
            "SELECT tag, typeof(m), quote(m), hex(m) FROM nan_t ORDER BY m LIMIT 10;\n",
            "SELECT id, tag, m FROM nan_t ORDER BY m LIMIT 10;\n",
        ],
    );
}

#[test]
fn nocase_rtrim_and_binary_collations_with_fallbacks() {
    let fixture = Fixture::new("collations", COLL_SEED);
    assert_parity(
        "collations",
        fixture.db(),
        &[
            // Schema-declared NOCASE forces the collation-aware fallback.
            "SELECT tag, s FROM coll_t ORDER BY s LIMIT 8;\n",
            "SELECT tag, s FROM coll_t ORDER BY s DESC LIMIT 8 OFFSET 2;\n",
            "SELECT tag, s FROM coll_t ORDER BY s LIMIT 8 OFFSET 1090;\n",
            // Explicit BINARY overrides NOCASE and can use the borrowed path.
            "SELECT tag, s FROM coll_t ORDER BY s COLLATE BINARY LIMIT 8;\n",
            "SELECT tag, s FROM coll_t ORDER BY s COLLATE BINARY DESC LIMIT 8 OFFSET 2;\n",
            "SELECT tag, s FROM coll_t ORDER BY s COLLATE BINARY LIMIT 8 OFFSET 1090;\n",
            "SELECT tag, s FROM coll_t ORDER BY s COLLATE NOCASE LIMIT 8;\n",
            "SELECT tag, s FROM coll_t ORDER BY s COLLATE RTRIM LIMIT 8;\n",
            // Schema-declared RTRIM fallback, explicit BINARY borrowed.
            "SELECT tag, r FROM coll_t ORDER BY r LIMIT 8;\n",
            "SELECT tag, r FROM coll_t ORDER BY r DESC LIMIT 8 OFFSET 2;\n",
            "SELECT tag, r FROM coll_t ORDER BY r COLLATE BINARY LIMIT 8;\n",
            "SELECT tag, r FROM coll_t ORDER BY r COLLATE BINARY DESC LIMIT 8 OFFSET 1095;\n",
            "SELECT tag, r FROM coll_t ORDER BY r COLLATE NOCASE LIMIT 8;\n",
            // Schema-declared BINARY borrowed, NOCASE override falls back.
            "SELECT tag, b FROM coll_t ORDER BY b LIMIT 8;\n",
            "SELECT tag, b FROM coll_t ORDER BY b COLLATE BINARY DESC LIMIT 8 OFFSET 2;\n",
            "SELECT tag, b FROM coll_t ORDER BY b COLLATE NOCASE LIMIT 8;\n",
            "SELECT tag, b FROM coll_t ORDER BY b LIMIT 8 OFFSET 1090;\n",
            // Mixed collations in multi-key sorts.
            "SELECT tag, s, r, b FROM coll_t ORDER BY s COLLATE BINARY, r COLLATE BINARY DESC, b, tag LIMIT 10 OFFSET 3;\n",
            "SELECT tag, s, r, b FROM coll_t ORDER BY s, r DESC, b LIMIT 10 OFFSET 3;\n",
            "SELECT tag, s, b FROM coll_t ORDER BY s COLLATE NOCASE DESC, b COLLATE BINARY ASC LIMIT 8;\n",
            // Qualified column, ordinal and alias carrying explicit COLLATE.
            "SELECT c.tag, c.s FROM coll_t AS c ORDER BY c.s COLLATE BINARY DESC LIMIT 6;\n",
            "SELECT tag, s FROM coll_t ORDER BY 2 COLLATE BINARY DESC LIMIT 6;\n",
            "SELECT s AS name, tag FROM coll_t ORDER BY name COLLATE BINARY DESC LIMIT 6;\n",
            // DISTINCT and grouped aggregate ORDER BY fallbacks.
            "SELECT DISTINCT s FROM coll_t ORDER BY s LIMIT 8;\n",
            "SELECT DISTINCT s FROM coll_t ORDER BY s COLLATE BINARY LIMIT 8;\n",
            "SELECT s, count(*) AS n FROM coll_t GROUP BY s ORDER BY s LIMIT 5;\n",
            "SELECT s, count(*) AS n FROM coll_t GROUP BY s ORDER BY n DESC, s COLLATE BINARY LIMIT 5;\n",
        ],
    );
}

#[test]
fn fallback_filters_distinct_windows_aggregates_affinity_defaults_generated() {
    let fixture = Fixture::new("fallbacks", FALLBACK_SEED);
    let db = fixture.db();
    assert_parity(
        "fallbacks",
        db,
        &[
            // WHERE filters force the batch path.
            "SELECT tag, v FROM q WHERE v IS NOT NULL ORDER BY v LIMIT 5;\n",
            "SELECT tag, v FROM q WHERE g = 2 ORDER BY v DESC LIMIT 5;\n",
            "SELECT tag, s FROM q WHERE tag >= 'r10' AND tag < 'r20' ORDER BY s LIMIT 6;\n",
            "SELECT tag, v FROM q WHERE id BETWEEN 10 AND 50 ORDER BY v LIMIT 6;\n",
            "SELECT tag, v FROM q WHERE id > 999999 ORDER BY v LIMIT 5;\n",
            "SELECT tag, v FROM q WHERE v IN (1, 5, 9) ORDER BY tag DESC LIMIT 6;\n",
            // DISTINCT fallback.
            "SELECT DISTINCT g FROM q ORDER BY g LIMIT 5;\n",
            "SELECT DISTINCT g, s FROM q ORDER BY g DESC, s LIMIT 6 OFFSET 1;\n",
            "SELECT DISTINCT v % 5 AS bucket FROM q ORDER BY bucket DESC LIMIT 4;\n",
            // Window-function fallback.
            "SELECT tag, v, row_number() OVER (ORDER BY v) AS rn FROM q ORDER BY rn LIMIT 5;\n",
            "SELECT tag, g, rank() OVER (PARTITION BY g ORDER BY v DESC) AS rk FROM q ORDER BY g, rk LIMIT 7 OFFSET 1;\n",
            "SELECT tag, sum(v) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running FROM q ORDER BY running DESC LIMIT 4 OFFSET 1;\n",
            // Aggregate fallback.
            "SELECT g, count(*) AS n, sum(v) AS total FROM q GROUP BY g ORDER BY n DESC, g LIMIT 4;\n",
            "SELECT g, count(*) AS n FROM q GROUP BY g HAVING count(*) > 2 ORDER BY n DESC, g LIMIT 3 OFFSET 1;\n",
            "SELECT count(*), sum(v), avg(v), min(s), max(s) FROM q ORDER BY 1 LIMIT 1;\n",
            "SELECT count(*) FROM q ORDER BY 1 LIMIT 1 OFFSET 1;\n",
            "SELECT g, count(*) FROM q GROUP BY g ORDER BY 2 DESC, 1 LIMIT 2 OFFSET 1;\n",
            // Joins and derived tables also stay on the general path.
            "SELECT q.tag, p.w FROM q JOIN p ON p.qid = q.id ORDER BY p.w DESC LIMIT 5;\n",
            "SELECT q.tag, p.w FROM q LEFT JOIN p ON p.qid = q.id ORDER BY p.w DESC NULLS LAST, q.tag LIMIT 6;\n",
            "SELECT sub.tag, sub.v FROM (SELECT tag, v FROM q) AS sub ORDER BY sub.v DESC LIMIT 4 OFFSET 1;\n",
            // Expressions in ORDER BY/projection fall back.
            "SELECT tag, v FROM q ORDER BY -v LIMIT 4;\n",
            "SELECT tag, v FROM q ORDER BY abs(v - 6) DESC LIMIT 4 OFFSET 2;\n",
            "SELECT tag, v, s FROM q ORDER BY lower(s) DESC, id LIMIT 5;\n",
            "SELECT tag, v + 1 FROM q ORDER BY v LIMIT 4;\n",
            "SELECT tag, v FROM q ORDER BY (v) DESC LIMIT 4;\n",
            "SELECT tag, v FROM q ORDER BY (v + 0) LIMIT 3;\n",
            "SELECT tag, v FROM q ORDER BY 1 + 0 LIMIT 3;\n",
            "SELECT tag, v FROM q ORDER BY 'constant' LIMIT 3;\n",
            // REAL affinity disables the borrowed path.
            "SELECT tag, r, v FROM real_t ORDER BY v LIMIT 3;\n",
            "SELECT tag, r, v FROM real_t ORDER BY r LIMIT 5;\n",
            "SELECT tag, r, v FROM real_t ORDER BY r DESC LIMIT 5 OFFSET 1;\n",
            "SELECT tag, r FROM real_t ORDER BY r NULLS LAST LIMIT 4;\n",
            "SELECT tag, typeof(r), quote(r) FROM real_t ORDER BY r LIMIT 5;\n",
            // Column defaults disable the borrowed path (including DEFAULT NULL
            // and columns added later with a DEFAULT).
            "SELECT tag, v, note FROM defaults_t ORDER BY v LIMIT 2;\n",
            "SELECT tag, v, note FROM defaults_t ORDER BY note, v DESC LIMIT 3;\n",
            "SELECT tag, v FROM defaults_t ORDER BY v DESC LIMIT 2 OFFSET 1;\n",
            "SELECT tag, v, dflt FROM defaults_null_t ORDER BY v LIMIT 3;\n",
            "SELECT tag, v, extra FROM added_default_t ORDER BY v LIMIT 3;\n",
            "SELECT tag, extra FROM added_default_t ORDER BY extra, v DESC LIMIT 4;\n",
            "SELECT tag, typeof(extra), extra FROM added_default_t ORDER BY v LIMIT 4;\n",
            // Generated columns disable the vector path entirely.
            "SELECT tag, v, doubled, stored_doubled FROM gen_t ORDER BY v LIMIT 3;\n",
            "SELECT tag, v, doubled FROM gen_t ORDER BY doubled DESC LIMIT 3;\n",
            "SELECT tag, v, doubled FROM gen_t ORDER BY v NULLS LAST LIMIT 3 OFFSET 1;\n",
        ],
    );

    assert_error_parity(
        "fallbacks_errors",
        db,
        &[
            "SELECT tag, v FROM q ORDER BY missing LIMIT 5;\n",
            "SELECT tag, s FROM q ORDER BY s COLLATE NO_SUCH_COLLATION LIMIT 5;\n",
            "SELECT tag, v FROM q ORDER BY v LIMIT 'x';\n",
            "SELECT tag, v FROM q ORDER BY v LIMIT 5 OFFSET NULL;\n",
            "SELECT tag, v FROM q ORDER BY v LIMIT NULL;\n",
            "SELECT tag, v FROM q ORDER BY v LIMIT -1 OFFSET 'x';\n",
        ],
    );
}

#[test]
fn utf16_databases_fall_back_and_match() {
    for pragma in ["UTF-16le", "UTF-16be"] {
        let seed = format!(
            "PRAGMA encoding='{pragma}';\n\
             CREATE TABLE utf_t(id INTEGER PRIMARY KEY, tag TEXT, v INTEGER);\n\
             INSERT INTO utf_t VALUES\n\
              (1,'é',3),(2,'a',1),(3,'z',2),(4,NULL,1),(5,'A'||char(0)||'B',4);\n"
        );
        let fixture = Fixture::new(&format!("utf16-{pragma}"), &seed);
        assert_parity(
            &format!("utf16-{pragma}"),
            fixture.db(),
            &[
                "SELECT tag, v FROM utf_t ORDER BY v LIMIT 3;\n",
                "SELECT tag, v FROM utf_t ORDER BY v DESC LIMIT 3;\n",
                "SELECT tag, v FROM utf_t ORDER BY tag LIMIT 5;\n",
                "SELECT tag, v FROM utf_t ORDER BY v NULLS LAST LIMIT 5;\n",
                "SELECT id, tag, v FROM utf_t ORDER BY v LIMIT 5;\n",
            ],
        );
    }
}
