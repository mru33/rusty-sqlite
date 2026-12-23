use std::{
    cell::RefCell,
    fmt::Write as _,
    fs::File,
    io::{BufRead, BufReader, BufWriter, IsTerminal, Write},
    process::ExitCode,
};

use rusty_sqlite::{
    exec::{executor, params::Params},
    sql::lexer::{Keyword, Punct, TokenKind},
    storage::{
        pager::{Pager, TextEncoding as PagerTextEncoding},
        record::Value,
        schema,
    },
};

const USAGE: &str = "usage: rusty-sqlite [options] <database.db> [SQL or .command]...";

/// Where shell output currently goes (controlled by `.output`/`.once`).
enum OutputTarget {
    Stdout(BufWriter<std::io::Stdout>),
    Stderr(BufWriter<std::io::Stderr>),
    File(BufWriter<File>),
}

thread_local! {
    /// Buffered output shared by query results and dot-commands, plus the
    /// destination name shown by `.show` (empty means stdout).
    static OUTPUT: RefCell<(OutputTarget, String)> = RefCell::new((
        OutputTarget::Stdout(BufWriter::new(std::io::stdout())),
        String::new(),
    ));
}

/// Runs `f` against the current output stream, ignoring a closed pipe.
fn with_output(f: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) {
    OUTPUT.with(|out| {
        let mut guard = out.borrow_mut();
        let target: &mut dyn Write = match &mut guard.0 {
            OutputTarget::Stdout(writer) => writer,
            OutputTarget::Stderr(writer) => writer,
            OutputTarget::File(writer) => writer,
        };
        if let Err(err) = f(target)
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            eprintln!("error writing output: {err}");
        }
    });
}

/// Writes to the current output stream.
fn write_stdout(bytes: &[u8]) {
    with_output(|out| out.write_all(bytes));
}

/// Flushes the current output stream.
fn flush_stdout() {
    with_output(|out| out.flush());
}

/// The current output destination's name for `.show` ("" means stdout).
fn output_name() -> String {
    OUTPUT.with(|out| out.borrow().1.clone())
}

/// Redirects shell output to `target` (`stdout`, `stderr`, `off` or a file),
/// like `.output`.
fn redirect_output(target: &str) -> std::io::Result<()> {
    flush_stdout();
    let (new_target, name) = match target {
        "" | "stdout" => (
            OutputTarget::Stdout(BufWriter::new(std::io::stdout())),
            String::new(),
        ),
        "stderr" => (
            OutputTarget::Stderr(BufWriter::new(std::io::stderr())),
            "stderr".to_owned(),
        ),
        "off" => {
            let path = if cfg!(windows) { "nul" } else { "/dev/null" };
            (
                OutputTarget::File(BufWriter::new(File::create(path)?)),
                path.to_owned(),
            )
        }
        path => (
            OutputTarget::File(BufWriter::new(File::create(path)?)),
            path.to_owned(),
        ),
    };
    OUTPUT.with(|out| *out.borrow_mut() = (new_target, name));
    Ok(())
}

/// Restores shell output to stdout, ending a `.output` or `.once` redirect.
fn reset_output() {
    flush_stdout();
    OUTPUT.with(|out| {
        *out.borrow_mut() = (
            OutputTarget::Stdout(BufWriter::new(std::io::stdout())),
            String::new(),
        );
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
    let mut settings = Settings {
        db_filename: path.to_owned(),
        ..Settings::default()
    };
    let mut errors = 0usize;
    for command in commands {
        echo_input(&settings, command);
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
                Ok(DotResult::Error) => errors += 1,
                Err(err) => {
                    eprintln!("error: {err}");
                    errors += 1;
                }
            }
        } else {
            let result = run_statement(&mut pager, command, &mut settings);
            if let Err(err) = result {
                eprintln!("error: {err}");
                errors += 1;
            }
        }
        finish_command(&mut settings);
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

fn run_statement(
    pager: &mut Pager,
    sql: &str,
    settings: &mut Settings,
) -> rusty_sqlite::Result<()> {
    let start = std::time::Instant::now();
    let before = pager.header().change_counter;
    let result = run_statement_inner(pager, sql, settings);
    let after = pager.header().change_counter;
    settings.data_version += after.wrapping_sub(before);
    if settings.timer != TimerMode::Off {
        let elapsed = start.elapsed().as_secs_f64();
        // std exposes wall-clock time only; the CPU columns stay zero.
        outln!("Run Time: real {elapsed:.6} user 0.000000 sys 0.000000");
        if settings.timer == TimerMode::Once {
            settings.timer = TimerMode::Off;
        }
    }
    result
}

fn run_statement_inner(
    pager: &mut Pager,
    sql: &str,
    settings: &Settings,
) -> rusty_sqlite::Result<()> {
    if let Some(destination) = &settings.trace {
        trace_line(destination, sql);
    }
    let trimmed = sql.trim_start().to_ascii_uppercase();
    let explain = settings.explain != ExplainMode::Off
        && trimmed.starts_with("EXPLAIN")
        && !trimmed.starts_with("EXPLAIN QUERY PLAN");
    let params = build_params(&settings.parameters);
    for result in executor::execute_all_with_params(pager, sql, &params)? {
        if explain && !result.columns.is_empty() {
            print_explain(&result);
        } else {
            print_result(&result, settings);
        }
    }
    Ok(())
}

/// On/off shell switches set by `.bail`, `.echo` and `.changes`.
#[derive(Default)]
struct Flags {
    bail: bool,
    echo: bool,
    changes: bool,
}

/// Session state shared by the REPL, dot-commands and `.read` files.
struct Settings {
    /// Header setting; `None` uses the output mode's default.
    headers: Option<Titles>,
    mode: Mode,
    /// Table name used by `insert` mode (`.mode insert TABLE`).
    insert_table: Option<String>,
    /// How `EXPLAIN` output is formatted (`.explain on|off|auto`).
    explain: ExplainMode,
    /// `.bail`, `.echo` and `.changes`.
    flags: Flags,
    /// `.timer`: print statement timings.
    timer: TimerMode,
    /// `.nullvalue`: text used for NULL results.
    nullvalue: String,
    /// `.separator`: column and row separators.
    col_separator: String,
    row_separator: String,
    /// `.width`: per-column widths (0 auto, negative right-justify).
    widths: Vec<i32>,
    /// File name shown by `.show` (empty for a temporary database).
    db_filename: String,
    /// A `.once` redirect is active: 1 until the next command, 2 right after
    /// `.once` itself (the shell's `nPopOutput`).
    once_pending: u8,
    /// `.parameter` bindings, in insertion order; `list` sorts by name.
    parameters: Vec<(String, Value)>,
    /// `.trace` destination: `None` is off, otherwise a file name or one of
    /// `stdout`/`stderr`.
    trace: Option<String>,
    /// `.limit` values, display order matching the reference shell.
    limits: Vec<(String, i64)>,
    /// `.prompt` strings for the interactive REPL.
    prompt_main: String,
    prompt_continue: String,
    /// `.dbconfig` connection settings and their current values.
    dbconfig: Vec<(String, bool)>,
    /// The pager's data version: starts at 1 and grows with each committed
    /// change, as `SQLITE_FCNTL_DATA_VERSION` reports it (`.dbinfo`).
    data_version: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            headers: None,
            mode: Mode::List,
            insert_table: None,
            explain: ExplainMode::Auto,
            flags: Flags::default(),
            timer: TimerMode::Off,
            nullvalue: Mode::List.default_nullvalue().to_owned(),
            col_separator: Mode::List.default_col_separator().unwrap_or("|").to_owned(),
            row_separator: Mode::List
                .default_row_separator()
                .unwrap_or("\n")
                .to_owned(),
            widths: Vec::new(),
            db_filename: String::new(),
            once_pending: 0,
            parameters: Vec::new(),
            trace: None,
            limits: default_limits(),
            prompt_main: "rusty> ".to_owned(),
            prompt_continue: "   ...> ".to_owned(),
            dbconfig: default_dbconfig(),
            data_version: 1,
        }
    }
}

/// The `SQLITE_DBCONFIG_*` names and defaults shown by `.dbconfig`, in the
/// order the reference shell prints them.
fn default_dbconfig() -> Vec<(String, bool)> {
    const SETTINGS: &[(&str, bool)] = &[
        ("attach_create", true),
        ("attach_write", true),
        ("comments", true),
        ("defensive", true),
        ("dqs_ddl", false),
        ("dqs_dml", false),
        ("enable_fkey", false),
        ("enable_qpsg", false),
        ("enable_trigger", true),
        ("enable_view", true),
        ("fts3_tokenizer", false),
        ("legacy_alter_table", false),
        ("legacy_file_format", false),
        ("load_extension", true),
        ("no_ckpt_on_close", false),
        ("reset_database", false),
        ("reverse_scanorder", false),
        ("stmt_scanstatus", false),
        ("trigger_eqp", false),
        ("trusted_schema", false),
        ("writable_schema", false),
    ];
    SETTINGS
        .iter()
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect()
}

/// The `SQLITE_LIMIT_*` names and defaults shown by `.limit`, in the order the
/// reference shell prints them (the shell's `aLimit` table).
fn default_limits() -> Vec<(String, i64)> {
    const LIMITS: &[(&str, i64)] = &[
        ("length", 1_000_000_000),
        ("sql_length", 1_000_000_000),
        ("column", 2000),
        ("expr_depth", 1000),
        ("parser_depth", 2500),
        ("compound_select", 500),
        ("vdbe_op", 250_000_000),
        ("function_arg", 1000),
        ("attached", 10),
        ("like_pattern_length", 50_000),
        ("variable_number", 32766),
        ("trigger_depth", 1000),
        ("worker_threads", 0),
        ("schema", 10_000_000),
        ("trigger_steps", 65_000),
        ("ctes", 50_000),
    ];
    LIMITS
        .iter()
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect()
}

/// The `.timer` setting: 0 is off, 1 prints one statement, 2 is permanent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TimerMode {
    Off,
    Once,
    On,
}

/// The `.explain` formatting setting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExplainMode {
    Auto,
    On,
    Off,
}

/// Output formats supported by `.mode`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Csv,
    Column,
    Tabs,
    Quote,
    Ascii,
    Box,
    Html,
    Insert,
    Json,
    Line,
    Markdown,
    Table,
    Tcl,
}

impl Mode {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "list" => Some(Self::List),
            "csv" => Some(Self::Csv),
            "column" => Some(Self::Column),
            "tabs" => Some(Self::Tabs),
            "quote" => Some(Self::Quote),
            "ascii" => Some(Self::Ascii),
            "box" => Some(Self::Box),
            "html" => Some(Self::Html),
            "insert" => Some(Self::Insert),
            "json" => Some(Self::Json),
            "line" => Some(Self::Line),
            "markdown" => Some(Self::Markdown),
            "table" => Some(Self::Table),
            "tcl" => Some(Self::Tcl),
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
            Self::Ascii => "ascii",
            Self::Box => "box",
            Self::Html => "html",
            Self::Insert => "insert",
            Self::Json => "json",
            Self::Line => "line",
            Self::Markdown => "markdown",
            Self::Table => "table",
            Self::Tcl => "tcl",
        }
    }

    /// Default NULL rendering when the mode is selected.
    fn default_nullvalue(self) -> &'static str {
        match self {
            Self::Quote | Self::Insert => "NULL",
            Self::Json | Self::Html => "null",
            Self::Tcl => "\"\"",
            _ => "",
        }
    }

    /// Default column separator when the mode is selected (modes without one
    /// keep the previous separator, like the shell).
    fn default_col_separator(self) -> Option<&'static str> {
        match self {
            Self::List => Some("|"),
            Self::Csv | Self::Quote => Some(","),
            Self::Tabs => Some("\t"),
            Self::Ascii => Some("\u{1f}"),
            Self::Line => Some(": "),
            Self::Tcl => Some(" "),
            _ => None,
        }
    }

    /// Default row separator when the mode is selected.
    fn default_row_separator(self) -> Option<&'static str> {
        match self {
            Self::List | Self::Tabs | Self::Quote | Self::Line | Self::Tcl => Some("\n"),
            Self::Csv => Some("\r\n"),
            Self::Ascii => Some("\u{1e}"),
            _ => None,
        }
    }
}

fn print_result(result: &executor::QueryResult, settings: &Settings) {
    // Column mode shows headers unless told otherwise; the others hide
    // them by default.
    let show_headers = !result.columns.is_empty()
        && match settings.headers {
            Some(Titles::Yes | Titles::Always) => true,
            Some(Titles::No) | None => false,
        };
    match settings.mode {
        Mode::List => print_list(result, show_headers, settings),
        Mode::Tabs | Mode::Csv => print_delimited(result, show_headers, settings),
        Mode::Quote => print_quote(result, show_headers, settings),
        mode => print_modern(result, mode, settings),
    }
}

/// List mode: raw text is written, but control characters become caret
/// notation (`^A`) and blobs keep their bytes (no lossy UTF-8).
fn print_list(result: &executor::QueryResult, show_headers: bool, settings: &Settings) {
    let column_separator = settings.col_separator.as_bytes();
    let row_separator = settings.row_separator.as_bytes();
    let mut out = Vec::new();
    if show_headers {
        for (index, column) in result.columns.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(column_separator);
            }
            out.extend_from_slice(column.as_bytes());
        }
        out.extend_from_slice(row_separator);
    }
    for row in &result.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(column_separator);
            }
            match value {
                Value::Null => out.extend_from_slice(settings.nullvalue.as_bytes()),
                Value::Integer(_) | Value::Real(_) => {
                    out.extend_from_slice(value.to_cli_string().as_bytes());
                }
                Value::Text(text) => out.extend_from_slice(&escape_control(text.as_bytes())),
                Value::Blob(bytes) => out.extend_from_slice(&escape_control(bytes)),
            }
        }
        out.extend_from_slice(row_separator);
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
fn print_delimited(result: &executor::QueryResult, show_headers: bool, settings: &Settings) {
    let column_separator = settings.col_separator.as_bytes();
    let row_separator = settings.row_separator.as_bytes();
    let separator = column_separator.first().copied().unwrap_or(0);
    let mut out = Vec::new();
    if show_headers {
        for (index, column) in result.columns.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(column_separator);
            }
            csv_field(&mut out, column.as_bytes(), true, separator);
        }
        out.extend_from_slice(row_separator);
    }
    for row in &result.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(column_separator);
            }
            match value {
                Value::Null => out.extend_from_slice(settings.nullvalue.as_bytes()),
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
fn print_quote(result: &executor::QueryResult, show_headers: bool, settings: &Settings) {
    let mut out = String::new();
    if show_headers {
        let cells: Vec<String> = result
            .columns
            .iter()
            .map(|column| quote_text(column))
            .collect();
        out.push_str(&cells.join(&settings.col_separator));
        out.push_str(&settings.row_separator);
    }
    for row in &result.rows {
        let cells: Vec<String> = row
            .iter()
            .map(|value| quote_value(value, &settings.nullvalue))
            .collect();
        out.push_str(&cells.join(&settings.col_separator));
        out.push_str(&settings.row_separator);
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

fn quote_value(value: &Value, null: &str) -> String {
    match value {
        Value::Null => null.to_owned(),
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

/// Display width of a string, counting wide characters as two.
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

// ---------------------------------------------------------------------------
// Additional output modes: ascii, box, html, insert, json, line, markdown,
// table and tcl. They follow the reference shell's query-result formatter.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Titles {
    No,
    Yes,
    Always,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextEncoding {
    Plain,
    Sql,
    Html,
    Tcl,
    Json,
}

/// Default header behaviour of a mode (`Always` keeps the header even when
/// the query returns no rows).
fn titles_for(settings: &Settings) -> Titles {
    match settings.headers {
        Some(titles) => titles,
        None => match settings.mode {
            Mode::Box | Mode::Column | Mode::Html | Mode::Markdown | Mode::Table => Titles::Always,
            _ => Titles::No,
        },
    }
}

/// Length of a C string: everything before the first NUL byte.
fn c_string_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len())
}

fn push_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)]);
        out.push(HEX[usize::from(byte & 0xf)]);
    }
}

fn html_encode(out: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        match byte {
            b'>' => out.extend_from_slice(b"&gt;"),
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            b'\'' => out.extend_from_slice(b"&#39;"),
            _ => out.push(byte),
        }
    }
}

/// Shared by Tcl and JSON text quoting: the opening quote has been written.
fn quoted_text(out: &mut Vec<u8>, bytes: &[u8], json: bool) {
    for &byte in bytes {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            byte if byte < 0x20 => {
                if json {
                    out.extend_from_slice(b"\\u00");
                    push_hex(out, &[byte]);
                } else {
                    out.push(b'\\');
                    out.push(b'0' + ((byte >> 6) & 3));
                    out.push(b'0' + ((byte >> 3) & 7));
                    out.push(b'0' + (byte & 7));
                }
            }
            byte => out.push(byte),
        }
    }
}

fn tcl_text(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    quoted_text(out, bytes, false);
    out.push(b'"');
}

fn json_text(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    quoted_text(out, bytes, true);
    out.push(b'"');
}

fn tcl_blob(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for &byte in bytes {
        out.push(b'\\');
        out.push(b'0' + ((byte >> 6) & 3));
        out.push(b'0' + ((byte >> 3) & 7));
        out.push(b'0' + (byte & 7));
    }
    out.push(b'"');
}

fn json_blob(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for &byte in bytes {
        out.extend_from_slice(b"\\u00");
        push_hex(out, &[byte]);
    }
    out.push(b'"');
}

/// Encodes a TEXT value. All text encodings stop at the first NUL byte, like
/// the C strings the shell works with.
fn encode_text(text: &str, enc: TextEncoding) -> Vec<u8> {
    let bytes = text.as_bytes();
    let bytes = &bytes[..c_string_len(bytes)];
    let mut out = Vec::with_capacity(bytes.len());
    match enc {
        TextEncoding::Plain => out.extend_from_slice(bytes),
        TextEncoding::Sql => {
            let text = std::str::from_utf8(bytes).unwrap_or_default();
            out.extend_from_slice(quote_text(text).as_bytes());
        }
        TextEncoding::Html => html_encode(&mut out, bytes),
        TextEncoding::Tcl => tcl_text(&mut out, bytes),
        TextEncoding::Json => json_text(&mut out, bytes),
    }
    out = escape_control(&out);
    out
}

/// Encodes a BLOB value; unlike text, every byte is processed.
fn encode_blob(bytes: &[u8], enc: TextEncoding) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    match enc {
        TextEncoding::Plain => out.extend_from_slice(bytes),
        TextEncoding::Sql => {
            out.extend_from_slice(b"x'");
            push_hex(&mut out, bytes);
            out.push(b'\'');
        }
        TextEncoding::Html => html_encode(&mut out, &bytes[..c_string_len(bytes)]),
        TextEncoding::Tcl => tcl_blob(&mut out, bytes),
        TextEncoding::Json => json_blob(&mut out, bytes),
    }
    escape_control(&out)
}

fn encode_null(enc: TextEncoding, null: &str) -> Vec<u8> {
    if enc == TextEncoding::Html {
        let mut out = Vec::new();
        html_encode(&mut out, null.as_bytes());
        out
    } else {
        null.as_bytes().to_vec()
    }
}

/// REAL formatting for the shell's formats; JSON and SQL turn infinities into
/// the shell's large literal and NaN into null.
fn format_real_cli(value: f64, enc: TextEncoding) -> String {
    if value.is_nan() {
        return match enc {
            TextEncoding::Json => "null".to_owned(),
            TextEncoding::Sql => "NULL".to_owned(),
            _ => Value::Real(value).to_cli_string(),
        };
    }
    if value.is_infinite() {
        return match enc {
            TextEncoding::Json | TextEncoding::Sql => {
                if value > 0.0 {
                    "9.0e+999".to_owned()
                } else {
                    "-9.0e+999".to_owned()
                }
            }
            _ => Value::Real(value).to_cli_string(),
        };
    }
    Value::Real(value).to_cli_string()
}

fn render_value(value: &Value, enc: TextEncoding, null: &str) -> Vec<u8> {
    match value {
        Value::Null => encode_null(enc, null),
        Value::Integer(number) => number.to_string().into_bytes(),
        Value::Real(number) => format_real_cli(*number, enc).into_bytes(),
        Value::Text(text) => encode_text(text, enc),
        Value::Blob(bytes) => encode_blob(bytes, enc),
    }
}

fn spaces(out: &mut Vec<u8>, count: usize) {
    out.resize(out.len() + count, b' ');
}

/// List-like modes: one record per line with a column and row separator.
fn print_simple(
    result: &executor::QueryResult,
    enc: TextEncoding,
    titles: Titles,
    column_separator: &[u8],
    row_separator: &[u8],
    null: &str,
) {
    if result.columns.is_empty() {
        return;
    }
    let mut out = Vec::new();
    let show_title = match titles {
        Titles::Always => true,
        Titles::Yes => !result.rows.is_empty(),
        Titles::No => false,
    };
    if show_title {
        for (index, column) in result.columns.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(column_separator);
            }
            out.extend_from_slice(&encode_text(column, enc));
        }
        out.extend_from_slice(row_separator);
    }
    for row in &result.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(column_separator);
            }
            out.extend_from_slice(&render_value(value, enc, null));
        }
        out.extend_from_slice(row_separator);
    }
    write_stdout(&out);
}

fn print_html(result: &executor::QueryResult, titles: Titles, null: &str) {
    if result.columns.is_empty() {
        return;
    }
    let mut out = Vec::new();
    let show_title = match titles {
        Titles::Always => true,
        Titles::Yes => !result.rows.is_empty(),
        Titles::No => false,
    };
    if show_title {
        out.extend_from_slice(b"<tr>");
        for column in &result.columns {
            out.extend_from_slice(b"\n<th>");
            out.extend_from_slice(&encode_text(column, TextEncoding::Html));
        }
        out.extend_from_slice(b"\n</tr>\n");
    }
    for row in &result.rows {
        out.extend_from_slice(b"<tr>");
        for value in row {
            out.extend_from_slice(b"\n<td>");
            out.extend_from_slice(&render_value(value, TextEncoding::Html, null));
        }
        out.extend_from_slice(b"\n</tr>\n");
    }
    write_stdout(&out);
}

fn print_json(result: &executor::QueryResult, null: &str) {
    if result.columns.is_empty() || result.rows.is_empty() {
        return;
    }
    let mut out = Vec::new();
    out.push(b'[');
    for (row_index, row) in result.rows.iter().enumerate() {
        if row_index > 0 {
            out.extend_from_slice(b",\n");
        }
        out.push(b'{');
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            let name = result.columns.get(index).map_or("", String::as_str);
            out.extend_from_slice(&encode_text(name, TextEncoding::Json));
            out.push(b':');
            out.extend_from_slice(&render_value(value, TextEncoding::Json, null));
        }
        out.push(b'}');
    }
    out.extend_from_slice(b"]\n");
    write_stdout(&out);
}

fn print_insert(result: &executor::QueryResult, titles: Titles, settings: &Settings) {
    if result.columns.is_empty() {
        return;
    }
    let table = settings.insert_table.as_deref().unwrap_or("tab");
    let quoted_table = quote_identifier(table);
    let mut out = Vec::new();
    for row in &result.rows {
        out.extend_from_slice(b"INSERT INTO ");
        out.extend_from_slice(quoted_table.as_bytes());
        if titles != Titles::No {
            out.push(b'(');
            for (index, column) in result.columns.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(quote_identifier(column).as_bytes());
            }
            out.push(b')');
        }
        out.extend_from_slice(b" VALUES(");
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&render_value(value, TextEncoding::Sql, &settings.nullvalue));
        }
        out.extend_from_slice(b");\n");
    }
    write_stdout(&out);
}

/// Line mode: `name: value`, one column per line, blank line between records,
/// continuation lines indented past the label.
fn print_line(result: &executor::QueryResult, settings: &Settings) {
    if result.columns.is_empty() {
        return;
    }
    let mx = result
        .columns
        .iter()
        .map(|name| line_width(name))
        .max()
        .unwrap_or(0);
    let separator = &settings.col_separator;
    let mut out = Vec::new();
    for (row_index, row) in result.rows.iter().enumerate() {
        if row_index > 0 {
            out.push(b'\n');
        }
        for (index, value) in row.iter().enumerate() {
            let name = result.columns.get(index).map_or("", String::as_str);
            let width = line_width(name);
            spaces(&mut out, mx - width);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(separator.as_bytes());
            let rendered = render_value(value, TextEncoding::Plain, &settings.nullvalue);
            let mut rest = rendered.as_slice();
            let mut first = true;
            loop {
                let end = rest
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .unwrap_or(rest.len());
                if !first {
                    spaces(&mut out, mx + separator.len());
                }
                first = false;
                out.extend_from_slice(&rest[..end]);
                out.push(b'\n');
                if end == rest.len() {
                    break;
                }
                rest = &rest[end + 1..];
                if rest.is_empty() {
                    break;
                }
            }
        }
    }
    write_stdout(&out);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GridStyle {
    Box,
    Table,
    Markdown,
    Column,
}

struct GridCell {
    /// Rendered lines with tabs expanded, plus each line's display width.
    lines: Vec<(Vec<u8>, usize)>,
    numeric: bool,
}

/// Decodes one UTF-8 character leniently: invalid bytes advance by one and
/// report U+0000 (they are given a display width of one).
fn decode_utf8(bytes: &[u8]) -> (u32, usize) {
    let first = bytes[0];
    if first & 0xe0 == 0xc0 && bytes.get(1).is_some_and(|b| b & 0xc0 == 0x80) {
        let value = (u32::from(first & 0x1f) << 6) | u32::from(bytes[1] & 0x3f);
        return (value, 2);
    }
    if first & 0xf0 == 0xe0
        && bytes.get(1).is_some_and(|b| b & 0xc0 == 0x80)
        && bytes.get(2).is_some_and(|b| b & 0xc0 == 0x80)
    {
        let value = (u32::from(first & 0x0f) << 12)
            | (u32::from(bytes[1] & 0x3f) << 6)
            | u32::from(bytes[2] & 0x3f);
        return (value, 3);
    }
    if first & 0xf8 == 0xf0
        && bytes.get(1).is_some_and(|b| b & 0xc0 == 0x80)
        && bytes.get(2).is_some_and(|b| b & 0xc0 == 0x80)
        && bytes.get(3).is_some_and(|b| b & 0xc0 == 0x80)
    {
        let value = (u32::from(first & 0x07) << 18)
            | (u32::from(bytes[1] & 0x3f) << 12)
            | (u32::from(bytes[2] & 0x3f) << 6)
            | u32::from(bytes[3] & 0x3f);
        return (value, 4);
    }
    (0, 1)
}

/// Expands tabs to 8-column stops and computes the display width.
fn expand_tabs_bytes(line: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(line.len());
    let mut width = 0usize;
    let mut index = 0;
    while index < line.len() {
        let byte = line[index];
        if byte == b'\t' {
            let next = (width + 8) & !7;
            spaces(&mut out, next - width);
            width = next;
            index += 1;
        } else if byte < 0x80 {
            out.push(byte);
            width += 1;
            index += 1;
        } else {
            let (value, len) = decode_utf8(&line[index..]);
            out.extend_from_slice(&line[index..index + len]);
            width += if len == 1 {
                1
            } else {
                char_width(char::from_u32(value).unwrap_or('\u{fffd}'))
            };
            index += len;
        }
    }
    (out, width)
}

fn make_grid_cell(bytes: &[u8], numeric: bool) -> GridCell {
    let mut parts: Vec<&[u8]> = bytes.split(|&byte| byte == b'\n').collect();
    if bytes.last() == Some(&b'\n') {
        parts.pop();
    }
    if parts.is_empty() {
        parts.push(&[]);
    }
    let lines = parts
        .into_iter()
        .map(|line| {
            let line = if line.last() == Some(&b'\r') {
                &line[..line.len() - 1]
            } else {
                line
            };
            expand_tabs_bytes(line)
        })
        .collect();
    GridCell { lines, numeric }
}

fn box_separator(
    out: &mut Vec<u8>,
    widths: &[usize],
    left: &str,
    middle: &str,
    right: &str,
    double: bool,
) {
    out.extend_from_slice(left.as_bytes());
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(middle.as_bytes());
        }
        let dash = if double { "═" } else { "─" };
        for _ in 0..(width + 2) {
            out.extend_from_slice(dash.as_bytes());
        }
    }
    out.extend_from_slice(right.as_bytes());
    out.push(b'\n');
}

fn ascii_separator(out: &mut Vec<u8>, widths: &[usize], junction: u8) {
    out.push(junction);
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.push(junction);
        }
        out.resize(out.len() + width + 2, b'-');
    }
    out.push(junction);
    out.push(b'\n');
}

/// Dashed underline used by column mode under the title row.
fn column_separator(out: &mut Vec<u8>, widths: &[usize]) {
    for (index, width) in widths.iter().enumerate() {
        out.resize(out.len() + width, b'-');
        if index + 1 < widths.len() {
            out.extend_from_slice(b"  ");
        } else {
            out.push(b'\n');
        }
    }
}

fn render_grid_row(
    out: &mut Vec<u8>,
    row: &[GridCell],
    widths: &[usize],
    right: &[bool],
    title: bool,
    style: GridStyle,
) {
    let (row_start, column_separator, row_separator): (&[u8], &[u8], &[u8]) = match style {
        GridStyle::Box => ("│ ".as_bytes(), " │ ".as_bytes(), " │\n".as_bytes()),
        GridStyle::Table | GridStyle::Markdown => {
            ("| ".as_bytes(), " | ".as_bytes(), " |\n".as_bytes())
        }
        GridStyle::Column => (&[][..], "  ".as_bytes(), "\n".as_bytes()),
    };
    let height = row.iter().map(|cell| cell.lines.len()).max().unwrap_or(1);
    for line_index in 0..height {
        out.extend_from_slice(row_start);
        for column in 0..widths.len() {
            let (bytes, width) = row
                .get(column)
                .and_then(|cell| cell.lines.get(line_index))
                .map_or((&[][..], 0), |(bytes, width)| (bytes.as_slice(), *width));
            let padding = widths[column].saturating_sub(width);
            let numeric = !title
                && (row.get(column).is_some_and(|cell| cell.numeric)
                    || right.get(column).copied().unwrap_or(false));
            if title {
                let left = padding / 2;
                spaces(out, left);
                out.extend_from_slice(bytes);
                spaces(out, padding - left);
            } else if numeric {
                spaces(out, padding);
                out.extend_from_slice(bytes);
            } else {
                out.extend_from_slice(bytes);
                spaces(out, padding);
            }
            if column + 1 < widths.len() {
                out.extend_from_slice(column_separator);
            } else {
                if style == GridStyle::Column {
                    while out.last() == Some(&b' ') {
                        out.pop();
                    }
                }
                out.extend_from_slice(row_separator);
            }
        }
    }
}

/// Byte length and display width of the character starting at `index`.
fn char_at(line: &[u8], index: usize) -> (usize, usize) {
    let byte = line[index];
    if byte < 0x80 {
        (1, char_width(char::from(byte)))
    } else {
        let (value, len) = decode_utf8(&line[index..]);
        let width = if len == 1 {
            1
        } else {
            char_width(char::from_u32(value).unwrap_or('\u{fffd}'))
        };
        (len, width)
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn display_width(bytes: &[u8]) -> usize {
    let mut index = 0;
    let mut width = 0;
    while index < bytes.len() {
        let (len, cells) = char_at(bytes, index);
        width += cells;
        index += len;
    }
    width
}

/// Breaks one rendered line into segments no wider than `width` display
/// columns, preferring word boundaries like the shell's `qrfWrapLine`.
fn wrap_line(line: &[u8], width: usize) -> Vec<(Vec<u8>, usize)> {
    if width == 0 {
        return vec![(line.to_vec(), 0)];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < line.len() {
        let mut index = start;
        let mut used = 0usize;
        let mut last;
        loop {
            if index >= line.len() {
                last = 0;
                break;
            }
            last = line[index];
            if last >= 0x80 {
                let (len, cells) = char_at(line, index);
                if used + cells > width {
                    break;
                }
                index += len;
                used += cells;
            } else if last >= b' ' {
                if used == width {
                    break;
                }
                index += 1;
                used += 1;
            } else if last == 0 || last == b'\n' {
                break;
            } else if last == b'\r' && line.get(index + 1) == Some(&b'\n') {
                index += 1;
                last = b'\n';
                break;
            } else if last == b'\t' {
                let cells = 8 - (used & 7);
                if used + cells > width {
                    break;
                }
                index += 1;
                used += cells;
            } else if used == width {
                break;
            } else {
                index += 1;
                used += 1;
            }
        }

        let mut end = index;
        let mut segment_width = used;
        if last != 0 && last != b'\n' && end < line.len() && !is_space(line[end]) {
            // Back up to a word boundary when one is close enough.
            let half = (end / 2) as i32;
            let mut k = end as i32 - 1;
            while k >= half {
                if is_space(line[k as usize]) {
                    break;
                }
                k -= 1;
            }
            if k < half && half > 0 {
                k = end as i32;
                while k >= half {
                    let left = line[(k as usize) - 1];
                    let right = line.get(k as usize).copied().unwrap_or(0);
                    if left.is_ascii_alphanumeric() != right.is_ascii_alphanumeric()
                        && (right & 0xc0) != 0x80
                    {
                        break;
                    }
                    k -= 1;
                }
            }
            if k >= half {
                end = k as usize;
                segment_width = display_width(&line[start..end]);
            }
        }
        out.push((line[start..end].to_vec(), segment_width));
        let mut next = end;
        while next < line.len() && matches!(line[next], b' ' | b'\t' | b'\r') {
            next += 1;
        }
        start = next.max(start + 1).min(line.len());
    }
    if out.is_empty() {
        out.push((Vec::new(), 0));
    }
    out
}

/// Computes column widths (honouring `.width`), right-justification flags,
/// and wraps every cell to its column width.
fn layout_grid(rows: &mut [Vec<GridCell>], settings: &Settings) -> (Vec<usize>, Vec<bool>) {
    let columns = rows.first().map_or(0, Vec::len);
    let mut widths = vec![0usize; columns];
    for row in rows.iter() {
        for (index, cell) in row.iter().enumerate() {
            if index < widths.len() {
                for (_, width) in &cell.lines {
                    widths[index] = widths[index].max(*width);
                }
            }
        }
    }
    // `.width` overrides the computed width; a negative value also
    // right-justifies that column.
    let mut right = vec![false; columns];
    for (index, width) in settings.widths.iter().enumerate().take(columns) {
        if *width != 0 {
            widths[index] = width.unsigned_abs() as usize;
            right[index] = *width < 0;
        }
    }
    for row in rows.iter_mut() {
        for (index, cell) in row.iter_mut().enumerate() {
            let width = widths.get(index).copied().unwrap_or(0);
            if width > 0 {
                let mut lines = Vec::new();
                for (bytes, _) in &cell.lines {
                    lines.extend(wrap_line(bytes, width));
                }
                cell.lines = lines;
            }
        }
    }
    (widths, right)
}

fn print_grid(
    result: &executor::QueryResult,
    style: GridStyle,
    titles: Titles,
    settings: &Settings,
) {
    if result.columns.is_empty() {
        return;
    }
    let data_rows = result.rows.len();
    if data_rows == 0 && titles != Titles::Always {
        return;
    }
    let mut rows: Vec<Vec<GridCell>> = Vec::new();
    if titles != Titles::No {
        rows.push(
            result
                .columns
                .iter()
                .map(|column| make_grid_cell(&encode_text(column, TextEncoding::Plain), false))
                .collect(),
        );
    }
    for row in &result.rows {
        rows.push(
            row.iter()
                .map(|value| {
                    make_grid_cell(
                        &render_value(value, TextEncoding::Plain, &settings.nullvalue),
                        matches!(value, Value::Integer(_) | Value::Real(_)),
                    )
                })
                .collect(),
        );
    }

    let (widths, right) = layout_grid(&mut rows, settings);
    let multiline = rows.iter().flatten().any(|cell| cell.lines.len() > 1);

    let mut out = Vec::new();
    match style {
        GridStyle::Box => box_separator(&mut out, &widths, "╭", "┬", "╮", false),
        GridStyle::Table => ascii_separator(&mut out, &widths, b'+'),
        GridStyle::Markdown | GridStyle::Column => {}
    }

    for (index, row) in rows.iter().enumerate() {
        render_grid_row(
            &mut out,
            row,
            &widths,
            &right,
            titles != Titles::No && index == 0,
            style,
        );
        if index + 1 >= rows.len() {
            continue;
        }
        if index == 0 && titles != Titles::No {
            match style {
                GridStyle::Box => box_separator(&mut out, &widths, "╞", "╪", "╡", true),
                GridStyle::Table => ascii_separator(&mut out, &widths, b'+'),
                GridStyle::Markdown => ascii_separator(&mut out, &widths, b'|'),
                GridStyle::Column => column_separator(&mut out, &widths),
            }
        } else if multiline {
            match style {
                GridStyle::Box => box_separator(&mut out, &widths, "├", "┼", "┤", false),
                GridStyle::Table => ascii_separator(&mut out, &widths, b'+'),
                GridStyle::Markdown => {}
                GridStyle::Column => {
                    while out.last() == Some(&b' ') {
                        out.pop();
                    }
                    out.push(b'\n');
                }
            }
        }
    }

    match style {
        GridStyle::Box => {
            if data_rows > 0 {
                box_separator(&mut out, &widths, "╰", "┴", "╯", false);
            } else {
                box_separator(&mut out, &widths, "╘", "╧", "╛", true);
            }
        }
        GridStyle::Table => ascii_separator(&mut out, &widths, b'+'),
        GridStyle::Markdown => {
            if data_rows == 0 {
                ascii_separator(&mut out, &widths, b'|');
            }
        }
        GridStyle::Column => {
            if data_rows == 0 {
                column_separator(&mut out, &widths);
            }
        }
    }
    write_stdout(&out);
}

fn print_modern(result: &executor::QueryResult, mode: Mode, settings: &Settings) {
    let titles = titles_for(settings);
    let null = settings.nullvalue.as_str();
    match mode {
        Mode::Ascii => print_simple(
            result,
            TextEncoding::Plain,
            titles,
            settings.col_separator.as_bytes(),
            settings.row_separator.as_bytes(),
            null,
        ),
        Mode::Box => print_grid(result, GridStyle::Box, titles, settings),
        Mode::Column => print_grid(result, GridStyle::Column, titles, settings),
        Mode::Html => print_html(result, titles, null),
        Mode::Insert => print_insert(result, titles, settings),
        Mode::Json => print_json(result, null),
        Mode::Line => print_line(result, settings),
        Mode::Markdown => print_grid(result, GridStyle::Markdown, titles, settings),
        Mode::Table => print_grid(result, GridStyle::Table, titles, settings),
        Mode::Tcl => print_simple(
            result,
            TextEncoding::Tcl,
            titles,
            settings.col_separator.as_bytes(),
            settings.row_separator.as_bytes(),
            null,
        ),
        _ => {}
    }
}

const EXPLAIN_WIDTHS: [usize; 8] = [4, 13, 4, 4, 4, 13, 2, 13];

fn explain_header(out: &mut Vec<u8>, result: &executor::QueryResult, narg: usize) {
    for (index, width) in EXPLAIN_WIDTHS.iter().take(narg).enumerate() {
        let name = result.columns.get(index).map_or("", String::as_str);
        width_print(out, *width, name);
        if index + 1 == narg {
            out.push(b'\n');
        } else {
            out.extend_from_slice(b"  ");
        }
    }
    for (index, width) in EXPLAIN_WIDTHS.iter().take(narg).enumerate() {
        out.resize(out.len() + width, b'-');
        if index + 1 == narg {
            out.push(b'\n');
        } else {
            out.extend_from_slice(b"  ");
        }
    }
}

/// Renders EXPLAIN bytecode the way the shell's `.explain` mode does:
/// fixed-width columns plus indentation of loop bodies.
fn print_explain(result: &executor::QueryResult) {
    if result.columns.len() < 4 {
        return;
    }
    let rows = &result.rows;
    let mut indent = vec![0i32; rows.len()];
    let mut yields = vec![false; rows.len()];
    let next_ops = ["Next", "Prev", "VPrev", "VNext", "SorterNext", "Return"];
    let yield_ops = ["Yield", "SeekLT", "SeekGT", "RowSetRead", "Rewind"];
    let goto_ops = ["Goto"];

    for (index, row) in rows.iter().enumerate() {
        let address = value_i64(row.first());
        let opcode = row
            .get(1)
            .map_or_else(String::default, Value::to_cli_string);
        let p1 = value_i64(row.get(2));
        let p2 = value_i64(row.get(3));
        let p2op = p2 + (index as i64 - address);
        yields[index] = yield_ops.contains(&opcode.as_str());
        indent[index] = 0;
        if next_ops.contains(&opcode.as_str()) && p2op > 0 {
            let start = (p2op as usize).min(index);
            for slot in indent.iter_mut().take(index).skip(start) {
                *slot += 2;
            }
        }
        if goto_ops.contains(&opcode.as_str()) && p2op < index as i64 {
            let start = p2op.max(0) as usize;
            let yielded = yields.get(start).copied().unwrap_or(false);
            if yielded || p1 != 0 {
                for slot in indent.iter_mut().take(index).skip(start) {
                    *slot += 2;
                }
            }
        }
    }

    let narg = result.columns.len().min(EXPLAIN_WIDTHS.len());
    let mut out = Vec::new();
    explain_header(&mut out, result, narg);
    for (index, row) in rows.iter().enumerate() {
        for (column, _) in EXPLAIN_WIDTHS.iter().take(narg).enumerate() {
            let mut width = EXPLAIN_WIDTHS[column];
            let mut separator: &[u8] = b"  ";
            if column + 1 == narg {
                width = 0;
            }
            let value = row
                .get(column)
                .map_or_else(String::default, Value::to_cli_string);
            let length = line_width(&value);
            if length > width {
                width = length;
                separator = b" ";
            }
            if column == 1 && index < indent.len() {
                spaces(&mut out, indent[index].max(0) as usize);
            }
            width_print(&mut out, width, &value);
            if column + 1 == narg {
                out.push(b'\n');
            } else {
                out.extend_from_slice(separator);
            }
        }
    }
    write_stdout(&out);
}

fn value_i64(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Integer(number)) => *number,
        Some(Value::Real(number)) => *number as i64,
        Some(Value::Text(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Writes `text` left-justified (or right-justified when `width` is negative)
/// to a display width of `width`, truncating when it is too long.
fn width_print(out: &mut Vec<u8>, width: usize, text: &str) {
    let mut used = 0usize;
    let mut bytes = 0usize;
    for (index, c) in text.char_indices() {
        let w = char_width(c);
        if used + w > width {
            break;
        }
        used += w;
        bytes = index + c.len_utf8();
    }
    out.extend_from_slice(&text.as_bytes()[..bytes]);
    spaces(out, width.saturating_sub(used));
}

#[derive(PartialEq, Eq)]
enum DotResult {
    Continue,
    Quit,
    Read(String),
    /// An error was already reported to stderr.
    Error,
}

/// Every dot-command, used for prefix matching (`.tab`, `.head`).
const DOT_COMMANDS: &[&str] = &[
    "backup",
    "bail",
    "cd",
    "changes",
    "clone",
    "crlf",
    "databases",
    "dbconfig",
    "dbinfo",
    "dbtotxt",
    "dump",
    "echo",
    "eqp",
    "exit",
    "explain",
    "fullschema",
    "headers",
    "help",
    "import",
    "indexes",
    "limit",
    "log",
    "mode",
    "nonce",
    "nullvalue",
    "once",
    "open",
    "output",
    "parameter",
    "print",
    "progress",
    "prompt",
    "quit",
    "read",
    "recover",
    "restore",
    "save",
    "scanstats",
    "schema",
    "separator",
    "shell",
    "show",
    "stats",
    "system",
    "tables",
    "timeout",
    "timer",
    "trace",
    "version",
    "vfsinfo",
    "vfslist",
    "vfsname",
    "width",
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
                settings.prompt_main.as_str()
            } else {
                settings.prompt_continue.as_str()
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
            echo_input(settings, &line);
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
                Ok(DotResult::Error) => errors += 1,
                Err(err) => {
                    eprintln!("error: {err}");
                    errors += 1;
                }
            }
            finish_command(settings);
            if settings.flags.bail && errors > 0 {
                break;
            }
            continue;
        }

        // Swallow whitespace-only lines, echoing them when asked.
        if buffer.trim().is_empty() && line.trim().is_empty() {
            echo_input(settings, &line);
            continue;
        }

        buffer.push_str(&line);
        if sql_complete(&buffer) {
            let sql = std::mem::take(&mut buffer);
            echo_sql(settings, &sql);
            if let Err(err) = run_statement(pager, &sql, settings) {
                eprintln!("error: {err}");
                errors += 1;
            }
            finish_command(settings);
            if settings.flags.bail && errors > 0 {
                break;
            }
        }
    }

    let sql = buffer.trim().to_owned();
    if !sql.is_empty() && has_sql(&sql) {
        echo_sql(settings, &buffer);
        if let Err(err) = run_statement(pager, &sql, settings) {
            eprintln!("error: {err}");
            errors += 1;
        }
        finish_command(settings);
    }
    Ok((DotResult::Continue, errors))
}

/// Echoes an input line or SQL group when `.echo` is on.
fn echo_input(settings: &Settings, text: &str) {
    if settings.flags.echo {
        outln!("{}", text.trim_end_matches(['\r', '\n']));
    }
}

/// Echoes buffered SQL, whose leading whitespace the shell strips.
fn echo_sql(settings: &Settings, sql: &str) {
    if settings.flags.echo {
        outln!("{}", sql.trim_start().trim_end_matches(['\r', '\n']));
    }
}

/// Ends one command: decrements the `.once` counter and restores stdout when
/// the redirect has been used up.
fn finish_command(settings: &mut Settings) {
    if settings.once_pending > 0 {
        settings.once_pending -= 1;
        if settings.once_pending == 0 {
            reset_output();
        }
    }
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
    let mut settings = Settings {
        db_filename: path.to_owned(),
        ..Settings::default()
    };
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

    if let Some(result) = dot_command_extra(command, &args, pager, settings) {
        return Ok(result);
    }

    match command {
        "quit" | "exit" => return Ok(DotResult::Quit),
        "help" => {
            outln!(".bail on|off     stop after the first error");
            outln!(".changes on|off  show rows changed by SQL");
            outln!(".dump [table]    render the database as SQL");
            outln!(".echo on|off     echo input before running it");
            outln!(".explain on|off  format EXPLAIN output");
            outln!(".headers on|off  show column names");
            outln!(".indexes [table] list indexes");
            outln!(".mode MODE       output format (list, csv, column, tabs, quote, ascii,");
            outln!("                 box, html, insert, json, line, markdown, table, tcl)");
            outln!(".nullvalue STR   text used for NULL values");
            outln!(".once FILE       send the next statement's output to FILE");
            outln!(".open FILE       close the database and reopen FILE");
            outln!(".output [FILE]   send output to FILE (or stdout)");
            outln!(".read FILE       execute SQL and dot-commands from FILE");
            outln!(".schema [name]   show the schema SQL");
            outln!(".separator C [R] set the column and row separators");
            outln!(".show            show the current settings");
            outln!(".tables          list tables");
            outln!(".timer on|off    print statement timings");
            outln!(".width N...      column widths for column mode");
            outln!(".quit            exit");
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
        "mode" => set_mode(settings, &args)?,
        "explain" => set_explain(settings, argument)?,
        "headers" => match argument.map(str::to_ascii_lowercase).as_deref() {
            Some("on" | "yes" | "true" | "1") => settings.headers = Some(Titles::Yes),
            Some("always") => settings.headers = Some(Titles::Always),
            Some("off" | "no" | "false" | "0") => settings.headers = Some(Titles::No),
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
        "open" => return dot_open(pager, settings, &args),
        "output" => return Ok(dot_output(settings, &args, false)),
        "once" => return Ok(dot_output(settings, &args, true)),
        "separator" => return Ok(dot_separator(settings, &args)),
        "nullvalue" => return Ok(dot_nullvalue(settings, &args)),
        "width" => dot_width(settings, &args),
        "show" => return Ok(dot_show(settings, &args)),
        "bail" => return Ok(dot_toggle(&mut settings.flags.bail, &args, ".bail on|off")),
        "echo" => return Ok(dot_toggle(&mut settings.flags.echo, &args, ".echo on|off")),
        "changes" => return Ok(dot_changes(settings, &args)),
        "timer" => return Ok(dot_timer(settings, &args)),
        _ => unreachable!("resolved dot command"),
    }
    Ok(DotResult::Continue)
}

/// Handles the dot-commands added beyond the original core set. Returns
/// `None` when `command` is not one of them.
fn dot_command_extra(
    command: &str,
    args: &[String],
    pager: &mut Pager,
    settings: &mut Settings,
) -> Option<DotResult> {
    let argument = args.get(1).map(String::as_str);
    let result = match command {
        "print" => {
            outln!("{}", args[1..].join(" "));
            DotResult::Continue
        }
        "version" => {
            outln!("rusty-sqlite {}", env!("CARGO_PKG_VERSION"));
            outln!("rust engine, no external crates");
            DotResult::Continue
        }
        "databases" => dot_databases(pager, settings, args),
        "dbconfig" => dot_dbconfig(settings, args),
        "dbinfo" => dot_dbinfo(pager, settings, args),
        "dbtotxt" => dot_dbtotxt(pager, settings),
        "import" => dot_import(pager, settings, args),
        "cd" => dot_cd(args),
        "shell" | "system" => dot_shell(args),
        // The reference shell on this platform never reports CRLF as on; the
        // setting only matters for Windows text mode.
        "crlf" => {
            outln!("crlf is OFF");
            DotResult::Continue
        }
        // Accepted for script compatibility: the pager has no busy handler,
        // no progress handler and no statement scan statistics yet.
        "timeout" | "progress" | "scanstats" | "stats" => DotResult::Continue,
        "trace" => dot_trace(settings, args),
        "log" => dot_log(args),
        "limit" => dot_limit(settings, args),
        "parameter" => dot_parameter(settings, args),
        "save" | "backup" => dot_save(pager, settings, args),
        "recover" => dot_recover(pager),
        "restore" => dot_restore(pager, settings, args),
        "clone" => dot_clone(pager, settings, args),
        "fullschema" => dot_fullschema(pager, args),
        "vfslist" => {
            dot_vfslist();
            DotResult::Continue
        }
        "vfsname" => {
            outln!("unix");
            DotResult::Continue
        }
        "vfsinfo" => {
            dot_vfsinfo();
            DotResult::Continue
        }
        "prompt" => {
            if let Some(main) = args.get(1) {
                settings.prompt_main.clone_from(main);
            }
            if let Some(cont) = args.get(2) {
                settings.prompt_continue.clone_from(cont);
            }
            DotResult::Continue
        }
        "nonce" => {
            if argument.is_none() {
                eprintln!("Usage: .nonce NONCE");
                DotResult::Error
            } else {
                DotResult::Continue
            }
        }
        "eqp" => {
            if let Some(other) = argument
                && !matches!(other, "off" | "on" | "full" | "trace" | "trigger")
            {
                eprintln!("Usage: .eqp off|on|trace|trigger|full [OUTPUTFILE]");
                DotResult::Error
            } else {
                DotResult::Continue
            }
        }
        _ => return None,
    };
    Some(result)
}

/// Parses a shell boolean argument, reporting bad values like the shell.
fn boolean_value(arg: &str) -> bool {
    if let Some(number) = shell_integer(arg) {
        return (number & 0xffff_ffff) != 0;
    }
    if arg.eq_ignore_ascii_case("on") || arg.eq_ignore_ascii_case("yes") {
        return true;
    }
    if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("no") {
        return false;
    }
    eprintln!("ERROR: Not a boolean value: \"{arg}\". Assuming \"no\".");
    false
}

/// A C-style integer: decimal with an optional sign, or `0x` hexadecimal.
fn shell_integer(arg: &str) -> Option<i64> {
    let text = arg.trim();
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, text.strip_prefix('+').unwrap_or(text)),
    };
    if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16).ok().map(|value| sign * value)
    } else if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        digits.parse::<i64>().ok().map(|value| sign * value)
    } else {
        None
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// Handles `.bail on|off`, `.echo on|off` and similar single-flag commands.
fn dot_toggle(flag: &mut bool, args: &[String], usage: &str) -> DotResult {
    if args.len() == 2 {
        *flag = boolean_value(&args[1]);
        DotResult::Continue
    } else {
        eprintln!("Usage: {usage}");
        DotResult::Error
    }
}

/// Handles `.changes on|off`.
///
/// The engine does not expose per-statement change counts yet, so the flag is
/// accepted but no `changes:` line can be printed.
fn dot_changes(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() != 2 {
        eprintln!("Usage: .changes on|off");
        return DotResult::Error;
    }
    settings.flags.changes = boolean_value(&args[1]);
    if settings.flags.changes {
        eprintln!(
            "warning: .changes is not supported yet: the engine does not expose change counts"
        );
    }
    DotResult::Continue
}

/// Handles `.timer on|off|once`.
fn dot_timer(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() == 2 {
        settings.timer = if args[1] == "once" {
            TimerMode::Once
        } else if boolean_value(&args[1]) {
            TimerMode::On
        } else {
            TimerMode::Off
        };
        DotResult::Continue
    } else {
        eprintln!("Usage: .timer on|off|once");
        DotResult::Error
    }
}

/// Handles `.separator COL ?ROW?`.
fn dot_separator(settings: &mut Settings, args: &[String]) -> DotResult {
    let bad_count = args.len() < 2 || args.len() > 3;
    if bad_count {
        eprintln!("Usage: .separator COL ?ROW?");
        // Like the shell, still apply whatever arguments were given.
    }
    if let Some(column) = args.get(1) {
        settings.col_separator.clone_from(column);
    }
    if let Some(row) = args.get(2) {
        settings.row_separator.clone_from(row);
    }
    if bad_count {
        DotResult::Error
    } else {
        DotResult::Continue
    }
}

/// Handles `.nullvalue STRING`.
fn dot_nullvalue(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() == 2 {
        settings.nullvalue.clone_from(&args[1]);
        DotResult::Continue
    } else {
        eprintln!("Usage: .nullvalue STRING");
        DotResult::Error
    }
}

/// Handles `.width NUM1 NUM2 ...`; no arguments clears the widths.
fn dot_width(settings: &mut Settings, args: &[String]) {
    settings.widths = args[1..]
        .iter()
        .map(|arg| {
            let width = shell_integer(arg).unwrap_or(0);
            width.clamp(-10000, 10000) as i32
        })
        .collect();
}

/// Quotes a string the way the shell's `.show` does (C string escapes).
fn output_c_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{0c}' => out.push_str("\\f"),
            c if c.is_ascii() && !(0x20..0x7f).contains(&u32::from(c)) => {
                let _ = write!(out, "\\{:03o}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Handles `.show`: prints the current settings like the shell.
fn dot_show(settings: &Settings, args: &[String]) -> DotResult {
    if args.len() != 1 {
        eprintln!("Usage: .show");
        return DotResult::Error;
    }
    let headers = match titles_for(settings) {
        Titles::Always => "always",
        Titles::Yes => "on",
        Titles::No => "off",
    };
    let explain = if settings.explain == ExplainMode::Off {
        "off"
    } else {
        "auto"
    };
    let output = output_name();
    let output = if output.is_empty() {
        "stdout".to_owned()
    } else {
        output
    };
    outln!("{:>12}: {}", "echo", on_off(settings.flags.echo));
    outln!("{:>12}: {}", "eqp", "off");
    outln!("{:>12}: {explain}", "explain");
    outln!("{:>12}: {headers}", "headers");
    outln!("{:>12}: {}", "mode", settings.mode.name());
    outln!(
        "{:>12}: {}",
        "nullvalue",
        output_c_string(&settings.nullvalue)
    );
    outln!("{:>12}: {output}", "output");
    outln!(
        "{:>12}: {}",
        "colseparator",
        output_c_string(&settings.col_separator)
    );
    outln!(
        "{:>12}: {}",
        "rowseparator",
        output_c_string(&settings.row_separator)
    );
    outln!("{:>12}: {}", "stats", "off");
    let mut width = String::new();
    for value in &settings.widths {
        let _ = write!(width, "{value} ");
    }
    outln!("{:>12}: {width}", "width");
    outln!("{:>12}: {}", "filename", settings.db_filename);
    DotResult::Continue
}

/// Handles `.output ?FILE?` and `.once ?FILE?`.
fn dot_output(settings: &mut Settings, args: &[String], once: bool) -> DotResult {
    let mut target: Option<&str> = None;
    for arg in &args[1..] {
        if arg.starts_with('-') {
            eprintln!("unknown option: {arg}");
            return DotResult::Error;
        }
        if target.is_some() {
            eprintln!("surplus argument: {arg}");
            return DotResult::Error;
        }
        target = Some(arg);
    }
    let target = target.unwrap_or("stdout");
    if once && target == "memory" {
        eprintln!("cannot redirect to \"memory\"");
        return DotResult::Error;
    }
    if target == "memory" {
        // Capturing output in memory (and `--show`) is not implemented.
        eprintln!("Error: output to memory is not supported");
        return DotResult::Error;
    }
    if redirect_output(target).is_err() {
        eprintln!("Error: cannot write to \"{target}\"");
        return DotResult::Error;
    }
    settings.once_pending = if once { 2 } else { 0 };
    DotResult::Continue
}

/// Handles `.open ?OPTIONS? ?FILE?`: closes the database and reopens FILE.
fn dot_open(
    pager: &mut Pager,
    settings: &mut Settings,
    args: &[String],
) -> rusty_sqlite::Result<DotResult> {
    let mut new_flag = false;
    let mut readonly = false;
    let mut ifexists = false;
    let mut filename: Option<String> = None;
    for arg in &args[1..] {
        if arg.starts_with('-') {
            match arg.trim_start_matches('-') {
                "new" => new_flag = true,
                "readonly" => readonly = true,
                "ifexists" => ifexists = true,
                _ => {
                    eprintln!("unknown option: {arg}");
                    return Ok(DotResult::Error);
                }
            }
        } else if filename.is_some() {
            eprintln!("extra argument: \"{arg}\"");
            return Ok(DotResult::Error);
        } else {
            filename = Some(arg.clone());
        }
    }

    // Close the current database first (like the shell) so its file lock is
    // released before the replacement is opened. The in-memory pager is also
    // the fallback when the requested file cannot be opened.
    *pager = Pager::open_memory()?;

    let opened = match filename.as_deref() {
        None | Some(":memory:") => Pager::open_memory(),
        Some(name) => {
            if new_flag {
                let _ = std::fs::remove_file(name);
            }
            if readonly {
                Pager::open(name)
            } else if ifexists && !std::path::Path::new(name).exists() {
                Err(rusty_sqlite::Error::Message(format!(
                    "no such database: {name}"
                )))
            } else {
                Pager::open_or_create(name)
            }
        }
    };
    if let Ok(new_pager) = opened {
        *pager = new_pager;
        settings.db_filename = filename.unwrap_or_default();
    } else {
        if let Some(name) = &filename {
            eprintln!("Error: cannot open '{name}'");
        }
        settings.db_filename = String::new();
    }
    Ok(DotResult::Continue)
}

/// Handles `.mode MODE [TABLE]`.
fn set_mode(settings: &mut Settings, args: &[String]) -> rusty_sqlite::Result<()> {
    if let Some(name) = args.get(1) {
        let Some(mode) = Mode::parse(name) else {
            return Err(rusty_sqlite::Error::Message(format!(
                "unknown mode: {name} (use ascii, box, column, csv, html, insert, \
                 json, line, list, markdown, quote, table, tabs or tcl)"
            )));
        };
        settings.mode = mode;
        // A mode change resets the settings that mode defines; modes without
        // a separator keep the previous one, like the shell.
        mode.default_nullvalue().clone_into(&mut settings.nullvalue);
        if let Some(separator) = mode.default_col_separator() {
            separator.clone_into(&mut settings.col_separator);
        }
        if let Some(separator) = mode.default_row_separator() {
            separator.clone_into(&mut settings.row_separator);
        }
        if mode == Mode::Insert {
            settings.insert_table = args.get(2).cloned();
        }
    } else {
        let titles = match settings.headers {
            Some(Titles::No) | None => "",
            Some(Titles::Yes | Titles::Always) => " --titles on",
        };
        outln!(".mode {}{titles}", settings.mode.name());
    }
    Ok(())
}

/// Handles `.explain on|off|auto`.
fn set_explain(settings: &mut Settings, argument: Option<&str>) -> rusty_sqlite::Result<()> {
    settings.explain = match argument.map(str::to_ascii_lowercase).as_deref() {
        Some("on" | "yes" | "true" | "1") => ExplainMode::On,
        Some("off" | "no" | "false" | "0") => ExplainMode::Off,
        Some("auto") | None => ExplainMode::Auto,
        Some(other) => {
            return Err(rusty_sqlite::Error::Message(format!(
                "Not a boolean value: \"{other}\". Assuming \"no\"."
            )));
        }
    };
    Ok(())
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
        let values: Vec<String> = row.iter().map(|value| quote_value(value, "NULL")).collect();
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

/// `.databases`: the main database and every attached one. The shell shows
/// absolute paths, so the configured name is canonicalized when possible.
fn dot_databases(pager: &Pager, settings: &Settings, args: &[String]) -> DotResult {
    if args.len() != 1 {
        eprintln!("Usage: .databases");
        return DotResult::Error;
    }
    let main = display_path(&settings.db_filename);
    if main.is_empty() {
        outln!("main: ");
    } else {
        outln!("main: {main} r/w");
    }
    for database in pager.attached_databases() {
        let path = database
            .pager()
            .path()
            .map(|path| display_path(&path.display().to_string()))
            .unwrap_or_default();
        outln!("{}: {path} r/o", database.name());
    }
    DotResult::Continue
}

/// A path as the shell shows it: absolute when it can be resolved.
fn display_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    std::fs::canonicalize(path).map_or_else(|_| path.to_owned(), |path| path.display().to_string())
}

fn header_u16(page: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([page[offset], page[offset + 1]])
}

fn header_u32(page: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        page[offset],
        page[offset + 1],
        page[offset + 2],
        page[offset + 3],
    ])
}

/// `.dbinfo ?DB?`: header fields and object counts, like the shell.
fn dot_dbinfo(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    if args.len() > 2 {
        eprintln!("Usage: .dbinfo ?DB?");
        return DotResult::Error;
    }
    let name = args.get(1).map_or("main", String::as_str);
    let target = if name.eq_ignore_ascii_case("main") {
        pager
    } else if let Some(index) = pager.attached_index(name) {
        pager.attached_mut(index).expect("attached index is valid")
    } else {
        eprintln!("unable to read database header");
        return DotResult::Error;
    };

    let page = match target.read_page(1) {
        Ok(page) if page.len() > 100 => page,
        _ => {
            eprintln!("unable to read database header");
            return DotResult::Error;
        }
    };
    let mut page_size = u32::from(header_u16(&page, 16));
    if page_size == 1 {
        page_size = 65536;
    }
    let encoding = header_u32(&page, 56);
    let encoding = match encoding {
        1 => " (utf8)",
        2 => " (utf16le)",
        3 => " (utf16be)",
        _ => "",
    };
    outln!("{:<20} {page_size}", "database page size:");
    outln!("{:<20} {}", "write format:", page[18]);
    outln!("{:<20} {}", "read format:", page[19]);
    outln!("{:<20} {}", "reserved bytes:", page[20]);
    for (label, offset) in [
        ("file change counter:", 24),
        ("database page count:", 28),
        ("freelist page count:", 36),
        ("schema cookie:", 40),
        ("schema format:", 44),
        ("default cache size:", 48),
        ("autovacuum top root:", 52),
        ("incremental vacuum:", 64),
        ("text encoding:", 56),
        ("user version:", 60),
        ("application id:", 68),
        ("software version:", 96),
    ] {
        let value = header_u32(&page, offset);
        if offset == 48 {
            // A signed int in the header.
            outln!("{label:<20} {}", value as i32);
        } else if offset == 56 {
            outln!("{label:<20} {value}{encoding}");
        } else {
            outln!("{label:<20} {value}");
        }
    }

    let entries = schema::load(target).unwrap_or_default();
    for (label, kind) in [
        ("number of tables:", "table"),
        ("number of indexes:", "index"),
        ("number of triggers:", "trigger"),
        ("number of views:", "view"),
    ] {
        let count = entries.iter().filter(|entry| entry.kind == kind).count();
        outln!("{label:<20} {count}");
    }
    let schema_size: usize = entries
        .iter()
        .filter_map(|entry| entry.sql.as_ref())
        .map(String::len)
        .sum();
    outln!("{:<20} {schema_size}", "schema size:");
    // The shell reports the pager's data version; it is not a header field.
    outln!("{:<20} {}", "data version", settings.data_version);
    DotResult::Continue
}

/// `.cd DIRECTORY`.
fn dot_cd(args: &[String]) -> DotResult {
    let Some(directory) = args.get(1) else {
        eprintln!("Usage: .cd DIRECTORY");
        return DotResult::Error;
    };
    if std::env::set_current_dir(directory).is_ok() {
        DotResult::Continue
    } else {
        eprintln!("Cannot change to directory \"{directory}\"");
        DotResult::Error
    }
}

/// `.shell CMD ARGS...` / `.system CMD ARGS...`: run a command through the
/// shell. A non-zero exit status is reported but does not fail the session.
fn dot_shell(args: &[String]) -> DotResult {
    if args.len() < 2 {
        eprintln!("Usage: .shell CMD ARGS...");
        return DotResult::Error;
    }
    let command = args[1..].join(" ");
    // The child writes straight to the terminal, so flush buffered output
    // first to keep the two streams in order.
    flush_stdout();
    match std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&command)
        .status()
    {
        Ok(status) => {
            if let Some(code) = status.code()
                && code != 0
            {
                eprintln!("System command returns {}", code << 8);
            }
            DotResult::Continue
        }
        Err(err) => {
            eprintln!("Error: {err}");
            DotResult::Error
        }
    }
}

/// `.trace ?OPTIONS?`: echo each SQL statement before it runs.
fn dot_trace(settings: &mut Settings, args: &[String]) -> DotResult {
    // Like the shell: every non-option argument names an output file (so
    // `.trace off` really opens a file called "off"); options select what is
    // traced, which this engine only supports in its plain statement form.
    for arg in &args[1..] {
        if arg.starts_with('-') {
            match arg.trim_start_matches('-') {
                "expanded" | "normalized" | "plain" | "profile" | "row" | "stmt" | "close" => {}
                _ => {
                    eprintln!("Unknown option \"{arg}\" on \".trace\"");
                    return DotResult::Error;
                }
            }
        } else {
            settings.trace = Some(arg.clone());
        }
    }
    DotResult::Continue
}

/// Writes a traced statement to its destination.
fn trace_line(destination: &str, sql: &str) {
    let text = sql.trim_end_matches(['\r', '\n']);
    match destination {
        "stdout" => outln!("{text}"),
        "stderr" => eprintln!("{text}"),
        path => {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "{text}");
            }
        }
    }
}

/// `.log FILE|on|off`: accepted for compatibility. The engine has no log
/// events to report, so nothing is written.
fn dot_log(args: &[String]) -> DotResult {
    if args.len() < 2 {
        eprintln!("Usage: .log FILENAME");
        DotResult::Error
    } else {
        DotResult::Continue
    }
}

/// `.limit ?LIMIT? ?VALUE?`: display or record an `SQLITE_LIMIT_*` value. The
/// engine does not enforce these limits, so they are bookkeeping only.
fn dot_limit(settings: &mut Settings, args: &[String]) -> DotResult {
    match args.len() {
        1 => {
            for (name, value) in &settings.limits {
                outln!("{name:>20} {value}");
            }
            DotResult::Continue
        }
        2 => {
            let name = &args[1];
            match settings.limits.iter().find(|(known, _)| known == name) {
                Some((_, value)) => {
                    outln!("{name:>20} {value}");
                    DotResult::Continue
                }
                None => unknown_limit(name),
            }
        }
        _ => {
            let name = &args[1];
            let value = shell_integer(&args[2]).unwrap_or(0);
            match settings.limits.iter_mut().find(|(known, _)| known == name) {
                Some(slot) => {
                    slot.1 = value;
                    DotResult::Continue
                }
                None => unknown_limit(name),
            }
        }
    }
}

fn unknown_limit(name: &str) -> DotResult {
    eprintln!("unknown limit: \"{name}\"");
    eprintln!("enter \".limits\" with no arguments for a list.");
    DotResult::Error
}

/// The usage text of `.parameter`, printed for bad or missing sub-commands.
fn parameter_usage() -> DotResult {
    outln!(".parameter CMD ...       Manage SQL parameter bindings");
    outln!("   clear                   Erase all bindings");
    outln!("   init                    Initialize the TEMP table that holds bindings");
    outln!("   list                    List the current parameter bindings");
    outln!("   set PARAMETER VALUE     Given SQL parameter PARAMETER a value of VALUE");
    outln!("                           PARAMETER should start with one of: $ : @ ?");
    outln!("   unset PARAMETER         Remove PARAMETER from the binding table");
    DotResult::Error
}

/// `.parameter CMD ...`: manage the bindings used by later statements.
fn dot_parameter(settings: &mut Settings, args: &[String]) -> DotResult {
    match args.get(1).map(String::as_str) {
        Some("list") => {
            let mut bindings = settings.parameters.clone();
            bindings.sort_by(|left, right| left.0.cmp(&right.0));
            let width = bindings
                .iter()
                .map(|(name, _)| name.len())
                .max()
                .unwrap_or(0);
            for (name, value) in bindings {
                outln!("{name:<width$} {}", parameter_value(&value));
            }
            DotResult::Continue
        }
        Some("set") => {
            if args.len() < 4 {
                return parameter_usage();
            }
            let name = &args[2];
            if !valid_parameter_name(name) {
                return parameter_usage();
            }
            let value = parse_parameter_value(&args[3]);
            match settings
                .parameters
                .iter_mut()
                .find(|(known, _)| known == name)
            {
                Some(slot) => slot.1 = value,
                None => settings.parameters.push((name.clone(), value)),
            }
            DotResult::Continue
        }
        Some("unset") => {
            if args.len() < 3 {
                return parameter_usage();
            }
            settings.parameters.retain(|(name, _)| name != &args[2]);
            DotResult::Continue
        }
        Some("clear") => {
            settings.parameters.clear();
            DotResult::Continue
        }
        Some("init") => DotResult::Continue,
        _ => parameter_usage(),
    }
}

fn valid_parameter_name(name: &str) -> bool {
    name.len() > 1 && matches!(name.as_bytes()[0], b'$' | b':' | b'@' | b'?')
}

/// Parses a `.parameter set` value: an integer or real literal when it looks
/// like one, otherwise text.
fn parse_parameter_value(text: &str) -> Value {
    if let Some(integer) = shell_integer(text) {
        return Value::Integer(integer);
    }
    if let Ok(real) = text.parse::<f64>()
        && (text.contains('.') || text.contains('e') || text.contains('E'))
    {
        return Value::Real(real);
    }
    Value::Text(text.to_owned())
}

/// Renders a binding for `.parameter list`: text is single-quoted.
fn parameter_value(value: &Value) -> String {
    match value {
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Blob(bytes) => {
            let mut out = String::from("X'");
            for byte in bytes {
                let _ = write!(out, "{byte:02x}");
            }
            out.push('\'');
            out
        }
        other => other.to_cli_string(),
    }
}

/// Builds the executor's parameter set from the shell bindings.
fn build_params(bindings: &[(String, Value)]) -> Params {
    let mut params = Params::new();
    let mut positional: Vec<(usize, Value)> = Vec::new();
    for (name, value) in bindings {
        if let Some(rest) = name.strip_prefix('?') {
            if let Ok(index) = rest.parse::<usize>() {
                positional.push((index, value.clone()));
            }
        } else {
            params.bind(name.clone(), value.clone());
        }
    }
    positional.sort_by_key(|(index, _)| *index);
    let max = positional.last().map_or(0, |(index, _)| *index);
    for index in 1..=max {
        let value = positional
            .iter()
            .rev()
            .find(|(slot, _)| *slot == index)
            .map_or(Value::Null, |(_, value)| value.clone());
        params.push(value);
    }
    params
}

/// `.save FILE`, `.backup ?DB? FILE`: copy the current database to FILE.
fn dot_save(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    let mut positional = Vec::new();
    for arg in &args[1..] {
        if arg.starts_with('-') {
            eprintln!("unknown option: {arg}");
            return DotResult::Error;
        }
        positional.push(arg.as_str());
    }
    let (database, file) = match positional.as_slice() {
        [] => {
            eprintln!("missing FILENAME argument on .backup");
            return DotResult::Error;
        }
        [file] => ("main", *file),
        [database, file] => (*database, *file),
        _ => {
            eprintln!("Usage: .backup ?DB? FILE");
            return DotResult::Error;
        }
    };
    if !database.eq_ignore_ascii_case("main") {
        eprintln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let source = settings.db_filename.clone();
    if source.is_empty() {
        eprintln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let _ = pager.checkpoint();
    if std::fs::copy(&source, file).is_ok() {
        DotResult::Continue
    } else {
        eprintln!("Error: cannot open \"{file}\"");
        DotResult::Error
    }
}

/// `.restore ?DB? FILE`: replace the current database with FILE.
fn dot_restore(pager: &mut Pager, settings: &mut Settings, args: &[String]) -> DotResult {
    let (database, file) = match &args[1..] {
        [file] => ("main", file.as_str()),
        [database, file] => (database.as_str(), file.as_str()),
        _ => {
            eprintln!("Usage: .restore ?DB? FILE");
            return DotResult::Error;
        }
    };
    if !database.eq_ignore_ascii_case("main") || settings.db_filename.is_empty() {
        eprintln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    if !std::path::Path::new(file).exists() {
        eprintln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let target = settings.db_filename.clone();
    // Drop the old pager first so its file handles are closed.
    if let Ok(empty) = Pager::open_memory() {
        *pager = empty;
    } else {
        return DotResult::Error;
    }
    if std::fs::copy(file, &target).is_err() {
        eprintln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let _ = std::fs::remove_file(format!("{target}-wal"));
    let _ = std::fs::remove_file(format!("{target}-shm"));
    if let Ok(opened) = open_database(&target) {
        *pager = opened;
        DotResult::Continue
    } else {
        eprintln!("Error: cannot open \"{file}\"");
        DotResult::Error
    }
}

/// `.clone NEWDB`: copy the database into a new file.
fn dot_clone(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    let Some(file) = args.get(1) else {
        eprintln!("argv[2]: missing FILE argument");
        return DotResult::Error;
    };
    if args.len() > 2 {
        eprintln!("Usage: .clone NEWDB");
        return DotResult::Error;
    }
    if settings.db_filename.is_empty() {
        eprintln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let _ = pager.checkpoint();
    if std::fs::copy(&settings.db_filename, file).is_ok() {
        DotResult::Continue
    } else {
        eprintln!("Error: cannot open \"{file}\"");
        DotResult::Error
    }
}

/// `.fullschema ?--indent?`: the schema without internal objects, plus the
/// contents of any `sqlite_stat` tables.
fn dot_fullschema(pager: &mut Pager, args: &[String]) -> DotResult {
    if args.len() > 2 || (args.len() == 2 && args[1] != "--indent") {
        eprintln!("Usage: .fullschema ?--indent?");
        return DotResult::Error;
    }
    let entries = match schema::load(pager) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("error: {err}");
            return DotResult::Error;
        }
    };
    for entry in entries.iter() {
        if entry.name.starts_with("sqlite_") {
            continue;
        }
        if let Some(sql) = &entry.sql {
            outln!("{sql};");
        }
    }
    let stat_tables: Vec<&str> = entries
        .iter()
        .filter(|entry| is_stat_table(&entry.name))
        .map(|entry| entry.name.as_str())
        .collect();
    if stat_tables.is_empty() {
        outln!("/* No STAT tables available */");
        return DotResult::Continue;
    }
    outln!("ANALYZE sqlite_schema;");
    for table in stat_tables {
        let quoted = quote_identifier(table);
        let Ok(result) = executor::execute(pager, &format!("SELECT * FROM {quoted}")) else {
            continue;
        };
        for row in result.rows {
            let values: Vec<String> = row.iter().map(|value| quote_value(value, "NULL")).collect();
            outln!("INSERT INTO {quoted} VALUES({});", values.join(","));
        }
    }
    DotResult::Continue
}

/// `.recover`: emits SQL that rebuilds the database content from the schema
/// and the rows that can still be read, in the reference shell's shape.
fn dot_recover(pager: &mut Pager) -> DotResult {
    outln!(".dbconfig defensive off");
    outln!(".safe");
    outln!("BEGIN;");
    outln!("PRAGMA writable_schema = on;");
    outln!("PRAGMA foreign_keys = off;");
    let (encoding, page_size, auto_vacuum, user_version, application_id) = {
        let header = pager.header();
        let encoding = match header.text_encoding {
            PagerTextEncoding::Utf8 => "UTF-8",
            PagerTextEncoding::Utf16Le => "UTF-16le",
            PagerTextEncoding::Utf16Be => "UTF-16be",
        };
        let auto_vacuum = if header.incremental_vacuum != 0 {
            2
        } else {
            i64::from(header.largest_root_btree != 0)
        };
        (
            encoding,
            header.page_size,
            auto_vacuum,
            header.user_version,
            header.application_id,
        )
    };
    outln!("PRAGMA encoding = '{encoding}';");
    outln!("PRAGMA page_size = '{page_size}';");
    outln!("PRAGMA auto_vacuum = '{auto_vacuum}';");
    outln!("PRAGMA user_version = '{user_version}';");
    outln!("PRAGMA application_id = '{application_id}';");

    let entries = match schema::load(pager) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("error: {err}");
            return DotResult::Error;
        }
    };
    let mut tables: Vec<&schema::SchemaEntry> = entries
        .iter()
        .filter(|entry| entry.kind == "table" && entry.sql.is_some())
        .collect();
    // The shell creates sqlite_sequence first but fills it last.
    tables.sort_by_key(|entry| entry.name != "sqlite_sequence");
    for entry in &tables {
        outln!("{};", entry.sql.as_deref().unwrap_or_default());
    }
    for entry in tables
        .iter()
        .filter(|entry| entry.name != "sqlite_sequence")
        .chain(
            tables
                .iter()
                .filter(|entry| entry.name == "sqlite_sequence"),
        )
    {
        if let Err(err) = recover_table_rows(pager, entry) {
            eprintln!("error: {err}");
        }
    }
    for entry in entries.iter() {
        if entry.kind != "table"
            && let Some(sql) = &entry.sql
        {
            outln!("{sql};");
        }
    }
    outln!("PRAGMA writable_schema = off;");
    outln!("COMMIT;");
    DotResult::Continue
}

/// Emits `INSERT OR IGNORE` statements for every readable row of one table.
fn recover_table_rows(pager: &mut Pager, entry: &schema::SchemaEntry) -> rusty_sqlite::Result<()> {
    let table = &entry.name;
    let quoted = quote_identifier(table);
    if table == "sqlite_sequence" {
        outln!("DELETE FROM sqlite_sequence;");
    }
    let info = executor::execute(pager, &format!("PRAGMA table_info({quoted})"))?;
    let columns: Vec<(String, String, i64)> = info
        .rows
        .iter()
        .map(|row| {
            (
                row.get(1).map_or_else(String::new, Value::to_cli_string),
                row.get(2).map_or_else(String::new, Value::to_cli_string),
                value_i64(row.get(5)),
            )
        })
        .collect();
    let without_rowid = entry
        .sql
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("WITHOUT ROWID"));
    let pk_columns = columns.iter().filter(|(_, _, pk)| *pk > 0).count();
    let integer_pk = pk_columns == 1
        && columns
            .iter()
            .any(|(_, kind, pk)| *pk > 0 && kind.eq_ignore_ascii_case("INTEGER"));
    let include_rowid = !without_rowid && !integer_pk;

    let select = if include_rowid {
        format!("SELECT _rowid_, * FROM {quoted}")
    } else {
        format!("SELECT * FROM {quoted}")
    };
    let result = executor::execute(pager, &select)?;
    let label = table.replace('\'', "''");
    let mut names: Vec<String> = Vec::new();
    if include_rowid {
        names.push("_rowid_".to_owned());
    }
    for (name, _, _) in &columns {
        names.push(format!("'{}'", name.replace('\'', "''")));
    }
    for row in result.rows {
        let values: Vec<String> = row
            .iter()
            .map(|value| match value {
                // The recover output spells blob literals with a capital X.
                Value::Blob(_) => quote_value(value, "NULL").replacen("x'", "X'", 1),
                _ => quote_value(value, "NULL"),
            })
            .collect();
        outln!(
            "INSERT OR IGNORE INTO '{label}'({}) VALUES ({});",
            names.join(", "),
            values.join(", ")
        );
    }
    Ok(())
}

/// `.dbconfig ?NAME? ?VALUE?`: list or change connection settings.
fn dot_dbconfig(settings: &mut Settings, args: &[String]) -> DotResult {
    let width = settings
        .dbconfig
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);
    if args.len() == 1 {
        for (name, value) in &settings.dbconfig {
            outln!(" {name:>width$} {}", on_off(*value));
        }
        return DotResult::Continue;
    }
    let name = &args[1];
    let Some(slot) = settings
        .dbconfig
        .iter_mut()
        .find(|(known, _)| known == name)
    else {
        eprintln!("argv[2]: .dbconfig {name}");
        eprintln!("argv[2]:           ^--- unknown dbconfig");
        eprintln!("argv[2]: Enter \".dbconfig\" with no arguments for a list");
        return DotResult::Error;
    };
    if let Some(value) = args.get(2) {
        slot.1 = boolean_value(value);
    }
    outln!(" {name:>width$} {}", on_off(slot.1));
    DotResult::Continue
}

/// `.dbtotxt`: a hex dump of every non-zero 16-byte chunk of the database,
/// in the reference shell's line-oriented format.
fn dot_dbtotxt(pager: &mut Pager, settings: &Settings) -> DotResult {
    let path = settings.db_filename.clone();
    if path.is_empty() {
        eprintln!("Error: no database file");
        return DotResult::Error;
    }
    let name = std::path::Path::new(&path).file_name().map_or_else(
        || path.clone(),
        |file_name| file_name.to_string_lossy().into_owned(),
    );
    let page_size = pager.header().page_size as usize;
    let page_count = pager.db_size_pages();
    outln!(
        "| size {} pagesize {page_size} filename {name}",
        u64::from(page_count) * page_size as u64
    );
    for page_number in 1..=page_count {
        let Ok(page) = pager.read_page(page_number) else {
            continue;
        };
        let mut labelled = false;
        let mut offset = 0;
        while offset < page.len() {
            let end = (offset + 16).min(page.len());
            let chunk = &page[offset..end];
            if chunk.iter().any(|byte| *byte != 0) {
                if !labelled {
                    outln!(
                        "| page {page_number} offset {}",
                        (page_number as usize - 1) * page_size
                    );
                    labelled = true;
                }
                let mut hex = String::new();
                for byte in chunk {
                    let _ = write!(hex, "{byte:02x} ");
                }
                for _ in chunk.len()..16 {
                    hex.push_str("   ");
                }
                let ascii: String = chunk
                    .iter()
                    .map(|byte| match byte {
                        b' '..=b'~' if !matches!(byte, b'{' | b'}' | b'"' | b'\\') => {
                            char::from(*byte)
                        }
                        _ => '.',
                    })
                    .collect();
                outln!("| {offset:6}: {hex}  {ascii}");
            }
            offset = end;
        }
    }
    outln!("| end {name}");
    DotResult::Continue
}

/// `.import FILE TABLE`: reads FILE and inserts its rows into TABLE. A missing
/// TABLE is created from the first row, which becomes its column names.
fn dot_import(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    if args.len() < 3 {
        eprintln!("argv[2]: Missing TABLE argument\n");
        return DotResult::Error;
    }
    let file = &args[1];
    let table = &args[2];
    let Ok(content) = std::fs::read(file) else {
        eprintln!("argv[2]: cannot open \"{file}\"");
        return DotResult::Error;
    };
    let text = String::from_utf8_lossy(&content);
    let rows = parse_import_rows(&text, &settings.col_separator);
    let quoted = quote_identifier(table);

    let mut columns = match executor::execute(pager, &format!("SELECT * FROM {quoted} LIMIT 0")) {
        Ok(result) => result.columns.len(),
        Err(_) => 0,
    };
    let mut first_data_row = 0;
    if columns == 0 {
        let Some(first) = rows.first() else {
            return DotResult::Continue;
        };
        let names: Vec<String> = first.iter().map(|name| quote_identifier(name)).collect();
        if let Err(err) = executor::execute(
            pager,
            &format!("CREATE TABLE {quoted}({})", names.join(", ")),
        ) {
            eprintln!("{err}");
            return DotResult::Error;
        }
        columns = first.len();
        first_data_row = 1;
    }

    let placeholders = vec!["?"; columns].join(",");
    let insert = format!("INSERT INTO {quoted} VALUES({placeholders})");
    for (line, row) in rows.iter().enumerate().skip(first_data_row) {
        let number = line + 1;
        if row.len() > columns {
            eprintln!(
                "{file}:{number}: expected {columns} columns but found {} - extras ignored",
                row.len()
            );
        } else if row.len() < columns {
            eprintln!(
                "{file}:{number}: expected {columns} columns but found {} - filling the rest with NULL",
                row.len()
            );
        }
        let mut params = Params::new();
        for index in 0..columns {
            match row.get(index) {
                Some(value) => params.push(Value::Text(value.clone())),
                None => params.push(Value::Null),
            }
        }
        if let Err(err) = executor::execute_with_params(pager, &insert, &params) {
            eprintln!("{err}");
            return DotResult::Error;
        }
    }
    DotResult::Continue
}

/// Splits import data into rows and fields, honouring CSV double quotes and
/// embedded newlines. `separator` is the current column separator.
fn parse_import_rows(content: &str, separator: &str) -> Vec<Vec<String>> {
    let separator = separator.chars().next().unwrap_or(',');
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = content.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            c if c == separator => row.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows.retain(|row| !(row.len() == 1 && row[0].is_empty()));
    rows
}

/// `.vfslist`: the VFS stack. This engine has a single built-in VFS.
fn dot_vfslist() {
    outln!("vfs.zName      = \"unix\"  <--- CURRENT");
    outln!("vfs.iVersion   = 3");
    outln!("vfs.szOsFile   = 120");
    outln!("vfs.mxPathname = 512");
}

/// `.vfsinfo`: details of the current VFS.
fn dot_vfsinfo() {
    outln!("vfs.zName      = \"unix\"");
    outln!("vfs.iVersion   = 3");
    outln!("vfs.szOsFile   = 120");
    outln!("vfs.mxPathname = 512");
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
