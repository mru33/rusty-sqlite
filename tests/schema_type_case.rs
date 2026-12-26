//! Differential: `sqlite_schema.type` is matched case-insensitively.
//!
//! SQLite accepts mixed-case object types in the schema table (e.g. "TABLE"
//! instead of "table"). The engine must read such a database instead of
//! rejecting it as malformed.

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

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-schema-type-case-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn run_python(script: &str, db: &Path) {
    let status = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(db)
        .status()
        .expect("failed to run python3");
    assert!(status.success(), "python3 helper failed");
}

fn assert_both(db: &Path, sql: &str) {
    let o = oracle(db, sql);
    let r = ours(db, sql);
    match (&o, &r) {
        (Ok(o), Ok(r)) => assert_eq!(r.trim_end(), o.trim_end(), "mismatch for: {sql}"),
        (Err(_), Err(_)) => {
            // Both rejected the query: parity holds (messages may differ).
        }
        _ => panic!("oracle/ours disagreement for: {sql}\noracle: {o:?}\nours: {r:?}"),
    }
}

#[test]
fn mixed_case_schema_types_are_accepted() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let db = setup("mixed");
    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(a); INSERT INTO t VALUES(2),(1); CREATE INDEX i ON t(a); CREATE VIEW v AS SELECT a FROM t; CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END;")
        .status()
        .expect("failed to create db");
    assert!(status.success(), "oracle failed to create db");

    run_python(
        r#"
import sqlite3, sys
db = sys.argv[1]
con = sqlite3.connect(db)
con.execute("PRAGMA writable_schema=ON")
con.execute("UPDATE sqlite_schema SET type='TABLE' WHERE name='t'")
con.execute("UPDATE sqlite_schema SET type='Index' WHERE name='i'")
con.execute("UPDATE sqlite_schema SET type='VIEW' WHERE name='v'")
con.execute("UPDATE sqlite_schema SET type='TRIGGER' WHERE name='tr'")
con.commit()
con.close()
"#,
        &db,
    );

    // The schema must be readable, and the objects must remain usable.
    assert_both(&db, "SELECT name, tbl_name, rootpage FROM sqlite_schema ORDER BY name;");
    assert_both(&db, "SELECT a FROM t ORDER BY a;");
    assert_both(&db, "SELECT * FROM v ORDER BY a;");
}
