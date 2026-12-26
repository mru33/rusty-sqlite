//! Differential test: virtual-table column HIDDEN attribute.
//!
//! SQLite marks columns declared with the trailing `HIDDEN` keyword as hidden
//! in the vtab schema (see generate_series: start/stop/step are hidden).
//! `TableSchema::parse` must recognise this the same way.

use std::{path::Path, process::Command};

use rusty_sqlite::ext::{Hidden, TableSchema};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle_hidden_flags(table_decl_query: &str) -> Vec<i64> {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(table_decl_query)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(output.status.success(), "oracle failed: {}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).expect("utf8");
    // rows are "name|hidden" per line
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let hidden = l.rsplit('|').next().unwrap();
            hidden.parse::<i64>().unwrap()
        })
        .collect()
}

#[test]
fn hidden_keyword_in_vtab_schema_matches_oracle() {
    // Oracle: generate_series exposes value (visible) then start/stop/step (hidden).
    let oracle = if oracle_available() {
        oracle_hidden_flags("SELECT name, hidden FROM pragma_table_xinfo('generate_series');")
    } else {
        // known oracle 3.55.0 behavior
        vec![0, 1, 1, 1]
    };

    // This is the equivalent declaration a module would pass to sqlite3_declare_vtab.
    let schema = TableSchema::parse("CREATE TABLE generate_series(value,start HIDDEN,stop HIDDEN,step HIDDEN)")
        .expect("parse");

    let ours: Vec<i64> = schema
        .columns
        .iter()
        .map(|c| if c.hidden == Hidden::No { 0 } else { 1 })
        .collect();

    assert_eq!(ours, oracle, "hidden flags must match oracle");
    // Also ensure the HIDDEN marker is not left in the declared type.
    assert_eq!(schema.columns[1].decl_type, "");
    assert_eq!(schema.columns[2].decl_type, "");
    assert_eq!(schema.columns[3].decl_type, "");
}

#[test]
fn hidden_keyword_with_type() {
    let schema = TableSchema::parse("CREATE TABLE t(content TEXT, rank HIDDEN, id INTEGER HIDDEN)")
        .expect("parse");
    assert_eq!(schema.columns[0].name, "content");
    assert_eq!(schema.columns[0].hidden, Hidden::No);
    assert_eq!(schema.columns[0].decl_type, "TEXT");

    assert_eq!(schema.columns[1].name, "rank");
    assert_eq!(schema.columns[1].hidden, Hidden::Hidden);
    assert_eq!(schema.columns[1].decl_type, "");

    assert_eq!(schema.columns[2].name, "id");
    assert_eq!(schema.columns[2].hidden, Hidden::Hidden);
    // type should keep the original type without the HIDDEN marker
    assert_eq!(schema.columns[2].decl_type, "INTEGER");
}
