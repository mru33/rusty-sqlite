use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
};

use rusty_sqlite::{
    Error,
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
            .join(format!(".bulk-update-{}-{name}", std::process::id()));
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

fn reference_available() -> bool {
    Path::new("no rust/sqlite3").exists()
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
    CREATE TABLE t(id INTEGER PRIMARY KEY, n INTEGER NOT NULL CHECK(n>=0), payload TEXT);
    CREATE TABLE marker(v INTEGER);
    INSERT INTO marker VALUES(0);
    WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<350)
    INSERT INTO t SELECT i, i, CASE WHEN i%31=0 THEN printf('%.*c',3000,'x')
        ELSE printf('%.*c',i%50+1,'z') END FROM seq;
    INSERT INTO t VALUES(-9223372036854775808,1,'min'),(-5,5,'negative'),
        (9223372036854775807,1,'max');
";

fn contents(db: &Path) -> String {
    sqlite(db, "SELECT id,n,hex(payload) FROM t ORDER BY id;")
}

#[test]
fn sought_updates_match_sqlite_at_range_and_payload_boundaries() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("ranges");
    let baseline = dir.db("baseline.db");
    sqlite(&baseline, SETUP);
    for (number, sql) in [
        "UPDATE t SET n=n+1 WHERE id BETWEEN 1 AND 300",
        "UPDATE t AS x SET n=n+1 WHERE x.id BETWEEN 50 AND 250",
        "UPDATE t SET n=n+1 WHERE id BETWEEN 300 AND 299",
        "UPDATE t SET n=n+1 WHERE id BETWEEN 400 AND 500",
        "UPDATE t SET n=n+1 WHERE id BETWEEN -9223372036854775808 AND -1",
        "UPDATE t SET n=n+1 WHERE id BETWEEN 351 AND 9223372036854775807",
        "UPDATE t SET payload=payload||payload WHERE id BETWEEN 20 AND 80",
        "UPDATE t SET payload='short' WHERE id BETWEEN 20 AND 80",
        "UPDATE t SET n=n+1 WHERE id BETWEEN 1 AND 80 AND n%2=0",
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
            executor::execute(&mut pager, sql).unwrap();
            assert_eq!(
                eval::connection_stats().changes.to_string(),
                expected.trim(),
                "{sql}"
            );
        }
        assert_eq!(contents(&db), contents(&reference), "{sql}");
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok", "{sql}");
    }
}

#[test]
fn leaf_batches_mix_local_updates_and_structural_fallbacks() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("leaf-batches");
    for journal in ["delete", "wal"] {
        let db = dir.db(&format!("{journal}.db"));
        let reference = dir.db(&format!("{journal}-reference.db"));
        for path in [&db, &reference] {
            sqlite(path, SETUP);
            sqlite(path, &format!("PRAGMA journal_mode={journal};"));
        }
        let updates = [
            // A subquery must observe preceding updates: never buffer its writes.
            "UPDATE t AS x SET n=(SELECT count(*) FROM t AS y WHERE y.n=1 AND y.id<=x.id) \
                WHERE x.id BETWEEN 1 AND 5",
            "UPDATE t SET n=n+length(payload) WHERE id BETWEEN 1 AND 20",
            // No filter: signed rowids, multiple leaves, integer serial-type changes.
            "UPDATE t SET n=n+1",
            // Mixed matches on a leaf, not just a contiguous rowid interval.
            "UPDATE t SET n=n+2 WHERE n%3=0",
            // Local overwrites interleaved with growth/splits and overflow chains.
            "UPDATE t SET payload=CASE WHEN id%7=0 THEN payload||payload \
                ELSE 'a'||payload END WHERE id>0 AND id<250",
            // Shrinking cells and freeing overflow chains between local overwrites.
            "UPDATE t SET payload=CASE WHEN id%5=0 THEN 'x' ELSE payload END",
            "UPDATE t SET (n,payload)=(n+1,payload) WHERE id BETWEEN 1 AND 300",
        ];
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, "BEGIN").unwrap();
            for sql in updates {
                let expected = sqlite(&reference, &format!("{sql}; SELECT changes();"));
                executor::execute(&mut pager, sql).unwrap();
                assert_eq!(
                    eval::connection_stats().changes.to_string(),
                    expected.trim(),
                    "{sql}"
                );
                let actual = executor::execute(
                    &mut pager,
                    "SELECT id,n,hex(payload) FROM t ORDER BY id",
                )
                .unwrap()
                .rows
                .iter()
                .map(|row| row.iter().map(Value::to_cli_string).collect::<Vec<_>>().join("|"))
                .collect::<Vec<_>>()
                .join("\n");
                assert_eq!(actual, contents(&reference).trim_end(), "{sql}");
            }
            executor::execute(&mut pager, "SAVEPOINT batch").unwrap();
            executor::execute(&mut pager, "UPDATE t SET n=n+5").unwrap();
            executor::execute(&mut pager, "ROLLBACK TO batch").unwrap();
            executor::execute(&mut pager, "RELEASE batch").unwrap();
            executor::execute(&mut pager, "COMMIT").unwrap();
        }
        assert_eq!(contents(&db), contents(&reference), "{journal}");
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
}

#[test]
fn sought_update_rollback_and_constraint_errors_preserve_transaction() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("rollback");
    for journal in ["delete", "wal"] {
        let db = dir.db(&format!("{journal}.db"));
        sqlite(&db, SETUP);
        assert_eq!(
            sqlite(&db, &format!("PRAGMA journal_mode={journal};")).trim(),
            journal
        );
        let before = contents(&db);
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, "BEGIN").unwrap();
            executor::execute(&mut pager, "UPDATE marker SET v=7").unwrap();
            assert!(
                executor::execute(
                    &mut pager,
                    "UPDATE t SET n=CASE WHEN id=100 THEN -1 ELSE n+1 END \
                     WHERE id BETWEEN 50 AND 150"
                )
                .is_err()
            );
            executor::execute(&mut pager, "COMMIT").unwrap();
        }
        assert_eq!(contents(&db), before);
        assert_eq!(sqlite(&db, "SELECT v FROM marker;").trim(), "7");
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, "BEGIN").unwrap();
            executor::execute(
                &mut pager,
                "UPDATE t SET payload=payload||payload WHERE id BETWEEN 20 AND 150",
            )
            .unwrap();
            executor::execute(&mut pager, "ROLLBACK").unwrap();
        }
        assert_eq!(contents(&db), before);
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
}

#[test]
fn invalid_qualifier_still_errors_outside_the_interval() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("invalid");
    let db = dir.db("test.db");
    sqlite(&db, SETUP);
    let before = contents(&db);
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        assert!(
            executor::execute(
                &mut pager,
                "UPDATE t SET n=0 WHERE wrong.id BETWEEN 400 AND 500"
            )
            .is_err()
        );
    }
    assert_eq!(contents(&db), before);
}

#[derive(Default)]
struct Hooks(Rc<RefCell<Vec<(bool, i64, i64, i64)>>>);

impl ChangeHooks for Hooks {
    fn update(&mut self, op: ChangeOp, _: &str, _: &str, rowid: i64) {
        assert_eq!(op, ChangeOp::Update);
        self.0.borrow_mut().push((false, rowid, 0, 0));
    }

    fn preupdate(&mut self, event: &PreupdateEvent<'_>) {
        assert_eq!(event.op, ChangeOp::Update);
        let Value::Integer(old) = &event.old.unwrap()[1] else {
            panic!("expected integer old value");
        };
        let Value::Integer(new) = &event.new.unwrap()[1] else {
            panic!("expected integer new value");
        };
        self.0.borrow_mut().push((true, event.key1, *old, *new));
    }

    fn commit(&mut self) -> bool {
        true
    }

    fn rollback(&mut self) {}
}

#[test]
fn hooks_and_returning_keep_update_images_and_order() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("hooks");
    let db = dir.db("test.db");
    sqlite(&db, SETUP);
    let events = Rc::new(RefCell::new(Vec::new()));
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        pager.set_change_hooks(Some(Box::new(Hooks(Rc::clone(&events)))));
        executor::execute(&mut pager, "UPDATE t SET n=n+10 WHERE id BETWEEN 1 AND 2").unwrap();
        assert_eq!(
            &*events.borrow(),
            &[
                (true, 1, 1, 11),
                (false, 1, 0, 0),
                (true, 2, 2, 12),
                (false, 2, 0, 0)
            ]
        );
        pager.set_change_hooks(None);
        let result = executor::execute(
            &mut pager,
            "UPDATE t SET n=n+10 WHERE id BETWEEN 3 AND 4 RETURNING id,n",
        )
        .unwrap();
        assert_eq!(
            result.rows,
            vec![
                vec![Value::Integer(3), Value::Integer(13)],
                vec![Value::Integer(4), Value::Integer(14)]
            ]
        );
    }
    assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
}

#[test]
fn generated_defaults_indexes_triggers_and_foreign_keys_keep_fallbacks() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("fallback");
    let db = dir.db("test.db");
    let reference = dir.db("reference.db");
    let setup = "
        CREATE TABLE indexed(id INTEGER PRIMARY KEY, n INTEGER);
        CREATE INDEX indexed_n ON indexed(n);
        INSERT INTO indexed VALUES(1,1),(2,2),(3,3);
        CREATE TABLE logged(id INTEGER PRIMARY KEY, n INTEGER);
        CREATE TABLE log(id INTEGER);
        CREATE TRIGGER logged_update AFTER UPDATE ON logged
            BEGIN INSERT INTO log VALUES(new.id); END;
        INSERT INTO logged VALUES(1,1),(2,2),(3,3);
        CREATE TABLE parent(id INTEGER PRIMARY KEY, code INTEGER UNIQUE);
        CREATE TABLE child(id INTEGER PRIMARY KEY, code INTEGER REFERENCES parent(code)
            ON UPDATE CASCADE);
        INSERT INTO parent VALUES(1,1),(2,2),(3,3);
        INSERT INTO child SELECT id,code FROM parent;
        CREATE TABLE generated(id INTEGER PRIMARY KEY, n INTEGER,
            g INTEGER GENERATED ALWAYS AS (n*2) VIRTUAL);
        INSERT INTO generated(id,n) VALUES(1,1),(2,2),(3,3);
        CREATE TABLE defaults(id INTEGER PRIMARY KEY, n INTEGER);
        INSERT INTO defaults VALUES(1,1),(2,2),(3,3);
        ALTER TABLE defaults ADD COLUMN extra INTEGER DEFAULT 42;
    ";
    for path in [&db, &reference] {
        sqlite(path, setup);
    }
    let updates = [
        "UPDATE indexed SET n=n+10 WHERE id BETWEEN 2 AND 3",
        "UPDATE logged SET n=n+10 WHERE id BETWEEN 2 AND 3",
        "UPDATE parent SET code=code+10 WHERE id BETWEEN 2 AND 3",
        "UPDATE generated SET n=n+10 WHERE id BETWEEN 2 AND 3",
        "UPDATE defaults SET n=n+10 WHERE id BETWEEN 2 AND 3",
    ];
    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "PRAGMA foreign_keys=ON").unwrap();
        for sql in updates {
            executor::execute(&mut pager, sql).unwrap();
        }
    }
    sqlite(
        &reference,
        &format!("PRAGMA foreign_keys=ON; {};", updates.join(";")),
    );
    for table in [
        "indexed",
        "logged",
        "log",
        "parent",
        "child",
        "generated",
        "defaults",
    ] {
        let query = format!("SELECT * FROM {table} ORDER BY id;");
        assert_eq!(sqlite(&db, &query), sqlite(&reference, &query), "{table}");
    }
    assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
}

#[test]
fn interrupted_sought_update_rolls_back_only_the_statement() {
    if !reference_available() {
        return;
    }
    let dir = TestDir::new("interrupt");
    for journal in ["delete", "wal"] {
        let db = dir.db(&format!("{journal}.db"));
        sqlite(&db, SETUP);
        assert_eq!(
            sqlite(&db, &format!("PRAGMA journal_mode={journal};")).trim(),
            journal
        );
        let before = contents(&db);
        {
            let mut pager = Pager::open_rw(&db).unwrap();
            executor::execute(&mut pager, "BEGIN").unwrap();
            executor::execute(&mut pager, "UPDATE marker SET v=7").unwrap();
            pager.set_exec_control(Some(ExecControl {
                interrupted: Box::new(|| false),
                progress: Some(Box::new(|| eval::connection_stats().changes < 20)),
                interval: 1,
                countdown: 0,
            }));
            let err =
                executor::execute(&mut pager, "UPDATE t SET n=n+1 WHERE id BETWEEN 1 AND 300")
                    .unwrap_err();
            assert!(matches!(&err, Error::Interrupted), "{err:?}");
            assert!(eval::connection_stats().changes >= 20);
            pager.set_exec_control(None);
            executor::execute(&mut pager, "COMMIT").unwrap();
        }
        assert_eq!(contents(&db), before);
        assert_eq!(sqlite(&db, "SELECT v FROM marker;").trim(), "7");
        assert_eq!(sqlite(&db, "PRAGMA integrity_check;").trim(), "ok");
    }
}
