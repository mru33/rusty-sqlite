//! User-defined functions, aggregates and collations.
//!
//! The C API lets an application register callbacks on a connection.
//! Registered scalar functions (`xFunc`) are dispatched by the engine: the
//! pager consults them before its built-in registry (see
//! [`refresh_dynamic_functions`]). Registered collations are installed in the
//! engine's collation registry and used by comparisons, ORDER BY, indexes,
//! DISTINCT and GROUP BY, and unknown collations can be resolved through
//! `sqlite3_collation_needed*`.
//!
//! Aggregates (`xStep`/`xFinal`) and window functions are stored and
//! destroyed with the connection exactly like SQLite, but the executor still
//! uses its built-in aggregate implementations, so calling a dynamically
//! registered aggregate reports `no such function`.
//!
//! `sqlite3_value_*`/`sqlite3_result_*` in [`crate::value`] are fully
//! implemented for the callback side of the ABI.

use core::ffi::{c_char, c_int, c_void};
use std::{
    cmp::Ordering,
    ffi::{CStr, CString},
    rc::Rc,
};

use rusty_sqlite::{
    Result,
    storage::{
        pager::DynamicFunctions,
        record::{Value, register_collation, unregister_collation},
    },
};

use crate::{
    SQLITE_MISUSE, SQLITE_OK,
    db::sqlite3,
    value::{sqlite3_context, sqlite3_value},
};

/// The encoding bits of an `eTextRep` argument, without function flags.
const ENCODING_MASK: c_int = 0x7;

/// Forwards dynamically registered scalar functions to their C callbacks.
struct DynamicFunctionSet {
    /// Connection passed to the callback through `sqlite3_context_db_handle`.
    db: *mut sqlite3,
    functions: Vec<DynamicFunction>,
}

/// A registered scalar function prepared for callback dispatch.
struct DynamicFunction {
    /// Lower-case name used to resolve calls.
    name: String,
    /// Name as registered, for error messages.
    display_name: String,
    /// Number of arguments, or -1 for any number.
    n_arg: c_int,
    /// Preference between registered encodings.
    encoding_rank: u8,
    /// Whether the function was registered with `SQLITE_RESULT_SUBTYPE`.
    result_subtype: bool,
    /// The callback to invoke.
    x_func: XFunc,
    /// Application data passed through `sqlite3_user_data`.
    app_data: *mut c_void,
}

/// Preference between registered encodings: UTF-8 wins, then ANY, then the
/// generic UTF-16, then the byte-order-specific ones.
fn encoding_rank(encoding: c_int) -> u8 {
    match encoding {
        crate::SQLITE_UTF8 => 3,
        crate::SQLITE_ANY => 2,
        crate::SQLITE_UTF16 => 1,
        _ => 0,
    }
}

impl DynamicFunctions for DynamicFunctionSet {
    fn call(&mut self, name: &str, args: &[Value]) -> Option<Result<Value>> {
        let arg_count = c_int::try_from(args.len()).ok()?;
        let function = self
            .functions
            .iter()
            .rev()
            .find(|function| {
                function.name.eq_ignore_ascii_case(name)
                    && (function.n_arg == arg_count || function.n_arg == -1)
                    && function.x_func.is_some()
            })?;
        let x_func = function.x_func?;
        let mut values: Vec<sqlite3_value> = args.iter().cloned().map(sqlite3_value::new).collect();
        let mut pointers: Vec<*mut sqlite3_value> =
            values.iter_mut().map(std::ptr::from_mut).collect();
        let mut context = sqlite3_context::new(
            self.db,
            function.app_data,
            &function.display_name,
            function.result_subtype,
        );
        // SAFETY: the callback was registered by the C caller and receives
        // exactly `arg_count` argument pointers.
        unsafe { x_func(&mut context, arg_count, pointers.as_mut_ptr()) };
        Some(context.take_result())
    }
}

/// Reinstalls the dynamic scalar functions from the registrations on `db`.
pub(crate) fn refresh_dynamic_functions(db: &mut sqlite3) {
    let db_pointer = db as *mut sqlite3;
    let mut functions: Vec<DynamicFunction> = db
        .functions
        .iter()
        .map(|((name, n_arg, encoding), entry)| DynamicFunction {
            name: name.clone(),
            display_name: entry.name.clone(),
            n_arg: *n_arg,
            encoding_rank: encoding_rank(*encoding),
            result_subtype: entry.result_subtype,
            x_func: entry.x_func,
            app_data: entry.app_data,
        })
        .collect();
    functions.sort_by(|left, right| {
        (&left.name, left.n_arg, left.encoding_rank).cmp(&(
            &right.name,
            right.n_arg,
            right.encoding_rank,
        ))
    });
    if let Some(pager) = db.pager.as_mut() {
        pager.set_dynamic_functions(Some(Box::new(DynamicFunctionSet {
            db: db_pointer,
            functions,
        })));
    }
}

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
    pub(crate) name: String,
    pub(crate) result_subtype: bool,
    pub(crate) app_data: *mut c_void,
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

unsafe fn sqlite3_create_function_v2_inner(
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
        if let Some(destroy) = x_destroy {
            // SAFETY: the destructor is invoked even when registration fails,
            // with the application data pointer passed by the caller.
            unsafe { destroy(app_data) };
        }
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    // SAFETY: name is NULL or a valid C string per the caller contract.
    let Some(name) = (unsafe { required_name(name) }) else {
        db.set_error(SQLITE_MISUSE, "function name is NULL");
        if let Some(destroy) = x_destroy {
            // SAFETY: as above; the registration failed.
            unsafe { destroy(app_data) };
        }
        return SQLITE_MISUSE;
    };
    if n_arg < -1 {
        db.set_error(SQLITE_MISUSE, "invalid function argument count");
        if let Some(destroy) = x_destroy {
            // SAFETY: as above; the registration failed.
            unsafe { destroy(app_data) };
        }
        return SQLITE_MISUSE;
    }
    if x_func.is_some() && (x_step.is_some() || x_final.is_some()) {
        db.set_error(
            SQLITE_MISUSE,
            "scalar function also has aggregate callbacks",
        );
        if let Some(destroy) = x_destroy {
            // SAFETY: as above; the registration failed.
            unsafe { destroy(app_data) };
        }
        return SQLITE_MISUSE;
    }
    if x_func.is_none() && x_step.is_some() != x_final.is_some() {
        db.set_error(SQLITE_MISUSE, "aggregate needs both xStep and xFinal");
        if let Some(destroy) = x_destroy {
            // SAFETY: as above; the registration failed.
            unsafe { destroy(app_data) };
        }
        return SQLITE_MISUSE;
    }

    let encoding = text_rep & ENCODING_MASK;
    let key = (name.to_ascii_lowercase(), n_arg, encoding);
    if x_func.is_none() && x_step.is_none() && x_final.is_none() {
        // Removing an entry drops it, which runs its xDestroy.
        db.functions.remove(&key);
        refresh_dynamic_functions(db);
        if let Some(destroy) = x_destroy {
            // SAFETY: the new registration was not stored, so its destructor
            // must still run.
            unsafe { destroy(app_data) };
        }
        return SQLITE_OK;
    }
    db.functions.insert(
        key,
        FunctionEntry {
            name,
            result_subtype: (text_rep & crate::SQLITE_RESULT_SUBTYPE) != 0,
            app_data,
            x_func,
            x_step,
            x_final,
            x_destroy,
        },
    );
    refresh_dynamic_functions(db);
    SQLITE_OK
}

/// Registers a scalar function, aggregate, or removes one
/// (`sqlite3_create_function_v2`).
///
/// A call with all three implementations NULL removes the registration.
/// Passing `xFunc` together with `xStep`/`xFinal`, or only one of
/// `xStep`/`xFinal`, is `SQLITE_MISUSE`. `xDestroy` is called when the entry is
/// replaced or the connection closes.
///
/// Registered scalar functions are callable from SQL immediately.
/// Aggregates and window functions are stored but not driven by the executor
/// yet; see the module documentation.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string; every callback must be a valid function pointer of
/// its declared type (or NULL), and `app_data` must be a pointer the
/// callbacks can use until `xDestroy` runs.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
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
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_function_v2_inner(db, name, n_arg, text_rep, app_data, x_func, x_step, x_final, x_destroy) })
}

unsafe fn sqlite3_create_window_function_inner(
    db: *mut sqlite3,
    name: *const c_char,
    n_arg: c_int,
    text_rep: c_int,
    app_data: *mut c_void,
    x_step: XStep,
    x_final: XFinal,
    _x_value: Option<unsafe extern "C" fn(*mut sqlite3_context)>,
    _x_inverse: Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
    x_destroy: XDestroy,
) -> c_int {
    // SAFETY: forwarded contract; the extra window callbacks are not needed
    // until the executor drives dynamic window functions.
    unsafe {
        sqlite3_create_function_v2(
            db, name, n_arg, text_rep, app_data, None, x_step, x_final, x_destroy,
        )
    }
}

/// Registers a window function (`sqlite3_create_window_function`).
///
/// Window functions use the aggregate `xStep`/`xFinal` pair plus a value and
/// an inverse callback. As with aggregate registrations, the callbacks and
/// their `xDestroy` are stored and released with the connection; the executor
/// still uses its built-in window functions.
///
/// # Safety
///
/// Follows the callback and argument contract of
/// [`sqlite3_create_function_v2`].
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_create_window_function(
    db: *mut sqlite3,
    name: *const c_char,
    n_arg: c_int,
    text_rep: c_int,
    app_data: *mut c_void,
    x_step: XStep,
    x_final: XFinal,
    _x_value: Option<unsafe extern "C" fn(*mut sqlite3_context)>,
    _x_inverse: Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
    x_destroy: XDestroy,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_window_function_inner(db, name, n_arg, text_rep, app_data, x_step, x_final, _x_value, _x_inverse, x_destroy) })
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

unsafe fn sqlite3_create_function16_inner(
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
///
/// Callers must uphold the inner contract.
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
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_function16_inner(db, name, n_arg, text_rep, app_data, x_func, x_step, x_final) })
}

unsafe fn sqlite3_create_collation16_inner(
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
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_create_collation16(
    db: *mut sqlite3,
    name: *const c_void,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_collation16_inner(db, name, text_rep, app_data, x_compare) })
}

unsafe fn sqlite3_create_collation_v2_inner(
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
    let Some(x_compare) = x_compare else {
        // Dropping the entry runs its xDestroy; the engine then stops
        // resolving the name.
        db.collations.remove(&key);
        unregister_collation(&key);
        return SQLITE_OK;
    };
    db.collations.insert(
        key.clone(),
        CollationEntry {
            app_data,
            x_compare: Some(x_compare),
            x_destroy,
        },
    );
    let compare = move |left: &[u8], right: &[u8]| -> Ordering {
        // SAFETY: x_compare and app_data were registered by the C caller and
        // stay valid until xDestroy runs; the slices live for the call.
        let order = unsafe {
            x_compare(
                app_data,
                c_int::try_from(left.len()).unwrap_or(c_int::MAX),
                left.as_ptr().cast(),
                c_int::try_from(right.len()).unwrap_or(c_int::MAX),
                right.as_ptr().cast(),
            )
        };
        order.cmp(&0)
    };
    register_collation(&key, Rc::new(compare));
    SQLITE_OK
}

/// Registers a collation, or removes one when `x_compare` is NULL
/// (`sqlite3_create_collation_v2`).
///
/// The engine resolves the name through its collation registry, so a
/// registered collation is used by `ORDER BY`, comparisons, indexes and
/// `DISTINCT`/`GROUP BY` immediately. Unregistering makes later statements
/// that name it fail with `no such collation sequence`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string; `x_compare` must be a valid function pointer of its
/// declared type (or NULL), and `app_data` must be usable by it until
/// `x_destroy` runs.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_create_collation_v2(
    db: *mut sqlite3,
    name: *const c_char,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
    x_destroy: XDestroy,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_collation_v2_inner(db, name, text_rep, app_data, x_compare, x_destroy) })
}

unsafe fn sqlite3_create_function_inner(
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

/// Alias of [`sqlite3_create_function_v2`] without a destructor
/// (`sqlite3_create_function`).
///
/// # Safety
///
/// See [`sqlite3_create_function_v2`]; `x_destroy` is NULL here.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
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
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_function_inner(db, name, n_arg, text_rep, app_data, x_func, x_step, x_final) })
}

unsafe fn sqlite3_create_collation_inner(
    db: *mut sqlite3,
    name: *const c_char,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_create_collation_v2(db, name, text_rep, app_data, x_compare, None) }
}

/// Alias of [`sqlite3_create_collation_v2`] without a destructor
/// (`sqlite3_create_collation`).
///
/// # Safety
///
/// See [`sqlite3_create_collation_v2`]; `x_destroy` is NULL here.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_create_collation(
    db: *mut sqlite3,
    name: *const c_char,
    text_rep: c_int,
    app_data: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_create_collation_inner(db, name, text_rep, app_data, x_compare) })
}

/// A collation-needed callback (`sqlite3_collation_needed`).
pub type CollationNeededCallback =
    unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_char);

/// Forwards unknown collation names to the C callback.
struct CollationNeededBridge {
    db: *mut sqlite3,
    callback: CollationNeededCallback,
    arg: *mut c_void,
    /// Whether the callback expects a UTF-16 name
    /// (`sqlite3_collation_needed16`).
    utf16: bool,
}

impl rusty_sqlite::storage::pager::CollationNeeded for CollationNeededBridge {
    fn collation_needed(&mut self, _database: &str, name: &str) {
        if self.utf16 {
            let mut units: Vec<u16> = name.encode_utf16().collect();
            units.push(0);
            // SAFETY: the callback and argument were registered by the C
            // caller and stay valid; the UTF-16 name is NUL-terminated.
            unsafe {
                (self.callback)(
                    self.arg,
                    self.db,
                    crate::SQLITE_UTF16,
                    units.as_ptr().cast(),
                );
            }
        } else {
            let name = CString::new(name).unwrap_or_default();
            // SAFETY: as above; the name is NUL-terminated UTF-8.
            unsafe { (self.callback)(self.arg, self.db, crate::SQLITE_UTF8, name.as_ptr()) };
        }
    }
}

/// Reinstalls the unknown-collation callback from the connection state.
pub(crate) fn refresh_collation_needed(db: &mut sqlite3) {
    let db_pointer = db as *mut sqlite3;
    let bridge = db
        .collation_needed
        .map(|(callback, arg, utf16)| CollationNeededBridge {
            db: db_pointer,
            callback,
            arg,
            utf16,
        });
    if let Some(pager) = db.pager.as_mut() {
        pager.set_collation_needed(bridge.map(|bridge| {
            Box::new(bridge) as Box<dyn rusty_sqlite::storage::pager::CollationNeeded>
        }));
    }
}

unsafe fn sqlite3_collation_needed_inner(
    db: *mut sqlite3,
    arg: *mut c_void,
    callback: Option<CollationNeededCallback>,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    db.collation_needed = callback.map(|callback| (callback, arg, false));
    refresh_collation_needed(db);
    SQLITE_OK
}

/// Registers a callback for unknown collations (`sqlite3_collation_needed`).
///
/// The callback is invoked with the connection, `SQLITE_UTF8` and the unknown
/// collation name; it is expected to register the collation with
/// `sqlite3_create_collation`. A NULL callback removes it.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must stay valid while it is registered.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_collation_needed(
    db: *mut sqlite3,
    arg: *mut c_void,
    callback: Option<CollationNeededCallback>,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_collation_needed_inner(db, arg, callback) })
}

unsafe fn sqlite3_collation_needed16_inner(
    db: *mut sqlite3,
    arg: *mut c_void,
    callback: Option<CollationNeededCallback>,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    db.collation_needed = callback.map(|callback| (callback, arg, true));
    refresh_collation_needed(db);
    SQLITE_OK
}

/// Registers a callback for unknown collations, with a UTF-16 name
/// (`sqlite3_collation_needed16`).
///
/// # Safety
///
/// See [`sqlite3_collation_needed`].
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_collation_needed16(
    db: *mut sqlite3,
    arg: *mut c_void,
    callback: Option<CollationNeededCallback>,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_collation_needed16_inner(db, arg, callback) })
}

/// Callback installed by [`sqlite3_overload_function`]: calling it is an
/// error, exactly like SQLite's `sqlite3InvalidFunction`.
unsafe extern "C" fn invalid_function(
    context: *mut sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut sqlite3_value,
) {
    // SAFETY: the context is live and its user data is the name registered by
    // sqlite3_overload_function (a NUL-terminated copy).
    let name = unsafe { crate::sqlite3_user_data(context) };
    let name = if name.is_null() {
        String::new()
    } else {
        // SAFETY: the pointer is a NUL-terminated string while registered.
        unsafe { CStr::from_ptr(name.cast()) }
            .to_string_lossy()
            .into_owned()
    };
    let message = CString::new(format!(
        "unable to use function {name} in the requested context"
    ))
    .unwrap_or_default();
    // SAFETY: context is live and the message outlives the call.
    unsafe { crate::sqlite3_result_error(context, message.as_ptr(), -1) };
}

unsafe fn sqlite3_overload_function_inner(
    db: *mut sqlite3,
    name: *const c_char,
    n_arg: c_int,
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
    if n_arg < -2 {
        db.set_error(SQLITE_MISUSE, "invalid function argument count");
        return SQLITE_MISUSE;
    }
    if db
        .functions
        .keys()
        .any(|(existing, count, _)| existing.eq_ignore_ascii_case(&name) && *count == n_arg)
    {
        return SQLITE_OK;
    }
    // `invalid_function` reads this copy through CStr::from_ptr, so it must
    // be NUL-terminated.
    let mut name_bytes = name.as_bytes().to_vec();
    name_bytes.push(0);
    let name_copy = crate::memory::alloc_bytes(&name_bytes);
    if name_copy.is_null() {
        return crate::SQLITE_NOMEM;
    }
    let name_c = CString::new(name).unwrap_or_default();
    // SAFETY: every pointer is valid; the copy is freed by the destructor
    // when the registration is replaced or the connection closes.
    unsafe {
        sqlite3_create_function_v2(
            db,
            name_c.as_ptr(),
            n_arg,
            crate::SQLITE_UTF8,
            name_copy.cast(),
            Some(invalid_function),
            None,
            None,
            Some(crate::memory::sqlite3_free),
        )
    }
}

/// Declares a function that may be overloaded for index use
/// (`sqlite3_overload_function`).
///
/// If a function with this name and argument count already exists, nothing
/// happens. Otherwise a placeholder is registered that raises
/// `unable to use function ... in the requested context` when called, so
/// expressions like `CREATE INDEX i ON t(f(x))` can prepare.
///
/// # Safety
///
/// `db` must be NULL or a live connection and `name` must be NULL or a valid
/// NUL-terminated string.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_overload_function(
    db: *mut sqlite3,
    name: *const c_char,
    n_arg: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_overload_function_inner(db, name, n_arg) })
}
