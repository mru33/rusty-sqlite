//! Differential parity tests for prefilters and projected decode over
//! schema-evolved tables against the reference SQLite 3.55.0 CLI in
//! `no rust/sqlite3`.
//!
//! Old rows written before `ALTER TABLE ADD COLUMN` have fewer stored fields
//! than the current schema, so projections and prefilters have to apply the
//! added column defaults at exactly the right time while still validating the
//! complete record. Every query is run against the oracle and against this
//! CLI in the default vector mode and with `RUSTY_VECTOR=off`, comparing
//! exact stdout bytes, stderr bytes and exit status.
//!
//! Coverage:
//! * `evolved`: rows inserted before, between and after `ALTER TABLE ADD
//!   COLUMN` for INTEGER, TEXT, REAL and untyped columns, default and
//!   explicit NULL values, prefilters on added and earlier columns, integer
//!   comparisons/`BETWEEN`, ASCII `LIKE` prefix/exact, projections (all and
//!   subsets), aggregates, `GROUP BY`, `ORDER BY`, `LIMIT`/`OFFSET` and rowid
//!   ranges
//! * `gen`: stored/virtual generated columns with added default columns
//!   (prefilter fallback)
//! * `aliased`: `INTEGER PRIMARY KEY` rowid alias, `rowid`/`oid`/`_rowid_`
//!   pseudo-columns and added default columns
//! * UTF-16le and UTF-16be databases with the same schema evolution
//! * non-constant expression defaults on `ALTER TABLE ADD COLUMN` (rejected
//!   by SQLite, so rejection parity is pinned)
//! * a truncated record body detected under a safe prefilter and projected
//!   decode via the public library API
//!
//! Each test owns a fresh database under `/tmp/opencode` and removes it on
//! drop.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        pager::Pager,
        record::{self, Value},
    },
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");
const TEMP_ROOT: &str = "/tmp/opencode";

const VECTOR_MODES: [(&str, Option<&str>); 2] =
    [("default", None), ("off", Some("off"))];

/// Raw result of one shell invocation.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Outcome {
    fn from_output(output: Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

/// A temporary directory under `/tmp/opencode` removed when the test ends.
struct TempDir {
    dir: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = Path::new(TEMP_ROOT).join(format!(
            "rusty-sqlite-prefilter-schema-evolution-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        Self { dir }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn apply_vector_env(command: &mut Command, vector_env: Option<&str>) {
    match vector_env {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
}

fn run_argv(program: &str, db: &Path, sql: &str, vector_env: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command
        .current_dir(REPO_ROOT)
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_vector_env(&mut command, vector_env);
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    Outcome::from_output(output)
}

fn run_script(program: &str, db: &Path, script: &str, vector_env: Option<&str>) -> Outcome {
    let mut command = Command::new(program);
    command
        .current_dir(REPO_ROOT)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_vector_env(&mut command, vector_env);
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start {program}: {error}"));
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(script.as_bytes())
        .expect("failed to write SQL to stdin");
    Outcome::from_output(
        child
            .wait_with_output()
            .unwrap_or_else(|error| panic!("failed to wait for {program}: {error}")),
    )
}

fn describe(outcome: &Outcome) -> String {
    format!(
        "exit={:?}\n  stdout bytes={:?}\n  stdout text={:?}\n  stderr bytes={:?}\n  stderr text={:?}",
        outcome.code,
        outcome.stdout,
        String::from_utf8_lossy(&outcome.stdout),
        outcome.stderr,
        String::from_utf8_lossy(&outcome.stderr),
    )
}

fn seed(db: &Path, script: &str) {
    assert!(
        Path::new(SQLITE3).is_file(),
        "reference sqlite3 not found at {SQLITE3}"
    );
    let outcome = run_script(SQLITE3, db, script, None);
    assert_eq!(
        outcome.code,
        Some(0),
        "failed to seed {}:\n{}",
        db.display(),
        describe(&outcome)
    );
    assert!(
        outcome.stderr.is_empty(),
        "unexpected stderr while seeding {}:\n{}",
        db.display(),
        describe(&outcome)
    );
}

/// Asserts every query has byte-identical stdout/stderr and exit status to
/// the oracle in the default vector mode and with `RUSTY_VECTOR=off`.
fn check_queries(label: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &query in queries {
        let expected = run_argv(SQLITE3, db, query, None);
        if expected.code != Some(0) {
            failures.push(format!(
                "query: {query}\n  oracle unexpectedly failed:\n  {}",
                describe(&expected)
            ));
            continue;
        }
        for (mode, vector_env) in VECTOR_MODES {
            let actual = run_argv(OURS, db, query, vector_env);
            if actual != expected {
                failures.push(format!(
                    "query: {query}\n  vector mode: {mode}\n  expected (oracle):\n  {}\n  actual (ours):\n  {}",
                    describe(&expected),
                    describe(&actual),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: differential parity mismatches:\n{}",
        failures.join("\n\n")
    );
}

const EVOLVED_FIXTURE: &str = r#"
CREATE TABLE evolved(
    id INTEGER PRIMARY KEY,
    a INTEGER,
    s TEXT
);
INSERT INTO evolved(id, a, s) VALUES
    (1, 10, 'alpha'),
    (2, 20, 'alpha two'),
    (3, 30, NULL),
    (4, NULL, 'beta'),
    (5, -5, 'A_B'),
    (6, 0, '');
ALTER TABLE evolved ADD COLUMN ai INTEGER DEFAULT 42;
INSERT INTO evolved(id, a, s) VALUES
    (7, 50, 'alpha post'),
    (8, NULL, NULL);
INSERT INTO evolved(id, a, s, ai) VALUES
    (9, 60, 'gamma', 60),
    (10, 70, 'Alpha', NULL),
    (11, 80, NULL, -7);
ALTER TABLE evolved ADD COLUMN at TEXT DEFAULT 'dflt';
INSERT INTO evolved(id, a, s) VALUES
    (12, 90, 'delta');
INSERT INTO evolved(id, a, s, ai, at) VALUES
    (13, 100, 'Alpha', 42, 'explicit'),
    (14, NULL, 'omega', 7, NULL);
ALTER TABLE evolved ADD COLUMN ar REAL DEFAULT 2.5;
INSERT INTO evolved(id, a, s) VALUES
    (15, 110, 'tail');
INSERT INTO evolved(id, a, s, ai, at, ar) VALUES
    (16, 120, 'Alpha', 120, 'alpha', 7.5);
ALTER TABLE evolved ADD COLUMN an INTEGER;
INSERT INTO evolved(id, a, s) VALUES
    (17, 130, NULL);
INSERT INTO evolved(id, a, s, ai, at, ar, an) VALUES
    (18, 140, 'Alpha', 140, 'Alpha', NULL, 9),
    (19, 150, 'A_B', 7, 'dflt', -3.25, 0);
"#;

const EVOLVED_QUERIES: &[&str] = &[
    // Prefilters on an added INTEGER column (default-filled in older rows).
    "SELECT id, ai FROM evolved WHERE ai = 42 ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE ai BETWEEN 7 AND 42 ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE ai < 0 ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE 42 = ai ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE ai NOT BETWEEN 40 AND 50 ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE ai IS NULL ORDER BY id;",
    "SELECT id, ar FROM evolved WHERE ai = 42 AND ar = 2.5 ORDER BY id;",
    // Prefilters on added TEXT columns: ASCII LIKE prefix and exact.
    "SELECT id, at FROM evolved WHERE at LIKE 'alpha%' ORDER BY id;",
    "SELECT id, at FROM evolved WHERE at LIKE 'dflt' ORDER BY id;",
    "SELECT id, at FROM evolved WHERE at LIKE 'A%' ORDER BY id;",
    "SELECT id, at FROM evolved WHERE at = 'dflt' ORDER BY id;",
    // Projection subsets and wildcard over default-filled columns.
    "SELECT * FROM evolved WHERE ai = 42 ORDER BY id;",
    "SELECT * FROM evolved WHERE ai = 7 ORDER BY id;",
    "SELECT id FROM evolved WHERE ai = 42 ORDER BY id;",
    "SELECT at FROM evolved WHERE ai = 42 ORDER BY id;",
    "SELECT id, typeof(ai), typeof(at), typeof(ar), typeof(an) FROM evolved WHERE ai = 42 ORDER BY id;",
    // Safe prefilters on columns that predate the ALTERs, with trailing
    // default columns in the projection.
    "SELECT id, a, s, ai, at, ar, an FROM evolved WHERE a = 10 ORDER BY id;",
    "SELECT id, a, ai FROM evolved WHERE a BETWEEN 0 AND 100 ORDER BY id;",
    "SELECT id, a, at FROM evolved WHERE a > 100 ORDER BY id;",
    "SELECT id, a, ai FROM evolved WHERE 20 = a ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE a BETWEEN 40 AND 80 ORDER BY id;",
    "SELECT id, s, at FROM evolved WHERE s LIKE 'alpha%' ORDER BY id;",
    "SELECT id, s, ai FROM evolved WHERE s LIKE 'Alpha' ORDER BY id;",
    "SELECT id, s, ai FROM evolved WHERE s LIKE 'A_B' ORDER BY id;",
    "SELECT id, s, ai FROM evolved WHERE s LIKE '' ORDER BY id;",
    "SELECT id, s, ai FROM evolved WHERE s LIKE 'A%' ORDER BY id;",
    "SELECT id, a, s, ai FROM evolved WHERE a = 10 AND s LIKE 'alpha%' ORDER BY id;",
    "SELECT id, s FROM evolved WHERE a = 42 ORDER BY id;",
    "SELECT id, a, s FROM evolved WHERE s NOT LIKE 'a%' ORDER BY id;",
    "SELECT id, a, ai FROM evolved WHERE s = 'alpha';",
    // Aggregates over default-filled and short records.
    "SELECT count(*), count(ai), count(at), count(ar), count(an) FROM evolved;",
    "SELECT count(*), total(a), sum(a), avg(a), min(a), max(a) FROM evolved WHERE s LIKE 'alpha%';",
    "SELECT count(*), sum(ai), avg(ai), min(ai), max(ai) FROM evolved WHERE a >= 0;",
    "SELECT count(*), sum(ar), avg(ar), min(ar), max(ar) FROM evolved WHERE ai = 42;",
    "SELECT min(at), max(at), count(at) FROM evolved WHERE a BETWEEN 0 AND 100;",
    "SELECT sum(ai), total(ai), avg(ai), count(ai) FROM evolved WHERE s LIKE 'A%';",
    "SELECT count(*) FROM evolved WHERE an IS NULL;",
    "SELECT count(*) FROM evolved WHERE ai = 42 AND at LIKE 'dflt';",
    // GROUP BY, HAVING and ordering.
    "SELECT ai, count(*), sum(a), min(id), max(id) FROM evolved GROUP BY ai ORDER BY ai IS NULL, ai;",
    "SELECT at, count(*), sum(ai), avg(ar) FROM evolved GROUP BY at ORDER BY at;",
    "SELECT an, count(*), min(id), max(id) FROM evolved GROUP BY an ORDER BY an;",
    "SELECT ai, count(*) FROM evolved WHERE s LIKE 'alpha%' GROUP BY ai ORDER BY ai;",
    "SELECT a > 50 AS hi, count(*), sum(ai) FROM evolved GROUP BY hi ORDER BY hi;",
    "SELECT at, count(*) FROM evolved GROUP BY at HAVING count(*) >= 2 ORDER BY at;",
    // ORDER BY / LIMIT / OFFSET.
    "SELECT id, ai, at FROM evolved ORDER BY ai, id LIMIT 5;",
    "SELECT id, ai, at FROM evolved ORDER BY ai DESC, id DESC LIMIT 4 OFFSET 3;",
    "SELECT id, at, ai FROM evolved WHERE ai = 42 ORDER BY at, id LIMIT 3 OFFSET 1;",
    "SELECT id, a, ai FROM evolved WHERE a BETWEEN 10 AND 100 ORDER BY a DESC LIMIT 4 OFFSET 1;",
    "SELECT id, ai FROM evolved ORDER BY id LIMIT 3 OFFSET 16;",
    "SELECT id, ai FROM evolved ORDER BY id LIMIT 0;",
    // Rowid ranges and rowid aliases.
    "SELECT rowid, id, ai, at FROM evolved WHERE rowid BETWEEN 5 AND 10 ORDER BY rowid;",
    "SELECT _rowid_, oid, id, a, ai FROM evolved WHERE rowid >= 12 AND rowid < 16 ORDER BY rowid;",
    "SELECT rowid, id, ai FROM evolved WHERE rowid IN (1, 3, 9, 14, 19) ORDER BY rowid;",
    "SELECT id, ai FROM evolved WHERE rowid > 10 AND ai = 42 ORDER BY id;",
    "SELECT id, at FROM evolved WHERE rowid BETWEEN 11 AND 15 AND at LIKE 'alpha%' ORDER BY id;",
    "SELECT id, ai FROM evolved WHERE id BETWEEN 7 AND 12 ORDER BY id;",
];

#[test]
fn schema_evolution_prefilter_and_projection_parity() {
    let temp = TempDir::new("evolved");
    let db = temp.path().join("evolved.db");
    seed(&db, EVOLVED_FIXTURE);
    check_queries("evolved schema evolution", &db, EVOLVED_QUERIES);
}

const GENERATED_AND_ALIAS_FIXTURE: &str = r#"
CREATE TABLE gen(
    id INTEGER PRIMARY KEY,
    a INTEGER,
    b INTEGER GENERATED ALWAYS AS (a * 2) STORED,
    tag TEXT,
    v TEXT GENERATED ALWAYS AS (coalesce(a, 'n') || '-v') VIRTUAL
);
INSERT INTO gen(id, a, tag) VALUES
    (1, 5, 'alpha'),
    (2, -3, 'A_B'),
    (3, NULL, 'beta');
ALTER TABLE gen ADD COLUMN extra INTEGER DEFAULT 99;
INSERT INTO gen(id, a, tag) VALUES
    (4, 7, 'alpha two'),
    (5, 127, NULL);
ALTER TABLE gen ADD COLUMN extra_t TEXT DEFAULT 'et';
INSERT INTO gen(id, a, tag) VALUES
    (6, 0, '');
INSERT INTO gen(id, a, tag, extra, extra_t) VALUES
    (7, 10, 'Alpha', 70, 'explicit'),
    (8, NULL, NULL, NULL, NULL);
CREATE TABLE aliased(
    id INTEGER PRIMARY KEY,
    k INTEGER,
    tag TEXT
);
INSERT INTO aliased(id, k, tag) VALUES
    (1, 10, 'alpha'),
    (2, 20, 'beta'),
    (5, 10, 'alpha two'),
    (10, NULL, NULL);
ALTER TABLE aliased ADD COLUMN added_i INTEGER DEFAULT 77;
INSERT INTO aliased(id, k, tag) VALUES
    (3, 30, 'gamma'),
    (7, 40, 'Alpha');
ALTER TABLE aliased ADD COLUMN added_t TEXT DEFAULT 'adflt';
INSERT INTO aliased(id, k, tag) VALUES
    (4, 50, 'delta');
ALTER TABLE aliased ADD COLUMN added_r REAL DEFAULT 1.5;
INSERT INTO aliased(id, k, tag, added_i, added_t, added_r) VALUES
    (6, 60, 'zeta', 66, 'zz', 6.5),
    (8, NULL, NULL, NULL, NULL, NULL);
"#;

const GENERATED_AND_ALIAS_QUERIES: &[&str] = &[
    // Generated columns force the prefilter fallback while added defaults
    // still have to be projected correctly.
    "SELECT * FROM gen ORDER BY id;",
    "SELECT id, b, v, extra, extra_t FROM gen WHERE a = 5;",
    "SELECT id, b, v, extra FROM gen WHERE a BETWEEN 0 AND 10 ORDER BY id;",
    "SELECT id, v, extra_t FROM gen WHERE extra = 99 ORDER BY id;",
    "SELECT id, b, extra FROM gen WHERE extra_t LIKE 'e%' ORDER BY id;",
    "SELECT id, tag, extra FROM gen WHERE tag LIKE 'alpha%' ORDER BY id;",
    "SELECT count(*), sum(extra), min(b), max(b) FROM gen WHERE a IS NOT NULL;",
    "SELECT id, b, v FROM gen WHERE id BETWEEN 3 AND 7 ORDER BY id;",
    "SELECT extra, count(*), sum(a) FROM gen GROUP BY extra ORDER BY extra;",
    "SELECT id, b, v, extra, extra_t FROM gen ORDER BY id LIMIT 4 OFFSET 2;",
    // Rowid aliases and pseudo-rowids with short/default-filled records.
    "SELECT rowid, id, k, tag, added_i, added_t, added_r FROM aliased ORDER BY rowid;",
    "SELECT id, rowid, oid, _rowid_, added_i FROM aliased WHERE id = 5;",
    "SELECT id, added_i FROM aliased WHERE rowid BETWEEN 2 AND 7 ORDER BY id;",
    "SELECT id, added_t FROM aliased WHERE added_t LIKE 'a%' ORDER BY id;",
    "SELECT id, added_i FROM aliased WHERE k = 10 ORDER BY id;",
    "SELECT id, added_t, added_i FROM aliased WHERE k BETWEEN 10 AND 40 ORDER BY id;",
    "SELECT id, added_i FROM aliased WHERE rowid > 3 AND added_i = 77 ORDER BY id;",
    "SELECT count(*), sum(added_i), avg(added_r), min(id), max(id) FROM aliased WHERE rowid BETWEEN 1 AND 8;",
    "SELECT added_i, count(*) FROM aliased GROUP BY added_i ORDER BY added_i;",
];

#[test]
fn generated_columns_and_rowid_aliases_match_oracle() {
    let temp = TempDir::new("generated-alias");
    let db = temp.path().join("generated.db");
    seed(&db, GENERATED_AND_ALIAS_FIXTURE);
    check_queries(
        "generated columns and rowid aliases",
        &db,
        GENERATED_AND_ALIAS_QUERIES,
    );
}

const UTF16_QUERIES: &[&str] = &[
    "SELECT id, a, s, ai, at, ar FROM utf ORDER BY id;",
    "SELECT id, ai FROM utf WHERE ai = 42 ORDER BY id;",
    "SELECT id, at FROM utf WHERE at LIKE 'alpha%' ORDER BY id;",
    "SELECT id, s, ai FROM utf WHERE a BETWEEN 0 AND 50 ORDER BY id;",
    "SELECT id, s, at FROM utf WHERE s LIKE 'Alpha' ORDER BY id;",
    "SELECT id, s, ai FROM utf WHERE s LIKE 'alpha%' ORDER BY id;",
    "SELECT count(*), sum(ai), min(a), max(a) FROM utf WHERE a >= 0;",
    "SELECT ai, count(*) FROM utf GROUP BY ai ORDER BY ai;",
    "SELECT rowid, id, ai FROM utf WHERE rowid BETWEEN 2 AND 6 ORDER BY rowid;",
    "SELECT id, ai FROM utf ORDER BY ai, id LIMIT 3 OFFSET 1;",
];

#[test]
fn utf16_schema_evolution_falls_back_and_matches_oracle() {
    for pragma in ["UTF-16le", "UTF-16be"] {
        let temp = TempDir::new(&format!("utf16-{pragma}"));
        let db = temp.path().join("utf16.db");
        let script = format!(
            "PRAGMA encoding='{pragma}';\n\
             CREATE TABLE utf(id INTEGER PRIMARY KEY, a INTEGER, s TEXT);\n\
             INSERT INTO utf(id, a, s) VALUES\n\
                 (1, 10, 'alpha'), (2, 20, 'Alpha'), (3, NULL, 'beta');\n\
             ALTER TABLE utf ADD COLUMN ai INTEGER DEFAULT 42;\n\
             INSERT INTO utf(id, a, s) VALUES (4, 30, 'alpha two');\n\
             ALTER TABLE utf ADD COLUMN at TEXT DEFAULT 'dflt';\n\
             INSERT INTO utf(id, a, s) VALUES (5, -5, NULL);\n\
             INSERT INTO utf(id, a, s, ai, at) VALUES (6, 40, 'gamma', 40, 'explicit');\n\
             ALTER TABLE utf ADD COLUMN ar REAL DEFAULT 2.5;\n\
             INSERT INTO utf(id, a, s) VALUES (7, 50, 'zeta');\n"
        );
        seed(&db, &script);
        check_queries(
            &format!("utf16 {pragma} schema evolution"),
            &db,
            UTF16_QUERIES,
        );
    }
}

#[test]
fn expression_defaults_on_alter_are_rejected_like_oracle() {
    let temp = TempDir::new("expr-default");
    let db = temp.path().join("expr.db");
    seed(
        &db,
        "CREATE TABLE t(a INTEGER, s TEXT); INSERT INTO t VALUES (1, 'x'), (2, 'y');",
    );
    for sql in [
        "ALTER TABLE t ADD COLUMN b INTEGER DEFAULT (1 + 2);",
        "ALTER TABLE t ADD COLUMN c TEXT DEFAULT ('a' || 'b');",
    ] {
        let expected = run_argv(SQLITE3, &db, sql, None);
        assert_ne!(
            expected.code,
            Some(0),
            "oracle unexpectedly accepted expression default: {sql}\n{}",
            describe(&expected)
        );
        for (mode, vector_env) in VECTOR_MODES {
            let actual = run_argv(OURS, &db, sql, vector_env);
            assert_eq!(
                actual,
                expected,
                "expression default rejection differs for {sql} in vector mode {mode}\n  expected (oracle):\n  {}\n  actual (ours):\n  {}",
                describe(&expected),
                describe(&actual),
            );
        }
    }
}

fn library_execute(db: &Path, sql: &str) -> rusty_sqlite::Result<String> {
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

#[test]
fn truncated_records_are_rejected_under_prefilter_and_projected_decode() {
    let temp = TempDir::new("truncated");
    let db = temp.path().join("corrupt.db");
    {
        let mut pager = Pager::open_or_create(&db).expect("failed to create corrupt fixture");
        for sql in [
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER, s TEXT)",
            "INSERT INTO t VALUES (1, 10, 'hello'), (2, 20, 'world')",
            "ALTER TABLE t ADD COLUMN added_i INTEGER DEFAULT 42",
            "ALTER TABLE t ADD COLUMN added_t TEXT DEFAULT 'dflt'",
            "INSERT INTO t(id, a, s) VALUES (3, 30, 'after')",
        ] {
            executor::execute(&mut pager, sql).unwrap_or_else(|error| {
                panic!("failed to run fixture SQL `{sql}`: {error}");
            });
        }
    }
    assert_eq!(
        library_execute(
            &db,
            "SELECT id, a, added_i, added_t FROM t WHERE a = 10 ORDER BY id"
        )
        .expect("uncorrupted fixture must read"),
        "1|10|42|dflt"
    );

    // Inflate the TEXT field's serial type so the declared body runs one byte
    // past the end of the stored record payload.
    let payload = record::encode(&[
        Value::Null,
        Value::Integer(10),
        Value::Text("hello".to_owned()),
    ]);
    assert_eq!(payload[0], 4, "expected a one-byte record header size");
    assert_eq!(payload[3], 23, "expected a 5-byte TEXT serial type");
    let mut bytes = fs::read(&db).expect("failed to read fixture database");
    let offset = bytes
        .windows(payload.len())
        .position(|window| window == payload)
        .expect("encoded record payload not found in database file");
    bytes[offset + 3] = 25;
    fs::write(&db, &bytes).expect("failed to write corrupted database");

    for sql in [
        // Prefilter on the older column, projection includes defaults, but the
        // truncated column itself is not projected.
        "SELECT id, a, added_i, added_t FROM t WHERE a = 10 ORDER BY id",
        // Projection of only the rowid alias.
        "SELECT id FROM t WHERE a = 10 ORDER BY id",
        // The truncated column is projected.
        "SELECT id, s FROM t WHERE a = 10 ORDER BY id",
        // Only a default-filled added column is projected.
        "SELECT id, added_t FROM t WHERE a = 10 ORDER BY id",
        // Aggregate over a prefilter match on the corrupt row.
        "SELECT count(*) FROM t WHERE a = 10",
    ] {
        let error = library_execute(&db, sql)
            .expect_err(&format!("truncated record was not rejected for: {sql}"));
        assert!(
            matches!(error, Error::InvalidDatabase(_)),
            "expected InvalidDatabase for `{sql}`, got {error:?}"
        );
    }
}
