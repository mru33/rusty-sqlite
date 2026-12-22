//! Bound parameter tests: lexing, numbering and binding.

use std::fs;

use rusty_sqlite::{
    Error,
    exec::{executor, params::Params},
    storage::{pager::Pager, record::Value},
};

fn with_db(name: &str, test: impl FnOnce(&mut Pager)) {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-params-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("params.db");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    test(&mut pager);
}

fn rows(pager: &mut Pager, sql: &str, params: &Params) -> Vec<Vec<Value>> {
    executor::execute_with_params(pager, sql, params)
        .unwrap()
        .rows
}

fn single(pager: &mut Pager, sql: &str, params: &Params) -> Value {
    let mut rows = rows(pager, sql, params);
    rows.remove(0).remove(0)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

#[test]
fn binds_positional_parameters() {
    with_db("positional", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(10));
        params.push(text("x"));
        assert_eq!(
            rows(pager, "SELECT ?, ?", &params),
            [vec![Value::Integer(10), text("x")]]
        );
        assert_eq!(
            rows(pager, "SELECT ?2, ?1", &params),
            [vec![text("x"), Value::Integer(10)]]
        );
        // `?` continues after the highest explicit index.
        let mut numbered = Params::new();
        numbered.push(Value::Integer(1));
        numbered.push(Value::Integer(2));
        numbered.push(Value::Integer(3));
        assert_eq!(
            rows(pager, "SELECT ?2, ?", &numbered),
            [vec![Value::Integer(2), Value::Integer(3)]]
        );
    });
}

#[test]
fn binds_named_parameters_case_sensitively() {
    with_db("named", |pager| {
        let mut params = Params::new();
        params.bind(":x", Value::Integer(1));
        params.bind("@x", Value::Integer(2));
        params.bind("$x", Value::Integer(3));
        params.bind(":X", Value::Integer(4));
        assert_eq!(
            rows(pager, "SELECT :x, @x, $x, :X, :y", &params),
            [vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3),
                Value::Integer(4),
                Value::Null,
            ]]
        );
    });
}

#[test]
fn unbound_is_null_and_extra_bindings_are_ignored() {
    with_db("unbound", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(1));
        params.push(Value::Integer(2));
        params.bind(":unused", Value::Integer(3));
        assert_eq!(
            rows(pager, "SELECT ?, ?9, :missing", &params),
            [vec![Value::Integer(1), Value::Null, Value::Null]]
        );
    });
}

#[test]
fn named_repeats_and_collides_with_numbered() {
    with_db("collision", |pager| {
        let mut params = Params::new();
        params.bind(":a", Value::Integer(5));
        params.push(Value::Integer(7));
        // `:a` and `?1` share index 1, but the named binding wins for `:a`.
        assert_eq!(
            rows(pager, "SELECT :a, :a, ?1", &params),
            [vec![
                Value::Integer(5),
                Value::Integer(5),
                Value::Integer(7),
            ]]
        );
        // Without a named binding, a named parameter falls back to its index.
        let mut positional = Params::new();
        positional.push(Value::Integer(9));
        assert_eq!(single(pager, "SELECT :a", &positional), Value::Integer(9));
    });
}

#[test]
fn binds_in_dml_and_clauses() {
    with_db("dml", |pager| {
        executor::execute(pager, "CREATE TABLE t(a INTEGER, b TEXT)").unwrap();

        let mut insert = Params::new();
        insert.push(Value::Integer(1));
        insert.push(text("one"));
        insert.push(Value::Integer(2));
        insert.push(text("two"));
        executor::execute_with_params(pager, "INSERT INTO t VALUES (?, ?), (?, ?)", &insert)
            .unwrap();

        let mut update = Params::new();
        update.bind(":b", text("ONE"));
        update.bind(":a", Value::Integer(1));
        executor::execute_with_params(pager, "UPDATE t SET b = :b WHERE a = :a", &update).unwrap();
        assert_eq!(
            rows(pager, "SELECT b FROM t WHERE a = 1", &Params::new()),
            [vec![text("ONE")]]
        );

        let mut filter = Params::new();
        filter.push(Value::Integer(1));
        filter.push(Value::Integer(1));
        filter.push(Value::Integer(1));
        assert_eq!(
            rows(
                pager,
                "SELECT a FROM t WHERE a >= ? ORDER BY a LIMIT ? OFFSET ?",
                &filter
            ),
            [vec![Value::Integer(2)]]
        );

        let mut subquery = Params::new();
        subquery.push(text("x"));
        subquery.push(Value::Integer(2));
        assert_eq!(
            rows(
                pager,
                "SELECT upper(?), (SELECT a FROM t WHERE a = ?)",
                &subquery
            ),
            [vec![text("X"), Value::Integer(2)]]
        );

        let mut delete = Params::new();
        delete.bind(":a", Value::Integer(1));
        executor::execute_with_params(pager, "DELETE FROM t WHERE a = :a", &delete).unwrap();
        assert_eq!(
            single(pager, "SELECT count(*) FROM t", &Params::new()),
            Value::Integer(1)
        );
    });
}

#[test]
fn numbering_resets_between_batch_statements() {
    with_db("batch", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(1));
        params.push(Value::Integer(2));
        let results =
            executor::execute_all_with_params(pager, "SELECT ?; SELECT ?; SELECT ?2;", &params)
                .unwrap();
        assert_eq!(results[0].rows, [vec![Value::Integer(1)]]);
        assert_eq!(results[1].rows, [vec![Value::Integer(1)]]);
        assert_eq!(results[2].rows, [vec![Value::Integer(2)]]);
    });
}

#[test]
fn parameters_are_rejected_in_schema_definitions() {
    with_db("ddl", |pager| {
        let error = executor::execute(pager, "CREATE TABLE t(a DEFAULT ?1)").unwrap_err();
        assert!(matches!(error, Error::Syntax { .. }));
        let error = executor::execute(pager, "CREATE TABLE t(a CHECK(a > ?1))").unwrap_err();
        assert_eq!(
            error.to_string(),
            "parameters prohibited in CHECK constraints"
        );
    });
}

#[test]
fn parameters_are_not_identifiers() {
    with_db("identifiers", |pager| {
        assert!(executor::execute(pager, "SELECT * FROM ?1").is_err());
        assert!(executor::execute(pager, "SELECT ?1 AS ?2").is_err());
    });
}
