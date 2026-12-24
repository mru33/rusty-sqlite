//! A self-contained [SQLLogicTest] (SLT) harness for rusty-sqlite.
//!
//! The harness discovers `tests/slt/*.test`, parses the SLT record format and
//! runs every record against our own engine on a throwaway database file.  It
//! intentionally uses only the public API (`Pager` plus `executor::execute`)
//! and the Rust standard library, so `cargo test` needs no reference SQLite
//! binary and no network access.
//!
//! The official corpus (see `scripts/fetch-slt.sh`) lives under
//! `tests/slt/corpus/` and is *not* discovered by the default glob.  Set
//! `SLT_CORPUS=1` to run it as a lenient report, `SLT_CORPUS_STRICT=1` to make
//! failures fatal, and `SLT_CORPUS_FILTER=<substring>` to run a subset.
//! `0`, `false`, `no`, `off` and the empty string count as unset.  Most
//! corpus scripts are not self-contained: they assume a database created by
//! the mirror's own tooling, so honest failures there are expected.  A few
//! scripts also drive queries the engine handles poorly and can run for a very
//! long time; wrap the run in `timeout` when trying the whole corpus.
//!
//! Expected results are accepted in either common shape: one space-joined line
//! per row (used by the hand-written scripts here) or one value per line (used
//! by the official corpus).  Values render like the reference sqllogictest
//! runner: `NULL` stays `NULL`, and non-NULL values are converted according to
//! the query's type string (`I` integer, `R` `%.3f` real, `T` text).
//!
//! Each script runs on a worker with a 64 MiB stack, and `SLT_TRACE=1` prints
//! each record before it runs so aborted or slow scripts are easy to locate.
//!
//! [SQLLogicTest]: https://www.sqlite.org/sqllogictest/

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

/// Engine name reported to `skipif`/`onlyif`.  We are SQLite-compatible, so
/// the official corpus' `sqlite` conditionals apply to us as well.
const ENGINE: &str = "sqlite";
const PAGE_SIZE: usize = 4096;
static NEXT_DATABASE: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

#[test]
fn bundled_slt_scripts_pass() {
    let files = bundled_files();
    assert!(!files.is_empty(), "no .test files found in tests/slt");

    let mut reports = Vec::new();
    for file in &files {
        reports.push(run_file(file));
    }
    summarize(&reports, true);
}

#[test]
fn corpus_slt_scripts_when_requested() {
    if !env_flag("SLT_CORPUS") {
        eprintln!(
            "skipping the official corpus; run scripts/fetch-slt.sh and set SLT_CORPUS=1 to try it"
        );
        return;
    }
    let filter = std::env::var("SLT_CORPUS_FILTER").ok();
    // Long corpus runs can be resumed: with SLT_CORPUS_DONE pointing at a
    // file, every file listed in it is skipped and each finished file is
    // appended, so a restarted run continues where the last one stopped.
    let done_file = std::env::var_os("SLT_CORPUS_DONE").map(PathBuf::from);
    let done = done_file
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .map(|text| text.lines().map(str::to_string).collect::<BTreeSet<_>>())
        .unwrap_or_default();
    let files = corpus_files()
        .into_iter()
        .filter(|path| {
            filter
                .as_ref()
                .is_none_or(|needle| path.to_string_lossy().contains(needle))
        })
        .filter(|path| !done.contains(&*path.to_string_lossy()))
        .collect::<Vec<_>>();
    if files.is_empty() {
        eprintln!("corpus directory is empty; run scripts/fetch-slt.sh first");
        return;
    }
    let strict = env_flag("SLT_CORPUS_STRICT");
    let mut reports = Vec::new();
    for file in &files {
        // Print before running so a hung or aborted script is identifiable:
        // the last "running" line without a matching report is the culprit.
        eprintln!("running {}", file.display());
        let report = run_file(file);
        eprintln!(
            "  {} passed, {} skipped, {} failed",
            report.passed,
            report.skipped,
            report.failures.len()
        );
        for failure in &report.failures {
            eprintln!("  {failure}");
        }
        if let Some(done_file) = &done_file
            && let Ok(mut handle) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(done_file)
        {
            let _ = writeln!(handle, "{}", file.display());
        }
        reports.push(report);
    }
    summarize(&reports, strict);
}

/// Reads a boolean-ish environment variable.  Unset, empty, `0`, `false`,
/// `no` and `off` are false; anything else is true, so `SLT_CORPUS=0` turns
/// the corpus off instead of on.
fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(text) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

#[test]
fn values_render_according_to_the_query_type_string() {
    assert_eq!(render_value(&Value::Null, 'I'), "NULL");
    assert_eq!(render_value(&Value::Null, 'R'), "NULL");
    assert_eq!(render_value(&Value::Null, 'T'), "NULL");
    assert_eq!(render_value(&Value::Integer(42), 'I'), "42");
    assert_eq!(render_value(&Value::Integer(42), 'R'), "42.000");
    assert_eq!(render_value(&Value::Integer(42), 'T'), "42");
    assert_eq!(render_value(&Value::Real(-61.5), 'I'), "-61");
    assert_eq!(render_value(&Value::Real(1.5), 'R'), "1.500");
    assert_eq!(render_value(&Value::Real(1.5), 'T'), "1.5");
    assert_eq!(render_value(&Value::Text("uxbns".to_string()), 'I'), "0");
    assert_eq!(
        render_value(&Value::Text("  -12abc".to_string()), 'I'),
        "-12"
    );
    assert_eq!(
        render_value(&Value::Text("99999999999999999999999".to_string()), 'I'),
        i64::MAX.to_string()
    );
    assert_eq!(render_value(&Value::Text("1.5x".to_string()), 'R'), "1.500");
    assert_eq!(render_value(&Value::Text("x".to_string()), 'R'), "0.000");
    assert_eq!(render_value(&Value::Text("abc".to_string()), 'T'), "abc");
}

#[test]
fn md5_matches_known_vectors() {
    let cases = [
        ("", "d41d8cd98f00b204e9800998ecf8427e"),
        ("a", "0cc175b9c0f1b6a831c399e269772661"),
        ("abc", "900150983cd24fb0d6963f7d28e17f72"),
        ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
        (
            "The quick brown fox jumps over the lazy dog",
            "9e107d9d372bb6826bd81d3542a419d6",
        ),
        (
            "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            "57edf4a22be3c955ac49da2e2107b67a",
        ),
        // Padding boundary: 56 bytes, one short of the length field's slot.
        (
            "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "8215ef0796a20bcaaae116d3876c664a",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            hex_digest(&md5(input.as_bytes())),
            expected,
            "MD5({input:?})"
        );
    }
}

// ---------------------------------------------------------------------------
// Discovering and running files
// ---------------------------------------------------------------------------

fn slt_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt")
}

fn test_files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "test")
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn bundled_files() -> Vec<PathBuf> {
    test_files_in(&slt_dir())
}

fn corpus_files() -> Vec<PathBuf> {
    let root = slt_dir().join("corpus");
    let mut files = Vec::new();
    let mut pending = vec![root];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "test")
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

struct FileReport {
    passed: usize,
    skipped: usize,
    failures: Vec<String>,
}

fn summarize(reports: &[FileReport], strict: bool) {
    let passed: usize = reports.iter().map(|report| report.passed).sum();
    let skipped: usize = reports.iter().map(|report| report.skipped).sum();
    let failed: usize = reports.iter().map(|report| report.failures.len()).sum();
    eprintln!(
        "sqllogictest: {} files, {passed} records passed, {skipped} skipped, {failed} failed",
        reports.len()
    );
    if failed == 0 {
        return;
    }
    let mut details = String::new();
    for report in reports {
        for failure in &report.failures {
            writeln!(details, "{failure}").expect("writing to a String cannot fail");
        }
    }
    assert!(!strict, "sqllogictest failures:\n{details}");
    eprintln!("sqllogictest failures (lenient mode):\n{details}");
}

/// Stack size for the worker that runs one script.
///
/// The engine's recursive expression analysis needs more stack than a default
/// test thread has in order to reach SQLite's `SQLITE_MAX_EXPR_DEPTH` limit
/// (`tests/expr_parity.rs` explains the same constraint). Corpus scripts
/// contain deeply nested `WHERE` expressions, so each script runs on a
/// generously sized worker instead of overflowing the harness thread.
const SLT_STACK_SIZE: usize = 64 * 1024 * 1024;

/// Runs one script on a large-stack worker, isolating a panic to that file so
/// the rest still run.
fn run_file(path: &Path) -> FileReport {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("sqllogictest".to_owned())
            .stack_size(SLT_STACK_SIZE)
            .spawn_scoped(scope, || {
                let database = database_path(path);
                remove_database_files(&database);
                let outcome = catch_unwind(AssertUnwindSafe(|| run_file_inner(path, &database)));
                remove_database_files(&database);
                match outcome {
                    Ok(report) => report,
                    Err(payload) => FileReport {
                        passed: 0,
                        skipped: 0,
                        failures: vec![format!(
                            "{}: harness panicked: {}",
                            path.display(),
                            panic_message(payload.as_ref())
                        )],
                    },
                }
            })
            .expect("failed to spawn the sqllogictest worker")
            .join()
            .unwrap_or_else(|payload| FileReport {
                passed: 0,
                skipped: 0,
                failures: vec![format!(
                    "{}: harness panicked: {}",
                    path.display(),
                    panic_message(payload.as_ref())
                )],
            })
    })
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn run_file_inner(path: &Path, database: &Path) -> FileReport {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    let parsed = parse(&text);
    create_empty_database(database)
        .unwrap_or_else(|error| panic!("failed to create {}: {error}", database.display()));
    let mut pager = Pager::open_rw(database)
        .unwrap_or_else(|error| panic!("failed to open {}: {error}", database.display()));

    let mut report = FileReport {
        passed: 0,
        skipped: 0,
        failures: parsed
            .unsupported
            .iter()
            .map(|(line, kind)| {
                format!(
                    "{}:{line}: unsupported record kind {kind:?}",
                    path.display()
                )
            })
            .collect(),
    };
    let trace = std::env::var_os("SLT_TRACE").is_some();
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    for record in parsed.records {
        if record.skip {
            report.skipped += 1;
            continue;
        }
        if trace {
            eprintln!(
                "{}:{}: {}",
                path.display(),
                record.line,
                one_line(&record.sql)
            );
        }
        match run_record(&mut pager, &record, &mut labels) {
            Ok(()) => report.passed += 1,
            Err(message) => {
                report
                    .failures
                    .push(format!("{}:{}: {message}", path.display(), record.line));
            }
        }
    }

    drop(pager);
    report
}

/// Removes a database and every sidecar a run may have left behind.
fn remove_database_files(database: &Path) {
    let files = [
        database.to_path_buf(),
        journal_path(database),
        sidecar_path(database, "-wal"),
        sidecar_path(database, "-shm"),
    ];
    for file in files {
        match fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("warning: failed to remove {}: {error}", file.display()),
        }
    }
}

fn database_path(test: &Path) -> PathBuf {
    let stem = test
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .replace(|character: char| !character.is_ascii_alphanumeric(), "_");
    let id = NEXT_DATABASE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "rusty-sqlite-slt-{}-{id}-{stem}.db",
        std::process::id()
    ))
}

fn sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn journal_path(database: &Path) -> PathBuf {
    sidecar_path(database, "-journal")
}

/// Writes a minimal empty SQLite database (one 4096-byte page).
///
/// `Pager::open_rw` opens an existing file, so the harness supplies the
/// header and the empty `sqlite_schema` leaf page itself instead of relying on
/// an external `sqlite3` binary.
fn create_empty_database(path: &Path) -> io::Result<()> {
    let mut page = vec![0u8; PAGE_SIZE];
    page[..16].copy_from_slice(b"SQLite format 3\0");
    page[16..18].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    page[18] = 1; // write version: rollback journal
    page[19] = 1; // read version: rollback journal
    page[21] = 64; // maximum embedded payload fraction
    page[22] = 32; // minimum embedded payload fraction
    page[23] = 32; // leaf payload fraction
    page[24..28].copy_from_slice(&1u32.to_be_bytes()); // change counter
    page[28..32].copy_from_slice(&1u32.to_be_bytes()); // database size in pages
    page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format
    page[56..60].copy_from_slice(&1u32.to_be_bytes()); // UTF-8
    page[92..96].copy_from_slice(&1u32.to_be_bytes()); // version-valid-for
    page[96..100].copy_from_slice(&3_045_000u32.to_be_bytes()); // SQLite version

    // Page 1 is also the root of sqlite_schema: a table b-tree leaf.
    page[100] = 0x0d;
    page[105..107].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    fs::write(path, page)
}

// ---------------------------------------------------------------------------
// Running a single record
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn run_record(
    pager: &mut Pager,
    record: &Record,
    labels: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    match &record.kind {
        Kind::Statement { expect_error } => {
            // A record may hold several statements, like sqlite3_exec.
            let result = executor::execute_all(pager, &record.sql);
            match (expect_error, result) {
                (false, Ok(_)) | (true, Err(_)) => Ok(()),
                (false, Err(error)) => Err(format!(
                    "statement failed: {error}\n  SQL: {}",
                    one_line(&record.sql)
                )),
                (true, Ok(_)) => Err(format!(
                    "statement succeeded but an error was expected\n  SQL: {}",
                    one_line(&record.sql)
                )),
            }
        }
        Kind::Query { types, sort, label } => {
            // Take the last result, so records may contain setup SQL.
            let mut results = executor::execute_all(pager, &record.sql).map_err(|error| {
                format!("query failed: {error}\n  SQL: {}", one_line(&record.sql))
            })?;
            let result = results.pop().unwrap_or(executor::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            });
            if !types.is_empty() && types.len() != result.columns.len() {
                return Err(format!(
                    "type string {types:?} has {} columns but the query returned {}",
                    types.len(),
                    result.columns.len()
                ));
            }
            let type_chars = types.chars().collect::<Vec<_>>();
            let rows = result
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .enumerate()
                        .map(|(index, value)| {
                            render_value(value, type_chars.get(index).copied().unwrap_or('T'))
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            let rows = sorted_rows(rows, *sort);
            let lines = output_lines(&rows, *sort);

            if let Some(label) = label {
                let rendered = lines.value_major.join("\n");
                if let Some(previous) = labels.get(label) {
                    if previous != &rendered {
                        return Err(format!(
                            "label {label:?} produced a different result than an earlier query"
                        ));
                    }
                } else {
                    labels.insert(label.clone(), rendered);
                }
            }

            if let Some((count, digest)) = record
                .expected
                .first()
                .filter(|_| record.expected.len() == 1)
                .and_then(|line| parse_hash_line(line))
            {
                let values = rows.iter().flatten().cloned().collect::<Vec<_>>();
                if values.len() <= record.hash_threshold {
                    return Err(format!(
                        "the script hashes {} values but hash-threshold is {}; \
                         list the values instead",
                        values.len(),
                        record.hash_threshold
                    ));
                }
                if count != values.len() {
                    return Err(format!(
                        "expected a hash of {count} values but the query produced {} (hash-threshold {})",
                        values.len(),
                        record.hash_threshold
                    ));
                }
                let actual = hash_values(&values);
                if !actual.eq_ignore_ascii_case(digest) {
                    return Err(format!(
                        "hash mismatch: expected {digest}, got {actual} (hash-threshold {})",
                        record.hash_threshold
                    ));
                }
                Ok(())
            } else {
                if lines.value_major.len() > record.hash_threshold {
                    return Err(format!(
                        "the query produced {} values, above hash-threshold {}; \
                         the script must list a hash line",
                        lines.value_major.len(),
                        record.hash_threshold
                    ));
                }
                // Hand-written scripts use one space-joined line per row;
                // the official corpus writes one value per line. Accept
                // both renderings of the same result.
                if record.expected == lines.row_major || record.expected == lines.value_major {
                    Ok(())
                } else {
                    Err(describe_mismatch(&record.expected, &lines.row_major))
                }
            }
        }
    }
}

fn one_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn describe_mismatch(expected: &[String], actual: &[String]) -> String {
    let mut message = format!(
        "result mismatch: expected {} lines, got {}",
        expected.len(),
        actual.len()
    );
    let mut shown = 0usize;
    for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        if expected != actual {
            writeln!(
                message,
                "  line {}: expected {expected:?}, got {actual:?}",
                index + 1
            )
            .expect("writing to a String cannot fail");
            shown += 1;
            if shown == 10 {
                message.push_str("  ... more differences omitted");
                break;
            }
        }
    }
    if expected.len() != actual.len() {
        for line in expected.iter().skip(actual.len()).take(5) {
            writeln!(message, "  missing expected line: {line:?}")
                .expect("writing to a String cannot fail");
        }
        for line in actual.iter().skip(expected.len()).take(5) {
            writeln!(message, "  unexpected actual line: {line:?}")
                .expect("writing to a String cannot fail");
        }
    }
    message
}

// ---------------------------------------------------------------------------
// Value rendering and sorting
// ---------------------------------------------------------------------------

/// Renders one value the way the reference `SQLLogicTest` runner does: NULL is
/// always `NULL`, while non-NULL values are converted according to the query's
/// type string (`I` integer, `R` real with three decimals, `T` text).
///
/// This matters for queries whose SQL type string deliberately asks for a
/// conversion, e.g. `query I` over a TEXT or FLOAT expression: SQLite's runner
/// prints `sqlite3_column_int64` for `I`, so `+ 'uxbns'` is `0` and `-61.5`
/// is `-61`.
fn render_value(value: &Value, ty: char) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        _ => match ty {
            'I' => sqlite_integer(value).to_string(),
            'R' => format!("{:.3}", sqlite_real(value)),
            _ => value.to_cli_string(),
        },
    }
}

fn sqlite_integer(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::Integer(integer) => *integer,
        Value::Real(real) => *real as i64,
        Value::Text(text) => parse_sqlite_integer(text),
        Value::Blob(bytes) => parse_sqlite_integer(&String::from_utf8_lossy(bytes)),
    }
}

/// SQLite's text-to-integer conversion: optional leading whitespace and sign,
/// then decimal digits; conversion stops at the first non-digit and yields 0
/// when there are no digits. Out-of-range values saturate.
fn parse_sqlite_integer(text: &str) -> i64 {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let mut negative = false;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        negative = bytes[index] == b'-';
        index += 1;
    }
    let start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == start {
        return 0;
    }
    let mut magnitude: i128 = 0;
    for byte in &bytes[start..index] {
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add(i128::from(byte - b'0'));
    }
    if negative {
        let signed = -magnitude;
        signed.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    } else {
        magnitude.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

fn sqlite_real(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Integer(integer) => *integer as f64,
        Value::Real(real) => *real,
        Value::Text(text) => parse_sqlite_real(text),
        Value::Blob(bytes) => parse_sqlite_real(&String::from_utf8_lossy(bytes)),
    }
}

/// SQLite's text-to-real conversion: parse the longest leading floating-point
/// prefix (whitespace, sign, digits, fraction and exponent), or 0.0.
fn parse_sqlite_real(text: &str) -> f64 {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let start = index;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        index += 1;
    }
    let mut digits = 0usize;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
        digits += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0.0;
    }
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        let mut end = index + 1;
        if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
            end += 1;
        }
        let exponent_start = end;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > exponent_start {
            index = end;
        }
    }
    text[start..index].parse().unwrap_or(0.0)
}

fn sorted_rows(mut rows: Vec<Vec<String>>, sort: SortMode) -> Vec<Vec<String>> {
    match sort {
        SortMode::Keep => rows,
        SortMode::Rows => {
            rows.sort();
            rows
        }
        SortMode::Values => {
            let mut values = rows.into_iter().flatten().collect::<Vec<_>>();
            values.sort();
            values.into_iter().map(|value| vec![value]).collect()
        }
    }
}

struct OutputLines {
    /// One line per row, values space-joined (the style this harness' scripts
    /// use).
    row_major: Vec<String>,
    /// One line per value (the style the official corpus uses).
    value_major: Vec<String>,
}

fn output_lines(rows: &[Vec<String>], sort: SortMode) -> OutputLines {
    let row_major = match sort {
        SortMode::Values => rows.iter().flatten().cloned().collect(),
        SortMode::Keep | SortMode::Rows => rows.iter().map(|row| row.join(" ")).collect(),
    };
    let value_major = rows.iter().flatten().cloned().collect();
    OutputLines {
        row_major,
        value_major,
    }
}

fn parse_hash_line(line: &str) -> Option<(usize, &str)> {
    let parts = line.split(' ').collect::<Vec<_>>();
    if parts.len() != 5 || parts[1] != "values" || parts[2] != "hashing" || parts[3] != "to" {
        return None;
    }
    let count = parts[0].parse().ok()?;
    let digest = parts[4];
    if digest.len() == 32 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some((count, digest))
    } else {
        None
    }
}

/// MD5 over every value followed by `\n`, as the sqllogictest format specifies.
fn hash_values(values: &[String]) -> String {
    let mut input = String::new();
    for value in values {
        input.push_str(value);
        input.push('\n');
    }
    hex_digest(&md5(input.as_bytes()))
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Keep,
    Rows,
    Values,
}

#[derive(Debug)]
enum Kind {
    Statement {
        expect_error: bool,
    },
    Query {
        types: String,
        sort: SortMode,
        label: Option<String>,
    },
}

#[derive(Debug)]
struct Record {
    /// 1-based line number of the record header.
    line: usize,
    skip: bool,
    hash_threshold: usize,
    kind: Kind,
    sql: String,
    expected: Vec<String>,
}

#[derive(Default)]
struct Conditions {
    skipif: Vec<String>,
    onlyif: Vec<String>,
}

impl Conditions {
    fn allows(&self) -> bool {
        if self
            .skipif
            .iter()
            .any(|engine| engine.eq_ignore_ascii_case(ENGINE))
        {
            return false;
        }
        self.onlyif.is_empty()
            || self
                .onlyif
                .iter()
                .all(|engine| engine.eq_ignore_ascii_case(ENGINE))
    }

    fn clear(&mut self) {
        self.skipif.clear();
        self.onlyif.clear();
    }
}

/// A parsed script plus the control records the harness does not understand.
struct Parsed {
    records: Vec<Record>,
    /// `(1-based line, record kind)` for unsupported control records.
    unsupported: Vec<(usize, String)>,
}

#[allow(clippy::too_many_lines)]
fn parse(text: &str) -> Parsed {
    let lines = text
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>();
    let mut records = Vec::new();
    let mut unsupported = Vec::new();
    let mut conditions = Conditions::default();
    // The reference sqllogictest runner hashes results with more than 8
    // values unless a script sets hash-threshold.
    let mut hash_threshold = 8usize;
    let mut index = 0usize;

    while index < lines.len() {
        let line = lines[index];
        if line.is_empty() || line.starts_with('#') {
            index += 1;
            continue;
        }
        let words = line.split_whitespace().collect::<Vec<_>>();
        match words.first().copied().unwrap_or_default() {
            "hash-threshold" => {
                if let Some(value) = words.get(1).and_then(|word| word.parse().ok()) {
                    hash_threshold = value;
                }
                index += 1;
            }
            "halt" => {
                // Like the reference runner, halt ends the script regardless of
                // any conditions left over from earlier control records.
                break;
            }
            "skipif" => {
                if let Some(engine) = words.get(1) {
                    conditions.skipif.push((*engine).to_string());
                }
                index += 1;
            }
            "onlyif" => {
                if let Some(engine) = words.get(1) {
                    conditions.onlyif.push((*engine).to_string());
                }
                index += 1;
            }
            "statement" => {
                let start = index + 1;
                let expect_error = words.get(1) == Some(&"error");
                index += 1;
                let mut sql = Vec::new();
                while index < lines.len() && !lines[index].is_empty() {
                    let current = lines[index];
                    if current == "----" {
                        index += 1;
                        while index < lines.len() && !lines[index].is_empty() {
                            index += 1;
                        }
                        break;
                    }
                    if !current.starts_with('#') {
                        sql.push(current);
                    }
                    index += 1;
                }
                records.push(Record {
                    line: start,
                    skip: !conditions.allows(),
                    hash_threshold,
                    kind: Kind::Statement { expect_error },
                    sql: sql.join("\n"),
                    expected: Vec::new(),
                });
                conditions.clear();
            }
            "query" => {
                let start = index + 1;
                let types = words.get(1).copied().unwrap_or_default().to_string();
                let mut sort = SortMode::Keep;
                let mut label = None;
                match words.get(2).copied() {
                    Some("rowsort") => sort = SortMode::Rows,
                    Some("valuesort") => sort = SortMode::Values,
                    Some("nosort") | None => {}
                    Some(other) => label = Some(other.to_string()),
                }
                if label.is_none()
                    && let Some(other) = words.get(3)
                {
                    label = Some((*other).to_string());
                }
                index += 1;
                let mut sql = Vec::new();
                let mut expected = Vec::new();
                let mut in_expected = false;
                while index < lines.len() && !lines[index].is_empty() {
                    let current = lines[index];
                    if !in_expected && current == "----" {
                        in_expected = true;
                    } else if in_expected {
                        expected.push(current.to_string());
                    } else if !current.starts_with('#') {
                        sql.push(current);
                    }
                    index += 1;
                }
                records.push(Record {
                    line: start,
                    skip: !conditions.allows(),
                    hash_threshold,
                    kind: Kind::Query { types, sort, label },
                    sql: sql.join("\n"),
                    expected,
                });
                conditions.clear();
            }
            _ => {
                // Unknown control record: remember it for the report (unless a
                // condition skips it) and skip its body.
                if conditions.allows() {
                    let kind = words.first().copied().unwrap_or_default().to_string();
                    unsupported.push((index + 1, kind));
                }
                conditions.clear();
                index += 1;
                while index < lines.len() && !lines[index].is_empty() {
                    index += 1;
                }
            }
        }
    }
    Parsed {
        records,
        unsupported,
    }
}

// ---------------------------------------------------------------------------
// MD5 (RFC 1321), implemented in safe std-only Rust
// ---------------------------------------------------------------------------

const MD5_SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_CONSTANTS: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

#[allow(clippy::many_single_char_names, clippy::similar_names)]
fn md5(input: &[u8]) -> [u8; 16] {
    let mut message = input.to_vec();
    let bit_length = (input.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_le_bytes());

    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for chunk in message.as_chunks::<64>().0 {
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(chunk.as_chunks::<4>().0) {
            *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(MD5_CONSTANTS[i])
                .wrapping_add(words[g])
                .rotate_left(MD5_SHIFTS[i]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(rotated);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    for (slot, value) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
    digest
}

fn hex_digest(digest: &[u8; 16]) -> String {
    digest
        .iter()
        .fold(String::with_capacity(32), |mut out, byte| {
            write!(out, "{byte:02x}").expect("writing to a String cannot fail");
            out
        })
}
