use std::{
    fmt::Write as _,
    fs::File,
    io::{BufRead, BufReader, IsTerminal, Write},
    process::ExitCode,
};

use rusty_sqlite::{
    exec::executor,
    sql::lexer::{Keyword, Punct, TokenKind},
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
    let settings = Settings::default();
    for result in executor::execute_all(&mut pager, sql)? {
        print_result(&result, &settings);
    }
    Ok(())
}

fn run_statement(pager: &mut Pager, sql: &str, settings: &Settings) -> rusty_sqlite::Result<()> {
    for result in executor::execute_all(pager, sql)? {
        print_result(&result, settings);
    }
    Ok(())
}

/// Session state shared by the REPL, dot-commands and `.read` files.
struct Settings {
    /// `None` means the mode's default (headers on for column mode).
    headers: Option<bool>,
    mode: Mode,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            headers: None,
            mode: Mode::List,
        }
    }
}

/// Output formats supported by `.mode`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Csv,
    Column,
    Tabs,
    Quote,
}

impl Mode {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "list" => Some(Self::List),
            "csv" => Some(Self::Csv),
            "column" => Some(Self::Column),
            "tabs" => Some(Self::Tabs),
            "quote" => Some(Self::Quote),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Csv => "csv",
            Self::Column => "column",
            Self::Tabs => "tabs",
            Self::Quote => "quote",
        }
    }

    fn separator(self) -> char {
        match self {
            Self::Csv | Self::Quote => ',',
            Self::Tabs => '\t',
            Self::List | Self::Column => '|',
        }
    }
}

fn print_result(result: &executor::QueryResult, settings: &Settings) {
    // Column mode shows headers unless told otherwise; the others hide
    // them by default.
    let show_headers = !result.columns.is_empty()
        && match settings.headers {
            Some(value) => value,
            None => settings.mode == Mode::Column,
        };
    match settings.mode {
        Mode::List | Mode::Tabs => {
            let separator = settings.mode.separator();
            if show_headers {
                println!("{}", result.columns.join(&separator.to_string()));
            }
            for row in &result.rows {
                let cells: Vec<String> = row.iter().map(Value::to_cli_string).collect();
                println!("{}", cells.join(&separator.to_string()));
            }
        }
        Mode::Csv => {
            if show_headers {
                print_csv_row(
                    &result
                        .columns
                        .iter()
                        .map(|c| csv_text(c))
                        .collect::<Vec<_>>(),
                );
            }
            for row in &result.rows {
                let cells: Vec<String> = row
                    .iter()
                    .map(|value| match value {
                        Value::Null => String::new(),
                        other => csv_text(&other.to_cli_string()),
                    })
                    .collect();
                print_csv_row(&cells);
            }
        }
        Mode::Quote => {
            if show_headers {
                let cells: Vec<String> = result.columns.iter().map(|c| quote_text(c)).collect();
                println!("{}", cells.join(","));
            }
            for row in &result.rows {
                let cells: Vec<String> = row.iter().map(quote_value).collect();
                println!("{}", cells.join(","));
            }
        }
        Mode::Column => print_columns(result, show_headers),
    }
}

fn print_csv_row(cells: &[String]) {
    println!("{}\r", cells.join(","));
}

/// Quotes a field the way sqlite3's CSV mode does: RFC 4180 quoting, plus
/// quoting for empty strings and fields with leading or trailing spaces.
fn csv_text(text: &str) -> String {
    let needs_quotes = text.is_empty()
        || text.starts_with(' ')
        || text.ends_with(' ')
        || text.contains(['"', ',', '\n', '\r']);
    if needs_quotes {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn quote_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Integer(_) | Value::Real(_) => value.to_cli_string(),
        Value::Text(text) => quote_text(text),
        Value::Blob(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                let _ = write!(hex, "{byte:02x}");
            }
            format!("x'{hex}'")
        }
    }
}

fn print_columns(result: &executor::QueryResult, headers: bool) {
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut numeric: Vec<Vec<bool>> = Vec::new();
    if headers && !result.columns.is_empty() {
        table.push(result.columns.clone());
        numeric.push(vec![false; result.columns.len()]);
    }
    for row in &result.rows {
        table.push(row.iter().map(Value::to_cli_string).collect());
        numeric.push(
            row.iter()
                .map(|value| matches!(value, Value::Integer(_) | Value::Real(_)))
                .collect(),
        );
    }

    let columns = table.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0; columns];
    for row in &table {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(display_width(cell));
        }
    }

    for (row_index, row) in table.iter().enumerate() {
        let is_header = headers && row_index == 0;
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let width = widths[index];
                if is_header {
                    center(cell, width)
                } else if numeric[row_index][index] {
                    pad_left(cell, width)
                } else {
                    pad_right(cell, width)
                }
            })
            .collect();
        println!("{}", cells.join("  ").trim_end());
        if is_header {
            let dashes: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
            println!("{}", dashes.join("  "));
        }
    }
}

fn display_width(text: &str) -> usize {
    text.chars().count()
}

fn center(text: &str, width: usize) -> String {
    let padding = width.saturating_sub(display_width(text));
    let left = padding / 2;
    format!("{}{}{}", " ".repeat(left), text, " ".repeat(padding - left))
}

fn pad_left(text: &str, width: usize) -> String {
    format!(
        "{}{text}",
        " ".repeat(width.saturating_sub(display_width(text)))
    )
}

fn pad_right(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(display_width(text)))
    )
}

#[derive(PartialEq, Eq)]
enum DotResult {
    Continue,
    Quit,
    Read(String),
}

/// Maximum `.read` nesting depth.
const MAX_INPUT_DEPTH: usize = 25;

/// Whether the buffered SQL holds at least one non-comment token.
fn has_sql(sql: &str) -> bool {
    match rusty_sqlite::sql::lexer::tokenize(sql) {
        Ok(tokens) => tokens
            .iter()
            .any(|token| !matches!(token.kind, TokenKind::Eof)),
        Err(_) => true,
    }
}

/// Whether the buffer ends at a statement boundary: a semicolon outside
/// strings and comments, with no trigger body left open.
fn sql_complete(sql: &str) -> bool {
    let Ok(tokens) = rusty_sqlite::sql::lexer::tokenize(sql) else {
        // An unterminated string or comment: wait for more input.
        return false;
    };
    let significant: Vec<&TokenKind> = tokens
        .iter()
        .map(|token| &token.kind)
        .filter(|kind| !matches!(kind, TokenKind::Eof))
        .collect();
    let Some(last) = significant.last() else {
        return false;
    };
    if !matches!(last, TokenKind::Punct(Punct::Semicolon)) {
        return false;
    }

    // Trigger bodies contain semicolons: wait for the matching END.
    let upper = sql.trim_start().to_ascii_uppercase();
    if upper.starts_with("CREATE TRIGGER")
        || upper.starts_with("CREATE TEMP TRIGGER")
        || upper.starts_with("CREATE TEMPORARY TRIGGER")
    {
        let mut depth = 0i32;
        for kind in significant {
            match kind {
                TokenKind::Keyword(Keyword::Begin) => depth += 1,
                TokenKind::Keyword(Keyword::End) => depth -= 1,
                _ => {}
            }
        }
        return depth <= 0;
    }
    true
}

/// Reads SQL (and dot-commands) until EOF, returning whether to quit and
/// how many errors were reported. `.read` files recurse through the same
/// loop.
fn run_input<R: BufRead>(
    input: &mut R,
    pager: &mut Pager,
    settings: &mut Settings,
    interactive: bool,
    depth: usize,
) -> rusty_sqlite::Result<(DotResult, usize)> {
    let mut buffer = String::new();
    let mut errors = 0;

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
            match dot_command(trimmed, pager, settings) {
                Ok(DotResult::Quit) => return Ok((DotResult::Quit, errors)),
                Ok(DotResult::Read(path)) => match read_file(&path, pager, settings, depth + 1) {
                    Ok((_, nested_errors)) => errors += nested_errors,
                    Err(err) => {
                        eprintln!("error: {err}");
                        errors += 1;
                    }
                },
                Ok(DotResult::Continue) => {}
                Err(err) => {
                    eprintln!("error: {err}");
                    errors += 1;
                }
            }
            continue;
        }

        buffer.push_str(&line);
        if sql_complete(&buffer) {
            let sql = std::mem::take(&mut buffer);
            if let Err(err) = run_statement(pager, &sql, settings) {
                eprintln!("error: {err}");
                errors += 1;
            }
        }
    }

    let sql = buffer.trim().to_owned();
    if !sql.is_empty()
        && has_sql(&sql)
        && let Err(err) = run_statement(pager, &sql, settings)
    {
        eprintln!("error: {err}");
        errors += 1;
    }
    Ok((DotResult::Continue, errors))
}

/// Executes a `.read` file in the current session. `.quit` inside a file
/// only stops that file.
fn read_file(
    path: &str,
    pager: &mut Pager,
    settings: &mut Settings,
    depth: usize,
) -> rusty_sqlite::Result<(DotResult, usize)> {
    if depth > MAX_INPUT_DEPTH {
        return Err(rusty_sqlite::Error::Message(format!(
            "input nesting limit ({MAX_INPUT_DEPTH}) reached; check recursion"
        )));
    }
    if path.is_empty() {
        eprintln!("usage: .read FILE");
        return Ok((DotResult::Continue, 1));
    }
    match File::open(path) {
        Ok(file) => {
            let mut reader = BufReader::new(file);
            let (_result, errors) = run_input(&mut reader, pager, settings, false, depth)?;
            Ok((DotResult::Continue, errors))
        }
        Err(err) => {
            eprintln!("Error: cannot open \"{path}\": {err}");
            Ok((DotResult::Continue, 1))
        }
    }
}

/// The interactive loop over standard input.
fn repl(path: &str) -> rusty_sqlite::Result<()> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut input = stdin.lock();

    let mut pager = open_database(path)?;
    let mut settings = Settings::default();
    let (_, errors) = run_input(&mut input, &mut pager, &mut settings, interactive, 0)?;
    if errors > 0 && !interactive {
        return Err(rusty_sqlite::Error::Message(format!(
            "{errors} error(s) in input"
        )));
    }
    Ok(())
}

fn dot_command(
    line: &str,
    pager: &mut Pager,
    settings: &mut Settings,
) -> rusty_sqlite::Result<DotResult> {
    let mut parts = line.split_whitespace();
    let command = parts.next().unwrap_or("");
    let argument = parts.next();

    match command {
        ".quit" | ".exit" => return Ok(DotResult::Quit),
        ".help" => {
            println!(".dump [table]     render the database as SQL");
            println!(".headers on|off   show column names");
            println!(".indexes [table]  list indexes");
            println!(".mode MODE        output format: list, csv, column, tabs, quote");
            println!(".read FILE        execute SQL and dot-commands from FILE");
            println!(".schema [name]    show the schema SQL");
            println!(".tables           list tables");
            println!(".quit             exit");
        }
        ".tables" => {
            let pattern = argument.unwrap_or("%");
            let names: Vec<String> = schema::load(pager)?
                .into_iter()
                .filter(|entry| matches!(entry.kind.as_str(), "table" | "view"))
                .filter(|entry| !entry.name.starts_with("sqlite_"))
                .map(|entry| entry.name)
                .filter(|name| matches_pattern(name, pattern))
                .collect();
            print_columnized(&names);
        }
        ".indexes" => {
            let pattern = argument.unwrap_or("%");
            for entry in schema::load(pager)? {
                if entry.kind == "index"
                    && !entry.name.starts_with("sqlite_")
                    && matches_pattern(&entry.name, pattern)
                {
                    println!("{}", entry.name);
                }
            }
        }
        ".schema" => {
            let pattern = argument.unwrap_or("%");
            for entry in schema::load(pager)? {
                let matches = matches_pattern(&entry.name, pattern)
                    || matches_pattern(&entry.table_name, pattern);
                if matches && let Some(sql) = entry.sql {
                    println!("{sql};");
                }
            }
        }
        ".mode" => match argument {
            Some(name) => match Mode::parse(name) {
                Some(mode) => settings.mode = mode,
                None => eprintln!("unknown mode: {name} (use list, csv, column, tabs or quote)"),
            },
            None => println!(".mode {}", settings.mode.name()),
        },
        ".headers" => match argument.map(str::to_ascii_lowercase).as_deref() {
            Some("on" | "yes" | "true" | "1" | "always") => settings.headers = Some(true),
            Some("off" | "no" | "false" | "0") => settings.headers = Some(false),
            _ => eprintln!("usage: .headers on|off"),
        },
        ".read" => {
            let target = line.strip_prefix(".read").unwrap_or("").trim();
            let target = target
                .strip_prefix('"')
                .and_then(|target| target.strip_suffix('"'))
                .unwrap_or(target);
            return Ok(DotResult::Read(target.to_owned()));
        }
        ".dump" => dump(pager, argument)?,
        other => eprintln!("unknown command: {other}"),
    }
    Ok(DotResult::Continue)
}

/// Writes the database as SQL: schema, table contents, then views, triggers
/// and indexes (matching sqlite3's `.dump` ordering).
fn dump(pager: &mut Pager, table: Option<&str>) -> rusty_sqlite::Result<()> {
    let entries = schema::load(pager)?;
    println!("PRAGMA foreign_keys=OFF;");
    println!("BEGIN TRANSACTION;");

    if let Some(name) = table {
        for entry in &entries {
            if entry.kind == "table"
                && entry.name.eq_ignore_ascii_case(name)
                && !entry.name.starts_with("sqlite_")
            {
                dump_table(pager, entry)?;
            }
        }
    } else {
        for entry in &entries {
            if entry.kind == "table" && !entry.name.starts_with("sqlite_") {
                dump_table(pager, entry)?;
            }
        }
        for kind in ["view", "trigger", "index"] {
            for entry in &entries {
                if entry.kind == kind
                    && let Some(sql) = &entry.sql
                {
                    println!("{sql};");
                }
            }
        }
        if entries.iter().any(|entry| entry.name == "sqlite_sequence") {
            dump_sequence(pager);
        }
    }

    println!("COMMIT;");
    Ok(())
}

fn dump_table(pager: &mut Pager, entry: &schema::SchemaEntry) -> rusty_sqlite::Result<()> {
    if let Some(sql) = &entry.sql {
        println!("{sql};");
    }
    let name = quote_identifier(&entry.name);
    let result = executor::execute(pager, &format!("SELECT * FROM {name}"))?;
    for row in result.rows {
        let values: Vec<String> = row.iter().map(quote_value).collect();
        println!("INSERT INTO {name} VALUES({});", values.join(","));
    }
    Ok(())
}

/// Dumps the `sqlite_sequence` bookkeeping table used by AUTOINCREMENT.
fn dump_sequence(pager: &mut Pager) {
    if let Ok(result) = executor::execute(pager, "SELECT name, seq FROM sqlite_sequence") {
        println!("PRAGMA writable_schema=ON;");
        println!("CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);");
        println!("DELETE FROM sqlite_sequence;");
        for row in result.rows {
            let values: Vec<String> = row.iter().map(quote_value).collect();
            println!("INSERT INTO sqlite_sequence VALUES({});", values.join(","));
        }
        println!("PRAGMA writable_schema=OFF;");
    }
}

/// Quotes an identifier only when it is not a plain name.
fn quote_identifier(name: &str) -> String {
    let simple = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !is_keyword(name);
    if simple {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn is_keyword(name: &str) -> bool {
    matches!(
        rusty_sqlite::sql::lexer::tokenize(name),
        Ok(tokens) if matches!(tokens.first().map(|token| &token.kind), Some(TokenKind::Keyword(_)))
    )
}

/// SQLite `LIKE` matching (`%` and `_`, ASCII case-insensitive).
fn matches_pattern(name: &str, pattern: &str) -> bool {
    fn helper(name: &[u8], pattern: &[u8]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some((b'%', rest)) => (0..=name.len()).any(|skip| helper(&name[skip..], rest)),
            Some((b'_', rest)) => !name.is_empty() && helper(&name[1..], rest),
            Some((expected, rest)) => {
                name.first()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
                    && helper(&name[1..], rest)
            }
        }
    }
    helper(name.as_bytes(), pattern.as_bytes())
}

/// Prints names in padded columns.
fn print_columnized(names: &[String]) {
    if names.is_empty() {
        return;
    }
    let width = names.iter().map(String::len).max().unwrap_or(0) + 2;
    let per_line = (80 / width).max(1);
    for chunk in names.chunks(per_line) {
        let mut line = String::new();
        for name in chunk {
            let _ = write!(line, "{name:<width$}");
        }
        println!("{}", line.trim_end());
    }
}
