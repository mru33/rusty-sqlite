use std::{path::Path, process::Command};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run_ours(sql: &str) -> String {
    let mut pager = memory();
    let result = executor::execute(&mut pager, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut out = String::new();
    for row in &result.rows {
        let line: Vec<String> = row
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                Value::Integer(i) => i.to_string(),
                Value::Real(f) => {
                    let s = format!("{f:.15e}");
                    // normalize like sqlite shell? keep simple; compare structured below
                    s
                }
                Value::Text(s) => s.clone(),
                Value::Blob(b) => {
                    let mut s = String::from("X'");
                    for byte in b {
                        use std::fmt::Write as _;
                        let _ = write!(s, "{byte:02X}");
                    }
                    s.push('\'');
                    s
                }
            })
            .collect();
        out.push_str(&line.join("|"));
        out.push('\n');
    }
    out
}

fn oracle_available() -> bool {
    Path::new("./no rust/sqlite3").exists()
}

fn run_oracle(sql: &str) -> String {
    let output = Command::new("./no rust/sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("run oracle");
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn zipfile_name_and_mode_truncate_at_embedded_nul() {
    if !oracle_available() {
        eprintln!("skip: oracle not found");
        return;
    }
    // Name and mode are interpreted as sqlite3_value_text() (NUL-terminated C strings).
    // Embedded NUL must truncate both, matching oracle.
    let sql = "SELECT name, mode, length(name) FROM zipfile((SELECT zipfile(char(97)||char(0)||char(98), '-rw-r--r--' || char(0) || 'ZZZ', 0, X'00')));";
    let ours = run_ours(sql);
    let oracle = run_oracle(sql);
    assert_eq!(ours, oracle, "name/mode NUL truncation mismatch\nours:\n{ours}\noracle:\n{oracle}");
}
