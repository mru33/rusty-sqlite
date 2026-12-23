//! Page-cache correctness through the public pager API: scans and point
//! lookups, repeated rewrites, savepoint rollback, page-size changes and the
//! `PRAGMA cache_size` value ranges.

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

struct TempDb {
    pager: Option<Pager>,
    path: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusty-sqlite-cache-{tag}-{}-{nanos}.db",
            std::process::id()
        ));
        let pager = Pager::open_or_create(&path).unwrap();
        Self {
            pager: Some(pager),
            path,
        }
    }

    fn pager(&mut self) -> &mut Pager {
        self.pager.as_mut().unwrap()
    }

    /// Runs one statement and returns its rows.
    fn exec(&mut self, sql: &str) -> Vec<Vec<Value>> {
        executor::execute(self.pager(), sql).unwrap().rows
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        // Close the file handle before unlinking so this also works on
        // platforms that refuse to delete open files.
        self.pager.take();
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("db-journal"));
    }
}

#[test]
fn a_tiny_cache_keeps_scans_and_lookups_correct() {
    let mut db = TempDb::new("scan");
    db.exec("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)");
    let payload = "x".repeat(180);
    for i in 0..300 {
        db.exec(&format!("INSERT INTO t VALUES ({i}, '{payload}')"));
    }

    db.pager().set_cache_size(2);
    assert_eq!(
        db.exec("SELECT count(*), sum(a) FROM t"),
        vec![vec![Value::Integer(300), Value::Integer(44850)]]
    );
    // Out-of-order point lookups force constant eviction and refill.
    for i in (0..300).rev().step_by(7) {
        assert_eq!(
            db.exec(&format!("SELECT b FROM t WHERE a = {i}")),
            vec![vec![Value::Text(payload.clone())]]
        );
    }

    // A negative (KiB) size is bounded too, and still correct.
    db.pager().set_cache_size(-1);
    assert_eq!(
        db.exec("SELECT count(*) FROM t"),
        vec![vec![Value::Integer(300)]]
    );
}

#[test]
fn repeated_writes_of_one_page_stay_correct_in_a_tiny_cache() {
    let mut db = TempDb::new("rewrite");
    db.exec("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)");
    db.exec("INSERT INTO t VALUES (1, 'start')");
    db.pager().set_cache_size(1);

    for i in 0..200 {
        db.exec(&format!("UPDATE t SET b = 'value-{i}' WHERE a = 1"));
        assert_eq!(
            db.exec("SELECT b FROM t WHERE a = 1"),
            vec![vec![Value::Text(format!("value-{i}"))]]
        );
    }
}

#[test]
fn savepoint_rollback_restores_pages_under_cache_pressure() {
    let mut db = TempDb::new("savepoint");
    db.exec("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)");
    for i in 0..120 {
        db.exec(&format!("INSERT INTO t VALUES ({i}, 'old-{i}')"));
    }

    db.pager().set_cache_size(1);
    db.exec("SAVEPOINT s");
    db.exec("UPDATE t SET b = 'new' WHERE a >= 40");
    db.exec("DELETE FROM t WHERE a < 10");
    assert_eq!(
        db.exec("SELECT count(*) FROM t"),
        vec![vec![Value::Integer(110)]]
    );

    db.exec("ROLLBACK TO s");
    assert_eq!(
        db.exec("SELECT count(*) FROM t"),
        vec![vec![Value::Integer(120)]]
    );
    assert_eq!(
        db.exec("SELECT b FROM t WHERE a = 50"),
        vec![vec![Value::Text("old-50".to_owned())]]
    );
    assert_eq!(
        db.exec("SELECT b FROM t WHERE a = 5"),
        vec![vec![Value::Text("old-5".to_owned())]]
    );
    db.exec("RELEASE s");
}

#[test]
fn vacuum_after_a_page_size_change_rebuilds_the_cache() {
    let mut db = TempDb::new("pagesize");
    db.exec("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)");
    let payload = "y".repeat(100);
    for i in 0..200 {
        db.exec(&format!("INSERT INTO t VALUES ({i}, '{payload}')"));
    }

    db.pager().set_cache_size(2);
    assert_eq!(db.pager().header().page_size, 4096);
    db.exec("PRAGMA page_size = 1024");
    db.exec("VACUUM");
    assert_eq!(db.pager().header().page_size, 1024);

    assert_eq!(
        db.exec("SELECT count(*), sum(a) FROM t"),
        vec![vec![Value::Integer(200), Value::Integer(19900)]]
    );
    for i in 0..200 {
        assert_eq!(
            db.exec(&format!("SELECT b FROM t WHERE a = {i}")),
            vec![vec![Value::Text(payload.clone())]]
        );
    }
}

#[test]
fn cache_size_pragma_accepts_page_and_kib_values() {
    let mut db = TempDb::new("pragma");
    db.exec("CREATE TABLE t(a INTEGER PRIMARY KEY)");
    for i in 0..50 {
        db.exec(&format!("INSERT INTO t VALUES ({i})"));
    }

    for value in [8_i64, -8, 0, 1, -1, 100, -2000] {
        db.exec(&format!("PRAGMA cache_size = {value}"));
        assert_eq!(
            db.exec("PRAGMA cache_size"),
            vec![vec![Value::Integer(value)]]
        );
        assert_eq!(
            db.exec("SELECT count(*) FROM t"),
            vec![vec![Value::Integer(50)]]
        );
    }
}

#[test]
fn repeated_reads_of_the_same_page_are_stable() {
    let mut db = TempDb::new("reread");
    db.exec("CREATE TABLE t(a INTEGER)");
    db.pager().set_cache_size(1);

    let first = db.pager().read_page(1).unwrap();
    for _ in 0..500 {
        assert_eq!(db.pager().read_page(1).unwrap(), first);
    }
}
