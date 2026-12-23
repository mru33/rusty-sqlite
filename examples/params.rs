//! Binds statement parameters, both positional (`?`) and named (`:name`).
//!
//! Run with `cargo run --example params`.
//!
//! `execute_with_params` substitutes each parameter with its bound value
//! before the statement runs; unbound parameters evaluate to NULL. Positional
//! values are pushed in order, named values are bound with their sigil.

use std::path::Path;

use rusty_sqlite::{
    exec::{
        executor::{execute, execute_with_params},
        params::Params,
    },
    storage::{pager::Pager, record::Value},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("rusty-sqlite-params-{}.db", std::process::id()));
    let outcome = run(&path);
    cleanup(&path);
    outcome
}

fn run(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut pager = Pager::open_or_create(path)?;
    execute(
        &mut pager,
        "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, qty INTEGER)",
    )?;

    let mut named = Params::new();
    named.bind(":name", Value::Text("pen".to_owned()));
    named.bind(":qty", Value::Integer(4));
    execute_with_params(
        &mut pager,
        "INSERT INTO items(name, qty) VALUES (:name, :qty)",
        &named,
    )?;

    let mut positional = Params::new();
    positional.push(Value::Text("ink".to_owned()));
    positional.push(Value::Integer(2));
    execute_with_params(
        &mut pager,
        "INSERT INTO items(name, qty) VALUES (?, ?)",
        &positional,
    )?;

    let mut filter = Params::new();
    filter.push(Value::Integer(3));
    let result = execute_with_params(
        &mut pager,
        "SELECT id, name, qty FROM items WHERE qty >= ? ORDER BY id",
        &filter,
    )?;
    for row in &result.rows {
        println!("{row:?}");
    }
    Ok(())
}

fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(sidecar);
    }
}
