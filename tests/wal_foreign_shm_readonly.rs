//! Read-only interop with a WAL database that still has a foreign sqlite3
//! `-shm` file: rusty-sqlite must read the WAL frames without mutating the
//! foreign shared-memory index.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

struct OracleWal {
    child: Child,
}

impl OracleWal {
    fn spawn(db: &Path, sql: &str) -> Self {
        let mut child = Command::new(SQLITE3)
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn reference sqlite3");
        {
            let stdin = child.stdin.as_mut().expect("sqlite3 stdin");
            stdin
                .write_all(sql.as_bytes())
                .expect("write sqlite3 setup");
            stdin
                .write_all(b"\nSELECT '__READY__';\n")
                .expect("write sqlite3 marker");
            stdin.flush().expect("flush sqlite3 stdin");
        }
        let stdout = child.stdout.as_mut().expect("sqlite3 stdout");
        let mut line = String::new();
        let mut reader = BufReader::new(stdout);
        // Wait until setup finished so -wal/-shm exist.
        loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read sqlite3 stdout");
            assert!(n > 0, "sqlite3 exited before ready marker");
            if line.contains("__READY__") {
                break;
            }
        }
        Self { child }
    }
}

impl Drop for OracleWal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-foreign-shm-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    Fixture {
        db: dir.join("test.db"),
        dir,
    }
}

fn wal_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", db.display()))
}

fn shm_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-shm", db.display()))
}

#[test]
fn readonly_open_reads_wal_with_foreign_sqlite3_shm() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }

    let fx = fixture("ro");
    let oracle = OracleWal::spawn(
        &fx.db,
        "PRAGMA journal_mode=WAL;\n\
         PRAGMA wal_autocheckpoint=0;\n\
         CREATE TABLE t(x);\n\
         INSERT INTO t VALUES(1),(2),(3);\n",
    );

    // Ensure the foreign WAL+shm are present (oracle connection still alive).
    for _ in 0..50 {
        if wal_path(&fx.db).exists() && shm_path(&fx.db).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wal_path(&fx.db).exists(), "expected sqlite3 -wal to exist");
    assert!(shm_path(&fx.db).exists(), "expected sqlite3 -shm to exist");

    let shm_before = fs::read(shm_path(&fx.db)).expect("read foreign shm");

    let mut pager = Pager::open(&fx.db).expect("open read-only with foreign shm");
    let results = executor::execute_all(&mut pager, "SELECT x FROM t ORDER BY x;")
        .expect("select from wal db with foreign shm");
    let rows = results
        .iter()
        .flat_map(|r| r.rows.iter())
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>();
    assert_eq!(rows, vec!["1", "2", "3"]);

    let shm_after = fs::read(shm_path(&fx.db)).expect("read foreign shm after");
    assert_eq!(shm_after, shm_before, "foreign -shm must not be modified");

    drop(oracle);
}
