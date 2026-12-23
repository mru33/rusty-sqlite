//! Oracle-backed checks for the `json_each`/`json_tree` virtual tables.

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn rows(pager: &mut Pager, sql: &str) -> Vec<Vec<Value>> {
    run(pager, sql).rows
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

#[test]
fn scalars_and_containers_have_the_oracle_columns() {
    let mut pager = memory();
    let rows = rows(
        &mut pager,
        "SELECT key, value, typeof(value), type, atom, typeof(atom) \
         FROM json_each('[true,false,null,\"x\",1.5,100e0,{\"a\": 1}, [1, 2]]')",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Integer(0),
                Value::Integer(1),
                text("integer"),
                text("true"),
                Value::Integer(1),
                text("integer"),
            ],
            vec![
                Value::Integer(1),
                Value::Integer(0),
                text("integer"),
                text("false"),
                Value::Integer(0),
                text("integer"),
            ],
            vec![
                Value::Integer(2),
                Value::Null,
                text("null"),
                text("null"),
                Value::Null,
                text("null"),
            ],
            vec![
                Value::Integer(3),
                text("x"),
                text("text"),
                text("text"),
                text("x"),
                text("text"),
            ],
            vec![
                Value::Integer(4),
                Value::Real(1.5),
                text("real"),
                text("real"),
                Value::Real(1.5),
                text("real"),
            ],
            vec![
                Value::Integer(5),
                Value::Real(100.0),
                text("real"),
                text("real"),
                Value::Real(100.0),
                text("real"),
            ],
            vec![
                Value::Integer(6),
                text("{\"a\":1}"),
                text("text"),
                text("object"),
                Value::Null,
                text("null"),
            ],
            vec![
                Value::Integer(7),
                text("[1,2]"),
                text("text"),
                text("array"),
                Value::Null,
                text("null"),
            ],
        ]
    );
}

#[test]
fn tree_ids_match_sqlite_jsonb_offsets() {
    let mut pager = memory();
    let rows = rows(
        &mut pager,
        "SELECT key, value, type, atom, id, parent, fullkey, path \
         FROM json_tree('{\"x\":{\"y\":[true,null,123456789012]},\"z\":\"a\\\\nb\"}')",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Null,
                text("{\"x\":{\"y\":[true,null,123456789012]},\"z\":\"a\\\\nb\"}"),
                text("object"),
                Value::Null,
                Value::Integer(0),
                Value::Null,
                text("$"),
                text("$"),
            ],
            vec![
                text("x"),
                text("{\"y\":[true,null,123456789012]}"),
                text("object"),
                Value::Null,
                Value::Integer(2),
                Value::Integer(0),
                text("$.x"),
                text("$"),
            ],
            vec![
                text("y"),
                text("[true,null,123456789012]"),
                text("array"),
                Value::Null,
                Value::Integer(6),
                Value::Integer(2),
                text("$.x.y"),
                text("$.x"),
            ],
            vec![
                Value::Integer(0),
                Value::Integer(1),
                text("true"),
                Value::Integer(1),
                Value::Integer(10),
                Value::Integer(6),
                text("$.x.y[0]"),
                text("$.x.y"),
            ],
            vec![
                Value::Integer(1),
                Value::Null,
                text("null"),
                Value::Null,
                Value::Integer(11),
                Value::Integer(6),
                text("$.x.y[1]"),
                text("$.x.y"),
            ],
            vec![
                Value::Integer(2),
                Value::Integer(123_456_789_012),
                text("integer"),
                Value::Integer(123_456_789_012),
                Value::Integer(12),
                Value::Integer(6),
                text("$.x.y[2]"),
                text("$.x.y"),
            ],
            vec![
                text("z"),
                text("a\\nb"),
                text("text"),
                text("a\\nb"),
                Value::Integer(26),
                Value::Integer(0),
                text("$.z"),
                text("$"),
            ],
        ]
    );
}

#[test]
fn tree_with_a_root_path_starts_at_that_node() {
    let mut pager = memory();
    let rows = rows(
        &mut pager,
        "SELECT key, type, id, parent, fullkey, path \
         FROM json_tree('{\"a\":[1,2],\"b\":\"x\"}', '$.a')",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                text("a"),
                text("array"),
                Value::Integer(1),
                Value::Null,
                text("$.a"),
                text("$"),
            ],
            vec![
                Value::Integer(0),
                text("integer"),
                Value::Integer(4),
                Value::Integer(1),
                text("$.a[0]"),
                text("$.a"),
            ],
            vec![
                Value::Integer(1),
                text("integer"),
                Value::Integer(6),
                Value::Integer(1),
                text("$.a[1]"),
                text("$.a"),
            ],
        ]
    );
}

#[test]
fn malformed_input_and_bad_paths_are_errors() {
    let mut pager = memory();
    let error = executor::execute(&mut pager, "SELECT * FROM json_each('x')").unwrap_err();
    assert_eq!(error.to_string(), "malformed JSON");
    let error = executor::execute(&mut pager, "SELECT * FROM json_each('[1]', 'x')").unwrap_err();
    assert_eq!(error.to_string(), "bad JSON path: 'x'");
}

#[test]
fn missing_root_path_yields_no_rows() {
    let mut pager = memory();
    assert_eq!(
        rows(&mut pager, "SELECT * FROM json_each('[1]', '$.a')").len(),
        0
    );
}
