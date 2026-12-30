//! Differential test: b-tree splits/rebalances must account for SQLite's
//! 4-byte minimum cell footprint when cells are tiny.

use std::fmt::Write as _;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::{pager::Pager, record::Value}};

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
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn our_exec(db: &Path, sql: &str) {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

fn our_query(db: &Path, sql: &str) -> Vec<String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-tiny-cell-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn integrity(db: &Path) {
    assert_eq!(sqlite3(db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(our_query(db, "PRAGMA integrity_check"), vec!["ok"]);
}

#[test]
fn tiny_row_inserts_and_deletes_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("roundtrip");
    let db = dir.join("tiny.db");

    sqlite3(&db, "PRAGMA page_size=512; CREATE TABLE t(id INTEGER PRIMARY KEY, v);");
    // Tiny payloads (single-byte integer value encoded by record layer) create
    // cells whose raw size is below SQLite's 4-byte minimum cell footprint.
    let mut insert = String::from("BEGIN;");
    for id in 1..=400 {
        insert.write_fmt(format_args!("INSERT INTO t VALUES({id}, 1);")).expect("write to String cannot fail");
    }
    insert.push_str("COMMIT;");
    our_exec(&db, &insert);

    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "400");
    assert_eq!(our_query(&db, "SELECT count(*) FROM t"), vec!["400"]);
    assert_eq!(
        sqlite3(&db, "SELECT id FROM t WHERE id IN (1,2,199,200,399,400) ORDER BY id;").trim(),
        our_query(&db, "SELECT id FROM t WHERE id IN (1,2,199,200,399,400) ORDER BY id").join("\n")
    );

    // Deletes exercise the underfull/merge-rebalance path on tiny cells.
    let mut delete = String::from("BEGIN;");
    for id in (1..=400).step_by(2) {
        delete.write_fmt(format_args!("DELETE FROM t WHERE id = {id};")).expect("write to String cannot fail");
    }
    delete.push_str("COMMIT;");
    our_exec(&db, &delete);

    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "200");
    assert_eq!(our_query(&db, "SELECT count(*) FROM t"), vec!["200"]);
    assert_eq!(
        sqlite3(&db, "SELECT sum(id) FROM t;").trim(),
        our_query(&db, "SELECT sum(id) FROM t").join("")
    );

    // Reinsert into the gaps to exercise splits again after rebalancing.
    let mut refill = String::from("BEGIN;");
    for id in (1..=400).step_by(2) {
        refill.write_fmt(format_args!("INSERT INTO t VALUES({id}, 2);")).expect("write to String cannot fail");
    }
    refill.push_str("COMMIT;");
    our_exec(&db, &refill);

    integrity(&db);
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "400");
    assert_eq!(
        sqlite3(&db, "SELECT count(*) FROM t WHERE v = 2;").trim(),
        our_query(&db, "SELECT count(*) FROM t WHERE v = 2").join("")
    );
    assert_eq!(
        sqlite3(&db, "SELECT min(id), max(id), sum(id) FROM t;").trim(),
        our_query(&db, "SELECT min(id), max(id), sum(id) FROM t").join("")
    );

    fs::remove_dir_all(&dir).unwrap();
}
