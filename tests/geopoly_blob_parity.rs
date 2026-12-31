//! Differential geopoly blob/json parity cases against the reference SQLite.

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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-geo-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    let out = Command::new(SQLITE3).arg(&db).arg("CREATE TABLE t(x); DROP TABLE t;").output().unwrap();
    assert!(out.status.success(), "setup failed: {}", String::from_utf8_lossy(&out.stderr));
    db
}

fn write_blob(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-geo-{}-{}", std::process::id(), name));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn geopoly_blob_json_parity() {
    rusty_sqlite::set_host_functions_enabled(true);
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found at {SQLITE3}");
        return;
    }
    // triangle with -0.0 coordinate in LE blob
    let mut tri_neg0 = vec![1u8, 0, 0, 3];
    tri_neg0.extend_from_slice(&(-0.0f32).to_le_bytes());
    tri_neg0.extend_from_slice(&(0.0f32).to_le_bytes());
    tri_neg0.extend_from_slice(&(1.0f32).to_le_bytes());
    tri_neg0.extend_from_slice(&(0.0f32).to_le_bytes());
    tri_neg0.extend_from_slice(&(0.0f32).to_le_bytes());
    tri_neg0.extend_from_slice(&(1.0f32).to_le_bytes());
    let p = write_blob("tri_neg0.bin", &tri_neg0);
    let p_str = p.to_string_lossy();

    let queries = vec![
        format!("SELECT geopoly_json(readfile('{p_str}'))"),
        format!("SELECT geopoly_svg(readfile('{p_str}'))"),
        format!("SELECT geopoly_area(readfile('{p_str}'))"),
        // big-endian blob (flag 0)
        // build via hex literal in SQL isn't convenient; use readfile of prepared blob
    ];

    // also create BE blob
    let mut tri_be = vec![0u8, 0, 0, 3];
    tri_be.extend_from_slice(&(0.0f32).to_be_bytes());
    tri_be.extend_from_slice(&(0.0f32).to_be_bytes());
    tri_be.extend_from_slice(&(1.0f32).to_be_bytes());
    tri_be.extend_from_slice(&(0.0f32).to_be_bytes());
    tri_be.extend_from_slice(&(0.0f32).to_be_bytes());
    tri_be.extend_from_slice(&(1.0f32).to_be_bytes());
    let pbe = write_blob("tri_be.bin", &tri_be);
    let pbe_str = pbe.to_string_lossy();

    let mut all_queries = queries;
    all_queries.push(format!("SELECT geopoly_json(readfile('{pbe_str}'))"));
    all_queries.push(format!("SELECT geopoly_area(readfile('{pbe_str}'))"));
    all_queries.push(format!("SELECT geopoly_blob(readfile('{pbe_str}')) = geopoly_blob('[[0,0],[1,0],[0,1],[0,0]]')"));

    let db_ours = setup("blob-ours");
    let db_oracle = setup("blob-oracle");
    for (i, sql) in all_queries.iter().enumerate() {
        let o = oracle(&db_oracle, sql);
        let m = ours(&db_ours, sql);
        match (&o, &m) {
            (Err(_), Err(_)) => {}
            (Ok(oe), Ok(me)) => assert_eq!(oe.trim_end(), me.trim_end(), "mismatch for query {i}: {sql}"),
            _ => panic!("error mismatch for query {i}: {sql}\noracle={o:?}\nours={m:?}"),
        }
    }
}
