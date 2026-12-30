//! Differential test: a partial unique index does not constrain rows that do
//! not satisfy its predicate. An INSERT ... ON CONFLICT targeting that partial
//! index must not fire when the new row is outside the predicate, even if an
//! existing indexed row has the same key.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-upsert-partial-pred-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn python3_oracle(sql: &str) -> (Vec<String>, Option<String>) {
    let script = format!(
        "import sqlite3\ncon=sqlite3.connect(':memory:')\ntry:\n    con.executescript({sql:?})\n    rows = list(con.execute('select * from t order by rowid'))\n    for r in rows:\n        print('|'.join(str(x) for x in r))\nexcept Exception as e:\n    print('ERR:' + str(e))\n"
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
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let lines: Vec<String> = stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(std::string::ToString::to_string)
        .collect();
    if let Some(err) = lines.iter().find(|l| l.starts_with("ERR:")) {
        return (Vec::new(), Some(err.clone()));
    }
    (lines, None)
}

fn ours(db: &Path, statements: &[&str]) -> Result<Vec<String>, String> {
    let mut pager = Pager::open_or_create(db).expect("open db");
    let mut out = Vec::new();
    for stmt in statements {
        match executor::execute(&mut pager, stmt) {
            Ok(result) => {
                for row in &result.rows {
                    out.push(
                        row.iter()
                            .map(rusty_sqlite::storage::record::Value::to_cli_string)
                            .collect::<Vec<_>>()
                            .join("|"),
                    );
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

#[test]
fn upsert_partial_index_ignores_new_row_outside_predicate() {
    // The new row (a=1,b=-1) does NOT satisfy WHERE b > 0, so the partial
    // unique index does not apply to it. The UPSERT must not fire; the row is
    // inserted normally alongside the existing indexed row (1,1,'old').
    let sql = "CREATE TABLE t(a, b, c);\n\
               CREATE UNIQUE INDEX i ON t(a) WHERE b > 0;\n\
               INSERT INTO t VALUES(1, 1, 'old');\n\
               INSERT INTO t VALUES(1, -1, 'new') ON CONFLICT(a) WHERE b > 0 DO UPDATE SET c = excluded.c;\n";
    let (oracle_rows, oracle_err) = python3_oracle(sql);
    assert!(oracle_err.is_none(), "oracle should succeed: {oracle_err:?}");
    assert_eq!(oracle_rows, vec!["1|1|old", "1|-1|new"]);

    let db = temp_db("do-update");
    let _ = fs::remove_file(&db);
    let got = ours(
        &db,
        &[
            "CREATE TABLE t(a, b, c)",
            "CREATE UNIQUE INDEX i ON t(a) WHERE b > 0",
            "INSERT INTO t VALUES(1, 1, 'old')",
            "INSERT INTO t VALUES(1, -1, 'new') ON CONFLICT(a) WHERE b > 0 DO UPDATE SET c = excluded.c",
            "SELECT * FROM t ORDER BY rowid",
        ],
    )
    .unwrap();
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(got, oracle_rows, "DO UPDATE case mismatch vs oracle");

    // Same situation with DO NOTHING: the non-matching new row is inserted,
    // not ignored.
    let sql_nothing = "CREATE TABLE t(a, b, c);\n\
                       CREATE UNIQUE INDEX i ON t(a) WHERE b > 0;\n\
                       INSERT INTO t VALUES(1, 1, 'old');\n\
                       INSERT INTO t VALUES(1, -1, 'new') ON CONFLICT(a) WHERE b > 0 DO NOTHING;\n";
    let (oracle_rows, oracle_err) = python3_oracle(sql_nothing);
    assert!(oracle_err.is_none(), "oracle should succeed: {oracle_err:?}");
    assert_eq!(oracle_rows, vec!["1|1|old", "1|-1|new"]);

    let db = temp_db("do-nothing");
    let _ = fs::remove_file(&db);
    let got = ours(
        &db,
        &[
            "CREATE TABLE t(a, b, c)",
            "CREATE UNIQUE INDEX i ON t(a) WHERE b > 0",
            "INSERT INTO t VALUES(1, 1, 'old')",
            "INSERT INTO t VALUES(1, -1, 'new') ON CONFLICT(a) WHERE b > 0 DO NOTHING",
            "SELECT * FROM t ORDER BY rowid",
        ],
    )
    .unwrap();
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(got, oracle_rows, "DO NOTHING case mismatch vs oracle");
}
