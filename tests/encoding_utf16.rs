//! UTF-16 database round-trips against the reference SQLite.
//!
//! The oracle creates UTF-16le/be databases that we read, and databases we
//! write are validated by the oracle (`PRAGMA integrity_check`, exact rows,
//! schema lookups). Both directions run for little and big endian.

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
    let dir = std::env::temp_dir().join(format!(
        "rusty-encoding-utf16-{}-{name}",
        std::process::id()
    ));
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

fn render_result(result: &executor::QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|row| render(row))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs SQL read-only and renders the rows like the CLI.
fn ours(db: &Path, sql: &str) -> Result<String, Error> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)?;
    Ok(render_result(&result))
}

/// Runs a script read-write, creating the database when it does not exist.
fn ours_write(db: &Path, sql: &str) -> Result<(), Error> {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)?;
    Ok(())
}

/// Compares each query's exact output with the oracle.
fn check_queries(db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(db, query);
        let actual =
            ours(db, query).unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {query}"));
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "UTF-16 differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

const ENCODINGS: [(&str, &str, TextEncoding); 2] = [
    ("UTF-16le", "utf16le", TextEncoding::Utf16Le),
    ("UTF-16be", "utf16be", TextEncoding::Utf16Be),
];

/// A UTF-16 database written by the oracle reads back exactly like it: text
/// is transcoded, blobs and storage classes are untouched.
#[test]
fn oracle_written_utf16_reads_like_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for (pragma, name, encoding) in ENCODINGS {
        let db = temp_db(&format!("read-{name}"));
        let _ = fs::remove_file(&db);
        sqlite3(
            &db,
            &format!(
                "PRAGMA encoding='{pragma}';
                 CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT, b BLOB, n NUMERIC);
                 INSERT INTO t(s,b,n) VALUES
                     ('héllo', x'F09F9880', 10),
                     ('', NULL, NULL),
                     (NULL, x'61', 1.5),
                     ('漢字 and emoji 😀', x'', 0),
                     ('a'||char(0)||'b', x'0102', -3);"
            ),
        );

        // The header field names the encoding and the pager agrees.
        let pager = Pager::open(&db).unwrap();
        assert_eq!(pager.header().text_encoding, encoding);
        drop(pager);

        check_queries(
            &db,
            &[
                "SELECT id, quote(s), typeof(s), length(s), typeof(b), hex(b), quote(n), typeof(n) FROM t ORDER BY id",
                "SELECT id, substr(s, 2, 2), length(substr(s, 2)) FROM t ORDER BY id",
                "SELECT id FROM t WHERE s LIKE '%😀%' ORDER BY id",
                "SELECT id FROM t WHERE s = 'héllo'",
                "SELECT id FROM t WHERE s IS NULL",
                "SELECT count(*), max(length(s)), sum(length(s)) FROM t",
                "SELECT id, quote(s) FROM t WHERE s IS NOT NULL ORDER BY id",
                "SELECT id FROM t WHERE b = x'61'",
                "SELECT s FROM t WHERE s LIKE 'pl%' ORDER BY s",
            ],
        );
        cleanup(&db);
    }
}

/// A UTF-16 database we write is accepted by the oracle: exact values,
/// schema lookups and `integrity_check` all agree, and the oracle can keep
/// editing it afterwards.
#[test]
fn our_utf16_writes_round_trip_through_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for (pragma, name, _encoding) in ENCODINGS {
        let db = temp_db(&format!("write-{name}"));
        let _ = fs::remove_file(&db);
        ours_write(
            &db,
            &format!(
                "PRAGMA encoding='{pragma}';
                 CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT, b BLOB);
                 CREATE INDEX ts ON t(s);
                 INSERT INTO t(s,b) VALUES
                     ('héllo', x'F09F9880'), ('plain', x'00ff'), ('', NULL), (NULL, x'7A');
                 INSERT INTO t(s,b) VALUES ('漢字😀', x'');"
            ),
        )
        .unwrap();

        assert_eq!(sqlite3(&db, "PRAGMA encoding;").trim(), pragma);
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(
            sqlite3(
                &db,
                "SELECT id, quote(s), hex(b), length(s) FROM t ORDER BY id;"
            ),
            "1|'héllo'|F09F9880|5\n2|'plain'|00FF|5\n3|''||0\n4|NULL|7A|\n5|'漢字😀'||3\n"
        );
        // The index we built serves the oracle's lookup.
        assert_eq!(
            sqlite3(&db, "SELECT id FROM t WHERE s = 'héllo';").trim(),
            "1"
        );

        // The oracle keeps editing the file; we read its changes.
        sqlite3(
            &db,
            "INSERT INTO t(s,b) VALUES ('oracle', x'42');
             UPDATE t SET s = '更新' WHERE id = 2;
             DELETE FROM t WHERE id = 3;",
        );
        let expected = sqlite3(&db, "SELECT id, quote(s), hex(b) FROM t ORDER BY id;");
        assert_eq!(
            ours(&db, "SELECT id, quote(s), hex(b) FROM t ORDER BY id").unwrap(),
            expected.trim_end()
        );

        // And we keep editing it too; the oracle validates the result again.
        ours_write(&db, "INSERT INTO t(s,b) VALUES ('ours again', x'01');").unwrap();
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        let expected = sqlite3(&db, "SELECT count(*), sum(length(s)) FROM t;");
        assert_eq!(
            ours(&db, "SELECT count(*), sum(length(s)) FROM t").unwrap(),
            expected.trim_end()
        );
        cleanup(&db);
    }
}

/// Schema objects with non-ASCII names and SQL text survive the encoding in
/// both directions: tables, indexes, views and triggers.
#[test]
fn utf16_schema_objects_round_trip() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for (pragma, name, _encoding) in ENCODINGS {
        let db = temp_db(&format!("schema-{name}"));
        let _ = fs::remove_file(&db);
        sqlite3(
            &db,
            &format!(
                "PRAGMA encoding='{pragma}';
                 CREATE TABLE \"té\" (\"clé\" TEXT, \"valeur\" TEXT);
                 CREATE INDEX \"idx_é\" ON \"té\"(\"valeur\");
                 CREATE VIEW \"vûe\" AS SELECT \"clé\", \"valeur\" FROM \"té\";
                 CREATE TRIGGER \"trig_é\" AFTER INSERT ON \"té\" BEGIN
                     UPDATE \"té\" SET \"valeur\" = \"valeur\" || '!' WHERE rowid = new.rowid;
                 END;
                 INSERT INTO \"té\" VALUES ('a', 'héllo');"
            ),
        );

        // Our schema loader decodes the UTF-16 SQL and we can query through it.
        check_queries(
            &db,
            &[
                "SELECT \"clé\", \"valeur\" FROM \"té\"",
                "SELECT * FROM \"vûe\"",
                "SELECT count(*) FROM sqlite_schema WHERE name = 'idx_é'",
            ],
        );
        // The trigger fires for us too.
        ours_write(&db, "INSERT INTO \"té\" VALUES ('b', 'x');").unwrap();
        assert_eq!(
            sqlite3(&db, "SELECT \"valeur\" FROM \"té\" WHERE \"clé\" = 'b';").trim(),
            "x!"
        );

        // And the objects we create are visible to the oracle.
        ours_write(
            &db,
            "CREATE TABLE \"nouveau\" (\"x\" TEXT);
             CREATE INDEX \"nidx\" ON \"nouveau\"(\"x\");
             CREATE VIEW \"nv\" AS SELECT \"x\" FROM \"nouveau\";
             INSERT INTO \"nouveau\" VALUES ('écrit');",
        )
        .unwrap();
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(sqlite3(&db, "SELECT \"x\" FROM \"nv\";").trim(), "écrit");
        assert_eq!(
            sqlite3(
                &db,
                "SELECT count(*) FROM sqlite_schema WHERE name IN ('nouveau','nidx','nv');"
            )
            .trim(),
            "3"
        );
        cleanup(&db);
    }
}

/// WITHOUT ROWID tables (index b-trees) transcode like ordinary tables.
#[test]
fn utf16_without_rowid_round_trips() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for (pragma, name, _encoding) in ENCODINGS {
        let db = temp_db(&format!("wor-{name}"));
        let _ = fs::remove_file(&db);
        sqlite3(
            &db,
            &format!(
                "PRAGMA encoding='{pragma}';
                 CREATE TABLE t(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
                 INSERT INTO t VALUES ('a', 'héllo'), ('b', '😀'), ('c', '');"
            ),
        );
        check_queries(
            &db,
            &[
                "SELECT k, v, length(v) FROM t ORDER BY k",
                "SELECT v FROM t WHERE k = 'b'",
                "SELECT count(*) FROM t",
            ],
        );

        ours_write(&db, "INSERT INTO t VALUES ('d', 'écrit');").unwrap();
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(
            sqlite3(&db, "SELECT v FROM t WHERE k = 'd';").trim(),
            "écrit"
        );
        cleanup(&db);
    }
}

/// VACUUM preserves the database encoding instead of rewriting it as UTF-8.
#[test]
fn vacuum_preserves_utf16_encoding() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for (pragma, name, encoding) in ENCODINGS {
        let db = temp_db(&format!("vacuum-{name}"));
        let _ = fs::remove_file(&db);
        sqlite3(
            &db,
            &format!(
                "PRAGMA encoding='{pragma}';
                 CREATE TABLE t(a TEXT);
                 INSERT INTO t VALUES ('héllo'), ('漢字'), ('😀'), (NULL);
                 DELETE FROM t WHERE a = '漢字';"
            ),
        );

        ours_write(&db, "VACUUM;").unwrap();

        let pager = Pager::open(&db).unwrap();
        assert_eq!(pager.header().text_encoding, encoding);
        drop(pager);
        assert_eq!(sqlite3(&db, "PRAGMA encoding;").trim(), pragma);
        assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(
            sqlite3(&db, "SELECT quote(a), length(a) FROM t ORDER BY rowid;").trim(),
            "'héllo'|5\n'😀'|1\nNULL|"
        );
        cleanup(&db);
    }
}

/// `PRAGMA encoding` cannot change a database that already has objects.
#[test]
fn encoding_cannot_change_after_objects_exist() {
    let db = temp_db("fixed-encoding");
    let _ = fs::remove_file(&db);
    ours_write(&db, "CREATE TABLE t(a);").unwrap();
    ours_write(&db, "PRAGMA encoding='UTF-16le';").unwrap();
    let pager = Pager::open(&db).unwrap();
    assert_eq!(pager.header().text_encoding, TextEncoding::Utf8);
}
