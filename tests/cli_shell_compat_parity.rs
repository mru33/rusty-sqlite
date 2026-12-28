//! Differential CLI tests for shell compatibility fixes: `.exit`/`.quit`
//! statuses, `.limit length`, unknown argv options, SQL arguments beginning
//! with `--`, dot-command diagnostics, and `.read`/`.echo`/`.headers`.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

/// The pinned reference SQLite 3.55.0 shell, resolved from the crate root so
/// tests that use another working directory still find it.
const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

/// Raw result of one shell invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Outcome {
    fn from_output(output: Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

/// A scratch directory under `/tmp/opencode`, removed when dropped.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = Path::new("/tmp/opencode");
        fs::create_dir_all(base).expect("failed to create /tmp/opencode");
        let path = base.join(format!(
            "cli-shell-compat-parity-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Runs `program db` with `input` on stdin, in `cwd`.
fn run_stdin(program: &str, db: &Path, input: &str, cwd: &Path) -> Outcome {
    let mut child = Command::new(program)
        .current_dir(cwd)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the shell");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    Outcome::from_output(child.wait_with_output().expect("failed to wait for the shell"))
}

/// Runs `program args...` with stdin closed, in `cwd`.
fn run_args(program: &str, args: &[&str], cwd: &Path) -> Outcome {
    let output = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to run the shell");
    Outcome::from_output(output)
}

/// Replaces the first occurrence of `needle` with `replacement`.
fn replace_first(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    assert!(!needle.is_empty());
    match haystack
        .windows(needle.len())
        .position(|window| window == needle)
    {
        Some(pos) => {
            let mut out = Vec::with_capacity(haystack.len() - needle.len() + replacement.len());
            out.extend_from_slice(&haystack[..pos]);
            out.extend_from_slice(replacement);
            out.extend_from_slice(&haystack[pos + needle.len()..]);
            out
        }
        None => haystack.to_vec(),
    }
}

fn as_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Asserts the CLI and reference shell produce exactly the same result.
fn assert_same(label: &str, ours: &Outcome, oracle: &Outcome) {
    assert_eq!(
        ours, oracle,
        "mismatch for {label}\nours: code={:?} stdout={:?} stderr={:?}\noracle: code={:?} stdout={:?} stderr={:?}",
        ours.code,
        as_text(&ours.stdout),
        as_text(&ours.stderr),
        oracle.code,
        as_text(&oracle.stdout),
        as_text(&oracle.stderr),
    );
}

/// Asserts the CLI and reference shell produce the same result after
/// replacing argv[0] paths in stderr with a placeholder.
fn assert_same_argv0(
    label: &str,
    ours: &Outcome,
    oracle: &Outcome,
) -> (Vec<u8>, Vec<u8>) {
    let placeholder = b"<SHELL>";
    let our_err = replace_first(&ours.stderr, cli().as_bytes(), placeholder);
    let ref_err = replace_first(&oracle.stderr, REFERENCE_SHELL.as_bytes(), placeholder);
    assert_eq!(
        ours.code, oracle.code,
        "exit code mismatch for {label}: ours={:?} oracle={:?}",
        ours.code, oracle.code
    );
    assert_eq!(
        ours.stdout, oracle.stdout,
        "stdout mismatch for {label}: ours={:?} oracle={:?}",
        as_text(&ours.stdout),
        as_text(&oracle.stdout)
    );
    assert_eq!(
        our_err, ref_err,
        "stderr mismatch for {label}: ours={:?} oracle={:?}",
        as_text(&our_err),
        as_text(&ref_err)
    );
    (our_err, ref_err)
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn exit_and_quit_statuses_match_reference() {
    let dir = TempDir::new("exit");
    let memory = Path::new(":memory:");

    // Via stdin, including a trailing statement that must not run.
    for (input, expected_code) in [
        (".exit 7\n", 7),
        (".exit 300\n", 44),
        (".exit\n", 0),
        (".quit\n", 0),
        (".exit 7\nSELECT 1;\n", 7),
    ] {
        let ours = run_stdin(cli(), memory, input, dir.path());
        let oracle = run_stdin(REFERENCE_SHELL, memory, input, dir.path());
        assert_same(&format!("stdin {input:?}"), &ours, &oracle);
        assert_eq!(
            ours.code,
            Some(expected_code),
            "unexpected stdin exit code for {input:?}"
        );
        assert_eq!(ours.stdout, b"", "unexpected stdout for {input:?}");
        assert_eq!(ours.stderr, b"", "unexpected stderr for {input:?}");
    }

    // Via a command-line argument.
    for (command, expected_code) in [
        (".exit 7", 7),
        (".exit 300", 44),
        (".exit", 0),
        (".quit", 0),
    ] {
        let args = [":memory:", command];
        let ours = run_args(cli(), &args, dir.path());
        let oracle = run_args(REFERENCE_SHELL, &args, dir.path());
        assert_same(&format!("argv {command:?}"), &ours, &oracle);
        assert_eq!(
            ours.code,
            Some(expected_code),
            "unexpected argv exit code for {command:?}"
        );
        assert_eq!(ours.stdout, b"", "unexpected stdout for {command:?}");
        assert_eq!(ours.stderr, b"", "unexpected stderr for {command:?}");
    }
}

#[test]
fn limit_length_behavior_matches_reference() {
    let dir = TempDir::new("limit");
    let memory = Path::new(":memory:");

    // The reference shell clamps `.limit length` to [30, 1000000000].
    for (argument, expected_effective) in [
        ("0", "30"),
        ("1", "30"),
        ("29", "30"),
        ("abc", "30"),
        ("0x10", "30"),
        ("9999999999", "1000000000"),
        ("-1", "1000000000"),
    ] {
        let set_only = format!(".limit length {argument}\n");
        let ours = run_stdin(cli(), memory, &set_only, dir.path());
        let oracle = run_stdin(REFERENCE_SHELL, memory, &set_only, dir.path());
        assert_same(&format!("set only {set_only:?}"), &ours, &oracle);
        assert_eq!(ours, oracle);
        assert_eq!(ours.code, Some(0));
        assert_eq!(ours.stdout, b"");
        assert_eq!(ours.stderr, b"");

        let query = format!(".limit length {argument}\n.limit length\n.limit\n");
        let ours = run_stdin(cli(), memory, &query, dir.path());
        let oracle = run_stdin(REFERENCE_SHELL, memory, &query, dir.path());
        assert_same(&format!("query {query:?}"), &ours, &oracle);
        assert_eq!(ours.code, Some(0));
        assert_eq!(ours.stderr, b"");

        let expected_first_line = format!("              length {expected_effective}\n");
        assert!(
            ours.stdout.starts_with(expected_first_line.as_bytes()),
            "expected stdout to start with {expected_first_line:?}, got {:?}",
            as_text(&ours.stdout)
        );
    }

    // Bare `.limit` prints the current table too.
    let ours = run_stdin(cli(), memory, ".limit\n", dir.path());
    let oracle = run_stdin(REFERENCE_SHELL, memory, ".limit\n", dir.path());
    assert_same("bare .limit", &ours, &oracle);
    assert_eq!(ours.code, Some(0));
    assert_eq!(ours.stderr, b"");
}

#[test]
fn unknown_argv_option_matches_reference_and_creates_no_x_file() {
    let dir = TempDir::new("unknown-option");
    let repo_x = repo_root().join("-x");
    let temp_x = dir.path().join("-x");
    assert!(!repo_x.exists(), "stray -x file existed in repo root");
    assert!(!temp_x.exists(), "stray -x file existed in temp cwd");

    for args in [["-x", ":memory:"], ["--foo", ":memory:"]] {
        let ours = run_args(cli(), &args, dir.path());
        let oracle = run_args(REFERENCE_SHELL, &args, dir.path());
        let (our_err, ref_err) = assert_same_argv0(&format!("args {args:?}"), &ours, &oracle);
        assert_eq!(ours.code, Some(1), "unexpected exit code for {args:?}");
        assert_eq!(oracle.code, Some(1));
        assert_eq!(ours.stdout, b"", "unexpected stdout for {args:?}");
        let option = args[0].trim_start_matches('-');
        let expected = format!(
            "<SHELL>: Error: unknown option: -{option}\nUse -help for a list of options.\n"
        );
        assert_eq!(as_text(&our_err), expected);
        assert_eq!(as_text(&ref_err), expected);
        assert!(
            !repo_x.exists(),
            "unknown option created -x in repo root: {}",
            repo_x.display()
        );
        assert!(
            !temp_x.exists(),
            "unknown option created -x in temp cwd: {}",
            temp_x.display()
        );
    }
}

#[test]
fn double_dash_sql_argument_matches_reference() {
    let dir = TempDir::new("double-dash");

    // Without the `--` separator, a SQL argument starting with `--` is read
    // as an unknown option by the reference shell.
    for sql in ["-- comment", "-- select 1", "--foo\nSELECT 1;"] {
        let args = [":memory:", sql];
        let ours = run_args(cli(), &args, dir.path());
        let oracle = run_args(REFERENCE_SHELL, &args, dir.path());
        assert_same_argv0(&format!("without separator {sql:?}"), &ours, &oracle);
        assert_eq!(ours.code, Some(1), "unexpected exit code for {sql:?}");
        assert_eq!(ours.stdout, b"", "unexpected stdout for {sql:?}");
        let expected = format!(
            "<SHELL>: Error: unknown option: -{}\nUse -help for a list of options.\n",
            sql.trim_start_matches('-')
        );
        let actual = replace_first(&ours.stderr, cli().as_bytes(), b"<SHELL>");
        assert_eq!(as_text(&actual), expected);
    }

    // With the `--` separator, the same arguments are SQL.
    for (sql, expected_stdout) in [
        ("-- comment", ""),
        ("-- select 1", ""),
        ("SELECT 1;", "1\n"),
        ("--foo\nSELECT 1;", "1\n"),
    ] {
        let args = [":memory:", "--", sql];
        let ours = run_args(cli(), &args, dir.path());
        let oracle = run_args(REFERENCE_SHELL, &args, dir.path());
        assert_same(&format!("with separator {sql:?}"), &ours, &oracle);
        assert_eq!(ours.code, Some(0), "unexpected exit code for {sql:?}");
        assert_eq!(
            as_text(&ours.stdout),
            expected_stdout,
            "unexpected stdout for {sql:?}"
        );
        assert_eq!(ours.stderr, b"", "unexpected stderr for {sql:?}");
    }
}

#[test]
fn dot_command_errors_match_reference() {
    let dir = TempDir::new("dot-errors");
    let memory = Path::new(":memory:");
    let read_dir = dir.path().join("read-dir");
    fs::create_dir_all(&read_dir).expect("failed to create read directory");
    let missing = dir.path().join("missing.sql");

    let cases = [
        (
            ".bogus".to_owned(),
            format!("Error: unknown command or invalid arguments:  \"bogus\". Enter \".help\" for help\n"),
        ),
        (
            ".s".to_owned(),
            "Usage: .scanstats on|off|est\n".to_owned(),
        ),
        (".read".to_owned(), "Usage: .read FILE\n".to_owned()),
        (
            format!(".read {}", read_dir.display()),
            format!("Error: cannot open \"{}\"\n", read_dir.display()),
        ),
        (
            format!(".read {}", missing.display()),
            format!("Error: cannot open \"{}\"\n", missing.display()),
        ),
    ];

    for (command, expected_stderr) in &cases {
        let input = format!("{command}\n");
        let ours = run_stdin(cli(), memory, &input, dir.path());
        let oracle = run_stdin(REFERENCE_SHELL, memory, &input, dir.path());
        assert_same(&format!("stdin {command:?}"), &ours, &oracle);
        assert_eq!(ours.code, Some(1), "unexpected exit code for {command:?}");
        assert_eq!(ours.stdout, b"", "unexpected stdout for {command:?}");
        assert_eq!(
            as_text(&ours.stderr),
            *expected_stderr,
            "unexpected stderr for {command:?}"
        );

        let args = [":memory:", command.as_str()];
        let ours = run_args(cli(), &args, dir.path());
        let oracle = run_args(REFERENCE_SHELL, &args, dir.path());
        assert_same(&format!("argv {command:?}"), &ours, &oracle);
        assert_eq!(ours.code, Some(1), "unexpected argv exit code for {command:?}");
        assert_eq!(ours.stdout, b"", "unexpected argv stdout for {command:?}");
        assert_eq!(
            as_text(&ours.stderr),
            *expected_stderr,
            "unexpected argv stderr for {command:?}"
        );
    }
}

#[test]
fn valid_read_echo_and_headers_match_reference() {
    let dir = TempDir::new("read-echo");
    let memory = Path::new(":memory:");
    let script = dir.path().join("script.sql");
    fs::write(
        &script,
        "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1, 'x'), (2, 'y');\nSELECT a, b FROM t ORDER BY a;\n",
    )
    .expect("failed to write read script");

    let read_cmd = format!(".read {}", script.display());
    let read_input = format!("{read_cmd}\n");
    let ours = run_stdin(cli(), memory, &read_input, dir.path());
    let oracle = run_stdin(REFERENCE_SHELL, memory, &read_input, dir.path());
    assert_same(".read script via stdin", &ours, &oracle);
    assert_eq!(ours.code, Some(0));
    assert_eq!(as_text(&ours.stdout), "1|x\n2|y\n");
    assert_eq!(ours.stderr, b"");

    let args = [":memory:", read_cmd.as_str()];
    let ours = run_args(cli(), &args, dir.path());
    let oracle = run_args(REFERENCE_SHELL, &args, dir.path());
    assert_same(".read script via argv", &ours, &oracle);
    assert_eq!(ours.code, Some(0));
    assert_eq!(as_text(&ours.stdout), "1|x\n2|y\n");
    assert_eq!(ours.stderr, b"");

    let echo_headers = "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1, 'x'), (2, 'y');\n.echo on\n.headers on\nSELECT a, b FROM t ORDER BY a;\n";
    let ours = run_stdin(cli(), memory, echo_headers, dir.path());
    let oracle = run_stdin(REFERENCE_SHELL, memory, echo_headers, dir.path());
    assert_same(".echo/.headers sanity", &ours, &oracle);
    assert_eq!(ours.code, Some(0));
    assert_eq!(
        as_text(&ours.stdout),
        ".headers on\nSELECT a, b FROM t ORDER BY a;\na|b\n1|x\n2|y\n"
    );
    assert_eq!(ours.stderr, b"");
}
