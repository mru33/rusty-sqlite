//! A zeroed/corrupt WAL -shm must not be mistaken for a live foreign index.

use std::{fs, path::Path, process::Command};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> String {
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

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-wal-corrupt-shm-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn render(results: &[executor::QueryResult]) -> String {
    let mut lines = Vec::new();
    for result in results {
        for row in &result.rows {
            lines.push(
                row.iter()
                    .map(rusty_sqlite::storage::record::Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
    }
    let mut rendered = lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    rendered
}

fn run(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|err| err.to_string())
}

/// Create a WAL db (kept as -wal, no checkpoint) and a copy whose -shm is zeroed.
fn make_zeroed_shm_copy(db: &Path) {
    let status = Command::new("python3")
        .arg("-c")
        .arg(format!(
            r#"
import sqlite3, shutil, os
db = r"{db}"
for p in [db, db+"-wal", db+"-shm"]:
    try: os.remove(p)
    except: pass
c = sqlite3.connect(db)
c.execute("PRAGMA journal_mode=WAL")
c.execute("PRAGMA wal_autocheckpoint=0")
c.execute("CREATE TABLE t(x)")
c.execute("INSERT INTO t VALUES(1)")
c.commit()
# snapshot while the connection is open so the WAL is not checkpointed
shutil.copy(db, db+".copy")
shutil.copy(db+"-wal", db+".copy-wal")
open(db+".copy-shm", "wb").write(b"\x00" * 32768)
c.close()
"#,
            db = db.display()
        ))
        .status()
        .expect("python3 failed to run");
    assert!(status.success(), "python3 failed to create WAL fixture");
}

#[test]
fn zeroed_shm_is_recovered_not_refused() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("zeroed");
    let db = dir.join("t.db");
    make_zeroed_shm_copy(&db);

    let broken = dir.join("t.db.copy");
    // Oracle recovers a zeroed -shm from the WAL and continues.
    let oracle_out = oracle(&broken, "INSERT INTO t VALUES(2); SELECT count(*) FROM t;");
    assert_eq!(oracle_out.trim(), "2");

    // Fresh broken copy for our engine.
    make_zeroed_shm_copy(&db);
    let broken = dir.join("t.db.copy");
    let ours = run(&broken, "INSERT INTO t VALUES(2); SELECT count(*) FROM t;")
        .expect("our engine should recover a zeroed shm");
    assert_eq!(ours.trim(), "2");

    fs::remove_dir_all(&dir).unwrap();
}
