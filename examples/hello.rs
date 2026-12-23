//! Opens (or creates) a database, creates a table, inserts rows, reads them
//! back and prints them.
//!
//! Run with `cargo run --example hello`.
//!
//! Every statement outside an explicit transaction commits on success, and
//! dropping the pager releases the file lock: `drop(pager)` stands for closing
//! a connection. The database lives in the system temp directory and is
//! deleted on the way out.

use std::path::Path;

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("rusty-sqlite-hello-{}.db", std::process::id()));
    let outcome = run(&path);
    cleanup(&path);
    outcome
}

fn run(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut pager = Pager::open_or_create(path)?;
    executor::execute(
        &mut pager,
        "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    )?;
    executor::execute(
        &mut pager,
        "INSERT INTO people(name) VALUES ('Ada'), ('Grace'), ('Linus')",
    )?;

    let result = executor::execute(&mut pager, "SELECT id, name FROM people ORDER BY id")?;
    println!("{}", result.columns.join(" | "));
    for row in &result.rows {
        println!("{row:?}");
    }

    // Dropping the pager releases the lock; everything above already committed.
    drop(pager);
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
