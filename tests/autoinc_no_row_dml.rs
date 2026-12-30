//! Differential test: a no-row DML still compiles triggers, so AUTOINCREMENT
//! counters for tables those triggers insert into must exist (seq 0), matching
//! SQLite.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-autoinc-no-row-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn python3_oracle(sql: &str) -> String {
    let script = format!(
        "import sqlite3\ncon=sqlite3.connect(':memory:')\ncon.executescript({sql:?})\nfor r in con.execute('select name, seq from sqlite_sequence order by name'):\n    print(f\"{{r[0]}}|{{r[1]}}\")\n"
    );
    let output = Command::new("python3")
        .arg("-c")
        .arg(&script)
        .output()
        .expect("failed to run python3");
    assert!(
        output.status.success(),
        "python3 oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8")
}

fn ours(db: &Path, statements: &[&str]) -> String {
    let mut pager = Pager::open_or_create(db).expect("open db");
    let mut out = Vec::new();
    for stmt in statements {
        let result = executor::execute(&mut pager, stmt).unwrap();
        for row in &result.rows {
            out.push(
                row.iter()
                    .map(rusty_sqlite::storage::record::Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
    }
    out.join("\n")
}

#[test]
fn no_row_insert_compiles_trigger_autoinc_counters() {
    let sql = "create table t(id integer primary key autoincrement, x);\n\
               create table u(id integer primary key autoincrement, y);\n\
               create trigger tr after insert on t begin insert into u(y) values(new.x); end;\n\
               insert into t(x) select 1 where 0;\n";
    let expected = python3_oracle(sql).trim().to_string();
    // oracle sanity: both tables get seq 0 rows
    assert_eq!(expected, "t|0\nu|0");

    let db = temp_db("trigger");
    let _ = fs::remove_file(&db);
    let got = ours(
        &db,
        &[
            "create table t(id integer primary key autoincrement, x)",
            "create table u(id integer primary key autoincrement, y)",
            "create trigger tr after insert on t begin insert into u(y) values(new.x); end",
            "insert into t(x) select 1 where 0",
            "select name, seq from sqlite_sequence order by name",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(
        got.trim(),
        expected,
        "sqlite_sequence mismatch for no-row DML"
    );
}
