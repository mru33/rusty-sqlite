//! Differential tests for the public streaming execution API:
//! `rusty_sqlite::exec::executor::{RowSink, StreamingOutcome,
//! execute_streaming_with_params}`.
//!
//! Every streamable query is compared against buffered `execute_with_params`
//! and, when the reference shell is available, against `no rust/sqlite3`.
//! Queries outside the streaming fast path must return
//! `StreamingOutcome::Buffered` without ever calling the sink. Sink errors,
//! interrupt/progress callbacks and the CLI's streaming argv path are covered
//! as well.

use std::{
    cell::Cell,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
};

use rusty_sqlite::{
    exec::{
        executor::{
            execute_all, execute_all_with_params, execute_streaming_with_params,
            execute_with_params, QueryResult, RowSink, StreamingOutcome,
        },
        params::Params,
    },
    storage::{
        pager::{ExecControl, Pager},
        record::Value,
    },
    Error,
};

const SQLITE3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const TEST_ROOT: &str = "/tmp/opencode";

const FIXTURE_SQL: &str = "\
CREATE TABLE bench(id INTEGER PRIMARY KEY, text TEXT, num INTEGER);
INSERT INTO bench VALUES
    (1, 'alpha', 10),
    (2, 'beta', -3),
    (3, 'gamma', NULL),
    (4, 'alpha', 0),
    (5, '', 42);
CREATE TABLE tags(id INTEGER, tag TEXT);
INSERT INTO tags VALUES (1, 'red'), (2, 'blue'), (4, 'green');
CREATE TABLE edge(id INTEGER PRIMARY KEY, v);
INSERT INTO edge VALUES
    (1, NULL),
    (2, x'00ff41'),
    (3, 'ctrl' || char(1, 9, 13, 127)),
    (4, ''),
    (5, 'dup'),
    (6, 'dup');
";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let path = Path::new(TEST_ROOT).join(format!(
            "rusty-row-sink-parity-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("failed to create temp directory");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Creates the shared fixture, using the reference shell when present so the
/// database is independent of the implementation under test.
fn create_fixture(db: &Path) -> Pager {
    if oracle_available() {
        let output = Command::new(SQLITE3)
            .arg(db)
            .arg(FIXTURE_SQL)
            .output()
            .expect("failed to run the reference sqlite3 for fixture setup");
        assert!(
            output.status.success(),
            "oracle fixture setup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.is_empty(),
            "oracle fixture setup printed output: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        Pager::open(db).expect("failed to open fixture database")
    } else {
        let mut pager = Pager::open_or_create(db).expect("failed to create fixture database");
        execute_all(&mut pager, FIXTURE_SQL).expect("failed to create fixture schema");
        pager
    }
}

fn render(columns: &[String], rows: &[Vec<Value>]) -> String {
    let mut out = String::new();
    out.push_str(&columns.join("|"));
    out.push('\n');
    for row in rows {
        let cells: Vec<String> = row.iter().map(Value::to_cli_string).collect();
        out.push_str(&cells.join("|"));
        out.push('\n');
    }
    out
}

fn oracle_output(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg("-header")
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "oracle failed for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "oracle wrote stderr for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("oracle output is not UTF-8")
}

#[derive(Default)]
struct CollectSink {
    column_calls: usize,
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    fail_in_columns: bool,
    fail_on_row: Option<usize>,
}

impl RowSink for CollectSink {
    fn columns(&mut self, columns: &[String]) -> rusty_sqlite::Result<()> {
        self.column_calls += 1;
        if self.fail_in_columns {
            return Err(Error::Message("columns stop".into()));
        }
        self.columns = columns.to_vec();
        Ok(())
    }

    fn row(&mut self, values: &[Value]) -> rusty_sqlite::Result<()> {
        if self.fail_on_row == Some(self.rows.len()) {
            return Err(Error::Message("sink stop".into()));
        }
        self.rows.push(values.to_vec());
        Ok(())
    }
}

fn assert_streamed_matches(
    pager: &mut Pager,
    sql: &str,
    params: &Params,
    expected: &QueryResult,
) -> CollectSink {
    let mut sink = CollectSink::default();
    let outcome = execute_streaming_with_params(pager, sql, params, &mut sink)
        .unwrap_or_else(|err| panic!("{sql}: streaming failed: {err}"));
    assert!(
        matches!(&outcome, StreamingOutcome::Streamed),
        "{sql}: expected StreamingOutcome::Streamed, got {outcome:?}"
    );
    assert_eq!(
        sink.column_calls, 1,
        "{sql}: columns must be delivered once"
    );
    assert_eq!(sink.columns, expected.columns, "{sql}: columns differ");
    assert_eq!(sink.rows, expected.rows, "{sql}: rows differ");
    sink
}

#[test]
fn streamed_single_table_selects_match_buffered_and_oracle() {
    let dir = TempDir::new("streamed-selects");
    let db = dir.join("data.db");
    let mut pager = create_fixture(&db);

    let queries = [
        "SELECT text FROM bench;",
        "SELECT * FROM bench;",
        "SELECT text, text AS repeated FROM bench;",
        "SELECT id + 1 AS next_id, text FROM bench WHERE id IN (1, 3, 4);",
        "SELECT id, text, num FROM bench WHERE num IS NOT NULL;",
        "SELECT text FROM bench WHERE id = 999;",
    ];
    for sql in queries {
        let params = Params::new();
        let expected = execute_with_params(&mut pager, sql, &params).expect(sql);
        let sink = assert_streamed_matches(&mut pager, sql, &params, &expected);

        if oracle_available() {
            let oracle = oracle_output(&db, sql);
            assert_eq!(
                render(&sink.columns, &sink.rows),
                oracle,
                "{sql}: streaming output differs from oracle"
            );
        }
    }

    // Positional parameter binding goes through the streaming path.
    let mut positional = Params::new();
    positional.push(Value::Integer(2));
    let sql = "SELECT text FROM bench WHERE id = ?;";
    let expected = execute_with_params(&mut pager, sql, &positional).unwrap();
    let sink = assert_streamed_matches(&mut pager, sql, &positional, &expected);
    assert_eq!(sink.rows, vec![vec![Value::Text("beta".into())]]);

    // Named parameter binding goes through the streaming path.
    let mut named = Params::new();
    named.bind(":name", Value::Text("alpha".into()));
    let sql = "SELECT id FROM bench WHERE text = :name;";
    let expected = execute_with_params(&mut pager, sql, &named).unwrap();
    let sink = assert_streamed_matches(&mut pager, sql, &named, &expected);
    assert_eq!(
        sink.rows,
        vec![vec![Value::Integer(1)], vec![Value::Integer(4)]]
    );
}

#[test]
fn edge_values_stream_exactly_and_match_oracle_bytes() {
    let dir = TempDir::new("edge-values");
    let db = dir.join("data.db");
    let mut pager = create_fixture(&db);

    let sql = "SELECT id, v FROM edge;";
    let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
    let sink = assert_streamed_matches(&mut pager, sql, &Params::new(), &expected);

    assert_eq!(sink.rows.len(), 6);
    assert_eq!(sink.rows[0], vec![Value::Integer(1), Value::Null]);
    assert_eq!(
        sink.rows[1],
        vec![Value::Integer(2), Value::Blob(vec![0x00, 0xff, 0x41])]
    );
    assert_eq!(
        sink.rows[2],
        vec![Value::Integer(3), Value::Text("ctrl\u{1}\t\r\u{7f}".into())]
    );
    assert_eq!(
        sink.rows[3],
        vec![Value::Integer(4), Value::Text(String::new())]
    );
    assert_eq!(
        sink.rows[4],
        vec![Value::Integer(5), Value::Text("dup".into())]
    );
    assert_eq!(
        sink.rows[5],
        vec![Value::Integer(6), Value::Text("dup".into())]
    );

    // Projections over the same edge rows keep NULL/BLOB/control values exact.
    for sql in [
        "SELECT v FROM edge WHERE id IN (1, 2, 3);",
        "SELECT id AS row_id, v AS payload FROM edge WHERE id >= 4;",
    ] {
        let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
        let streamed = assert_streamed_matches(&mut pager, sql, &Params::new(), &expected);
        assert_eq!(streamed.columns, expected.columns, "{sql}");
    }

    // Verify the raw NULL/BLOB/control bytes against the reference shell via
    // lossless SQL rendering (the shell's raw list output is byte-compared by
    // the CLI parity test below).
    if oracle_available() {
        let sql = "SELECT id, typeof(v) AS kind, hex(CAST(v AS BLOB)) AS bytes FROM edge;";
        let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
        let streamed = assert_streamed_matches(&mut pager, sql, &Params::new(), &expected);
        assert_eq!(
            render(&streamed.columns, &streamed.rows),
            oracle_output(&db, sql),
            "{sql}: edge bytes differ from oracle"
        );
    }
}

#[test]
fn unstreamable_queries_fall_back_without_calling_sink() {
    let dir = TempDir::new("fallback");
    let db = dir.join("data.db");
    let mut pager = create_fixture(&db);

    let queries = [
        "SELECT count(*) AS n FROM bench;",
        "SELECT num, count(*) AS n FROM bench GROUP BY num ORDER BY num;",
        "SELECT text FROM bench LIMIT 2;",
        "SELECT text FROM bench LIMIT 2 OFFSET 1;",
        "SELECT DISTINCT text FROM bench ORDER BY text;",
        "SELECT id, row_number() OVER (ORDER BY id) AS rn FROM bench;",
        "SELECT bench.id, bench.text, tags.tag FROM bench JOIN tags ON tags.id = bench.id ORDER BY bench.id;",
        "SELECT bench.id, tags.tag FROM bench LEFT JOIN tags ON tags.id = bench.id ORDER BY bench.id;",
        "SELECT text FROM bench ORDER BY id;",
        "WITH picked AS (SELECT text FROM bench WHERE num IS NOT NULL) SELECT text FROM picked;",
        "SELECT * FROM (SELECT text FROM bench WHERE id < 3);",
        "SELECT id FROM bench WHERE id IN (SELECT id FROM tags);",
    ];
    for sql in queries {
        let params = Params::new();
        let expected = execute_with_params(&mut pager, sql, &params).expect(sql);
        let mut sink = CollectSink::default();
        let outcome = execute_streaming_with_params(&mut pager, sql, &params, &mut sink)
            .unwrap_or_else(|err| panic!("{sql}: fallback failed: {err}"));
        match outcome {
            StreamingOutcome::Buffered(result) => {
                assert_eq!(result.columns, expected.columns, "{sql}: columns differ");
                assert_eq!(result.rows, expected.rows, "{sql}: rows differ");
            }
            StreamingOutcome::Streamed => {
                panic!("{sql}: expected StreamingOutcome::Buffered fallback");
            }
        }
        assert_eq!(
            sink.column_calls, 0,
            "{sql}: fallback must not call sink.columns"
        );
        assert!(
            sink.columns.is_empty() && sink.rows.is_empty(),
            "{sql}: fallback must not deliver partial rows"
        );

        if oracle_available() {
            assert_eq!(
                render(&expected.columns, &expected.rows),
                oracle_output(&db, sql),
                "{sql}: buffered fallback differs from oracle"
            );
        }
    }

    // A sink that would fail must never be invoked for a fallback query.
    let mut failing_sink = CollectSink {
        fail_in_columns: true,
        fail_on_row: Some(0),
        ..CollectSink::default()
    };
    let outcome = execute_streaming_with_params(
        &mut pager,
        "SELECT count(*) AS n FROM bench;",
        &Params::new(),
        &mut failing_sink,
    )
    .expect("fallback must not call the failing sink");
    assert!(matches!(
        &outcome,
        StreamingOutcome::Buffered(result) if result.rows == vec![vec![Value::Integer(5)]]
    ));
    assert_eq!(failing_sink.column_calls, 0);

    // Tables in the TEMP schema are outside the main-only vector scan.
    execute_with_params(
        &mut pager,
        "CREATE TEMP TABLE temp_bench(text TEXT);",
        &Params::new(),
    )
    .unwrap();
    execute_with_params(
        &mut pager,
        "INSERT INTO temp_bench VALUES ('temp-a'), ('temp-b');",
        &Params::new(),
    )
    .unwrap();
    let sql = "SELECT text FROM temp_bench;";
    let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
    let mut sink = CollectSink::default();
    let outcome =
        execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink).unwrap();
    match outcome {
        StreamingOutcome::Buffered(result) => {
            assert_eq!(result.columns, expected.columns);
            assert_eq!(result.rows, expected.rows);
        }
        StreamingOutcome::Streamed => panic!("TEMP table query should fall back"),
    }
    assert_eq!(sink.column_calls, 0);
    assert_eq!(sink.rows, [] as [std::vec::Vec<rusty_sqlite::storage::record::Value>; 0]);
}

#[test]
fn sink_errors_propagate_and_preserve_transaction_state() {
    let mut pager = Pager::open_memory().unwrap();
    execute_all(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c');",
    )
    .unwrap();
    let sql = "SELECT id FROM t;";

    // A row error in an implicit transaction propagates unchanged, keeps the
    // rows already delivered, and rolls back the implicit transaction.
    let mut sink = CollectSink {
        fail_on_row: Some(1),
        ..CollectSink::default()
    };
    let err = execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink)
        .expect_err("sink error must propagate");
    assert!(
        matches!(&err, Error::Message(message) if message == "sink stop"),
        "unexpected error: {err}"
    );
    assert_eq!(sink.column_calls, 1);
    assert_eq!(sink.columns, vec!["id".to_owned()]);
    assert_eq!(sink.rows, vec![vec![Value::Integer(1)]]);
    assert!(
        !pager.in_transaction(),
        "implicit transaction must be rolled back after a sink error"
    );

    // The pager remains usable afterwards.
    let after = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
    assert_eq!(after.rows.len(), 3);

    // A columns error also propagates without delivering any row.
    let mut sink = CollectSink {
        fail_in_columns: true,
        ..CollectSink::default()
    };
    let err = execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink)
        .expect_err("columns error must propagate");
    assert!(
        matches!(&err, Error::Message(message) if message == "columns stop"),
        "unexpected error: {err}"
    );
    assert_eq!(sink.column_calls, 1);
    assert_eq!(sink.columns, [] as [std::string::String; 0]);
    assert_eq!(sink.rows, [] as [std::vec::Vec<rusty_sqlite::storage::record::Value>; 0]);
    assert!(
        !pager.in_transaction(),
        "implicit transaction must be rolled back after a columns error"
    );

    // Inside an explicit transaction the error is returned to the caller and
    // the transaction stays open until the caller commits or rolls back.
    pager.begin().unwrap();
    assert!(pager.in_transaction());
    let mut sink = CollectSink {
        fail_on_row: Some(2),
        ..CollectSink::default()
    };
    let err = execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink)
        .expect_err("sink error inside explicit transaction must propagate");
    assert!(
        matches!(&err, Error::Message(message) if message == "sink stop"),
        "unexpected error: {err}"
    );
    assert_eq!(
        sink.rows,
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert!(
        pager.in_transaction(),
        "explicit transaction must remain open after a sink error"
    );
    let in_transaction = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
    assert_eq!(in_transaction.rows.len(), 3);
    pager.rollback().unwrap();
    assert!(!pager.in_transaction());
    let after_rollback = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
    assert_eq!(after_rollback.rows.len(), 3);
}

#[test]
fn interrupt_and_progress_parity() {
    fn aborting_control(use_progress: bool) -> ExecControl {
        ExecControl {
            interrupted: Box::new(move || !use_progress),
            progress: if use_progress {
                Some(Box::new(|| false))
            } else {
                None
            },
            interval: 1,
            countdown: 0,
        }
    }

    let mut pager = Pager::open_memory().unwrap();
    execute_all(
        &mut pager,
        "CREATE TABLE t(id INTEGER PRIMARY KEY);
         INSERT INTO t VALUES (1), (2), (3);",
    )
    .unwrap();


    for use_progress in [false, true] {
        let label = if use_progress {
            "progress abort"
        } else {
            "interrupt"
        };

        let mut sink = CollectSink::default();
        pager.set_exec_control(Some(aborting_control(use_progress)));
        let err = execute_streaming_with_params(
            &mut pager,
            "SELECT id FROM t;",
            &Params::new(),
            &mut sink,
        )
        .expect_err("streaming execution must be interrupted");
        assert!(
            matches!(err, Error::Interrupted),
            "{label}: streaming error was {err}"
        );
        assert_eq!(
            sink.column_calls, 0,
            "{label}: sink.columns must not run after abort"
        );
        assert!(
            sink.rows.is_empty(),
            "{label}: no rows may be delivered after abort"
        );
        assert!(
            !pager.in_transaction(),
            "{label}: implicit transaction must be rolled back"
        );

        pager.set_exec_control(Some(aborting_control(use_progress)));
        let err = execute_with_params(&mut pager, "SELECT id FROM t;", &Params::new())
            .expect_err("buffered execution must be interrupted");
        assert!(
            matches!(err, Error::Interrupted),
            "{label}: buffered error was {err}"
        );
        pager.set_exec_control(None);
    }

    // A progress handler that keeps returning true does not abort and is
    // consulted during streaming; the result matches buffered execution.
    let expected = execute_with_params(&mut pager, "SELECT id FROM t;", &Params::new()).unwrap();
    let progress_calls = Rc::new(Cell::new(0usize));
    let calls = Rc::clone(&progress_calls);
    pager.set_exec_control(Some(ExecControl {
        interrupted: Box::new(|| false),
        progress: Some(Box::new(move || {
            calls.set(calls.get() + 1);
            true
        })),
        interval: 1,
        countdown: 0,
    }));
    let mut sink = CollectSink::default();
    let outcome =
        execute_streaming_with_params(&mut pager, "SELECT id FROM t;", &Params::new(), &mut sink)
            .unwrap();
    assert!(matches!(&outcome, StreamingOutcome::Streamed));
    assert_eq!(sink.columns, expected.columns);
    assert_eq!(sink.rows, expected.rows);
    assert!(
        progress_calls.get() > 0,
        "progress handler was never consulted"
    );
    pager.set_exec_control(None);
}

#[test]
fn comment_only_sql_is_buffered_like_execute_all() {
    let mut pager = Pager::open_memory().unwrap();
    for sql in ["-- just a comment", "-- comment\n"] {
        let mut sink = CollectSink::default();
        let outcome =
            execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink).unwrap();
        match outcome {
            StreamingOutcome::Buffered(result) => {
                assert!(result.columns.is_empty(), "{sql:?}");
                assert!(result.rows.is_empty(), "{sql:?}");
            }
            StreamingOutcome::Streamed => panic!("comment-only SQL should be buffered: {sql:?}"),
        }
        assert_eq!(sink.column_calls, 0);
        assert_eq!(sink.columns, [] as [std::string::String; 0]);
        assert_eq!(sink.rows, [] as [std::vec::Vec<rusty_sqlite::storage::record::Value>; 0]);
        assert!(
            execute_all_with_params(&mut pager, sql, &Params::new())
                .unwrap()
                .is_empty(),
            "{sql:?}: execute_all_with_params should return no results"
        );
    }
}

#[test]
fn multi_statement_and_dot_commands_fail_consistently_without_partial_rows() {
    let mut pager = Pager::open_memory().unwrap();
    execute_all(
        &mut pager,
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2);",
    )
    .unwrap();

    let inputs = [
        "SELECT a FROM t; SELECT a FROM t;",
        ".tables",
        ".headers on\nSELECT a FROM t;",
    ];
    for sql in inputs {
        let buffered_err = execute_with_params(&mut pager, sql, &Params::new())
            .expect_err("buffered single-statement execution must reject input")
            .to_string();
        let mut sink = CollectSink::default();
        let streaming_err =
            execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink)
                .expect_err("streaming single-statement execution must reject input")
                .to_string();
        assert_eq!(
            streaming_err, buffered_err,
            "{sql:?}: error text differs from execute_with_params"
        );
        assert_eq!(
            sink.column_calls, 0,
            "{sql:?}: rejected input must not call sink.columns"
        );
        assert!(
            sink.columns.is_empty() && sink.rows.is_empty(),
            "{sql:?}: rejected input must not deliver partial rows"
        );
        assert!(
            !pager.in_transaction(),
            "{sql:?}: no transaction may be left open"
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOutcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl CliOutcome {
    fn from_output(output: std::process::Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

fn run_shell_argv(program: &str, db: &Path, args: &[&str]) -> CliOutcome {
    let output = Command::new(program)
        .arg(db)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to run shell with arguments");
    CliOutcome::from_output(output)
}

fn run_shell_stdin(program: &str, db: &Path, input: &str) -> CliOutcome {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write stdin");
    CliOutcome::from_output(child.wait_with_output().expect("failed to wait for shell"))
}

#[test]
fn cli_streaming_argv_matches_buffered_stdin_and_oracle() {
    if !oracle_available() {
        eprintln!("skipping CLI oracle parity: reference sqlite3 not found");
        return;
    }
    let dir = TempDir::new("cli");
    let db = dir.join("data.db");
    drop(create_fixture(&db));

    let cli = env!("CARGO_BIN_EXE_rusty-sqlite");
    let queries = [
        "SELECT text FROM bench;",
        "SELECT * FROM bench WHERE id > 1;",
        "SELECT text, text AS repeated FROM bench;",
        "SELECT text FROM bench WHERE id = 999;",
        "SELECT id, v FROM edge;",
        "SELECT count(*) AS n FROM bench;",
        "SELECT text FROM bench LIMIT 2;",
        "SELECT bench.id, bench.text, tags.tag FROM bench JOIN tags ON tags.id = bench.id ORDER BY bench.id;",
        "SELECT text FROM bench ORDER BY id;",
        "SELECT text FROM bench; SELECT id FROM bench;",
    ];
    for sql in queries {
        let script = format!("{sql}\n");
        let ours_argv = run_shell_argv(cli, &db, &[sql]);
        let ours_stdin = run_shell_stdin(cli, &db, &script);
        let reference_argv = run_shell_argv(SQLITE3, &db, &[sql]);
        let reference_stdin = run_shell_stdin(SQLITE3, &db, &script);

        assert_eq!(
            ours_argv, reference_argv,
            "{sql}: CLI argv (streaming path) differs from oracle argv"
        );
        assert_eq!(
            ours_stdin, reference_stdin,
            "{sql}: CLI stdin (buffered path) differs from oracle stdin"
        );
        assert_eq!(
            ours_argv, ours_stdin,
            "{sql}: CLI streaming argv differs from buffered stdin"
        );
        assert_eq!(
            ours_argv.code,
            Some(0),
            "{sql}: CLI failed with stderr: {}",
            String::from_utf8_lossy(&ours_argv.stderr)
        );
    }

    // Dot-command scripts run through stdin and must match the reference
    // shell byte-for-byte (stdout, stderr and exit code).
    let scripts = [
        ".headers on\nSELECT text FROM bench;\n",
        ".headers on\n.mode list\n.separator ,\nSELECT id, text FROM bench WHERE id <= 2;\n",
        ".mode csv\nSELECT id, text FROM bench WHERE id >= 4;\n",
    ];
    for script in scripts {
        let ours = run_shell_stdin(cli, &db, script);
        let reference = run_shell_stdin(SQLITE3, &db, script);
        assert_eq!(ours, reference, "dot-command script {script:?}");
        assert_eq!(
            ours.code,
            Some(0),
            "dot-command script failed: {}",
            String::from_utf8_lossy(&ours.stderr)
        );
    }

    // Multiple command-line arguments disable the streaming path; the dot
    // command plus SQL still matches the reference.
    let args = [".headers on", "SELECT id, text FROM bench WHERE id <= 2;"];
    let ours = run_shell_argv(cli, &db, &args);
    let reference = run_shell_argv(SQLITE3, &db, &args);
    assert_eq!(ours, reference, "multi-argument dot command + SQL");
    assert_eq!(ours.code, Some(0));
}
