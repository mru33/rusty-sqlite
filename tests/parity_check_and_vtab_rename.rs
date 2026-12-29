//! Parity coverage for CHECK constraint messages and quoted table renames.

use rusty_sqlite::{
    exec::{executor, executor::QueryResult},
    storage::{pager::Pager, record::Value},
};

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn error(pager: &mut Pager, sql: &str) -> String {
    match executor::execute(pager, sql) {
        Ok(_) => panic!("expected an error from: {sql}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn check_constraint_messages_use_original_text_and_names() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INT CHECK(a   >   0))");
    assert_eq!(
        error(&mut pager, "INSERT INTO t VALUES(-1)"),
        "constraint failed: CHECK constraint failed: a   >   0"
    );

    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INT CHECK(  a>0  ))");
    assert_eq!(
        error(&mut pager, "INSERT INTO t VALUES(-1)"),
        "constraint failed: CHECK constraint failed: a>0"
    );

    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INT, CONSTRAINT pos CHECK(a > 0))");
    assert_eq!(
        error(&mut pager, "INSERT INTO t VALUES(-1)"),
        "constraint failed: CHECK constraint failed: pos"
    );

    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a INT CONSTRAINT pos CHECK(a > 0))");
    assert_eq!(
        error(&mut pager, "INSERT INTO t VALUES(-1)"),
        "constraint failed: CHECK constraint failed: pos"
    );
}

#[test]
fn rename_accepts_quoted_table_names_and_renames_shadow_tables() {
    for quoted in ["'foo'", "\"foo\"", "[foo]", "`foo`"] {
        let mut pager = memory();
        run(&mut pager, &format!("CREATE TABLE {quoted}(a)"));
        run(&mut pager, "ALTER TABLE foo RENAME TO bar");
        let rows = run(&mut pager, "SELECT name, sql FROM sqlite_schema").rows;
        assert_eq!(rows.len(), 1, "quoted form {quoted}");
        assert_eq!(rows[0][0], Value::Text("bar".to_owned()), "quoted form {quoted}");
        assert_eq!(
            rows[0][1],
            Value::Text("CREATE TABLE \"bar\"(a)".to_owned()),
            "quoted form {quoted}"
        );
    }

    let mut pager = memory();
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING rtree(id, minX, maxX, minY, maxY)",
    );
    run(&mut pager, "ALTER TABLE t RENAME TO t2");
    let names: Vec<String> = run(
        &mut pager,
        "SELECT name FROM sqlite_schema WHERE name LIKE 't2%' ORDER BY name",
    )
    .rows
    .into_iter()
    .map(|row| match &row[0] {
        Value::Text(name) => name.clone(),
        other => panic!("expected text name, got {other:?}"),
    })
    .collect();
    assert_eq!(names, vec!["t2", "t2_node", "t2_parent", "t2_rowid"]);
}
