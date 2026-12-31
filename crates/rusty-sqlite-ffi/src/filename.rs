//! Opaque filename objects and URI parameter access.
//!
//! SQLite represents a database filename as one allocation holding the
//! database, journal and WAL names back to back, followed by the `2*N`
//! key/value strings passed to [`sqlite3_create_filename`]. This crate keeps
//! the same logical parts in a process-wide registry keyed by the addresses of
//! the name strings it hands out, which gives the same observable contract:
//! [`sqlite3_create_filename`] builds an object, the `sqlite3_filename_*`
//! accessors read its parts, [`sqlite3_uri_parameter`] and friends read its
//! parameters, and [`sqlite3_free_filename`] destroys it.
//!
//! For compatibility with callers that pass a plain `file:` URI string rather
//! than a filename object, the `sqlite3_uri_*` functions in `util.rs` fall back
//! to parsing that string's query component when the pointer is not in this
//! registry.

use core::ffi::{c_char, c_int};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    sync::{Arc, LazyLock, Mutex},
};

/// One filename object.
struct FilenameParts {
    database: CString,
    journal: CString,
    wal: CString,
    /// URI key/value pairs in the order supplied to `sqlite3_create_filename`.
    params: Vec<(CString, CString)>,
}

/// Filename objects by the address of any of their three name strings.
static FILENAMES: LazyLock<Mutex<HashMap<usize, Arc<FilenameParts>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn registry() -> std::sync::MutexGuard<'static, HashMap<usize, Arc<FilenameParts>>> {
    FILENAMES.lock().unwrap_or_else(|error| error.into_inner())
}

/// The filename object containing `filename`, if any.
fn lookup(filename: *const c_char) -> Option<Arc<FilenameParts>> {
    if filename.is_null() {
        return None;
    }
    registry().get(&(filename as usize)).cloned()
}

/// Looks up a URI parameter on a filename object.
///
/// Returns `None` when `filename` is not a filename object, `Some(None)` when
/// it is an object without that parameter, and `Some(Some(value))` otherwise.
pub(crate) fn object_parameter(
    filename: *const c_char,
    name: &str,
) -> Option<Option<String>> {
    let parts = lookup(filename)?;
    let value = parts
        .params
        .iter()
        .find(|(key, _)| key.as_bytes() == name.as_bytes())
        .map(|(_, value)| String::from_utf8_lossy(value.as_bytes()).into_owned());
    Some(value)
}

/// Returns a pointer to the value of `name` inside a filename object.
///
/// The pointer stays valid until the filename object is destroyed with
/// [`sqlite3_free_filename`], matching SQLite's ownership contract.
pub(crate) fn object_parameter_ptr(
    filename: *const c_char,
    name: &str,
) -> Option<Option<*const c_char>> {
    let parts = lookup(filename)?;
    let value = parts
        .params
        .iter()
        .find(|(key, _)| key.as_bytes() == name.as_bytes())
        .map(|(_, value)| value.as_ptr());
    Some(value)
}

/// Returns a pointer to the `index`-th parameter name inside a filename
/// object.
///
/// The pointer stays valid until the filename object is destroyed with
/// [`sqlite3_free_filename`], matching SQLite's ownership contract.
pub(crate) fn object_key_ptr(
    filename: *const c_char,
    index: usize,
) -> Option<Option<*const c_char>> {
    let parts = lookup(filename)?;
    Some(
        parts
            .params
            .get(index)
            .map(|(key, _)| key.as_ptr()),
    )
}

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

unsafe fn sqlite3_create_filename_inner(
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

    let mut params = Vec::new();
    let pair_count = parameter_count.max(0) as usize;
    if !parameters.is_null() {
        for pair in 0..pair_count {
            // SAFETY: parameters holds 2 * parameter_count pointers per the
            // caller contract.
            let key = unsafe { *parameters.add(pair * 2) };
            // SAFETY: as above.
            let value = unsafe { *parameters.add(pair * 2 + 1) };
            // SAFETY: each entry is NULL or NUL-terminated.
            let key = unsafe { optional_string(key) }.unwrap_or_default();
            // SAFETY: as above.
            let value = unsafe { optional_string(value) }.unwrap_or_default();
            params.push((cstring(key), cstring(value)));
        }
    }

    let parts = Arc::new(FilenameParts {
        database: cstring(database),
        journal: cstring(journal),
        wal: cstring(wal),
        params,
    });
    let database_pointer = parts.database.as_ptr();
    let journal_pointer = parts.journal.as_ptr();
    let wal_pointer = parts.wal.as_ptr();
    let mut registry = registry();
    registry.insert(database_pointer as usize, Arc::clone(&parts));
    registry.insert(journal_pointer as usize, Arc::clone(&parts));
    registry.insert(wal_pointer as usize, Arc::clone(&parts));
    database_pointer.cast_mut()
}

/// Builds a filename object (`sqlite3_create_filename`).
///
/// `parameters` holds `2 * parameter_count` string pointers: alternating URI
/// parameter names and values, exactly like SQLite. The returned pointer is
/// the database name; the journal and WAL names default to `<database>-journal`
/// and `<database>-wal` when NULL. Free the result with
/// [`sqlite3_free_filename`]; returns NULL when `database` is NULL.
///
/// # Safety
///
/// Every string argument must be NULL or NUL-terminated, and `parameters`
/// must hold `2 * parameter_count` valid string pointers when non-NULL and
/// `parameter_count` is positive.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_create_filename(
    database: *const c_char,
    journal: *const c_char,
    wal: *const c_char,
    parameter_count: c_int,
    parameters: *mut *const c_char,
) -> *mut c_char {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_create_filename_inner(database, journal, wal, parameter_count, parameters) })
}

unsafe fn sqlite3_free_filename_inner(filename: *const c_char) {
    let Some(parts) = lookup(filename) else {
        return;
    };
    let mut registry = registry();
    registry.retain(|_, entry| !Arc::ptr_eq(entry, &parts));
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
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_free_filename(filename: *const c_char) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_free_filename_inner(filename) })
}

unsafe fn sqlite3_filename_database_inner(filename: *const c_char) -> *const c_char {
    if filename.is_null() {
        return core::ptr::null();
    }
    match lookup(filename) {
        Some(parts) => parts.database.as_ptr(),
        None => filename,
    }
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
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_filename_database(filename: *const c_char) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_filename_database_inner(filename) })
}

unsafe fn sqlite3_filename_journal_inner(filename: *const c_char) -> *const c_char {
    if filename.is_null() {
        return core::ptr::null();
    }
    match lookup(filename) {
        Some(parts) => parts.journal.as_ptr(),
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
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_filename_journal(filename: *const c_char) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_filename_journal_inner(filename) })
}

unsafe fn sqlite3_filename_wal_inner(filename: *const c_char) -> *const c_char {
    if filename.is_null() {
        return core::ptr::null();
    }
    match lookup(filename) {
        Some(parts) => parts.wal.as_ptr(),
        None => filename,
    }
}

/// The write-ahead log name of a filename object
/// (`sqlite3_filename_wal`).
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_filename_wal(filename: *const c_char) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_filename_wal_inner(filename) })
}

/// Builds a NUL-terminated string, replacing embedded NULs with spaces.
fn cstring(text: impl AsRef<str>) -> CString {
    CString::new(text.as_ref().replace('\0', " ")).unwrap_or_default()
}
