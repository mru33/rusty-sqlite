//! Byte-for-byte parity with the pinned SQLite 3.55.0 shell when the CLI
//! cannot open the database named on the command line.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, resolved from the crate root.
const REFERENCE_SHELL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
/// Approved temporary directory for databases created by these tests.
const TEST_ROOT: &str = "/tmp/opencode";

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rusty-sqlite")
}

/// Raw result of one shell invocation.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Outcome {
    fn from_output(output: std::process::Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

/// Temporary directory under `/tmp/opencode` removed on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let path = Path::new(TEST_ROOT).join(format!(
            "rusty-sqlite-cli-open-error-parity-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Runs `program db args...` with stdin closed.
fn run_argv(program: &str, db: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .arg(db)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to run the shell");
    Outcome::from_output(output)
}

/// Runs `program db` with `script` on stdin.
fn run_stdin(program: &str, db: &Path, script: &str) -> Outcome {
    use std::io::Write;

    let mut child = Command::new(program)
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
        .write_all(script.as_bytes())
        .expect("failed to write input");
    Outcome::from_output(child.wait_with_output().expect("failed to wait"))
}

fn assert_same(label: &str, ours: &Outcome, reference: &Outcome) {
    assert_eq!(ours.code, reference.code, "{label}: exit code differs");
    assert_eq!(ours.stdout, reference.stdout, "{label}: stdout differs");
    assert_eq!(ours.stderr, reference.stderr, "{label}: stderr differs");
}

#[test]
fn missing_parent_directory_open_error_matches_oracle() {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let dir = TempDir::new("missing-parent");
    let missing = dir.join("no-such-directory").join("missing.db");
    let expected = format!(
        "Error: unable to open database \"{}\": unable to open database file\n",
        missing.display()
    );

    for (label, ours, reference) in [
        (
            "argv",
            run_argv(cli(), &missing, &["SELECT 1;"]),
            run_argv(REFERENCE_SHELL, &missing, &["SELECT 1;"]),
        ),
        (
            "stdin",
            run_stdin(cli(), &missing, "SELECT 1;\n"),
            run_stdin(REFERENCE_SHELL, &missing, "SELECT 1;\n"),
        ),
    ] {
        assert_same(label, &ours, &reference);
        assert_eq!(ours.code, Some(1), "{label}: exit code");
        assert!(ours.stdout.is_empty(), "{label}: expected empty stdout");
        assert_eq!(ours.stderr, expected.as_bytes(), "{label}: stderr");
        assert_eq!(reference.stderr, expected.as_bytes(), "{label}: oracle stderr");
    }
}

#[test]
fn directory_as_database_open_error_matches_oracle() {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let dir = TempDir::new("directory-as-db");
    let database_dir = dir.join("not-a-database.db");
    fs::create_dir_all(&database_dir).expect("failed to create directory");
    let expected = format!(
        "Error: unable to open database \"{}\": unable to open database file\n",
        database_dir.display()
    );

    let ours = run_argv(cli(), &database_dir, &["SELECT 1;"]);
    let reference = run_argv(REFERENCE_SHELL, &database_dir, &["SELECT 1;"]);
    assert_same("directory as database", &ours, &reference);
    assert_eq!(ours.code, Some(1));
    assert!(ours.stdout.is_empty(), "expected empty stdout");
    assert_eq!(ours.stderr, expected.as_bytes());
}

#[test]
fn permission_denied_open_error_matches_oracle() {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let dir = TempDir::new("permission-denied");
    let locked = dir.join("locked");
    fs::create_dir_all(&locked).expect("failed to create directory");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))
        .expect("failed to make directory read-only");

    let probe = locked.join(".write-probe");
    if fs::write(&probe, b"").is_ok() {
        let _ = fs::remove_file(&probe);
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
        eprintln!("skipping permission-denied check: directory is still writable");
        return;
    }

    let missing = locked.join("missing.db");
    let expected = format!(
        "Error: unable to open database \"{}\": unable to open database file\n",
        missing.display()
    );
    let ours = run_argv(cli(), &missing, &["SELECT 1;"]);
    let reference = run_argv(REFERENCE_SHELL, &missing, &["SELECT 1;"]);
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));

    assert_same("permission denied", &ours, &reference);
    assert_eq!(ours.code, Some(1));
    assert!(ours.stdout.is_empty(), "expected empty stdout");
    assert_eq!(ours.stderr, expected.as_bytes());
}

#[test]
fn invalid_uri_open_error_matches_oracle() {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let path = Path::new("file://badhost/tmp/x.db");
    let expected =
        "Error: unable to open database \"file://badhost/tmp/x.db\": invalid uri authority: badhost\n";

    let ours = run_argv(cli(), path, &["SELECT 1;"]);
    let reference = run_argv(REFERENCE_SHELL, path, &["SELECT 1;"]);
    assert_same("invalid uri", &ours, &reference);
    assert_eq!(ours.code, Some(1));
    assert!(ours.stdout.is_empty(), "expected empty stdout");
    assert_eq!(ours.stderr, expected.as_bytes());
}

#[test]
fn missing_database_in_existing_directory_is_created() {
    assert!(
        Path::new(REFERENCE_SHELL).is_file(),
        "reference sqlite3 not found at {REFERENCE_SHELL}"
    );
    let dir = TempDir::new("existing-parent");
    let ours_db = dir.join("ours.db");
    let reference_db = dir.join("reference.db");

    let ours = run_argv(cli(), &ours_db, &["SELECT 1;"]);
    let reference = run_argv(REFERENCE_SHELL, &reference_db, &["SELECT 1;"]);
    assert_same("create in existing directory", &ours, &reference);
    assert_eq!(ours.code, Some(0));
    assert_eq!(ours.stdout, b"1\n");
    assert_eq!(ours.stderr, [] as [u8; 0]);
    assert!(ours_db.is_file());
    assert!(reference_db.is_file());
}
