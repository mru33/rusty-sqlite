//! Library identity and compile options.
//!
//! The version string is the SQLite release this ABI targets (the pinned
//! oracle, 3.55.0), not a claim that every SQLite feature is implemented.
//! Compile options are not exposed by the engine, so the option list is empty.

use core::ffi::{c_char, c_int};

/// The SQLite-compatible version string (`sqlite3_libversion`).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_libversion() -> *const c_char {
    c"3.55.0".as_ptr()
}

/// The version as a number, `major*1_000_000 + minor*1_000 + patch`
/// (`sqlite3_libversion_number`).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_libversion_number() -> c_int {
    3_055_000
}

/// The source identifier (`sqlite3_sourceid`); a stable placeholder.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_sourceid() -> *const c_char {
    c"rusty-sqlite-ffi".as_ptr()
}

/// Whether a compile-time option is enabled (`sqlite3_compileoption_used`).
///
/// The engine does not publish a compile-option list, so this returns 0.
///
/// # Safety
///
/// `name` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_compileoption_used(_name: *const c_char) -> c_int {
    0
}

/// The `n`-th compile-time option (`sqlite3_compileoption_get`), or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_compileoption_get(_n: c_int) -> *const c_char {
    core::ptr::null()
}
