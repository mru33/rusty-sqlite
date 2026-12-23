//! Text encoding handling: UTF-16 databases, non-UTF-8 text, multi-byte
//! UTF-8, embedded NULs and the text/blob distinction.
//!
//! Valid-UTF-8 cases are differential: the database is created by the
//! reference SQLite CLI and every query must render exactly like it. Cases
//! where the bytes are not valid UTF-8 pin our own error instead, and the
//! oracle is used afterwards to prove the file is still readable.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        pager::{Pager, TextEncoding},
        record::Value,
        schema,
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
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-encoding-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

fn render(values: &[Value]) -> String {
    values
        .iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

/// Runs one query read-only and renders its rows like the CLI.
fn ours(db: &Path, sql: &str) -> Result<String, Error> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)?;
    Ok(result
        .rows
        .iter()
        .map(|row| render(row))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Compares every query's exact output (row order included) with the oracle.
fn check(name: &str, seed: &str, queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    sqlite3(&db, seed);

    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(&db, query);
        let actual =
            ours(&db, query).unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {query}"));
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    cleanup(&db);
    assert!(
        failures.is_empty(),
        "encoding differential mismatches ({name}):\n{}",
        failures.join("\n\n")
    );
}

/// A UTF-16 database is not transcoded: the header is recognized, but text is
/// decoded as UTF-8, so schema names carry embedded NULs and lookups miss.
///
/// This pins today's behaviour: no garbage rows are ever returned (the query
/// errors). A clear `Unsupported` error would be friendlier and is the
/// intended future behaviour, but is not what happens now.
#[test]
fn utf16_database_is_recognized_but_not_read() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("utf16");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA encoding='UTF-16le'; CREATE TABLE t(a); INSERT INTO t VALUES('x');",
    );
    // The oracle stores the value as UTF-16le: 0x78 0x00.
    assert_eq!(sqlite3(&db, "SELECT hex(a) FROM t;").trim(), "7800");

    let mut pager = Pager::open(&db).expect("the file itself is a valid database");
    assert_eq!(pager.header().text_encoding, TextEncoding::Utf16Le);
    // The header value is reported verbatim.
    let encoding = executor::execute(&mut pager, "PRAGMA encoding").unwrap();
    assert_eq!(
        encoding.rows,
        vec![vec![Value::Text("UTF-16le".to_owned())]]
    );

    // The schema is read as raw UTF-16le bytes interpreted as UTF-8: ASCII
    // text becomes letters separated by NULs instead of being transcoded.
    let entries = schema::load(&mut pager).expect("the schema pages still parse");
    let entry = entries
        .iter()
        .find(|entry| entry.name.starts_with('t'))
        .unwrap();
    assert_ne!(entry.name, "t");
    assert!(
        entry.name.contains('\0'),
        "name was not transcoded: {:?}",
        entry.name
    );
    assert!(
        entry.sql.as_deref().is_some_and(|sql| sql.contains('\0')),
        "sql was not transcoded: {:?}",
        entry.sql
    );

    // Because the decoded name is "t\0" and not "t", the table cannot be
    // looked up. The important part is that this is an error, not rows of
    // half-decoded garbage.
    match executor::execute(&mut pager, "SELECT a FROM t") {
        Err(Error::TableNotFound(name)) => assert_eq!(name, "t"),
        other => panic!("expected a table-not-found error, got {other:?}"),
    }

    drop(pager);
    // The oracle still reads its own file; we never wrote to it.
    assert_eq!(sqlite3(&db, "SELECT a FROM t;").trim(), "x");
    cleanup(&db);
}

/// Text that is not valid UTF-8 is rejected on read with a clear error, and a
/// VACUUM preserves the bytes instead of dropping or re-encoding them.
#[test]
fn non_utf8_text_errors_on_select_and_survives_vacuum() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("non-utf8");
    let _ = fs::remove_file(&db);
    // 0x80 alone is not valid UTF-8; 'ok' is.
    sqlite3(
        &db,
        "CREATE TABLE t(a); INSERT INTO t VALUES(CAST(x'80' AS TEXT)), ('ok');",
    );
    assert_eq!(sqlite3(&db, "SELECT hex(a) FROM t;").trim(), "80\n6F6B");

    // Opening the file works: the problem is the one text value.
    let mut pager = Pager::open(&db).unwrap();
    match executor::execute(&mut pager, "SELECT a FROM t") {
        Err(Error::Unsupported(what)) => {
            assert_eq!(what, "non-UTF-8 text");
        }
        other => panic!("expected an Unsupported error, got {other:?}"),
    }
    // The error is per value, so the valid row is still readable.
    let valid = executor::execute(&mut pager, "SELECT a FROM t WHERE rowid = 2").unwrap();
    assert_eq!(valid.rows, vec![vec![Value::Text("ok".to_owned())]]);
    drop(pager);

    // VACUUM copies records byte for byte rather than through Value.
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "VACUUM").unwrap();
    }

    // The oracle still reads the database and the bytes are unchanged.
    assert_eq!(sqlite3(&db, "SELECT hex(a) FROM t;").trim(), "80\n6F6B");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    cleanup(&db);
}

/// Emoji, CJK and combining marks round-trip through SELECT, length, substr,
/// LIKE, ORDER BY and an index equality probe exactly like SQLite.
#[test]
fn multibyte_utf8_matches_reference() {
    check(
        "multibyte",
        "CREATE TABLE m(id INTEGER, s TEXT);\
         CREATE INDEX ms ON m(s);\
         INSERT INTO m VALUES\
             (1, 'héllo'), (2, '😀 emoji'), (3, '漢字かな'),\
             (4, 'e\u{301}combining'), (5, 'Zebra'), (6, 'apple');",
        &[
            "SELECT id, s FROM m ORDER BY id",
            // length counts characters, not bytes.
            "SELECT length(s), hex(s) FROM m ORDER BY id",
            "SELECT substr(s, 2, 2) FROM m ORDER BY id",
            "SELECT s FROM m WHERE s LIKE '%o%' ORDER BY id",
            "SELECT s FROM m ORDER BY s",
            // Index equality probes (one ASCII prefix, one exact multi-byte).
            "SELECT id FROM m WHERE s = '漢字かな'",
            "SELECT id FROM m WHERE s = '😀 emoji'",
            "SELECT count(*) FROM m WHERE s LIKE 'h%'",
        ],
    );
}

/// Embedded NUL bytes keep their byte-wise ordering and equality. `length()`
/// and `quote()` are deliberately not compared: SQLite stops at the first NUL
/// while this engine keeps counting/rendering the whole value.
#[test]
fn nul_bytes_match_reference_for_order_and_equality() {
    check(
        "nul",
        "CREATE TABLE n(a);\
         INSERT INTO n VALUES\
             (CAST(x'610062' AS TEXT)), ('a'), ('a0b'),\
             (CAST(x'61' AS TEXT)), (CAST(x'6100' AS TEXT));",
        &[
            "SELECT hex(a) FROM n ORDER BY a",
            "SELECT hex(a) FROM n WHERE a > 'a' ORDER BY a",
            "SELECT count(*) FROM n WHERE a = CAST(x'610062' AS TEXT)",
            "SELECT count(*) FROM n WHERE a = 'a'",
            "SELECT hex(a) FROM n GROUP BY a ORDER BY a",
        ],
    );
}

/// Empty TEXT, embedded NULs and a long multi-byte TEXT value stored by the
/// reference engine must decode to the same bytes and type. `length()` and
/// `substr()` are avoided for the NUL rows: SQLite stops at the first NUL while
/// this engine keeps going, a known divergence outside the record format.
#[test]
fn text_storage_edge_cases_match_reference() {
    let long: String = "é漢😀a".repeat(150);
    check(
        "text-edges",
        &format!(
            "CREATE TABLE t(k INTEGER PRIMARY KEY, s TEXT);\
             INSERT INTO t(s) VALUES\
                 (''), (CAST(x'00' AS TEXT)), (CAST(x'610062' AS TEXT)),\
                 ('{long}'), (NULL);"
        ),
        &[
            "SELECT k, typeof(s), hex(s) FROM t ORDER BY k",
            "SELECT k, typeof(s), length(s) FROM t WHERE k = 1 OR k = 4 OR k = 5 ORDER BY k",
            "SELECT k, hex(s) FROM t ORDER BY s, k",
            "SELECT count(*) FROM t WHERE s = ''",
            "SELECT count(*) FROM t WHERE s IS NULL",
            "SELECT k FROM t WHERE s = CAST(x'610062' AS TEXT)",
            "SELECT hex(max(s)), hex(min(s)) FROM t",
        ],
    );
}

/// TEXT and BLOB with the same bytes are distinct types, compare differently
/// and sort text before blob.
#[test]
fn blob_and_text_are_distinct() {
    check(
        "blob-text",
        "CREATE TABLE b(v);\
         INSERT INTO b VALUES\
             ('a'), (CAST('a' AS BLOB)), ('b'), (CAST('b' AS BLOB)),\
             (CAST(x'61' AS TEXT)), (x'61'), (x'62');",
        &[
            "SELECT typeof(v), quote(v), hex(v) FROM b ORDER BY rowid",
            // Text sorts before blob regardless of the bytes.
            "SELECT typeof(v), quote(v) FROM b ORDER BY v, rowid",
            "SELECT count(*) FROM b WHERE v = 'a'",
            "SELECT count(*) FROM b WHERE v = CAST('a' AS BLOB)",
        ],
    );
}
