//! Differential test: joins where the right side is a composite (parenthesized)
//! join source must preserve all right-side tables/columns for USING resolution,
//! row metadata, and NULL extension.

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

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn ours(db: &Path, sql: &str) -> rusty_sqlite::Result<String> {
    let mut pager = Pager::open(db)?;
    let result = executor::execute(&mut pager, sql)?;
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
        "rusty-sqlite-join-nested-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("nested.db");
    let _ = fs::remove_file(&db);
    db
}

#[test]
fn nested_right_join_source_matches_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("basic");
    sqlite3(
        &db,
        "CREATE TABLE a(id INTEGER, x TEXT);
         CREATE TABLE b(id INTEGER, x TEXT, y TEXT);
         CREATE TABLE c(id INTEGER, y TEXT, z TEXT);
         INSERT INTO a VALUES(1,'p'),(2,'q');
         INSERT INTO b VALUES(10,'p','y1'),(11,'r','y2');
         INSERT INTO c VALUES(100,'y1','z1'),(101,'y3','z2');
         CREATE TABLE a2(id INTEGER, z TEXT);
         CREATE TABLE b2(id INTEGER, y TEXT);
         CREATE TABLE c2(id INTEGER, y TEXT, z TEXT);
         INSERT INTO a2 VALUES(1,'z1'),(2,'z9');
         INSERT INTO b2 VALUES(10,'y1'),(11,'y2');
         INSERT INTO c2 VALUES(100,'y1','z1'),(101,'y2','z2');",
    );

    let queries = [
        // ON against a composite right side; unmatched left row must NULL-extend
        // both b and c.
        "SELECT a.id, b.id, c.id, c.z FROM a LEFT JOIN (b JOIN c ON c.id = 100) ON a.x = b.x ORDER BY a.id, b.id, c.id",
        "SELECT a.id, b.id, c.id, c.z FROM a LEFT JOIN (b JOIN c USING(y)) ON a.x = b.x ORDER BY a.id, b.id, c.id",
        "SELECT a.id, b.id, c.id FROM a INNER JOIN (b LEFT JOIN c ON b.x = c.y) ON a.x = b.x ORDER BY a.id, b.id, c.id",
        // Outer USING must resolve against a column in the second table of the
        // composite right side, and NULL extension must cover the whole source.
        "SELECT a.id, b.id, c.id, z FROM a LEFT JOIN (b JOIN c USING(y)) USING(x) ORDER BY a.id, b.id, c.id",
        "SELECT a2.id, b2.id, c2.id FROM a2 LEFT JOIN (b2 JOIN c2 USING(y)) USING(z) ORDER BY a2.id, b2.id, c2.id",
        // NATURAL against a composite right side.
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN (b NATURAL JOIN c) ON a.x = b.x ORDER BY a.id, b.id, c.id",
    ];

    let mut failures = Vec::new();
    for query in queries {
        let expected = sqlite3(&db, query);
        let actual = match ours(&db, query) {
            Ok(actual) => actual,
            Err(err) => {
                failures.push(format!("query: {query}\n  ours errored: {err}"));
                continue;
            }
        };
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "differential mismatches:\n{}",
        failures.join("\n\n")
    );
}
