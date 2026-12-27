use std::{
    fs,
    path::{Path, PathBuf},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-join-collation-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = fs::remove_dir_all(parent);
    }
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

fn run(pager: &mut Pager, sql: &str) {
    executor::execute(pager, sql).unwrap();
}

#[test]
fn join_probe_respects_unary_plus_column_collation() {
    // Oracle (sqlite3 3.55.0):
    //   CREATE TABLE t1(a TEXT);
    //   INSERT INTO t1 VALUES('ABC');
    //   CREATE TABLE t2(b TEXT COLLATE NOCASE);
    //   INSERT INTO t2 VALUES('abc');
    //   CREATE INDEX i2 ON t2(b);
    //   SELECT t1.a, t2.b FROM t1 JOIN t2 ON +t1.a = t2.b;
    // => (no rows)
    //
    // The comparison collation comes from t1.a (BINARY, declared left side),
    // not from t2.b. The unary-plus wrapper must not hide t1.a's collation
    // from the join index probe.
    let db = temp_db("unary_plus");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    run(&mut pager, "CREATE TABLE t1(a TEXT)");
    run(&mut pager, "INSERT INTO t1 VALUES('ABC')");
    run(&mut pager, "CREATE TABLE t2(b TEXT COLLATE NOCASE)");
    run(&mut pager, "INSERT INTO t2 VALUES('abc')");
    run(&mut pager, "CREATE INDEX i2 ON t2(b)");
    assert_eq!(
        select(
            &mut pager,
            "SELECT t1.a, t2.b FROM t1 JOIN t2 ON +t1.a = t2.b"
        ),
        ""
    );
    cleanup(&db);
}
