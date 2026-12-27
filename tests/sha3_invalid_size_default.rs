//! SHA-3 invalid-size handling, differential against the reference SQLite CLI.
//!
//! Oracle's `sha3_agg()` treats any size that is not 224/384/512 as 256.
//! The raw SHA-3 primitive must normalize the same way, otherwise callers that
//! forward a user-supplied size (like `.sha3sum` parsing edge cases) would
//! produce a hash with the wrong rate/digest instead of the oracle's 256-bit
//! result.

use std::{
    path::Path,
    process::{Command, Stdio},
};

#[path = "../src/cli/sha3.rs"]
mod sha3;

use sha3::Sha3;

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_stdout(sql: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-sha3-size-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("ref.db");
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg(sql)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run sqlite3");
    let _ = std::fs::remove_file(&db);
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn digest(bits: usize, data: &[u8]) -> String {
    let mut hash = Sha3::new(bits);
    hash.update(data);
    hex(&hash.finalize())
}

#[test]
fn invalid_sha3_size_defaults_to_256_like_oracle() {
    if !oracle_available() {
        eprintln!("skipping: oracle sqlite3 not found");
        return;
    }

    // Oracle anchor: sha3_agg treats non-224/384/512 sizes as 256.
    let oracle_default = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v))) from t;",
    );
    let oracle_size0 = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v,0))) from t;",
    );
    let oracle_size128 = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v,128))) from t;",
    );
    let oracle_size256 = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v,256))) from t;",
    );
    assert_eq!(oracle_default, oracle_size256, "oracle sanity");
    assert_eq!(oracle_size0, oracle_size256, "oracle sanity");
    assert_eq!(oracle_size128, oracle_size256, "oracle sanity");

    // The raw primitive must pick the same 256-bit variant for invalid sizes.
    let d256 = digest(256, b"abc");
    assert_eq!(digest(0, b"abc"), d256, "size 0 should default to 256");
    assert_eq!(digest(1, b"abc"), d256, "size 1 should default to 256");
    assert_eq!(digest(128, b"abc"), d256, "size 128 should default to 256");
    assert_eq!(digest(999, b"abc"), d256, "size 999 should default to 256");

    // Valid non-256 sizes must remain intact.
    let oracle_224 = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v,224))) from t;",
    );
    let oracle_384 = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v,384))) from t;",
    );
    let oracle_512 = sqlite3_stdout(
        "create table t(v); insert into t values('abc'); \
         select lower(hex(sha3_agg(v,512))) from t;",
    );
    // Ensure oracle distinguishes these (test is meaningful).
    assert_ne!(oracle_224, oracle_size256);
    assert_ne!(oracle_384, oracle_size256);
    assert_ne!(oracle_512, oracle_size256);

    // Raw primitive valid sizes still produce the expected SHA-3 digests.
    assert_eq!(digest(224, b"abc"), "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf");
    assert_eq!(digest(256, b"abc"), "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532");
}
