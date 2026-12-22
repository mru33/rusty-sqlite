use std::{
    cell::RefCell,
    fmt::Write as _,
    fs::File,
    io::{BufRead, BufReader, BufWriter, IsTerminal, Write},
    process::ExitCode,
};

use rusty_sqlite::{
    exec::executor,
    sql::lexer::{Keyword, Punct, TokenKind},
    storage::{pager::Pager, record::Value, schema},
};

const USAGE: &str = "usage: rusty-sqlite [options] <database.db> [SQL or .command]...";

thread_local! {
    /// Buffered standard output, shared by query results and dot-commands.
    static STDOUT: RefCell<BufWriter<std::io::Stdout>> =
        RefCell::new(BufWriter::new(std::io::stdout()));
}

/// Writes to buffered stdout, ignoring a closed pipe (`... | head`).
fn write_stdout(bytes: &[u8]) {
    STDOUT.with(|out| {
        let result = out.borrow_mut().write_all(bytes);
        if let Err(err) = result
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            eprintln!("error writing output: {err}");
        }
    });
}

/// Flushes buffered stdout, ignoring a closed pipe.
fn flush_stdout() {
    STDOUT.with(|out| {
        let result = out.borrow_mut().flush();
        if let Err(err) = result
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            eprintln!("error writing output: {err}");
        }
    });
}

/// Writes a formatted line to buffered stdout, like `println!`.
macro_rules! outln {
    ($($arg:tt)*) => {{
        let mut line = format!($($arg)*);
        line.push('\n');
        write_stdout(line.as_bytes());
    }};
}

fn main() -> ExitCode {
    let mut options_done = false;
    let mut args = Vec::new();
    for arg in std::env::args().skip(1) {
        if !options_done {
            match arg.as_str() {
                "--" => {
                    options_done = true;
                    continue;
                }
                "-h" | "--help" => {
                    print_usage();
                    flush_stdout();
                    return ExitCode::SUCCESS;
                }
                "-V" | "--version" => {
                    outln!("rusty-sqlite {}", env!("CARGO_PKG_VERSION"));
                    flush_stdout();
                    return ExitCode::SUCCESS;
                }
                _ => {}
            }
        }
        args.push(arg);
    }

    let Some((path, commands)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    // The pager is file-backed, so an in-memory database would silently
    // become a file named ":memory:"; refuse it instead.
    if path == ":memory:" {
        eprintln!("error: in-memory databases (:memory:) are not supported yet");
        return ExitCode::FAILURE;
    }
    let result = if commands.is_empty() {
        repl(path)
    } else {
        run_commands(path, commands)
    };
    flush_stdout();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Prints the command-line help.
fn print_usage() {
    outln!("{USAGE}");
    outln!("");
    outln!("options:");
    outln!("  -h, --help      show this help and exit");
    outln!("  -V, --version   show the version and exit");
    outln!("  --              end option parsing (the next argument is the database)");
}

/// Opens read-write when possible, creating the database if it is missing,
/// and falls back to read-only for files we may not write.
fn open_database(path: &str) -> rusty_sqlite::Result<Pager> {
    Pager::open_or_create(path).or_else(|_| Pager::open(path))
}

/// Runs command-line arguments in order: each is a dot-command or a chunk
/// of SQL, sharing one session (`rusty-sqlite db ".dump"`, `db "SQL1" "SQL2"`).
fn run_commands(path: &str, commands: &[String]) -> rusty_sqlite::Result<()> {
    let mut pager = open_database(path)?;
    let mut settings = Settings::default();
    let mut errors = 0usize;
    for command in commands {
        if command.starts_with('.') {
            match dot_command(command, &mut pager, &mut settings) {
                Ok(DotResult::Quit) => break,
                Ok(DotResult::Read(target)) => {
                    match read_file(&target, &mut pager, &mut settings, 1) {
                        Ok((_, nested)) => errors += nested,
                        Err(err) => {
                            eprintln!("error: {err}");
                            errors += 1;
                        }
                    }
                }
                Ok(DotResult::Continue) => {}
                Err(err) => {
                    eprintln!("error: {err}");
                    errors += 1;
                }
            }
        } else if let Err(err) = run_statement(&mut pager, command, &settings) {
            eprintln!("error: {err}");
            errors += 1;
        }
        if errors > 0 {
            break;
        }
    }
    if errors > 0 {
        return Err(rusty_sqlite::Error::Message(format!(
            "{errors} error(s) in input"
        )));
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
        Mode::List => print_list(result, show_headers),
        Mode::Tabs => print_delimited(result, show_headers, b'\t', b"\n"),
        Mode::Csv => print_delimited(result, show_headers, b',', b"\r\n"),
        Mode::Quote => print_quote(result, show_headers),
        Mode::Column => print_columns(result, show_headers),
    }
}

/// List mode: raw text is written, but control characters become caret
/// notation (`^A`) and blobs keep their bytes (no lossy UTF-8).
fn print_list(result: &executor::QueryResult, show_headers: bool) {
    let mut out = Vec::new();
    if show_headers {
        for (index, column) in result.columns.iter().enumerate() {
            if index > 0 {
                out.push(b'|');
            }
            out.extend_from_slice(column.as_bytes());
        }
        out.push(b'\n');
    }
    for row in &result.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.push(b'|');
            }
            match value {
                Value::Null => {}
                Value::Integer(_) | Value::Real(_) => {
                    out.extend_from_slice(value.to_cli_string().as_bytes());
                }
                Value::Text(text) => out.extend_from_slice(&escape_control(text.as_bytes())),
                Value::Blob(bytes) => out.extend_from_slice(&escape_control(bytes)),
            }
        }
        out.push(b'\n');
    }
    write_stdout(&out);
}

/// Escapes control bytes the way the shell does: caret notation, but tabs,
/// newlines and CRLF are left alone.
fn escape_control(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let keep = byte > 0x1f
            || byte == b'\t'
            || byte == b'\n'
            || (byte == b'\r' && bytes.get(index + 1) == Some(&b'\n'));
        if keep {
            out.push(byte);
        } else {
            out.push(b'^');
            out.push(0x40 + byte);
        }
        index += 1;
    }
    out
}

/// CSV and tabs modes: RFC 4180 quoting with the shell's extended rules,
/// using the mode's separator and row terminator.
fn print_delimited(
    result: &executor::QueryResult,
    show_headers: bool,
    separator: u8,
    row_separator: &[u8],
) {
    let mut out = Vec::new();
    if show_headers {
        for (index, column) in result.columns.iter().enumerate() {
            if index > 0 {
                out.push(separator);
            }
            csv_field(&mut out, column.as_bytes(), true, separator);
        }
        out.extend_from_slice(row_separator);
    }
    for row in &result.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.push(separator);
            }
            match value {
                Value::Null => {}
                Value::Integer(_) | Value::Real(_) => {
                    csv_field(&mut out, value.to_cli_string().as_bytes(), false, separator);
                }
                Value::Text(text) => csv_field(&mut out, text.as_bytes(), true, separator),
                Value::Blob(bytes) => csv_field(&mut out, bytes, false, separator),
            }
        }
        out.extend_from_slice(row_separator);
    }
    write_stdout(&out);
}

/// Whether a byte forces CSV quoting: controls, space, quotes, DEL and any
/// non-ASCII byte (the shell's `qrfCsvQuote` table).
fn csv_needs_quote(byte: u8) -> bool {
    byte <= 0x20 || byte == b'"' || byte == b'\'' || byte == 0x7f || byte >= 0x80
}

fn csv_field(out: &mut Vec<u8>, bytes: &[u8], quote_empty: bool, separator: u8) {
    let needs = (quote_empty && bytes.is_empty())
        || bytes.iter().any(|byte| csv_needs_quote(*byte))
        || bytes.contains(&separator);
    if needs {
        out.push(b'"');
        for byte in bytes {
            if *byte == b'"' {
                out.push(b'"');
            }
            out.push(*byte);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(bytes);
    }
}

/// Quote mode: values rendered as SQL, using `%#Q` quoting for text.
fn print_quote(result: &executor::QueryResult, show_headers: bool) {
    let mut out = String::new();
    if show_headers {
        let cells: Vec<String> = result
            .columns
            .iter()
            .map(|column| quote_text(column))
            .collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    for row in &result.rows {
        let cells: Vec<String> = row.iter().map(quote_value).collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    write_stdout(out.as_bytes());
}

/// SQL quoting like `%#Q`: control characters switch to `unistr('...')`
/// with doubled backslashes and `\u00XX` escapes; otherwise only single
/// quotes are doubled.
fn quote_text(text: &str) -> String {
    if text.chars().any(|c| u32::from(c) <= 0x1f) {
        let mut out = String::from("unistr('");
        for c in text.chars() {
            match c {
                '\'' => out.push_str("''"),
                '\\' => out.push_str("\\\\"),
                c if u32::from(c) <= 0x1f => {
                    let _ = write!(out, "\\u{:04x}", u32::from(c));
                }
                c => out.push(c),
            }
        }
        out.push_str("')");
        out
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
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

/// One rendered cell for column mode: its physical lines (tabs expanded),
/// each line's display width, and whether it came from a numeric value.
struct Cell {
    lines: Vec<String>,
    widths: Vec<usize>,
    numeric: bool,
}

fn make_cell(value: &Value) -> Cell {
    let text = value.to_cli_string();
    let lines: Vec<String> = split_lines(&text)
        .iter()
        .map(|line| expand_tabs(line))
        .collect();
    let widths = lines.iter().map(|line| line_width(line)).collect();
    Cell {
        lines,
        widths,
        numeric: matches!(value, Value::Integer(_) | Value::Real(_)),
    }
}

fn make_header(column: &str) -> Cell {
    let lines: Vec<String> = split_lines(column)
        .iter()
        .map(|line| expand_tabs(line))
        .collect();
    let widths = lines.iter().map(|line| line_width(line)).collect();
    Cell {
        lines,
        widths,
        numeric: false,
    }
}

/// Splits a cell on CR, LF or CRLF, keeping empty lines.
fn split_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => lines.push(std::mem::take(&mut current)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            c => current.push(c),
        }
    }
    lines.push(current);
    lines
}

/// Expands tabs to the next multiple of eight, like the shell.
fn expand_tabs(line: &str) -> String {
    let mut out = String::new();
    let mut width = 0usize;
    for c in line.chars() {
        if c == '\t' {
            let next = (width + 8) & !7;
            out.push_str(&" ".repeat(next - width));
            width = next;
        } else {
            out.push(c);
            width += char_width(c);
        }
    }
    out
}

fn line_width(line: &str) -> usize {
    line.chars().map(char_width).sum()
}

/// A wcwidth-style display width: controls and combining marks are zero,
/// East-Asian wide characters are two, everything else is one.
fn char_width(c: char) -> usize {
    let value = u32::from(c);
    if value == 0 || value < 0x20 || value == 0x7f {
        return 0;
    }
    if is_zero_width(value) {
        return 0;
    }
    if is_wide(value) {
        return 2;
    }
    1
}

fn is_zero_width(value: u32) -> bool {
    matches!(
        value,
        0x0300..=0x036f
            | 0x0483..=0x0489
            | 0x0591..=0x05bd
            | 0x05bf
            | 0x05c1..=0x05c2
            | 0x05c4..=0x05c5
            | 0x05c7
            | 0x0610..=0x061a
            | 0x064b..=0x065f
            | 0x0670
            | 0x06d6..=0x06dc
            | 0x06df..=0x06e4
            | 0x06e7..=0x06e8
            | 0x06ea..=0x06ed
            | 0x0711
            | 0x0730..=0x074a
            | 0x07a6..=0x07b0
            | 0x07eb..=0x07f3
            | 0x0816..=0x0819
            | 0x081b..=0x0823
            | 0x0825..=0x0827
            | 0x0829..=0x082d
            | 0x0859..=0x085b
            | 0x08d3..=0x08e1
            | 0x08e3..=0x0902
            | 0x093a
            | 0x093c
            | 0x0941..=0x0948
            | 0x094d
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0e31
            | 0x0e34..=0x0e3a
            | 0x0e47..=0x0e4e
            | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x20d0..=0x20ff
            | 0xfe20..=0xfe2f
            | 0xfeff
    )
}

fn is_wide(value: u32) -> bool {
    matches!(
        value,
        0x1100..=0x115f
            | 0x2329..=0x232a
            | 0x2e80..=0x303e
            | 0x3041..=0x33ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xa000..=0xa4cf
            | 0xa960..=0xa97f
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1b000..=0x1b001
            | 0x1f200..=0x1f251
            | 0x1f300..=0x1f64f
            | 0x1f900..=0x1f9ff
            | 0x20000..=0x3fffd
    )
}

/// Column mode: aligned columns with wcwidth-aware padding and multi-line
/// cells split into continuation rows.
fn print_columns(result: &executor::QueryResult, headers: bool) {
    let mut table: Vec<Vec<Cell>> = Vec::new();
    if headers && !result.columns.is_empty() {
        table.push(
            result
                .columns
                .iter()
                .map(|column| make_header(column))
                .collect(),
        );
    }
    for row in &result.rows {
        table.push(row.iter().map(make_cell).collect());
    }

    let columns = table.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0; columns];
    for row in &table {
        for (index, cell) in row.iter().enumerate() {
            let width = cell.widths.iter().copied().max().unwrap_or(0);
            widths[index] = widths[index].max(width);
        }
    }

    let multiline = table.iter().flatten().any(|cell| cell.lines.len() > 1);

    for (row_index, row) in table.iter().enumerate() {
        let is_header = headers && row_index == 0;
        let height = row.iter().map(|cell| cell.lines.len()).max().unwrap_or(1);
        for line_index in 0..height {
            let mut line = String::new();
            for (column, cell) in row.iter().enumerate() {
                if column > 0 {
                    line.push_str("  ");
                }
                let text = cell.lines.get(line_index).map_or("", String::as_str);
                let width = cell.widths.get(line_index).copied().unwrap_or(0);
                let padding = widths[column].saturating_sub(width);
                if is_header {
                    let left = padding / 2;
                    line.push_str(&" ".repeat(left));
                    line.push_str(text);
                    line.push_str(&" ".repeat(padding - left));
                } else if cell.numeric {
                    line.push_str(&" ".repeat(padding));
                    line.push_str(text);
                } else {
                    line.push_str(text);
                    line.push_str(&" ".repeat(padding));
                }
            }
            outln!("{}", line.trim_end());
        }
        if is_header {
            let dashes: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
            outln!("{}", dashes.join("  "));
        } else if multiline && row_index + 1 < table.len() {
            outln!("");
        }
    }
}

#[derive(PartialEq, Eq)]
enum DotResult {
    Continue,
    Quit,
    Read(String),
}

/// Every dot-command, used for prefix matching (`.tab`, `.head`).
const DOT_COMMANDS: &[&str] = &[
    "dump", "exit", "headers", "help", "indexes", "mode", "quit", "read", "schema", "tables",
];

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
            write_stdout(prompt.as_bytes());
            flush_stdout();
        }

        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            break;
        }

        // A dot-command is only recognised at the start of an untrimmed
        // line: an indented ".tables" is SQL, like the reference shell.
        if buffer.trim().is_empty() && line.starts_with('.') {
            match dot_command(&line, pager, settings) {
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
    let args = parse_dot_args(line);
    let Some(command) = args.first() else {
        return Ok(DotResult::Continue);
    };
    let name = command.strip_prefix('.').unwrap_or(command);
    let command = resolve_dot_command(name)?;
    let argument = args.get(1).map(String::as_str);

    match command {
        "quit" | "exit" => return Ok(DotResult::Quit),
        "help" => {
            outln!(".dump [table]     render the database as SQL");
            outln!(".headers on|off   show column names");
            outln!(".indexes [table]  list indexes");
            outln!(".mode MODE        output format: list, csv, column, tabs, quote");
            outln!(".read FILE        execute SQL and dot-commands from FILE");
            outln!(".schema [name]    show the schema SQL");
            outln!(".tables           list tables");
            outln!(".quit             exit");
        }
        "tables" => {
            let pattern = argument.unwrap_or("%");
            let names: Vec<String> = schema::load(pager)?
                .iter()
                .filter(|entry| matches!(entry.kind.as_str(), "table" | "view"))
                .filter(|entry| !entry.name.starts_with("sqlite_"))
                .map(|entry| entry.name.clone())
                .filter(|name| like_match(name, pattern, None))
                .collect();
            print_columnized(&names);
        }
        "indexes" => {
            let pattern = argument.unwrap_or("%");
            for entry in schema::load(pager)?.iter() {
                if entry.kind == "index"
                    && !entry.name.starts_with("sqlite_")
                    && like_match(&entry.name, pattern, None)
                {
                    outln!("{}", entry.name);
                }
            }
        }
        "schema" => {
            let pattern = argument.unwrap_or("%");
            for entry in schema::load(pager)?.iter() {
                let matches = like_match(&entry.name, pattern, None)
                    || like_match(&entry.table_name, pattern, None);
                if matches && let Some(sql) = &entry.sql {
                    outln!("{sql};");
                }
            }
        }
        "mode" => {
            if let Some(name) = argument {
                let Some(mode) = Mode::parse(name) else {
                    return Err(rusty_sqlite::Error::Message(format!(
                        "unknown mode: {name} (use list, csv, column, tabs or quote)"
                    )));
                };
                settings.mode = mode;
            } else {
                let titles = if settings.headers == Some(true) {
                    " --titles on"
                } else {
                    ""
                };
                outln!(".mode {}{titles}", settings.mode.name());
            }
        }
        "headers" => match argument.map(str::to_ascii_lowercase).as_deref() {
            Some("on" | "yes" | "true" | "1" | "always") => settings.headers = Some(true),
            Some("off" | "no" | "false" | "0") => settings.headers = Some(false),
            _ => {
                return Err(rusty_sqlite::Error::Message(
                    "usage: .headers on|off".to_owned(),
                ));
            }
        },
        "read" => {
            let Some(target) = argument else {
                return Err(rusty_sqlite::Error::Message("usage: .read FILE".to_owned()));
            };
            return Ok(DotResult::Read(target.to_owned()));
        }
        "dump" => dump(pager, argument)?,
        _ => unreachable!("resolved dot command"),
    }
    Ok(DotResult::Continue)
}

/// Resolves a possibly abbreviated dot-command name (`.tab` -> `tables`).
/// Abbreviations must be unique.
fn resolve_dot_command(name: &str) -> rusty_sqlite::Result<&'static str> {
    let matches: Vec<&'static str> = DOT_COMMANDS
        .iter()
        .copied()
        .filter(|command| command.starts_with(name))
        .collect();
    match matches.len() {
        0 => Err(rusty_sqlite::Error::Message(format!(
            "unknown command: .{name}"
        ))),
        1 => Ok(matches[0]),
        _ => Err(rusty_sqlite::Error::Message(format!(
            "ambiguous command: .{name}"
        ))),
    }
}

/// Splits a dot-command line into arguments, honouring single and double
/// quotes. Backslash escapes are resolved inside double quotes.
fn parse_dot_args(line: &str) -> Vec<String> {
    let mut line = line.trim_end();
    if let Some(stripped) = line.strip_suffix(';') {
        line = stripped.trim_end();
    }
    let chars: Vec<char> = line.chars().collect();
    let mut args = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() {
            break;
        }
        if chars[index] == '\'' || chars[index] == '"' {
            let delimiter = chars[index];
            index += 1;
            let mut value = String::new();
            while index < chars.len() && chars[index] != delimiter {
                if chars[index] == '\\' && delimiter == '"' && index + 1 < chars.len() {
                    value.push(chars[index]);
                    index += 1;
                    value.push(chars[index]);
                    index += 1;
                } else {
                    value.push(chars[index]);
                    index += 1;
                }
            }
            if index < chars.len() {
                index += 1;
            }
            if delimiter == '"' {
                value = resolve_backslashes(&value);
            }
            args.push(value);
        } else {
            let mut value = String::new();
            while index < chars.len() && !chars[index].is_whitespace() {
                value.push(chars[index]);
                index += 1;
            }
            args.push(value);
        }
    }
    args
}

/// Interprets C-style backslash escapes in a quoted argument.
fn resolve_backslashes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\\' && index + 1 < chars.len() {
            index += 1;
            let escaped = chars[index];
            match escaped {
                'a' => out.push('\u{07}'),
                'b' => out.push('\u{08}'),
                't' => out.push('\t'),
                'n' => out.push('\n'),
                'v' => out.push('\u{0b}'),
                'f' => out.push('\u{0c}'),
                'r' => out.push('\r'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '\\' => out.push('\\'),
                'x' => {
                    let mut value = 0u32;
                    let mut digits = 0;
                    while digits < 2 {
                        let Some(next) = chars.get(index + 1) else {
                            break;
                        };
                        let Some(digit) = next.to_digit(16) else {
                            break;
                        };
                        value = (value << 4) | digit;
                        index += 1;
                        digits += 1;
                    }
                    out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
                }
                '0'..='7' => {
                    let mut value = escaped.to_digit(8).unwrap_or(0);
                    for _ in 0..2 {
                        let Some(next) = chars.get(index + 1) else {
                            break;
                        };
                        let Some(digit) = next.to_digit(8) else {
                            break;
                        };
                        value = (value << 3) | digit;
                        index += 1;
                    }
                    out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
                }
                other => out.push(other),
            }
        } else {
            out.push(c);
        }
        index += 1;
    }
    out
}

/// Writes the database as SQL, mirroring the sqlite3 shell's `.dump`:
///
/// * tables first, in schema order (but `sqlite_sequence` is always last),
///   each with its schema and rows;
/// * then views, triggers and indexes.
///
/// The optional argument is a `LIKE` pattern (with `\` as the escape) over
/// object names, so `.dump t` restricts the dump to matching objects.
fn dump(pager: &mut Pager, pattern: Option<&str>) -> rusty_sqlite::Result<()> {
    let entries = schema::load(pager)?;
    let matches = |name: &str| pattern.is_none_or(|pattern| like_match(name, pattern, Some(b'\\')));

    outln!("PRAGMA foreign_keys=OFF;");
    outln!("BEGIN TRANSACTION;");

    let mut errors = 0usize;
    let mut writable_schema = false;

    // The shell orders tables with `ORDER BY tbl_name='sqlite_sequence', rowid`,
    // so every table comes first and sqlite_sequence comes last.
    let mut tables: Vec<&schema::SchemaEntry> = entries
        .iter()
        .filter(|entry| entry.kind == "table" && entry.sql.is_some() && matches(&entry.name))
        .collect();
    tables.sort_by_key(|entry| entry.name == "sqlite_sequence");

    for entry in tables {
        let name = entry.name.as_str();
        if name == "sqlite_sequence" {
            // The shell only recreates and clears sqlite_sequence when it has
            // rows; an empty table is left alone so prior repopulations of a
            // not-yet-recreated table are not clobbered.
            if table_has_rows(pager, name) {
                if !writable_schema {
                    outln!("PRAGMA writable_schema=ON;");
                    writable_schema = true;
                }
                outln!("CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);");
                outln!("DELETE FROM sqlite_sequence;");
            }
        } else if is_stat_table(name) {
            outln!("ANALYZE sqlite_schema;");
        } else if name.starts_with("sqlite_") {
            continue;
        } else if let Some(sql) = &entry.sql {
            outln!("{};", rewrite_create_table(sql));
        }

        // The shell dumps the rows of every selected table, including
        // sqlite_sequence and the sqlite_stat? tables, after their schema.
        if let Err(err) = dump_table_rows(pager, name) {
            eprintln!("error: {err}");
            errors += 1;
        }
    }

    for kind in ["view", "trigger", "index"] {
        for entry in entries.iter() {
            if entry.kind == kind
                && matches(&entry.name)
                && let Some(sql) = &entry.sql
            {
                outln!("{sql};");
            }
        }
    }

    if writable_schema {
        outln!("PRAGMA writable_schema=OFF;");
    }
    if errors > 0 {
        outln!(";");
        outln!("ROLLBACK; -- due to errors");
    } else {
        outln!("COMMIT;");
    }
    Ok(())
}

/// True for `sqlite_stat1`, `sqlite_stat4`, ... (the shell's `sqlite_stat?`).
fn is_stat_table(name: &str) -> bool {
    name.strip_prefix("sqlite_stat")
        .is_some_and(|rest| rest.chars().count() == 1)
}

/// True when the table exists and holds at least one row.
fn table_has_rows(pager: &mut Pager, name: &str) -> bool {
    executor::execute(
        pager,
        &format!("SELECT 1 FROM {} LIMIT 1", quote_identifier(name)),
    )
    .is_ok_and(|result| !result.rows.is_empty())
}

/// Prints the table's rows as replayable INSERT statements.
fn dump_table_rows(pager: &mut Pager, name: &str) -> rusty_sqlite::Result<()> {
    let name = quote_identifier(name);
    let result = executor::execute(pager, &format!("SELECT * FROM {name}"))?;
    for row in result.rows {
        let values: Vec<String> = row.iter().map(quote_value).collect();
        outln!("INSERT INTO {name} VALUES({});", values.join(","));
    }
    Ok(())
}

/// Makes a table dump replayable into a database that already has the table.
///
/// This is a deliberate deviation from SQLite 3.55, which only adds
/// `IF NOT EXISTS` for quoted table names: we always add it so a dump can be
/// replayed into a database that already has the table.
fn rewrite_create_table(sql: &str) -> String {
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("CREATE TABLE ")
        && !rest.trim_start().starts_with("IF NOT EXISTS")
    {
        let offset = sql.len() - trimmed.len() + "CREATE TABLE ".len();
        return format!("{}IF NOT EXISTS {}", &sql[..offset], &sql[offset..]);
    }
    sql.to_owned()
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

/// SQLite `LIKE` matching (`%`, `_`, optional escape, ASCII case-insensitive).
fn like_match(name: &str, pattern: &str, escape: Option<u8>) -> bool {
    fn helper(name: &[u8], pattern: &[u8], escape: Option<u8>) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some((byte, rest)) if Some(*byte) == escape => match rest.split_first() {
                Some((literal, rest)) => {
                    name.first().is_some_and(|actual| actual == literal)
                        && helper(&name[1..], rest, escape)
                }
                None => name.first() == Some(byte) && helper(&name[1..], &[], escape),
            },
            Some((b'%', rest)) => (0..=name.len()).any(|skip| helper(&name[skip..], rest, escape)),
            Some((b'_', rest)) => !name.is_empty() && helper(&name[1..], rest, escape),
            Some((expected, rest)) => {
                name.first()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
                    && helper(&name[1..], rest, escape)
            }
        }
    }
    helper(name.as_bytes(), pattern.as_bytes(), escape)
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
        outln!("{}", line.trim_end());
    }
}
