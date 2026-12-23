//! Groups writes into explicit transactions and shows what survives.
//!
//! Run with `cargo run --example transactions`.
//!
//! The first transaction inserts two rows, rolls back a savepoint (dropping
//! the row inserted after it) and commits. The second inserts a row and rolls
//! the whole transaction back. The final `SELECT` prints the remaining rows.

use std::path::Path;

use rusty_sqlite::{exec::executor::execute, storage::pager::Pager};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!(
        "rusty-sqlite-transactions-{}.db",
        std::process::id()
    ));
    let outcome = run(&path);
    cleanup(&path);
    outcome
}

fn run(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut pager = Pager::open_or_create(path)?;
    execute(
        &mut pager,
        "CREATE TABLE ledger(id INTEGER PRIMARY KEY, memo TEXT)",
    )?;

    execute(&mut pager, "BEGIN")?;
    execute(&mut pager, "INSERT INTO ledger(memo) VALUES ('opening')")?;
    execute(&mut pager, "SAVEPOINT draft")?;
    execute(
        &mut pager,
        "INSERT INTO ledger(memo) VALUES ('dropped by savepoint')",
    )?;
    execute(&mut pager, "ROLLBACK TO draft")?;
    execute(&mut pager, "RELEASE draft")?;
    execute(&mut pager, "INSERT INTO ledger(memo) VALUES ('closing')")?;
    execute(&mut pager, "COMMIT")?;

    execute(&mut pager, "BEGIN")?;
    execute(
        &mut pager,
        "INSERT INTO ledger(memo) VALUES ('dropped by rollback')",
    )?;
    execute(&mut pager, "ROLLBACK")?;

    let result = execute(&mut pager, "SELECT id, memo FROM ledger ORDER BY id")?;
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
