//! Records the compiler that built the engine.
//!
//! `PRAGMA compile_options` reports the compiler in the same shape the
//! reference build does, so the version is captured here instead of being
//! guessed at compile time.

use std::{env, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let version = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.split_whitespace().nth(1).map(str::to_owned));
    let compiler = match version {
        Some(version) => format!("COMPILER=rustc-{version}"),
        None => "COMPILER=rustc".to_owned(),
    };
    println!("cargo:rustc-env=RUSTY_SQLITE_COMPILER={compiler}");
}
