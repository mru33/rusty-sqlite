//! Differential test: INSERT ... SELECT width is validated against the
//! non-generated columns of a WITHOUT ROWID table, even when the SELECT
//! produces no rows (SQLite checks column count at prepare/execute time).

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
    let mut out = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-gencol-worowid-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

#[test]
fn without_rowid_generated_column_insert_select_width_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} not found");
        return;
    }

    let base = setup("width");
    oracle(
        &base,
        "CREATE TABLE t(a INT, b AS (a + 1), c INT AS (a * 2) STORED, PRIMARY KEY(a)) WITHOUT ROWID;",
    )
    .expect("oracle should create the schema");

    let queries = [
        // Too many source columns, even though the SELECT yields no rows.
        "INSERT INTO t SELECT 1, 2 WHERE 0;",
        // Too many source columns (3 for 1 non-generated), empty SELECT.
        "INSERT INTO t SELECT 1, 2, 3 WHERE 0;",
        // Too many source columns when the SELECT does yield rows.
        "INSERT INTO t SELECT 1, 2;",
        // Named-column form: width mismatch is reported against the name list.
        "INSERT INTO t(a) SELECT 1, 2 WHERE 0;",
        // Correct width (only the non-generated column) works.
        "INSERT INTO t SELECT 7;",
        "SELECT a, b, c FROM t;",
    ];

    let mut failures = Vec::new();
    for query in queries {
        let odb = base.with_extension("oracle");
        let rdb = base.with_extension("rusty");
        fs::copy(&base, &odb).unwrap();
        fs::copy(&base, &rdb).unwrap();
        let o = oracle(&odb, query);
        let r = ours(&rdb, query);
        let _ = fs::remove_file(&odb);
        let _ = fs::remove_file(&rdb);
        match (&o, &r) {
            (Ok(o), Ok(r)) if o == r => {}
            (Err(_), Err(_)) => {}
            _ => failures.push(format!("query: {query}\n  oracle: {o:?}\n  ours:   {r:?}")),
        }
    }

    // Also confirm the successful insert is visible after the fact on a shared copy.
    let odb2 = base.with_extension("oracle2");
    let rdb2 = base.with_extension("rusty2");
    fs::copy(&base, &odb2).unwrap();
    fs::copy(&base, &rdb2).unwrap();
    let setup_q = "INSERT INTO t SELECT 7;";
    let check_q = "SELECT a, b, c FROM t;";
    let _ = oracle(&odb2, setup_q);
    let _ = ours(&rdb2, setup_q);
    let o = oracle(&odb2, check_q);
    let r = ours(&rdb2, check_q);
    let _ = fs::remove_file(&odb2);
    let _ = fs::remove_file(&rdb2);
    match (&o, &r) {
        (Ok(o), Ok(r)) if o == r => {}
        (Err(_), Err(_)) => {}
        _ => failures.push(format!(
            "query: {setup_q} then {check_q}\n  oracle: {o:?}\n  ours:   {r:?}"
        )),
    }

    let _ = fs::remove_dir_all(base.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}
