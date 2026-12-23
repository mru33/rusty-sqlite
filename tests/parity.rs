//! Exercises the parity tooling in `scripts/`.
//!
//! `scripts/oracle-caps.sh` snapshots the reference oracle's capability lists
//! and `scripts/parity.sh` diffs an engine against that snapshot. The test runs
//! both for real: once with the oracle as the engine (an exact match) and once
//! with a silent engine (every area must report gaps).

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const SQLITE3: &str = "no rust/sqlite3";
const AREAS: [&str; 5] = [
    "compile_options",
    "function_list",
    "module_list",
    "pragma_list",
    "collation_list",
];

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn oracle_available() -> bool {
    root().join(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-parity-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(script: &str, args: &[&str]) -> Output {
    Command::new("bash")
        .arg(script)
        .args(args)
        .current_dir(root())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {script}: {error}"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn oracle_snapshot_and_dashboard_agree() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("dashboard");
    let caps = dir.join("caps");
    let out = dir.join("out");
    let caps_arg = caps.to_str().unwrap();
    let out_arg = out.to_str().unwrap();

    let snapshot = run("scripts/oracle-caps.sh", &[caps_arg]);
    assert!(
        snapshot.status.success(),
        "oracle-caps.sh failed:\n{}",
        text(&snapshot.stderr)
    );

    // Each snapshot is non-empty and contains a name we know the oracle has.
    for (area, needle) in [
        ("compile_options", "ENABLE_FTS5"),
        ("function_list", "abs"),
        ("module_list", "fts5"),
        ("pragma_list", "table_info"),
        ("collation_list", "BINARY"),
    ] {
        let body = fs::read_to_string(caps.join(format!("{area}.txt"))).unwrap();
        assert!(!body.trim().is_empty(), "{area}.txt is empty");
        assert!(
            body.lines().any(|line| line == needle),
            "{area}.txt does not contain {needle:?}"
        );
    }

    // With the oracle on both sides every area is an exact match.
    let parity = run(
        "scripts/parity.sh",
        &[
            "--caps", caps_arg, "--ours", SQLITE3, "--out", out_arg, "--strict",
        ],
    );
    let stdout = text(&parity.stdout);
    assert!(
        parity.status.success(),
        "parity.sh --strict should pass for the oracle:\nstdout:\n{stdout}\nstderr:\n{}",
        text(&parity.stderr)
    );
    for area in AREAS {
        assert!(stdout.contains(area), "dashboard omits {area}:\n{stdout}");
    }

    // A silent engine matches nothing, so --strict must fail and the gap
    // lists must be populated.
    let parity = run(
        "scripts/parity.sh",
        &[
            "--caps",
            caps_arg,
            "--ours",
            "/bin/true",
            "--out",
            out_arg,
            "--strict",
        ],
    );
    assert!(
        !parity.status.success(),
        "parity.sh --strict should fail for an empty engine"
    );
    let stdout = text(&parity.stdout);
    assert!(stdout.contains("missing"), "no gaps reported:\n{stdout}");
    for area in AREAS {
        let missing = fs::read_to_string(out.join(format!("missing-{area}.txt"))).unwrap();
        assert!(!missing.trim().is_empty(), "missing-{area}.txt is empty");
    }

    let _ = fs::remove_dir_all(&dir);
}
