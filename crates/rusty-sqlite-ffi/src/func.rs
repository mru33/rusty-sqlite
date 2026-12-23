//! User-defined functions, aggregates and collations.
//!
//! The C API lets an application register callbacks on a connection. The
//! rusty-sqlite engine currently has a closed, compile-time function and
//! collation registry with no extension hook, so these callbacks are stored
//! (and destroyed with the connection, exactly like SQLite) but the engine
//! cannot dispatch them yet. Calls to a registered function therefore still
//! report `no such function`, and a registered collation is not consulted.
//! `sqlite3_value_*`/`sqlite3_result_*` in [`crate::value`] are fully
//! implemented so the callback side of the ABI is ready for that hook.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};

use crate::{
    SQLITE_MISUSE, SQLITE_OK,
    db::sqlite3,
    value::{sqlite3_context, sqlite3_value},
};

/// A scalar function implementation (`xFunc`).
pub type XFunc = Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>;
/// An aggregate step implementation (`xStep`).
pub type XStep = Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>;
/// An aggregate finalizer (`xFinal`).
pub type XFinal = Option<unsafe extern "C" fn(*mut sqlite3_context)>;
/// A destructor for application data or a registered resource (`xDestroy`).
pub type XDestroy = Option<unsafe extern "C" fn(*mut c_void)>;
/// A collation comparison function (`xCompare`).
pub type XCompare =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int>;

/// One registered function or aggregate.
pub struct FunctionEntry {
    pub(crate) app_data: *mut c_void,
    // Kept for a future engine dispatch hook (see the module docs); nothing
    // calls them yet.
    #[allow(dead_code)]
    pub(crate) x_func: XFunc,
    #[allow(dead_code)]
    pub(crate) x_step: XStep,
    #[allow(dead_code)]
    pub(crate) x_final: XFinal,
    pub(crate) x_destroy: XDestroy,
}

impl Drop for FunctionEntry {
    fn drop(&mut self) {
        if let Some(destroy) = self.x_destroy {
            // SAFETY: xDestroy is supplied by the application and is called
            // once, with the application data it registered, when the entry
            // is replaced or the connection closes.
            unsafe { destroy(self.app_data) };
        }
    }
}

/// One registered collation.
pub struct CollationEntry {
    pub(crate) app_data: *mut c_void,
    // Kept for a future engine dispatch hook (see the module docs).
    #[allow(dead_code)]
    pub(crate) x_compare: XCompare,
    pub(crate) x_destroy: XDestroy,
}

impl Drop for CollationEntry {
    fn drop(&mut self) {
        if let Some(destroy) = self.x_destroy {
            // SAFETY: see `FunctionEntry::drop`.
            unsafe { destroy(self.app_data) };
        }
    }
}

/// Reads a required C string argument.
///
/// # Safety
///
/// `text` must be NULL or a valid NUL-terminated string.
unsafe fn required_name(text: *const c_char) -> Option<String> {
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

/// Registers a scalar function, aggregate, or removes one
/// (`sqlite3_create_function_v2`).
///
/// A call with all three implementations NULL removes the registration.
/// Passing `xFunc` together with `xStep`/`xFinal`, or only one of
/// `xStep`/`xFinal`, is `SQLITE_MISUSE`. `xDestroy` is called when the entry is
/// replaced or the connection closes.
///
/// Because the engine has no function-dispatch hook yet, a successfully
/// registered function is stored but cannot be called from SQL; see the
/// module documentation.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string; every callback must be a valid function pointer of
/// its declared type (or NULL), and `app_data` must be a pointer the
/// callbacks can use until `xDestroy` runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_function_v2(
    db: *mut sqlite3,
    name: *const c_char,
    n_arg: c_int,
    text_rep: c_int,
    app_data: *mut c_void,
    x_func: XFunc,
    x_step: XStep,
    x_final: XFinal,
    x_destroy: XDestroy,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    // SAFETY: name is NULL or a valid C string per the caller contract.
    let Some(name) = (unsafe { required_name(name) }) else {
        db.set_error(SQLITE_MISUSE, "function name is NULL");
        return SQLITE_MISUSE;
    };
    if n_arg < -1 {
        db.set_error(SQLITE_MISUSE, "invalid function argument count");
        return SQLITE_MISUSE;
    }
    if x_func.is_some() && (x_step.is_some() || x_final.is_some()) {
        db.set_error(
            SQLITE_MISUSE,
            "scalar function also has aggregate callbacks",
        );
        return SQLITE_MISUSE;
    }
    if x_func.is_none() && x_step.is_some() != x_final.is_some() {
        db.set_error(SQLITE_MISUSE, "aggregate needs both xStep and xFinal");
        return SQLITE_MISUSE;
    }

    let key = (name.to_ascii_lowercase(), n_arg, text_rep);
    if x_func.is_none() && x_step.is_none() && x_final.is_none() {
        // Removing an entry drops it, which runs its xDestroy.
        db.functions.remove(&key);
        return SQLITE_OK;
    }
    db.functions.insert(
        key,
        FunctionEntry {
            app_data,
            x_func,
            x_step,
            x_final,
            x_destroy,
        },
    );
    SQLITE_OK
}

/// Reads a NUL-terminated UTF-16 function or collation name.
///
/// # Safety
///
/// `name` must be NULL or a NUL-terminated UTF-16 string in native byte order.
unsafe fn utf16_name(name: *const c_void) -> Option<CString> {
    if name.is_null() {
        return None;
    }
    let mut units = Vec::new();
    let mut index = 0usize;
    // SAFETY: name is a NUL-terminated UTF-16 string per the caller contract.
    loop {
        let unit = unsafe { name.cast::<u16>().add(index).read() };
        if unit == 0 {
            break;
        }
        units.push(unit);
        index += 1;
    }
    CString::new(String::from_utf16(&units).ok()?).ok()
}

/// Registers a function using a UTF-16 name (`sqlite3_create_function16`).
///
/// The name is converted to UTF-8; everything else matches
/// [`sqlite3_create_function_v2`].
///
/// # Safety
///
/// `db` must be NULL or live, `name` must be NULL or a NUL-terminated UTF-16
/// string, and the callback/app-data contract of `sqlite3_create_function_v2`
/// applies.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_function16(
    db: *mut sqlite3,
    name: *const c_void,
    n_arg: c_int,
    text_rep: c_int,
    app_data: *mut c_void,
    x_func: XFunc,
    x_step: XStep,
    x_final: XFinal,
) -> c_int {
    // SAFETY: name is NULL or a UTF-16 string per the caller contract.
    let Some(name) = (unsafe { utf16_name(name) }) else {
        if !db.is_null() {
            // SAFETY: db is live per the caller contract.
            unsafe { (*db).set_error(SQLITE_MISUSE, "function name is NULL") };
        }
        return SQLITE_MISUSE;
    };
    // SAFETY: forwarded contract; name is now a valid C string.
    unsafe {
        sqlite3_create_function_v2(
            db,
            name.as_ptr(),
            n_arg,
            text_rep,
            app_data,
            x_func,
            x_step,
            x_final,
            None,
        )
    }
}

/// Registers a collation using a UTF-16 name (`sqlite3_create_collation16`).
///
/// The name is converted to UTF-8; everything else matches
/// [`sqlite3_create_collation_v2`].
///
/// # Safety
///
/// `db` must be NULL or live, `name` must be NULL or a NUL-terminated UTF-16
/// string, and `app_data` must be usable by `x_compare` until the collation is
/// replaced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_collation16(
    db: *mut sqlite3,
    name: *const c_void,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    // SAFETY: name is NULL or a UTF-16 string per the caller contract.
    let Some(name) = (unsafe { utf16_name(name) }) else {
        if !db.is_null() {
            // SAFETY: db is live per the caller contract.
            unsafe { (*db).set_error(SQLITE_MISUSE, "collation name is NULL") };
        }
        return SQLITE_MISUSE;
    };
    // SAFETY: forwarded contract; name is now a valid C string.
    unsafe { sqlite3_create_collation_v2(db, name.as_ptr(), text_rep, app_data, x_compare, None) }
}

/// Registers a collation, or removes one when `x_compare` is NULL
/// (`sqlite3_create_collation_v2`).
///
/// The engine's collations are a closed set (`BINARY`, `NOCASE`, `RTRIM`), so
/// a registered collation is stored but not consulted by comparisons yet.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string; `x_compare` must be a valid function pointer of its
/// declared type (or NULL), and `app_data` must be usable by it until
/// `x_destroy` runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_collation_v2(
    db: *mut sqlite3,
    name: *const c_char,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
    x_destroy: XDestroy,
) -> c_int {
    let _ = text_rep;
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    // SAFETY: name is NULL or a valid C string per the caller contract.
    let Some(name) = (unsafe { required_name(name) }) else {
        db.set_error(SQLITE_MISUSE, "collation name is NULL");
        return SQLITE_MISUSE;
    };
    let key = name.to_ascii_uppercase();
    if x_compare.is_none() {
        db.collations.remove(&key);
        return SQLITE_OK;
    }
    db.collations.insert(
        key,
        CollationEntry {
            app_data,
            x_compare,
            x_destroy,
        },
    );
    SQLITE_OK
}

/// Alias of [`sqlite3_create_function_v2`] without a destructor
/// (`sqlite3_create_function`).
///
/// # Safety
///
/// See [`sqlite3_create_function_v2`]; `x_destroy` is NULL here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_function(
    db: *mut sqlite3,
    name: *const c_char,
    n_arg: c_int,
    text_rep: c_int,
    app_data: *mut c_void,
    x_func: XFunc,
    x_step: XStep,
    x_final: XFinal,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe {
        sqlite3_create_function_v2(
            db, name, n_arg, text_rep, app_data, x_func, x_step, x_final, None,
        )
    }
}

/// Alias of [`sqlite3_create_collation_v2`] without a destructor
/// (`sqlite3_create_collation`).
///
/// # Safety
///
/// See [`sqlite3_create_collation_v2`]; `x_destroy` is NULL here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_collation(
    db: *mut sqlite3,
    name: *const c_char,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_create_collation_v2(db, name, text_rep, app_data, x_compare, None) }
}
