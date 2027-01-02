//! Write-path tests: our engine writes, the reference SQLite verifies.

use std::{
    cmp::Ordering,
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        btree::IndexCursor, btree_write::BtreeWriter, pager::Pager, record, record::Value, schema,
        varint,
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

fn sqlite3_stdin(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-write-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn journal_path(db: &Path) -> PathBuf {
    let mut name = OsString::from(db.as_os_str());
    name.push("-journal");
    PathBuf::from(name)
}

#[test]
fn inserts_are_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("insert");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score REAL);",
    );

    let mut pager = Pager::open_rw(&db).unwrap();

    // 300 rows force leaf and interior page splits.
    let values: Vec<String> = (0..300).map(|i| format!("('name {i}', {i}.5)")).collect();
    executor::execute(
        &mut pager,
        &format!("INSERT INTO t(name, score) VALUES {}", values.join(", ")),
    )
    .unwrap();
    executor::execute(
        &mut pager,
        "INSERT INTO t(id, name) VALUES (1000, 'explicit')",
    )
    .unwrap();
    executor::execute(
        &mut pager,
        &format!("INSERT INTO t(name) VALUES ('{}')", "y".repeat(8000)),
    )
    .unwrap();
    drop(pager);

    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "302");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT id, name, score FROM t WHERE id = 1;").trim(),
        "1|name 0|0.5"
    );
    assert_eq!(
        sqlite3(&db, "SELECT id, name FROM t WHERE id = 1000;").trim(),
        "1000|explicit"
    );
    // The 8000-byte value spans overflow pages.
    assert_eq!(
        sqlite3(&db, "SELECT length(name) FROM t WHERE id = 1001;").trim(),
        "8000"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn bulk_updates_preserve_rollback_and_sqlite_file_integrity() {
    if !oracle_available() {
        return;
    }
    let db = temp_db("bulk-update-search");
    let reference = db.with_file_name("reference.db");
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT NOT NULL);
         WITH RECURSIVE n(i) AS (VALUES(-400) UNION ALL SELECT i+1 FROM n WHERE i<400)
         INSERT INTO t SELECT i, CASE WHEN i=0 THEN printf('%.*c',10000,'x')
              WHEN i%3=0 THEN 'aaaa' ELSE 'qqqqqqqq' END FROM n;
         INSERT INTO t VALUES(-9223372036854775808,'min!'),(9223372036854775807,'max!');";
    sqlite3(&db, setup);
    sqlite3(&reference, setup);
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "UPDATE t SET v='bbbb' WHERE id>=-200").unwrap();
        executor::execute(&mut pager, "ROLLBACK").unwrap();
    }
    sqlite3(
        &reference,
        "BEGIN; UPDATE t SET v='bbbb' WHERE id>=-200; ROLLBACK;",
    );
    assert_eq!(
        sqlite3(&db, "SELECT id,hex(v) FROM t ORDER BY id;"),
        sqlite3(&reference, "SELECT id,hex(v) FROM t ORDER BY id;")
    );
    let update = "UPDATE t SET v=CASE WHEN id=0 THEN v \
                  WHEN id%17=0 THEN 'expanded-value' ELSE 'cccc' END";
    let repeat = "UPDATE t SET v=CASE WHEN id%5=0 AND id!=0 THEN 'zzzz' ELSE v END";
    let failing = "UPDATE t SET v=CASE WHEN id=100 THEN NULL ELSE 'dddd' END";
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, update).unwrap();
        executor::execute(&mut pager, repeat).unwrap();
        assert!(executor::execute(&mut pager, failing).is_err());
    }
    sqlite3(&reference, &format!("{update}; {repeat};"));
    let result = Command::new(SQLITE3).arg(&reference).arg(failing).output().unwrap();
    assert!(!result.status.success());
    assert_eq!(
        sqlite3(&db, "SELECT id,hex(v) FROM t ORDER BY id;"),
        sqlite3(&reference, "SELECT id,hex(v) FROM t ORDER BY id;")
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&reference, "PRAGMA integrity_check;").trim(), "ok");
    fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn bulk_deletes_match_sqlite_with_and_without_indexes() {
    if !oracle_available() {
        return;
    }
    for journal in ["delete", "wal"] {
        check_bulk_delete_sqlite(journal);
    }
}

fn check_bulk_delete_sqlite(journal: &str) {
    let db = temp_db(&format!("bulk-delete-parity-{journal}"));
    let reference = db.with_file_name("reference.db");
    let setup = "CREATE TABLE plain(id INTEGER PRIMARY KEY, v INTEGER, padding TEXT);
        CREATE TABLE indexed(id INTEGER PRIMARY KEY, v INTEGER, padding TEXT);
        CREATE INDEX ix ON indexed(v);
        WITH RECURSIVE n(i) AS (VALUES(-90) UNION ALL SELECT i+1 FROM n WHERE i<90)
        INSERT INTO plain SELECT i, i%13, CASE WHEN i%23=0 THEN printf('%.*c',6000,'x')
                 ELSE printf('%.*c',(i+90)%40+1,'z') END FROM n;
        INSERT INTO indexed SELECT * FROM plain;";
    sqlite3(&db, setup);
    sqlite3(&reference, setup);
    for path in [&db, &reference] {
        assert_eq!(
            sqlite3(path, &format!("PRAGMA journal_mode={journal};")).trim(),
            journal
        );
    }
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "DELETE FROM plain WHERE id%3=0").unwrap();
        executor::execute(&mut pager, "DELETE FROM indexed WHERE id%3=0").unwrap();
        executor::execute(&mut pager, "ROLLBACK").unwrap();
        for sql in [
            "DELETE FROM plain WHERE id%4=0",
            "DELETE FROM indexed WHERE id%4=0",
            "DELETE FROM plain WHERE id%7=0",
            "DELETE FROM indexed WHERE id%7=0",
        ] {
            executor::execute(&mut pager, sql).unwrap();
        }
    }
    sqlite3(
        &reference,
        "BEGIN; DELETE FROM plain WHERE id%3=0; DELETE FROM indexed WHERE id%3=0; ROLLBACK;
         DELETE FROM plain WHERE id%4=0; DELETE FROM indexed WHERE id%4=0;
         DELETE FROM plain WHERE id%7=0; DELETE FROM indexed WHERE id%7=0;",
    );
    for table in ["plain", "indexed"] {
        let sql = format!("SELECT id,v,hex(padding) FROM {table} ORDER BY id;");
        assert_eq!(sqlite3(&db, &sql), sqlite3(&reference, &sql), "{table}");
    }
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&reference, "PRAGMA integrity_check;").trim(), "ok");
    fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[test]
fn create_table_is_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("create");
    let _ = fs::remove_file(&db);
    // Create an empty database file with the reference implementation.
    sqlite3(&db, "PRAGMA user_version = 1;");

    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT, age INTEGER)",
    )
    .unwrap();
    executor::execute(
        &mut pager,
        "INSERT INTO people(name, age) VALUES ('Ada', 36), ('Grace', 45)",
    )
    .unwrap();
    assert!(executor::execute(&mut pager, "CREATE TABLE people(x)").is_err());
    drop(pager);

    assert_eq!(
        sqlite3(&db, "SELECT * FROM people ORDER BY id;").trim(),
        "1|Ada|36\n2|Grace|45"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert!(
        sqlite3(&db, "SELECT sql FROM sqlite_schema WHERE name = 'people';")
            .contains("CREATE TABLE people")
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn drop_table_frees_pages_and_is_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("drop");
    let _ = fs::remove_file(&db);
    let values: Vec<String> = (0..200).map(|i| format!("('row {i}')")).collect();
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE keep(a INTEGER);\
             INSERT INTO keep VALUES (1), (2);\
             CREATE TABLE gone(id INTEGER PRIMARY KEY, v TEXT);\
             CREATE INDEX gone_v ON gone(v);\
             INSERT INTO gone(v) VALUES {};",
            values.join(", ")
        ),
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DROP TABLE gone").unwrap();
        assert!(executor::execute(&mut pager, "DROP TABLE gone").is_err());
        executor::execute(&mut pager, "DROP TABLE IF EXISTS gone").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    let freelist_after_drop = sqlite3(&db, "PRAGMA freelist_count;")
        .trim()
        .parse::<u32>()
        .unwrap();
    assert!(freelist_after_drop > 0);
    let dropped = Command::new(SQLITE3)
        .arg(&db)
        .arg("SELECT count(*) FROM gone;")
        .output()
        .unwrap();
    assert!(!dropped.status.success(), "gone should be dropped");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        let rows: Vec<String> = (0..2000).map(|i| format!("({i})")).collect();
        executor::execute(
            &mut pager,
            &format!("INSERT INTO keep(a) VALUES {}", rows.join(", ")),
        )
        .unwrap();
    }

    assert_eq!(sqlite3(&db, "SELECT count(*) FROM keep;").trim(), "2002");
    let freelist_after_insert = sqlite3(&db, "PRAGMA freelist_count;")
        .trim()
        .parse::<u32>()
        .unwrap();
    assert!(
        freelist_after_insert < freelist_after_drop,
        "freelist should shrink: {freelist_after_drop} -> {freelist_after_insert}"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn update_and_delete_are_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("mutate");
    let _ = fs::remove_file(&db);
    let values: Vec<String> = (0..300).map(|i| format!("({i}, 'value {i}')")).collect();
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\
             INSERT INTO t(id, v) VALUES {};",
            values.join(", ")
        ),
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE id % 3 = 0").unwrap();
        executor::execute(
            &mut pager,
            "UPDATE t SET v = 'updated ' || id WHERE id < 10",
        )
        .unwrap();
        executor::execute(&mut pager, "UPDATE t SET id = 1000 WHERE id = 1").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");
    assert_eq!(
        sqlite3(&db, "SELECT v FROM t WHERE id = 1000;").trim(),
        "updated 1"
    );
    assert_eq!(
        sqlite3(&db, "SELECT v FROM t WHERE id = 2;").trim(),
        "updated 2"
    );
    assert_eq!(
        sqlite3(&db, "SELECT v FROM t WHERE id = 11;").trim(),
        "value 11"
    );
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE id % 3 = 0;").trim(),
        "0"
    );

    // Empty the table completely, then reuse the emptied root.
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DELETE FROM t").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1, 'fresh')").unwrap();
    }
    assert_eq!(sqlite3(&db, "SELECT * FROM t;").trim(), "1|fresh");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn deleting_from_an_indexed_table_keeps_the_index_intact() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_delete");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER);\
         CREATE INDEX i ON t(a);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 2000)\
         INSERT INTO t SELECT x FROM c;",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a <= 383").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "1617");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE a = 400;").trim(),
        "1"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn update_or_fail_keeps_the_index_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("update_or_fail");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(c0 TEXT PRIMARY KEY);\
         CREATE INDEX i ON t(c0);\
         INSERT INTO t VALUES ('25'), ('2xx');",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // The second row conflicts with the first after the update.
        assert!(executor::execute(&mut pager, "UPDATE OR FAIL t SET c0 = 25").is_err());
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    // The failed row must keep its index entry.
    assert_eq!(
        sqlite3(&db, "SELECT rowid FROM t WHERE c0 = '2xx';").trim(),
        "2"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn create_index_is_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("create_index");
    let _ = fs::remove_file(&db);
    let values: Vec<String> = (0..200).map(|i| format!("({i}, 'name {i}')")).collect();
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);\
             INSERT INTO t(id, name) VALUES {};",
            values.join(", ")
        ),
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "CREATE INDEX i_name ON t(name)").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT id FROM t WHERE name = 'name 42';").trim(),
        "42"
    );
    assert!(
        sqlite3(&db, "SELECT sql FROM sqlite_schema WHERE name = 'i_name';")
            .contains("CREATE INDEX")
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn index_maintenance_is_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_maintenance");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);\
         CREATE INDEX i_name ON t(name);\
         INSERT INTO t(name) VALUES ('a'), ('b'), ('c');",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "INSERT INTO t(name) VALUES ('d')").unwrap();
        executor::execute(&mut pager, "UPDATE t SET name = 'bb' WHERE id = 2").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE id = 3").unwrap();
        executor::execute(&mut pager, "UPDATE t SET id = 10 WHERE id = 1").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT * FROM t ORDER BY id;").trim(),
        "2|bb\n4|d\n10|a"
    );
    assert_eq!(
        sqlite3(&db, "SELECT id FROM t WHERE name = 'bb';").trim(),
        "2"
    );
    assert_eq!(
        sqlite3(&db, "SELECT id FROM t WHERE name = 'a';").trim(),
        "10"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn transactions_roll_back_and_commit() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("transaction");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "CREATE TABLE t(x INTEGER);");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (2)").unwrap();
        executor::execute(&mut pager, "ROLLBACK").unwrap();
        executor::execute(&mut pager, "BEGIN TRANSACTION").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (3)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (4)").unwrap();
        executor::execute(&mut pager, "COMMIT").unwrap();
    }

    assert_eq!(sqlite3(&db, "SELECT * FROM t ORDER BY x;").trim(), "3\n4");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn storage_is_not_larger_than_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = temp_db("space_reference");
    let _ = fs::remove_file(&reference);
    let ours = temp_db("space_ours");
    let _ = fs::remove_file(&ours);

    let values: Vec<String> = (0..20_000)
        .map(|i| (i * 7919) % 20_000)
        .map(|i| format!("({i}, 'name {i}', {i}.5)"))
        .collect();
    let rows = values.join(", ");

    sqlite3_stdin(
        &reference,
        &format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score REAL);\
             INSERT INTO t(id, name, score) VALUES {rows};"
        ),
    );

    sqlite3(&ours, "PRAGMA user_version = 1;");
    let mut pager = Pager::open_rw(&ours).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score REAL)",
    )
    .unwrap();
    executor::execute(
        &mut pager,
        &format!("INSERT INTO t(id, name, score) VALUES {rows};"),
    )
    .unwrap();
    drop(pager);

    let reference_pages: u64 = sqlite3(&reference, "PRAGMA page_count;")
        .trim()
        .parse()
        .unwrap();
    let our_pages: u64 = sqlite3(&ours, "PRAGMA page_count;").trim().parse().unwrap();
    eprintln!("page count: sqlite {reference_pages}, ours {our_pages}");

    assert_eq!(sqlite3(&ours, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&ours, "SELECT count(*) FROM t;").trim(), "20000");
    // Both engines are valid SQLite files; this guard catches space
    // regressions (e.g. a bad split strategy) without pretending we beat
    // SQLite's sibling rebalancing yet.
    assert!(
        our_pages <= reference_pages * 2,
        "ours {our_pages} pages vs sqlite {reference_pages} pages"
    );

    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours.parent().unwrap());
}

#[test]
fn insert_select_is_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("insert_select");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE source(x INTEGER, y TEXT);\
         INSERT INTO source VALUES (1, 'a'), (2, 'b');\
         CREATE TABLE target(id INTEGER PRIMARY KEY, label TEXT);",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO target(label) SELECT y FROM source ORDER BY x",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO target(id, label) SELECT x + 10, y FROM source",
        )
        .unwrap();
    }

    assert_eq!(
        sqlite3(&db, "SELECT * FROM target ORDER BY id;").trim(),
        "1|a\n2|b\n11|a\n12|b"
    );
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn constraints_and_defaults_are_enforced() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("constraints");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT NOT NULL, score INTEGER DEFAULT 7, CHECK (score >= 0))",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t(name) VALUES ('a')").unwrap();
        assert!(executor::execute(&mut pager, "INSERT INTO t(name) VALUES (NULL)").is_err());
        assert!(
            executor::execute(&mut pager, "INSERT INTO t(name, score) VALUES ('b', -1)").is_err()
        );
        assert!(executor::execute(&mut pager, "UPDATE t SET score = -5").is_err());
        executor::execute(&mut pager, "CREATE TABLE IF NOT EXISTS t(x)").unwrap();
    }

    assert_eq!(sqlite3(&db, "SELECT * FROM t;").trim(), "1|a|7");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn a_failed_statement_leaves_no_changes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("statement_rollback");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "CREATE TABLE t(x INTEGER PRIMARY KEY);");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // The second row violates the primary key, so the whole statement
        // must be rolled back.
        assert!(executor::execute(&mut pager, "INSERT INTO t VALUES (1), (1)").is_err());
        executor::execute(&mut pager, "INSERT INTO t VALUES (2)").unwrap();
    }

    assert_eq!(sqlite3(&db, "SELECT * FROM t;").trim(), "2");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn views_are_created_and_dropped_by_our_engine() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("views");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(a, b)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1, 'x'), (2, 'y')").unwrap();
        executor::execute(
            &mut pager,
            "CREATE VIEW v AS SELECT a, b FROM t WHERE a > 1",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE VIEW IF NOT EXISTS v AS SELECT 1").unwrap();
        assert!(executor::execute(&mut pager, "INSERT INTO v VALUES (3, 'z')").is_err());
    }

    assert_eq!(sqlite3(&db, "SELECT * FROM v;").trim(), "2|y");
    assert_eq!(
        sqlite3(
            &db,
            "SELECT type, name, rootpage FROM sqlite_schema WHERE name = 'v';"
        )
        .trim(),
        "view|v|0"
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DROP VIEW v").unwrap();
        assert!(executor::execute(&mut pager, "DROP VIEW v").is_err());
        executor::execute(&mut pager, "DROP VIEW IF EXISTS v").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM sqlite_schema WHERE name = 'v';").trim(),
        "0"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn circular_view_through_subquery_is_rejected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("circular_view");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    let mut pager = Pager::open_rw(&db).unwrap();
    executor::execute(&mut pager, "CREATE TABLE t(a)").unwrap();
    executor::execute(
        &mut pager,
        "CREATE VIEW v AS SELECT * FROM (SELECT * FROM v)",
    )
    .unwrap();
    assert!(
        executor::execute(&mut pager, "SELECT * FROM v").is_err(),
        "a view that reaches itself through a subquery must not recurse forever"
    );
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn drop_index_is_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("drop_index");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(x); CREATE INDEX ix ON t(x); INSERT INTO t VALUES (1);",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DROP INDEX ix").unwrap();
        assert!(executor::execute(&mut pager, "DROP INDEX ix").is_err());
        executor::execute(&mut pager, "DROP INDEX IF EXISTS ix").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM sqlite_schema WHERE name = 'ix';").trim(),
        "0"
    );
    assert_eq!(sqlite3(&db, "SELECT * FROM t;").trim(), "1");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn savepoints_roll_back_partially() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("savepoint");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "CREATE TABLE t(x INTEGER);");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
        executor::execute(&mut pager, "SAVEPOINT s1").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (2)").unwrap();
        executor::execute(&mut pager, "ROLLBACK TO s1").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (3)").unwrap();
        executor::execute(&mut pager, "RELEASE s1").unwrap();
        executor::execute(&mut pager, "COMMIT").unwrap();
    }

    assert_eq!(sqlite3(&db, "SELECT * FROM t ORDER BY x;").trim(), "1\n3");
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");

    // A savepoint outside an explicit transaction commits on release.
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "SAVEPOINT s2").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (4)").unwrap();
        executor::execute(&mut pager, "RELEASE s2").unwrap();
    }
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "3");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn uncommitted_changes_are_discarded() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("rollback");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(id INTEGER, v TEXT); INSERT INTO t VALUES (1, 'a');",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        let entries = schema::load(&mut pager).unwrap();
        let root = entries
            .iter()
            .find(|entry| entry.name == "t")
            .unwrap()
            .root_page;
        let mut writer = BtreeWriter::table(&mut pager, root);
        let payload = record::encode(&[Value::Integer(2), Value::Text("b".into())]);
        writer.insert_row(2, &payload).unwrap();
        // Dropped without commit.
    }

    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "1");
    assert!(!journal_path(&db).exists(), "journal should be deleted");

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn autoindexes_are_created_and_maintained() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("autoindex");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT UNIQUE, b INTEGER, c TEXT, UNIQUE(b, c))",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t(id, a, b, c) VALUES (1, 'x', 1, 'p'), (2, 'y', 2, 'q')",
        )
        .unwrap();
        // Duplicate UNIQUE key.
        assert!(executor::execute(&mut pager, "INSERT INTO t(a) VALUES ('x')").is_err());
        // Duplicate multi-column UNIQUE key.
        assert!(executor::execute(&mut pager, "INSERT INTO t(b, c) VALUES (1, 'p')").is_err());
        // Duplicate rowid alias.
        assert!(executor::execute(&mut pager, "INSERT INTO t(id) VALUES (1)").is_err());
        // NULLs never conflict.
        executor::execute(
            &mut pager,
            "INSERT INTO t(a, b, c) VALUES (NULL, 3, 'r'), (NULL, 3, 's')",
        )
        .unwrap();
        executor::execute(&mut pager, "UPDATE t SET a = 'z' WHERE id = 2").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE id = 1").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT id, a, b, c FROM t ORDER BY id;").trim(),
        "2|z|2|q\n3||3|r\n4||3|s"
    );
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE type = 'index' AND name LIKE 'sqlite_autoindex%';"
        )
        .trim(),
        "2"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn autoindexes_from_reference_schema_are_maintained() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("autoindex_reference");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a TEXT PRIMARY KEY, b INTEGER UNIQUE, c TEXT);\
         CREATE INDEX t_c ON t(c);\
         INSERT INTO t VALUES ('x', 1, 'p'), ('y', 2, 'q');",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        assert!(executor::execute(&mut pager, "INSERT INTO t(a) VALUES ('x')").is_err());
        assert!(executor::execute(&mut pager, "INSERT INTO t(b) VALUES (1)").is_err());
        executor::execute(&mut pager, "INSERT INTO t(a, b, c) VALUES ('z', 3, 'r')").unwrap();
        executor::execute(&mut pager, "UPDATE t SET b = 4 WHERE a = 'y'").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 'x'").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT a, b, c FROM t ORDER BY a;").trim(),
        "y|4|q\nz|3|r"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn update_applies_rows_in_rowid_order_for_unique_keys() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("unique_update_order");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER UNIQUE, p INTEGER PRIMARY KEY);\
         INSERT INTO t VALUES (10, 1), (20, 2), (30, 3);",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // Row by row, oldest entry deleted first: every key moves down safely.
        executor::execute(&mut pager, "UPDATE t SET a = a - 10").unwrap();
        // Moving up collides with the next row's old key.
        assert!(executor::execute(&mut pager, "UPDATE t SET a = a + 10").is_err());
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT a FROM t ORDER BY p;").trim(),
        "0\n10\n20"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn descending_and_nocase_autoindexes_accept_writes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("autoindex_unsupported");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE d(a INTEGER PRIMARY KEY DESC, b TEXT)",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE TABLE n(a TEXT COLLATE NOCASE UNIQUE)").unwrap();
        executor::execute(&mut pager, "INSERT INTO d VALUES (1, 'x')").unwrap();
        executor::execute(&mut pager, "INSERT INTO n VALUES ('x')").unwrap();
        // Uniqueness is enforced through the DESC and NOCASE autoindexes.
        assert!(executor::execute(&mut pager, "INSERT INTO d VALUES (1, 'y')").is_err());
        assert!(executor::execute(&mut pager, "INSERT INTO n VALUES ('X')").is_err());
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE type = 'index' AND sql IS NULL;"
        )
        .trim(),
        "2"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn autoindex_schema_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let definitions = [
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE, c TEXT UNIQUE)",
        "CREATE TABLE t(a INTEGER PRIMARY KEY DESC, b UNIQUE)",
        "CREATE TABLE t(a INTEGER PRIMARY KEY ASC, b)",
        "CREATE TABLE t(a TEXT UNIQUE, b TEXT PRIMARY KEY)",
        "CREATE TABLE t(a TEXT, b TEXT, UNIQUE(a), UNIQUE(a))",
        "CREATE TABLE t(a TEXT, b TEXT, UNIQUE(a), PRIMARY KEY(a))",
        "CREATE TABLE t(a TEXT, b TEXT, PRIMARY KEY(b), UNIQUE(a))",
        "CREATE TABLE t(a TEXT COLLATE NOCASE, b TEXT, UNIQUE(a, b), UNIQUE(b, a))",
        "CREATE TABLE t(a TEXT, b TEXT, UNIQUE(a), UNIQUE(a COLLATE NOCASE))",
        "CREATE TABLE t(a TEXT COLLATE NOCASE UNIQUE, UNIQUE(a))",
        "CREATE TABLE t(a TEXT UNIQUE, b TEXT UNIQUE, PRIMARY KEY(b, a))",
        "CREATE TABLE t(a INTEGER, b TEXT, PRIMARY KEY(a DESC, b))",
        "CREATE TABLE t(a TEXT, b TEXT, UNIQUE(a DESC), PRIMARY KEY(a))",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, UNIQUE(a))",
        "CREATE TABLE t(a INTEGER, UNIQUE(a), PRIMARY KEY(a))",
        "CREATE TABLE t(a INTEGER, UNIQUE(a), PRIMARY KEY(a DESC))",
        "CREATE TABLE t(a INTEGER, b TEXT, PRIMARY KEY(b), UNIQUE(a, b))",
        "CREATE TABLE t(a TEXT, b TEXT, CONSTRAINT u UNIQUE(a, b), CONSTRAINT p PRIMARY KEY(b))",
        "CREATE TABLE t(a INTEGER COLLATE NOCASE, PRIMARY KEY(a))",
        "CREATE TABLE t(a INTEGER COLLATE NOCASE PRIMARY KEY)",
        "CREATE TABLE t(a INTEGER COLLATE RTRIM PRIMARY KEY DESC)",
    ];

    for (number, definition) in definitions.iter().enumerate() {
        let ours = temp_db(&format!("autoindex_schema_ours_{number}"));
        let reference = temp_db(&format!("autoindex_schema_reference_{number}"));
        let _ = fs::remove_file(&ours);
        let _ = fs::remove_file(&reference);
        sqlite3(&ours, "PRAGMA user_version = 1;");
        sqlite3(&reference, &format!("{definition};"));

        {
            let mut pager = Pager::open_rw(&ours).unwrap();
            executor::execute(&mut pager, definition).unwrap();
        }

        let schema_sql =
            "SELECT type, name, tbl_name, ifnull(sql, '') FROM sqlite_schema ORDER BY rowid;";
        assert_eq!(
            sqlite3(&ours, schema_sql),
            sqlite3(&reference, schema_sql),
            "schema mismatch for {definition}"
        );
        assert_eq!(
            sqlite3(&ours, "PRAGMA index_list(t);"),
            sqlite3(&reference, "PRAGMA index_list(t);"),
            "index list mismatch for {definition}"
        );
        for index in sqlite3(
            &reference,
            "SELECT name FROM sqlite_schema WHERE type = 'index';",
        )
        .lines()
        {
            let details = format!("PRAGMA index_xinfo({index});");
            assert_eq!(
                sqlite3(&ours, &details),
                sqlite3(&reference, &details),
                "index details mismatch for {definition} ({index})"
            );
        }
        assert_eq!(sqlite3(&ours, "PRAGMA integrity_check;").trim(), "ok");

        let _ = fs::remove_dir_all(ours.parent().unwrap());
        let _ = fs::remove_dir_all(reference.parent().unwrap());
    }
}

#[test]
fn primary_key_indexes_allow_nulls_and_enforce_composite_keys() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("pk_semantics");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version = 1;");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(a TEXT PRIMARY KEY, b TEXT UNIQUE)",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (NULL, 'x'), (NULL, 'y')").unwrap();
        assert!(executor::execute(&mut pager, "INSERT INTO t VALUES ('z', 'x')").is_err());

        executor::execute(
            &mut pager,
            "CREATE TABLE m(a TEXT, b TEXT, PRIMARY KEY(a, b))",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO m VALUES (NULL, 'x'), (NULL, 'x'), ('a', NULL), ('a', NULL), ('a', 'b')",
        )
        .unwrap();
        assert!(executor::execute(&mut pager, "INSERT INTO m VALUES ('a', 'b')").is_err());
        assert!(executor::execute(&mut pager, "UPDATE m SET b = 'b' WHERE a = 'a'").is_err());
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "2");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM m;").trim(), "5");
    assert_eq!(
        sqlite3(&db, "SELECT a, b FROM m ORDER BY a, b;").trim(),
        "|x\n|x\na|\na|\na|b"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn dropping_an_autoindex_is_rejected() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("drop_autoindex");
    let _ = fs::remove_file(&db);
    sqlite3(&db, "CREATE TABLE t(a TEXT UNIQUE);");

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        let error = executor::execute(&mut pager, "DROP INDEX sqlite_autoindex_t_1").unwrap_err();
        assert!(matches!(
            error,
            Error::Constraint(message)
                if message == "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped"
        ));
        assert!(
            executor::execute(&mut pager, "DROP INDEX IF EXISTS sqlite_autoindex_t_1").is_err()
        );
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE name = 'sqlite_autoindex_t_1';"
        )
        .trim(),
        "1"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn updating_the_rowid_alias_requires_an_integer() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("alias_update");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT); INSERT INTO t VALUES (1, 'x');",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        assert!(executor::execute(&mut pager, "UPDATE t SET a = NULL").is_err());
        assert!(executor::execute(&mut pager, "UPDATE t SET a = 2.5").is_err());
        assert!(executor::execute(&mut pager, "UPDATE t SET a = 'nope'").is_err());
        // Numeric text and integral reals are accepted, as in SQLite.
        executor::execute(&mut pager, "UPDATE t SET a = '5'").unwrap();
        executor::execute(&mut pager, "UPDATE t SET a = 6.0").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT a, typeof(a), b FROM t;").trim(),
        "6|integer|x"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// Builds an indexed table of `rows` rows with the reference engine.
fn indexed_table(db: &Path, definition: &str, index: &str, rows: u32) {
    sqlite3(
        db,
        &format!(
            "{definition};\
             {index};\
             WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < {rows})\
             INSERT INTO t SELECT x, 'value ' || x FROM c;"
        ),
    );
}

#[test]
fn deleting_many_indexed_rows_keeps_the_index_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_bulk_delete");
    let _ = fs::remove_file(&db);
    indexed_table(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT)",
        "CREATE INDEX i_a ON t(a)",
        2000,
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // Deleting every other row churns interior index cells as leaves
        // empty and unlink.
        executor::execute(&mut pager, "DELETE FROM t WHERE a % 2 = 0").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "1000");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE a % 2 = 0;").trim(),
        "0"
    );
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE a = 999;").trim(),
        "1"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn deleting_every_indexed_row_empties_the_index() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_delete_all");
    let _ = fs::remove_file(&db);
    indexed_table(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT)",
        "CREATE INDEX i_a ON t(a)",
        2000,
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // Interleaved deletes churn interior cells before the final sweep.
        executor::execute(&mut pager, "DELETE FROM t WHERE a % 2 = 0").unwrap();
        executor::execute(&mut pager, "DELETE FROM t").unwrap();
        // The emptied trees must be reusable.
        executor::execute(&mut pager, "INSERT INTO t VALUES (1, 'fresh')").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT a, b FROM t;").trim(), "1|fresh");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE a = 1;").trim(),
        "1"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn updating_indexed_rows_moves_index_entries() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_update");
    let _ = fs::remove_file(&db);
    indexed_table(
        &db,
        "CREATE TABLE t(a INTEGER, b TEXT)",
        "CREATE INDEX i_a ON t(a)",
        2000,
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // Move every key far to the right, then back into the middle.
        executor::execute(&mut pager, "UPDATE t SET a = a + 100000").unwrap();
        executor::execute(&mut pager, "UPDATE t SET a = a - 50000 WHERE a % 3 = 0").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "2000");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE a >= 100001;").trim(),
        "1333"
    );
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM t WHERE a BETWEEN 50001 AND 51500;"
        )
        .trim(),
        "500"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn deleting_from_a_unique_index_keeps_entries_exact() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("unique_index_delete");
    let _ = fs::remove_file(&db);
    // A UNIQUE column uses an automatic index, which the executor supports
    // for writes (an explicit CREATE UNIQUE INDEX is not yet supported).
    sqlite3(
        &db,
        "CREATE TABLE t(a INTEGER UNIQUE, b TEXT);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 2000)\
         INSERT INTO t SELECT x, 'value ' || x FROM c;",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a BETWEEN 500 AND 1499").unwrap();
        executor::execute(&mut pager, "UPDATE t SET a = a + 10000 WHERE a < 500").unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "1000");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE a BETWEEN 500 AND 1499;").trim(),
        "0"
    );
    assert_eq!(
        sqlite3(
            &db,
            "SELECT count(*) FROM t WHERE a BETWEEN 10001 AND 10499;"
        )
        .trim(),
        "499"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn long_index_keys_with_a_shared_prefix_keep_the_index_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_long_prefix");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size = 4096;\
         CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
         CREATE INDEX i_b ON t(b);",
    );

    // Every key shares a prefix longer than the local payload, so the
    // distinguishing bytes only exist on overflow pages.
    let prefix = "p".repeat(1500);
    let values: Vec<String> = (0..200).map(|i| format!("{prefix}{i:04}")).collect();

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // Shuffle: inserting in ascending order makes the old byte-order
        // fallback accidentally agree with value order.
        for &index in &shuffled(values.len(), 0x5eed) {
            executor::execute(
                &mut pager,
                &format!("INSERT INTO t(b) VALUES ('{}')", values[index]),
            )
            .unwrap();
        }
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");
    for index in [0usize, 42, 100, 199] {
        assert_eq!(
            sqlite3(
                &db,
                &format!("SELECT count(*) FROM t WHERE b = '{}';", values[index])
            )
            .trim(),
            "1",
            "index lookup for key {index}"
        );
    }

    let mut pager = Pager::open_rw(&db).unwrap();
    let root = index_root(&mut pager, "i_b");
    let entries = index_entries(&mut pager, root);
    assert_eq!(entries.len(), values.len());
    // The engine's own in-order traversal must already be sorted.
    assert_entries_sorted(&entries);
    // Every entry can be found and removed, leaving the index empty.
    delete_all_entries(&mut pager, root, &entries);
    assert_index_empty(&mut pager, root);
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn identical_long_indexed_values_are_ordered_by_rowid() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_long_identical");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size = 4096;\
         CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
         CREATE INDEX i_b ON t(b);",
    );

    // The text is identical for every row; only the trailing rowid differs,
    // and it lies past the local payload prefix.
    let value = "q".repeat(1500);
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        // The insertion order varies (the keys only differ by their rowid).
        for _ in shuffled(200, 0x1d) {
            executor::execute(&mut pager, &format!("INSERT INTO t(b) VALUES ('{value}')")).unwrap();
        }
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");
    assert_eq!(
        sqlite3(&db, &format!("SELECT count(*) FROM t WHERE b = '{value}';")).trim(),
        "200"
    );

    let mut pager = Pager::open_rw(&db).unwrap();
    let root = index_root(&mut pager, "i_b");
    let entries = index_entries(&mut pager, root);
    assert_eq!(entries.len(), 200);
    assert_entries_sorted(&entries);
    // Identical text is ordered by the rowid suffix, so the rowids must be
    // exactly 1..=200 in traversal order.
    let rowids: Vec<i64> = entries
        .iter()
        .map(|entry| match record::parse(entry).unwrap().last() {
            Some(Value::Integer(rowid)) => *rowid,
            other => panic!("unexpected index payload tail: {other:?}"),
        })
        .collect();
    assert_eq!(rowids, (1..=200).collect::<Vec<i64>>());
    delete_all_entries(&mut pager, root, &entries);
    assert_index_empty(&mut pager, root);
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn unique_index_on_long_values_rejects_a_duplicate() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("unique_long_index");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size = 4096;\
         CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT UNIQUE);",
    );

    let value = "u".repeat(1500);
    let values: Vec<String> = (0..200).map(|i| format!("{value}{i:04}")).collect();
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        for &index in &shuffled(values.len(), 0xdead) {
            executor::execute(
                &mut pager,
                &format!("INSERT INTO t(b) VALUES ('{}')", values[index]),
            )
            .unwrap();
        }
        let err = executor::execute(
            &mut pager,
            &format!("INSERT INTO t(b) VALUES ('{value}0000')"),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Constraint(_) | Error::Conflict { .. }),
            "expected a UNIQUE constraint error, got {err:?}"
        );
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");

    let mut pager = Pager::open_rw(&db).unwrap();
    let root = index_root(&mut pager, "sqlite_autoindex_t_1");
    let entries = index_entries(&mut pager, root);
    assert_eq!(entries.len(), values.len());
    assert_entries_sorted(&entries);
    delete_all_entries(&mut pager, root, &entries);
    assert_index_empty(&mut pager, root);
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// Deterministic pseudo-random permutation of `0..n`.
fn shuffled(n: usize, seed: u64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&index| {
        let mixed =
            (u64::try_from(index).unwrap().wrapping_add(seed)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed.rotate_left(31), index)
    });
    order
}

/// Root page of the schema entry named `name`.
fn index_root(pager: &mut Pager, name: &str) -> u32 {
    schema::load(pager)
        .unwrap()
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("index {name} not found"))
        .root_page
}

/// Every entry of the index at `root`, in the engine's own cursor order.
fn index_entries(pager: &mut Pager, root: u32) -> Vec<Vec<u8>> {
    let mut entries = Vec::new();
    let mut cursor = IndexCursor::seek(pager, root, &[]).unwrap();
    while let Some(row) = cursor.next_row() {
        entries.push(row.unwrap());
    }
    entries
}

/// Asserts that consecutive entries are in non-decreasing plain BINARY order.
fn assert_entries_sorted(entries: &[Vec<u8>]) {
    for pair in entries.windows(2) {
        let left = record::parse(&pair[0]).unwrap();
        let right = record::parse(&pair[1]).unwrap();
        let mut ordering = Ordering::Equal;
        for (a, b) in left.iter().zip(&right) {
            ordering = a.sort_cmp(b);
            if ordering != Ordering::Equal {
                break;
            }
        }
        if ordering == Ordering::Equal {
            ordering = left.len().cmp(&right.len());
        }
        assert_ne!(
            ordering,
            Ordering::Greater,
            "index entries out of order: {left:?} then {right:?}"
        );
    }
}

/// Deletes every entry through the writer, asserting each was found.
fn delete_all_entries(pager: &mut Pager, root: u32, entries: &[Vec<u8>]) {
    let mut writer = BtreeWriter::index(pager, root);
    for entry in entries {
        assert!(
            writer.delete_entry(entry).unwrap(),
            "entry should exist: {:?}",
            record::parse(entry).unwrap()
        );
    }
}

/// Asserts that the index at `root` yields no entry.
fn assert_index_empty(pager: &mut Pager, root: u32) {
    let mut cursor = IndexCursor::seek(pager, root, &[]).unwrap();
    assert!(cursor.next_row().is_none(), "index should be empty");
}

/// Reads a full record payload from the first cell of an interior index page
/// at `root`, when that payload is entirely local.
fn first_interior_index_payload(pager: &mut Pager, root: u32) -> Option<Vec<u8>> {
    let page = pager.read_page(root).unwrap();
    let header = if root == 1 { 100 } else { 0 };
    if page[header] != 0x02 {
        return None;
    }
    let n_cells = usize::from(u16::from_be_bytes([page[header + 3], page[header + 4]]));
    for index in 0..n_cells {
        let pointer_offset = header + 12 + index * 2;
        let pointer = usize::from(u16::from_be_bytes([
            page[pointer_offset],
            page[pointer_offset + 1],
        ]));
        // Interior index cells start with a 4-byte child pointer.
        let rest = &page[pointer + 4..];
        let (payload_len, len_len) = varint::read(rest).unwrap();
        let payload_len = usize::try_from(payload_len).unwrap();
        let data = &rest[len_len..];
        // Short payloads are always fully local, so no overflow assembly
        // is needed here.
        if payload_len < 100 && data.len() >= payload_len {
            return Some(data[..payload_len].to_vec());
        }
    }
    None
}

#[test]
fn small_pages_with_multi_page_overflow_keep_the_index_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_small_overflow");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size = 512;\
         CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
         CREATE INDEX i_b ON t(b);",
    );

    // Each key spans several overflow pages, and 512-byte pages also force
    // index interior cells to overflow.
    let prefix = "s".repeat(2500);
    let values: Vec<String> = (0..200).map(|i| format!("{prefix}{i:04}")).collect();
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        for &index in &shuffled(values.len(), 0x00c0_ffee) {
            executor::execute(
                &mut pager,
                &format!("INSERT INTO t(b) VALUES ('{}')", values[index]),
            )
            .unwrap();
        }
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");
    for index in [0usize, 42, 100, 199] {
        assert_eq!(
            sqlite3(
                &db,
                &format!("SELECT count(*) FROM t WHERE b = '{}';", values[index])
            )
            .trim(),
            "1",
            "index lookup for key {index}"
        );
    }

    let mut pager = Pager::open_rw(&db).unwrap();
    let root = index_root(&mut pager, "i_b");
    let entries = index_entries(&mut pager, root);
    assert_eq!(entries.len(), values.len());
    assert_entries_sorted(&entries);
    delete_all_entries(&mut pager, root, &entries);
    assert_index_empty(&mut pager, root);
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn deleting_an_interior_index_separator_keeps_the_index_valid() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("index_interior_delete");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size = 512;\
         CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
         CREATE INDEX i_b ON t(b);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 400)\
         INSERT INTO t SELECT x, printf('v%04d', x) FROM c;",
    );

    // Find a key that actually lives in an interior index page, then delete
    // its row: the writer must remove that separator and relink the leaves.
    let (payload, rowid) = {
        let mut pager = Pager::open_rw(&db).unwrap();
        let root = index_root(&mut pager, "i_b");
        let payload = first_interior_index_payload(&mut pager, root)
            .expect("the index should have an interior page with a local cell");
        let rowid = match record::parse(&payload).unwrap().last() {
            Some(Value::Integer(rowid)) => *rowid,
            other => panic!("unexpected index payload tail: {other:?}"),
        };
        (payload, rowid)
    };

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, &format!("DELETE FROM t WHERE a = {rowid}")).unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "399");
    let mut pager = Pager::open_rw(&db).unwrap();
    let root = index_root(&mut pager, "i_b");
    let entries = index_entries(&mut pager, root);
    assert_eq!(entries.len(), 399);
    assert!(!entries.contains(&payload));
    assert_entries_sorted(&entries);
    drop(pager);

    let _ = fs::remove_dir_all(db.parent().unwrap());
}
