//! Opaque filename objects and URI parameter access.
//!
//! SQLite represents a database filename as one allocation holding the
//! database, journal and WAL names back to back. This crate keeps the
//! components in a process-wide registry keyed by the address of the
//! database name it hands out, which gives the same observable contract:
//! [`sqlite3_create_filename`] builds an object, the `sqlite3_filename_*`
//! accessors read its parts, and [`sqlite3_free_filename`] destroys it.
//!
//! [`sqlite3_uri_parameter`] and friends parse `key=value` parameters from a
//! `?`-query in the filename, which is exactly how SQLite stores URI
//! parameters in the filename string.

use core::ffi::{c_char, c_int};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    sync::Mutex,
};

/// One filename object.
struct FilenameParts {
    database: CString,
    journal: CString,
    wal: CString,
}

/// Filename objects by the address of their database name.
static FILENAMES: std::sync::LazyLock<Mutex<HashMap<usize, FilenameParts>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Copies a C string, or returns `None` for NULL.
///
/// # Safety
///
/// `text` must be NULL or a valid NUL-terminated string.
unsafe fn optional_string(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: text is a valid NUL-terminated string per the caller contract.
    Some(
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// Builds a filename object (`sqlite3_create_filename`).
///
/// The returned string is the database name; the journal and WAL names
/// default to `<database>-journal` and `<database>-wal` when NULL. The
/// `parameter_count` strings in `parameters` (each `key=value`) become the
/// object's URI parameters. Free the result with
/// [`sqlite3_free_filename`]; returns NULL when `database` is NULL.
///
/// # Safety
///
/// Every string argument must be NULL or NUL-terminated, and `parameters`
/// must hold `parameter_count` valid string pointers when not NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_filename(
    database: *const c_char,
    journal: *const c_char,
    wal: *const c_char,
    parameter_count: c_int,
    parameters: *mut *const c_char,
) -> *mut c_char {
    // SAFETY: the string arguments follow the caller contract.
    let Some(database) = (unsafe { optional_string(database) }) else {
        return core::ptr::null_mut();
    };
    // SAFETY: as above.
    let journal =
        unsafe { optional_string(journal) }.unwrap_or_else(|| format!("{database}-journal"));
    // SAFETY: as above.
    let wal = unsafe { optional_string(wal) }.unwrap_or_else(|| format!("{database}-wal"));

    // The parameters become the URI query of the database name, which is
    // where the `sqlite3_uri_*` accessors look for them.
    let mut query = String::new();
    if !parameters.is_null() {
        for index in 0..parameter_count.max(0) {
            // SAFETY: parameters holds parameter_count pointers per contract.
            let pointer = unsafe { *parameters.add(index as usize) };
            // SAFETY: each entry is NULL or NUL-terminated.
            let Some(text) = (unsafe { optional_string(pointer) }) else {
                continue;
            };
            let separator = if query.is_empty() {
                if database.contains('?') { '&' } else { '?' }
            } else {
                '&'
            };
            query.push(separator);
            query.push_str(&text);
        }
    }

    let entry = FilenameParts {
        database: cstring(format!("{database}{query}")),
        journal: cstring(journal),
        wal: cstring(wal),
    };
    let address = entry.database.as_ptr() as usize;
    FILENAMES.lock().unwrap().insert(address, entry);
    address as *mut c_char
}

/// Destroys a filename object (`sqlite3_free_filename`).
///
/// A NULL pointer or one that was not returned by
/// [`sqlite3_create_filename`] (or `sqlite3_db_filename`) is ignored.
///
/// # Safety
///
/// `filename` must be NULL or a live filename object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free_filename(filename: *const c_char) {
    if filename.is_null() {
        return;
    }
    FILENAMES.lock().unwrap().remove(&(filename as usize));
}

/// The database file name of a filename object (`sqlite3_filename_database`).
///
/// For a pointer that is not a filename object the pointer itself is
/// returned, matching SQLite's layout where the database name comes first.
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_filename_database(filename: *const c_char) -> *const c_char {
    if filename.is_null() {
        return core::ptr::null();
    }
    let registry = FILENAMES.lock().unwrap();
    match registry.get(&(filename as usize)) {
        Some(parts) => parts.database.as_ptr(),
        None => filename,
    }
}

/// The rollback journal name of a filename object
/// (`sqlite3_filename_journal`).
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_filename_journal(filename: *const c_char) -> *const c_char {
    if filename.is_null() {
        return core::ptr::null();
    }
    let registry = FILENAMES.lock().unwrap();
    match registry.get(&(filename as usize)) {
        Some(parts) => parts.journal.as_ptr(),
        None => filename,
    }
}

/// The write-ahead log name of a filename object (`sqlite3_filename_wal`).
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_filename_wal(filename: *const c_char) -> *const c_char {
    if filename.is_null() {
        return core::ptr::null();
    }
    let registry = FILENAMES.lock().unwrap();
    match registry.get(&(filename as usize)) {
        Some(parts) => parts.wal.as_ptr(),
        None => filename,
    }
}

/// Builds a NUL-terminated string, replacing embedded NULs with spaces.
fn cstring(text: impl AsRef<str>) -> CString {
    CString::new(text.as_ref().replace('\0', " ")).unwrap_or_default()
}
