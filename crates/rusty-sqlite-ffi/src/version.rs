//! Library identity and compile options.
//!
//! The version string is the SQLite release this ABI targets (the pinned
//! oracle, 3.55.0), not a claim that every SQLite feature is implemented.
//! The compile options are the ones the engine itself reports: they come
//! from [`rusty_sqlite::compile_options`], so the C entry points and
//! `PRAGMA compile_options` always agree.

use core::ffi::{c_char, c_int};
use std::ffi::{CStr, CString};
use std::sync::OnceLock;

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
/// The name may carry a `SQLITE_` prefix and it matches an option whose
/// name starts with it, like the reference implementation.
///
/// # Safety
///
/// `name` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_compileoption_used(name: *const c_char) -> c_int {
    if name.is_null() {
        return 0;
    }
    // SAFETY: the caller guarantees a valid NUL-terminated string.
    let text = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    i32::from(rusty_sqlite::compile_options::used(&text))
}

/// The `n`-th compile-time option (`sqlite3_compileoption_get`), or NULL.
///
/// The returned pointer stays valid for the lifetime of the process.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_compileoption_get(n: c_int) -> *const c_char {
    let Some(index) = usize::try_from(n).ok() else {
        return core::ptr::null();
    };
    if rusty_sqlite::compile_options::get(index).is_none() {
        return core::ptr::null();
    }
    options()[index].as_ptr()
}

/// The compile options as NUL-terminated strings.
///
/// The table is built once and kept for the lifetime of the process, so the
/// pointers handed out by [`sqlite3_compileoption_get`] stay valid.
fn options() -> &'static [CString] {
    static OPTIONS: OnceLock<Vec<CString>> = OnceLock::new();
    OPTIONS.get_or_init(|| {
        rusty_sqlite::compile_options::COMPILE_OPTIONS
            .iter()
            .map(|option| CString::new(*option).unwrap_or_default())
            .collect()
    })
}
