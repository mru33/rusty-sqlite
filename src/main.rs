use std::{
    io::{BufRead, IsTerminal, Write},
    process::ExitCode,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value, schema},
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [path] => repl(path),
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

/// Opens read-write when possible, creating the database if it is missing,
/// and falls back to read-only for files we may not write.
fn open_database(path: &str) -> rusty_sqlite::Result<Pager> {
    Pager::open_or_create(path).or_else(|_| Pager::open(path))
}

fn run_query(path: &str, sql: &str) -> rusty_sqlite::Result<()> {
    let mut pager = open_database(path)?;
    run_statement(&mut pager, sql, false)
}

fn run_statement(pager: &mut Pager, sql: &str, headers: bool) -> rusty_sqlite::Result<()> {
    let result = executor::execute(pager, sql)?;
    if headers && !result.columns.is_empty() {
        println!("{}", result.columns.join("|"));
    }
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

/// Reads SQL (and dot-commands) from standard input until EOF.
fn repl(path: &str) -> rusty_sqlite::Result<()> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut input = stdin.lock();

    let mut pager = open_database(path)?;
    let mut buffer = String::new();
    let mut headers = false;

    loop {
        if interactive {
            let prompt = if buffer.trim().is_empty() {
                "rusty> "
            } else {
                "   ...> "
            };
            print!("{prompt}");
            let _ = std::io::stdout().flush();
        }

        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();

        if buffer.trim().is_empty() && trimmed.starts_with('.') {
            if dot_command(trimmed, &mut pager, &mut headers)? == DotResult::Quit {
                return Ok(());
            }
            continue;
        }

        buffer.push_str(&line);
        if trimmed.ends_with(';') {
            let sql = buffer.trim().to_owned();
            buffer.clear();
            if let Err(err) = run_statement(&mut pager, &sql, headers) {
                eprintln!("error: {err}");
            }
        }
    }

    let sql = buffer.trim().to_owned();
    if !sql.is_empty() {
        run_statement(&mut pager, &sql, headers)?;
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum DotResult {
    Continue,
    Quit,
}

fn dot_command(
    line: &str,
    pager: &mut Pager,
    headers: &mut bool,
) -> rusty_sqlite::Result<DotResult> {
    let mut parts = line.split_whitespace();
    let command = parts.next().unwrap_or("");
    let argument = parts.next();

    match command {
        ".quit" | ".exit" => return Ok(DotResult::Quit),
        ".help" => {
            println!(".headers on|off   show column names");
            println!(".indexes [table]  list indexes");
            println!(".schema [name]    show the schema SQL");
            println!(".tables           list tables");
            println!(".quit             exit");
        }
        ".tables" => {
            for entry in schema::load(pager)? {
                if entry.kind == "table" && !entry.name.starts_with("sqlite_") {
                    println!("{}", entry.name);
                }
            }
        }
        ".indexes" => {
            for entry in schema::load(pager)? {
                if entry.kind == "index"
                    && argument.is_none_or(|table| entry.table_name.eq_ignore_ascii_case(table))
                {
                    println!("{}", entry.name);
                }
            }
        }
        ".schema" => {
            for entry in schema::load(pager)? {
                let matches = argument.is_none_or(|name| {
                    entry.name.eq_ignore_ascii_case(name)
                        || entry.table_name.eq_ignore_ascii_case(name)
                });
                if matches && let Some(sql) = entry.sql {
                    println!("{sql};");
                }
            }
        }
        ".headers" => match argument {
            Some("on") => *headers = true,
            Some("off") => *headers = false,
            _ => eprintln!("usage: .headers on|off"),
        },
        other => eprintln!("unknown command: {other}"),
    }
    Ok(DotResult::Continue)
}
