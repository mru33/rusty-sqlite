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
fn diskused_report_matches_reference() {
    let dir = temp_dir("diskused");
    let db = sample_db(&dir);
    assert_same(&db, ".diskused\n");
    assert_same(&db, ".diskused main\n");
    assert_same(&db, ".diskused temp\n");
    assert_same(&db, ".diskused nosuch\n");
    assert_same(&PathBuf::from(":memory:"), ".diskused\n");

    // Interior pages, overflow chains, a WITHOUT ROWID table, an index and
    // freelist pages.
    let rich = dir.join("rich.db");
    let (success, _, stderr) = run_cli(
        &rich,
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c BLOB);\n\
         WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<400)\n\
         INSERT INTO t SELECT x, printf('%050d', x), randomblob(5000) FROM n;\n\
         CREATE INDEX t_b ON t(b);\n\
         CREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID;\n\
         INSERT INTO w VALUES('a', 'hello'), ('b', NULL), ('c', zeroblob(6000));\n\
         DELETE FROM t WHERE a > 300;\n",
    );
    assert!(success, "setup failed: {stderr}");
    assert_same(&rich, ".diskused\n");

    // An attached database is analyzed by name.
    let aux = dir.join("aux.db");
    let (success, _, stderr) = run_cli(&aux, "CREATE TABLE z(q);\nINSERT INTO z VALUES(1), (2);\n");
    assert!(success, "setup failed: {stderr}");
    assert_same(
        &db,
        &format!("ATTACH '{}' AS aux;\n.diskused aux\n", aux.display()),
    );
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

#[test]
fn safe_mode_blocks_attach_and_host_sql_functions() {
    let dir = temp_dir("safe_sql");
    let db = dir.join("safe-sql.db");

    // ATTACH DATABASE is rejected before execution, so its file is never made.
    let attach_path = dir.join("safe-sql-attached.db");
    let _ = std::fs::remove_file(&attach_path);
    let script = format!(
        ".safe\nATTACH DATABASE '{}' AS aux;\n",
        attach_path.display()
    );
    let (success, _stdout, stderr) = run_cli(&db, &script);
    assert!(!success, "ATTACH in safe mode should fail");
    let lower = stderr.to_ascii_lowercase();
    assert!(
        lower.contains("attach") && lower.contains("safe"),
        "expected a safe-mode ATTACH error, got: {stderr}"
    );
    assert!(
        !attach_path.exists(),
        "ATTACH created {} despite the safe-mode block",
        attach_path.display()
    );
    let _ = std::fs::remove_file(&attach_path);

    // The host-OS functions are blocked by exact name, case-insensitively.
    let write_path = dir.join("safe-sql-writefile.txt");
    let extension_path = dir.join("safe-sql-extension.so");
    let blocked: [(&str, String); 4] = [
        ("readfile", "ReAdFiLe('/etc/hostname')".to_owned()),
        (
            "writefile",
            format!("WRITEFILE('{}', 'x')", write_path.display()),
        ),
        ("edit", "EDIT('/etc/hostname')".to_owned()),
        (
            "load_extension",
            format!("Load_Extension('{}')", extension_path.display()),
        ),
    ];
    for (name, call) in blocked {
        let (success, _stdout, stderr) =
            run_cli(&db, &format!(".safe\nSELECT {call};\n"));
        assert!(!success, "{name} should be blocked in safe mode");
        let lower = stderr.to_ascii_lowercase();
        assert!(
            lower.contains("blocked") && lower.contains("safe"),
            "expected a safe-mode block for {name}, got: {stderr}"
        );
        assert!(
            lower.contains(name),
            "error should name {name}, got: {stderr}"
        );
    }
    assert!(!write_path.exists(), "writefile ran despite the block");
    assert!(
        !extension_path.exists(),
        "load_extension ran despite the block"
    );

    // A benign query still succeeds and prints its result.
    let (success, stdout, stderr) = run_cli(&db, ".safe\nSELECT 1;\n");
    assert!(success, "benign SELECT failed in safe mode: {stderr}");
    assert!(
        stdout.split_whitespace().any(|token| token == "1"),
        "expected SELECT 1 output, got: {stdout}"
    );
}

#[test]
fn safe_mode_blocks_trace_file() {
    let dir = temp_dir("safe_trace");
    let db = dir.join("safe-trace.db");

    // `.trace PATH` only records the destination; the file is created lazily
    // while tracing the next statement. Safe mode must refuse the dot-command
    // before either happens.
    let trace_path = std::env::temp_dir().join(format!(
        "rusty_trace_{}_{}.sql",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_file(&trace_path);

    let script = format!(".safe\n.trace {}\nSELECT 1;\n", trace_path.display());
    let (success, _stdout, stderr) = run_cli(&db, &script);
    assert!(!success, ".trace in safe mode should fail");
    let lower = stderr.to_ascii_lowercase();
    assert!(
        lower.contains("trace") && lower.contains("safe"),
        "expected a safe-mode .trace error, got: {stderr}"
    );
    assert!(
        !trace_path.exists(),
        ".trace created {} despite the safe-mode block",
        trace_path.display()
    );
    let _ = std::fs::remove_file(&trace_path);

    // The blocked `.trace` is fatal to that stdin session, so the trailing
    // SELECT never runs there; a fresh safe session still runs queries.
    let (success, stdout, stderr) = run_cli(&db, ".safe\nSELECT 1;\n");
    assert!(success, "benign SELECT failed in safe mode: {stderr}");
    assert!(
        stdout.split_whitespace().any(|token| token == "1"),
        "expected SELECT 1 output, got: {stdout}"
    );
}

#[test]
fn expert_reports_match_reference() {
    let dir = temp_dir("expert");
    let db = dir.join("expert.db");
    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a, b, c);\n\
         INSERT INTO t VALUES(1, 2, 3), (4, 5, 6);\n\
         CREATE TABLE u(x, y);\n\
         INSERT INTO u VALUES(2, 7);\n\
         CREATE TABLE \"q w\"(\"select\", \"b c\");\n\
         INSERT INTO \"q w\" VALUES(1, 2);\n",
    );
    assert!(success, "setup failed: {stderr}");
    for script in [
        ".expert\nSELECT * FROM t WHERE b=1;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1;\n",
        ".expert\nSELECT * FROM t WHERE b=1 AND c=2;\n",
        ".expert\nSELECT * FROM t WHERE c=2 AND b=1;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1 AND c=2;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1 ORDER BY c;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1 ORDER BY c DESC;\n",
        ".expert\nSELECT * FROM t WHERE b=1 AND c>2 ORDER BY a;\n",
        ".expert\nSELECT b FROM t WHERE b=1;\n",
        ".expert\nSELECT * FROM t WHERE b>1 AND c<2;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b>1 AND c<2;\n",
        ".expert\nSELECT * FROM t ORDER BY b;\n",
        ".expert -verbose\nSELECT * FROM t ORDER BY b DESC;\n",
        ".expert\nSELECT * FROM t;\n",
        ".expert -verbose\nSELECT * FROM t;\n",
        ".expert\nSELECT 1;\n",
        ".expert -verbose\nSELECT 1;\n",
        ".expert\nSELECT * FROM t WHERE b=1; SELECT * FROM u WHERE y=2;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1; SELECT * FROM u WHERE y=2;\n",
        ".expert\nSELECT * FROM t WHERE b=1;\n.schema\nSELECT count(*) FROM sqlite_schema;\n",
        ".expert -verbose\nSELECT * FROM \"q w\" WHERE \"select\"=1 AND \"b c\"=2;\n",
        ".expert\nSELECT * FROM t WHERE b=1 AND c>2 ORDER BY d;\n",
        ".expert\nSELECT nope FROM t;\n",
        ".expert\nSELECT * FROM nosuch;\n",
        ".expert\nSELECT FROM;\n",
        ".expert --bogus\n",
        ".expert -s\n",
        ".expert -s 101\n",
        ".expert -sample -1\n",
        ".expert -V\n",
    ] {
        assert_same(&db, script);
    }

    // -sample computes sqlite_stat1 data shown in the verbose candidate list.
    let stats = dir.join("stats.db");
    let (success, _, stderr) = run_cli(
        &stats,
        "CREATE TABLE s(a, b);\n\
         INSERT INTO s VALUES(1,1),(1,2),(1,3),(2,4),(2,5),\
         (3,6),(3,7),(4,8),(4,9),(5,10);\n",
    );
    assert!(success, "setup failed: {stderr}");
    assert_same(
        &stats,
        ".expert -verbose -sample 100\nSELECT * FROM s WHERE a=1 AND b=2;\n",
    );
    assert_same(
        &stats,
        ".expert -verbose -sample 100\nSELECT * FROM s WHERE a=1;\n",
    );

    // Existing indexes suppress compatible candidates.
    let indexed = dir.join("indexed.db");
    let (success, _, stderr) = run_cli(
        &indexed,
        "CREATE TABLE t(a, b, c);\nCREATE INDEX ix_b ON t(b);\n",
    );
    assert!(success, "setup failed: {stderr}");
    for script in [
        ".expert\nSELECT * FROM t WHERE b=1;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1;\n",
        ".expert -verbose\nSELECT * FROM t WHERE b=1 AND c=2;\n",
        ".expert -verbose\nSELECT * FROM t WHERE c=2;\n",
    ] {
        assert_same(&indexed, script);
    }
}

#[test]
fn schema_indexes_and_tables_match_reference() {
    let dir = temp_dir("schema-parity");
    let db = dir.join("schema.db");
    let aux = dir.join("aux.db");
    let (success, _, stderr) = run_cli(
        &db,
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c DEFAULT 'x');\n\
         CREATE INDEX ix_t_b ON t(b);\n\
         CREATE INDEX ix_t_c ON t(c);\n\
         CREATE VIEW v AS SELECT a, b FROM t;\n\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET b='z' WHERE a=new.a; END;\n\
         CREATE TABLE \"q w\"(x);\n\
         CREATE TABLE u(p, q);\n",
    );
    assert!(success, "setup failed: {stderr}");
    let (success, _, stderr) = run_cli(
        &aux,
        "CREATE TABLE z(k, v);\nCREATE INDEX ix_z_k ON z(k);\n",
    );
    assert!(success, "aux setup failed: {stderr}");

    for script in [
        ".schema\n",
        ".schema t\n",
        ".schema v\n",
        ".schema --nosys\n",
        ".schema --indent\n",
        ".schema --bogus\n",
        ".schema a b\n",
        ".schema sqlite_schema\n",
        ".schema sqlite_temp_schema\n",
        ".schema ix%\n",
        ".schema --debug\n",
        ".schema --debug %\n",
        ".indexes\n",
        ".indexes ix%\n",
        ".indexes --all\n",
        ".indexes --sys\n",
        ".indexes --expr\n",
        ".indexes --debug\n",
        ".indexes --bogus\n",
        ".indexes t u\n",
        ".tables\n",
        ".tables t%\n",
        ".tables %\n",
        ".fullschema\n",
        ".fullschema --indent\n",
        ".fullschema --bogus\n",
        &format!(
            "ATTACH '{}' AS aux;\n.schema\n.indexes\n.tables\n",
            aux.display()
        ),
    ] {
        assert_same(&db, script);
    }
}

#[test]
fn dump_options_match_reference() {
    let dir = temp_dir("dump-parity");
    let db = dir.join("dump.db");
    let (success, _, stderr) = run_ref(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT, b);\n\
         INSERT INTO t(a,b) VALUES('x', 2), ('y', NULL);\n\
         CREATE TABLE \"q w\"(x, y);\n\
         INSERT INTO \"q w\" VALUES(1, 'z');\n\
         CREATE TABLE u(k TEXT PRIMARY KEY, v) WITHOUT ROWID;\n\
         INSERT INTO u VALUES('a', 1), ('b', 2);\n\
         CREATE TABLE st(a);\n\
         INSERT INTO st VALUES(1);\n\
         CREATE INDEX idx_t_a ON t(a);\n\
         CREATE VIEW v AS SELECT a, b FROM t;\n\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET b=0 WHERE id=new.id; END;\n\
         ANALYZE;\n",
    );
    assert!(success, "setup failed: {stderr}");
    for script in [
        ".dump\n",
        ".dump t\n",
        ".dump v\n",
        ".dump idx_t_a\n",
        ".dump --nosys\n",
        ".dump --data-only\n",
        ".dump --nosys --data-only\n",
        ".dump --preserve-rowids\n",
        ".dump --preserve-rowids t\n",
        ".dump --preserve-rowids --data-only\n",
        ".dump --preserve-rowids u\n",
        ".dump --preserve-rowids \"q w\"\n",
        ".dump --bogus\n",
        ".dump -x\n",
        ".dump --preserve-rowids --bogus\n",
        ".dump nosuch\n",
    ] {
        assert_same(&db, script);
    }
    // Unquoted tables keep their original CREATE TABLE; quoted ones gain
    // IF NOT EXISTS, exactly like the reference shell's printSchemaLine().
    let (success, dump, stderr) = run_cli(&db, ".dump\n");
    assert!(success, "{stderr}");
    assert!(dump.contains("CREATE TABLE t(id INTEGER"), "{dump}");
    assert!(!dump.contains("CREATE TABLE IF NOT EXISTS t("), "{dump}");
    assert!(
        dump.contains("CREATE TABLE IF NOT EXISTS \"q w\""),
        "{dump}"
    );
}

#[test]
fn parameter_auth_session_and_dot_edges_match_reference() {
    let dir = temp_dir("dot-edges");
    let db = dir.join("edges.db");
    let (success, _, stderr) = run_cli(&db, "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1, 2);\n");
    assert!(success, "setup failed: {stderr}");
    for script in [
        ".parameter init\n",
        ".parameter list\n",
        ".parameter bogus\n",
        ".parameter set :x\n",
        ".parameter set :x 1 extra\n",
        ".parameter set :x 5\n.parameter list\n",
        ".parameter set :x NULL\n.parameter set :y 1+2\n\
         .parameter set :z X'0102'\n.parameter set :w \"hi\"\n\
         .parameter set :t abc\n.parameter set foo 1\n.parameter list\n",
        ".parameter set :x 5\n.parameter unset :x\n.parameter list\n",
        ".parameter set :x 5\n.parameter clear\n.parameter list\n",
        ".bail off\n.parameter set :x 5\nSELECT :x;\n",
        ".bail on\n.parameter set :x 5\nSELECT :x;\n",
        ".auth\n",
        ".auth bogus\n",
        ".auth on off\n",
        ".auth --deny t% on\n",
        ".auth -deny t% on\n",
        ".auth on --deny\n",
        ".auth on --ignore\n",
        ".auth --ignore x\n",
        ".session\n",
        ".session list\n",
        ".session bogus list\n",
        ".session open main s1\n.session list\n",
        ".session open main s1\n.session open main s1\n",
        ".session open main s1\n.session open main s2\n\
         .session s1 close\n.session list\n",
        ".session open main s1\n.session open main s2\n\
         .session open main s3\n.session s2 close\n.session list\n",
        ".session open main s1\n.session open main s2\n\
         .session open main s3\n.session open main s4\n\
         .session open main s5\n",
        ".session open main s1\n.session close s1\n",
        ".session open main s1\n.session enable off\n.session enable\n",
        ".session open main s1\n.session indirect on\n.session indirect\n",
        ".session open main s1\n.session isempty\n.session isempty x\n",
        ".session attach t\n",
        ".session changeset /tmp/rusty-no-such-dir/cs\n",
        ".session open main s1\n.session s1 attach t\n",
        ".session filter\n",
        ".session open main s1\n.session s1 filter a b\n",
        ".scanstats\n",
        ".scanstats off\n",
        ".scanstats bogus\n",
        ".scanstats on extra\n",
        ".limits\n",
        ".limit length\n",
        ".limit length 123456\n.limit length\n",
        ".limit bogus\n",
        ".limit l\n",
        ".limit length 1 extra\n",
        ".headers on extra\n",
        ".databases x\n",
        ".mode insert t extra\nSELECT * FROM t;\n",
        ".mode --list\n",
        ".mode list --null NULL\nSELECT 1 WHERE 0;\n",
        ".mode list --titles on\nSELECT 1 AS a;\n",
        ".mode insert\n.mode\n",
        ".mode list --bogus\nSELECT 1;\n",
        ".version\n",
        ".vfslist\n",
    ] {
        assert_same(&db, script);
    }
}

#[test]
fn sql_error_messages_match_reference() {
    let dir = temp_dir("sql-errors");
    for (index, script) in [
        "SELECT * FROM nosuch;\n",
        "SELECT FROM;\n",
        "SELECT 1 +;\n",
        "SELECT x FROM e;\n",
        "SELECT nosuchfunc(1) FROM e;\n",
        "SELECT a FROM e, e;\n",
        "CREATE TABLE e(a);\n",
        "CREATE TABLE f(a UNIQUE);\nINSERT INTO f VALUES(1);\nINSERT INTO f VALUES(1);\n",
        "CREATE TABLE f(a NOT NULL);\nINSERT INTO f VALUES(NULL);\n",
        "SELECT 1; SELECT FROM;\n",
        "SELECT 1; SELECT * FROM nosuch;\nSELECT 2;\n",
        "CREATE TABLE f(a);\nINSERT INTO f VALUES(1);\nSELECT nope FROM f;\n",
        "CREATE TABLE f(a);\nINSERT INTO f VALUES(1);\n\
         SELECT * FROM f;\nSELECT * FROM nosuch;\n",
        "BEGIN; BEGIN;\n",
        ".expert\nSELECT FROM;\n",
        ".expert\nSELECT nope FROM nosuch;\n",
    ]
    .into_iter()
    .enumerate()
    {
        let base = dir.join(format!("base-{index}.db"));
        let (success, _, stderr) = run_cli(&base, "CREATE TABLE e(a);\n");
        assert!(success, "setup failed: {stderr}");
        let ours_db = dir.join(format!("ours-{index}.db"));
        let ref_db = dir.join(format!("ref-{index}.db"));
        std::fs::copy(&base, &ours_db).unwrap();
        std::fs::copy(&base, &ref_db).unwrap();
        let ours = run_cli(&ours_db, script);
        let reference = run_ref(&ref_db, script);
        assert_eq!(ours, reference, "different results for {script:?}");
    }
}

#[test]
fn shell_no_arg_usage_matches_reference() {
    let db = PathBuf::from(":memory:");
    assert_same(&db, ".system\n");
    assert_same(&db, ".shell\n");
}
