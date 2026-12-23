//! Differential tests for the `decimal` and `uint` collations.
//!
//! Every case is checked against the reference engine; the tests are skipped
//! when it is not present. The databases are created by the reference so the
//! comparisons exercise our reading and execution, including index probes.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-collation-num-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join("num.db")
}

fn cleanup(db: &Path) {
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn select(pager: &mut Pager, sql: &str) -> String {
    let result = executor::execute(pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    render(&result.rows)
}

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
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

/// Creates `name` with the reference engine and runs `setup`.
fn create_with_oracle(name: &str, setup: &str) -> PathBuf {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    sqlite3(&db, setup);
    db
}

/// Compares our result of `sql` with the reference engine's.
///
/// Trailing whitespace is trimmed on both sides: the shell output ends with a
/// newline, and values that end in spaces (or an empty last row) would
/// otherwise differ only in presentation.
fn assert_matches_oracle(db: &Path, sql: &str) {
    let expected = sqlite3(db, sql);
    let actual = {
        let mut pager = Pager::open(db).unwrap();
        select(&mut pager, sql)
    };
    assert_eq!(actual.trim_end(), expected.trim_end(), "SQL: {sql}");
}

const VALUES: &[&str] = &[
    "",
    " ",
    "0",
    "00",
    "+0",
    "-0",
    "1",
    "01",
    "001",
    "+1",
    "-1",
    "1.0",
    "1.00",
    "1.5",
    "1.50",
    "0.5",
    ".5",
    "0.05",
    "10",
    "9",
    "-10",
    "-9",
    "-1.5",
    "-1.50",
    "1e2",
    "100",
    "1E+2",
    "1e-2",
    "0.01",
    " 1",
    "1 ",
    "1x",
    "x",
    "abc",
    "1.2.3",
    "--1",
    "+",
    "-",
    ".",
    "e5",
    "1e",
    "1e+",
    "1e-",
    "1e1000001",
    "1e1000002",
    "  -003.1400e2  ",
    "18446744073709551616",
    "9223372036854775808",
    "0000000000000000000000000009",
    "999999999999999999999999999",
];

const UINT_VALUES: &[&str] = &[
    "",
    "0",
    "00",
    "1",
    "01",
    "9",
    "10",
    "010",
    "x",
    "x0",
    "x00",
    "x1",
    "x9",
    "x10",
    "x00123y",
    "123",
    "123x",
    "x123",
    "a",
    "A",
    "b",
    "-1",
    "+1",
    "1.5",
    "1.10",
    "a0b",
    "a00b",
    "a1b",
    "a10b",
    "999999999999999999999999",
    "1000000000000000000000000",
    "0a",
    "a0",
    "00a",
    "a00",
];

/// Deterministic xorshift64 PRNG: the fuzz cases reproduce exactly.
fn xorshift(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

fn random_texts(seed: u64, alphabet: &[u8], count: usize) -> Vec<String> {
    let mut state = seed;
    (0..count)
        .map(|_| {
            let length = (xorshift(&mut state) % 13) as usize;
            (0..length)
                .map(|_| char::from(alphabet[(xorshift(&mut state) as usize) % alphabet.len()]))
                .collect()
        })
        .collect()
}

fn values_table(name: &str, column_type: &str, values: &[String]) -> PathBuf {
    let mut setup = format!("CREATE TABLE t(id INTEGER PRIMARY KEY, v {column_type});");
    for (index, value) in values.iter().enumerate() {
        let _ = write!(
            setup,
            "INSERT INTO t VALUES ({}, '{}');",
            index + 1,
            value.replace('\'', "''")
        );
    }
    create_with_oracle(name, &setup)
}

fn text_table(name: &str) -> PathBuf {
    let mut setup = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);");
    for (index, value) in VALUES.iter().enumerate() {
        let _ = write!(
            setup,
            "INSERT INTO t VALUES ({}, '{}');",
            index + 1,
            value.replace('\'', "''")
        );
    }
    create_with_oracle(name, &setup)
}

fn uint_table(name: &str) -> PathBuf {
    let mut setup = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);");
    for (index, value) in UINT_VALUES.iter().enumerate() {
        let _ = write!(
            setup,
            "INSERT INTO t VALUES ({}, '{}');",
            index + 1,
            value.replace('\'', "''")
        );
    }
    create_with_oracle(name, &setup)
}

#[test]
fn collation_list_matches_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = create_with_oracle("list", "CREATE TABLE t(x);");
    assert_matches_oracle(&db, "PRAGMA collation_list;");
    cleanup(&db);
}

#[test]
fn decimal_ordering_matches_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = text_table("decimal-order");
    for sql in [
        "SELECT v FROM t ORDER BY v COLLATE decimal, id;",
        "SELECT v FROM t ORDER BY v COLLATE decimal DESC, id;",
        "SELECT id FROM t ORDER BY v COLLATE decimal, id;",
        "SELECT v FROM t ORDER BY v COLLATE decimal, v, id;",
        "SELECT min(v COLLATE decimal), max(v COLLATE decimal) FROM t;",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn decimal_comparisons_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = text_table("decimal-compare");
    for sql in [
        "SELECT count(*) FROM t WHERE v = '1' COLLATE decimal;",
        "SELECT count(*) FROM t WHERE v < '0' COLLATE decimal;",
        "SELECT count(*) FROM t WHERE v > '-1' COLLATE decimal;",
        "SELECT count(*) FROM t WHERE v = '1e2' COLLATE decimal;",
        "SELECT count(*) FROM t WHERE v BETWEEN '0.5' AND '10' COLLATE decimal;",
        "SELECT count(*) FROM t WHERE '10' < v COLLATE decimal;",
        "SELECT count(*) FROM t WHERE (v COLLATE decimal) IN ('1', '10', '1e2');",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn decimal_set_operations_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = text_table("decimal-sets");
    for sql in [
        "SELECT DISTINCT v COLLATE decimal FROM t;",
        "SELECT DISTINCT v COLLATE decimal, length(v) FROM t;",
        "SELECT v COLLATE decimal, count(*) FROM t GROUP BY v COLLATE decimal;",
        "SELECT v COLLATE decimal FROM t UNION SELECT v COLLATE decimal FROM t;",
        "SELECT v COLLATE decimal FROM t INTERSECT SELECT '1.0' COLLATE decimal;",
        "SELECT v COLLATE decimal FROM t EXCEPT SELECT '0' COLLATE decimal;",
        "SELECT v COLLATE decimal FROM t UNION ALL SELECT v COLLATE decimal FROM t;",
        "SELECT v COLLATE decimal FROM t UNION SELECT '1.0' COLLATE decimal ORDER BY 1;",
        "SELECT count(DISTINCT v COLLATE decimal) FROM t;",
        "SELECT v COLLATE decimal AS d FROM t ORDER BY d;",
        "SELECT v COLLATE decimal FROM t ORDER BY 1;",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn decimal_index_probes_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = text_table("decimal-index");
    sqlite3(&db, "CREATE INDEX ix ON t(v COLLATE decimal);");
    for sql in [
        "SELECT id, v FROM t WHERE v = '1' COLLATE decimal ORDER BY id;",
        "SELECT id, v FROM t WHERE v = '1e2' COLLATE decimal ORDER BY id;",
        "SELECT id, v FROM t WHERE v = '  -003.1400e2  ' COLLATE decimal ORDER BY id;",
        "SELECT id, v FROM t WHERE v = '-0' COLLATE decimal ORDER BY id;",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn decimal_table_column_matches_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut setup = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT COLLATE decimal);");
    for (index, value) in VALUES.iter().enumerate() {
        let _ = write!(
            setup,
            "INSERT INTO t VALUES ({}, '{}');",
            index + 1,
            value.replace('\'', "''")
        );
    }
    let db = create_with_oracle("decimal-column", &setup);
    for sql in [
        "SELECT v FROM t ORDER BY v, id;",
        "SELECT v, count(*) FROM t GROUP BY v;",
        "SELECT DISTINCT v FROM t;",
        "SELECT v FROM t UNION SELECT v FROM t;",
        "SELECT v FROM t INTERSECT SELECT '1.0';",
        "SELECT v FROM t EXCEPT SELECT '0';",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn uint_ordering_and_comparisons_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = uint_table("uint-order");
    for sql in [
        "SELECT v FROM t ORDER BY v COLLATE uint, id;",
        "SELECT v FROM t ORDER BY v COLLATE uint DESC, id;",
        "SELECT count(*) FROM t WHERE v = 'x123' COLLATE uint;",
        "SELECT count(*) FROM t WHERE v < 'x10' COLLATE uint;",
        "SELECT count(*) FROM t WHERE v > 'a0' COLLATE uint;",
        "SELECT min(v COLLATE uint), max(v COLLATE uint) FROM t;",
        "SELECT DISTINCT v COLLATE uint FROM t;",
        "SELECT v COLLATE uint, count(*) FROM t GROUP BY v COLLATE uint;",
        "SELECT v COLLATE uint FROM t UNION SELECT v COLLATE uint FROM t;",
        "SELECT v COLLATE uint FROM t INTERSECT SELECT 'x001' COLLATE uint;",
        "SELECT v COLLATE uint FROM t EXCEPT SELECT '0' COLLATE uint;",
        "SELECT count(DISTINCT v COLLATE uint) FROM t;",
        "SELECT v COLLATE uint FROM t ORDER BY 1;",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn decimal_random_texts_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let values = random_texts(0xdec1_0000_1234_5678, b"0123456789.eE+- x", 30);
    let db = values_table("decimal-fuzz", "TEXT", &values);
    for sql in [
        "SELECT id FROM t ORDER BY v COLLATE decimal, id;",
        "SELECT id FROM t ORDER BY v COLLATE decimal DESC, id;",
        "SELECT count(*) FROM t a, t b WHERE a.v = b.v COLLATE decimal;",
        "SELECT count(*) FROM (SELECT v COLLATE decimal AS g FROM t GROUP BY g);",
        "SELECT count(*) FROM (SELECT DISTINCT v COLLATE decimal FROM t);",
        "SELECT count(*) FROM (SELECT v COLLATE decimal FROM t INTERSECT SELECT v FROM t);",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn uint_random_texts_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let values = random_texts(0x0717_0000_8765_4321, b"0123456789abx+-. ", 30);
    let db = values_table("uint-fuzz", "TEXT", &values);
    for sql in [
        "SELECT id FROM t ORDER BY v COLLATE uint, id;",
        "SELECT id FROM t ORDER BY v COLLATE uint DESC, id;",
        "SELECT count(*) FROM t a, t b WHERE a.v = b.v COLLATE uint;",
        "SELECT count(*) FROM (SELECT v COLLATE uint AS g FROM t GROUP BY g);",
        "SELECT count(*) FROM (SELECT DISTINCT v COLLATE uint FROM t);",
        "SELECT count(*) FROM (SELECT v COLLATE uint FROM t EXCEPT SELECT v FROM t);",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}

#[test]
fn uint_index_probes_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = uint_table("uint-index");
    sqlite3(&db, "CREATE INDEX ix ON t(v COLLATE uint);");
    for sql in [
        "SELECT id, v FROM t WHERE v = 'x1' COLLATE uint ORDER BY id;",
        "SELECT id, v FROM t WHERE v = 'x001' COLLATE uint ORDER BY id;",
        "SELECT id, v FROM t WHERE v = 'a0b' COLLATE uint ORDER BY id;",
        "SELECT id, v FROM t WHERE v = '0' COLLATE uint ORDER BY id;",
    ] {
        assert_matches_oracle(&db, sql);
    }
    cleanup(&db);
}
