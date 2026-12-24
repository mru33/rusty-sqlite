//! Differential tests for numeric boundaries and BLOB values against the
//! reference SQLite CLI in `no rust/`.
//!
//! Each query runs in our engine and in the official `sqlite3`, and the
//! rendered list-mode output must match exactly. A query that SQLite rejects
//! is only required to fail in our engine too; the error messages are not
//! compared.
//!
//! BLOB columns are always projected through `hex()`, `typeof()`, `length()`
//! or `quote()`. The CLI writes raw BLOB bytes in list mode, and `x'00ff'` is
//! not valid UTF-8, so the stdout of a raw BLOB cannot be captured as a
//! `String`; the projections still exercise the stored bytes end to end.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_output(db: &Path, sql: &str) -> Output {
    Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3")
}

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = sqlite3_output(db, sql);
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn render(result: &QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs `sql` read-only, returning the rendered rows or the error message.
fn ours_output(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    executor::execute(&mut pager, sql)
        .map(|result| render(&result))
        .map_err(|error| error.to_string())
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-primitives-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

/// Compares one query by outcome: both engines must succeed with the same
/// list-mode output, or both must fail.
fn check(db: &Path, sql: &str, failures: &mut Vec<String>) {
    let expected = sqlite3_output(db, sql);
    let actual = ours_output(db, sql);
    match (expected.status.success(), actual) {
        (true, Ok(actual)) => {
            let expected = String::from_utf8(expected.stdout).expect("sqlite3 output is not UTF-8");
            if actual.trim_end() != expected.trim_end() {
                failures.push(format!(
                    "query: {sql}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
                ));
            }
        }
        (false, Err(_)) => {}
        (true, Err(error)) => {
            failures.push(format!("query: {sql}\n  ours failed: {error}"));
        }
        (false, Ok(actual)) => {
            failures.push(format!(
                "query: {sql}\n  ours:   {actual:?}\n  sqlite: error\n  stderr: {}",
                String::from_utf8_lossy(&expected.stderr).trim_end()
            ));
        }
    }
}

fn setup_numeric() -> PathBuf {
    let db = setup("numeric");
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2), (3), (4), (5);",
    );
    db
}

/// Numeric boundary expressions. The reference is SQLite 3.55, whose REAL
/// text uses the round-trip rounding introduced in 3.52 (round to 15 digits,
/// retry with 17 if that does not parse back to the same double). Known
/// divergences are not listed.
const NUMERIC_QUERIES: &[&str] = &[
    // 64-bit integer overflow of an integer modulo.
    "SELECT 9223372036854775807 % -1",
    "SELECT 9223372036854775807 % -1, typeof(9223372036854775807 % -1)",
    // The smallest integer is written as a negated literal, through
    // parentheses too; the positive literal alone is a REAL.
    "SELECT -9223372036854775808, typeof(-9223372036854775808)",
    "SELECT -(9223372036854775808), typeof(-(9223372036854775808))",
    "SELECT -((9223372036854775808))",
    "SELECT - -9223372036854775808",
    "SELECT 9223372036854775808, typeof(9223372036854775808)",
    "SELECT +9223372036854775808",
    "SELECT -9223372036854775809",
    "SELECT -9223372036854775808 % -1",
    "SELECT -9223372036854775808 / -1",
    "SELECT -9223372036854775808 - 1",
    // Hex literals wrap to the signed range; negating the wrapped minimum is
    // rejected just like SQLite.
    "SELECT 0x8000000000000000, typeof(0x8000000000000000)",
    "SELECT -0xffffffffffffffff",
    "SELECT -0x8000000000000001",
    "SELECT -0x8000000000000000",
    "SELECT -(0x8000000000000000)",
    "SELECT 0x10000000000000000",
    // Hex literals wrap to the signed 64-bit range.
    "SELECT 0xFFFFFFFFFFFFFFFF",
    "SELECT 0x7FFFFFFFFFFFFFFF, 0x8000000000000000",
    // ... and one that does not fit is rejected by both engines.
    "SELECT 0x10000000000000000",
    "SELECT 0xFFFFFFFFFFFFFFFF + 0",
    // Huge decimals and exponents become REAL (or Inf).
    "SELECT 1e400",
    "SELECT typeof(1e400), 1e400 = 1e400",
    // 2^53 + 1 is not representable as a double: the exact comparison keeps
    // the integer distinct from the rounded REAL.
    "SELECT 9007199254740993 = 9007199254740992.0",
    "SELECT 9007199254740993 - 9007199254740992",
    "SELECT 9007199254740993 = 9007199254740993.0",
    // Negative zero.
    "SELECT -0.0",
    "SELECT -0.0 = 0.0, typeof(-0.0)",
    // LIMIT/OFFSET boundaries: a negative limit means no limit, a NULL limit
    // is a datatype error, and a negative offset is treated as zero.
    "SELECT a FROM t LIMIT -1",
    "SELECT a FROM t LIMIT NULL",
    "SELECT a FROM t LIMIT 1 OFFSET -1",
    "SELECT a FROM t LIMIT -1 OFFSET 2",
    "SELECT a FROM t LIMIT 2 OFFSET -1",
    "SELECT a FROM t ORDER BY a DESC LIMIT -1",
    // CAST to INTEGER saturates at the 64-bit range.
    "SELECT CAST(1e400 AS INTEGER)",
    "SELECT CAST(-1e400 AS INTEGER)",
    "SELECT typeof(CAST(1e400 AS INTEGER)), typeof(CAST(-1e400 AS INTEGER))",
    "SELECT CAST(9.2233720368547758e18 AS INTEGER)",
    "SELECT CAST(-9.2233720368547758e18 AS INTEGER)",
    "SELECT CAST(9223372036854775807 AS NUMERIC)",
    "SELECT CAST('9223372036854775808' AS INTEGER)",
    "SELECT CAST('1e400' AS REAL)",
    "SELECT CAST('  12' AS INTEGER), CAST('12.9xyz' AS INTEGER), CAST('-9223372036854775809' AS INTEGER)",
    "SELECT CAST('12abc' AS INTEGER), CAST(12.9 AS INTEGER), CAST(9223372036854775808.0 AS INTEGER)",
    "SELECT typeof(CAST(9223372036854775808 AS NUMERIC))",
    // sum() overflow is an error, unlike total().
    "SELECT sum(x) FROM (SELECT 9223372036854775807 AS x UNION ALL SELECT 1)",
    // Overflowing arithmetic promotes to REAL.
    "SELECT typeof(9223372036854775807 + 1), CAST(9223372036854775807 + 1 AS INTEGER)",
    "SELECT 9223372036854775807 + 1 = 9223372036854775808",
    "SELECT 9223372036854775807 + 1 > 0",
    "SELECT typeof(-9223372036854775808 / -1)",
    "SELECT CAST(9223372036854775807 AS REAL) = 9223372036854775808",
    // Large REALs that need 17 significant digits to round-trip.
    "SELECT 9223372036854775807 + 1",
    "SELECT 18446744073709551616",
    "SELECT CAST(9223372036854775807 AS REAL)",
    "SELECT total(x) FROM (SELECT 9223372036854775807 AS x UNION ALL SELECT 1)",
    "SELECT 9223372036854775807 * 2",
    "SELECT 9223372036854775807 - -1",
];

#[test]
fn numeric_boundaries_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_numeric();
    let mut failures = Vec::new();
    for query in NUMERIC_QUERIES {
        check(&db, query, &mut failures);
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "numeric boundary mismatches:\n{}",
        failures.join("\n\n")
    );
}

fn setup_blob() -> PathBuf {
    let db = setup("blob");
    sqlite3(
        &db,
        "CREATE TABLE b(id INTEGER PRIMARY KEY, x BLOB);\
         INSERT INTO b(x) VALUES (x''), (x'00'), (x'00ff'), (x'61'), (x'616263');\
         CREATE INDEX bx ON b(x);",
    );
    db
}

const BLOB_QUERIES: &[&str] = &[
    // Ordering is bytewise, including the empty blob first.
    "SELECT id, typeof(x), length(x), hex(x) FROM b ORDER BY x",
    "SELECT id, hex(x) FROM b ORDER BY x DESC",
    "SELECT id FROM b ORDER BY x LIMIT 3",
    // Grouping and DISTINCT on the BLOB itself.
    "SELECT hex(x), count(*) FROM b GROUP BY x ORDER BY x",
    "SELECT count(*) FROM (SELECT DISTINCT x FROM b)",
    "SELECT hex(x) FROM (SELECT DISTINCT x FROM b) ORDER BY x",
    // Equality probes, including the indexed column.
    "SELECT id FROM b WHERE x = x''",
    "SELECT id FROM b WHERE x = x'00ff'",
    "SELECT id FROM b WHERE x = x'61'",
    "SELECT id FROM b WHERE x = x'616263'",
    "SELECT count(*) FROM b WHERE x = x'00ff'",
    "SELECT id FROM b WHERE x > x'00' ORDER BY id",
    "SELECT id FROM b WHERE x BETWEEN x'00' AND x'61' ORDER BY id",
    // Storage class, size, min/max and comparisons.
    "SELECT typeof(x) FROM b ORDER BY id",
    "SELECT id, length(x) FROM b ORDER BY id",
    "SELECT hex(min(x)), hex(max(x)) FROM b",
    "SELECT id, x < x'61' FROM b ORDER BY id",
    "SELECT quote(x) FROM b ORDER BY id",
];

#[test]
fn blob_values_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_blob();
    let mut failures = Vec::new();
    for query in BLOB_QUERIES {
        check(&db, query, &mut failures);
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "BLOB mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// One value at every integer storage width (record serial types 1..=6 plus
/// the 0/1 shortcuts). The reference engine writes the records; every query
/// must decode the same type and value.
fn setup_integers() -> PathBuf {
    let db = setup("integers");
    sqlite3(
        &db,
        "CREATE TABLE i(id INTEGER PRIMARY KEY, a INTEGER);\
         INSERT INTO i(a) VALUES\
             (-9223372036854775808), (9223372036854775807),\
             (-140737488355329), (-140737488355328), (-140737488355327),\
             (140737488355327), (140737488355328),\
             (-2147483649), (-2147483648), (2147483647), (2147483648),\
             (-8388609), (-8388608), (8388607), (8388608),\
             (-32769), (-32768), (32767), (32768),\
             (-129), (-128), (127), (128),\
             (-2), (-1), (0), (1), (2);",
    );
    db
}

const INTEGER_QUERIES: &[&str] = &[
    "SELECT id, typeof(a), a FROM i ORDER BY id",
    "SELECT id, a FROM i ORDER BY a, id",
    "SELECT count(*) FROM i WHERE a = -9223372036854775808",
    "SELECT count(*) FROM i WHERE a = 9223372036854775807",
    "SELECT id FROM i WHERE a > 0 ORDER BY id",
    "SELECT id FROM i WHERE a BETWEEN -32768 AND 32768 ORDER BY id",
    "SELECT min(a), max(a), count(*), sum(a) FROM i",
];

#[test]
fn integer_storage_widths_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_integers();
    let mut failures = Vec::new();
    for query in INTEGER_QUERIES {
        check(&db, query, &mut failures);
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "integer width mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// Integers spanning every storage width written by our encode path must be
/// read back identically by the reference engine.
#[test]
fn integers_written_by_us_are_read_back_by_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("int_write_ref");
    let ours_db = setup("int_write_ours");
    let seed = "CREATE TABLE w(id INTEGER PRIMARY KEY, a INTEGER);";
    for db in [&reference, &ours_db] {
        sqlite3(db, seed);
    }
    let values = "(0), (1), (-1), (127), (128), (-129), (32768), (-32769),\
         (8388608), (-8388609), (2147483648), (-2147483649),\
         (140737488355328), (-140737488355329),\
         (9223372036854775807), (-9223372036854775808)";
    sqlite3(&reference, &format!("INSERT INTO w(a) VALUES {values};"));
    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database for writing");
        executor::execute_all(&mut pager, &format!("INSERT INTO w(a) VALUES {values};"))
            .expect("inserting integers failed");
    }

    let query = "SELECT id, typeof(a), a, quote(a) FROM w ORDER BY id";
    let expected = sqlite3(&reference, query);
    let actual = sqlite3(&ours_db, query);
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert_eq!(actual.trim_end(), expected.trim_end());
}

/// BLOBs inserted through our write path must be stored byte for byte, as
/// read back by the reference engine.
#[test]
fn blob_written_by_us_is_read_back_by_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("blob_write_ref");
    let ours_db = setup("blob_write_ours");
    let seed = "CREATE TABLE w(id INTEGER PRIMARY KEY, x BLOB);";
    for db in [&reference, &ours_db] {
        sqlite3(db, seed);
    }
    let values = "(x''), (x'00'), (x'00ff'), (x'61'), (x'616263'), (NULL)";
    sqlite3(&reference, &format!("INSERT INTO w(x) VALUES {values};"));
    {
        let mut pager = Pager::open_rw(&ours_db).expect("failed to open the database for writing");
        executor::execute_all(&mut pager, &format!("INSERT INTO w(x) VALUES {values};"))
            .expect("inserting BLOBs failed");
    }

    let query = "SELECT id, typeof(x), length(x), hex(x), quote(x) FROM w ORDER BY id";
    let expected = sqlite3(&reference, query);
    let actual = sqlite3(&ours_db, query);
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert_eq!(actual.trim_end(), expected.trim_end());
}
