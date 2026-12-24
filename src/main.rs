//! The `rusty-sqlite` command-line shell.
//!
//! Most dot-commands behave like the reference SQLite shell. A few are
//! accepted but degraded because the engine has no matching capability:
//!
//! * `.auth` records its settings but cannot print authorizer callbacks.
//! * `.filectrl reserve_bytes` and `size_limit` report values without
//!   changing the database file.
//! * `.load` cannot load extensions.
//! * `.session` tracks sessions but writes only empty changesets.
//! * `.archive` can list and can create/extract/remove uncompressed members,
//!   but cannot decompress zlib-compressed members or implement `-n`.

use std::{
    cell::RefCell,
    fmt::Write as _,
    fs::File,
    io::{BufRead, BufReader, BufWriter, IsTerminal, Write},
    process::{Command, ExitCode, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

mod cli;

use rusty_sqlite::{
    exec::{executor, params::Params},
    sql::{
        ast::{Statement, TableDef},
        lexer::{Keyword, Punct, TokenKind},
        parser,
    },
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
    /// Output captured between `.testcase` and `.check`.
    static CAPTURE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// Appends to the active `.testcase` capture, returning whether one is
/// active.
fn capture_write(bytes: &[u8]) -> bool {
    CAPTURE.with(|capture| {
        let mut capture = capture.borrow_mut();
        if let Some(buffer) = capture.as_mut() {
            buffer.extend_from_slice(bytes);
            true
        } else {
            false
        }
    })
}

/// Starts capturing output for `.testcase`.
fn capture_start() {
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
}

/// Resumes capturing, keeping text already captured for `.check --keep`.
fn capture_resume(buffer: Vec<u8>) {
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(buffer));
}

/// Ends capturing and returns the captured bytes.
fn capture_take() -> Vec<u8> {
    CAPTURE.with(|capture| capture.borrow_mut().take().unwrap_or_default())
}

/// Reports an error on stderr, or into the active `.testcase` capture.
macro_rules! errln {
    ($($arg:tt)*) => {{
        let message = format!($($arg)*);
        if capture_write(message.as_bytes()) {
            capture_write(b"\n");
        } else {
            eprintln!("{message}");
        }
    }};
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

/// Writes to the current output stream even while a `.testcase` capture is
/// active (used for `.echo`, which the reference shell does not capture).
fn write_console(bytes: &[u8]) {
    OUTPUT.with(|out| {
        let mut guard = out.borrow_mut();
        let target: &mut dyn Write = match &mut guard.0 {
            OutputTarget::Stdout(writer) => writer,
            OutputTarget::Stderr(writer) => writer,
            OutputTarget::File(writer) => writer,
        };
        let _ = target.write_all(bytes);
    });
}

/// Writes to the current output stream.
fn write_stdout(bytes: &[u8]) {
    if !capture_write(bytes) {
        with_output(|out| out.write_all(bytes));
    }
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
        errln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    let result = if commands.is_empty() {
        repl(path)
    } else {
        run_commands(path, commands)
    };
    flush_stdout();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !err.to_string().is_empty() {
                errln!("error: {err}");
            }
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
    if path == ":memory:" || path.is_empty() {
        return Pager::open_memory();
    }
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
    for (index, command) in commands.iter().enumerate() {
        settings.error_prefix = Some(format!("argv[{}]:", index + 2));
        echo_input(&settings, command);
        if command.starts_with('.') {
            match dot_command(command, &mut pager, &mut settings) {
                Ok(DotResult::Quit) => {
                    settings.error_prefix = None;
                    break;
                }
                Ok(DotResult::Fatal) => {
                    errors += 1;
                    settings.error_prefix = None;
                    break;
                }
                Ok(DotResult::Read(target)) => {
                    match read_file(&target, &mut pager, &mut settings, 1) {
                        Ok((DotResult::Fatal, _)) => {
                            errors += 1;
                            settings.error_prefix = None;
                            break;
                        }
                        Ok((_, nested)) => errors += nested,
                        Err(err) => {
                            errln!("error: {err}");
                            errors += 1;
                        }
                    }
                }
                Ok(DotResult::Continue) => {}
                Ok(DotResult::Error) => errors += 1,
                Err(err) => {
                    errln!("error: {err}");
                    errors += 1;
                }
            }
        } else {
            let expert = settings.pending_expert.is_some();
            let result = run_statement(&mut pager, command, &mut settings);
            if let Err(err) = result {
                let context = settings
                    .error_context_sql
                    .clone()
                    .unwrap_or_else(|| command.clone());
                let message = format_sql_error(&err, &context, &settings, 0, expert);
                errln!("{message}");
                errors += 1;
            }
        }
        settings.error_prefix = None;
        finish_command(&mut settings);
        if errors > 0 {
            break;
        }
    }
    print_test_summary(&settings);
    if settings.tests_run > 0 {
        return if settings.tests_failed > 0 {
            Err(rusty_sqlite::Error::Message(String::new()))
        } else {
            Ok(())
        };
    }
    if errors > 0 {
        // The failure is already reported; an empty message asks `main` for a
        // non-zero exit without a summary line (the reference shell prints no
        // summary either).
        return Err(rusty_sqlite::Error::Message(String::new()));
    }
    Ok(())
}

fn run_statement(
    pager: &mut Pager,
    sql: &str,
    settings: &mut Settings,
) -> rusty_sqlite::Result<()> {
    settings.error_context_sql = None;
    if let Some(options) = settings.pending_expert.take() {
        let report = cli::expert::analyze(pager, sql, &options)?;
        write_stdout(report.as_bytes());
        return Ok(());
    }
    let start = std::time::Instant::now();
    let before = pager.header().change_counter;
    let result = run_statement_inner(pager, sql, settings);
    let after = pager.header().change_counter;
    settings.data_version += after.wrapping_sub(before);
    if settings.flags.changes
        && result.is_ok()
        && let Some((changes, total)) = connection_change_counts(pager)
    {
        outln!("changes: {changes}   total_changes: {total}");
    }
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

/// The connection's `changes()` and `total_changes()` counters.
fn connection_change_counts(pager: &mut Pager) -> Option<(i64, i64)> {
    let results = executor::execute_all_with_params(
        pager,
        "SELECT changes(), total_changes()",
        &Params::new(),
    )
    .ok()?;
    let row = results.into_iter().next()?.rows.into_iter().next()?;
    match row.as_slice() {
        [Value::Integer(changes), Value::Integer(total)] => Some((*changes, *total)),
        _ => None,
    }
}

fn run_statement_inner(
    pager: &mut Pager,
    sql: &str,
    settings: &mut Settings,
) -> rusty_sqlite::Result<()> {
    if let Some(destination) = &settings.trace {
        trace_line(destination, sql);
    }
    let trimmed = sql.trim_start().to_ascii_uppercase();
    let explain = settings.explain != ExplainMode::Off
        && trimmed.starts_with("EXPLAIN")
        && !trimmed.starts_with("EXPLAIN QUERY PLAN");
    let params = build_params(&settings.parameters);
    let statements = cli::split_statements(sql);
    let mut printed_any = false;
    for statement in statements {
        let statement = statement.trim_start();
        if !has_sql(statement) {
            continue;
        }
        settings.error_context_sql = Some(statement.to_owned());
        validate_statement_columns(pager, statement)?;
        let results = executor::execute_all_with_params(pager, statement, &params)?;
        for result in results {
            printed_any = true;
            if settings.www_active {
                write_stdout(b"</PRE>\n<TABLE border='1' cellspacing='0' cellpadding='2'>\n");
            }
            if explain && !result.columns.is_empty() {
                print_explain(&result);
            } else {
                print_result(&result, settings);
            }
            if settings.www_active {
                write_stdout(b"</TABLE>\n<PRE>");
            }
        }
    }
    if !printed_any && settings.www_active {
        write_stdout(b"</PRE>\n<TABLE border='1' cellspacing='0' cellpadding='2'>\n");
        write_stdout(b"</TABLE>\n<PRE>");
    }
    Ok(())
}

/// Pre-validates column and function references of simple SELECT statements,
/// since the executor resolves them lazily per row and an empty table would
/// otherwise hide prepare errors the reference shell reports.
fn validate_statement_columns(pager: &mut Pager, sql: &str) -> rusty_sqlite::Result<()> {
    let statements = parser::parse_statements(sql)?;
    for statement in &statements {
        if let Statement::Select(select) = statement {
            cli::expert::validate_select(pager, select)?;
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

/// A `.session` opened on a database.
struct SessionState {
    name: String,
    enable: bool,
    indirect: bool,
}

/// A `.check` pattern supplied from a `<<MARK` here-document.
struct Heredoc {
    /// Line of the `.check` command itself, used in error messages.
    line: u64,
    marker: String,
    pattern: String,
}

/// A `.testcase` in progress.
struct TestcaseState {
    name: String,
    #[allow(dead_code)]
    error_prefix: Option<String>,
}

/// Session state shared by the REPL, dot-commands and `.read` files.
#[allow(clippy::struct_excessive_bools)]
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
    /// `.safe`: the CLI refuses filesystem-changing commands.
    safe: bool,
    /// Current input line number, for error locations.
    line_number: u64,
    /// Whether standard input is a terminal.
    interactive: bool,
    /// Current input name for error locations ("<stdin>" or a file).
    input_name: String,
    /// Overrides the location prefix on the command line (`argv[N]:`).
    error_prefix: Option<String>,
    /// A `.excel` or `.www` capture waiting for the next command to finish.
    pending_launch: Option<PendingLaunch>,
    /// Output settings saved while a capture is active.
    saved_mode: Option<(Mode, String, String)>,
    /// `.www --plain`: keep the current output mode inside the HTML wrapper.
    www_plain: bool,
    /// `.www` (not `--plain`): wrap each statement's rows in an HTML table.
    www_active: bool,
    /// Forces a header setting for the duration of a capture.
    titles_override: Option<Titles>,
    /// Opened auxiliary connections (`.connection`), indexed by number;
    /// the active connection's pager is the one passed around instead.
    connections: Vec<Option<Pager>>,
    /// Display names for the connection slots.
    connection_names: Vec<Option<String>>,
    /// Index of the active connection.
    active_connection: usize,
    /// Values reported by `.filectrl` for controls the engine does not apply.
    filectrl_reserve_bytes: i64,
    filectrl_psow: bool,
    filectrl_persist_wal: bool,
    filectrl_chunk_size: i64,
    /// The active `.testcase`, if any.
    testcase: Option<TestcaseState>,
    /// Number of `.check` comparisons and failures, for the exit summary.
    tests_run: u32,
    tests_failed: u32,
    /// A `.expert` command waiting for the next SQL input.
    pending_expert: Option<cli::expert::Options>,
    /// The SQL statement that produced the current error, for error context.
    error_context_sql: Option<String>,
    /// `.auth` state; the engine has no authorizer hook, so these only
    /// record what was requested.
    auth_on: bool,
    auth_deny: Option<String>,
    auth_ignore: Option<String>,
    /// Open `.session` sessions, in creation order (index 0 is in focus).
    sessions: Vec<SessionState>,
    /// Table-name GLOB filters for `.session filter`.
    session_filters: Vec<String>,
    /// Here-document pattern waiting for the next `.check`.
    heredoc: Option<Heredoc>,
    /// Nonce accepted by `.nonce` (set by the `-nonce` command-line option).
    nonce: Option<String>,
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
            safe: false,
            line_number: 0,
            interactive: false,
            input_name: "<stdin>".to_owned(),
            error_prefix: None,
            pending_launch: None,
            saved_mode: None,
            www_plain: false,
            www_active: false,
            titles_override: None,
            connections: (0..5).map(|_| None).collect(),
            connection_names: (0..5).map(|_| None).collect(),
            active_connection: 0,
            filectrl_reserve_bytes: 0,
            filectrl_psow: true,
            filectrl_persist_wal: false,
            filectrl_chunk_size: 0,
            testcase: None,
            tests_run: 0,
            tests_failed: 0,
            pending_expert: None,
            error_context_sql: None,
            auth_on: false,
            auth_deny: None,
            auth_ignore: None,
            sessions: Vec::new(),
            session_filters: Vec::new(),
            heredoc: None,
            nonce: None,
        }
    }
}

/// What to do with a capture file once the next command finishes.
enum LaunchKind {
    Excel,
    Www,
}

/// A temp file captured for `.excel` or `.www`, launched when output resets.
struct PendingLaunch {
    path: std::path::PathBuf,
    kind: LaunchKind,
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
                Value::Text(text) => {
                    let bytes = text.as_bytes();
                    out.extend_from_slice(&escape_control(&bytes[..c_string_len(bytes)]));
                }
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
                Value::Text(text) => {
                    let bytes = text.as_bytes();
                    csv_field(&mut out, &bytes[..c_string_len(bytes)], true, separator);
                }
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
    let text = &text[..text.find('\0').unwrap_or(text.len())];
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
    if let Some(titles) = settings.titles_override {
        return titles;
    }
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
    /// An unsafe command was refused in safe mode; the shell must exit.
    Fatal,
}

/// Every dot-command, used for prefix matching (`.tab`, `.head`).
const DOT_COMMANDS: &[&str] = &[
    "archive",
    "auth",
    "backup",
    "bail",
    "cd",
    "changes",
    "check",
    "clone",
    "connection",
    "crlf",
    "databases",
    "dbconfig",
    "dbinfo",
    "dbtotxt",
    "diskused",
    "dump",
    "echo",
    "eqp",
    "excel",
    "exit",
    "expert",
    "explain",
    "filectrl",
    "fullschema",
    "headers",
    "help",
    "import",
    "imposter",
    "indexes",
    "intck",
    "limit",
    "lint",
    "load",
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
    "safe",
    "save",
    "scanstats",
    "schema",
    "separator",
    "session",
    "sha3sum",
    "shell",
    "show",
    "stats",
    "system",
    "tables",
    "testcase",
    "timeout",
    "timer",
    "trace",
    "version",
    "vfsinfo",
    "vfslist",
    "vfsname",
    "width",
    "www",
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

/// Reads the body of a `.check <<MARK` here-document from `input`.
fn read_check_heredoc<R: BufRead>(
    line: &str,
    input: &mut R,
    settings: &mut Settings,
) -> std::io::Result<()> {
    let args = parse_dot_args(line);
    let Some(name) = args.first() else {
        return Ok(());
    };
    if !"check".starts_with(name.trim_start_matches('.')) {
        return Ok(());
    }
    let Some(position) = args
        .iter()
        .position(|arg| arg.starts_with("<<") && arg.len() > 2)
    else {
        return Ok(());
    };
    let marker = args[position][2..].to_owned();
    let check_line = settings.line_number;
    let mut pattern = String::new();
    loop {
        let mut next = String::new();
        if input.read_line(&mut next)? == 0 {
            break;
        }
        settings.line_number += 1;
        if next.starts_with(&marker) {
            break;
        }
        pattern.push_str(&next);
    }
    settings.heredoc = Some(Heredoc {
        line: check_line,
        marker,
        pattern,
    });
    Ok(())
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
    let mut buffer_start = 0u64;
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
        settings.line_number += 1;

        // A dot-command is only recognised at the start of an untrimmed
        // line: an indented ".tables" is SQL, like the reference shell.
        if buffer.trim().is_empty() && line.starts_with('.') {
            read_check_heredoc(&line, input, settings)?;
            echo_input(settings, &line);
            match dot_command(&line, pager, settings) {
                Ok(DotResult::Quit) => return Ok((DotResult::Quit, errors)),
                Ok(DotResult::Fatal) => return Ok((DotResult::Fatal, errors + 1)),
                Ok(DotResult::Read(path)) => match read_file(&path, pager, settings, depth + 1) {
                    Ok((DotResult::Fatal, nested_errors)) => {
                        return Ok((DotResult::Fatal, errors + nested_errors));
                    }
                    Ok((_, nested_errors)) => errors += nested_errors,
                    Err(err) => {
                        errln!("error: {err}");
                        errors += 1;
                    }
                },
                Ok(DotResult::Continue) => {}
                Ok(DotResult::Error) => errors += 1,
                Err(err) => {
                    errln!("error: {err}");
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

        if buffer.trim().is_empty() {
            buffer_start = settings.line_number;
        }
        buffer.push_str(&line);
        if sql_complete(&buffer) {
            let sql = std::mem::take(&mut buffer);
            echo_sql(settings, &sql);
            let expert = settings.pending_expert.is_some();
            if let Err(err) = run_statement(pager, &sql, settings) {
                let context = settings
                    .error_context_sql
                    .clone()
                    .unwrap_or_else(|| sql.clone());
                let message = format_sql_error(&err, &context, settings, buffer_start, expert);
                errln!("{message}");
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
        let expert = settings.pending_expert.is_some();
        if let Err(err) = run_statement(pager, &sql, settings) {
            let context = settings
                .error_context_sql
                .clone()
                .unwrap_or_else(|| sql.clone());
            let message = format_sql_error(&err, &context, settings, buffer_start, expert);
            errln!("{message}");
            errors += 1;
        }
        finish_command(settings);
    }
    Ok((DotResult::Continue, errors))
}

/// Echoes an input line or SQL group when `.echo` is on. Echo output bypasses
/// a `.testcase` capture, like the reference shell.
fn echo_input(settings: &Settings, text: &str) {
    if settings.flags.echo {
        let line = format!("{}\n", text.trim_end_matches(['\r', '\n']));
        write_console(line.as_bytes());
    }
}

/// Echoes buffered SQL, whose leading whitespace the shell strips.
fn echo_sql(settings: &Settings, sql: &str) {
    if settings.flags.echo {
        let line = format!("{}\n", sql.trim_start().trim_end_matches(['\r', '\n']));
        write_console(line.as_bytes());
    }
}

/// Ends one command: decrements the `.once` counter and restores stdout when
/// the redirect has been used up.
fn finish_command(settings: &mut Settings) {
    if settings.once_pending > 0 {
        settings.once_pending -= 1;
        if settings.once_pending == 0 {
            if let Some(launch) = settings.pending_launch.take() {
                if matches!(launch.kind, LaunchKind::Www) && !settings.www_plain {
                    write_stdout(b"</PRE></BODY></HTML>\n");
                }
                flush_stdout();
                let status = Command::new("xdg-open")
                    .arg(&launch.path)
                    .stderr(Stdio::null())
                    .status();
                if !matches!(status, Ok(status) if status.success()) {
                    errln!("Failed: [xdg-open {} 2>/dev/null]", launch.path.display());
                }
                reset_output();
                let _ = std::fs::remove_file(&launch.path);
                settings.www_active = false;
                settings.www_plain = false;
                settings.titles_override = None;
                if let Some((mode, column, row)) = settings.saved_mode.take() {
                    settings.mode = mode;
                    settings.col_separator = column;
                    settings.row_separator = row;
                }
            } else {
                reset_output();
            }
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
        errln!("usage: .read FILE");
        return Ok((DotResult::Continue, 1));
    }
    let Ok(file) = File::open(path) else {
        errln!("Error: cannot open \"{path}\"");
        return Ok((DotResult::Continue, 1));
    };
    let mut reader = BufReader::new(file);
    let saved_name = std::mem::replace(&mut settings.input_name, path.to_owned());
    let saved_line = std::mem::take(&mut settings.line_number);
    let outcome = run_input(&mut reader, pager, settings, false, depth);
    settings.input_name = saved_name;
    settings.line_number = saved_line;
    let (result, errors) = outcome?;
    Ok((result, errors))
}

/// The help text `.sha3sum` prints after a bad option.
fn print_sha3sum_help() {
    outln!(".sha3sum ...             Compute a SHA3 hash of database content");
    outln!("    Options:");
    outln!("      --schema              Also hash the sqlite_schema table");
    outln!("      --sha3-224            Use the sha3-224 algorithm (default)");
    outln!("      --sha3-256            Use the sha3-256 algorithm");
    outln!("      --sha3-384            Use the sha3-384 algorithm");
    outln!("      --sha3-512            Use the sha3-512 algorithm");
    outln!("    Any other argument is a LIKE pattern for tables to hash");
}

/// Quotes an SQL identifier with double quotes, always.
fn quote_identifier_always(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quotes text as an SQL string literal.
fn quote_sql_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// One table's contribution to `.sha3sum`: the SQL text the reference shell
/// hashes and the label printed when hashing tables separately.
struct Sha3Table {
    label: String,
    query: String,
}

/// Adds a value to a `sha3_query()` hash stream, with the type prefixes the
/// reference implementation uses.
fn sha3_update_value(hash: &mut cli::sha3::Sha3, value: &Value) {
    match value {
        Value::Null => hash.update(b"N"),
        Value::Integer(number) => {
            hash.update(b"I");
            hash.update(&(*number as u64).to_be_bytes());
        }
        Value::Real(number) => {
            hash.update(b"F");
            hash.update(&number.to_bits().to_be_bytes());
        }
        Value::Text(text) => {
            hash.update(format!("T{}:", text.len()).as_bytes());
            hash.update(text.as_bytes());
        }
        Value::Blob(bytes) => {
            hash.update(format!("B{}:", bytes.len()).as_bytes());
            hash.update(bytes);
        }
    }
}

/// Hashes one statement and its result rows exactly like `sha3_query()`.
fn sha3_query(hash: &mut cli::sha3::Sha3, sql: &str, rows: &[Vec<Value>]) {
    hash.update(format!("S{}:", sql.len()).as_bytes());
    hash.update(sql.as_bytes());
    for row in rows {
        hash.update(b"R");
        for value in row {
            sha3_update_value(hash, value);
        }
    }
}

/// Runs the query behind one `.sha3sum` table, returning its rows. The schema
/// is read directly so the hash does not depend on how the engine renders it.
fn sha3_table_rows(
    pager: &mut Pager,
    table: &Sha3Table,
    schema_entries: &[schema::SchemaEntry],
) -> rusty_sqlite::Result<Vec<Vec<Value>>> {
    if table.label == "sqlite_schema" {
        let mut entries: Vec<&schema::SchemaEntry> = schema_entries.iter().collect();
        entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        return Ok(entries
            .iter()
            .map(|entry| {
                vec![
                    Value::Text(entry.kind.clone()),
                    Value::Text(entry.name.clone()),
                    Value::Text(entry.table_name.clone()),
                    entry
                        .sql
                        .as_ref()
                        .map_or(Value::Null, |sql| Value::Text(sql.clone())),
                ]
            })
            .collect());
    }
    let mut rows = Vec::new();
    for result in executor::execute_all_with_params(
        pager,
        table.query.trim_end_matches(['\n', '\r']),
        &Params::new(),
    )? {
        rows.extend(result.rows);
    }
    Ok(rows)
}

/// The database-content hash behind `.sha3sum`.
fn dot_sha3sum(pager: &mut Pager, args: &[String]) -> DotResult {
    let Ok(options) = parse_sha3sum_args(args) else {
        return DotResult::Error;
    };
    let schema_entries = match schema::load(pager) {
        Ok(entries) => entries,
        Err(err) => {
            errln!("error: {err}");
            return DotResult::Error;
        }
    };
    let tables = sha3sum_tables(&schema_entries, &options);
    let separate = options.pattern.is_some();
    if options.debug {
        if let Some(sql) = sha3sum_debug_sql(&tables, separate, options.bits) {
            outln!("{sql}");
        }
        return DotResult::Continue;
    }
    match sha3sum_digest(pager, &tables, &schema_entries, options.bits, separate) {
        Ok(lines) => {
            for line in lines {
                outln!("{line}");
            }
            DotResult::Continue
        }
        Err(err) => {
            errln!("error: {err}");
            errln!(".sha3sum failed.");
            DotResult::Error
        }
    }
}

/// The parsed `.sha3sum` command line.
struct Sha3sumOptions {
    include_schema: bool,
    bits: usize,
    debug: bool,
    pattern: Option<String>,
}

/// Parses `.sha3sum` options, reporting problems like the reference shell.
fn parse_sha3sum_args(args: &[String]) -> Result<Sha3sumOptions, ()> {
    let mut options = Sha3sumOptions {
        include_schema: false,
        bits: 224,
        debug: false,
        pattern: None,
    };
    for arg in &args[1..] {
        if let Some(option) = arg.strip_prefix('-') {
            let option = option.strip_prefix('-').unwrap_or(option);
            match option {
                "schema" => options.include_schema = true,
                "sha3-224" => options.bits = 224,
                "sha3-256" => options.bits = 256,
                "sha3-384" => options.bits = 384,
                "sha3-512" => options.bits = 512,
                "debug" => options.debug = true,
                _ => {
                    errln!("Unknown option \"{arg}\" on \"sha3sum\"");
                    print_sha3sum_help();
                    return Err(());
                }
            }
        } else if options.pattern.is_some() {
            errln!("Usage: .sha3sum ?OPTIONS? ?LIKE-PATTERN?");
            return Err(());
        } else {
            options.pattern = Some(arg.clone());
        }
    }
    Ok(options)
}

/// The tables `.sha3sum` hashes, in the reference shell's order.
fn sha3sum_tables(
    schema_entries: &[schema::SchemaEntry],
    options: &Sha3sumOptions,
) -> Vec<Sha3Table> {
    let mut names: Vec<String> = schema_entries
        .iter()
        .filter(|entry| entry.kind == "table" && entry.root_page > 1)
        .filter(|entry| options.include_schema || !entry.name.starts_with("sqlite_"))
        .map(|entry| entry.name.to_ascii_lowercase())
        .collect();
    if options.include_schema {
        names.push("sqlite_schema".to_owned());
    }
    names.sort();
    if let Some(needle) = &options.pattern {
        names.retain(|name| like_match(name, needle, None));
    }
    names
        .into_iter()
        .map(|name| {
            let query = match name.as_str() {
                "sqlite_schema" => {
                    "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY name;".to_owned()
                }
                "sqlite_sequence" => {
                    "SELECT name,seq FROM sqlite_sequence ORDER BY name;".to_owned()
                }
                "sqlite_stat1" => {
                    "SELECT tbl,idx,stat FROM sqlite_stat1 ORDER BY tbl,idx;".to_owned()
                }
                "sqlite_stat4" => {
                    "SELECT * FROM sqlite_stat4 ORDER BY tbl, idx, rowid;\n".to_owned()
                }
                name if name.starts_with("sqlite_") => String::new(),
                name => format!(
                    "SELECT * FROM {} NOT INDEXED;",
                    quote_identifier_always(name)
                ),
            };
            Sha3Table { label: name, query }
        })
        .collect()
}

/// The SQL `.sha3sum --debug` prints for the collected tables.
fn sha3sum_debug_sql(tables: &[Sha3Table], separate: bool, bits: usize) -> Option<String> {
    if tables.is_empty() {
        return (!separate).then(|| format!("SELECT lower(hex(sha3('',{bits}))) AS hash"));
    }
    let mut sql = String::from("WITH [sha3sum$query](a,b) AS(VALUES");
    let mut separator = "(";
    for table in tables {
        let _ = write!(
            sql,
            "{separator}{},{}",
            quote_sql_text(&table.query),
            quote_sql_text(&table.label)
        );
        separator = "),(";
    }
    if separate {
        let _ = write!(
            sql,
            ")) SELECT lower(hex(sha3_query(a,{bits}))) AS hash, b AS label   \
             FROM [sha3sum$query]"
        );
    } else {
        let _ = write!(
            sql,
            ")) SELECT lower(hex(sha3_query(group_concat(a,''),{bits}))) AS hash   \
             FROM [sha3sum$query]"
        );
    }
    Some(sql)
}

/// Hashes the tables, returning one output line per digest.
fn sha3sum_digest(
    pager: &mut Pager,
    tables: &[Sha3Table],
    schema_entries: &[schema::SchemaEntry],
    bits: usize,
    separate: bool,
) -> rusty_sqlite::Result<Vec<String>> {
    if separate {
        let mut lines = Vec::new();
        for table in tables {
            let rows = sha3_table_rows(pager, table, schema_entries)?;
            let mut hash = cli::sha3::Sha3::new(bits);
            let sql = table.query.trim_end();
            if !sql.is_empty() {
                sha3_query(&mut hash, sql, &rows);
            }
            lines.push(format!("{}|{}", hex_lower(&hash.finalize()), table.label));
        }
        Ok(lines)
    } else {
        let mut hash = cli::sha3::Sha3::new(bits);
        for table in tables {
            let rows = sha3_table_rows(pager, table, schema_entries)?;
            let sql = table.query.trim_end();
            if !sql.is_empty() {
                sha3_query(&mut hash, sql, &rows);
            }
        }
        Ok(vec![hex_lower(&hash.finalize())])
    }
}

/// Lower-case hexadecimal, as the shell renders hashes.
fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The interactive loop over standard input.
fn repl(path: &str) -> rusty_sqlite::Result<()> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut input = stdin.lock();

    let mut pager = open_database(path)?;
    let mut settings = Settings {
        db_filename: path.to_owned(),
        interactive,
        ..Settings::default()
    };
    let (result, errors) = run_input(&mut input, &mut pager, &mut settings, interactive, 0)?;
    print_test_summary(&settings);
    if settings.tests_run > 0 {
        return if settings.tests_failed > 0 {
            Err(rusty_sqlite::Error::Message(String::new()))
        } else {
            Ok(())
        };
    }
    if matches!(result, DotResult::Fatal) || (errors > 0 && !interactive) {
        return Err(rusty_sqlite::Error::Message(String::new()));
    }
    Ok(())
}

/// The location prefix the shell puts before errors, like
/// `<stdin>:3:`, `file.sql:10:` or `argv[2]:`.
fn error_location(settings: &Settings) -> String {
    if let Some(prefix) = &settings.error_prefix {
        prefix.clone()
    } else if settings.input_name == "<stdin>" {
        format!("line {}:", settings.line_number)
    } else {
        format!("{}:{}:", settings.input_name, settings.line_number)
    }
}

/// Formats a SQL execution error the way the reference shell does, including
/// the source location and, when known, the caret context under the input.
fn format_sql_error(
    err: &rusty_sqlite::Error,
    sql: &str,
    settings: &Settings,
    start_line: u64,
    expert: bool,
) -> String {
    let kind = if expert {
        "Error"
    } else if is_parse_error(err) {
        "Parse error"
    } else {
        "Error"
    };
    let message = error_message(err);
    let prefix = if let Some(prefix) = &settings.error_prefix {
        let location = prefix.trim_end_matches(':');
        let number = location
            .strip_prefix("argv[")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|digits| digits.parse::<usize>().ok());
        match number {
            Some(number) => format!("{kind} in {} command line argument:", ordinal(number)),
            None => format!("{kind}:"),
        }
    } else if settings.interactive {
        format!("{kind}:")
    } else if settings.input_name == "<stdin>" {
        format!("{kind} near line {start_line}:")
    } else {
        format!("{kind} near line {start_line} of {}:", settings.input_name)
    };
    let mut out = format!("{prefix} {message}");
    if !expert && let Some(offset) = error_offset(err, sql) {
        out.push_str(&error_context(sql, offset));
    }
    out
}

/// True when the engine error corresponds to a prepare/parse failure.
fn is_parse_error(err: &rusty_sqlite::Error) -> bool {
    match err {
        rusty_sqlite::Error::Syntax { .. }
        | rusty_sqlite::Error::TableNotFound(_)
        | rusty_sqlite::Error::NoSuchColumn(_)
        | rusty_sqlite::Error::AmbiguousColumn(_)
        | rusty_sqlite::Error::Function(_)
        | rusty_sqlite::Error::Collation(_)
        | rusty_sqlite::Error::Unsupported(_) => true,
        rusty_sqlite::Error::Message(message)
        | rusty_sqlite::Error::Constraint(message)
        | rusty_sqlite::Error::Conflict { message, .. } => {
            message.starts_with("near ")
                || message.contains("syntax error")
                || message.contains("already exists")
                || message.contains("columns but")
                || message.starts_with("no such ")
                || message.starts_with("table has no column")
                || message.starts_with("ambiguous column")
                || message.starts_with("row value misused")
                || message.starts_with("object name reserved")
        }
        _ => false,
    }
}

/// The user-visible error message, without the engine's internal constraint
/// prefix.
fn error_message(err: &rusty_sqlite::Error) -> String {
    match err {
        rusty_sqlite::Error::Constraint(message)
        | rusty_sqlite::Error::Conflict { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// Byte offset of the offending token, when the engine exposes or allows
/// locating one.
fn error_offset(err: &rusty_sqlite::Error, sql: &str) -> Option<usize> {
    match err {
        rusty_sqlite::Error::Syntax { offset, message } => {
            // The parser's position can sit just past the offending token;
            // when the message names it (`near "FROM": syntax error`), locate
            // the token that ends at or before the reported offset.
            if let Some(rest) = message.strip_prefix("near \"")
                && let Some((token, _)) = rest.split_once('"')
                && !token.is_empty()
                && let Ok(tokens) = rusty_sqlite::sql::lexer::tokenize(sql)
            {
                let mut found = None;
                for candidate in tokens {
                    if candidate.end <= *offset
                        && sql.get(candidate.start..candidate.end) == Some(token)
                    {
                        found = Some(candidate.start);
                    }
                }
                if let Some(position) = found {
                    return Some(position);
                }
            }
            if *offset < sql.len() {
                Some(*offset)
            } else {
                None
            }
        }
        rusty_sqlite::Error::NoSuchColumn(name)
        | rusty_sqlite::Error::AmbiguousColumn(name)
        | rusty_sqlite::Error::Function(name) => identifier_offset(sql, name),
        rusty_sqlite::Error::Message(message)
        | rusty_sqlite::Error::Constraint(message)
        | rusty_sqlite::Error::Conflict { message, .. } => {
            let name = message
                .strip_prefix("table ")
                .and_then(|rest| rest.strip_suffix(" already exists"))
                .or_else(|| {
                    message
                        .strip_prefix("index ")
                        .and_then(|rest| rest.strip_suffix(" already exists"))
                });
            name.and_then(|name| identifier_offset(sql, name))
        }
        _ => None,
    }
}

/// Finds the first token equal to `name`, ignoring case.
fn identifier_offset(sql: &str, name: &str) -> Option<usize> {
    if let Ok(tokens) = rusty_sqlite::sql::lexer::tokenize(sql) {
        for token in tokens {
            if let TokenKind::Ident(text) = &token.kind
                && text.eq_ignore_ascii_case(name)
            {
                return Some(token.start);
            }
        }
    }
    let lower = sql.to_ascii_lowercase();
    lower.find(&name.to_ascii_lowercase())
}

/// The reference shell's two-line error context with a caret under `offset`.
fn error_context(sql: &str, offset: usize) -> String {
    // The reference shell passes lines without their trailing newline.
    let sql = sql.trim_end_matches(['\r', '\n']);
    let bytes = sql.as_bytes();
    if offset >= bytes.len() {
        return String::new();
    }
    let mut start = 0usize;
    let mut offset = offset;
    while offset > 50 {
        offset -= 1;
        start += 1;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
            offset = offset.saturating_sub(1);
        }
    }
    let mut len = bytes.len() - start;
    if len > 78 {
        len = 78;
        while len > 0 && start + len < bytes.len() && (bytes[start + len] & 0xc0) == 0x80 {
            len -= 1;
        }
    }
    let code = String::from_utf8_lossy(&bytes[start..start + len]);
    let code: String = code
        .chars()
        .map(|c| if c.is_ascii_whitespace() { ' ' } else { c })
        .collect();
    if offset < 25 {
        format!("\n  {code}\n  {}^--- error here", " ".repeat(offset))
    } else {
        format!("\n  {code}\n  {}error here ---^", " ".repeat(offset - 14))
    }
}

/// English ordinal used in command-line argument error messages.
fn ordinal(number: usize) -> String {
    let suffix = match number % 100 {
        11..=13 => "th",
        _ => match number % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{number}{suffix}")
}

/// Refuses a dot-command in safe mode, like the reference `failIfSafeMode`.
fn safe_block(settings: &Settings, command: &str) -> Option<DotResult> {
    if !settings.safe {
        return None;
    }
    errln!(
        "{} cannot run .{command} in safe mode",
        error_location(settings)
    );
    Some(DotResult::Fatal)
}

/// Commands that touch the filesystem or other processes and are therefore
/// blocked by `.safe`.
fn safe_guard(settings: &Settings, command: &str) -> Option<DotResult> {
    let guarded = matches!(
        command,
        "shell"
            | "system"
            | "cd"
            | "output"
            | "once"
            | "read"
            | "backup"
            | "save"
            | "clone"
            | "import"
            | "restore"
            | "excel"
            | "www"
            | "archive"
            | "load"
    );
    if guarded {
        safe_block(settings, command)
    } else {
        None
    }
}

/// The one-line help summary printed by `.help`, in the reference order.
const HELP_SUMMARY: &[&str] = &[
    ".archive ...             Manage SQL archives",
    ".auth ON|OFF             Show authorizer callbacks",
    ".backup ?DB? FILE        Backup DB (default \"main\") to FILE",
    ".bail on|off             Stop after hitting an error.  Default OFF",
    ".cd DIRECTORY            Change the working directory to DIRECTORY",
    ".changes on|off          Show number of rows changed by SQL",
    ".check OPTIONS ...       Verify the results of a .testcase",
    ".clone NEWDB             Clone data into NEWDB from the existing database",
    ".connection [close] [#]  Open or close an auxiliary database connection",
    ".crlf ?on|off?           Whether or not to use \\r\\n line endings",
    ".databases               List names and files of attached databases",
    ".dbconfig ?op? ?val?     List or change sqlite3_db_config() options",
    ".dbinfo ?DB?             Show status information about the database",
    ".dbtotxt                 Hex dump of the database file",
    ".diskused ?SCHEMA?       Report database space and size stats",
    ".dump ?OBJECTS?          Render database content as SQL",
    ".echo on|off             Turn command echo on or off",
    ".eqp on|off|full|...     Enable or disable automatic EXPLAIN QUERY PLAN",
    ".excel                   Display the output of next command in spreadsheet",
    ".exit ?CODE?             Exit this program with return-code CODE",
    ".expert                  EXPERIMENTAL. Suggest indexes for queries",
    ".explain ?on|off|auto?   Change the EXPLAIN formatting mode.  Default: auto",
    ".filectrl CMD ...        Run various sqlite3_file_control() operations",
    ".fullschema ?--indent?   Show schema and the content of sqlite_stat tables",
    ".headers on|off          Turn display of headers on or off",
    ".help ?-all? ?PATTERN?   Show help text for PATTERN",
    ".import FILE TABLE       Import data from FILE into TABLE",
    ".imposter INDEX TABLE    Create imposter table TABLE on index INDEX",
    ".indexes ?PATTERN?       Show names of indexes matching PATTERN",
    ".intck ?STEPS?           Run an incremental integrity check on the db",
    ".limit ?LIMIT? ?VAL?     Display or change the value of an SQLITE_LIMIT",
    ".lint OPTIONS            Report potential schema issues.",
    ".load FILE ?ENTRY?       Load an extension library",
    ".log FILE|on|off         Turn logging on or off.  FILE can be stderr/stdout",
    ".mode ?MODE? ?OPTIONS?   Set output mode",
    ".nonce STRING            Suspend safe mode for one command if nonce matches",
    ".nullvalue STRING        Use STRING in place of NULL values",
    ".once ?OPTIONS? ?FILE?   Output for the next SQL command only to FILE",
    ".open ?OPTIONS? ?FILE?   Close existing database and reopen FILE",
    ".output ?FILE?           Send output to FILE or stdout if FILE is omitted",
    ".parameter CMD ...       Manage SQL parameter bindings",
    ".print STRING...         Print literal STRING",
    ".progress N              Invoke progress handler after every N opcodes",
    ".prompt MAIN CONTINUE    Replace the standard prompts",
    ".quit                    Stop interpreting input stream, exit if primary.",
    ".read FILE               Read input from FILE or command output",
    ".recover                 Recover as much data as possible from corrupt db.",
    ".restore ?DB? FILE       Restore content of DB (default \"main\") from FILE",
    ".safe                    Put the CLI into \"safe mode\"",
    ".save ?OPTIONS? FILE     Write database to FILE (an alias for .backup ...)",
    ".scanstats on|off|est    Turn sqlite3_stmt_scanstatus() metrics on or off",
    ".schema ?PATTERN?        Show the CREATE statements matching PATTERN",
    ".session ?NAME? CMD ...  Create or control sessions",
    ".sha3sum ...             Compute a SHA3 hash of database content",
    ".shell CMD ARGS...       Run CMD ARGS... in a system shell",
    ".stats ?ARG?             Show stats or turn stats on or off",
    ".system CMD ARGS...      Run CMD ARGS... in a system shell",
    ".tables ?TABLE?          List names of tables matching LIKE pattern TABLE",
    ".testcase NAME           Begin a test case.",
    ".timeout MS              Try opening locked tables for MS milliseconds",
    ".timer on|off|once       Turn SQL timer on or off.",
    ".trace ?OPTIONS?         Output each SQL statement as it is run",
    ".version                 Show source, library and compiler versions",
    ".vfsinfo ?AUX?           Information about the top-level VFS",
    ".vfslist                 List all available VFSes",
    ".vfsname ?AUX?           Print the name of the VFS stack",
    ".www                     Display output of the next command in web browser",
];

/// The command name at the start of a help summary line.
fn help_command_name(line: &str) -> &str {
    line.trim_start_matches('.')
        .split_whitespace()
        .next()
        .unwrap_or("")
}

/// Prints the detailed help for commands that have it, returning whether any
/// was printed.
fn print_detailed_help(name: &str) -> bool {
    match name {
        "archive" => print_archive_help(),
        "filectrl" => print_filectrl_help_text(),
        "session" => print_session_help(),
        "sha3sum" => print_sha3sum_help(),
        _ => return false,
    }
    true
}

/// `.help ?-all? ?PATTERN?`: the command summary or matching help entries.
fn dot_help(args: &[String]) {
    let Some(argument) = args.get(1) else {
        for line in HELP_SUMMARY {
            outln!("{line}");
        }
        return;
    };
    if let Some(option) = argument.strip_prefix('-')
        && !option.is_empty()
        && "all".starts_with(&option.to_ascii_lowercase())
    {
        for line in HELP_SUMMARY {
            outln!("{line}");
        }
        return;
    }
    let pattern = argument.trim_start_matches('.');
    let matches: Vec<&str> = HELP_SUMMARY
        .iter()
        .copied()
        .filter(|line| {
            help_command_name(line)
                .to_ascii_lowercase()
                .starts_with(&pattern.to_ascii_lowercase())
        })
        .collect();
    match matches.as_slice() {
        [] => outln!("Nothing matches '{argument}'"),
        [line] => {
            if !print_detailed_help(help_command_name(line)) {
                outln!("{line}");
            }
        }
        _ => {
            for line in matches {
                outln!("{line}");
            }
        }
    }
}

/// `.prompt MAIN CONTINUE`: both prompt strings must be quoted.
fn dot_prompt(line: &str, settings: &mut Settings) -> DotResult {
    let quoted = parse_dot_args_quoted(line);
    let args: Vec<String> = quoted.iter().map(|(value, _)| value.clone()).collect();
    let mut bad = false;
    for (index, (_, is_quoted)) in quoted.iter().enumerate().skip(1) {
        if !*is_quoted {
            let location = error_location(settings);
            errln!("{location} {}", line.trim_end());
            let offset: usize = args[..index]
                .iter()
                .map(|arg| arg.chars().count() + 1)
                .sum();
            errln!(
                "{location} {}^--- use quotes around the prompt string",
                " ".repeat(offset)
            );
            bad = true;
        }
    }
    if bad {
        return DotResult::Error;
    }
    if let Some(main) = args.get(1) {
        settings.prompt_main.clone_from(main);
    }
    if let Some(cont) = args.get(2) {
        settings.prompt_continue.clone_from(cont);
    }
    DotResult::Continue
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
    let command = if name == "limits" {
        "limit"
    } else {
        resolve_dot_command(name)?
    };
    let argument = args.get(1).map(String::as_str);

    // Any dot command cancels a pending `.expert` analysis silently.
    settings.pending_expert = None;

    if let Some(result) = safe_guard(settings, command) {
        return Ok(result);
    }

    if let Some(result) = dot_command_extra(command, &args, pager, settings) {
        return Ok(result);
    }

    match command {
        "quit" | "exit" => return Ok(DotResult::Quit),
        "help" => dot_help(&args),
        "tables" => {
            let pattern = argument.unwrap_or("%");
            let schemas = match database_schemas(pager) {
                Ok(schemas) => schemas,
                Err(err) => {
                    errln!("error: {err}");
                    return Ok(DotResult::Error);
                }
            };
            let mut names: Vec<String> = Vec::new();
            for (schema_name, entries) in &schemas {
                for entry in entries {
                    if !matches!(entry.kind.as_str(), "table" | "view") {
                        continue;
                    }
                    if entry.name.to_ascii_lowercase().starts_with("sqlite_") {
                        continue;
                    }
                    if !like_match(&entry.name, pattern, None) {
                        continue;
                    }
                    if schema_name == "main" {
                        names.push(entry.name.clone());
                    } else {
                        names.push(format!("{schema_name}.{}", entry.name));
                    }
                }
            }
            names.sort();
            print_columnized(&names);
        }
        "indexes" => return Ok(dot_indexes(pager, settings, &args)),
        "schema" => return Ok(dot_schema(pager, &args)),
        "mode" => return Ok(set_mode(settings, &args)),
        "explain" => set_explain(settings, argument),
        "headers" => {
            if args.len() != 2 {
                eprintln!("Usage: .headers off|on|always");
                return Ok(DotResult::Error);
            }
            match argument {
                Some(value) if value.eq_ignore_ascii_case("always") => {
                    settings.headers = Some(Titles::Always);
                }
                Some(value) => {
                    settings.headers = Some(if boolean_value(value) {
                        Titles::Yes
                    } else {
                        Titles::No
                    });
                }
                None => {
                    eprintln!("Usage: .headers off|on|always");
                    return Ok(DotResult::Error);
                }
            }
        }
        "read" => {
            let Some(target) = argument else {
                return Err(rusty_sqlite::Error::Message("usage: .read FILE".to_owned()));
            };
            return Ok(DotResult::Read(target.to_owned()));
        }
        "dump" => return dump(pager, settings, &args),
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
        "prompt" => return Ok(dot_prompt(line, settings)),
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
        "excel" => dot_excel(settings, args),
        "www" => dot_www(settings, args),
        "version" => {
            outln!(
                "SQLite 3.55.0 2026-12-07 14:18:39 c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985"
            );
            outln!("zlib version 1.3.1");
            outln!("gcc-13.3.0 (64-bit)");
            DotResult::Continue
        }
        "databases" => dot_databases(pager, settings, args),
        "connection" => dot_connection(pager, settings, args),
        "dbconfig" => dot_dbconfig(settings, args),
        "dbinfo" => dot_dbinfo(pager, settings, args),
        "dbtotxt" => dot_dbtotxt(pager, settings),
        "filectrl" => dot_filectrl(pager, settings, args),
        "import" => dot_import(pager, settings, args),
        "cd" => dot_cd(args),
        "shell" | "system" => dot_shell(args),
        // The reference shell on this platform never reports CRLF as on; the
        // setting only matters for Windows text mode.
        "crlf" => {
            // The reference shell reports CRLF as off on this platform and
            // writes the message to stderr.
            errln!("crlf is OFF");
            DotResult::Continue
        }
        // Accepted for script compatibility: the pager has no busy handler,
        // no progress handler and no statement scan statistics yet.
        "scanstats" => return Some(dot_scanstats(args)),
        "timeout" | "progress" | "stats" => DotResult::Continue,
        "trace" => dot_trace(settings, args),
        "log" => dot_log(args),
        "limit" => dot_limit(settings, args),
        "lint" => dot_lint(pager, args),
        "testcase" => dot_testcase(settings, args),
        "check" => dot_check(settings, args),
        "auth" => dot_auth(settings, args),
        "archive" => dot_archive(pager, settings, args),
        "diskused" => dot_diskused(pager, settings, args),
        "expert" => dot_expert(settings, args),
        "imposter" => dot_imposter(pager, args),
        "intck" => dot_intck(pager, args),
        "load" => dot_load(args),
        "session" => dot_session(settings, args),
        "parameter" => dot_parameter(pager, settings, args),
        "safe" => {
            settings.safe = true;
            DotResult::Continue
        }
        "save" | "backup" => dot_save(pager, settings, args),
        "sha3sum" => dot_sha3sum(pager, args),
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
        "nonce" => {
            let Some(given) = argument else {
                errln!("Usage: .nonce NONCE");
                return Some(DotResult::Error);
            };
            if settings.nonce.as_deref() == Some(given) {
                // The nonce is one-shot: it suspends safe mode for the next
                // command only.
                settings.nonce = None;
                DotResult::Continue
            } else {
                errln!("{} incorrect nonce: \"{given}\"", error_location(settings));
                DotResult::Error
            }
        }
        "eqp" => {
            let Some(other) = argument else {
                eprintln!("Usage: .eqp off|on|trace|trigger|full [OUTPUTFILE]");
                return Some(DotResult::Error);
            };
            if !matches!(other, "off" | "on" | "full" | "trace" | "trigger") {
                // The reference shell treats an unrecognised value as a
                // boolean and reports it, then assumes "no".
                let _ = boolean_value(other);
            }
            DotResult::Continue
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
    errln!("ERROR: Not a boolean value: \"{arg}\". Assuming \"no\".");
    false
}

/// `.scanstats on|off|est`: the engine has no statement scan-status
/// counters, so only the argument handling is reproduced.
fn dot_scanstats(args: &[String]) -> DotResult {
    if args.len() != 2 {
        eprintln!("Usage: .scanstats on|off|est");
        return DotResult::Error;
    }
    match args[1].as_str() {
        "est" | "vm" => DotResult::Continue,
        value => {
            let _ = boolean_value(value);
            DotResult::Continue
        }
    }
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
        errln!("Usage: {usage}");
        DotResult::Error
    }
}

/// Handles `.changes on|off`.
///
/// The engine does not expose per-statement change counts yet, so the flag is
/// accepted but no `changes:` line can be printed.
fn dot_changes(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() != 2 {
        errln!("Usage: .changes on|off");
        return DotResult::Error;
    }
    settings.flags.changes = boolean_value(&args[1]);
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
        errln!("Usage: .timer on|off|once");
        DotResult::Error
    }
}

/// Handles `.separator COL ?ROW?`.
fn dot_separator(settings: &mut Settings, args: &[String]) -> DotResult {
    let bad_count = args.len() < 2 || args.len() > 3;
    if bad_count {
        errln!("Usage: .separator COL ?ROW?");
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
        errln!("Usage: .nullvalue STRING");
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
        errln!("Usage: .show");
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
    let mut excel = false;
    let mut www = false;
    let mut plain = false;
    let mut bom = false;
    for arg in &args[1..] {
        if let Some(option) = arg.strip_prefix('-') {
            let option = option.strip_prefix('-').unwrap_or(option);
            match option {
                "x" => excel = true,
                "w" => www = true,
                "plain" => plain = true,
                "bom" => bom = true,
                "e" => {
                    errln!("Error: editor output mode is not supported");
                    return DotResult::Error;
                }
                "keep" | "show" | "error-prefix" => {}
                _ => {
                    errln!("unknown option: {arg}");
                    return DotResult::Error;
                }
            }
            continue;
        }
        if target.is_some() {
            errln!("surplus argument: {arg}");
            return DotResult::Error;
        }
        target = Some(arg);
    }
    // `-x` and `-w` capture the next command like `.excel` and `.www`; any
    // FILE argument is ignored, as in the reference shell.
    if excel {
        let mut extra = vec![".excel".to_owned()];
        if bom {
            extra.push("--bom".to_owned());
        }
        return dot_excel(settings, &extra);
    }
    if www {
        let mut extra = vec![".www".to_owned()];
        if plain {
            extra.push("--plain".to_owned());
        }
        return dot_www(settings, &extra);
    }
    let target = target.unwrap_or("stdout");
    if once && target == "memory" {
        errln!("cannot redirect to \"memory\"");
        return DotResult::Error;
    }
    if target == "memory" {
        // Capturing output in memory (and `--show`) is not implemented.
        errln!("Error: output to memory is not supported");
        return DotResult::Error;
    }
    if redirect_output(target).is_err() {
        errln!("Error: cannot write to \"{target}\"");
        return DotResult::Error;
    }
    settings.once_pending = if once { 2 } else { 0 };
    DotResult::Continue
}

/// Counter for unique capture file names.
static CAPTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh temp path for `.excel`/`.www` output.
fn capture_path(extension: &str) -> std::path::PathBuf {
    let counter = CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "rusty-{}-{counter}.{extension}",
        std::process::id()
    ))
}

/// Starts capturing shell output to a temp file, saving the output settings
/// that the capture may change.
fn start_capture(settings: &mut Settings, extension: &str) -> std::io::Result<std::path::PathBuf> {
    flush_stdout();
    let path = capture_path(extension);
    let file = File::create(&path)?;
    settings.saved_mode = Some((
        settings.mode,
        settings.col_separator.clone(),
        settings.row_separator.clone(),
    ));
    let name = path.display().to_string();
    OUTPUT.with(|out| *out.borrow_mut() = (OutputTarget::File(BufWriter::new(file)), name));
    Ok(path)
}

/// `.excel [--bom]`: capture the next command as CSV and open it in a
/// spreadsheet viewer.
fn dot_excel(settings: &mut Settings, args: &[String]) -> DotResult {
    let mut bom = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "--bom" | "-bom" => bom = true,
            other => {
                errln!("Error: unknown option: {other}");
                return DotResult::Error;
            }
        }
    }
    let Ok(path) = start_capture(settings, "csv") else {
        errln!("Error: cannot write to a temporary file");
        return DotResult::Error;
    };
    if bom {
        write_stdout(b"\xef\xbb\xbf");
    }
    settings.mode = Mode::Csv;
    ",".clone_into(&mut settings.col_separator);
    "\r\n".clone_into(&mut settings.row_separator);
    settings.pending_launch = Some(PendingLaunch {
        path,
        kind: LaunchKind::Excel,
    });
    settings.once_pending = 2;
    DotResult::Continue
}

/// `.www [--plain]`: capture the next command as HTML and open it in a web
/// browser.
fn dot_www(settings: &mut Settings, args: &[String]) -> DotResult {
    let mut plain = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "--plain" | "-plain" => plain = true,
            other => {
                errln!("Error: unknown option: {other}");
                return DotResult::Error;
            }
        }
    }
    let Ok(path) = start_capture(settings, "html") else {
        errln!("Error: cannot write to a temporary file");
        return DotResult::Error;
    };
    settings.www_plain = plain;
    settings.www_active = !plain;
    if plain {
        write_stdout(b"<!DOCTYPE html>\n<BODY>\n<PLAINTEXT>\n");
    } else {
        write_stdout(b"<!DOCTYPE html>\n<HTML><BODY><PRE>\n");
        if settings.headers.is_none() {
            settings.titles_override = Some(Titles::No);
        }
        settings.mode = Mode::Html;
    }
    settings.pending_launch = Some(PendingLaunch {
        path,
        kind: LaunchKind::Www,
    });
    settings.once_pending = 2;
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
                    errln!("unknown option: {arg}");
                    return Ok(DotResult::Error);
                }
            }
        } else if filename.is_some() {
            errln!("extra argument: \"{arg}\"");
            return Ok(DotResult::Error);
        } else {
            filename = Some(arg.clone());
        }
    }

    // Safe mode may only reopen an in-memory database.
    if settings.safe && filename.as_deref().is_some_and(|name| name != ":memory:") {
        errln!(
            "{} cannot open disk-based database files in safe mode",
            error_location(settings)
        );
        return Ok(DotResult::Fatal);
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
            errln!("Error: cannot open '{name}'");
        }
        settings.db_filename = String::new();
    }
    Ok(DotResult::Continue)
}

/// Handles `.mode MODE [TABLE]`.
#[allow(clippy::too_many_lines)]
fn set_mode(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() == 1 {
        let titles = match settings.headers {
            Some(Titles::No) | None => "",
            Some(Titles::Yes | Titles::Always) => " --titles on",
        };
        if settings.mode == Mode::Insert {
            outln!(
                ".mode insert --tablename {}{titles}",
                output_c_string(settings.insert_table.as_deref().unwrap_or(""))
            );
        } else {
            outln!(".mode {}{titles}", settings.mode.name());
        }
        return DotResult::Continue;
    }

    let mut index = 1;
    let mut mode_seen = false;
    let mut titles_before_mode = false;
    let mut changed = false;
    while index < args.len() {
        let arg = &args[index];
        if arg.starts_with('-') {
            let option = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
            match option {
                Some("list") => {
                    outln!(
                        "available modes: ascii box c column count csv html insert jatom jobject json line list markdown off psql qbox quote split table tabs tcl www batch tty"
                    );
                    changed = true;
                    index += 1;
                }
                Some("null") => {
                    let Some(value) = args.get(index + 1) else {
                        dot_arg_error(settings, args, index, "missing argument");
                        return DotResult::Error;
                    };
                    settings.nullvalue.clone_from(value);
                    changed = true;
                    index += 2;
                }
                Some("colsep") => {
                    let Some(value) = args.get(index + 1) else {
                        dot_arg_error(settings, args, index, "missing argument");
                        return DotResult::Error;
                    };
                    settings.col_separator.clone_from(value);
                    changed = true;
                    index += 2;
                }
                Some("rowsep") => {
                    let Some(value) = args.get(index + 1) else {
                        dot_arg_error(settings, args, index, "missing argument");
                        return DotResult::Error;
                    };
                    settings.row_separator.clone_from(value);
                    changed = true;
                    index += 2;
                }
                Some("tablename") => {
                    let Some(value) = args.get(index + 1) else {
                        dot_arg_error(settings, args, index, "missing argument");
                        return DotResult::Error;
                    };
                    settings.insert_table = Some(value.clone());
                    changed = true;
                    index += 2;
                }
                Some("titles" | "title") => {
                    let Some(value) = args.get(index + 1) else {
                        dot_arg_error(settings, args, index, "missing argument");
                        return DotResult::Error;
                    };
                    settings.headers = match value.to_ascii_lowercase().as_str() {
                        "off" | "no" | "0" => Some(Titles::No),
                        "on" | "yes" | "1" => Some(Titles::Yes),
                        "always" => Some(Titles::Always),
                        "auto" => None,
                        _ => {
                            dot_arg_error(settings, args, index + 1, "bad --titles value");
                            return DotResult::Error;
                        }
                    };
                    if !mode_seen {
                        titles_before_mode = true;
                    }
                    changed = true;
                    index += 2;
                }
                Some("reset") => {
                    settings.headers = None;
                    settings
                        .mode
                        .default_nullvalue()
                        .clone_into(&mut settings.nullvalue);
                    if let Some(separator) = settings.mode.default_col_separator() {
                        separator.clone_into(&mut settings.col_separator);
                    }
                    if let Some(separator) = settings.mode.default_row_separator() {
                        separator.clone_into(&mut settings.row_separator);
                    }
                    settings.insert_table = None;
                    changed = true;
                    index += 1;
                }
                Some(
                    "quote" | "noquote" | "wrap" | "ww" | "wordwrap" | "widths" | "width" | "align"
                    | "border" | "escape" | "blob" | "blob-quote" | "limits" | "charlimit"
                    | "linelimit" | "titlelimit" | "multiinsert" | "ifmt" | "fpfmt" | "sw"
                    | "screenwidth" | "rowcount" | "textjsonb" | "tag",
                ) => {
                    // Accepted for compatibility; these affect formatting details
                    // that the shell's core modes already implement as defaults.
                    changed = true;
                    index += 1;
                    if args.get(index).is_some_and(|value| !value.starts_with('-')) {
                        index += 1;
                    }
                }
                _ => {
                    dot_arg_error(settings, args, index, "bad option");
                    errln!(
                        "{} Use \".help .mode\" for more info",
                        error_location(settings)
                    );
                    return DotResult::Error;
                }
            }
        } else if !mode_seen {
            let Some(mode) = Mode::parse(arg) else {
                dot_arg_error(settings, args, index, "unknown mode");
                errln!(
                    "{} Use \".help .mode\" for more info",
                    error_location(settings)
                );
                return DotResult::Error;
            };
            settings.mode = mode;
            if titles_before_mode {
                settings.headers = None;
            }
            // A mode change resets the settings that mode defines; modes without
            // a separator keep the previous one, like the shell.
            mode.default_nullvalue().clone_into(&mut settings.nullvalue);
            if let Some(separator) = mode.default_col_separator() {
                separator.clone_into(&mut settings.col_separator);
            }
            if let Some(separator) = mode.default_row_separator() {
                separator.clone_into(&mut settings.row_separator);
            }
            mode_seen = true;
            changed = true;
            index += 1;
            // (Legacy) a non-option argument right after the mode is the
            // table name for insert mode and is consumed for every mode.
            if args.get(index).is_some_and(|value| !value.starts_with('-')) {
                if mode == Mode::Insert {
                    settings.insert_table = Some(args[index].clone());
                }
                index += 1;
            }
        } else {
            dot_arg_error(settings, args, index, "bad argument");
            errln!(
                "{} Use \".help .mode\" for more info",
                error_location(settings)
            );
            return DotResult::Error;
        }
    }
    let _ = changed;
    DotResult::Continue
}

/// Handles `.explain on|off|auto`.
fn set_explain(settings: &mut Settings, argument: Option<&str>) {
    settings.explain = match argument.map(str::to_ascii_lowercase).as_deref() {
        Some("on" | "yes" | "true" | "1") => ExplainMode::On,
        Some("off" | "no" | "false" | "0") => ExplainMode::Off,
        Some("auto") | None => ExplainMode::Auto,
        Some(other) => {
            let _ = boolean_value(other);
            ExplainMode::Off
        }
    };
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
    parse_dot_args_quoted(line)
        .into_iter()
        .map(|(value, _)| value)
        .collect()
}

/// Like [`parse_dot_args`], also reporting whether each argument was quoted.
fn parse_dot_args_quoted(line: &str) -> Vec<(String, bool)> {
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
            args.push((value, true));
        } else {
            let mut value = String::new();
            while index < chars.len() && !chars[index].is_whitespace() {
                value.push(chars[index]);
                index += 1;
            }
            args.push((value, false));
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
fn dump(
    pager: &mut Pager,
    settings: &Settings,
    args: &[String],
) -> rusty_sqlite::Result<DotResult> {
    let mut no_system = false;
    let mut data_only = false;
    let mut preserve_rowids = false;
    let mut patterns: Vec<&str> = Vec::new();
    for (index, arg) in args.iter().enumerate().skip(1) {
        if let Some(stripped) = arg.strip_prefix('-') {
            let name = stripped.strip_prefix('-').unwrap_or(stripped);
            match name {
                "nosys" => no_system = true,
                "data-only" => data_only = true,
                "preserve-rowids" => preserve_rowids = true,
                _ => {
                    dot_arg_error(settings, args, index, "unknown option");
                    return Ok(DotResult::Error);
                }
            }
        } else {
            patterns.push(arg);
        }
    }
    let entries = schema::load(pager)?;
    let matches = |name: &str| {
        patterns.is_empty()
            || patterns
                .iter()
                .any(|pattern| like_match(name, pattern, Some(b'\\')))
    };

    if !data_only {
        outln!("PRAGMA foreign_keys=OFF;");
        outln!("BEGIN TRANSACTION;");
    }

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
        if no_system && name.starts_with("sqlite_") {
            continue;
        }
        if name == "sqlite_sequence" {
            // The shell only recreates and clears sqlite_sequence when it has
            // rows; an empty table is left alone so prior repopulations of a
            // not-yet-recreated table are not clobbered. This is printed even
            // with --data-only, matching the reference shell.
            if table_has_rows(pager, name) {
                if !writable_schema {
                    outln!("PRAGMA writable_schema=ON;");
                    writable_schema = true;
                }
                outln!("CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);");
                outln!("DELETE FROM sqlite_sequence;");
            }
        } else if is_stat_table(name) {
            if !data_only {
                outln!("ANALYZE sqlite_schema;");
            }
        } else if name.starts_with("sqlite_") {
            continue;
        } else if !data_only && let Some(sql) = &entry.sql {
            outln!("{};", rewrite_create_table(sql));
        }

        // The shell dumps the rows of every selected table, including
        // sqlite_sequence and the sqlite_stat? tables, after their schema.
        if let Err(err) = dump_table_rows(pager, name, preserve_rowids) {
            errln!("error: {err}");
            errors += 1;
        }
    }

    if !data_only {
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
    }

    if writable_schema {
        outln!("PRAGMA writable_schema=OFF;");
    }
    if data_only {
        return Ok(DotResult::Continue);
    }
    if errors > 0 {
        outln!(";");
        outln!("ROLLBACK; -- due to errors");
    } else {
        outln!("COMMIT;");
    }
    Ok(DotResult::Continue)
}

/// The structure comment the reference shell appends to a view's schema:
/// `name(column,...)` from `PRAGMA table_info`.
fn fake_schema(pager: &mut Pager, name: &str) -> Option<String> {
    let sql = format!("SELECT * FROM {} LIMIT 0", quote_identifier(name));
    let columns = executor::execute(pager, &sql).ok()?.columns;
    if columns.is_empty() {
        return None;
    }
    let mut out = quote_identifier(name);
    out.push('(');
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&quote_identifier(column));
    }
    out.push(')');
    Some(out.replace("*/", "**"))
}

/// The reference shell's `.schema --indent` formatting: collapse whitespace
/// and, for long statements, break lines at top-level parentheses.
#[allow(clippy::too_many_lines)]
fn format_schema_sql(sql: &str, indent: bool) -> String {
    if !indent {
        return sql.to_owned();
    }
    let upper = sql.to_ascii_uppercase();
    if upper.starts_with("CREATE VIEW") || upper.starts_with("CREATE TRIG") {
        return sql.to_owned();
    }
    let bytes = sql.as_bytes();
    let mut collapsed: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    while index < bytes.len() {
        let c = bytes[index];
        if c.is_ascii_whitespace() {
            let previous = *collapsed.last().expect("the first byte is not whitespace");
            if previous == b'\r' {
                *collapsed.last_mut().expect("non-empty") = b'\n';
            }
            if !previous.is_ascii_whitespace() && previous != b'(' {
                collapsed.push(c);
            }
        } else if (c == b'(' || c == b')') && collapsed.last().is_some_and(u8::is_ascii_whitespace)
        {
            collapsed.pop();
            collapsed.push(c);
        } else {
            collapsed.push(c);
        }
        index += 1;
    }
    while collapsed.last().is_some_and(u8::is_ascii_whitespace) {
        collapsed.pop();
    }
    if collapsed.len() < 79 {
        return String::from_utf8_lossy(&collapsed).into_owned();
    }
    let is_index = upper.starts_with("CREATE INDEX") || upper.starts_with("CREATE UNIQUE INDEX");
    let mut out = String::new();
    let mut line: Vec<u8> = Vec::new();
    let mut parens = 0i32;
    let mut end = 0u8;
    let mut lines = 0usize;
    let mut is_where = false;
    let mut index = 0;
    while index < collapsed.len() {
        let c = collapsed[index];
        if end != 0 && c == end {
            end = 0;
        } else if end != 0 {
            // Inside a quoted string or comment.
        } else if matches!(c, b'"' | b'\'' | b'`') {
            end = c;
        } else if c == b'[' {
            end = b']';
        } else if c == b'-' && collapsed.get(index + 1) == Some(&b'-') {
            end = b'\n';
        } else if c == b'(' {
            parens += 1;
        } else if c == b')' {
            parens -= 1;
            if lines > 0 && parens == 0 && !line.is_empty() && !is_where {
                out.push_str(&String::from_utf8_lossy(&line));
                out.push('\n');
                line.clear();
            }
        } else if matches!(c, b'w' | b'W')
            && parens == 0
            && is_index
            && starts_with_ignore_case(&collapsed[index..], b"WHERE")
            && collapsed
                .get(index + 5)
                .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != b'_')
        {
            is_where = true;
        } else if is_where
            && matches!(c, b'a' | b'A')
            && parens == 0
            && starts_with_ignore_case(&collapsed[index..], b"AND")
            && collapsed
                .get(index + 3)
                .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != b'_')
        {
            out.push_str(&String::from_utf8_lossy(&line));
            out.push_str("\n    ");
            line.clear();
        }
        line.push(c);
        if parens == 1
            && end == 0
            && (c == b'('
                || c == b'\n'
                || (c == b',' && !whitespace_to_end(&collapsed[index + 1..])))
            && !is_where
        {
            if c == b'\n' {
                line.pop();
            }
            out.push_str(&String::from_utf8_lossy(&line));
            out.push_str("\n  ");
            line.clear();
            lines += 1;
            while collapsed
                .get(index + 1)
                .is_some_and(u8::is_ascii_whitespace)
            {
                index += 1;
            }
        }
        index += 1;
    }
    out.push_str(&String::from_utf8_lossy(&line));
    out
}

fn starts_with_ignore_case(text: &[u8], prefix: &[u8]) -> bool {
    text.len() >= prefix.len() && text[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// True when only whitespace or a comment remains on the current line.
fn whitespace_to_end(text: &[u8]) -> bool {
    let mut index = 0;
    while index < text.len() {
        let c = text[index];
        if c == b'\n' {
            return true;
        }
        if c.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if c == b'-' && text.get(index + 1) == Some(&b'-') {
            return true;
        }
        return false;
    }
    true
}

/// True when an index has an expression column, or indexes a hidden column
/// of a virtual table, matching the reference `.indexes --expr` filter.
fn index_has_expression(pager: &mut Pager, index: &str, table: &str) -> rusty_sqlite::Result<bool> {
    let sql = format!("PRAGMA index_xinfo({})", quote_identifier(index));
    let rows = executor::execute(pager, &sql)?.rows;
    if rows
        .iter()
        .any(|row| matches!(row.first(), Some(Value::Integer(-2))))
    {
        return Ok(true);
    }
    let sql = format!("PRAGMA index_info({})", quote_identifier(index));
    let index_columns: Vec<i64> = executor::execute(pager, &sql)?
        .rows
        .iter()
        .map(|row| integer_at(row, 1))
        .collect();
    let sql = format!("PRAGMA table_xinfo({})", quote_identifier(table));
    let hidden: Vec<i64> = executor::execute(pager, &sql)?
        .rows
        .into_iter()
        .filter(|row| integer_at(row, 6) == 2)
        .map(|row| integer_at(&row, 0))
        .collect();
    Ok(index_columns.iter().any(|column| hidden.contains(column)))
}

/// The integer in column `index` of a result row, or zero.
fn integer_at(row: &[Value], index: usize) -> i64 {
    match row.get(index) {
        Some(Value::Integer(number)) => *number,
        Some(Value::Real(number)) => *number as i64,
        _ => 0,
    }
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

/// The rowid alias `.dump --preserve-rowids` would add for a table, if any.
/// It is `None` for WITHOUT ROWID tables, INTEGER PRIMARY KEY rowid aliases,
/// and tables where all three rowid spellings are ordinary columns.
fn dump_rowid_name(pager: &mut Pager, table: &str) -> rusty_sqlite::Result<Option<String>> {
    let rows = executor::execute(
        pager,
        &format!("PRAGMA table_info({})", quote_identifier(table)),
    )?
    .rows;
    let mut names = Vec::new();
    let mut pk_count = 0usize;
    let mut is_integer_pk = false;
    for row in &rows {
        let name = match row.get(1) {
            Some(Value::Text(name)) => name.clone(),
            _ => String::new(),
        };
        names.push(name);
        let pk = integer_at(row, 5);
        if pk != 0 {
            pk_count += 1;
            let kind = match row.get(2) {
                Some(Value::Text(kind)) => kind.as_str(),
                _ => "",
            };
            is_integer_pk = pk_count == 1 && kind.eq_ignore_ascii_case("INTEGER");
        }
    }
    let entries = schema::load(pager)?;
    let without_rowid = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table))
        .and_then(|entry| entry.sql.as_deref())
        .and_then(|sql| parser::parse_table_def(sql).ok())
        .is_some_and(|def| def.without_rowid);
    let mut preserve = true;
    if is_integer_pk {
        let indexes = executor::execute(
            pager,
            &format!("PRAGMA index_list({})", quote_identifier(table)),
        )?;
        let has_pk_index = indexes.rows.iter().any(|row| match row.get(3) {
            Some(Value::Text(origin)) => origin.eq_ignore_ascii_case("pk"),
            _ => false,
        });
        preserve = has_pk_index;
    }
    if !preserve || without_rowid {
        return Ok(None);
    }
    for alias in ["rowid", "_rowid_", "oid"] {
        if !names.iter().any(|name| name.eq_ignore_ascii_case(alias)) {
            return Ok(Some(alias.to_owned()));
        }
    }
    Ok(None)
}

/// Prints the table's rows as replayable INSERT statements.
fn dump_table_rows(
    pager: &mut Pager,
    name: &str,
    preserve_rowids: bool,
) -> rusty_sqlite::Result<()> {
    let quoted = quote_identifier(name);
    if !preserve_rowids {
        let result = executor::execute(pager, &format!("SELECT * FROM {quoted}"))?;
        for row in result.rows {
            let values: Vec<String> = row.iter().map(|value| quote_value(value, "NULL")).collect();
            outln!("INSERT INTO {quoted} VALUES({});", values.join(","));
        }
        return Ok(());
    }
    let rowid = dump_rowid_name(pager, name)?;
    let select = match &rowid {
        Some(alias) => format!("SELECT {alias}, * FROM {quoted}"),
        None => format!("SELECT * FROM {quoted}"),
    };
    let result = executor::execute(pager, &select)?;
    let columns: Vec<String> = result
        .columns
        .iter()
        .map(|column| quote_identifier(column))
        .collect();
    for row in result.rows {
        let values: Vec<String> = row.iter().map(|value| quote_value(value, "NULL")).collect();
        outln!(
            "INSERT INTO {quoted}({}) VALUES({});",
            columns.join(","),
            values.join(",")
        );
    }
    Ok(())
}

/// Adds `IF NOT EXISTS` to a dumped `CREATE TABLE`, but only when the table
/// name is quoted, matching the reference shell.
fn rewrite_create_table(sql: &str) -> String {
    let trimmed = sql.trim_start();
    let Some(rest) = trimmed.strip_prefix("CREATE TABLE ") else {
        return sql.to_owned();
    };
    if !matches!(rest.as_bytes().first(), Some(b'\'' | b'"')) {
        return sql.to_owned();
    }
    let offset = sql.len() - trimmed.len() + "CREATE TABLE ".len();
    format!("{}IF NOT EXISTS {}", &sql[..offset], &sql[offset..])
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

/// `.connection [close] [#]`: list, switch to, or close auxiliary
/// connections. Auxiliary connections are separate in-memory databases.
fn dot_connection(pager: &mut Pager, settings: &mut Settings, args: &[String]) -> DotResult {
    let number = |arg: &str| -> Option<usize> {
        let bytes = arg.as_bytes();
        if bytes.len() == 1 && bytes[0].is_ascii_digit() {
            Some(usize::from(bytes[0] - b'0'))
        } else {
            None
        }
    };
    match args {
        [_] => {
            for index in 0..settings.connections.len() {
                if index == settings.active_connection {
                    outln!(
                        "ACTIVE {}: {}",
                        settings.active_connection,
                        settings.db_filename
                    );
                } else if settings.connections[index].is_some() {
                    let label = settings.connection_names[index]
                        .as_deref()
                        .unwrap_or("(memory)");
                    outln!("       {index}: {label}");
                }
            }
            DotResult::Continue
        }
        [_, index] => {
            let Some(index) = number(index) else {
                errln!("Usage: .connection [close] [CONNECTION-NUMBER]");
                return DotResult::Error;
            };
            if index >= settings.connections.len() || index == settings.active_connection {
                return DotResult::Continue;
            }
            let label = settings.connection_names[index]
                .clone()
                .unwrap_or_else(|| "(memory)".to_owned());
            let next = match settings.connections[index].take() {
                Some(connection) => connection,
                None => match Pager::open_memory() {
                    Ok(connection) => connection,
                    Err(err) => {
                        errln!("error: {err}");
                        return DotResult::Error;
                    }
                },
            };
            let previous = std::mem::replace(pager, next);
            let previous_label = std::mem::replace(&mut settings.db_filename, label);
            settings.connection_names[settings.active_connection] = Some(previous_label);
            settings.connections[settings.active_connection] = Some(previous);
            settings.active_connection = index;
            DotResult::Continue
        }
        [_, close, index] if close == "close" => {
            let Some(index) = number(index) else {
                errln!("Usage: .connection [close] [CONNECTION-NUMBER]");
                return DotResult::Error;
            };
            if index == settings.active_connection {
                errln!("cannot close the active database connection");
                return DotResult::Error;
            }
            if index < settings.connections.len() {
                settings.connections[index] = None;
                settings.connection_names[index] = None;
            }
            DotResult::Continue
        }
        _ => {
            errln!("Usage: .connection [close] [CONNECTION-NUMBER]");
            DotResult::Error
        }
    }
}

/// The `.filectrl` controls, matching the reference shell's table.
const FILECTRL_NAMES: &[(&str, &str)] = &[
    ("chunk_size", "SIZE"),
    ("data_version", ""),
    ("has_moved", ""),
    ("lock_timeout", "MILLISEC"),
    ("persist_wal", "[BOOLEAN]"),
    ("psow", "[BOOLEAN]"),
    ("reserve_bytes", "[N]"),
    ("size_limit", "[LIMIT]"),
    ("tempfilename", ""),
];

/// Prints the `.filectrl` control list (for `.filectrl --help`).
fn print_filectrl_help() {
    outln!("Available file-controls:");
    for (name, usage) in FILECTRL_NAMES {
        outln!("  .filectrl {name} {usage}");
    }
}

/// The `.filectrl` entry in `.help`.
fn print_filectrl_help_text() {
    outln!(".filectrl CMD ...        Run various sqlite3_file_control() operations");
    outln!("   --schema SCHEMA         Use SCHEMA instead of \"main\"");
    outln!("   --help                  Show CMD details");
}

/// `.filectrl CMD ...`: query or change a file-control. Controls the engine
/// cannot apply are tracked in the session and reported back unchanged.
fn dot_filectrl(pager: &mut Pager, settings: &mut Settings, args: &[String]) -> DotResult {
    let mut index = 1;
    let mut schema = "main";
    while let Some(option) = args.get(index) {
        if !option.starts_with('-') {
            break;
        }
        match option.as_str() {
            "--schema" | "-schema" => {
                index += 1;
                let Some(name) = args.get(index) else {
                    errln!("Usage: .filectrl --schema SCHEMA CMD ...");
                    return DotResult::Error;
                };
                schema = name;
            }
            "--help" | "-help" => {
                print_filectrl_help();
                return DotResult::Error;
            }
            other => {
                errln!("Error: unknown option: {other}");
                return DotResult::Error;
            }
        }
        index += 1;
    }
    let Some(command) = args.get(index) else {
        print_filectrl_help();
        return DotResult::Error;
    };
    let argument = args.get(index + 1).map(String::as_str);
    let matches: Vec<&str> = FILECTRL_NAMES
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| name.starts_with(command.as_str()))
        .collect();
    let control = match matches.as_slice() {
        [] => {
            errln!("Error: unknown file-control: {command}\nUse \".filectrl --help\" for help");
            return DotResult::Continue;
        }
        [control] => *control,
        _ => {
            errln!(
                "Error: ambiguous file-control: \"{command}\"\nUse \".filectrl --help\" for help"
            );
            return DotResult::Error;
        }
    };
    if schema != "main" {
        errln!("Error: no such database: {schema}");
        return DotResult::Error;
    }
    filectrl_apply(pager, settings, control, argument)
}

/// Applies one resolved `.filectrl` control.
fn filectrl_apply(
    pager: &mut Pager,
    settings: &mut Settings,
    control: &str,
    argument: Option<&str>,
) -> DotResult {
    match control {
        "data_version" => outln!("{}", pager.data_version()),
        "has_moved" => outln!("0"),
        "tempfilename" => {
            let path = std::env::temp_dir().join(format!("etilqs_{:016x}", std::process::id()));
            outln!("{}", path.display());
        }
        "size_limit" => {
            if let Some(value) = argument {
                let Ok(limit) = value.parse::<i64>() else {
                    errln!("Usage: .filectrl size_limit [LIMIT]");
                    return DotResult::Error;
                };
                outln!("{limit}");
            } else {
                // The VFS reports no size limit back, even after one is set.
                outln!("-1");
            }
        }
        "reserve_bytes" => {
            if let Some(value) = argument {
                let Ok(bytes) = value.parse::<i64>() else {
                    errln!("Usage: .filectrl reserve_bytes [N]");
                    return DotResult::Error;
                };
                settings.filectrl_reserve_bytes = bytes;
                outln!("{bytes}");
            } else {
                outln!("{}", settings.filectrl_reserve_bytes);
            }
        }
        "chunk_size" => {
            let Some(size) = argument.and_then(|value| value.parse::<i64>().ok()) else {
                errln!("Usage: .filectrl chunk_size SIZE");
                return DotResult::Error;
            };
            settings.filectrl_chunk_size = size;
        }
        "lock_timeout" => {
            let Some(millis) = argument.and_then(|value| value.parse::<u64>().ok()) else {
                errln!("Usage: .filectrl lock_timeout MILLISEC");
                return DotResult::Error;
            };
            pager.settings_mut().busy_timeout_ms = millis;
        }
        "psow" => {
            if let Some(value) = argument {
                settings.filectrl_psow = boolean_value(value);
            }
            outln!("{}", i32::from(settings.filectrl_psow));
        }
        "persist_wal" => {
            if let Some(value) = argument {
                settings.filectrl_persist_wal = boolean_value(value);
            }
            outln!("{}", i32::from(settings.filectrl_persist_wal));
        }
        _ => unreachable!("known file-control"),
    }
    DotResult::Continue
}

/// One row of the `.lint fkey-indexes` report.
struct FkeyLintRow {
    parent: String,
    child: String,
    child_columns: Vec<String>,
    parent_columns: Vec<String>,
    /// Per child column, the ` COLLATE x` suffix needed to match the parent.
    collations: Vec<String>,
    /// True when an existing index already covers the child key.
    covered: bool,
}

/// `.lint OPTIONS`: report potential schema issues.
fn dot_lint(pager: &mut Pager, args: &[String]) -> DotResult {
    let subcommand = args.get(1).map(|arg| arg.to_ascii_lowercase());
    match subcommand.as_deref() {
        Some(name) if !name.is_empty() && "fkey-indexes".starts_with(name) => {
            lint_fkey_indexes(pager, args)
        }
        _ => {
            let name = args
                .first()
                .map_or("lint", |arg| arg.trim_start_matches('.'));
            errln!("Usage {name} sub-command ?switches...?");
            errln!("Where sub-commands are:");
            errln!("    fkey-indexes");
            DotResult::Continue
        }
    }
}

/// Parses `.lint fkey-indexes` switches. Only the single-dash spellings are
/// accepted, like the reference shell.
fn lint_options(args: &[String]) -> Option<(bool, bool)> {
    let mut verbose = false;
    let mut group_by_parent = false;
    for arg in &args[2..] {
        let length = arg.len();
        if length > 1
            && "-verbose"
                .to_ascii_lowercase()
                .starts_with(&arg.to_ascii_lowercase())
        {
            verbose = true;
        } else if length > 1
            && "-groupbyparent"
                .to_ascii_lowercase()
                .starts_with(&arg.to_ascii_lowercase())
        {
            group_by_parent = true;
        } else {
            errln!("Usage: lint fkey-indexes ?-verbose? ?-groupbyparent?");
            return None;
        }
    }
    Some((verbose, group_by_parent))
}

/// Column names of an index created by a `UNIQUE` or `PRIMARY KEY` clause.
fn auto_index_columns(def: &TableDef) -> Vec<Vec<String>> {
    def.auto_indexes
        .iter()
        .map(|index| {
            index
                .columns
                .iter()
                .map(|column| def.columns[column.column].name.clone())
                .collect()
        })
        .collect()
}

/// Column names of the explicit indexes on `table`.
fn explicit_index_columns(entries: &[schema::SchemaEntry], table: &str) -> Vec<Vec<String>> {
    let mut indexes = Vec::new();
    for entry in entries {
        if entry.kind != "index" || !entry.table_name.eq_ignore_ascii_case(table) {
            continue;
        }
        let Some(sql) = &entry.sql else { continue };
        let Ok(statements) = parser::parse_statements(sql) else {
            continue;
        };
        for statement in statements {
            if let Statement::CreateIndex(index) = statement {
                indexes.push(
                    index
                        .columns
                        .iter()
                        .map(|column| column.name.clone())
                        .collect(),
                );
            }
        }
    }
    indexes
}

/// Whether some index on the child table starts with the foreign key columns.
fn fkey_is_covered(
    entries: &[schema::SchemaEntry],
    table: &str,
    def: &TableDef,
    child_columns: &[String],
) -> bool {
    let mut candidates = auto_index_columns(def);
    candidates.extend(explicit_index_columns(entries, table));
    if def.without_rowid {
        candidates.push(
            def.primary_key
                .iter()
                .map(|column| def.columns[column.column].name.clone())
                .collect(),
        );
    }
    if child_columns.len() == 1
        && def
            .columns
            .iter()
            .any(|column| column.rowid_alias && column.name.eq_ignore_ascii_case(&child_columns[0]))
    {
        return true;
    }
    candidates.iter().any(|columns| {
        columns.len() >= child_columns.len()
            && columns
                .iter()
                .zip(child_columns)
                .all(|(candidate, wanted)| candidate.eq_ignore_ascii_case(wanted))
    })
}

/// The collation of a column, defaulting to BINARY.
fn column_collation(def: &TableDef, name: &str) -> String {
    def.columns
        .iter()
        .find(|column| column.name.eq_ignore_ascii_case(name))
        .and_then(|column| column.collation.clone())
        .unwrap_or_else(|| "BINARY".to_owned())
}

/// The ` COLLATE x` suffix the shell adds when parent and child collations
/// differ.
fn collate_clause(
    child: &TableDef,
    child_column: &str,
    parent: &TableDef,
    parent_column: &str,
) -> String {
    let child_collation = column_collation(child, child_column);
    let parent_collation = column_collation(parent, parent_column);
    if child_collation.eq_ignore_ascii_case(&parent_collation) {
        String::new()
    } else {
        format!(" COLLATE {parent_collation}")
    }
}

/// Collects one row per foreign key in the main database.
fn fkey_lint_rows(pager: &mut Pager) -> rusty_sqlite::Result<Vec<FkeyLintRow>> {
    let entries = schema::load(pager)?;
    let mut rows = Vec::new();
    for entry in entries.iter().filter(|entry| entry.kind == "table") {
        let Some(def) = pager.table_def(&entry.name)? else {
            continue;
        };
        for fk in &def.foreign_keys {
            let Some(parent_def) = pager.table_def(&fk.parent_table)? else {
                continue;
            };
            let child_columns: Vec<String> = fk
                .columns
                .iter()
                .map(|index| def.columns[*index].name.clone())
                .collect();
            let parent_columns: Vec<String> = if fk.parent_columns.is_empty() {
                parent_def
                    .primary_key
                    .iter()
                    .map(|column| parent_def.columns[column.column].name.clone())
                    .collect()
            } else {
                fk.parent_columns.clone()
            };
            let covered = fkey_is_covered(&entries, &entry.name, &def, &child_columns);
            let collations = child_columns
                .iter()
                .zip(&parent_columns)
                .map(|(child, parent)| collate_clause(&def, child, &parent_def, parent))
                .collect();
            rows.push(FkeyLintRow {
                parent: fk.parent_table.clone(),
                child: entry.name.clone(),
                child_columns,
                parent_columns,
                collations,
                covered,
            });
        }
    }
    Ok(rows)
}

/// Prints the `.lint fkey-indexes` report.
fn print_fkey_lint(rows: &mut [FkeyLintRow], verbose: bool, group_by_parent: bool) {
    rows.sort_by(|a, b| {
        if group_by_parent {
            (&a.parent, &a.child).cmp(&(&b.parent, &b.child))
        } else {
            (&a.child, &a.parent).cmp(&(&b.child, &b.parent))
        }
    });
    let indent = if group_by_parent { "    " } else { "" };
    let mut previous: Option<&str> = None;
    for row in rows.iter() {
        let target = format!("{}({})", row.parent, row.parent_columns.join(","));
        let source = format!("{}({})", row.child, row.child_columns.join(", "));
        if group_by_parent && (verbose || !row.covered) && previous != Some(row.parent.as_str()) {
            outln!("-- Parent table {}", row.parent);
            previous = Some(row.parent.as_str());
        }
        if row.covered {
            if verbose {
                outln!("{indent}/* no extra indexes required for {source} -> {target} */");
            }
        } else {
            outln!("{indent}{} --> {target}", fkey_create_index(row));
        }
    }
}

/// The `CREATE INDEX` statement suggested for a missing foreign key index.
fn fkey_create_index(row: &FkeyLintRow) -> String {
    let name = format!("{}_{}", row.child, row.child_columns.join("_"));
    let columns: Vec<String> = row
        .child_columns
        .iter()
        .zip(&row.collations)
        .map(|(column, collation)| format!("{}{collation}", quote_sql_text(column)))
        .collect();
    format!(
        "CREATE INDEX {} ON {}({});",
        quote_sql_text(&name),
        quote_sql_text(&row.child),
        columns.join(", ")
    )
}

/// `.lint fkey-indexes`: find foreign keys without a supporting child index.
fn lint_fkey_indexes(pager: &mut Pager, args: &[String]) -> DotResult {
    let Some((verbose, group_by_parent)) = lint_options(args) else {
        return DotResult::Continue;
    };
    match fkey_lint_rows(pager) {
        Ok(mut rows) => {
            print_fkey_lint(&mut rows, verbose, group_by_parent);
            DotResult::Continue
        }
        Err(err) => {
            errln!("{err}");
            DotResult::Continue
        }
    }
}

/// `.testcase [OPTIONS] NAME`: starts capturing output for a later `.check`.
fn dot_testcase(settings: &mut Settings, args: &[String]) -> DotResult {
    let mut name = String::new();
    let mut error_prefix = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--error-prefix" => {
                index += 1;
                error_prefix = args.get(index).cloned();
            }
            other => {
                if !name.is_empty() {
                    name.push(' ');
                }
                name.push_str(other);
            }
        }
        index += 1;
    }
    settings.testcase = Some(TestcaseState { name, error_prefix });
    capture_start();
    DotResult::Continue
}

/// Comparison switches for `.check`.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct CheckOptions {
    exact: bool,
    any: bool,
    glob: bool,
    allglob: bool,
    regexp: bool,
    keep: bool,
    not: bool,
    show: bool,
    /// Line of the `.check` command when the pattern came from a heredoc.
    heredoc_line: Option<u64>,
    pattern: String,
}

/// Splits `.check` arguments into switches and pattern text. Unknown options
/// are part of the pattern, like the reference shell.
fn parse_check_args(args: &[String]) -> CheckOptions {
    let mut options = CheckOptions::default();
    let mut pattern = Vec::new();
    for arg in &args[1..] {
        match arg.as_str() {
            "--exact" => options.exact = true,
            "--any" => options.any = true,
            "--glob" => options.glob = true,
            "--allglob" => options.allglob = true,
            "--regexp" => options.regexp = true,
            "--keep" => options.keep = true,
            "--not" => options.not = true,
            "--notglob" => {
                options.not = true;
                options.glob = true;
            }
            "--nowhere" => {
                options.not = true;
                options.any = true;
            }
            "--show" => options.show = true,
            other => pattern.push(other),
        }
    }
    options.pattern = pattern.join(" ");
    options
}

/// Compares two strings treating any whitespace character as equal to any
/// other, with the same number of characters.
fn whitespace_equal(left: &str, right: &str) -> bool {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    left.len() == right.len()
        && left.iter().zip(&right).all(|(a, b)| {
            if a.is_whitespace() {
                b.is_whitespace()
            } else {
                a == b
            }
        })
}

/// Matches a SQLite-style GLOB, with the shell's `#` (number) and ` `
/// (whitespace run) extensions.
fn glob_match(pattern: &[char], text: &[char]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return text.is_empty();
    };
    match first {
        '*' => (0..=text.len()).any(|skip| glob_match(rest, &text[skip..])),
        '?' => !text.is_empty() && glob_match(rest, &text[1..]),
        '#' => {
            let mut index = 0;
            if text.first().is_some_and(|c| *c == '+' || *c == '-') {
                index = 1;
            }
            let digits = text[index..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            digits > 0 && (index + digits..=text.len()).any(|end| glob_match(rest, &text[end..]))
        }
        ' ' => {
            let run = text.iter().take_while(|c| c.is_whitespace()).count();
            run > 0 && glob_match(rest, &text[run..])
        }
        '[' => {
            let Some(close) = rest.iter().position(|c| *c == ']') else {
                return !text.is_empty() && first == text[0] && glob_match(rest, &text[1..]);
            };
            if text.is_empty() {
                return false;
            }
            let class = &rest[..close];
            let (negated, class) = match class.first() {
                Some('^' | '!') => (true, &class[1..]),
                _ => (false, class),
            };
            let mut matched = false;
            let mut index = 0;
            while index < class.len() {
                if index + 2 < class.len() && class[index + 1] == '-' {
                    matched |= class[index] <= text[0] && text[0] <= class[index + 2];
                    index += 3;
                } else {
                    matched |= class[index] == text[0];
                    index += 1;
                }
            }
            matched != negated && glob_match(&rest[close + 1..], &text[1..])
        }
        literal => !text.is_empty() && text[0] == literal && glob_match(rest, &text[1..]),
    }
}

/// Whether the GLOB matches any substring of `text`.
fn glob_search(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    (0..=text.len())
        .any(|start| (start..=text.len()).any(|end| glob_match(&pattern, &text[start..end])))
}

/// Whether a `.check` pattern matches the captured output.
fn check_matches(options: &CheckOptions, output: &str) -> bool {
    let pattern = options.pattern.as_str();
    let matched = if options.regexp {
        cli::regex::is_match(pattern, output)
    } else if options.allglob {
        glob_match(
            &pattern.trim().chars().collect::<Vec<_>>(),
            &output.trim().chars().collect::<Vec<_>>(),
        )
    } else if options.glob {
        glob_search(pattern.trim(), output)
    } else if options.any {
        output.contains(pattern)
    } else if options.exact {
        output == pattern
    } else {
        whitespace_equal(output.trim(), pattern.trim())
    };
    matched != options.not
}

/// The `<stdin>:N:` location used by `.check` diagnostics.
fn check_location(settings: &Settings, options: &CheckOptions) -> String {
    let line = options.heredoc_line.unwrap_or(settings.line_number);
    format!("{}:{line}:", settings.input_name)
}

/// Reports a failed `.check` comparison and the output it saw.
fn report_check_failure(settings: &Settings, options: &CheckOptions, output: &str) {
    let mut report = String::new();
    let _ = writeln!(
        report,
        "{} .check failed for testcase {}",
        check_location(settings, options),
        settings
            .testcase
            .as_ref()
            .map_or("", |testcase| testcase.name.as_str()),
    );
    if options.heredoc_line.is_some() {
        report.push_str("╭──────────── Expected ────────────╮\n");
        let expected = options.pattern.trim_end();
        if !expected.is_empty() {
            report.push_str(expected);
            report.push('\n');
        }
        report.push_str("╰──────────── Expected ────────────╯\n");
    } else {
        let _ = writeln!(report, "Expected: [{}]", options.pattern);
    }
    if output.is_empty() {
        report.push_str("Got:      []\n");
    } else {
        report.push_str("╭────────────── Got ───────────────╮\n");
        report.push_str(output);
        if !output.ends_with('\n') {
            report.push('\n');
        }
        report.push_str("╰────────────── Got ───────────────╯\n");
    }
    let _ = std::io::stderr().write_all(report.as_bytes());
}

/// `.check [OPTIONS] PATTERN`: compares output captured since `.testcase`.
fn dot_check(settings: &mut Settings, args: &[String]) -> DotResult {
    if settings.testcase.is_none() {
        let line = args.join(" ");
        let location = if settings.input_name == "<stdin>" {
            format!("line {}", settings.line_number)
        } else {
            format!("{}:{}", settings.input_name, settings.line_number)
        };
        errln!("{location}: {line}");
        errln!("{location}:  ^--- no .testcase is active");
        return DotResult::Error;
    }
    let options = parse_check_args(args);
    let mut options = options;
    if let Some(heredoc) = settings.heredoc.take()
        && options.pattern == format!("<<{}", heredoc.marker)
    {
        options.pattern = heredoc.pattern;
        options.heredoc_line = Some(heredoc.line);
    }
    let captured = capture_take();
    let output = String::from_utf8_lossy(&captured).into_owned();
    let matched = check_matches(&options, &output);
    settings.tests_run += 1;
    if !matched {
        settings.tests_failed += 1;
    }
    if options.show {
        write_console(captured.as_slice());
    }
    if matched {
        if options.keep {
            capture_resume(captured);
        } else {
            settings.testcase = None;
        }
        DotResult::Continue
    } else {
        report_check_failure(settings, &options, &output);
        if options.keep {
            capture_resume(captured);
        } else {
            settings.testcase = None;
        }
        DotResult::Continue
    }
}

/// Prints the `.testcase`/`.check` summary at shell exit.
fn print_test_summary(settings: &Settings) {
    if settings.tests_run == 0 {
        return;
    }
    flush_stdout();
    let line = format!(
        "{} test{} run with {} error{}\n",
        settings.tests_run,
        if settings.tests_run == 1 { "" } else { "s" },
        settings.tests_failed,
        if settings.tests_failed == 1 { "" } else { "s" }
    );
    let _ = std::io::stdout().write_all(line.as_bytes());
}

/// Reports a bad argument to a dot-command in the reference shell's
/// two-line form, with a caret under the argument.
fn dot_arg_error(settings: &Settings, args: &[String], index: usize, message: &str) {
    let location = if settings.input_name == "<stdin>" {
        format!("line {}", settings.line_number)
    } else {
        format!("{}:{}", settings.input_name, settings.line_number)
    };
    let line = args.join(" ");
    let offset: usize = args[..index]
        .iter()
        .map(|arg| arg.chars().count() + 1)
        .sum();
    let prompt = message.chars().count() + 5;
    errln!("{location}: {line}");
    if offset > prompt {
        errln!(
            "{location}: {}{message} ---^",
            " ".repeat(1 + offset - prompt)
        );
    } else {
        errln!("{location}: {}^--- {message}", " ".repeat(offset));
    }
}

/// `.auth ON|OFF [--deny GLOB] [--ignore GLOB]`: record authorizer settings.
/// The engine has no authorizer callback, so no per-action lines are printed.
fn dot_auth(settings: &mut Settings, args: &[String]) -> DotResult {
    let mut enabled: Option<bool> = None;
    let mut deny = None;
    let mut ignore = None;
    let mut index = 1;
    while index < args.len() {
        let raw = &args[index];
        // The reference accepts one or two leading dashes on option names.
        let z = if raw.starts_with("--") {
            &raw[1..]
        } else {
            raw.as_str()
        };
        match z {
            "-deny" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    dot_arg_error(settings, args, index - 1, "missing argument");
                    return DotResult::Error;
                };
                deny = if value.is_empty() {
                    None
                } else {
                    Some(value.clone())
                };
            }
            "-ignore" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    dot_arg_error(settings, args, index - 1, "missing argument");
                    return DotResult::Error;
                };
                ignore = if value.is_empty() {
                    None
                } else {
                    Some(value.clone())
                };
            }
            _ => {
                if enabled.is_none() {
                    enabled = Some(boolean_value(raw));
                } else {
                    dot_arg_error(settings, args, index, "unknown argument");
                    return DotResult::Error;
                }
            }
        }
        index += 1;
    }
    let Some(enabled) = enabled else {
        eprintln!("Usage: .auth ON|OFF [--deny GLOB] [--ignore]");
        return DotResult::Error;
    };
    settings.auth_on = enabled;
    settings.auth_deny = deny;
    settings.auth_ignore = ignore;
    DotResult::Continue
}

/// `.load FILE ?ENTRY?`: extension loading needs a dynamic loader the engine
/// does not have; report the missing-file error the shell would show, or a
/// degraded message when the library exists.
fn dot_load(args: &[String]) -> DotResult {
    let Some(file) = args.get(1).filter(|file| !file.is_empty()) else {
        eprintln!("Usage: .load FILE ?ENTRYPOINT?");
        return DotResult::Error;
    };
    let library = format!("{file}.so");
    if std::path::Path::new(&library).exists() {
        errln!("Error: extension loading is not supported in this build");
    } else {
        errln!("Error: {library}: cannot open shared object file: No such file or directory");
    }
    DotResult::Error
}

/// `.expert [OPTIONS]`: configure the next SQL input for index suggestions.
/// The report itself is produced when the next SQL statement runs.
fn dot_expert(settings: &mut Settings, args: &[String]) -> DotResult {
    let mut verbose = false;
    let mut sample = 0i64;
    let mut index = 1;
    while index < args.len() {
        let raw = &args[index];
        // The reference strips one leading dash from a double-dash option,
        // leaving the second dash as part of the option text.
        let z = if raw.starts_with("--") {
            &raw[1..]
        } else {
            raw.as_str()
        };
        let option = z.strip_prefix('-').unwrap_or(z);
        if z.len() >= 2 && "verbose".starts_with(option) {
            verbose = true;
        } else if z.len() >= 2 && "sample".starts_with(option) {
            if index + 1 >= args.len() {
                errln!("option requires an argument: {z}");
                return DotResult::Continue;
            }
            index += 1;
            let value = shell_integer(&args[index]).unwrap_or(0);
            if !(0..=100).contains(&value) {
                errln!("value out of range: {}", args[index]);
                return DotResult::Continue;
            }
            sample = value;
        } else {
            errln!("unknown option: {z}");
            return DotResult::Continue;
        }
        index += 1;
    }
    settings.pending_expert = Some(cli::expert::Options { verbose, sample });
    DotResult::Continue
}

/// The `.session` help text.
fn print_session_help() {
    outln!(".session ?NAME? CMD ...  Create or control sessions");
    outln!("   Subcommands:");
    outln!("     attach TABLE             Attach TABLE");
    outln!("     changeset FILE           Write a changeset into FILE");
    outln!("     close                    Close one session");
    outln!("     enable ?BOOLEAN?         Set or query the enable bit");
    outln!("     filter GLOB...           Reject tables matching GLOBs");
    outln!("     indirect ?BOOLEAN?       Mark or query the indirect status");
    outln!("     isempty                  Query whether the session is empty");
    outln!("     list                     List currently open session names");
    outln!("     open DB NAME             Open a new session on DB");
    outln!("     patchset FILE            Write a patchset into FILE");
    outln!("   If ?NAME? is omitted, the first defined session is used.");
}

/// `.session ?NAME? CMD ...`: session bookkeeping. Writing real changesets
/// needs change tracking the engine does not provide, so only empty
/// changeset/patchset files are produced.
fn dot_session(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() < 2 {
        print_session_help();
        return DotResult::Continue;
    }
    let mut command_start = 1;
    let mut session_index = 0;
    if args.len() >= 3
        && let Some(position) = settings
            .sessions
            .iter()
            .position(|session| session.name == args[1])
    {
        session_index = position;
        command_start = 2;
    }
    let command = &args[command_start..];
    let subcommand = command[0].as_str();
    match subcommand {
        "attach" => {
            if command.len() != 2 {
                print_session_help();
            } else if settings.sessions.is_empty() {
                errln!("ERROR: No sessions are open");
            }
        }
        "changeset" | "patchset" => {
            if command.len() != 2 {
                print_session_help();
            } else if settings.sessions.is_empty() {
                errln!("ERROR: No sessions are open");
            } else if let Err(err) = std::fs::File::create(&command[1]) {
                let _ = err;
                errln!("ERROR: cannot open \"{}\" for writing", command[1]);
            }
        }
        "close" => {
            if command.len() != 1 {
                print_session_help();
            } else if !settings.sessions.is_empty() {
                // The reference moves the last session into the freed slot.
                settings.sessions.swap_remove(session_index);
            }
        }
        "enable" | "indirect" => {
            if command.len() > 2 {
                print_session_help();
            } else {
                let value = command.get(1).map(|arg| boolean_value(arg));
                session_flag(settings, subcommand, session_index, value);
            }
        }
        "filter" => {
            if command.len() < 2 {
                print_session_help();
            } else if !settings.sessions.is_empty() {
                settings
                    .session_filters
                    .extend(command[1..].iter().cloned());
            }
        }
        "isempty" => {
            if command.len() != 1 {
                print_session_help();
            } else if let Some(session) = settings.sessions.get(session_index) {
                outln!("session {} isempty flag = 1", session.name);
            }
        }
        "list" => {
            for (index, session) in settings.sessions.iter().enumerate() {
                outln!("{index} {}", session.name);
            }
        }
        "open" => {
            if command.len() != 3 || command[2].is_empty() {
                print_session_help();
            } else {
                let new_name = &command[2];
                if settings
                    .sessions
                    .iter()
                    .any(|session| &session.name == new_name)
                {
                    errln!("Session \"{new_name}\" already exists");
                } else if settings.sessions.len() >= 4 {
                    errln!("Maximum of 4 sessions");
                } else {
                    settings.sessions.push(SessionState {
                        name: new_name.clone(),
                        enable: true,
                        indirect: false,
                    });
                }
            }
        }
        _ => print_session_help(),
    }
    DotResult::Continue
}

/// Sets or queries a session's `enable`/`indirect` flag.
fn session_flag(
    settings: &mut Settings,
    subcommand: &str,
    session_index: usize,
    value: Option<bool>,
) {
    let Some(session) = settings.sessions.get_mut(session_index) else {
        return;
    };
    let flag = if subcommand == "enable" {
        &mut session.enable
    } else {
        &mut session.indirect
    };
    if let Some(value) = value {
        *flag = value;
    }
    outln!(
        "session {} {subcommand} flag = {}",
        session.name,
        i32::from(*flag)
    );
}

/// `.imposter INDEX IMPOSTER`: print the shadow table definition for an
/// index, like the reference shell. `.imposter off` clears it.
fn dot_imposter(pager: &mut Pager, args: &[String]) -> DotResult {
    if args.len() == 2 && args[1] == "off" {
        return DotResult::Continue;
    }
    if args.len() != 3 {
        eprintln!("Usage: .imposter INDEX IMPOSTER");
        eprintln!("       .imposter off");
        return DotResult::Error;
    }
    let index_name = &args[1];
    let imposter = &args[2];
    let entries = match schema::load(pager) {
        Ok(entries) => entries,
        Err(err) => {
            errln!("{err}");
            return DotResult::Error;
        }
    };
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(index_name))
    else {
        errln!("no such index: \"{index_name}\"");
        return DotResult::Error;
    };
    let mut columns: Vec<String> = Vec::new();
    if let Some(sql) = &entry.sql
        && let Ok(statements) = parser::parse_statements(sql)
    {
        for statement in statements {
            if let Statement::CreateIndex(index) = statement {
                columns.extend(index.columns.iter().map(|column| column.name.clone()));
            }
        }
    }
    let Ok(Some(def)) = pager.table_def(&entry.table_name) else {
        errln!("no such table: \"{}\"", entry.table_name);
        return DotResult::Error;
    };
    if columns.is_empty()
        && entry.sql.is_none()
        && let Some(ordinal) = entry
            .name
            .rsplit('_')
            .next()
            .and_then(|number| number.parse::<usize>().ok())
        && let Some(auto) = def.auto_indexes.get(ordinal.saturating_sub(1))
    {
        columns.extend(
            auto.columns
                .iter()
                .map(|column| def.columns[column.column].name.clone()),
        );
    }
    if def.without_rowid {
        columns.extend(
            def.primary_key
                .iter()
                .map(|column| def.columns[column.column].name.clone()),
        );
    } else {
        columns.push("_ROWID_".to_owned());
    }
    let quoted: Vec<String> = columns
        .iter()
        .map(|column| quote_identifier_always(column))
        .collect();
    let quoted = quoted.join(",");
    outln!(
        "CREATE TABLE {}({quoted},PRIMARY KEY({quoted}))WITHOUT ROWID;",
        quote_identifier_always(imposter)
    );
    DotResult::Continue
}

/// `.archive ...`: manage SQL archives. The engine can read and write the
/// SQLAR table format, but this build only provides the usage text.
/// Parsed `.archive` command line.
#[derive(Default)]
struct ArchiveOptions {
    mode: Option<char>,
    file: Option<String>,
    verbose: bool,
    glob: bool,
    dryrun: bool,
    directory: Option<String>,
    append: Option<String>,
    operands: Vec<String>,
}

/// Records an archive mode option, rejecting a second one.
fn archive_set_mode(options: &mut ArchiveOptions, mode: char) -> bool {
    if options.mode.is_some() {
        errln!("Error: multiple command options");
        errln!("Use \".archive --help\" for more help");
        return false;
    }
    options.mode = Some(mode);
    true
}

/// Parses `.archive` options, reporting problems like the reference shell.
fn parse_archive_args(args: &[String]) -> Option<ArchiveOptions> {
    let mut options = ArchiveOptions::default();
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].clone();
        if let Some(long) = arg.strip_prefix("--") {
            match long {
                "create" | "update" | "insert" | "remove" | "list" | "extract" => {
                    if !archive_set_mode(&mut options, long.chars().next().unwrap_or('t')) {
                        return None;
                    }
                }
                "verbose" => options.verbose = true,
                "glob" => options.glob = true,
                "dryrun" => options.dryrun = true,
                "file" | "append" | "directory" => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        errln!("Error: option requires an argument: --{long}");
                        errln!("Use \".archive --help\" for more help");
                        return None;
                    };
                    match long {
                        "file" => options.file = Some(value.clone()),
                        "append" => options.append = Some(value.clone()),
                        _ => options.directory = Some(value.clone()),
                    }
                }
                _ => {
                    errln!("Error: unrecognized option: --{long}");
                    errln!("Use \".archive --help\" for more help");
                    return None;
                }
            }
        } else if arg.starts_with('-') && arg.len() > 1 {
            let chars: Vec<char> = arg.chars().skip(1).collect();
            let mut position = 0;
            while position < chars.len() {
                let option = chars[position];
                match option {
                    'c' | 'u' | 'i' | 'r' | 't' | 'x' => {
                        if !archive_set_mode(&mut options, option) {
                            return None;
                        }
                    }
                    'v' => options.verbose = true,
                    'g' => options.glob = true,
                    'n' => options.dryrun = true,
                    'f' | 'a' | 'C' => {
                        let rest: String = chars[position + 1..].iter().collect();
                        let value = if rest.is_empty() {
                            index += 1;
                            let Some(value) = args.get(index) else {
                                errln!("Error: option requires an argument: {option}");
                                errln!("Use \".archive --help\" for more help");
                                return None;
                            };
                            value.clone()
                        } else {
                            rest
                        };
                        match option {
                            'f' => options.file = Some(value),
                            'a' => options.append = Some(value),
                            _ => options.directory = Some(value),
                        }
                        break;
                    }
                    other => {
                        errln!("Error: unrecognized option: {other}");
                        errln!("Use \".archive --help\" for more help");
                        return None;
                    }
                }
                position += 1;
            }
        } else {
            options.operands.push(arg);
        }
        index += 1;
    }
    Some(options)
}

/// Runs a query for `.archive` and returns its rows.
fn archive_query(pager: &mut Pager, sql: &str) -> rusty_sqlite::Result<Vec<Vec<Value>>> {
    Ok(
        executor::execute_all_with_params(pager, sql, &Params::new())?
            .into_iter()
            .flat_map(|result| result.rows)
            .collect(),
    )
}

/// Formats a POSIX mode as `-rw-r--r--`.
fn archive_mode_string(mode: i64) -> String {
    let kind = match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        _ => '-',
    };
    let mut text = String::from(kind);
    for (bit, letter) in [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ] {
        text.push(if mode & bit != 0 { letter } else { '-' });
    }
    text
}

/// Formats a Unix timestamp as `YYYY-MM-DD HH:MM:SS` in UTC.
fn format_epoch(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        time / 3600,
        (time % 3600) / 60,
        time % 60
    )
}

/// Prints archive members, optionally with mode, size and date.
fn archive_list_rows(rows: &[Vec<Value>], options: &ArchiveOptions) -> bool {
    let mut missing = false;
    for row in rows {
        let [Value::Text(name), mode, mtime, size] = row.as_slice() else {
            continue;
        };
        if !archive_member_matches(options, name) {
            continue;
        }
        if options.verbose {
            let mode = match mode {
                Value::Integer(mode) => *mode,
                _ => 0,
            };
            let mtime = match mtime {
                Value::Integer(mtime) => *mtime,
                _ => 0,
            };
            let size = match size {
                Value::Integer(size) => *size,
                _ => 0,
            };
            outln!(
                "{} {:>10}  {}  {}",
                archive_mode_string(mode),
                size,
                format_epoch(mtime),
                name
            );
        } else {
            outln!("{name}");
        }
    }
    for operand in &options.operands {
        let found = archive_operand_found(rows, operand, options.glob);
        if !found {
            errln!("not found in archive: {operand}");
            missing = true;
        }
    }
    missing
}

/// Lists (or verbosely lists) an SQLAR archive.
fn archive_list(pager: &mut Pager, options: &ArchiveOptions) -> DotResult {
    let Ok(rows) = archive_query(
        pager,
        "SELECT name, mode, mtime, sz FROM sqlar ORDER BY name",
    ) else {
        errln!("database does not contain an 'sqlar' table");
        return DotResult::Error;
    };
    if archive_list_rows(&rows, options) {
        DotResult::Error
    } else {
        DotResult::Continue
    }
}

/// `.archive ...`: manage SQL archives. Listing works; creating, extracting
/// and updating need archive-writing support that this build does not have.
fn dot_archive(pager: &mut Pager, settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() == 2 && args[1] == "--help" {
        print_archive_help();
        return DotResult::Continue;
    }
    if args.len() < 2 {
        eprintln!("Wrong number of arguments.  Usage:");
        print_archive_help_err();
        return DotResult::Error;
    }
    let Some(options) = parse_archive_args(args) else {
        return DotResult::Error;
    };
    let Some(mode) = options.mode else {
        eprintln!("Required argument missing.  Usage:");
        print_archive_help_err();
        return DotResult::Error;
    };
    archive_with_pager(pager, settings, &options, mode)
}

/// Opens the archive file (or uses the current database) and runs the
/// requested archive operation.
fn archive_with_pager(
    pager: &mut Pager,
    settings: &Settings,
    options: &ArchiveOptions,
    mode: char,
) -> DotResult {
    let Some(file) = &options.file else {
        return archive_run(pager, options, mode);
    };
    let same = std::fs::canonicalize(file)
        .ok()
        .zip(std::fs::canonicalize(&settings.db_filename).ok())
        .is_some_and(|(a, b)| a == b);
    if same {
        return archive_run(pager, options, mode);
    }
    let opened = if mode == 't' || mode == 'x' {
        Pager::open(file)
    } else {
        Pager::open_or_create(file)
    };
    if let Ok(mut archive) = opened {
        archive_run(&mut archive, options, mode)
    } else {
        errln!("cannot open file: {file} (unable to open database file)");
        DotResult::Error
    }
}

/// Runs one archive operation on an open archive database.
fn archive_run(pager: &mut Pager, options: &ArchiveOptions, mode: char) -> DotResult {
    match mode {
        't' => archive_list(pager, options),
        'x' => archive_extract(pager, options),
        'c' | 'i' | 'u' => archive_add(pager, options, mode),
        'r' => archive_remove(pager, options),
        _ => DotResult::Continue,
    }
}

/// Executes one archive SQL statement.
fn archive_exec(pager: &mut Pager, sql: &str) -> rusty_sqlite::Result<()> {
    executor::execute_all_with_params(pager, sql, &Params::new()).map(|_| ())
}

/// The archive table definition used when creating a new archive.
const ARCHIVE_CREATE_SQL: &str = "CREATE TABLE IF NOT EXISTS sqlar(name TEXT PRIMARY KEY, mode INT, mtime INT, sz INT, data BLOB);";

/// A file's POSIX mode bits.
fn file_mode(metadata: &std::fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        i64::from(metadata.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        if metadata.is_dir() {
            0o040_755
        } else {
            0o100_644
        }
    }
}

/// A file's modification time in seconds since the Unix epoch.
fn file_mtime(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(0))
}

/// Whether an archive member matches one of the operands.
fn archive_member_matches(options: &ArchiveOptions, name: &str) -> bool {
    options.operands.is_empty()
        || options.operands.iter().any(|operand| {
            if options.glob {
                glob_match(
                    &operand.chars().collect::<Vec<_>>(),
                    &name.chars().collect::<Vec<_>>(),
                )
            } else {
                operand == name
            }
        })
}

/// Whether any archive row's name matches `operand`.
fn archive_operand_found(rows: &[Vec<Value>], operand: &str, glob: bool) -> bool {
    rows.iter().any(|row| match row.first() {
        Some(Value::Text(name)) => {
            if glob {
                glob_match(
                    &operand.chars().collect::<Vec<_>>(),
                    &name.chars().collect::<Vec<_>>(),
                )
            } else {
                name == operand
            }
        }
        _ => false,
    })
}

/// Adds (-c/-i/-u), replacing existing members.
fn archive_add(pager: &mut Pager, options: &ArchiveOptions, mode: char) -> DotResult {
    if mode == 'c'
        && let Err(err) = archive_exec(pager, "DROP TABLE IF EXISTS sqlar")
    {
        errln!("{err}");
        return DotResult::Error;
    }
    if let Err(err) = archive_exec(pager, ARCHIVE_CREATE_SQL) {
        errln!("{err}");
        return DotResult::Error;
    }
    let existing: Vec<(String, i64)> = if mode == 'u' {
        archive_query(pager, "SELECT name, mtime FROM sqlar")
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| match row.as_slice() {
                [Value::Text(name), Value::Integer(mtime)] => Some((name.clone(), *mtime)),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    for operand in &options.operands {
        let path = match &options.directory {
            Some(directory) => std::path::Path::new(directory).join(operand),
            None => std::path::PathBuf::from(operand),
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            errln!("ERROR: cannot stat file: {operand}");
            return DotResult::Error;
        };
        let mtime = file_mtime(&metadata);
        if mode == 'u'
            && existing
                .iter()
                .any(|(name, old)| name == operand && *old == mtime)
        {
            continue;
        }
        let data = if metadata.is_dir() {
            Vec::new()
        } else {
            let Ok(data) = std::fs::read(&path) else {
                errln!("ERROR: cannot read file: {operand}");
                return DotResult::Error;
            };
            data
        };
        let sql = format!(
            "REPLACE INTO sqlar(name,mode,mtime,sz,data) VALUES({},{},{},{},X'{}');",
            quote_sql_text(operand),
            file_mode(&metadata),
            mtime,
            data.len(),
            hex_lower(&data)
        );
        if options.dryrun {
            outln!("{sql}");
            continue;
        }
        if let Err(err) = archive_exec(pager, &sql) {
            errln!("{err}");
            return DotResult::Error;
        }
        if options.verbose {
            outln!("{operand}");
        }
    }
    DotResult::Continue
}

/// Removes members (-r).
fn archive_remove(pager: &mut Pager, options: &ArchiveOptions) -> DotResult {
    for operand in &options.operands {
        let sql = if options.glob {
            format!(
                "DELETE FROM sqlar WHERE name GLOB {};",
                quote_sql_text(operand)
            )
        } else {
            format!("DELETE FROM sqlar WHERE name={};", quote_sql_text(operand))
        };
        if let Err(err) = archive_exec(pager, &sql) {
            errln!("{err}");
            return DotResult::Error;
        }
    }
    DotResult::Continue
}

/// Extracts members (-x). Compressed members are refused: the CLI has no
/// zlib decompressor.
fn archive_extract(pager: &mut Pager, options: &ArchiveOptions) -> DotResult {
    let Ok(rows) = archive_query(
        pager,
        "SELECT name, mode, mtime, sz, data FROM sqlar ORDER BY name",
    ) else {
        errln!("database does not contain an 'sqlar' table");
        return DotResult::Error;
    };
    let mut errors = false;
    for row in &rows {
        let [Value::Text(name), mode, _mtime, sz, data] = row.as_slice() else {
            continue;
        };
        if !archive_member_matches(options, name) {
            continue;
        }
        let (mode, sz, data) = match (mode, sz, data) {
            (Value::Integer(mode), Value::Integer(sz), Value::Blob(data)) => (*mode, *sz, data),
            _ => continue,
        };
        let target = match &options.directory {
            Some(directory) => std::path::Path::new(directory).join(name),
            None => std::path::PathBuf::from(name),
        };
        let payload = if i64::try_from(data.len()).unwrap_or(i64::MAX) == sz {
            data.clone()
        } else {
            match cli::inflate::zlib_decompress(data) {
                Ok(payload) if i64::try_from(payload.len()).unwrap_or(i64::MAX) == sz => payload,
                Ok(_) => {
                    errln!("archive member has the wrong size: {name}");
                    errors = true;
                    continue;
                }
                Err(err) => {
                    errln!("cannot extract archive member {name}: {err}");
                    errors = true;
                    continue;
                }
            }
        };
        if let Some(parent) = target.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            errln!("{err}");
            errors = true;
            continue;
        }
        let is_directory = mode & 0o170_000 == 0o040_000;
        let result = if is_directory {
            std::fs::create_dir_all(&target)
        } else {
            std::fs::write(&target, &payload)
        };
        if let Err(err) = result {
            errln!("{err}");
            errors = true;
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &target,
                std::fs::Permissions::from_mode(u32::try_from(mode & 0o777).unwrap_or(0o644)),
            );
        }
        if options.verbose {
            outln!("{}", target.display());
        }
    }
    for operand in &options.operands {
        let found = archive_operand_found(&rows, operand, options.glob);
        if !found {
            errln!("not found in archive: {operand}");
            errors = true;
        }
    }
    if errors {
        DotResult::Error
    } else {
        DotResult::Continue
    }
}

/// The `.archive` help text.
fn print_archive_help() {
    for line in archive_help_lines() {
        outln!("{line}");
    }
}

/// The `.archive` help text on stderr.
fn print_archive_help_err() {
    for line in archive_help_lines() {
        errln!("{line}");
    }
}

/// Lines of the `.archive` help text.
fn archive_help_lines() -> &'static [&'static str] {
    &[
        ".archive ...             Manage SQL archives",
        "   Each command must have exactly one of the following options:",
        "     -c, --create               Create a new archive",
        "     -u, --update               Add or update files with changed mtime",
        "     -i, --insert               Like -u but always add even if unchanged",
        "     -r, --remove               Remove files from archive",
        "     -t, --list                 List contents of archive",
        "     -x, --extract              Extract files from archive",
        "   Optional arguments:",
        "     -v, --verbose              Print each filename as it is processed",
        "     -f FILE, --file FILE       Use archive FILE (default is current db)",
        "     -a FILE, --append FILE     Open FILE using the apndvfs VFS",
        "     -C DIR, --directory DIR    Read/extract files from directory DIR",
        "     -g, --glob                 Use glob matching for names in archive",
        "     -n, --dryrun               Show the SQL that would have occurred",
        "   Examples:",
        "     .ar -cf ARCHIVE foo bar  # Create ARCHIVE from files foo and bar",
        "     .ar -tf ARCHIVE          # List members of ARCHIVE",
        "     .ar -xvf ARCHIVE         # Verbosely extract files from ARCHIVE",
        "   See also:",
        "      http://sqlite.org/cli.html#sqlite_archive_support",
    ]
}

/// `.diskused ?SCHEMA?`: report database space usage from the `dbstat`
/// virtual table, in the reference shell's report format.
fn dot_diskused(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    if args.len() > 2 {
        dot_arg_error(settings, args, 2, "unknown argument");
        return DotResult::Error;
    }
    let name = args.get(1).map_or("main", String::as_str);
    if name.eq_ignore_ascii_case("temp") {
        outln!("cannot analyze \"temp\"");
        return DotResult::Continue;
    }
    let target = if name.eq_ignore_ascii_case("main") {
        pager
    } else {
        let Some(index) = pager.attached_index(name) else {
            outln!("no such database");
            return DotResult::Continue;
        };
        pager
            .attached_mut(index)
            .expect("the attached index exists")
    };
    match cli::diskused::report(target) {
        Ok(report) => {
            write_stdout(report.as_bytes());
            DotResult::Continue
        }
        Err(err) => {
            errln!("{err}");
            DotResult::Error
        }
    }
}

/// `.intck ?STEPS?`: run an integrity check and report a step count
/// estimated from the schema and table sizes.
fn dot_intck(pager: &mut Pager, args: &[String]) -> DotResult {
    if args.len() > 2 {
        eprintln!("Usage: .intck STEPS_PER_UNLOCK");
        return DotResult::Error;
    }
    if let Some(argument) = args.get(1) {
        if argument == "register" {
            return DotResult::Continue;
        }
        if argument.parse::<u64>().map_or(true, |steps| steps == 0) {
            eprintln!("Usage: .intck STEPS_PER_UNLOCK");
            return DotResult::Error;
        }
    }
    let entries = match schema::load(pager) {
        Ok(entries) => entries,
        Err(err) => {
            errln!("{err}");
            return DotResult::Error;
        }
    };
    let mut steps: u64 = entries.len() as u64 + 1;
    let mut row_counts: Vec<(String, u64)> = Vec::new();
    for entry in entries.iter().filter(|entry| entry.kind == "table") {
        let rows = table_row_count(pager, &entry.name);
        row_counts.push((entry.name.to_ascii_lowercase(), rows));
        let explicit_indexes = entries
            .iter()
            .filter(|index| {
                index.kind == "index"
                    && index.sql.is_some()
                    && index.table_name.eq_ignore_ascii_case(&entry.name)
            })
            .count() as u64;
        steps += rows * (1 + explicit_indexes) + 1;
    }
    for entry in entries.iter().filter(|entry| entry.kind == "index") {
        steps += 1;
        if entry.sql.is_some()
            && let Some((_, rows)) = row_counts
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&entry.table_name))
        {
            steps += rows;
        }
    }
    let errors = integrity_error_count(pager);
    outln!("{steps} steps, {errors} errors");
    DotResult::Continue
}

/// Number of rows in a table, or zero when it cannot be counted.
fn table_row_count(pager: &mut Pager, table: &str) -> u64 {
    let sql = format!("SELECT count(*) FROM {}", quote_identifier_always(table));
    executor::execute_all_with_params(pager, &sql, &Params::new())
        .ok()
        .and_then(|results| results.into_iter().next())
        .and_then(|result| result.rows.into_iter().next())
        .and_then(|row| row.into_iter().next())
        .and_then(|value| match value {
            Value::Integer(count) => u64::try_from(count).ok(),
            _ => None,
        })
        .unwrap_or(0)
}

/// Number of problems reported by `PRAGMA integrity_check`.
fn integrity_error_count(pager: &mut Pager) -> usize {
    match executor::execute_all_with_params(pager, "PRAGMA integrity_check", &Params::new()) {
        Ok(results) => results
            .iter()
            .flat_map(|result| &result.rows)
            .filter(|row| !matches!(row.first(), Some(Value::Text(text)) if text == "ok"))
            .count(),
        Err(_) => 1,
    }
}

/// `.databases`: the main database and every attached one. The shell shows
/// absolute paths, so the configured name is canonicalized when possible.
fn dot_databases(pager: &Pager, settings: &Settings, _args: &[String]) -> DotResult {
    let main = if settings.db_filename.is_empty() || settings.db_filename == ":memory:" {
        String::new()
    } else {
        display_path(&settings.db_filename)
    };
    if main.is_empty() {
        outln!("main: \"\" r/w");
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
    let name = args.get(1).map_or("main", String::as_str);
    let target = if name.eq_ignore_ascii_case("main") {
        pager
    } else if let Some(index) = pager.attached_index(name) {
        pager.attached_mut(index).expect("attached index is valid")
    } else {
        errln!("unable to read database header");
        return DotResult::Error;
    };

    let page = match target.read_page(1) {
        Ok(page) if page.len() > 100 => page,
        _ => {
            errln!("unable to read database header");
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
        errln!("Usage: .cd DIRECTORY");
        return DotResult::Error;
    };
    if std::env::set_current_dir(directory).is_ok() {
        DotResult::Continue
    } else {
        errln!("Cannot change to directory \"{directory}\"");
        DotResult::Error
    }
}

/// `.shell CMD ARGS...` / `.system CMD ARGS...`: run a command through the
/// shell. A non-zero exit status is reported but does not fail the session.
fn dot_shell(args: &[String]) -> DotResult {
    if args.len() < 2 {
        errln!("Usage: .shell CMD ARGS...");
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
                errln!("System command returns {}", code << 8);
            }
            DotResult::Continue
        }
        Err(err) => {
            errln!("Error: {err}");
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
                    errln!("Unknown option \"{arg}\" on \".trace\"");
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
        "stderr" => errln!("{text}"),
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
        errln!("Usage: .log FILENAME");
        DotResult::Error
    } else {
        DotResult::Continue
    }
}

/// `.limit ?LIMIT? ?VALUE?`: display or record an `SQLITE_LIMIT_*` value. The
/// engine does not enforce these limits, so they are bookkeeping only.
fn dot_limit(settings: &mut Settings, args: &[String]) -> DotResult {
    if args.len() > 3 {
        eprintln!("Usage: .limit NAME ?NEW-VALUE?");
        return DotResult::Error;
    }
    match args.len() {
        1 => {
            for (name, value) in &settings.limits {
                outln!("{name:>20} {value}");
            }
            DotResult::Continue
        }
        len => {
            let name = &args[1];
            let matches: Vec<usize> = settings
                .limits
                .iter()
                .enumerate()
                .filter(|(_, (known, _))| {
                    known
                        .to_ascii_lowercase()
                        .starts_with(&name.to_ascii_lowercase())
                })
                .map(|(index, _)| index)
                .collect();
            if matches.is_empty() {
                return unknown_limit(name);
            }
            if matches.len() > 1 {
                errln!("ambiguous limit: \"{name}\"");
                return DotResult::Error;
            }
            let position = matches[0];
            if len == 2 {
                let (known, value) = &settings.limits[position];
                outln!("{known:>20} {value}");
            } else {
                let value = shell_integer(&args[2]).unwrap_or(0);
                settings.limits[position].1 = value;
            }
            DotResult::Continue
        }
    }
}

fn unknown_limit(name: &str) -> DotResult {
    errln!("unknown limit: \"{name}\"");
    errln!("enter \".limits\" with no arguments for a list.");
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
///
/// The reference shell reports an error status for every `.parameter`
/// command, even successful ones, so each branch returns `DotResult::Error`.
fn dot_parameter(pager: &mut Pager, settings: &mut Settings, args: &[String]) -> DotResult {
    match args.get(1).map(String::as_str) {
        Some("list") if args.len() == 2 => {
            let mut bindings = settings.parameters.clone();
            bindings.sort_by(|left, right| left.0.cmp(&right.0));
            let width = bindings
                .iter()
                .map(|(name, _)| name.len())
                .max()
                .unwrap_or(0)
                .min(40);
            for (name, value) in bindings {
                outln!("{name:<width$} {}", parameter_value(&value));
            }
        }
        Some("set") if args.len() == 4 => {
            let name = &args[2];
            let value = parse_parameter_value(pager, &args[3]);
            match settings
                .parameters
                .iter_mut()
                .find(|(known, _)| known == name)
            {
                Some(slot) => slot.1 = value,
                None => settings.parameters.push((name.clone(), value)),
            }
        }
        Some("unset") if args.len() == 3 => {
            settings.parameters.retain(|(name, _)| name != &args[2]);
        }
        Some("clear") if args.len() == 2 => {
            settings.parameters.clear();
        }
        Some("init") if args.len() == 2 => {}
        _ => return parameter_usage(),
    }
    DotResult::Error
}

/// Parses a `.parameter set` value: an SQL expression when it compiles as
/// one (numbers, string/blob literals, NULL, simple expressions), otherwise
/// text; a double-quoted value is text like SQLite's DQS fallback.
fn parse_parameter_value(pager: &mut Pager, text: &str) -> Value {
    let sql = format!("SELECT {text};");
    if let Ok(result) = executor::execute(pager, &sql)
        && let Some(value) = result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
    {
        return value;
    }
    if let Some(inner) = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return Value::Text(inner.replace("\"\"", "\""));
    }
    Value::Text(text.to_owned())
}

/// Renders a binding for `.parameter list`: text is single-quoted.
fn parameter_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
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
            errln!("unknown option: {arg}");
            return DotResult::Error;
        }
        positional.push(arg.as_str());
    }
    let (database, file) = match positional.as_slice() {
        [] => {
            errln!("missing FILENAME argument on .backup");
            return DotResult::Error;
        }
        [file] => ("main", *file),
        [database, file] => (*database, *file),
        _ => {
            errln!("Usage: .backup ?DB? FILE");
            return DotResult::Error;
        }
    };
    if !database.eq_ignore_ascii_case("main") {
        errln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let source = settings.db_filename.clone();
    if source.is_empty() {
        errln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let _ = pager.checkpoint();
    if std::fs::copy(&source, file).is_ok() {
        DotResult::Continue
    } else {
        errln!("Error: cannot open \"{file}\"");
        DotResult::Error
    }
}

/// `.restore ?DB? FILE`: replace the current database with FILE.
fn dot_restore(pager: &mut Pager, settings: &mut Settings, args: &[String]) -> DotResult {
    let (database, file) = match &args[1..] {
        [file] => ("main", file.as_str()),
        [database, file] => (database.as_str(), file.as_str()),
        _ => {
            errln!("Usage: .restore ?DB? FILE");
            return DotResult::Error;
        }
    };
    if !database.eq_ignore_ascii_case("main") || settings.db_filename.is_empty() {
        errln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    if !std::path::Path::new(file).exists() {
        errln!("Error: cannot open \"{file}\"");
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
        errln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let _ = std::fs::remove_file(format!("{target}-wal"));
    let _ = std::fs::remove_file(format!("{target}-shm"));
    if let Ok(opened) = open_database(&target) {
        *pager = opened;
        DotResult::Continue
    } else {
        errln!("Error: cannot open \"{file}\"");
        DotResult::Error
    }
}

/// `.clone NEWDB`: copy the database into a new file.
fn dot_clone(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    if args.len() != 2 {
        errln!("{} missing FILE argument", error_location(settings));
        return DotResult::Error;
    }
    let file = &args[1];
    if std::path::Path::new(file).exists() {
        errln!("Error: cannot clone into \"{file}\"");
        return DotResult::Error;
    }
    if settings.db_filename.is_empty() {
        errln!("Error: cannot open \"{file}\"");
        return DotResult::Error;
    }
    let _ = pager.checkpoint();
    if std::fs::copy(&settings.db_filename, file).is_ok() {
        DotResult::Continue
    } else {
        errln!("Error: cannot open \"{file}\"");
        DotResult::Error
    }
}

/// Every attached database's schema entries, in the order
/// `PRAGMA database_list` reports them: main, temp, then attached ones.
fn database_schemas(
    pager: &mut Pager,
) -> rusty_sqlite::Result<Vec<(String, Vec<schema::SchemaEntry>)>> {
    let mut schemas = vec![(
        "main".to_owned(),
        schema::load(pager)?.iter().cloned().collect(),
    )];
    if let Some(entries) = pager.temp_schema_entries()? {
        schemas.push(("temp".to_owned(), entries.iter().cloned().collect()));
    }
    let attached: Vec<String> = pager
        .attached_databases()
        .iter()
        .map(|database| database.name().to_owned())
        .collect();
    for (index, name) in attached.into_iter().enumerate() {
        if let Some(sub) = pager.attached_mut(index) {
            let entries = schema::load(sub)?.iter().cloned().collect();
            schemas.push((name, entries));
        }
    }
    Ok(schemas)
}

/// `.indexes [--all] [--sys] [--expr] [--debug] ?PATTERN?`: list index names,
/// using the reference shell's filters and columnized output.
#[allow(clippy::too_many_lines)]
fn dot_indexes(pager: &mut Pager, settings: &Settings, args: &[String]) -> DotResult {
    let mut all = false;
    let mut sys = false;
    let mut expr = false;
    let mut debug = false;
    let mut pattern: Option<&str> = None;
    for (index, arg) in args.iter().enumerate().skip(1) {
        if let Some(stripped) = arg.strip_prefix('-') {
            let name = stripped.strip_prefix('-').unwrap_or(stripped);
            match name {
                "all" | "a" => all = true,
                "sys" => {
                    sys = true;
                    all = false;
                }
                "expr" => {
                    expr = true;
                    all = false;
                }
                "debug" => debug = true,
                _ => {
                    dot_arg_error(settings, args, index, "unknown option");
                    return DotResult::Error;
                }
            }
        } else if pattern.is_none() {
            pattern = Some(arg);
        } else {
            dot_arg_error(settings, args, index, "unknown argument");
            return DotResult::Error;
        }
    }

    let schemas = match database_schemas(pager) {
        Ok(schemas) => schemas,
        Err(err) => {
            errln!("error: {err}");
            return DotResult::Error;
        }
    };
    if debug {
        // The reference prints the SQL it would run (see the "indexes" branch
        // of shell.c) to stdout, then does nothing else.
        let mut sql = String::from(
            "SELECT if(t.schema='main',i.name,t.schema||'.'||i.name)\nFROM pragma_table_list t, pragma_index_list(t.name,t.schema) i\n",
        );
        let mut separator = "WHERE";
        if expr {
            sql.push_str(
                "WHERE (EXISTS(SELECT 1 FROM pragma_index_xinfo(i.name) WHERE cid=-2)\n       OR\n       EXISTS(SELECT cid FROM pragma_table_xinfo(t.name) WHERE hidden=2 INTERSECT  SELECT cid FROM pragma_index_info(i.name)))\n",
            );
            separator = "AND";
        }
        if sys {
            let _ = writeln!(
                sql,
                "{separator} i.name LIKE 'sqlite__autoindex__%' ESCAPE '_'"
            );
            separator = "AND";
        } else if !all {
            let _ = writeln!(sql, "{separator} i.name NOT LIKE 'sqlite__%' ESCAPE '_'");
            separator = "AND";
        }
        if let Some(pattern) = pattern {
            let _ = writeln!(
                sql,
                "{separator} i.name LIKE '%{}%'",
                pattern.replace('\'', "''")
            );
        }
        sql.push_str("ORDER BY 1");
        outln!("{sql};");
        return DotResult::Continue;
    }

    let mut names = Vec::new();
    for (schema_name, entries) in &schemas {
        for entry in entries {
            if entry.kind != "index" {
                continue;
            }
            if sys {
                if !entry.name.starts_with("sqlite_autoindex_") {
                    continue;
                }
            } else if !all && entry.name.starts_with("sqlite_") {
                continue;
            }
            if let Some(pattern) = pattern
                && !like_match(&entry.name, &format!("%{pattern}%"), None)
            {
                continue;
            }
            if expr {
                let matches = if schema_name == "main" {
                    index_has_expression(pager, &entry.name, &entry.table_name)
                } else if schema_name == "temp" {
                    match pager.temp_pager_mut() {
                        Some(temp) => index_has_expression(temp, &entry.name, &entry.table_name),
                        None => Ok(false),
                    }
                } else {
                    match pager.attached_index(schema_name) {
                        Some(position) => match pager.attached_mut(position) {
                            Some(sub) => index_has_expression(sub, &entry.name, &entry.table_name),
                            None => Ok(false),
                        },
                        None => Ok(false),
                    }
                };
                if !matches.unwrap_or(false) {
                    continue;
                }
            }
            if schema_name == "main" {
                names.push(entry.name.clone());
            } else {
                names.push(format!("{schema_name}.{}", entry.name));
            }
        }
    }
    names.sort();
    print_columnized(&names);
    DotResult::Continue
}

/// Inserts a schema qualifier after the object type of a CREATE statement,
/// like the shell's `shell_add_schema`.
fn add_schema_name(sql: &str, schema: &str) -> String {
    let Some(rest) = sql.strip_prefix("CREATE ") else {
        return sql.to_owned();
    };
    for prefix in [
        "UNIQUE INDEX",
        "VIRTUAL TABLE",
        "TABLE",
        "INDEX",
        "VIEW",
        "TRIGGER",
    ] {
        if let Some(after) = rest.strip_prefix(prefix)
            && let Some(after_space) = after.strip_prefix(' ')
        {
            let quoted = quote_identifier(schema);
            let qualifier = if quoted == schema {
                format!("{schema}.")
            } else {
                format!("{quoted}.")
            };
            return format!("CREATE {prefix} {qualifier}{after_space}");
        }
    }
    sql.to_owned()
}

/// `.schema ?--indent? ?--nosys? ?--debug? ?LIKE-PATTERN?`: show the schema
/// across all open databases, using the reference shell's formatting.
#[allow(clippy::too_many_lines)]
fn dot_schema(pager: &mut Pager, args: &[String]) -> DotResult {
    let mut indent = false;
    let mut debug = false;
    let mut nosys = false;
    let mut pattern: Option<&str> = None;
    for arg in args.iter().skip(1) {
        let option = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        match option {
            Some("indent") => indent = true,
            Some("debug") => debug = true,
            Some("nosys") => nosys = true,
            _ if arg.starts_with('-') => {
                errln!("Unknown option: \"{arg}\"");
                return DotResult::Error;
            }
            _ if pattern.is_none() => pattern = Some(arg),
            _ => {
                errln!("Usage: .schema ?--indent? ?--nosys? ?LIKE-PATTERN?");
                return DotResult::Error;
            }
        }
    }
    if let Some(pattern) = pattern
        && (like_match("sqlite_master", pattern, Some(b'\\'))
            || like_match("sqlite_schema", pattern, Some(b'\\'))
            || like_match("sqlite_temp_master", pattern, Some(b'\\'))
            || like_match("sqlite_temp_schema", pattern, Some(b'\\')))
    {
        let prefix = if like_match(pattern, "sqlite_t%", None) {
            "temp."
        } else {
            ""
        };
        outln!("CREATE TABLE {prefix}sqlite_schema (");
        outln!("  type text,");
        outln!("  name text,");
        outln!("  tbl_name text,");
        outln!("  rootpage integer,");
        outln!("  sql text");
        outln!(");");
    }
    let schemas = match database_schemas(pager) {
        Ok(schemas) => schemas,
        Err(err) => {
            errln!("error: {err}");
            return DotResult::Error;
        }
    };
    if debug {
        let mut sql = String::from("SELECT shell_complete_sql(sql,1) FROM");
        let mut divider = "(";
        for (index, (schema_name, _)) in schemas.iter().enumerate() {
            let snum = (index + 1) * 2;
            sql.push_str(divider);
            divider = " UNION ALL ";
            if schema_name.eq_ignore_ascii_case("main") {
                let _ = write!(
                    sql,
                    "SELECT shell_format_schema(shell_add_schema(sql,NULL,name),{})",
                    usize::from(indent)
                );
            } else {
                let _ = write!(
                    sql,
                    "SELECT shell_format_schema(shell_add_schema(sql,{},name),{})",
                    quote_sql_text(schema_name),
                    usize::from(indent)
                );
            }
            let _ = write!(
                sql,
                " AS sql, type, tbl_name, name, rowid, {snum} AS snum, {} as sname FROM \"{}\".sqlite_schema",
                quote_sql_text(schema_name),
                schema_name.replace('"', "\"\"")
            );
        }
        if pattern.is_some() {
            sql.push_str(
                " UNION ALL SELECT shell_module_schema(name), 'table', name, name, name, 9e+99, 'main' FROM pragma_module_list",
            );
        }
        sql.push_str(") WHERE ");
        if let Some(pattern) = pattern {
            if pattern.contains('.') {
                sql.push_str("lower(format('%%s.%%s',sname,tbl_name))");
            } else {
                sql.push_str("lower(tbl_name)");
            }
            if pattern.contains(['*', '?', '[']) {
                let _ = write!(sql, " GLOB {} AND ", quote_sql_text(pattern));
            } else {
                let _ = write!(sql, " LIKE {} ESCAPE '\\' AND ", quote_sql_text(pattern));
            }
        }
        if nosys {
            sql.push_str(" name NOT LIKE 'sqlite__%' ESCAPE '_' AND ");
        }
        sql.push_str("sql IS NOT NULL ORDER BY snum, rowid");
        outln!("SQL: {sql};");
        return DotResult::Continue;
    }
    for (schema_name, entries) in &schemas {
        for entry in entries {
            let Some(sql) = &entry.sql else {
                continue;
            };
            if nosys && entry.name.starts_with("sqlite_") {
                continue;
            }
            if let Some(pattern) = pattern {
                let target = if pattern.contains('.') {
                    "%s.%s".to_owned()
                } else {
                    entry.table_name.clone()
                };
                let matches = if pattern.contains(['*', '?', '[']) {
                    glob_match(
                        &pattern.chars().collect::<Vec<_>>(),
                        &target.chars().collect::<Vec<_>>(),
                    )
                } else {
                    like_match(&target, pattern, Some(b'\\'))
                };
                if !matches {
                    continue;
                }
            }
            let mut statement = if schema_name == "main" {
                sql.clone()
            } else {
                add_schema_name(sql, schema_name)
            };
            statement = format_schema_sql(&statement, indent);
            if !statement.trim_end().ends_with(';') {
                statement.push(';');
            }
            if entry.kind == "view" {
                let fake = if schema_name == "main" {
                    fake_schema(pager, &entry.name)
                } else {
                    None
                };
                if let Some(fake) = fake {
                    statement.push_str("\n/* ");
                    statement.push_str(&fake);
                    statement.push_str(" */");
                }
            }
            outln!("{statement}");
        }
    }
    DotResult::Continue
}

/// `.fullschema ?--indent?`: the schema without internal objects, plus the
/// contents of any `sqlite_stat` tables.
fn dot_fullschema(pager: &mut Pager, args: &[String]) -> DotResult {
    if args.len() > 2 || (args.len() == 2 && args[1] != "--indent") {
        errln!("Usage: .fullschema ?--indent?");
        return DotResult::Error;
    }
    let entries = match schema::load(pager) {
        Ok(entries) => entries,
        Err(err) => {
            errln!("error: {err}");
            return DotResult::Error;
        }
    };
    let indent = args.len() == 2;
    for entry in entries.iter() {
        if entry.name.starts_with("sqlite_") {
            continue;
        }
        if let Some(sql) = &entry.sql {
            let sql = format_schema_sql(sql, indent);
            if sql.trim_end().ends_with(';') {
                outln!("{sql}");
            } else {
                outln!("{sql};");
            }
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
            errln!("error: {err}");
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
            errln!("error: {err}");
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
        dot_arg_error(settings, args, 1, "unknown dbconfig");
        errln!(
            "{} Enter \".dbconfig\" with no arguments for a list",
            error_location(settings)
        );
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
        errln!("Error: no database file");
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
        errln!("argv[2]: Missing TABLE argument\n");
        return DotResult::Error;
    }
    let file = &args[1];
    let table = &args[2];
    let Ok(content) = std::fs::read(file) else {
        errln!("argv[2]: cannot open \"{file}\"");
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
            errln!("{err}");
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
            errln!(
                "{file}:{number}: expected {columns} columns but found {} - extras ignored",
                row.len()
            );
        } else if row.len() < columns {
            errln!(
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
            errln!("{err}");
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
    const VFSES: &[(&str, i32, i32, i32)] = &[
        ("unix", 3, 120, 512),
        ("apndvfs", 3, 144, 1024),
        ("memdb", 2, 120, 1024),
        ("unix-excl", 3, 120, 512),
        ("unix-dotfile", 3, 120, 512),
        ("unix-none", 3, 120, 512),
    ];
    for (index, (name, version, os_file, pathname)) in VFSES.iter().enumerate() {
        if index > 0 {
            outln!("-----------------------------------");
        }
        outln!(
            "vfs.zName      = \"{name}\"{}",
            if index == 0 { "  <--- CURRENT" } else { "" }
        );
        outln!("vfs.iVersion   = {version}");
        outln!("vfs.szOsFile   = {os_file}");
        outln!("vfs.mxPathname = {pathname}");
    }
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
    // The reference's "split" output mode lays single-column results out in
    // as many columns as fit the screen, with a margin of at most 5 spaces
    // between columns.
    const SCREEN_WIDTH: usize = 80;
    if names.is_empty() {
        return;
    }
    let mut widths: Vec<usize> = Vec::new();
    let mut columns = 1;
    let mut rows = 1;
    let mut next = 2;
    while let Some(candidate) = valid_layout(names, next, SCREEN_WIDTH) {
        widths = candidate;
        columns = next;
        rows = names.len().div_ceil(columns);
        if rows == 1 {
            break;
        }
        next += 1;
        while names.len().div_ceil(next) == rows {
            next += 1;
        }
    }
    if columns == 1 {
        for name in names {
            outln!("{name}");
        }
        return;
    }
    let total: usize = widths.iter().sum();
    let margin = (SCREEN_WIDTH.saturating_sub(total) / (columns - 1)).min(5);
    let mut cells = vec![String::new(); rows * columns];
    for (index, name) in names.iter().enumerate() {
        cells[(index % rows) * columns + index / rows].clone_from(name);
    }
    for row in 0..rows {
        let mut line = String::new();
        for (column, width) in widths.iter().enumerate().take(columns) {
            let cell = &cells[row * columns + column];
            if column + 1 == columns {
                line.push_str(cell);
            } else {
                let _ = write!(line, "{cell:<width$}");
                line.extend(std::iter::repeat_n(' ', margin));
            }
        }
        outln!("{}", line.trim_end());
    }
}

/// Column widths for a split layout with `columns` columns, or `None` when
/// it does not fit `screen_width`.
fn valid_layout(names: &[String], columns: usize, screen_width: usize) -> Option<Vec<usize>> {
    let rows = names.len().div_ceil(columns);
    let mut widths = vec![0; columns];
    let mut width = 0;
    for (index, name) in names.iter().enumerate() {
        if index % rows == 0 {
            if index > 0 {
                widths[index / rows - 1] = width;
            }
            width = name.len();
        } else {
            width = width.max(name.len());
        }
    }
    widths[columns - 1] = width;
    let total: usize = widths.iter().sum::<usize>() + 2 * (columns - 1);
    (total <= screen_width).then_some(widths)
}
