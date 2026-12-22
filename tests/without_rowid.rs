//! WITHOUT ROWID tables and the index b-tree support they need.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        btree::IndexCursor,
        btree_write::{self, BtreeWriter, TreeKind},
        pager::Pager,
        record::{self, Value},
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
        "rusty-sqlite-without-rowid-{}-{name}",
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

fn select(pager: &mut Pager, sql: &str) -> String {
    render(&executor::execute(pager, sql).unwrap().rows)
}

#[test]
fn index_cursor_yields_every_entry() {
    let db = temp_db("index-cursor");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        let root = btree_write::create_empty_tree(&mut pager, TreeKind::Index).unwrap();
        for i in 0..2000 {
            let payload = record::encode(&[Value::Integer(i), Value::Text(format!("value {i}"))]);
            BtreeWriter::index(&mut pager, root)
                .insert_entry(&payload)
                .unwrap();
        }

        let mut count = 0;
        let mut cursor = IndexCursor::seek(&mut pager, root, &[]).unwrap();
        while let Some(entry) = cursor.next_row() {
            entry.unwrap();
            count += 1;
        }
        assert_eq!(count, 2000);
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn create_insert_and_select_round_trip() {
    let db = temp_db("round-trip");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(a INT, b TEXT, c INT, PRIMARY KEY(b, a)) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t VALUES (2, 'b', 20), (1, 'a', 10), (1, 'b', 11)",
        )
        .unwrap();

        assert_eq!(
            select(&mut pager, "SELECT * FROM t"),
            "1|a|10\n1|b|11\n2|b|20"
        );
        assert_eq!(
            select(&mut pager, "SELECT c FROM t WHERE b = 'b'"),
            "11\n20"
        );

        let err = executor::execute(&mut pager, "SELECT rowid FROM t").unwrap_err();
        assert!(matches!(err, Error::NoSuchColumn(_)), "{err:?}");
        let err = executor::execute(&mut pager, "SELECT _rowid_ FROM t").unwrap_err();
        assert!(matches!(err, Error::NoSuchColumn(_)), "{err:?}");

        let err = executor::execute(&mut pager, "INSERT INTO t VALUES (1, 'a', 0)").unwrap_err();
        assert_eq!(
            err.to_string(),
            "constraint failed: UNIQUE constraint failed: t.b, t.a"
        );

        let err = executor::execute(&mut pager, "INSERT INTO t VALUES (0, NULL, 0)").unwrap_err();
        assert_eq!(
            err.to_string(),
            "constraint failed: NOT NULL constraint failed: t.b"
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn unique_constraint_on_without_rowid() {
    let db = temp_db("unique");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE u(a INT PRIMARY KEY, b INT UNIQUE) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO u VALUES (1, 10), (2, 20)").unwrap();
        let err = executor::execute(&mut pager, "INSERT INTO u VALUES (3, 10)").unwrap_err();
        assert_eq!(
            err.to_string(),
            "constraint failed: UNIQUE constraint failed: u.b"
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn update_and_delete_without_rowid() {
    let db = temp_db("update-delete");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(a INT PRIMARY KEY, b TEXT UNIQUE) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z')",
        )
        .unwrap();
        executor::execute(&mut pager, "UPDATE t SET b = 'w' WHERE a = 2").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a = 1").unwrap();
        assert_eq!(select(&mut pager, "SELECT * FROM t"), "2|w\n3|z");
        let err = executor::execute(&mut pager, "UPDATE t SET b = 'z' WHERE a = 2").unwrap_err();
        assert_eq!(
            err.to_string(),
            "constraint failed: UNIQUE constraint failed: t.b"
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn bulk_update_and_delete_rebuilds_index_trees() {
    let db = temp_db("bulk");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE big(a INT PRIMARY KEY, b TEXT UNIQUE) WITHOUT ROWID",
        )
        .unwrap();
        let values: Vec<String> = (0..2000).map(|i| format!("({i}, 'value {i}')")).collect();
        executor::execute(
            &mut pager,
            &format!("INSERT INTO big VALUES {}", values.join(", ")),
        )
        .unwrap();

        executor::execute(&mut pager, "DELETE FROM big WHERE a >= 1000").unwrap();
        executor::execute(&mut pager, "UPDATE big SET b = 'changed' WHERE a = 10").unwrap();
        let rows = executor::execute(&mut pager, "SELECT * FROM big")
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 1000);
        assert!(
            rows.iter()
                .any(|row| row[0] == Value::Integer(10) && row[1] == Value::Text("changed".into()))
        );

        let err = executor::execute(&mut pager, "UPDATE big SET b = 'value 11' WHERE a = 10")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "constraint failed: UNIQUE constraint failed: big.b"
        );
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn integer_primary_key_without_rowid_is_not_autofilled() {
    let db = temp_db("integer-pk");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE s(id INTEGER PRIMARY KEY, v TEXT) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(&mut pager, "INSERT INTO s VALUES (1, 'a')").unwrap();
        let err = executor::execute(&mut pager, "INSERT INTO s(v) VALUES ('b')").unwrap_err();
        assert_eq!(
            err.to_string(),
            "constraint failed: NOT NULL constraint failed: s.id"
        );
        assert_eq!(select(&mut pager, "SELECT * FROM s"), "1|a");
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn reads_without_rowid_tables_written_by_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("oracle-read");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE single(id INTEGER PRIMARY KEY, v TEXT) WITHOUT ROWID;\
         INSERT INTO single VALUES (3, 'c'), (1, 'a'), (2, 'b');\
         CREATE TABLE composite(a INT, b TEXT, c INT, PRIMARY KEY(b, a)) WITHOUT ROWID;\
         INSERT INTO composite VALUES (1, 'a', 10), (2, 'b', 20), (1, 'b', 21);\
         CREATE TABLE descending(a INT, b TEXT, PRIMARY KEY(a DESC)) WITHOUT ROWID;\
         INSERT INTO descending VALUES (1, 'x'), (3, 'z'), (2, 'y');",
    );

    let mut pager = Pager::open(&db).unwrap();
    for table in ["single", "composite", "descending"] {
        let ours = select(&mut pager, &format!("SELECT * FROM {table}"));
        let expected = sqlite3(&db, &format!("SELECT * FROM {table}"));
        assert_eq!(ours.trim_end(), expected.trim_end(), "{table}");
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn rebuilt_without_rowid_is_valid_for_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("oracle-rebuild");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE r(a INT PRIMARY KEY, b TEXT UNIQUE) WITHOUT ROWID",
        )
        .unwrap();
        let values: Vec<String> = (0..500).map(|i| format!("({i}, 'v {i}')")).collect();
        executor::execute(
            &mut pager,
            &format!("INSERT INTO r VALUES {}", values.join(", ")),
        )
        .unwrap();
        executor::execute(&mut pager, "UPDATE r SET b = 'changed' || a WHERE a < 10").unwrap();
        executor::execute(&mut pager, "DELETE FROM r WHERE a >= 250").unwrap();
    }
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM r;").trim(), "250");
    assert_eq!(
        sqlite3(&db, "SELECT b FROM r WHERE a = 3;").trim(),
        "changed3"
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn writes_are_visible_to_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("oracle-write");
    let _ = fs::remove_file(&db);
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(a INT, b TEXT, c INT, PRIMARY KEY(b, a)) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(
            &mut pager,
            "INSERT INTO t VALUES (2, 'b', 20), (1, 'a', 10), (1, 'b', 11)",
        )
        .unwrap();
    }
    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3(&db, "SELECT * FROM t;").trim(),
        "1|a|10\n1|b|11\n2|b|20"
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
