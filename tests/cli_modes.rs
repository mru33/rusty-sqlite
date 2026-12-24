//! Differential tests for the CLI output modes and `.mode` options.

use std::{
    fmt::Write as _,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const REFERENCE_SHELL: &str = "no rust/sqlite3";

fn reference_available() -> bool {
    Path::new(REFERENCE_SHELL).exists()
}

fn run(program: &str, input: &str) -> (bool, Vec<u8>, String) {
    let mut child = Command::new(program)
        .arg(":memory:")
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
    let output = child.wait_with_output().expect("failed to wait");
    (
        output.status.success(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(input: &str) -> (bool, Vec<u8>, String) {
    run(env!("CARGO_BIN_EXE_rusty-sqlite"), input)
}

fn run_ref(input: &str) -> (bool, Vec<u8>, String) {
    run(REFERENCE_SHELL, input)
}

fn assert_same(label: &str, input: &str) {
    if !reference_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let (ours_ok, ours_out, ours_err) = run_cli(input);
    let (ref_ok, ref_out, ref_err) = run_ref(input);
    assert_eq!(
        String::from_utf8_lossy(&ours_out),
        String::from_utf8_lossy(&ref_out),
        "{label}: stdout differs (ours ok={ours_ok}, ref ok={ref_ok})\nscript:\n{input}"
    );
    assert_eq!(ours_ok, ref_ok, "{label}: exit status differs");
    assert_eq!(ours_err, ref_err, "{label}: stderr differs");
}

const MODES: &[&str] = &[
    "ascii", "box", "c", "column", "count", "csv", "html", "insert", "jatom", "jobject", "json",
    "line", "list", "markdown", "off", "psql", "qbox", "quote", "split", "table", "tabs", "tcl",
    "www", "batch", "tty",
];

const FIXTURE: &str = "CREATE TABLE t(a,b,c,d);\n\
INSERT INTO t VALUES(1,'x',NULL,x'00ff41');\n\
INSERT INTO t VALUES(22,'it''s \"q\"',x'00ff41',3.5);\n\
INSERT INTO t VALUES(333,'line1\nline2',2.5,NULL);\n\
INSERT INTO t VALUES(0,'',0.0,0.0);\n";

const MODE_OPTIONS: &[&str] = &[
    "--colsep \"::\" --rowsep \"|\"",
    "--null NIL",
    "--quote off",
    "--quote on",
    "--quote sql",
    "--quote csv",
    "--quote html",
    "--quote tcl",
    "--quote json",
    "--quote relaxed",
    "--noquote",
    "--wrap 5",
    "--wrap 2",
    "--wordwrap on",
    "--wordwrap off",
    "--ww",
    "--border off",
    "--border on",
    "--border auto",
    "--blob-quote auto",
    "--blob-quote text",
    "--blob-quote sql",
    "--blob-quote hex",
    "--blob-quote tcl",
    "--blob-quote json",
    "--blob-quote size",
    "--titles off",
    "--titles on",
    "--titles always",
    "--titles auto",
    "--titles sql",
    "--titles json",
    "--align LCR",
    "--align R",
    "--align C",
    "--widths 3,5,7,2",
    "--widths \"4 4\"",
    "--rowcount on",
    "--rowcount off",
    "--limits on",
    "--limits off",
    "--limits 2,10,4",
    "--charlimit 5",
    "--linelimit 2",
    "--titlelimit 2",
    "--escape off",
    "--escape ascii",
    "--escape symbol",
    "--screenwidth 30",
    "--sw 20",
    "--sw auto",
    "--sw off",
    "--textjsonb on",
    "--textjsonb off",
    "--multiinsert 100",
    "--tablename mytab",
    "--ifmt %05d",
    "--fpfmt %.2f",
    "--reset",
    "--verbose",
];

#[test]
fn mode_help_matches_reference() {
    assert_same(".help mode", ".help mode\n");
    assert_same(".help .mode", ".help .mode\n");
}

#[test]
fn mode_list_matches_reference_exactly() {
    const EXPECTED: &str = "available modes: ascii box c column count csv html insert jatom \
jobject json line list markdown off psql qbox quote split table tabs tcl www batch tty\n";
    let (success, stdout, stderr) = run_cli(".mode --list\n");
    assert!(success, "stderr: {stderr}");
    assert_eq!(String::from_utf8_lossy(&stdout), EXPECTED);
    assert_same(".mode --list", ".mode --list\n");
}

#[test]
fn every_mode_matches_reference_on_fixture() {
    for mode in MODES {
        let script = format!("{FIXTURE}.mode {mode}\nSELECT a,b,c,d FROM t;\n");
        assert_same(&format!("mode {mode}"), &script);

        let headers = format!("{FIXTURE}.mode {mode}\n.headers always\nSELECT a,b,c,d FROM t;\n");
        assert_same(&format!("mode {mode} headers always"), &headers);

        let empty = format!("{FIXTURE}.mode {mode}\nSELECT a,b,c,d FROM t WHERE 0;\n");
        assert_same(&format!("mode {mode} empty"), &empty);

        let empty_always =
            format!("{FIXTURE}.mode {mode}\n.headers always\nSELECT a,b,c,d FROM t WHERE 0;\n");
        assert_same(&format!("mode {mode} empty headers always"), &empty_always);

        let description = format!(".mode {mode}\n.mode\n.mode -v\n");
        assert_same(&format!("mode {mode} description"), &description);
    }
}

#[test]
fn mode_options_match_reference_on_fixture() {
    let modes = [
        "list", "box", "column", "psql", "qbox", "c", "jatom", "json", "jobject", "insert", "line",
        "tty", "csv", "quote", "html", "markdown", "split",
    ];
    for mode in modes {
        let mut script = String::from(FIXTURE);
        for option in MODE_OPTIONS {
            let _ = writeln!(
                script,
                ".mode --reset\n.mode {mode}\n.mode {option}\nSELECT a,b,c,d FROM t;"
            );
        }
        assert_same(&format!("mode {mode} options"), &script);
    }
}

#[test]
fn mode_option_descriptions_match_reference() {
    let options = [
        "--colsep X",
        "--rowsep X",
        "--null NIL",
        "--quote on",
        "--quote sql",
        "--quote csv",
        "--quote html",
        "--quote tcl",
        "--quote json",
        "--quote relaxed",
        "--noquote",
        "--wrap 5",
        "--wordwrap on",
        "--wordwrap off",
        "--ww",
        "--border off",
        "--border on",
        "--border auto",
        "--blob-quote text",
        "--blob-quote size",
        "--titles off",
        "--titles on",
        "--titles always",
        "--titles auto",
        "--titles sql",
        "--align LCR",
        "--widths 3,5,7,2",
        "--rowcount on",
        "--limits on",
        "--limits off",
        "--limits 2,10,4",
        "--charlimit 5",
        "--linelimit 2",
        "--titlelimit 2",
        "--escape off",
        "--escape symbol",
        "--sw 20",
        "--sw auto",
        "--textjsonb on",
        "--textjsonb off",
        "--multiinsert 100",
        "--tablename mytab",
        "--ifmt %05d",
        "--fpfmt %.2f",
        "--reset",
        "--verbose",
    ];
    for mode in [
        "list", "box", "psql", "qbox", "c", "json", "insert", "split", "tty",
    ] {
        let mut script = String::new();
        for option in options {
            let _ = writeln!(
                script,
                ".mode --reset\n.mode {mode}\n.mode {option}\n.mode\n.mode -v"
            );
        }
        assert_same(&format!("description {mode}"), &script);
    }
}

#[test]
fn headers_separator_nullvalue_and_width_interact_with_new_modes() {
    for mode in [
        "c", "count", "off", "tabs", "quote", "www", "jatom", "jobject", "psql", "qbox", "split",
        "batch", "tty",
    ] {
        for script in [
            format!("{FIXTURE}.mode {mode}\n.headers on\nSELECT a,b,c,d FROM t;\n"),
            format!("{FIXTURE}.mode {mode}\n.headers always\nSELECT a,b,c,d FROM t;\n"),
            format!("{FIXTURE}.mode {mode}\n.headers off\nSELECT a,b,c,d FROM t;\n"),
            format!("{FIXTURE}.mode {mode}\n.separator ; :\nSELECT a,b,c,d FROM t;\n"),
            format!("{FIXTURE}.mode {mode}\n.nullvalue NIL\nSELECT a,b,c,d FROM t;\n"),
            format!("{FIXTURE}.mode {mode}\n.width 4 6 3 5\nSELECT a,b,c,d FROM t;\n"),
            format!("{FIXTURE}.mode {mode}\n.show\nSELECT a,b,c,d FROM t;\n"),
        ] {
            assert_same(&format!("interaction {mode}"), &script);
        }
    }
}

#[test]
fn mode_errors_match_reference() {
    for command in [
        ".mode bogus\n",
        ".mode BOX\n",
        ".mode --colsep ;\n",
        ".mode --rowsep ;\n",
        ".mode --blob-quote\n",
        ".mode --blob-quote bogus\n",
        ".mode --border\n",
        ".mode --border maybe\n",
        ".mode --escape bad\n",
        ".mode --escape\n",
        ".mode --align X\n",
        ".mode --align\n",
        ".mode --quote maybe\n",
        ".mode --widths abc\n",
        ".mode --widths 10001\n",
        ".mode --widths\n",
        ".mode --tag\n",
        ".mode --tag -bad\n",
        ".mode --tag foo --tag foo\n",
        ".mode --ifmt x\n",
        ".mode --fpfmt %d\n",
        ".mode --limits x\n",
        ".mode --limits 1\n",
        ".mode --limits -1,2\n",
        ".mode --sw\n",
        ".mode --null\n",
        ".mode --textjsonb\n",
        ".mode --rowcount\n",
        ".mode --wordwrap\n",
        ".mode --titles bad\n",
        ".mode --titles\n",
        ".mode --bad\n",
        ".mode --\n",
    ] {
        assert_same(&format!("error {command:?}"), command);
    }
}

#[test]
fn mode_tags_and_once_match_reference() {
    for script in [
        ".mode box --border off\n.mode --tag mine\n.mode --list\n.mode mine\nSELECT 1 AS a;\n",
        ".mode --tag foo\n.mode --list\n.mode foo\n.mode foo --border off\n.mode\n",
        ".mode --tag batch\n",
        ".mode --tag tty\n",
        ".mode --tag foo\n.mode --list\n.mode --reset\n.mode --list\n",
        ".mode --once box\nSELECT 1 AS a;\nSELECT 2 AS a;\n",
        ".mode box\n.mode --once list\nSELECT 1 AS a;\nSELECT 2 AS a;\n",
        ".mode --once\nSELECT 1;\nSELECT 2;\n",
        ".mode --once box --rowcount on\nSELECT 1 AS a;\nSELECT 2 AS a;\n",
        ".mode --once box\n.mode\nSELECT 1 AS a;\n.mode\n",
    ] {
        assert_same("tag or once", script);
    }
}

#[test]
fn insert_multiinsert_matches_reference() {
    for option in [
        "--multiinsert 100",
        "--multiinsert 40",
        "--multiinsert 1",
        "--multiinsert 0",
        "--multiinsert 100 --titles on",
        "--multiinsert 40 --rowcount on",
        "--multiinsert 40 --titles on --rowcount on",
    ] {
        let script = format!("{FIXTURE}.mode insert t1\n.mode {option}\nSELECT a,b,c,d FROM t;\n");
        assert_same(&format!("insert {option}"), &script);
    }
}

#[test]
fn mode_command_arguments_apply_left_to_right() {
    for script in [
        ".mode --colsep X list\n.mode\n",
        ".mode --border off box\n.mode\n",
        ".mode --null X list\n.mode\n",
        ".mode --quote on box\n.mode\n",
        ".mode box --quote on\n.mode\n",
        ".mode --titles sql\n.mode list\n.mode\n",
        ".mode box --titles off\n.mode table\n.mode\n",
        ".mode --list -v\n",
        ".mode -v --list\n",
    ] {
        assert_same("left to right", script);
    }
}

#[test]
fn new_modes_have_expected_basic_output() {
    let (success, stdout, stderr) = run_cli(
        "CREATE TABLE t(a,b);\n\
         INSERT INTO t VALUES(1,'x'),(2,'y');\n\
         .mode count\nSELECT a FROM t;\n\
         .mode off\nSELECT a FROM t;\n\
         .mode c\nSELECT a,b FROM t;\n\
         .mode jatom\nSELECT a,b FROM t;\n\
         .mode jobject\nSELECT a,b FROM t;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&stdout),
        "2\n1,\"x\"\n2,\"y\"\n1,\"x\"\n2,\"y\"\n{\"a\":1,\"b\":\"x\"}\n{\"a\":2,\"b\":\"y\"}\n"
    );
}

#[test]
fn compatibility_option_aliases_are_accepted() {
    let (success, stdout, stderr) = run_cli(
        ".mode list --header on --nullvalue NIL\nSELECT NULL AS a;\n\
         .mode list --noheader --nullvalue X\nSELECT 1 AS a;\n\
         .mode list --html\nSELECT '<x>' AS a;\n",
    );
    assert!(success, "stderr: {stderr}");
    assert_eq!(String::from_utf8_lossy(&stdout), "a\nNIL\n1\n&lt;x&gt;\n");
}
