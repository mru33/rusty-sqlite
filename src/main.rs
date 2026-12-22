use std::process::ExitCode;

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value, schema},
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [path] => list_tables(path),
        [path, sql] => run_query(path, sql),
        _ => {
            eprintln!("usage: rusty-sqlite <database.db> [SQL]");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn list_tables(path: &str) -> rusty_sqlite::Result<()> {
    let mut pager = Pager::open(path)?;
    for entry in schema::load(&mut pager)? {
        if entry.kind == "table" && !entry.name.starts_with("sqlite_") {
            println!("{}", entry.name);
        }
    }
    Ok(())
}

fn run_query(path: &str, sql: &str) -> rusty_sqlite::Result<()> {
    // The executor does not report whether a statement writes yet, so the
    // CLI picks the pager mode from the leading keyword.
    let writes = sql
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .is_some_and(|word| {
            matches!(
                word.to_ascii_uppercase().as_str(),
                "INSERT"
                    | "UPDATE"
                    | "DELETE"
                    | "CREATE"
                    | "DROP"
                    | "ALTER"
                    | "REPLACE"
                    | "BEGIN"
                    | "COMMIT"
                    | "ROLLBACK"
                    | "SAVEPOINT"
                    | "RELEASE"
            )
        });
    let mut pager = if writes {
        Pager::open_rw(path)?
    } else {
        Pager::open(path)?
    };
    let result = executor::execute(&mut pager, sql)?;
    for row in result.rows {
        println!("{}", render_row(&row));
    }
    Ok(())
}

fn render_row(values: &[Value]) -> String {
    values
        .iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}
