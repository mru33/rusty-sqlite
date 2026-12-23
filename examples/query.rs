//! Runs a grouped query with `WHERE`, `GROUP BY` and `ORDER BY`, then prints
//! the result as an aligned table.
//!
//! Run with `cargo run --example query`.
//!
//! `QueryResult` carries the output column names and the rows of `Value`s, so
//! a helper can turn the values into text and size each column.

use std::path::Path;

use rusty_sqlite::{
    exec::executor::{QueryResult, execute},
    storage::{pager::Pager, record::Value},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("rusty-sqlite-query-{}.db", std::process::id()));
    let outcome = run(&path);
    cleanup(&path);
    outcome
}

fn run(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut pager = Pager::open_or_create(path)?;
    execute(
        &mut pager,
        "CREATE TABLE sales(id INTEGER PRIMARY KEY, region TEXT, kind TEXT, amount REAL)",
    )?;
    execute(
        &mut pager,
        "INSERT INTO sales(region, kind, amount) VALUES
            ('north', 'book', 12.5), ('north', 'pen', 3.0), ('south', 'book', 20.0),
            ('south', 'pen', 8.0), ('north', 'book', 7.5), ('south', 'book', 4.0)",
    )?;

    let result = execute(
        &mut pager,
        "SELECT region, kind, count(*) AS n, sum(amount) AS total
         FROM sales WHERE amount >= 4
         GROUP BY region, kind
         ORDER BY region, total DESC",
    )?;
    print_table(&result);
    Ok(())
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => format!("{number:.2}"),
        Value::Text(text) => text.clone(),
        Value::Blob(bytes) => {
            let len = bytes.len();
            format!("<{len} bytes>")
        }
    }
}

fn print_table(result: &QueryResult) {
    let mut table = vec![result.columns.clone()];
    table.extend(result.rows.iter().map(|row| row.iter().map(cell).collect()));
    let mut widths = vec![0; result.columns.len()];
    for row in &table {
        for (width, text) in widths.iter_mut().zip(row) {
            *width = (*width).max(text.chars().count());
        }
    }
    for row in &table {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(text, width)| format!("{text:<width$}"))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
}

fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(sidecar);
    }
}
