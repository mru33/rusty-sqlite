use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
};

use rusty_sqlite::{
    exec::{eval, executor},
    storage::{
        pager::{ChangeHooks, ChangeOp, ExecControl, Pager, PreupdateEvent},
        record::Value,
    },
};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let path = std::env::current_dir()
            .unwrap()
            .join(format!(".bulk-delete-{}-{name}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn db(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sqlite(db: &Path, sql: &str) -> String {
    let output = Command::new("no rust/sqlite3")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

const SETUP: &str = "
    PRAGMA page_size=512;
    CREATE TABLE t(id INTEGER PRIMARY KEY, payload TEXT);
    CREATE TABLE marker(v INTEGER);
    INSERT INTO marker VALUES(0);
    WITH RECURSIVE n(i) AS (VALUES(-200) UNION ALL SELECT i+1 FROM n WHERE i<1100)
    INSERT INTO t SELECT i, CASE WHEN i%71=0 THEN printf('%.*c',3000,'x')
        ELSE printf('%.*c',(i+200)%50+1,'z') END FROM n;
    INSERT INTO t VALUES(-9223372036854775808,'min'),(9223372036854775807,'max');
";

fn contents(db: &Path) -> String {
    sqlite(db, "SELECT id,hex(payload) FROM t ORDER BY id;")
}

#[test]
fn batched_delete_matches_sqlite_and_preserves_rollback_and_integrity() {
    if !Path::new("no rust/sqlite3").exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TestDir::new("parity");
    for journal in ["delete", "wal"] {
        let db = dir.db(&format!("{journal}.db"));
        let reference = dir.db(&format!("{journal}-reference.db"));
        for path in [&db, &reference] {
            sqlite(path, SETUP);
            assert_eq!(
                sqlite(path, &format!("PRAGMA journal_mode={journal};")).trim(),
                journal
            );
        }
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, "BEGIN").unwrap();
            executor::execute(&mut pager, "UPDATE marker SET v=7").unwrap();
            executor::execute(
                &mut pager,
                "DELETE FROM t WHERE id BETWEEN -150 AND 850 AND id != 40",
            )
            .unwrap();
            executor::execute(&mut pager, "ROLLBACK").unwrap();
        }
        assert_eq!(contents(&db), contents(&reference));
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
        for sql in [
            "DELETE FROM t WHERE id BETWEEN -150 AND 850 AND id != 40",
            "DELETE FROM t WHERE id < -175 OR id > 1000",
            "DELETE FROM t WHERE id IN (40, 851, 853, 855)",
            "DELETE FROM t WHERE id BETWEEN -1000 AND 2000",
        ] {
            let expected: i64 = sqlite(&reference, &format!("{sql}; SELECT changes();"))
                .trim()
                .parse()
                .unwrap();
            {
                let mut pager = Pager::open_rw(&db).unwrap();
                executor::execute(&mut pager, sql).unwrap();
                assert_eq!(eval::connection_stats().changes, expected, "{sql}");
            }
            assert_eq!(contents(&db), contents(&reference), "{sql}");
            assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok", "{sql}");
        }
        let refill = "INSERT INTO t VALUES(5,printf('%.*c',5000,'r')),(6,'reused');";
        sqlite(&db, refill);
        sqlite(&reference, refill);
        assert_eq!(contents(&db), contents(&reference));
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
}

#[test]
fn batched_delete_mixed_ranges_match_sqlite() {
    if !Path::new("no rust/sqlite3").exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TestDir::new("ranges");
    let db = dir.db("test.db");
    let reference = dir.db("reference.db");
    sqlite(&reference, SETUP);
    fs::copy(&reference, &db).unwrap();
    let mut state = 0x6723_159bu32;
    for _ in 0..32 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let start = i64::from(state % 1500) - 300;
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let end = start + i64::from(state % 120);
        let sql = format!("DELETE FROM t WHERE id BETWEEN {start} AND {end}");
        let expected = sqlite(&reference, &format!("{sql}; SELECT changes();"));
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, &sql).unwrap();
            assert_eq!(eval::connection_stats().changes.to_string(), expected.trim());
        }
        assert_eq!(contents(&db), contents(&reference), "{sql}");
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok", "{sql}");
    }
}

#[test]
fn literal_rowid_intervals_match_sqlite_and_rollback() {
    if !Path::new("no rust/sqlite3").exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TestDir::new("intervals");
    let baseline = dir.db("baseline.db");
    sqlite(&baseline, SETUP);
    for (number, sql) in [
        "DELETE FROM t WHERE id BETWEEN -200 AND 100",
        "DELETE FROM t AS x WHERE x.id BETWEEN 100 AND 800",
        "DELETE FROM t WHERE id BETWEEN 100 AND 99",
        "DELETE FROM t WHERE id BETWEEN -9223372036854775808 AND -201",
        "DELETE FROM t WHERE id BETWEEN 1101 AND 9223372036854775807",
        "DELETE FROM t WHERE id BETWEEN 3000 AND 4000",
    ]
    .into_iter()
    .enumerate()
    {
        let db = dir.db(&format!("test-{number}.db"));
        let reference = dir.db(&format!("reference-{number}.db"));
        fs::copy(&baseline, &db).unwrap();
        fs::copy(&baseline, &reference).unwrap();
        let expected = sqlite(&reference, &format!("{sql}; SELECT changes();"));
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, "BEGIN").unwrap();
            executor::execute(&mut pager, sql).unwrap();
            assert_eq!(
                eval::connection_stats().changes.to_string(),
                expected.trim(),
                "{sql}"
            );
            executor::execute(&mut pager, "ROLLBACK").unwrap();
        }
        assert_eq!(contents(&db), contents(&baseline), "rollback: {sql}");
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, sql).unwrap();
        }
        assert_eq!(contents(&db), contents(&reference), "{sql}");
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok", "{sql}");
    }

    let db = dir.db("invalid-qualifier.db");
    fs::copy(&baseline, &db).unwrap();
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        assert!(
            executor::execute(
                &mut pager,
                "DELETE FROM t WHERE wrong.id BETWEEN 3000 AND 4000"
            )
            .is_err()
        );
    }
    assert_eq!(contents(&db), contents(&baseline));
}

struct Hooks(Rc<RefCell<Vec<(bool, i64)>>>);

impl ChangeHooks for Hooks {
    fn update(&mut self, op: ChangeOp, _: &str, _: &str, rowid: i64) {
        assert_eq!(op, ChangeOp::Delete);
        self.0.borrow_mut().push((false, rowid));
    }

    fn preupdate(&mut self, event: &PreupdateEvent<'_>) {
        assert_eq!(event.op, ChangeOp::Delete);
        self.0.borrow_mut().push((true, event.key1));
    }

    fn commit(&mut self) -> bool {
        true
    }

    fn rollback(&mut self) {}
}

#[test]
fn hooks_and_returning_keep_per_row_behavior() {
    if !Path::new("no rust/sqlite3").exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TestDir::new("hooks");
    let db = dir.db("hooks.db");
    sqlite(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO t VALUES(1,'a'),(2,'b'),(3,'c'),(4,'d');",
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        pager.set_change_hooks(Some(Box::new(Hooks(Rc::clone(&events)))));
        executor::execute(&mut pager, "DELETE FROM t WHERE id BETWEEN 1 AND 2").unwrap();
        assert_eq!(
            &*events.borrow(),
            &[(true, 1), (false, 1), (true, 2), (false, 2)]
        );
        pager.set_change_hooks(None);
        let result = executor::execute(
            &mut pager,
            "DELETE FROM t WHERE id BETWEEN 3 AND 4 RETURNING id",
        )
        .unwrap();
        assert_eq!(
            result.rows,
            vec![vec![Value::Integer(3)], vec![Value::Integer(4)]]
        );
        assert_eq!(eval::connection_stats().changes, 2);
    }
    assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
}

#[test]
fn indexes_triggers_and_foreign_keys_use_the_existing_delete_path() {
    if !Path::new("no rust/sqlite3").exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TestDir::new("fallback");
    let db = dir.db("test.db");
    let reference = dir.db("reference.db");
    let setup = "
        CREATE TABLE a(id INTEGER PRIMARY KEY, v TEXT);
        CREATE INDEX a_v ON a(v);
        CREATE TABLE b(id INTEGER PRIMARY KEY);
        CREATE TABLE log(id INTEGER);
        CREATE TRIGGER b_delete AFTER DELETE ON b BEGIN INSERT INTO log VALUES(old.id); END;
        CREATE TABLE c(id INTEGER PRIMARY KEY);
        CREATE TABLE child(id INTEGER REFERENCES c(id) ON DELETE CASCADE);
        INSERT INTO a VALUES(1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e');
        INSERT INTO b VALUES(1),(2),(3),(4),(5);
        INSERT INTO c VALUES(1),(2),(3),(4),(5);
        INSERT INTO child SELECT id FROM c;";
    for path in [&db, &reference] {
        sqlite(path, setup);
    }
    let deletes = [
        "DELETE FROM a WHERE id BETWEEN 2 AND 4",
        "DELETE FROM b WHERE id BETWEEN 2 AND 4",
        "DELETE FROM c WHERE id BETWEEN 2 AND 4",
    ];
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "PRAGMA foreign_keys=ON").unwrap();
        for sql in deletes {
            executor::execute(&mut pager, sql).unwrap();
        }
    }
    sqlite(
        &reference,
        &format!("PRAGMA foreign_keys=ON; {};", deletes.join(";")),
    );
    for table in ["a", "b", "c", "child", "log"] {
        let query = format!("SELECT * FROM {table} ORDER BY id;");
        assert_eq!(sqlite(&db, &query), sqlite(&reference, &query), "{table}");
    }
    assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
}

fn progress(counter: Rc<Cell<usize>>, stop_at: usize) -> ExecControl {
    ExecControl {
        interrupted: Box::new(|| false),
        progress: Some(Box::new(move || {
            counter.set(counter.get() + 1);
            counter.get() < stop_at
        })),
        interval: 1,
        countdown: 0,
    }
}

#[test]
fn interrupted_batched_delete_rolls_back_only_the_statement() {
    assert_interrupted_delete_rolls_back(
        "DELETE FROM t WHERE id BETWEEN -150 AND 1000 AND id != 40",
        "interrupt-filter",
    );
}

#[test]
fn interrupted_sought_delete_rolls_back_only_the_statement() {
    assert_interrupted_delete_rolls_back(
        "DELETE FROM t WHERE id BETWEEN -150 AND 1000",
        "interrupt-interval",
    );
}

fn assert_interrupted_delete_rolls_back(sql: &str, name: &str) {
    if !Path::new("no rust/sqlite3").exists() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let dir = TestDir::new(name);
    let baseline = dir.db("baseline.db");
    let db = dir.db("interrupt.db");
    sqlite(&baseline, SETUP);
    fs::copy(&baseline, &db).unwrap();
    let count = Rc::new(Cell::new(0));
    {
        let mut pager = Pager::open_rw(&baseline).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        pager.set_exec_control(Some(progress(Rc::clone(&count), usize::MAX)));
        executor::execute(&mut pager, sql).unwrap();
        pager.set_exec_control(None);
        executor::execute(&mut pager, "ROLLBACK").unwrap();
    }
    let limit = count.get().checked_sub(10).unwrap();
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "UPDATE marker SET v=7").unwrap();
        pager.set_exec_control(Some(progress(Rc::new(Cell::new(0)), limit)));
        assert!(executor::execute(&mut pager, sql).is_err());
        assert!(eval::connection_stats().changes > 0);
        pager.set_exec_control(None);
        executor::execute(&mut pager, "COMMIT").unwrap();
    }
    assert_eq!(contents(&db), contents(&baseline));
    assert_eq!(sqlite(&db, "SELECT v FROM marker;").trim(), "7");
    assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
}
