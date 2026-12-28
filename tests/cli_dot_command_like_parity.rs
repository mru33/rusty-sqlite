//! Differential CLI tests for the LIKE patterns accepted by dot commands
//! (`.tables`, `.schema`, `.dump`, `.indexes`, `.sha3sum`).
//!
//! Dot-command matching must follow SQLite's `LIKE` semantics: `%` and `_`
//! wildcards, ASCII case-insensitive literals (including escaped ones),
//! backslash escapes where the shell uses `ESCAPE '\'`, and a trailing escape
//! that never matches.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REFERENCE_SHELL: &str = "no rust/sqlite3";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-dot-like-parity-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(program: &str, db: &Path, input: &str) -> (bool, Vec<u8>, Vec<u8>) {
    let mut child = Command::new(program)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start process");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write input");
    let output = child.wait_with_output().expect("failed to wait");
    (output.status.success(), output.stdout, output.stderr)
}

const SETUP: &str = r#"
CREATE TABLE tbl(a);
INSERT INTO tbl VALUES(1);
CREATE TABLE "Mixed_Name"(a);
INSERT INTO "Mixed_Name" VALUES(2);
CREATE TABLE "a\b"(a);
CREATE TABLE "\"(a);
CREATE TABLE "pct%name"(a);
CREATE TABLE "under_score"(a);
CREATE TABLE "br[ack]"(a);
CREATE TABLE "dotted.name"(a);
CREATE TABLE "one"(a);
CREATE VIEW "V_tbl" AS SELECT 1 AS x;
CREATE INDEX "I_Tbl" ON tbl(a);
CREATE INDEX "ix_pct%" ON tbl(a);
"#;

fn sample_db(dir: &Path) -> PathBuf {
    let db = dir.join("sample.db");
    let (ok, _, err) = run(REFERENCE_SHELL, &db, SETUP);
    assert!(
        ok,
        "failed to create sample database: {}",
        String::from_utf8_lossy(&err)
    );
    db
}

fn assert_same(db: &Path, command: &str) {
    let ours = run(env!("CARGO_BIN_EXE_rusty-sqlite"), db, command);
    let reference = run(REFERENCE_SHELL, db, command);
    assert_eq!(
        ours, reference,
        "dot-command pattern mismatch for {command:?}\nours: code_ok={} stdout={:?} stderr={:?}\nreference: code_ok={} stdout={:?} stderr={:?}",
        ours.0,
        String::from_utf8_lossy(&ours.1),
        String::from_utf8_lossy(&ours.2),
        reference.0,
        String::from_utf8_lossy(&reference.1),
        String::from_utf8_lossy(&reference.2)
    );
}

#[test]
fn dot_command_like_patterns_match_reference() {
    let dir = temp_dir("all");
    let db = sample_db(&dir);

    for command in [
        // .tables: LIKE without an escape character.
        ".tables\n",
        ".tables \"\"\n",
        ".tables %\n",
        ".tables %%\n",
        ".tables _\n",
        ".tables T%\n",
        ".tables t%\n",
        ".tables \\TBL\n",
        ".tables %.%\n",
        ".tables br[ack]\n",
        ".tables [\n",
        ".tables pct%name\n",
        // .schema: LIKE with ESCAPE '\', or GLOB when * ? [ appear.
        ".schema\n",
        ".schema \"\"\n",
        ".schema TBL\n",
        ".schema T__\n",
        ".schema \\TBL\n",
        ".schema T%%L\n",
        ".schema \\\n",
        ".schema a\\\\b\n",
        ".schema pct%name\n",
        ".schema PCT%NAME\n",
        ".schema %.name\n",
        ".schema MAIN.DOTTED.NAME\n",
        ".schema br*\n",
        ".schema br[ack]\n",
        ".schema sqlite_master\n",
        ".schema SQLITE_MASTER\n",
        ".schema sqlite_t%\n",
        // .dump: LIKE with ESCAPE '\', multiple patterns ORed.
        ".dump\n",
        ".dump \"\"\n",
        ".dump %\n",
        ".dump %%\n",
        ".dump _\n",
        ".dump TBL\n",
        ".dump \\TBL\n",
        ".dump T%\n",
        ".dump \\\n",
        ".dump a\\\\b\n",
        ".dump pct%name\n",
        ".dump br[ack]\n",
        ".dump --data-only \\TBL\n",
        ".dump tbl \"V_%\"\n",
        // .indexes: pattern wrapped in %...% with no escape character.
        ".indexes\n",
        ".indexes \"\"\n",
        ".indexes tbl\n",
        ".indexes TBL\n",
        ".indexes _\n",
        ".indexes pct\n",
        ".indexes PCT\n",
        ".indexes %%\n",
        // .sha3sum: sqlite3_strlike pattern without an escape character.
        ".sha3sum TBL\n",
        ".sha3sum %tbl%\n",
        ".sha3sum %%\n",
    ] {
        assert_same(&db, command);
    }
}
