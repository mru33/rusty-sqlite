//! Differential parity tests for borrowed btree payload decoding
//! (commits 7d251c9 and 0fa4958) against the reference SQLite 3.55.0 CLI.
//!
//! The fixtures deliberately mix small local records with records that spill
//! onto one or more overflow pages (TEXT and BLOB values from 2000 to 9000
//! bytes), include rows right at the local-payload boundary for a 4096-byte
//! page (`usable - 35 == 4061`), and cover empty tables and tables with free
//! space left by deleted overflow rows.
//!
//! Every query is executed through both this crate's CLI (`rusty-sqlite`)
//! and `no rust/sqlite3`; exact stdout bytes and the process exit status must
//! match. The queries are run with `RUSTY_VECTOR` unset (default), `on` and
//! `off`, so both the borrowed table-scan cursor path and the scalar cursor
//! path are checked against the oracle. Each test owns a fresh database under
//! `/tmp/opencode` and removes it on drop.

use std::{
    ffi::OsString,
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
    let preview_len = output.stdout.len().min(240);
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

/// Runs every query against the oracle and against our CLI with the vector
/// path in its default, explicitly enabled and disabled configurations.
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
        for (mode, vector_env) in [("default", None), ("on", Some("on")), ("off", Some("off"))] {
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
        "{label}: borrowed payload parity failures:\n{}",
        failures.join("\n\n")
    );
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str, seed: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-borrowed-payload-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        let db = dir.join("parity.db");
        let output = run_cli(SQLITE3, &db, seed, None);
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

fn header_versions(db: &Path) -> (u8, u8) {
    let bytes = fs::read(db).expect("failed to read database file");
    assert!(
        bytes.starts_with(b"SQLite format 3\0"),
        "database does not start with the SQLite header"
    );
    assert!(bytes.len() >= 100, "database header is truncated");
    (bytes[18], bytes[19])
}

fn wal_path(db: &Path) -> PathBuf {
    let mut name = OsString::from(db.as_os_str());
    name.push("-wal");
    PathBuf::from(name)
}

/// Seed for the plain (rollback-journal) database.
///
/// * `t`: local and overflow rows interleaved, with 0..8000+ byte TEXT/BLOB
///   columns. Rows 1..4 are local, rows 5..11 have overflow chains of one or
///   more pages, rows 12/13 are local again and rows 14/15 overflow.
/// * `empty_t`: same schema, no rows.
/// * `freed`: overflow rows inserted, deleted (leaving free pages/free space)
///   and partly reused by a later insert.
/// * `boundary` / `boundary_blob`: single TEXT/BLOB column rows of 4050..4070
///   bytes. With a 4096-byte page the inline payload limit is `usable - 35 ==
///   4061`; each record has a 3-byte header here, so ids 1..9 are local
///   (payload 4053..4061) and ids 10..21 overflow (payload 4062..4073).
/// * Indexes on the large TEXT/BLOB columns exercise the borrowed index
///   cursor payloads (whose entries also spill onto overflow pages).
const PLAIN_SEED: &str = "
CREATE TABLE t(
    id INTEGER PRIMARY KEY,
    tag TEXT,
    txt TEXT,
    blob BLOB
);
INSERT INTO t(id, tag, txt, blob) VALUES
    (1, 'empty', '', X''),
    (2, 'tiny', 'short text', X'00FF10'),
    (3, 'small', 'local ' || printf('%.*c', 80, 's'), CAST(printf('B%.*c', 80, 'b') AS BLOB)),
    (4, 'local1000', printf('%.*c', 1000, 'l'), zeroblob(1000)),
    (5, 'text2000', 'r05:' || printf('%.*c', 2000, 'a'), CAST('r05:' || printf('%.*c', 200, 'b') AS BLOB)),
    (6, 'blob2000', 'r06:' || printf('%.*c', 100, 'c'), zeroblob(2000)),
    (7, 'text4000', 'r07:' || printf('%.*c', 4000, 'd'), X'010203'),
    (8, 'blob4096', NULL, zeroblob(4096)),
    (9, 'text5000', 'r09:' || printf('%.*c', 5000, 'e'), CAST(printf('r09:%.*c', 5000, 'f') AS BLOB)),
    (10, 'text8000', 'r10:' || printf('%.*c', 8000, 'g'), CAST('r10:' || printf('%.*c', 8000, 'h') AS BLOB)),
    (11, 'mixed', 'r11:' || printf('%.*c', 6000, 'i'), zeroblob(3000)),
    (12, 'local', 'tail local row', CAST('tail' AS BLOB)),
    (13, 'nulls', NULL, NULL),
    (14, 'blob8000', 'short tail', zeroblob(8000)),
    (15, 'text3000', 'r15:' || printf('%.*c', 3000, 'j'), CAST(zeroblob(4000) AS BLOB));
CREATE INDEX t_txt_idx ON t(txt);
CREATE INDEX t_blob_idx ON t(blob);
CREATE TABLE empty_t(
    id INTEGER PRIMARY KEY,
    tag TEXT,
    txt TEXT,
    blob BLOB
);
CREATE TABLE freed(id INTEGER PRIMARY KEY, label TEXT, payload TEXT);
INSERT INTO freed VALUES
    (1, 'keep-small', 'small'),
    (2, 'drop', 'f2:' || printf('%.*c', 6000, 'x')),
    (3, 'keep-overflow', 'f3:' || printf('%.*c', 5000, 'y')),
    (4, 'drop', 'f4:' || printf('%.*c', 8000, 'z')),
    (5, 'keep-overflow', 'f5:' || printf('%.*c', 7000, 'w')),
    (6, 'drop', 'f6:' || printf('%.*c', 4000, 'u')),
    (7, 'keep-mixed', 'f7:' || printf('%.*c', 2000, 't')),
    (8, 'drop', 'f8:' || printf('%.*c', 9000, 's'));
DELETE FROM freed WHERE id IN (2, 4, 6);
INSERT INTO freed VALUES (9, 'reuse', 'f9:' || printf('%.*c', 3500, 'v'));
DELETE FROM freed WHERE id = 8;
CREATE TABLE boundary(id INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE b(i) AS (SELECT 4050 UNION ALL SELECT i + 1 FROM b WHERE i < 4070)
INSERT INTO boundary(id, v) SELECT i - 4049, printf('%.*c', i, 'k') FROM b;
CREATE TABLE boundary_blob(id INTEGER PRIMARY KEY, v BLOB);
WITH RECURSIVE b(i) AS (SELECT 4050 UNION ALL SELECT i + 1 FROM b WHERE i < 4070)
INSERT INTO boundary_blob(id, v) SELECT i - 4049, zeroblob(i) FROM b;
CREATE INDEX boundary_v_idx ON boundary(v);
CREATE INDEX boundary_blob_v_idx ON boundary_blob(v);
";

/// Rows shared by the sqlite3-created plain and WAL-checkpointed databases.
const OVERFLOW_ROWS: &str = "
CREATE TABLE ot(id INTEGER PRIMARY KEY, label TEXT, txt TEXT, blob BLOB);
INSERT INTO ot VALUES
    (1, 'local', 'small local text', X'01020304'),
    (2, 'overflow-text', 'o02:' || printf('%.*c', 2000, 'a'), X'AA'),
    (3, 'overflow-blob', 'o03', zeroblob(4096)),
    (4, 'mixed-overflow', 'o04:' || printf('%.*c', 8000, 'b'), CAST('o04:' || printf('%.*c', 4000, 'c') AS BLOB)),
    (5, 'local-tail', 'tail', CAST('tail' AS BLOB));
DELETE FROM ot WHERE id = 2;
INSERT INTO ot VALUES (6, 'reuse-overflow', 'o06:' || printf('%.*c', 6000, 'd'), zeroblob(5000));
";

const OT_QUERIES: &[&str] = &[
    "SELECT id, label, length(txt), length(blob) FROM ot ORDER BY id;",
    "SELECT id, substr(txt, 1, 8), length(blob) FROM ot ORDER BY id;",
    "SELECT id, txt FROM ot WHERE id = 4;",
    "SELECT id, blob FROM ot WHERE id IN (3, 6) ORDER BY id;",
    "SELECT id, length(txt), length(blob) FROM ot WHERE id BETWEEN 3 AND 5 ORDER BY id;",
    "SELECT a.id, length(a.txt), length(b.blob) FROM ot a JOIN ot b ON a.id = b.id ORDER BY a.id;",
    "SELECT a.label, count(*), sum(length(a.txt)), sum(length(b.blob)) FROM ot a JOIN ot b ON a.id = b.id GROUP BY a.label ORDER BY a.label;",
    "SELECT id FROM ot ORDER BY txt;",
    "SELECT count(*), sum(length(txt)), sum(length(blob)), min(length(txt)), max(length(blob)) FROM ot;",
    "SELECT label, count(*), total(length(txt)) FROM ot GROUP BY label ORDER BY label;",
];

#[test]
fn full_scan_reads_local_and_overflow_records() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("full_scan", PLAIN_SEED);
    let db = fixture.db();
    assert_eq!(
        header_versions(db),
        (1, 1),
        "expected a plain rollback-journal database"
    );
    assert!(
        fs::metadata(db).expect("database metadata").len() > 64 * 1024,
        "fixture should contain many overflow pages"
    );
    assert_parity(
        "full_scan",
        db,
        &[
            // Projected lengths keep the output compact while touching every
            // local and overflow record.
            "SELECT id, tag, typeof(txt), length(txt), typeof(blob), length(blob) FROM t ORDER BY id;",
            "SELECT id, substr(txt, 1, 12), substr(blob, 1, 8) FROM t ORDER BY id;",
            "SELECT id, length(txt), length(blob), txt IS NULL, blob IS NULL FROM t ORDER BY id;",
            // Raw local and overflow TEXT/BLOB values, including the tiny
            // binary blob and the 8000-byte zero blob.
            "SELECT id, txt FROM t WHERE id IN (1, 2, 4, 5, 12, 13) ORDER BY id;",
            "SELECT id, blob FROM t WHERE id IN (2, 6, 14) ORDER BY id;",
            "SELECT * FROM t WHERE id IN (1, 2, 12) ORDER BY id;",
            "SELECT id, hex(blob) FROM t WHERE id IN (1, 2, 3, 8, 13) ORDER BY id;",
            // Full-table aggregates over borrowed local and owned overflow
            // payloads.
            "SELECT count(*), sum(length(txt)), sum(length(blob)), min(length(txt)), max(length(txt)), min(length(blob)), max(length(blob)) FROM t;",
            "SELECT count(txt), count(blob), total(length(txt)), total(length(blob)) FROM t;",
        ],
    );
}

#[test]
fn rowid_ranges_boundary_sizes_and_free_space() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("ranges", PLAIN_SEED);
    let db = fixture.db();
    assert_parity(
        "ranges",
        db,
        &[
            // Rowid ranges crossing local and overflow rows.
            "SELECT id, length(txt), length(blob) FROM t WHERE id BETWEEN 5 AND 10 ORDER BY id;",
            "SELECT id, substr(txt, 1, 8), length(blob) FROM t WHERE id >= 9 ORDER BY id;",
            "SELECT id, length(txt), length(blob) FROM t WHERE id IN (1, 3, 8, 13, 14, 15) ORDER BY id;",
            "SELECT id, substr(txt, 1, 6), length(blob) FROM t WHERE id > 10 AND id < 14 ORDER BY id;",
            "SELECT id, txt FROM t WHERE id IN (8, 10, 15) ORDER BY id;",
            // Boundary table: ids 1..9 fit in the table leaf cell, ids 10..21
            // need overflow pages.
            "SELECT id, length(v) FROM boundary ORDER BY id;",
            "SELECT id, length(v), substr(v, 1, 4), substr(v, -4) FROM boundary ORDER BY id;",
            "SELECT id, v FROM boundary WHERE id IN (9, 10) ORDER BY id;",
            "SELECT id, length(v), hex(substr(v, -4)) FROM boundary_blob WHERE id BETWEEN 8 AND 12 ORDER BY id;",
            "SELECT id, v FROM boundary_blob WHERE id IN (9, 10) ORDER BY id;",
            "SELECT count(*), sum(length(v)), min(length(v)), max(length(v)) FROM boundary WHERE id % 2 = 0;",
            "SELECT count(*), sum(length(v)), min(length(v)), max(length(v)) FROM boundary_blob WHERE id % 2 = 1;",
            // Empty table: no rows, aggregate row still emitted.
            "SELECT id, txt, blob FROM empty_t;",
            "SELECT count(*), sum(length(txt)), sum(length(blob)) FROM empty_t;",
            "SELECT tag, count(*), sum(length(txt)) FROM empty_t GROUP BY tag ORDER BY tag;",
            "SELECT id, length(txt) FROM empty_t WHERE id BETWEEN 1 AND 10 ORDER BY id;",
            // Table with deleted overflow rows leaving free space, plus a
            // later insert that may reuse that space.
            "SELECT count(*), sum(length(payload)) FROM freed;",
            "SELECT id, label, length(payload), substr(payload, 1, 4) FROM freed ORDER BY id;",
            "SELECT id, length(payload) FROM freed WHERE id BETWEEN 1 AND 9 ORDER BY id;",
            "SELECT count(*), sum(length(payload)) FROM freed WHERE id IN (1, 4, 8);",
            "SELECT label, count(*), sum(length(payload)) FROM freed GROUP BY label ORDER BY label;",
            "SELECT id, payload FROM freed WHERE id IN (1, 3) ORDER BY id;",
        ],
    );
}

#[test]
fn joins_ordering_grouping_and_aggregates() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixture = Fixture::new("queries", PLAIN_SEED);
    let db = fixture.db();
    assert_parity(
        "queries",
        db,
        &[
            // Rowid joins over tables whose rows carry overflow payloads.
            "SELECT a.id, length(a.txt), length(b.blob), substr(a.txt, 1, 6), substr(b.blob, 1, 4) FROM t a JOIN t b ON a.id = b.id ORDER BY a.id;",
            "SELECT a.tag, count(*), sum(length(a.txt)), sum(length(b.blob)), max(length(a.txt)) FROM t a JOIN t b ON a.id = b.id GROUP BY a.tag ORDER BY a.tag;",
            "SELECT count(*), sum(length(a.txt)), total(length(b.blob)) FROM t a JOIN t b ON a.id = b.id WHERE a.id BETWEEN 5 AND 12;",
            "SELECT count(*), sum(length(a.v)) FROM boundary a JOIN boundary_blob b ON a.id = b.id;",
            "SELECT a.id, a.id = b.id, length(a.v), length(b.v) FROM boundary a JOIN boundary_blob b ON a.id = b.id WHERE a.id IN (1, 9, 10, 21) ORDER BY a.id;",
            "SELECT count(*), sum(length(a.payload)) FROM freed a JOIN t b ON a.id = b.id;",
            // Joins with an empty table.
            "SELECT count(*) FROM t a JOIN empty_t b ON a.id = b.id;",
            "SELECT count(*), sum(length(a.txt)), total(length(b.blob)) FROM t a JOIN empty_t b ON a.id = b.id;",
            "SELECT tag, count(*), sum(length(txt)) FROM t WHERE id IN (SELECT id FROM empty_t) GROUP BY tag ORDER BY tag;",
            // ORDER BY over full TEXT/BLOB values and over their lengths.
            "SELECT id FROM t ORDER BY txt;",
            "SELECT id FROM t ORDER BY txt DESC LIMIT 8;",
            "SELECT id, length(txt) FROM t ORDER BY blob LIMIT 8;",
            "SELECT id, length(txt) FROM t ORDER BY length(txt) DESC, id LIMIT 10;",
            "SELECT id, substr(txt, 1, 4) FROM t ORDER BY substr(txt, 1, 4), id;",
            "SELECT id, length(v) FROM boundary ORDER BY v LIMIT 5;",
            "SELECT id, length(v) FROM boundary_blob WHERE length(v) > 4058 AND length(v) < 4065 ORDER BY id;",
            // GROUP BY and aggregates over overflow values.
            "SELECT tag, count(*), sum(length(txt)), total(length(blob)), min(length(txt)), max(length(blob)) FROM t GROUP BY tag ORDER BY tag;",
            "SELECT length(txt) % 3 AS bucket, count(*), sum(length(txt)), total(length(blob)) FROM t GROUP BY bucket ORDER BY bucket;",
            "SELECT id, length(txt) FROM t GROUP BY txt ORDER BY id;",
            "SELECT count(DISTINCT txt), count(DISTINCT blob), sum(DISTINCT length(txt)) FROM t;",
            "SELECT count(*), sum(length(txt)), sum(length(blob)), avg(length(txt)), length(min(txt)), length(max(txt)) FROM t;",
            "SELECT id, length(v), substr(v, 1, 4) FROM boundary GROUP BY id ORDER BY length(v) DESC LIMIT 6;",
            // Index lookups and index scans on indexed overflow TEXT/BLOB keys.
            "SELECT id, length(txt) FROM t WHERE txt = 'r05:' || replace(hex(zeroblob(1000)), '0', 'a');",
            "SELECT id, length(blob) FROM t WHERE blob = zeroblob(8000);",
            "SELECT id, length(v) FROM boundary WHERE v = substr(replace(hex(zeroblob(2030)), '0', 'k'), 1, 4058);",
            "SELECT id, length(v) FROM boundary WHERE v = substr(replace(hex(zeroblob(2030)), '0', 'k'), 1, 4059);",
            "SELECT id, length(v) FROM boundary WHERE v BETWEEN substr(replace(hex(zeroblob(2032)), '0', 'k'), 1, 4060) AND substr(replace(hex(zeroblob(2032)), '0', 'k'), 1, 4064) ORDER BY id;",
            "SELECT id, length(v) FROM boundary_blob WHERE v = zeroblob(4058);",
            "SELECT id, length(v) FROM boundary_blob WHERE v = zeroblob(4059);",
            "SELECT id, length(txt) FROM t WHERE txt > 'r1' ORDER BY txt;",
        ],
    );
}

#[test]
fn sqlite3_created_plain_and_wal_checkpointed_databases() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    // Plain rollback-journal database created by the reference shell.
    let plain = Fixture::new("oracle_plain", OVERFLOW_ROWS);
    assert_eq!(
        header_versions(plain.db()),
        (1, 1),
        "plain database should have rollback-journal header versions"
    );
    assert!(
        fs::metadata(plain.db()).expect("plain db metadata").len() > 16 * 1024,
        "plain fixture should have overflow pages"
    );
    assert_parity("oracle_plain", plain.db(), OT_QUERIES);

    // WAL database created by the reference shell, then fully checkpointed
    // into the main database file.
    let wal_script = format!(
        "PRAGMA journal_mode=WAL;\n\
         PRAGMA wal_autocheckpoint=0;\n\
         {OVERFLOW_ROWS}\
         PRAGMA wal_checkpoint(TRUNCATE);\n"
    );
    let wal = Fixture::new("oracle_wal", &wal_script);
    assert_eq!(
        header_versions(wal.db()),
        (2, 2),
        "checkpointed database should keep WAL header versions"
    );
    let wal_file = wal_path(wal.db());
    let wal_len = fs::metadata(&wal_file).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        wal_len, 0,
        "expected no live WAL frames after TRUNCATE checkpoint"
    );
    assert!(
        fs::metadata(wal.db()).expect("wal db metadata").len() > 16 * 1024,
        "WAL fixture should have overflow pages"
    );
    assert_parity("oracle_wal", wal.db(), OT_QUERIES);
}
