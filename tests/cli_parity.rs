//! Differential CLI tests: run this shell and the reference SQLite shell on
//! the same database and compare their output.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The reference SQLite 3.55.0 shell, relative to the crate root.
const REFERENCE_SHELL: &str = "no rust/sqlite3";

/// A scratch directory for one test.
fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-parity-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `program` with `input` on stdin against `db`.
fn run(program: &str, db: &Path, input: &str) -> (bool, String, String) {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the process");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child.wait_with_output().expect("failed to wait");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, input: &str) -> (bool, String, String) {
    run(env!("CARGO_BIN_EXE_rusty-sqlite"), db, input)
}

fn run_ref(db: &Path, input: &str) -> (bool, String, String) {
    run(REFERENCE_SHELL, db, input)
}

/// Creates a database with a mix of storage classes, an index and a second
/// table.
fn sample_db(dir: &Path) -> PathBuf {
    let db = dir.join("sample.db");
    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a, b);\n\
         INSERT INTO t VALUES('x', 2), ('yy', NULL), (x'0102', 3.5), ('', -1);\n\
         CREATE TABLE u(c TEXT);\n\
         INSERT INTO u VALUES('hello'), ('world');\n\
         CREATE INDEX t_a ON t(a);\n",
    );
    assert!(success, "setup failed: {stderr}");
    db
}

/// Asserts both shells produce the same output and exit status.
fn assert_same(db: &Path, commands: &str) {
    let (cli_ok, cli_out, cli_err) = run_cli(db, commands);
    let (ref_ok, ref_out, ref_err) = run_ref(db, commands);
    assert_eq!(
        (cli_ok, &cli_out, &cli_err),
        (ref_ok, &ref_out, &ref_err),
        "different results for {commands:?}"
    );
}

#[test]
fn shell_error_paths_match_reference() {
    let dir = temp_dir("errors");
    let db = sample_db(&dir);
    assert_same(
        &PathBuf::from(":memory:"),
        ".changes on\nCREATE TABLE x(a);\nINSERT INTO x VALUES(1),(2);\nUPDATE x SET a=a+1;\nSELECT * FROM x;\n",
    );
    for command in [
        ".headers\n",
        ".headers bogus\nSELECT 1;\n",
        ".headers always\n.mode column\nSELECT 1 AS a;\n",
        ".crlf\n",
        ".crlf on\n",
        ".crlf off\n",
        ".nonce abc\n",
        ".eqp\nSELECT 1;\n",
        ".eqp bogus\nSELECT 1;\n",
        ".explain bogus\nSELECT 1;\n",
        ".read /tmp/rusty-no-such-file.sql\n",
        ".schema t_a\n",
        ".clone\n",
        ".prompt a b\n",
        ".prompt 'a b' 'c d'\n",
        ".dbconfig bogus\n",
    ] {
        assert_same(&db, command);
    }
    let existing = format!(".clone {}\n", db.display());
    assert_same(&db, &existing);
}

#[test]
fn help_matches_reference() {
    let db = PathBuf::from(":memory:");
    for command in [
        ".help\n",
        ".help -all\n",
        ".help s\n",
        ".help se\n",
        ".help sa\n",
        ".help sha3\n",
        ".help .sha3sum\n",
        ".help archive\n",
        ".help session\n",
        ".help filectrl\n",
        ".help xyz\n",
        ".help -a\n",
    ] {
        assert_same(&db, command);
    }
}

#[test]
fn sha3sum_matches_reference() {
    let dir = temp_dir("sha3sum");
    let db = sample_db(&dir);
    for command in [
        ".sha3sum\n",
        ".sha3sum --schema\n",
        ".sha3sum --sha3-256\n",
        ".sha3sum --sha3-384\n",
        ".sha3sum --sha3-512\n",
        ".sha3sum t\n",
        ".sha3sum --sha3-256 u\n",
        ".sha3sum --schema sqlite_%\n",
        ".sha3sum no_such_table\n",
    ] {
        assert_same(&db, command);
    }
}

#[test]
fn sha3sum_empty_database_matches_reference() {
    let dir = temp_dir("sha3sum-empty");
    let db = dir.join("empty.db");
    let (success, _, stderr) = run_cli(&db, "");
    assert!(success, "failed to create the database: {stderr}");
    assert_same(&db, ".sha3sum\n");
    assert_same(&db, ".sha3sum --sha3-512\n");
    assert_same(&db, ".sha3sum t\n");
}

#[test]
fn sha3sum_bad_option_matches_reference() {
    let dir = temp_dir("sha3sum-bad");
    let db = sample_db(&dir);
    assert_same(&db, ".sha3sum --bogus\n");
    assert_same(&db, ".sha3sum t u\n");
}

/// Runs `program` with `input` on stdin against `db`, with extra environment
/// variables.
fn run_env(program: &str, db: &Path, input: &str, envs: &[(&str, &str)]) -> (bool, String, String) {
    let mut command = Command::new(program);
    command.arg(db);
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the process");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child.wait_with_output().expect("failed to wait");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Makes an `xdg-open` in PATH that copies its argument to `$XDG_CAPTURE` and
/// fails, like a headless machine without a browser.
fn fake_xdg_open(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("xdg-open");
    std::fs::write(
        &script,
        "#!/bin/sh\n[ -n \"$XDG_CAPTURE\" ] && cp \"$1\" \"$XDG_CAPTURE\"\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Runs `.excel`/`.www` in both shells with a fake opener, returning the two
/// capture files' contents.
fn capture_output(dir: &Path, db: &Path, input: &str) -> (String, String) {
    let bin = fake_xdg_open(dir);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let ref_capture = dir.join("ref.capture");
    let cli_capture = dir.join("cli.capture");
    let _ = std::fs::remove_file(&ref_capture);
    let _ = std::fs::remove_file(&cli_capture);
    let ref_name = ref_capture.to_str().unwrap();
    let cli_name = cli_capture.to_str().unwrap();
    let _ = run_env(
        REFERENCE_SHELL,
        db,
        input,
        &[("PATH", &path), ("XDG_CAPTURE", ref_name)],
    );
    let _ = run_env(
        env!("CARGO_BIN_EXE_rusty-sqlite"),
        db,
        input,
        &[("PATH", &path), ("XDG_CAPTURE", cli_name)],
    );
    (
        std::fs::read_to_string(&ref_capture).unwrap_or_default(),
        std::fs::read_to_string(&cli_capture).unwrap_or_default(),
    )
}

#[test]
fn excel_and_www_capture_match_reference() {
    let dir = temp_dir("capture");
    let db = dir.join("sample.db");
    for (input, name) in [
        (
            ".excel\nSELECT 1 AS a, 2 AS b UNION ALL SELECT 3, 4;\n",
            "excel",
        ),
        (
            ".www\nSELECT 1 AS a, 2 AS b UNION ALL SELECT 3, 4;\n",
            "www",
        ),
        (
            ".www --plain\nSELECT 1 AS a, 2 AS b UNION ALL SELECT 3, 4;\n",
            "www-plain",
        ),
        (".www\nCREATE TABLE IF NOT EXISTS z(a);\n", "www-ddl"),
        (".www\nSELECT 1; SELECT 2;\n", "www-two"),
        (".once -x\nSELECT 1 AS a, 2 AS b;\n", "once-excel"),
        (".once -w\nSELECT 1 AS a, 2 AS b;\n", "once-www"),
        (
            ".once --plain -w\nSELECT 1 AS a, 2 AS b;\n",
            "once-www-plain",
        ),
    ] {
        let (reference, cli) = capture_output(&dir, &db, input);
        assert_eq!(cli, reference, "{name} capture differs");
    }
}
#[test]
fn memory_database_matches_reference() {
    let db = PathBuf::from(":memory:");
    assert_same(
        &db,
        "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1, 'x'), (2, NULL);\nSELECT * FROM t ORDER BY a;\n",
    );
}

#[test]
fn auth_load_expert_and_imposter_match_reference() {
    let dir = temp_dir("misc-dot");
    let db = sample_db(&dir);
    for command in [
        ".auth\n",
        ".auth bogus\n",
        ".auth on\n",
        ".auth off\n",
        ".auth on --deny\n",
        ".auth on --deny t%\n",
        ".auth on --ignore\n",
        ".auth on --bogus\n",
        ".load\n",
        ".load /tmp/rusty-no-such-extension\n",
        ".load /tmp/rusty-no-such-extension.so\n",
        ".expert\n",
        ".expert --bogus\n",
        ".expert -s\n",
        ".expert -s 10\n",
        ".expert select 1\n",
        ".expert --verbose\n",
        ".imposter\n",
        ".imposter t_a imp\n",
        ".imposter nosuch imp\n",
        ".imposter off\n",
        ".imposter off x\n",
        ".diskused aux\n",
        ".diskused main extra\n",
    ] {
        assert_same(&db, command);
    }
    assert_same(&PathBuf::from(":memory:"), ".diskused\n");
    assert_same(&PathBuf::from(":memory:"), ".diskused main\n");

    let unique = dir.join("unique.db");
    let (success, _, stderr) = run_cli(&unique, "CREATE TABLE au(a UNIQUE, b);\n");
    assert!(success, "setup failed: {stderr}");
    assert_same(&unique, ".imposter sqlite_autoindex_au_1 imp\n");
}

#[test]
fn session_bookkeeping_matches_reference() {
    let db = PathBuf::from(":memory:");
    for command in [
        ".session\n",
        ".session list\n",
        ".session open main s1\n.session list\n",
        ".session open main s1\n.session isempty\n",
        ".session open main s1\n.session enable\n",
        ".session open main s1\n.session enable off\n.session enable\n",
        ".session open main s1\n.session indirect\n.session indirect on\n.session indirect\n",
        ".session open main s1\n.session open main s2\n.session list\n.session close\n.session list\n",
        ".session open main s1\n.session bogus\n",
        ".session open\n",
    ] {
        assert_same(&db, command);
    }
}

#[test]
fn archive_listing_matches_reference() {
    let dir = temp_dir("archive");
    let archive = dir.join("archive.db");
    let first = dir.join("first.txt");
    let second = dir.join("second.txt");
    std::fs::write(&first, "hello\n").unwrap();
    std::fs::write(&second, "world").unwrap();
    let create = format!(
        ".archive -cf {} {} {}\n",
        archive.display(),
        first.display(),
        second.display()
    );
    let (success, _, stderr) = run_ref(&PathBuf::from(":memory:"), &create);
    assert!(success, "archive setup failed: {stderr}");
    let commands = [
        ".archive\n".to_owned(),
        ".archive --help\n".to_owned(),
        ".archive -tf /tmp/rusty-no-such-archive.db\n".to_owned(),
        ".archive -tf\n".to_owned(),
        ".archive -z\n".to_owned(),
        ".archive --bogus\n".to_owned(),
        format!(".archive -tf {}\n", archive.display()),
        format!(".archive -tvf {}\n", archive.display()),
        format!(".archive -tf {} {}\n", archive.display(), first.display()),
        format!(".archive -tf {} nosuch\n", archive.display()),
    ];
    for command in &commands {
        assert_same(&PathBuf::from(":memory:"), command);
    }
}

#[test]
fn archive_write_operations_match_reference() {
    let dir = temp_dir("archive-write");
    let first = dir.join("first.txt");
    let second = dir.join("second.txt");
    std::fs::write(&first, "hello\n").unwrap();
    std::fs::write(&second, "world").unwrap();
    let ours = dir.join("ours.db");
    let reference = dir.join("reference.db");
    let archive = |db: &Path| {
        format!(
            ".archive -cf {} -C {} first.txt second.txt\n",
            db.display(),
            dir.display()
        )
    };
    // Create in both shells.
    let (success, _, stderr) = run_cli(&PathBuf::from(":memory:"), &archive(&ours));
    assert!(success, "ours create failed: {stderr}");
    let (success, _, stderr) = run_ref(&PathBuf::from(":memory:"), &archive(&reference));
    assert!(success, "reference create failed: {stderr}");

    let compare = |ours: &Path, reference: &Path| {
        let query = "SELECT name, mode, mtime, sz, hex(data) FROM sqlar ORDER BY name;\n";
        let (ours_ok, ours_out, ours_err) = run_ref(ours, query);
        let (ref_ok, ref_out, ref_err) = run_ref(reference, query);
        assert!(ours_ok && ref_ok, "{ours_err}{ref_err}");
        assert_eq!(ours_out, ref_out);
    };
    compare(&ours, &reference);

    // Insert an existing member again (-i always replaces it).
    std::fs::write(&second, "world!").unwrap();
    let insert = |db: &Path| {
        format!(
            ".archive -if {} -C {} second.txt\n",
            db.display(),
            dir.display()
        )
    };
    let (success, _, stderr) = run_cli(&PathBuf::from(":memory:"), &insert(&ours));
    assert!(success, "ours insert failed: {stderr}");
    let (success, _, stderr) = run_ref(&PathBuf::from(":memory:"), &insert(&reference));
    assert!(success, "reference insert failed: {stderr}");
    compare(&ours, &reference);

    // Remove one member in both.
    let remove = format!(".archive -rf {} first.txt\n", ours.display());
    let remove_ref = format!(".archive -rf {} first.txt\n", reference.display());
    let (success, _, stderr) = run_cli(&PathBuf::from(":memory:"), &remove);
    assert!(success, "ours remove failed: {stderr}");
    let (success, _, stderr) = run_ref(&PathBuf::from(":memory:"), &remove_ref);
    assert!(success, "reference remove failed: {stderr}");
    compare(&ours, &reference);

    // Extract with this shell from an archive the reference created.
    let extract_dir = dir.join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();
    let extract = format!(
        ".archive -xf {} -C {}\n",
        reference.display(),
        extract_dir.display()
    );
    let (success, _, stderr) = run_cli(&PathBuf::from(":memory:"), &extract);
    assert!(success, "extract failed: {stderr}");
    assert_eq!(
        std::fs::read_to_string(extract_dir.join("second.txt")).unwrap(),
        "world!"
    );
}

#[test]
fn archive_extracts_compressed_members() {
    let dir = temp_dir("archive-compressed");
    let file = dir.join("big.txt");
    let content = "the quick brown fox jumps over the lazy dog\n".repeat(500);
    std::fs::write(&file, &content).unwrap();
    let archive = dir.join("compressed.db");
    let create = format!(
        ".archive -cf {} -C {} big.txt\n",
        archive.display(),
        dir.display()
    );
    let (success, _, stderr) = run_ref(&PathBuf::from(":memory:"), &create);
    assert!(success, "archive setup failed: {stderr}");

    let ours = dir.join("ours");
    let reference = dir.join("reference");
    std::fs::create_dir_all(&ours).unwrap();
    std::fs::create_dir_all(&reference).unwrap();
    let extract = |directory: &Path| {
        format!(
            ".archive -xf {} -C {}\n",
            archive.display(),
            directory.display()
        )
    };
    let (success, _, stderr) = run_cli(&PathBuf::from(":memory:"), &extract(&ours));
    assert!(success, "ours extract failed: {stderr}");
    let (success, _, stderr) = run_ref(&PathBuf::from(":memory:"), &extract(&reference));
    assert!(success, "reference extract failed: {stderr}");
    assert_eq!(
        std::fs::read_to_string(ours.join("big.txt")).unwrap(),
        std::fs::read_to_string(reference.join("big.txt")).unwrap()
    );
    assert_eq!(
        content,
        std::fs::read_to_string(ours.join("big.txt")).unwrap()
    );
}

#[test]
fn intck_matches_reference() {
    let dir = temp_dir("intck");
    for (index, sql) in [
        "CREATE TABLE t(a);\n",
        "CREATE TABLE t(a);\nINSERT INTO t VALUES(1),(2),(3);\n",
        "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1,'x'),(2,'y');\nCREATE INDEX ti ON t(b);\n",
        "CREATE TABLE w(a PRIMARY KEY, b) WITHOUT ROWID;\nINSERT INTO w VALUES(1,'x'),(2,'y');\n",
    ]
    .iter()
    .enumerate()
    {
        let db = dir.join(format!("case{index}.db"));
        let (success, _, stderr) = run_cli(&db, sql);
        assert!(success, "setup failed: {stderr}");
        assert_same(&db, ".intck\n");
        assert_same(&db, ".intck 1\n");
    }
    let plain = dir.join("case0.db");
    for command in [
        ".intck register\n",
        ".intck 0\n",
        ".intck -1\n",
        ".intck x\n",
    ] {
        assert_same(&plain, command);
    }
}

#[test]
fn testcase_and_check_match_reference() {
    let db = PathBuf::from(":memory:");
    // Heredoc patterns and --regexp are not supported; everything else
    // follows the reference shell.
    for input in [
        ".testcase t1\nselect 1;\n.check 1\n",
        ".testcase t1\nselect 1;\n.check 2\n",
        ".testcase t1\nselect 1;\n.check --exact 1\n",
        ".testcase t1\nselect 1;\n.check --glob 1\n",
        ".testcase t1\nselect 1;\n.check --show 2\n",
        ".testcase t1\nselect 1;\n.check --show 1\n",
        ".testcase t1\nselect 1;\n.check --keep 1\n.check --exact 1\n",
        ".testcase t1\nselect 1;\n.check --any 1\n",
        ".testcase t1\nselect 1;\n.check --not 2\n",
        ".testcase t1\nselect 1;\n.check --notglob 2\n",
        ".testcase t1\nselect 1;\n.check --nowhere 2\n",
        ".testcase\nselect 1;\n.check 1\n",
        ".testcase a\nselect 1;\n.testcase b\nselect 2;\n.check 2\n",
        ".testcase t\nselect 1;\nselect 2;\n.check 1 2\n",
        ".testcase t\nselect * from nope;\n.check --glob *no such table*\n",
        ".testcase t\n.echo on\nselect 1;\n.check 1\n",
        ".testcase t\nselect 1;\n.check 1\n.check 1\n",
        ".testcase t\n.check --exact 1\n",
        ".testcase t\ncreate table q(a);\n.check\n",
        ".check\n",
        ".check 1\n",
        ".testcase t\nselect 1;\n.check <<END\n1\nEND\n",
        ".testcase t\nselect 1;\n.check <<END\n2\nEND\n",
        ".testcase t\nselect 1;\n.check --exact <<END\n1\nEND\n",
        ".testcase t\nselect 1;\n.check --regexp [0-9]\n",
        ".testcase t\nselect 1;\n.check --regexp 1|2\n",
        ".testcase t\nselect 1;\n.check --regexp ^1$\n",
    ] {
        assert_same(&db, input);
    }
}

#[test]
fn lint_fkey_indexes_matches_reference() {
    let dir = temp_dir("lint");
    let db = dir.join("lint.db");
    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE parent(a PRIMARY KEY);\n\
         CREATE TABLE child(x REFERENCES parent(a));\n\
         CREATE TABLE c2(y, z, FOREIGN KEY(y, z) REFERENCES parent(a, a));\n\
         CREATE TABLE p2(k TEXT COLLATE NOCASE PRIMARY KEY);\n\
         CREATE TABLE c3(v TEXT REFERENCES p2(k));\n",
    );
    assert!(success, "setup failed: {stderr}");
    for command in [
        ".lint\n",
        ".lint bogus\n",
        ".lint fkey-indexes\n",
        ".lint fkey-indexes -verbose\n",
        ".lint fkey-indexes -groupbyparent\n",
        ".lint fkey-indexes -v -g\n",
        ".lint fkey-indexes --verbose\n",
        "CREATE INDEX IF NOT EXISTS child_x ON child(x);\n.lint fkey-indexes -verbose\n",
    ] {
        assert_same(&db, command);
    }
}

#[test]
fn filectrl_matches_reference() {
    let dir = temp_dir("filectrl");
    let db = dir.join("filectrl.db");
    assert_same(
        &db,
        ".filectrl\n\
         .filectrl --help\n\
         .filectrl data_version\n\
         .filectrl has_moved\n\
         .filectrl size_limit\n\
         .filectrl size_limit 100000\n\
         .filectrl size_limit\n\
         .filectrl reserve_bytes\n\
         .filectrl reserve_bytes 32\n\
         .filectrl reserve_bytes\n\
         .filectrl psow\n\
         .filectrl psow off\n\
         .filectrl psow\n\
         .filectrl persist_wal\n\
         .filectrl persist_wal on\n\
         .filectrl persist_wal\n\
         .filectrl chunk_size 8192\n\
         .filectrl lock_timeout 1000\n\
         .filectrl bogus\n\
         .filectrl data\n\
         .filectrl p\n\
         .filectrl --schema main data_version\n",
    );
}

#[test]
fn connection_switch_and_close_match_reference() {
    let dir = temp_dir("connection");
    let db = dir.join("connections.db");
    assert_same(
        &db,
        ".connection\n\
         .connection 1\n\
         create table q(a);\n\
         insert into q values(1);\n\
         select * from q;\n\
         .connection\n\
         .connection 0\n\
         .tables\n\
         .connection\n\
         .connection close 1\n\
         .connection\n\
         .connection close 0\n\
         .connection 9\n\
         .connection x\n",
    );
}

#[test]
fn safe_mode_matches_reference() {
    let dir = temp_dir("safe");
    let db = sample_db(&dir);
    for command in [
        ".shell echo hi\n",
        ".system echo hi\n",
        ".cd /tmp\n",
        ".output /tmp/rusty-safe-out.txt\n",
        ".once /tmp/rusty-safe-out.txt\n",
        ".backup /tmp/rusty-safe-backup.db\n",
        ".save /tmp/rusty-safe-save.db\n",
        ".clone /tmp/rusty-safe-clone.db\n",
        ".import /tmp/rusty-safe-import.txt t\n",
        ".restore /tmp/rusty-safe-restore.db\n",
        ".open /tmp/rusty-safe-open.db\n",
        ".read /tmp/rusty-safe-no-such-file.sql\n",
    ] {
        assert_same(&db, &format!(".safe\n{command}"));
    }
    // Reopening an in-memory database and read-only commands stay allowed.
    assert_same(&db, ".safe\n.open :memory:\nSELECT 1;\n");
    assert_same(&db, ".safe\nSELECT count(*) FROM t;\n");
    assert_same(&db, ".safe\n.sha3sum\n");
}
