//! Differential test: `fts3_tokenizer()` argument coercion and case sensitivity
//! must match the reference sqlite3 (oracle: ./no rust/sqlite3, 3.55.0).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager, storage::record::Value};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-fts3-tokenizer-arg-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout)
            .expect("sqlite3 output is not UTF-8")
            .trim_end_matches('\n')
            .to_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn normalize_err(msg: &str) -> String {
    // Oracle prefixes like "Error in 2nd command line argument: ...".
    // Keep the core message for comparison.
    msg.trim().to_owned()
}

#[test]
fn fts3_tokenizer_arg_coercion_and_case_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir();
    let ref_db = dir.join("ref.db");
    let our_db = dir.join("ours.db");
    // Create empty DBs.
    let out = Command::new(SQLITE3)
        .arg(&ref_db)
        .arg("CREATE TABLE t(x);")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(out.status.success());
    {
        let mut pager = Pager::open_or_create(&our_db).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(x);").unwrap();
    }

    let cases = [
        // Known tokenizers (lowercase only).
        "SELECT fts3_tokenizer('simple');",
        "SELECT fts3_tokenizer('porter');",
        "SELECT fts3_tokenizer('unicode61');",
        // Case-sensitive: uppercase must be unknown, not accepted.
        "SELECT fts3_tokenizer('SIMPLE');",
        "SELECT fts3_tokenizer('Simple');",
        "SELECT fts3_tokenizer('UNICODE61');",
        // Non-text args are coerced to their text form for lookup.
        "SELECT fts3_tokenizer(123);",
        "SELECT fts3_tokenizer(1.5);",
        "SELECT fts3_tokenizer(NULL);",
        // Blob containing a known name is accepted as text.
        "SELECT fts3_tokenizer(X'73696D706C65');",
        // Unknown name stays an error.
        "SELECT fts3_tokenizer('nosuch');",
    ];

    let mut failures = Vec::new();
    for sql in cases {
        let o = oracle(&ref_db, sql);
        let m = ours(&our_db, sql);
        match (&o, &m) {
            (Ok(ov), Ok(mv)) => {
                if ov != mv {
                    failures.push(format!("{sql}\n  oracle: {ov:?}\n  ours:   {mv:?}"));
                }
            }
            (Err(oe), Err(me)) => {
                // Compare the core "unknown tokenizer: ..." message.
                let oe_core = oe
                    .split(':')
                    .next_back()
                    .unwrap_or(oe)
                    .trim()
                    .to_owned();
                // our error is the raw message; oracle includes prefix.
                let oe_msg = if oe.contains("unknown tokenizer") {
                    oe[oe.find("unknown tokenizer").unwrap()..].trim().to_owned()
                } else {
                    normalize_err(oe)
                };
                let me_msg = normalize_err(me);
                if oe_msg != me_msg {
                    failures.push(format!(
                        "{sql}\n  oracle err: {oe:?}\n  ours err:   {me:?}\n  (normalized oracle: {oe_msg:?}, ours: {me_msg:?})"
                    ));
                }
                let _ = oe_core;
            }
            _ => {
                failures.push(format!("{sql}\n  oracle: {o:?}\n  ours:   {m:?}"));
            }
        }
    }

    let _ = fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "fts3_tokenizer arg parity mismatches:\n{}",
        failures.join("\n\n")
    );
}
