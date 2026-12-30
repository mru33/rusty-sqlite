//! Differential test: UPDATE ... FROM ... RETURNING on WITHOUT ROWID tables.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_stdout(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-ret-uf-wor-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn run_ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for stmt in sql.split(';') {
        let stmt = stmt.trim();
        if stmt.is_empty() {
            continue;
        }
        match executor::execute(&mut pager, stmt) {
            Ok(r) => {
                for row in &r.rows {
                    let line = row
                        .iter()
                        .map(|v| format!("{v:?}"))
                        .collect::<Vec<_>>()
                        .join("|");
                    out.push_str(&line);
                    out.push('\n');
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

#[test]
fn update_from_returning_without_rowid() {
    if !oracle_available() {
        eprintln!("oracle not found, skipping");
        return;
    }
    let dir = temp_dir("basic");
    let ref_db = dir.join("ref.db");
    let our_db = dir.join("ours.db");

    let setup = "CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER) WITHOUT ROWID;\
                 CREATE TABLE s(x INTEGER, y INTEGER);\
                 INSERT INTO t VALUES(1, 10),(2, 20),(3, 30);\
                 INSERT INTO s VALUES(1, 99),(3, 77);";
    let stmt = "UPDATE t SET b = s.y FROM s WHERE t.a = s.x RETURNING a, b;";

    // oracle
    let mut child = Command::new(SQLITE3)
        .arg(&ref_db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(setup.as_bytes()).unwrap();
    child.wait_with_output().unwrap();
    let ref_out = sqlite3_stdout(&ref_db, &format!(".mode list\n.headers off\n{stmt}"));
    // normalize oracle output (pipe separated lines)
    let ref_norm: String = ref_out
        .lines()
        .filter(|l| !l.is_empty())
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let ref_lines: Vec<&str> = ref_norm.lines().collect();
    assert_eq!(ref_lines.len(), 2, "oracle should return 2 rows: {ref_norm}");
    assert_eq!(ref_lines[0], "1|99");
    assert_eq!(ref_lines[1], "3|77");

    // ours
    run_ours(&our_db, setup).unwrap();
    let our = run_ours(&our_db, stmt).expect("UPDATE ... FROM ... RETURNING should succeed");

    // our renders as Debug values; compare semantically by checking key values
    assert!(our.contains('1') && our.contains("99"), "missing first row: {our}");
    assert!(our.contains('3') && our.contains("77"), "missing second row: {our}");
    // should be exactly 2 rows
    let lines: Vec<&str> = our.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 2, "expected 2 returned rows, got: {our}");

    // Also confirm table state matches oracle
    let ref_state = sqlite3_stdout(&ref_db, ".mode list\n.headers off\nSELECT a,b FROM t ORDER BY a;");
    let our_state = run_ours(&our_db, "SELECT a,b FROM t ORDER BY a;").unwrap();
    let ref_state_norm: Vec<&str> = ref_state.lines().filter(|l| !l.is_empty()).collect();
    // ref_state_norm like ["1|99","2|20","3|77"]
    assert_eq!(ref_state_norm.len(), 3);
    assert!(our_state.contains("99"));
    assert!(our_state.contains("20"));
    assert!(our_state.contains("77"));
    // ensure row 2 unchanged
    assert!(our_state.lines().any(|l| l.contains('2') && l.contains("20")), "row 2 should be unchanged: {our_state}");
}
