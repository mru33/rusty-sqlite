//! Differential test: GLOB must treat embedded NUL as end-of-string (C string),
//! matching SQLite's behavior and LIKE.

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
    // sqlite3 CLI prints a trailing newline after rows when there is output.
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-glob-nul-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn glob_embedded_nul_matches_oracle() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} not found");
        return;
    }

    let db = setup("glob-nul");
    // Create a real db file through oracle so both sides can open it.
    oracle(&db, "CREATE TABLE init(x);").expect("oracle should create the db");

    let queries = [
        // Text with embedded NUL: GLOB must see only 'a'.
        "SELECT CAST(x'610062' AS TEXT) GLOB 'a';",
        "SELECT CAST(x'610062' AS TEXT) GLOB 'a*';",
        "SELECT CAST(x'610062' AS TEXT) GLOB '*b';",
        "SELECT CAST(x'610062' AS TEXT) GLOB 'a?b';",
        "SELECT CAST(x'610062' AS TEXT) GLOB 'ab';",
        // Pattern with embedded NUL: pattern truncated too.
        "SELECT 'a' GLOB CAST(x'610062' AS TEXT);",
        "SELECT 'ab' GLOB CAST(x'61002a' AS TEXT);",
        // Both sides have embedded NUL.
        "SELECT CAST(x'610062' AS TEXT) GLOB CAST(x'610063' AS TEXT);",
        // NUL-only / leading NUL cases.
        "SELECT CAST(x'0061' AS TEXT) GLOB '';",
        "SELECT CAST(x'0061' AS TEXT) GLOB '*';",
        // Function form delegates to the same implementation.
        "SELECT glob('a', CAST(x'610062' AS TEXT));",
        "SELECT glob(CAST(x'610062' AS TEXT), 'a');",
        // Sanity: normal GLOB still works.
        "SELECT 'Abc' GLOB 'A*';",
        "SELECT 'Abc' GLOB 'a*';",
    ];

    let mut failures = Vec::new();
    for query in queries {
        let o = oracle(&db, query);
        let r = ours(&db, query);
        match (&o, &r) {
            (Ok(o), Ok(r)) if o == r => {}
            (Err(_), Err(_)) => {}
            _ => failures.push(format!(
                "query: {query}\n  oracle: {o:?}\n  ours:   {r:?}"
            )),
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}
