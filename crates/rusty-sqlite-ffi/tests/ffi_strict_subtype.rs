//! ABI tests for the `STRICT_SUBTYPE` compile option.
//!
//! With `STRICT_SUBTYPE` enabled, a C function that calls
//! `sqlite3_result_subtype()` must have been registered with the
//! `SQLITE_RESULT_SUBTYPE` property; otherwise SQLite raises the
//! "misuse of sqlite3_result_subtype()" error.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_ERROR, SQLITE_OK, SQLITE_RESULT_SUBTYPE, SQLITE_ROW, SQLITE_UTF8, sqlite3,
    sqlite3_close, sqlite3_column_int, sqlite3_compileoption_used, sqlite3_context,
    sqlite3_create_function_v2, sqlite3_errmsg, sqlite3_exec, sqlite3_finalize, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_result_int, sqlite3_result_subtype, sqlite3_step, sqlite3_stmt,
    sqlite3_value,
};

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

unsafe fn open_memory() -> *mut sqlite3 {
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = c(":memory:");
    // SAFETY: name is a valid C string and db is writable.
    assert_eq!(unsafe { sqlite3_open(name.as_ptr(), &mut db) }, SQLITE_OK);
    db
}

unsafe fn exec(db: *mut sqlite3, sql: &str) -> i32 {
    let sql = c(sql);
    // SAFETY: db is live, sql is NUL-terminated, no callback/errmsg.
    unsafe { sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) }
}

fn errmsg(db: *mut sqlite3) -> String {
    // SAFETY: db is live and sqlite3_errmsg returns a NUL-terminated string.
    unsafe { CStr::from_ptr(sqlite3_errmsg(db)) }
        .to_string_lossy()
        .into_owned()
}

unsafe fn scalar_int(db: *mut sqlite3, sql: &str) -> i64 {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live and was just prepared.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a current row with an integer column.
    let value = i64::from(unsafe { sqlite3_column_int(stmt, 0) });
    // SAFETY: stmt is live and finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);
    value
}

unsafe extern "C" fn subtype_result(
    context: *mut sqlite3_context,
    _argc: core::ffi::c_int,
    _argv: *mut *mut sqlite3_value,
) {
    // SAFETY: context is the live invocation context.
    unsafe {
        sqlite3_result_subtype(context, 1);
        sqlite3_result_int(context, 7);
    }
}

#[test]
fn strict_subtype_is_reported() {
    let option = c("STRICT_SUBTYPE");
    // SAFETY: option is a valid NUL-terminated string.
    assert_eq!(unsafe { sqlite3_compileoption_used(option.as_ptr()) }, 1);
}

#[test]
fn subtype_requires_the_result_subtype_property() {
    let name = c("bad_subtype");
    // SAFETY: handles come from the API and the callback is valid forever.
    unsafe {
        let db = open_memory();
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                0,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(subtype_result),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(exec(db, "SELECT bad_subtype()"), SQLITE_ERROR);
        assert_eq!(
            errmsg(db),
            "misuse of sqlite3_result_subtype() by bad_subtype()"
        );

        // Re-registering the same function with the property replaces the
        // registration (the property is a flag, not part of the name/arity).
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                0,
                SQLITE_UTF8 | SQLITE_RESULT_SUBTYPE,
                ptr::null_mut(),
                Some(subtype_result),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(scalar_int(db, "SELECT bad_subtype()"), 7);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn result_subtype_property_allows_subtype_calls() {
    let name = c("good_subtype");
    // SAFETY: handles come from the API and the callback is valid forever.
    unsafe {
        let db = open_memory();
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                0,
                SQLITE_UTF8 | SQLITE_RESULT_SUBTYPE,
                ptr::null_mut(),
                Some(subtype_result),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(scalar_int(db, "SELECT good_subtype()"), 7);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
