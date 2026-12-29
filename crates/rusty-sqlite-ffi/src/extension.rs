//! Auto-extension registration and dynamic extension loading.
//!
//! Auto-extensions are process-wide entry points invoked for every new
//! connection, exactly like SQLite's `sqlite3_auto_extension()` list.
//! Dynamic loading uses the platform's `dlopen`/`dlsym` on Unix and passes
//! the extension a real `sqlite3_api_routines` table.
//!
//! The engine itself has no VFS or dynamic loader; keeping these pieces in
//! the FFI crate means a normal SQLite extension compiled against
//! `sqlite3ext.h` can still be loaded into a connection and use the exported
//! C API through the thunk.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::sync::Mutex;

use crate::{
    SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK,
    db::sqlite3,
    error::cstring,
};

/// The entry point signature SQLite invokes for an extension.
pub(crate) type ExtensionEntry =
    unsafe extern "C" fn(*mut sqlite3, *mut *mut c_char, *const c_void) -> c_int;

/// `sqlite3_load_extension` result meaning the extension stays loaded
/// permanently.
const SQLITE_OK_LOAD_PERMANENTLY: c_int = SQLITE_OK | (1 << 8);

/// Registered auto-extension entry points in registration order.
static AUTO_EXTENSIONS: Mutex<Vec<ExtensionEntry>> = Mutex::new(Vec::new());

fn auto_extensions() -> std::sync::MutexGuard<'static, Vec<ExtensionEntry>> {
    AUTO_EXTENSIONS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Registers an auto-extension; duplicate registrations are a no-op.
pub(crate) fn register_auto_extension(entry: ExtensionEntry) -> c_int {
    let mut list = auto_extensions();
    if !list
        .iter()
        .any(|existing| std::ptr::fn_addr_eq(*existing, entry))
    {
        list.push(entry);
    }
    SQLITE_OK
}

/// Unregisters an auto-extension, returning 1 when it was present.
pub(crate) fn cancel_auto_extension(entry: ExtensionEntry) -> c_int {
    let mut list = auto_extensions();
    if let Some(index) = list
        .iter()
        .rposition(|existing| std::ptr::fn_addr_eq(*existing, entry))
    {
        list.remove(index);
        1
    } else {
        0
    }
}

/// Clears all registered auto-extensions.
pub(crate) fn reset_auto_extensions() {
    auto_extensions().clear();
}

/// Runs every registered auto-extension on `db`.
///
/// Returns `SQLITE_OK` when all callbacks succeed. The first non-zero return
/// sets the connection error to SQLite's
/// `automatic extension loading failed: <message>` diagnostic and stops the
/// sequence, matching `sqlite3AutoLoadExtensions()`.
pub(crate) fn run_auto_extensions(db: *mut sqlite3) -> c_int {
    let snapshot = auto_extensions().clone();
    for entry in snapshot {
        let mut error_message: *mut c_char = core::ptr::null_mut();
        // SAFETY: the entry point was supplied by the application for this
        // process and the db handle is live for the duration of open.
        let code = unsafe { entry(db, &mut error_message, crate::api::api_routines()) };
        let message = take_error_message(error_message);
        if code != 0 {
            // SAFETY: run_auto_extensions is called with a live handle.
            let handle = unsafe { &mut *db };
            let detail = message
                .map(|message| message.to_string_lossy().into_owned())
                .unwrap_or_default();
            handle.set_error(
                code,
                format!("automatic extension loading failed: {detail}"),
            );
            return handle.visible_code(code);
        }
    }
    SQLITE_OK
}

/// Clones a callback-provided error message and frees the original with the
/// `sqlite3_malloc` family allocator, as SQLite's extension loader does.
fn take_error_message(pointer: *mut c_char) -> Option<CString> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the extension contract says the pointer is a NUL-terminated
    // string allocated with sqlite3_malloc/sqlite3_mprintf.
    let text = unsafe { CStr::from_ptr(pointer) }.to_owned();
    crate::memory::free_raw(pointer.cast());
    Some(text)
}

/// A NUL-terminated copy allocated with the `sqlite3_malloc` family.
fn alloc_error_message(text: &str) -> *mut c_char {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    crate::memory::alloc_bytes(&bytes).cast()
}

/// Loads an extension into `db`.
///
/// Returns the error text on failure (the caller decides whether to place it
/// in `sqlite3_load_extension`'s `*pzErrMsg` or in a SQL error result).
pub(crate) fn load_extension(
    db: &mut sqlite3,
    z_file: *const c_char,
    z_proc: *const c_char,
) -> Result<(), String> {
    if !db.load_extension_enabled {
        return Err("not authorized".to_owned());
    }
    if z_file.is_null() {
        return Err("unable to open shared library []".to_owned());
    }
    // SAFETY: z_file is a NUL-terminated C string per the caller contract.
    let file_bytes = unsafe { CStr::from_ptr(z_file) }.to_bytes();
    if file_bytes.is_empty() {
        return Err("unable to open shared library []".to_owned());
    }
    let file = String::from_utf8_lossy(file_bytes).into_owned();
    let proc: Option<Vec<u8>> = if z_proc.is_null() {
        None
    } else {
        // SAFETY: z_proc is a NUL-terminated C string per the caller contract.
        Some(unsafe { CStr::from_ptr(z_proc) }.to_bytes().to_vec())
    };

    let handle = match open_shared_library(file_bytes) {
        Some(handle) => handle,
        None => {
            let prefix = format!("unable to open shared library [{file}]");
            return Err(last_dl_error().unwrap_or(prefix));
        }
    };

    let symbol = match find_extension_entry(handle, &file, proc.as_deref()) {
        Some(symbol) => symbol,
        None => {
            let dl_error = last_dl_error();
            close_shared_library(handle);
            let displayed = proc
                .as_deref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_else(|| "sqlite3_extension_init".to_owned());
            let prefix = format!(
                "no entry point [{displayed}] in shared library [{file}]"
            );
            return Err(dl_error.unwrap_or(prefix));
        }
    };

    // SAFETY: the symbol is the extension entry point with SQLite's
    // documented three-argument ABI.
    let entry: ExtensionEntry = unsafe { core::mem::transmute(symbol) };
    let db_pointer: *mut sqlite3 = db;
    let mut error_message: *mut c_char = core::ptr::null_mut();
    // SAFETY: db is live and the entry point is called with the thunk as
    // SQLite does.
    let code = unsafe { entry(db_pointer, &mut error_message, crate::api::api_routines()) };
    let message = take_error_message(error_message);
    if code == 0 {
        db.extension_handles.push(handle);
        Ok(())
    } else if code == SQLITE_OK_LOAD_PERMANENTLY {
        Ok(())
    } else {
        close_shared_library(handle);
        let detail = message
            .map(|message| message.to_string_lossy().into_owned())
            .unwrap_or_default();
        Err(format!("error during initialization: {detail}"))
    }
}

/// Registers the SQL `load_extension(X)` / `load_extension(X,Y)` function on
/// a new connection.
pub(crate) fn install_load_extension_sql(db: *mut sqlite3) {
    let sql_function = cstring("load_extension");
    for arity in [1, 2] {
        // SAFETY: db is live, the name is NUL-terminated and the callback is
        // valid for the lifetime of the process.
        let _ = unsafe {
            crate::func::sqlite3_create_function_v2(
                db,
                sql_function.as_ptr(),
                arity,
                crate::SQLITE_UTF8 | crate::SQLITE_DIRECTONLY,
                core::ptr::null_mut(),
                Some(load_extension_sql_callback),
                None,
                None,
                None,
            )
        };
    }
}

/// The SQL `load_extension()` implementation.
unsafe extern "C" fn load_extension_sql_callback(
    context: *mut crate::value::sqlite3_context,
    argc: c_int,
    argv: *mut *mut crate::value::sqlite3_value,
) {
    // SAFETY: context and argv follow SQLite's callback contract.
    let db_pointer = unsafe { crate::value::sqlite3_context_db_handle(context) };
    if db_pointer.is_null() {
        // SAFETY: context is live and the literal is NUL-terminated.
        unsafe {
            crate::value::sqlite3_result_error(
                context,
                c"out of memory".as_ptr(),
                -1,
            );
        }
        return;
    }
    // SAFETY: db_pointer is the live context connection.
    let db = unsafe { &mut *db_pointer };
    if !db.load_extension_sql_enabled {
        // SAFETY: context is live and the literal is NUL-terminated.
        unsafe {
            crate::value::sqlite3_result_error(context, c"not authorized".as_ptr(), -1);
        }
        return;
    }
    if argc < 1 || argv.is_null() {
        return;
    }
    // SAFETY: argv has argc entries per the callback contract.
    let file_value = unsafe { *argv };
    // SAFETY: file_value is a live sqlite3_value.
    let file_pointer = unsafe { crate::value::sqlite3_value_text(file_value) };
    if file_pointer.is_null() {
        return;
    }
    let proc_pointer = if argc >= 2 {
        // SAFETY: argv has argc entries.
        let proc_value = unsafe { *argv.add(1) };
        // SAFETY: proc_value is a live sqlite3_value.
        unsafe { crate::value::sqlite3_value_text(proc_value) }
    } else {
        core::ptr::null()
    };
    match load_extension(db, file_pointer, proc_pointer) {
        Ok(()) => {}
        Err(message) => {
            let message = cstring(message);
            // SAFETY: context is live and message is NUL-terminated.
            unsafe {
                crate::value::sqlite3_result_error(context, message.as_ptr(), -1);
            }
        }
    }
}

/// `sqlite3_load_extension()` for a raw connection pointer.
///
/// # Safety
///
/// `db` must be NULL or a live connection; the string pointers follow the
/// C API contract.
pub(crate) unsafe fn load_extension_into(
    db: *mut sqlite3,
    z_file: *const c_char,
    z_proc: *const c_char,
    pz_err_msg: *mut *mut c_char,
) -> c_int {
    if !pz_err_msg.is_null() {
        // SAFETY: pz_err_msg is writable per the caller contract.
        unsafe { *pz_err_msg = core::ptr::null_mut() };
    }
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live connection per the caller contract.
    let db_ref = unsafe { &mut *db };
    match load_extension(db_ref, z_file, z_proc) {
        Ok(()) => SQLITE_OK,
        Err(message) => {
            if !pz_err_msg.is_null() {
                // SAFETY: pz_err_msg is writable per the caller contract.
                unsafe { *pz_err_msg = alloc_error_message(&message) };
            }
            SQLITE_ERROR
        }
    }
}

#[cfg(unix)]
mod platform {
    use core::ffi::{c_char, c_int, c_void};
    use std::ffi::CStr;

    pub(super) const RTLD_NOW: c_int = 2;
    pub(super) const RTLD_GLOBAL: c_int = 0x100;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *mut c_char;
    }

    pub(super) fn open(path: &[u8]) -> Option<*mut c_void> {
        let Ok(path) = std::ffi::CString::new(path) else {
            return None;
        };
        // SAFETY: path is a valid C string; dlopen returns NULL on failure.
        let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW | RTLD_GLOBAL) };
        (!handle.is_null()).then_some(handle)
    }

    pub(super) fn symbol(handle: *mut c_void, name: &[u8]) -> Option<*mut c_void> {
        let Ok(name) = std::ffi::CString::new(name) else {
            return None;
        };
        // SAFETY: handle is live and name is a valid C string.
        let symbol = unsafe { dlsym(handle, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    }

    pub(super) fn close(handle: *mut c_void) {
        // SAFETY: handle came from dlopen and is closed once.
        unsafe {
            dlclose(handle);
        }
    }

    pub(super) fn last_error() -> Option<String> {
        // SAFETY: dlerror returns a static or thread-local NUL-terminated
        // string, or NULL when there is no error.
        let error = unsafe { dlerror() };
        if error.is_null() {
            None
        } else {
            // SAFETY: dlerror returned a valid C string.
            Some(unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned())
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use core::ffi::c_void;

    pub(super) fn open(_path: &[u8]) -> Option<*mut c_void> {
        None
    }

    pub(super) fn symbol(_handle: *mut c_void, _name: &[u8]) -> Option<*mut c_void> {
        None
    }

    pub(super) fn close(_handle: *mut c_void) {}

    pub(super) fn last_error() -> Option<String> {
        None
    }
}

fn open_shared_library(file: &[u8]) -> Option<*mut c_void> {
    if let Some(handle) = platform::open(file) {
        return Some(handle);
    }
    let suffix = if cfg!(target_os = "macos") {
        b".dylib".as_slice()
    } else if cfg!(windows) {
        b".dll".as_slice()
    } else {
        b".so".as_slice()
    };
    let mut alternate = file.to_vec();
    alternate.extend_from_slice(suffix);
    platform::open(&alternate)
}

fn close_shared_library(handle: *mut c_void) {
    platform::close(handle);
}

/// Closes every extension library loaded into a connection.
pub(crate) fn close_extension_handles(handles: &mut Vec<*mut c_void>) {
    for handle in handles.drain(..) {
        if !handle.is_null() {
            platform::close(handle);
        }
    }
}

fn last_dl_error() -> Option<String> {
    platform::last_error()
}

fn find_extension_entry(
    handle: *mut c_void,
    file: &str,
    z_proc: Option<&[u8]>,
) -> Option<*mut c_void> {
    let default_name = z_proc.unwrap_or(b"sqlite3_extension_init");
    if let Some(symbol) = platform::symbol(handle, default_name) {
        return Some(symbol);
    }
    if z_proc.is_some() {
        return None;
    }
    // Derive sqlite3_X_init from the library basename, matching SQLite's
    // fallback when the legacy sqlite3_extension_init entry point is absent.
    let file_bytes = file.as_bytes();
    let base_start = file_bytes
        .iter()
        .rposition(|byte| *byte == b'/' || *byte == b'\\')
        .map_or(0, |index| index + 1);
    let mut start = base_start;
    if file_bytes
        .get(start..start + 3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"lib"))
    {
        start += 3;
    }
    let end = file_bytes[start..]
        .iter()
        .position(|byte| *byte == b'.')
        .map_or(file_bytes.len(), |index| start + index);
    let basename = &file_bytes[start..end];
    for allow_digits in [false, true] {
        let mut name = b"sqlite3_".to_vec();
        let mut any = false;
        for &byte in basename {
            if byte.is_ascii_alphabetic() || (allow_digits && any && byte.is_ascii_digit()) {
                name.push(byte.to_ascii_lowercase());
                any = true;
            }
        }
        name.extend_from_slice(b"_init");
        if let Some(symbol) = platform::symbol(handle, &name) {
            return Some(symbol);
        }
    }
    None
}
