//! Differential-style regression test: vtab column type parsing must only
//! treat HIDDEN as the SQLite hidden-column marker when it is a separate
//! token/boundary, not when it is part of a single identifier like MYHIDDEN.

use rusty_sqlite::ext::{Hidden, TableSchema};

#[test]
fn hidden_marker_is_not_stripped_from_identifier_type_name() {
    let schema = TableSchema::parse(
        "CREATE TABLE x(\
            a MYHIDDEN,\
            b INTEGER HIDDEN,\
            c HIDDEN,\
            d HIDDEN INTEGER,\
            e VARCHAR(10) HIDDEN,\
            f myhidden\
        )",
    )
    .expect("parse vtab schema");

    let cols: Vec<_> = schema
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.decl_type.as_str(), c.hidden))
        .collect();

    assert_eq!(
        cols,
        vec![
            ("a", "MYHIDDEN", Hidden::No),
            ("b", "INTEGER", Hidden::Hidden),
            ("c", "", Hidden::Hidden),
            ("d", "INTEGER", Hidden::Hidden),
            ("e", "VARCHAR(10)", Hidden::Hidden),
            ("f", "myhidden", Hidden::No),
        ]
    );
}
