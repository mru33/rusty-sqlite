//! Differential test: `fsdir()` level bounds must not treat TEXT/BLOB as numeric
//! level filters. Oracle consumes the constraint but applies SQL comparison
//! semantics, so `level = '1'` must not match integer level 1.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn ours_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rusty-sqlite"))
}

fn run(bin: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(bin)
        .args([":memory:", sql])
        .output()
        .expect("failed to run binary");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("output is not UTF-8"))
    } else {
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        let out = String::from_utf8_lossy(&output.stdout).into_owned();
        Err(format!("{err}{out}"))
    }
}

fn setup() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-fsdir-level-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("a.txt"), "hello\n").unwrap();
    fs::write(dir.join("sub").join("b.txt"), "world\n").unwrap();
    dir
}

fn cleanup(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

fn assert_query_matches(dir: &Path, sql: &str) {
    let ours = ours_bin();
    let oracle = run(Path::new(SQLITE3), sql);
    let mine = run(&ours, sql);
    match (&oracle, &mine) {
        (Ok(expected), Ok(actual)) => assert_eq!(
            actual.trim_end(),
            expected.trim_end(),
            "fsdir level bound mismatch for {sql}\n  dir: {}\n  oracle: {expected:?}\n  ours:   {actual:?}",
            dir.display()
        ),
        (Err(expected_err), Err(actual_err)) => {
            assert!(
                !actual_err.trim().is_empty(),
                "our engine failed silently for {sql} (oracle error: {expected_err})"
            );
        }
        (Ok(expected), Err(actual_err)) => {
            panic!("oracle accepted but our engine rejected {sql}\n  oracle: {expected:?}\n  ours error: {actual_err}");
        }
        (Err(expected_err), Ok(actual)) => {
            panic!("oracle rejected but our engine accepted {sql}\n  oracle error: {expected_err}\n  ours: {actual:?}");
        }
    }
}

#[test]
fn fsdir_level_text_and_null_bounds_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = setup();
    let root = dir.display();

    let queries = [
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = '1' ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = '2' ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = 'abc' ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level < '2' ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level <= '1' ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = NULL ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level < NULL ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = 0 ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = 1.0 ORDER BY name;"),
        format!("SELECT name, level FROM fsdir('{root}') WHERE level = 1.9 ORDER BY name;"),
    ];

    for sql in &queries {
        assert_query_matches(&dir, sql);
    }

    cleanup(&dir);
}
