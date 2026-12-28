//! Differential test: `printf()` width and precision, including `*` arguments
//! and `%.*c` repetition, must match oracle sqlite3.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).expect("failed to open the database");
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

fn setup() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-printf-precision-star-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn printf_width_precision_and_star_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup();

    let cases = [
        // The borrowed-payload parity regression: `%.*c` repeats the character.
        "SELECT length(printf('%.*c', 2000, 'a'));",
        "SELECT printf('%.*c', 2000, 'a') = replace(hex(zeroblob(1000)), '0', 'a');",
        "SELECT quote(printf('%.*c', 5, 'a'));",
        "SELECT quote(printf('%.*c', 0, 'a'));",
        "SELECT quote(printf('%.*c', 1, 'a'));",
        "SELECT quote(printf('%.*c', -1, 'a'));",
        "SELECT quote(printf('%.*c', -5, 'a'));",
        "SELECT quote(printf('%.3c', 'abc'));",
        "SELECT quote(printf('%.*c', 3, 'abc'));",
        "SELECT quote(printf('%5.3c', 'a'));",
        "SELECT quote(printf('%-5.3c', 'a'));",
        "SELECT quote(printf('%5.*c', 3, 'a'));",
        "SELECT quote(printf('%*.*c', 8, 3, 'a'));",
        "SELECT quote(printf('%*.*c', -8, 3, 'a'));",
        "SELECT quote(printf('%5.8c', 'a'));",
        "SELECT quote(printf('%-5.8c', 'a'));",
        "SELECT quote(printf('%10.3c', 'a'));",
        "SELECT quote(printf('%010.3c', 'a'));",
        "SELECT quote(printf('%.*c', 3, 'é'));",
        "SELECT quote(printf('%10.3c', 'é'));",
        "SELECT length(printf('%5.3c', 'é'));",
        "SELECT quote(printf('%.*c', 3, ''));",
        "SELECT quote(printf('%.*c', 3, NULL));",
        "SELECT hex(printf('%.*c', 3, X'00'));",
        "SELECT quote(printf('%.*c', 3, X'410042'));",
        // Negative `*` precision is converted to its absolute value.
        "SELECT quote(printf('%.*s', 3, 'abcdef'));",
        "SELECT quote(printf('%.*s', -1, 'abcdef'));",
        "SELECT quote(printf('%.*s', -3, 'abcdef'));",
        "SELECT quote(printf('%.*s', 0, 'abcdef'));",
        "SELECT quote(printf('%*.*s', 8, 3, 'abcdef'));",
        "SELECT quote(printf('%*.*s', 8, -3, 'abcdef'));",
        "SELECT quote(printf('%*.*s', -8, 3, 'abcdef'));",
        "SELECT quote(printf('%*.*s', 5, -1, 'abcdef'));",
        "SELECT quote(printf('%5s', 'é'));",
        "SELECT quote(printf('%!5s', 'é'));",
        "SELECT quote(printf('%.*s', 2, 'éx'));",
        "SELECT quote(printf('%!.2s', 'éx'));",
        "SELECT hex(printf('%.*s', 3, X'410042'));",
        "SELECT hex(printf('%.*s', 5, 'a' || char(0) || 'b'));",
        "SELECT hex(printf('%s', 'a' || char(0) || 'b'));",
        "SELECT hex(printf('%.*s', 3, NULL));",
        // Width and precision on integers and floats.
        "SELECT quote(printf('%*d', 5, 42));",
        "SELECT quote(printf('%*d', -5, 42));",
        "SELECT quote(printf('%.*d', 5, 42));",
        "SELECT quote(printf('%.*d', -5, 42));",
        "SELECT quote(printf('%.*x', -5, 42));",
        "SELECT quote(printf('%*.*d', 8, 5, 42));",
        "SELECT quote(printf('%*.*d', -8, -5, 42));",
        "SELECT quote(printf('%.*f', 3, 1.23456));",
        "SELECT quote(printf('%.*f', -3, 1.23456));",
        "SELECT quote(printf('%*.*f', 12, 3, 1.23456));",
        "SELECT quote(printf('%*.*f', -12, -3, 1.23456));",
        "SELECT quote(printf('%*.*e', 12, 3, 1.23456));",
        "SELECT quote(printf('%*.*g', 12, -3, 1.23456));",
        // Escaped-string conversions also honor width and precision.
        "SELECT quote(printf('%.*q', 3, 'abcdef'));",
        "SELECT quote(printf('%.*q', -3, 'abcdef'));",
        "SELECT quote(printf('%.*Q', 3, 'abcdef'));",
        "SELECT quote(printf('%.*w', 3, 'abcdef'));",
        "SELECT quote(printf('%*.*q', 8, 3, 'a''bcdef'));",
        "SELECT quote(printf('%*.*Q', -8, -3, 'a''bcdef'));",
        "SELECT quote(printf('%*.*w', 8, 3, 'a\"bcdef'));",
        "SELECT quote(printf('%.*q', 3, X'410042'));",
        "SELECT quote(printf('%.*w', 3, X'410042'));",
        "SELECT quote(printf('%5q', 'é'));",
        "SELECT quote(printf('%!5q', 'é'));",
        "SELECT quote(printf('%.*Q', 2, NULL));",
        "SELECT quote(printf('%.*q', 2, NULL));",
        // Argument conversion and flag combinations.
        "SELECT quote(printf('%.*c', 3, 65));",
        "SELECT quote(printf('%.*c', 3, 3.9));",
        "SELECT quote(printf('%.*c', '3abc', 'a'));",
        "SELECT quote(printf('%.*c', 1.9, 'a'));",
        "SELECT quote(printf('%,!d', 1234567));",
        "SELECT quote(printf('%*.*c', 5, 8, 'a'));",
    ];

    let mut failures = Vec::new();
    for sql in cases {
        let o = oracle(&db, sql).map(|text| text.trim_end_matches('\n').to_owned());
        let r = ours(&db, sql);
        if o != r {
            failures.push(format!("sql:      {sql}\n  oracle:   {o:?}\n  ours:     {r:?}"));
        }
    }

    assert!(
        failures.is_empty(),
        "printf precision/width parity failures:\n\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn printf_precision_limit_error_is_preserved() {
    let db = setup();
    let mut pager = Pager::open_or_create(&db).expect("failed to open the database");
    for sql in [
        "SELECT length(printf('%.*c', 1000000001, 'x'));",
        "SELECT length(printf('%.*d', 1000000001, 1));",
        "SELECT length(printf('%1000000001d', 1));",
    ] {
        let error = executor::execute(&mut pager, sql).expect_err("expected length error");
        assert_eq!(error.to_string(), "string or blob too big", "for {sql}");
    }
    let result = executor::execute(&mut pager, "SELECT length(printf('%.*s', 1000000001, 'a'));")
        .expect("string precision is an upper bound, not an allocation");
    assert_eq!(result.rows[0][0], Value::Integer(1));
}
