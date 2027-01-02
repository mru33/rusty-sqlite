use std::{
    cell::{Cell, RefCell},
    path::Path,
    process::Command,
    rc::Rc,
};

use rusty_sqlite::{
    Error,
    exec::executor::{execute, execute_all},
    storage::pager::{ChangeHooks, ChangeOp, ExecControl, Pager, PreupdateEvent},
};

const INSERT: &str = "WITH RECURSIVE n(i) AS
    (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4)
    INSERT INTO t(v) SELECT t.v+n.i FROM t, n WHERE t.id=1";

#[test]
fn recursive_insert_reads_snapshot_before_triggers() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
        INSERT INTO t VALUES(1,10);
        CREATE TRIGGER tr AFTER INSERT ON t WHEN new.id>1 BEGIN
            UPDATE t SET v=99 WHERE id=1;
        END;";
    let query = "SELECT id,v FROM t ORDER BY id";
    let mut pager = Pager::open_memory().unwrap();
    execute_all(&mut pager, setup).unwrap();
    execute(&mut pager, INSERT).unwrap();
    let result = execute(&mut pager, query).unwrap();
    let actual = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| v.to_cli_string())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(actual, "1|99\n2|11\n3|12\n4|13\n5|14");

    let oracle = Path::new("no rust/sqlite3");
    if oracle.exists() {
        let output = Command::new(oracle)
            .arg(":memory:")
            .arg(format!("{setup} {INSERT}; {query};"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(actual, String::from_utf8(output.stdout).unwrap().trim_end());
    }
}

#[derive(Clone)]
struct Hooks(Rc<RefCell<Vec<String>>>);

impl ChangeHooks for Hooks {
    fn update(&mut self, op: ChangeOp, _: &str, table: &str, rowid: i64) {
        self.0
            .borrow_mut()
            .push(format!("update:{op:?}:{table}:{rowid}"));
    }
    fn preupdate(&mut self, event: &PreupdateEvent<'_>) {
        self.0.borrow_mut().push(format!(
            "pre:{:?}:{}:{}:{}",
            event.op,
            event.table,
            event.key2,
            event.new.unwrap()[1].to_cli_string()
        ));
    }
    fn commit(&mut self) -> bool {
        true
    }
    fn rollback(&mut self) {}
}

#[test]
fn recursive_insert_fires_hooks_for_each_row() {
    let mut pager = Pager::open_memory().unwrap();
    execute_all(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES(1,10);",
    )
    .unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    pager.set_change_hooks(Some(Box::new(Hooks(Rc::clone(&events)))));
    execute(&mut pager, INSERT).unwrap();
    assert_eq!(
        *events.borrow(),
        [
            "pre:Insert:t:2:11",
            "update:Insert:t:2",
            "pre:Insert:t:3:12",
            "update:Insert:t:3",
            "pre:Insert:t:4:13",
            "update:Insert:t:4",
            "pre:Insert:t:5:14",
            "update:Insert:t:5",
        ]
    );
}

#[test]
fn recursive_insert_preserves_constraint_and_interrupt_errors() {
    let mut pager = Pager::open_memory().unwrap();
    execute_all(&mut pager, "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER CHECK(v<13)); INSERT INTO t VALUES(1,10);").unwrap();
    let err = execute(&mut pager, INSERT).unwrap_err();
    assert!(err.to_string().contains("CHECK constraint failed"), "{err}");
    assert_eq!(
        execute(&mut pager, "SELECT count(*) FROM t").unwrap().rows[0][0].to_cli_string(),
        "1"
    );

    let calls = Rc::new(Cell::new(0));
    let counter = Rc::clone(&calls);
    pager.set_exec_control(Some(ExecControl {
        interrupted: Box::new(|| false),
        progress: Some(Box::new(move || {
            counter.set(counter.get() + 1);
            counter.get() < 30
        })),
        interval: 1,
        countdown: 0,
    }));
    let sql = "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
        INSERT INTO t(v) SELECT i FROM n";
    assert!(matches!(execute(&mut pager, sql), Err(Error::Interrupted)));
    assert_eq!(calls.get(), 30);
    pager.set_exec_control(None);
    assert_eq!(
        execute(&mut pager, "SELECT count(*) FROM t").unwrap().rows[0][0].to_cli_string(),
        "1"
    );
}
