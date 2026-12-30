//! Differential test: UPSERT target matching for partial unique indexes.
//! SQLite requires the ON CONFLICT target WHERE to match the partial index
//! predicate; a target without the WHERE must not match a partial index.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-upsert-partial-{}-{name}",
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
fn partial_index_upsert_target_requires_matching_where() {
    // Positive: target WHERE matches partial index predicate => upsert applies.
    let sql = "CREATE TABLE t(a, b, c);\n\
               CREATE UNIQUE INDEX t_ab ON t(a,b) WHERE c > 0;\n\
               INSERT INTO t VALUES(1,2,1);\n\
               INSERT INTO t VALUES(1,2,1) ON CONFLICT(a,b) WHERE c > 0 DO UPDATE SET c=excluded.c + 10;\n";
    let (oracle_rows, oracle_err) = python3_oracle(sql);
    assert!(oracle_err.is_none(), "oracle should succeed: {oracle_err:?}");
    assert_eq!(oracle_rows, vec!["1|2|11"]);

    let db = temp_db("match");
    let _ = fs::remove_file(&db);
    let got = ours(
        &db,
        &[
            "CREATE TABLE t(a, b, c)",
            "CREATE UNIQUE INDEX t_ab ON t(a,b) WHERE c > 0",
            "INSERT INTO t VALUES(1,2,1)",
            "INSERT INTO t VALUES(1,2,1) ON CONFLICT(a,b) WHERE c > 0 DO UPDATE SET c=excluded.c + 10",
            "SELECT * FROM t",
        ],
    )
    .unwrap();
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert_eq!(got, oracle_rows, "positive case mismatch vs oracle");

    // Negative: target omits WHERE but index is partial => no match, error.
    let sql_neg = "CREATE TABLE t(a, b, c);\n\
                   CREATE UNIQUE INDEX t_ab ON t(a,b) WHERE c > 0;\n\
                   INSERT INTO t VALUES(1,2,1);\n\
                   INSERT INTO t VALUES(1,2,1) ON CONFLICT(a,b) DO UPDATE SET c=99;\n";
    let (_rows, oracle_err) = python3_oracle(sql_neg);
    assert!(
        oracle_err
            .as_deref()
            .unwrap_or("")
            .contains("ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"),
        "oracle should reject: {oracle_err:?}"
    );

    let db = temp_db("nomatch");
    let _ = fs::remove_file(&db);
    let err = ours(
        &db,
        &[
            "CREATE TABLE t(a, b, c)",
            "CREATE UNIQUE INDEX t_ab ON t(a,b) WHERE c > 0",
            "INSERT INTO t VALUES(1,2,1)",
            "INSERT INTO t VALUES(1,2,1) ON CONFLICT(a,b) DO UPDATE SET c=99",
        ],
    )
    .unwrap_err();
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        err.contains("ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"),
        "unexpected error: {err}"
    );

    // Negative: target WHERE differs from partial index predicate => no match.
    let sql_diff = "CREATE TABLE t(a, b, c);\n\
                    CREATE UNIQUE INDEX t_ab ON t(a,b) WHERE c > 0;\n\
                    INSERT INTO t VALUES(1,2,1);\n\
                    INSERT INTO t VALUES(1,2,1) ON CONFLICT(a,b) WHERE c > 5 DO UPDATE SET c=99;\n";
    let (_rows, oracle_err) = python3_oracle(sql_diff);
    assert!(
        oracle_err
            .as_deref()
            .unwrap_or("")
            .contains("ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"),
        "oracle should reject different WHERE: {oracle_err:?}"
    );

    let db = temp_db("diff");
    let _ = fs::remove_file(&db);
    let err = ours(
        &db,
        &[
            "CREATE TABLE t(a, b, c)",
            "CREATE UNIQUE INDEX t_ab ON t(a,b) WHERE c > 0",
            "INSERT INTO t VALUES(1,2,1)",
            "INSERT INTO t VALUES(1,2,1) ON CONFLICT(a,b) WHERE c > 5 DO UPDATE SET c=99",
        ],
    )
    .unwrap_err();
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        err.contains("ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"),
        "unexpected error: {err}"
    );
}
