//! Exercises the parity tooling in `scripts/`.
//!
//! `scripts/oracle-caps.sh` snapshots the reference oracle's capability lists
//! and `scripts/parity.sh` diffs an engine against that snapshot. The test runs
//! both for real: once with the oracle as the engine (an exact match) and once
//! with a silent engine (every area must report gaps). The C API area is
//! measured from the FFI crate source, so it is checked separately and skipped
//! when no `sqlite3.h` is available.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const SQLITE3: &str = "no rust/sqlite3";
const AREAS: [&str; 7] = [
    "compile_options",
    "function_list",
    "module_list",
    "pragma_list",
    "collation_list",
    "dot_commands",
    "output_modes",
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
        ("dot_commands", "tables"),
        ("output_modes", "json"),
        ("c_api", "sqlite3_open"),
    ] {
        let path = caps.join(format!("{area}.txt"));
        if !path.exists() {
            eprintln!("skipping {area}: no sqlite3.h for the C API snapshot");
            continue;
        }
        let body = fs::read_to_string(path).unwrap();
        assert!(!body.trim().is_empty(), "{area}.txt is empty");
        assert!(
            body.lines().any(|line| line == needle),
            "{area}.txt does not contain {needle:?}"
        );
    }

    // With the oracle on both sides every area is an exact match. The C API
    // area measures our FFI crate, not the oracle, so leave it out here.
    let parity = run(
        "scripts/parity.sh",
        &[
            "--caps", caps_arg, "--ours", SQLITE3, "--out", out_arg, "--skip", "c_api", "--strict",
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
    assert!(
        stdout.contains("weighted parity: 100.0%"),
        "dashboard omits or miscalculates the weighted total:\n{stdout}"
    );

    // A silent engine matches nothing, so --strict must fail and the gap
    // lists must be populated. (The binary does not answer any CLI probe,
    // which the dashboard treats as zero dot-command/mode coverage.)
    let parity = run(
        "scripts/parity.sh",
        &[
            "--caps",
            caps_arg,
            "--ours",
            "/bin/true",
            "--out",
            out_arg,
            "--skip",
            "c_api",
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

#[test]
fn c_api_area_measures_the_ffi_crate_and_skips_without_a_header() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("c-api");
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
    if !caps.join("c_api.txt").exists() {
        eprintln!("skipping: no sqlite3.h next to the oracle");
        let _ = fs::remove_dir_all(&dir);
        return;
    }

    let parity = run(
        "scripts/parity.sh",
        &[
            "--caps",
            caps_arg,
            "--ours",
            SQLITE3,
            "--out",
            out_arg,
            "--ffi-src",
            "crates/rusty-sqlite-ffi/src",
        ],
    );
    let stdout = text(&parity.stdout);
    assert!(parity.status.success(), "parity.sh failed:\n{stdout}");
    let line = stdout
        .lines()
        .find(|line| line.starts_with("c_api"))
        .unwrap_or_else(|| panic!("dashboard omits c_api:\n{stdout}"));
    let matched: u32 = line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    assert!(matched > 0, "no C API functions matched:\n{line}");

    // Without a header the snapshot drops the area and the dashboard skips it.
    let missing_header = dir.join("no-header");
    fs::create_dir_all(&missing_header).unwrap();
    let snapshot = Command::new("bash")
        .arg("scripts/oracle-caps.sh")
        .arg(missing_header.to_str().unwrap())
        .env("SQLITE3_H", dir.join("does-not-exist.h"))
        .current_dir(root())
        .output()
        .unwrap();
    assert!(snapshot.status.success());
    assert!(!missing_header.join("c_api.txt").exists());

    // The dashboard drops c_api when the snapshot has no C API list.
    let parity = run(
        "scripts/parity.sh",
        &[
            "--caps",
            missing_header.to_str().unwrap(),
            "--ours",
            SQLITE3,
            "--out",
            out_arg,
            "--strict",
        ],
    );
    let stdout = text(&parity.stdout);
    assert!(
        parity.status.success(),
        "parity.sh --strict should pass without c_api:\nstdout:\n{stdout}\nstderr:\n{}",
        text(&parity.stderr)
    );
    assert!(
        !stdout.lines().any(|line| line.starts_with("c_api")),
        "dashboard should skip c_api without a header:\n{stdout}"
    );
    assert!(
        stdout.contains("weighted parity: 100.0%"),
        "dashboard weighted total is wrong without c_api:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}
