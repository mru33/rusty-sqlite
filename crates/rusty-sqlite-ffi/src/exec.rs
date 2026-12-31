//! `sqlite3_exec`: run a batch of SQL statements with an optional row
//! callback.
//!
//! Implemented on top of the prepare/step/finalize API so it shares exactly
//! the same statement splitting and error handling.

use core::ffi::{c_char, c_int, c_void};
use std::{ffi::CStr, ptr};

use crate::{
    SQLITE_ABORT, SQLITE_DONE, SQLITE_MISUSE, SQLITE_OK, SQLITE_ROW,
    db::{sqlite3, sqlite3_errmsg},
    error::cstring,
    memory::alloc_bytes,
    stmt::{
        sqlite3_column_count, sqlite3_column_name, sqlite3_column_text, sqlite3_finalize,
        sqlite3_prepare_v2, sqlite3_step, sqlite3_stmt,
    },
};

/// The row callback of [`sqlite3_exec`].
pub type ExecCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

/// Stores the connection's current error message in `*errmsg`.
///
/// The copy is allocated by this crate and must be released with
/// [`crate::sqlite3_free`], matching SQLite's contract.
///
/// # Safety
///
/// `db` must be a live connection and `errmsg` must be NULL or writable.
unsafe fn set_errmsg(db: *mut sqlite3, errmsg: *mut *mut c_char) {
    if errmsg.is_null() {
        return;
    }
    // SAFETY: db is live per the caller contract.
    let message = unsafe { CStr::from_ptr(sqlite3_errmsg(db)) }.to_string_lossy();
    // SAFETY: errmsg is non-null and writable per the caller contract.
    unsafe {
        *errmsg = alloc_bytes(cstring(message.as_ref()).as_bytes_with_nul());
    }
}

/// Runs every statement in `sql`, calling `callback` for each result row
/// (`sqlite3_exec`).
///
/// Returns `SQLITE_ABORT` if the callback asks to stop by returning non-zero,
/// otherwise the first error code. On error (or abort) `*errmsg`, when not
/// NULL, receives a message the caller frees with `sqlite3_free`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `sql` must be NULL or a valid
/// NUL-terminated string; `callback` must be NULL or a valid function pointer;
/// `errmsg` must be NULL or point to writable storage for one pointer.
unsafe fn sqlite3_exec_inner(
    db: *mut sqlite3,
    sql: *const c_char,
    callback: ExecCallback,
    arg: *mut c_void,
    errmsg: *mut *mut c_char,
) -> c_int {
    if !errmsg.is_null() {
        // SAFETY: errmsg is writable per the caller contract.
        unsafe { *errmsg = ptr::null_mut() };
    }
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    if sql.is_null() {
        // SAFETY: db is live.
        unsafe { set_errmsg(db, errmsg) };
        return SQLITE_MISUSE;
    }

    let mut remaining: *const c_char = sql;
    loop {
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        let mut tail: *const c_char = ptr::null();
        // SAFETY: db is live, remaining is a valid NUL-terminated string, and
        // both out-pointers are writable locals.
        let rc = unsafe { sqlite3_prepare_v2(db, remaining, -1, &mut stmt, &mut tail) };
        if rc != SQLITE_OK {
            // SAFETY: db is live, errmsg is NULL or writable.
            unsafe { set_errmsg(db, errmsg) };
            return rc;
        }
        if stmt.is_null() {
            if tail.is_null() || tail == remaining || unsafe { *tail } == 0 {
                return SQLITE_OK;
            }
            remaining = tail;
            continue;
        }

        loop {
            // SAFETY: stmt is live until finalize below.
            let rc = unsafe { sqlite3_step(stmt) };
            if rc == SQLITE_ROW {
                if let Some(callback) = callback {
                    // Record the active statement on the connection before
                    // handing control to C: the callback may rediscover it
                    // (sqlite3_next_stmt) and finalize it, freeing it.
                    // Save any outer exec's state so a nested sqlite3_exec
                    // from inside the callback restores it on return.
                    // SAFETY: db is live per the caller contract.
                    let (prev_active, prev_finalized) = unsafe {
                        (
                            (*db).exec_active_stmt,
                            (*db).exec_stmt_finalized,
                        )
                    };
                    // SAFETY: db is live.
                    unsafe {
                        (*db).exec_active_stmt = stmt;
                        (*db).exec_stmt_finalized = false;
                    }
                    // SAFETY: stmt has a current row.
                    let count = unsafe { sqlite3_column_count(stmt) };
                    let width = usize::try_from(count).unwrap_or(0);
                    let mut names: Vec<*mut c_char> = Vec::with_capacity(width);
                    let mut values: Vec<*mut c_char> = Vec::with_capacity(width);
                    for index in 0..count {
                        // SAFETY: index is in range; pointers stay valid until
                        // the next step, and the callback runs before that.
                        unsafe {
                            names.push(sqlite3_column_name(stmt, index).cast_mut());
                            values.push(sqlite3_column_text(stmt, index).cast_mut());
                        }
                    }
                    // SAFETY: the callback is a valid function pointer per the
                    // caller contract; arrays have exactly `count` entries.
                    let stop =
                        unsafe { callback(arg, count, names.as_mut_ptr(), values.as_mut_ptr()) };
                    // The callback may have finalized stmt (freeing it), so
                    // only the connection-owned flags may be consulted here;
                    // never touch stmt until this check passes.
                    // SAFETY: db outlives stmt per the caller contract.
                    let finalized_by_callback = unsafe {
                        (*db).exec_active_stmt == stmt && (*db).exec_stmt_finalized
                    };
                    // Restore the outer exec's tracking (or clear ours) so
                    // sqlite3_finalize below does not flag our own finalize.
                    // SAFETY: db is live.
                    unsafe {
                        (*db).exec_active_stmt = prev_active;
                        (*db).exec_stmt_finalized = prev_finalized;
                    }
                    if finalized_by_callback {
                        // stmt is already freed; do not step/finalize it.
                        // Remaining statements in the batch are skipped.
                        if stop != 0 {
                            // SAFETY: db is live.
                            unsafe {
                                (*db).set_error(
                                    SQLITE_ABORT,
                                    "callback requested query abort",
                                )
                            };
                            return SQLITE_ABORT;
                        }
                        return SQLITE_OK;
                    }
                    if stop != 0 {
                        // SAFETY: stmt is live and finalized once; db is live.
                        unsafe {
                            sqlite3_finalize(stmt);
                            (*db).set_error(SQLITE_ABORT, "callback requested query abort");
                        }
                        return SQLITE_ABORT;
                    }
                }
            } else if rc == SQLITE_DONE {
                break;
            } else {
                // SAFETY: stmt is live and finalized once; db is live. Clear
                // our tracking first (only if it still names this stmt, so
                // an outer exec's marker is preserved) so finalize does not
                // flag db.exec_stmt_finalized.
                unsafe {
                    if (*db).exec_active_stmt == stmt {
                        (*db).exec_active_stmt = ptr::null_mut();
                        (*db).exec_stmt_finalized = false;
                    }
                    sqlite3_finalize(stmt);
                    set_errmsg(db, errmsg);
                }
                return rc;
            }
        }
        // SAFETY: stmt is live and finalized once; db is live. Clear our
        // tracking first (only if it still names this stmt) as above.
        unsafe {
            if (*db).exec_active_stmt == stmt {
                (*db).exec_active_stmt = ptr::null_mut();
                (*db).exec_stmt_finalized = false;
            }
            sqlite3_finalize(stmt)
        };
        if tail.is_null() || unsafe { *tail } == 0 {
            return SQLITE_OK;
        }
        remaining = tail;
    }
}


/// Panic-guarded `sqlite3_exec` entry point. A Rust panic from the engine is
/// converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_exec_inner`:
/// `db` must be NULL or a live connection, `sql` must be NULL or a valid
/// NUL-terminated string, `callback` must be NULL or a valid function
/// pointer, and `errmsg` must be NULL or point to writable storage for one
/// pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_exec(
    db: *mut sqlite3,
    sql: *const c_char,
    callback: ExecCallback,
    arg: *mut c_void,
    errmsg: *mut *mut c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_exec_inner(db, sql, callback, arg, errmsg)
    })
}
