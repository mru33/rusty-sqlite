//! Differential tests for index key rules: DESC and non-BINARY collations.
//!
//! Each test creates a database with the reference `sqlite3`, then compares
//! our queries (and, for writes, the reference engine's integrity check).

use std::{
    cmp::Ordering,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{
        keyinfo::{KeyField, KeyInfo},
        pager::Pager,
        record::{Collation, Value},
    },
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
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-keyinfo-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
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

fn select(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_rw(db).unwrap();
    render(&executor::execute(&mut pager, sql).unwrap().rows)
}

/// Compares our result of `sql` with the reference engine's.
fn assert_matches_oracle(db: &Path, sql: &str) {
    let expected = sqlite3(db, sql);
    assert_eq!(select(db, sql), expected.trim_end(), "query: {sql}");
}

#[test]
fn desc_and_nocase_explicit_index_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("explicit");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a TEXT, b TEXT);\
         CREATE INDEX i ON t(a DESC, b COLLATE NOCASE);\
         INSERT INTO t VALUES ('B', 'x'), ('a', 'Y'), ('A', 'y'), ('b', 'z'),\
                              ('a', 'y'), (NULL, 'n');",
    );

    for sql in [
        "SELECT a, b FROM t WHERE a = 'a' ORDER BY a, b;",
        "SELECT a, b FROM t WHERE a = 'A' ORDER BY a, b;",
        "SELECT a, b FROM t WHERE b = 'y' ORDER BY a, b;",
        "SELECT a, b FROM t WHERE a = 'a' COLLATE NOCASE ORDER BY a, b;",
        "SELECT a, b FROM t ORDER BY a DESC, b;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn without_rowid_desc_primary_key_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("wr-desc");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE w(a TEXT, b INTEGER, v TEXT, PRIMARY KEY(a DESC)) WITHOUT ROWID;\
         INSERT INTO w VALUES ('b', 1, 'x'), ('a', 2, 'y'), ('c', 3, 'z');",
    );

    for sql in [
        "SELECT a, b, v FROM w;",
        "SELECT a, b, v FROM w WHERE a = 'b';",
        "SELECT a, b, v FROM w ORDER BY a;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn without_rowid_nocase_composite_primary_key_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("wr-nocase");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE w(a TEXT, b TEXT, v TEXT,\
              PRIMARY KEY(a COLLATE NOCASE, b)) WITHOUT ROWID;\
         INSERT INTO w VALUES ('A', 'x', '1'), ('a', 'y', '2'), ('B', 'x', '3');",
    );

    for sql in [
        "SELECT a, b, v FROM w;",
        "SELECT a, b, v FROM w WHERE a = 'a';",
        "SELECT a, b, v FROM w WHERE a = 'A' COLLATE NOCASE AND b = 'x';",
        "SELECT a, b, v FROM w ORDER BY a, b;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn unique_nocase_autoindex_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("unique-nocase");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE u(a TEXT COLLATE NOCASE UNIQUE, v TEXT);\
         INSERT INTO u VALUES ('A', '1'), ('b', '2');",
    );

    for sql in [
        "SELECT a, v FROM u WHERE a = 'a';",
        "SELECT a, v FROM u WHERE a = 'A';",
        "SELECT a, v FROM u ORDER BY a;",
    ] {
        assert_matches_oracle(&db, sql);
    }

    // The NOCASE autoindex also rejects a differently-cased duplicate.
    let mut pager = Pager::open_rw(&db).unwrap();
    assert!(executor::execute(&mut pager, "INSERT INTO u VALUES ('a', '3');").is_err());
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn our_desc_nocase_index_is_valid_for_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("write-desc-nocase");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a TEXT, b TEXT);\
             INSERT INTO t VALUES ('B', 'x'), ('a', 'Y'), ('A', 'y'), ('b', 'z'),\
                                  ('a', 'y');",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE INDEX i ON t(a DESC, b COLLATE NOCASE);").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE b = 'x';").unwrap();
        executor::execute(&mut pager, "UPDATE t SET a = 'zz' WHERE b = 'z';").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_matches_oracle(&db, "SELECT a, b FROM t ORDER BY a, b;");
    assert_matches_oracle(&db, "SELECT a, b FROM t WHERE a = 'a' ORDER BY a, b;");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

// ---------------------------------------------------------------------------
// Seeded differential tests against the reference engine.
//
// Each case builds a real table and index in the reference `sqlite3`, reads
// the index back in key order, and compares that order with the order
// `KeyInfo` computes for the same key rules. The cases come from a fixed-seed
// xorshift PRNG, so they reproduce exactly on every run.
// ---------------------------------------------------------------------------

/// Deterministic xorshift64 PRNG: no dependency, identical on every run.
fn xorshift(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

/// One test cell, kept both as an engine value and as a SQL literal.
#[derive(Clone, Debug, PartialEq)]
enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Cell {
    fn value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(*value),
            Self::Real(value) => Value::Real(*value),
            Self::Text(value) => Value::Text(value.clone()),
            Self::Blob(value) => Value::Blob(value.clone()),
        }
    }

    fn sql(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Integer(value) => value.to_string(),
            Self::Real(value) => format!("{value:?}"),
            Self::Text(value) => format!("'{}'", value.replace('\'', "''")),
            Self::Blob(value) => {
                let mut hex = String::with_capacity(value.len() * 2);
                for byte in value {
                    let _ = write!(hex, "{byte:02x}");
                }
                format!("X'{hex}'")
            }
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

/// Characters that exercise case folding, trailing spaces and multi-byte text.
const TEXT_CHARS: &[char] = &[
    'a', 'A', 'b', 'B', 'z', 'Z', ' ', ' ', '0', '9', '-', '_', 'é', '漢', '\t',
];

fn random_text(state: &mut u64) -> String {
    let len = (xorshift(state) % 8) as usize;
    (0..len)
        .map(|_| TEXT_CHARS[(xorshift(state) as usize) % TEXT_CHARS.len()])
        .collect()
}

fn random_integer(state: &mut u64) -> i64 {
    // i64::MIN is left out: SQLite parses -9223372036854775808 as a REAL.
    const BOUNDARIES: &[i64] = &[
        i64::MIN + 1,
        -1_000_000_000_000,
        -129,
        -1,
        0,
        1,
        127,
        128,
        1_000_000_000_000,
        i64::MAX,
    ];
    if xorshift(state) & 1 == 0 {
        BOUNDARIES[(xorshift(state) as usize) % BOUNDARIES.len()]
    } else {
        let magnitude = (xorshift(state) >> 1) as i64;
        if xorshift(state) & 1 == 0 {
            magnitude
        } else {
            -magnitude
        }
    }
}

fn random_real(state: &mut u64) -> f64 {
    const SPECIALS: &[f64] = &[
        0.0, -0.0, 0.5, -0.5, 1.0, -1.0, 1.5, 2.0, -2.25, 10.0, -10.0, 1e100, -1e100, 1e-100,
        123.456, -123.456,
    ];
    if xorshift(state) & 1 == 0 {
        SPECIALS[(xorshift(state) as usize) % SPECIALS.len()]
    } else {
        (xorshift(state) as i64) as f64 / 256.0
    }
}

fn random_cell(state: &mut u64) -> Cell {
    match xorshift(state) % 6 {
        0 => Cell::Null,
        1 => Cell::Integer(random_integer(state)),
        2 => Cell::Real(random_real(state)),
        4 => {
            let len = (xorshift(state) % 6) as usize;
            Cell::Blob((0..len).map(|_| xorshift(state) as u8).collect())
        }
        _ => Cell::Text(random_text(state)),
    }
}

const COLUMNS: [&str; 3] = ["a", "b", "c"];

fn collation_sql(collation: Collation) -> &'static str {
    match collation {
        Collation::Binary => "BINARY",
        Collation::NoCase => "NOCASE",
        Collation::RTrim => "RTRIM",
    }
}

fn random_spec(state: &mut u64) -> Vec<(Collation, bool)> {
    (0..COLUMNS.len())
        .map(|_| {
            let collation = match xorshift(state) % 3 {
                0 => Collation::Binary,
                1 => Collation::NoCase,
                _ => Collation::RTrim,
            };
            (collation, xorshift(state) & 1 == 0)
        })
        .collect()
}

/// Creates `t(a, b, c)` with `rows`, then an index using `spec`, and returns
/// the key rules of that index (three fields plus the rowid suffix).
#[allow(clippy::type_complexity)]
fn seeded_table(
    name: &str,
    seed: u64,
    row_count: usize,
) -> (PathBuf, Vec<[Cell; 3]>, KeyInfo, Vec<(Collation, bool)>) {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    let mut state = seed;
    let mut rows: Vec<[Cell; 3]> = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        let mut row = [
            random_cell(&mut state),
            random_cell(&mut state),
            random_cell(&mut state),
        ];
        // Reuse a prefix of the previous row now and then, so equal-prefix
        // and rowid tie-break cases are guaranteed to appear.
        if !rows.is_empty() && xorshift(&mut state).is_multiple_of(3) {
            let previous = &rows[rows.len() - 1];
            let reuse = 1 + (xorshift(&mut state) % 2) as usize;
            row[..reuse].clone_from_slice(&previous[..reuse]);
        }
        rows.push(row);
    }

    let mut sql = String::from("CREATE TABLE t(a, b, c);");
    for chunk in rows.chunks(40) {
        let values: Vec<String> = chunk
            .iter()
            .map(|row| format!("({},{},{})", row[0].sql(), row[1].sql(), row[2].sql()))
            .collect();
        let _ = write!(sql, "INSERT INTO t(a,b,c) VALUES {};", values.join(","));
    }

    let spec = random_spec(&mut state);
    let terms: Vec<String> = spec
        .iter()
        .enumerate()
        .map(|(index, &(collation, descending))| {
            format!(
                "{} COLLATE {} {}",
                COLUMNS[index],
                collation_sql(collation),
                if descending { "DESC" } else { "ASC" }
            )
        })
        .collect();
    let _ = write!(sql, "CREATE INDEX i ON t({});", terms.join(", "));
    sqlite3(&db, &sql);

    let mut fields: Vec<KeyField> = spec
        .iter()
        .map(|&(collation, descending)| KeyField::new(collation, descending))
        .collect();
    fields.push(KeyField::ASC_BINARY);
    (db, rows, KeyInfo::new(fields), spec)
}

/// Rows as full index keys (values plus rowid), in the order `key` gives.
fn index_order(rows: &[[Cell; 3]], key: &KeyInfo) -> Vec<(i64, Vec<Value>)> {
    let mut entries: Vec<(i64, Vec<Value>)> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let rowid = i64::try_from(index).unwrap() + 1;
            (
                rowid,
                vec![
                    row[0].value(),
                    row[1].value(),
                    row[2].value(),
                    Value::Integer(rowid),
                ],
            )
        })
        .collect();
    entries.sort_by(|left, right| key.compare_values(&left.1, &right.1));
    entries
}

fn oracle_rowids(db: &Path, sql: &str) -> Vec<i64> {
    sqlite3(db, sql)
        .lines()
        .map(|line| line.trim().parse().expect("sqlite3 did not print a rowid"))
        .collect()
}

/// Orders the same rows by `KeyInfo` as the reference index orders them.
#[test]
fn seeded_mixed_directions_and_collations_match_the_oracle_index_order() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let mut reordered = false;
    for seed in [0x5eed_0001_u64, 0x5eed_0002, 0x5eed_0003] {
        let (db, rows, key, spec) = seeded_table(&format!("order-{seed}"), seed, 80);
        let oracle = oracle_rowids(&db, "SELECT rowid FROM t INDEXED BY i;");
        let expected: Vec<i64> = index_order(&rows, &key)
            .into_iter()
            .map(|(rowid, _)| rowid)
            .collect();
        assert_eq!(oracle, expected, "seed {seed}, spec {spec:?}");
        let insertion_order: Vec<i64> = (1..=rows.len() as i64).collect();
        reordered |= oracle != insertion_order;
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }
    assert!(
        reordered,
        "no case reordered the rows; the generated data is too uniform"
    );
}

/// Short keys: probes of 0..=3 fields must select the same index range as
/// the reference engine, NULLs included (`IS` is the NULL-safe equality).
#[test]
fn seeded_prefix_probes_match_the_oracle_index_range() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, rows, key, spec) = seeded_table("prefix", 0xdead_0001, 60);
    let mut state = 0xdead_0001;
    let mut probes: Vec<Vec<Cell>> = Vec::new();
    for _ in 0..40 {
        let row = &rows[(xorshift(&mut state) as usize) % rows.len()];
        let len = (xorshift(&mut state) % 4) as usize;
        probes.push(row[..len].to_vec());
    }
    // Probes that match nothing, to cover keys outside the index.
    for _ in 0..10 {
        probes.push(vec![random_cell(&mut state)]);
    }

    let ordered = index_order(&rows, &key);
    let (mut matched, mut empty, mut multi) = (0, 0, 0);
    for probe in &probes {
        let conditions: Vec<String> = probe
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                format!(
                    "{} IS {} COLLATE {}",
                    COLUMNS[index],
                    cell.sql(),
                    collation_sql(spec[index].0)
                )
            })
            .collect();
        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        let oracle = oracle_rowids(
            &db,
            &format!("SELECT rowid FROM t INDEXED BY i{where_clause};"),
        );

        let values: Vec<Value> = probe.iter().map(Cell::value).collect();
        let expected: Vec<i64> = ordered
            .iter()
            .filter(|(_, cell)| key.compare_prefix(&values, cell) == Ordering::Equal)
            .map(|(rowid, _)| *rowid)
            .collect();
        assert_eq!(oracle, expected, "probe {probe:?}, spec {spec:?}");
        match expected.len() {
            0 => empty += 1,
            1 => matched += 1,
            _ => {
                matched += 1;
                multi += 1;
            }
        }
    }
    assert!(
        matched > 0 && empty > 0 && multi > 0,
        "probes must include matches, multi-row matches and misses: {matched}/{empty}/{multi}"
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// SQL equality: non-NULL probes match `matches_prefix` and our executor's
/// answer for the same query.
#[test]
fn seeded_equality_probes_match_the_oracle_and_our_executor() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let (db, rows, key, spec) = seeded_table("equality", 0xbeef_0001, 50);
    let mut state = 0xbeef_0001;
    let (mut matched, mut unmatched) = (0, 0);
    let mut probes: Vec<Vec<Cell>> = Vec::new();
    for _ in 0..30 {
        let row = &rows[(xorshift(&mut state) as usize) % rows.len()];
        let len = 1 + (xorshift(&mut state) % 3) as usize;
        probes.push(row[..len].to_vec());
    }
    // Values that are unlikely to exist, so misses are covered too.
    for _ in 0..10 {
        probes.push(vec![random_cell(&mut state)]);
    }
    for probe in &probes {
        if probe.iter().any(Cell::is_null) {
            continue; // `=` never matches NULL; the IS test covers those
        }
        let conditions: Vec<String> = probe
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                format!(
                    "{} = {} COLLATE {}",
                    COLUMNS[index],
                    cell.sql(),
                    collation_sql(spec[index].0)
                )
            })
            .collect();
        let where_clause = format!(" WHERE {}", conditions.join(" AND "));

        let mut oracle = oracle_rowids(&db, &format!("SELECT rowid FROM t{where_clause};"));
        oracle.sort_unstable();
        let values: Vec<Value> = probe.iter().map(Cell::value).collect();
        let mut expected: Vec<i64> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                key.matches_prefix(&values, &[row[0].value(), row[1].value(), row[2].value()])
            })
            .map(|(index, _)| i64::try_from(index).unwrap() + 1)
            .collect();
        expected.sort_unstable();
        assert_eq!(oracle, expected, "probe {probe:?}, spec {spec:?}");
        if oracle.is_empty() {
            unmatched += 1;
        } else {
            matched += 1;
        }

        let mut ours: Vec<i64> = select(&db, &format!("SELECT rowid FROM t{where_clause};"))
            .lines()
            .map(|line| line.trim().parse().expect("our engine printed a non-rowid"))
            .collect();
        ours.sort_unstable();
        assert_eq!(ours, oracle, "engine probe {probe:?}, spec {spec:?}");
    }
    assert!(
        matched > 0 && unmatched > 0,
        "probes must include matches and misses: {matched}/{unmatched}"
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
