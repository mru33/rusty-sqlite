//! Incremental BLOB I/O: `sqlite3_blob_open` and friends.
//!
//! The engine has no page-level blob cursor, so a blob handle is implemented
//! over SQL: opening selects the column value for a rowid, reads serve the
//! cached bytes, and every write issues an `UPDATE ... RETURNING rowid` so the
//! change is immediately visible to other statements on the connection (and
//! participates in whatever transaction is open). Writes are therefore one
//! SQL statement each rather than an in-place page edit, but they are real
//! writes with real error reporting.
//!
//! Only ordinary rowid tables are addressable: the row is identified by
//! `rowid = ?`, so WITHOUT ROWID tables and views are refused by the engine's
//! own "no such column: rowid" error.

use core::ffi::{c_char, c_int, c_void};
use std::{ffi::CStr, str};

use rusty_sqlite::{
    exec::{executor, params::Params},
    storage::record::Value,
};

use crate::{
    SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, SQLITE_READONLY,
    db::sqlite3,
    error::{code_for, message_for},
};

/// An open blob handle, the C-side `sqlite3_blob`.
pub struct sqlite3_blob {
    db: *mut sqlite3,
    /// Schema-qualified, quoted table reference (empty prefix for main).
    table: String,
    /// Quoted column name.
    column: String,
    rowid: i64,
    data: Vec<u8>,
    readonly: bool,
}

/// Quotes an SQL identifier by doubling embedded double quotes.
fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Reads a required C string argument.
///
/// # Safety
///
/// `text` must be NULL or valid for `length` bytes / NUL-terminated.
unsafe fn required_str(text: *const c_char, what: &str) -> Result<String, String> {
    if text.is_null() {
        return Err(format!("{what} is NULL"));
    }
    // SAFETY: text is a valid C string per the caller contract.
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| format!("{what} is not valid UTF-8"))
}

impl sqlite3_blob {
    /// The table reference used in generated SQL.
    fn table_ref(&self) -> &str {
        &self.table
    }

    /// Reads the current column value for `self.rowid` into `self.data`.
    fn reload(&mut self, db: &mut sqlite3) -> c_int {
        let sql = format!(
            "SELECT {} FROM {} WHERE rowid = ?1",
            self.column,
            self.table_ref()
        );
        let mut params = Params::new();
        params.push(Value::Integer(self.rowid));
        let Some(pager) = db.pager.as_mut() else {
            db.set_error(SQLITE_MISUSE, "database connection is not open");
            return SQLITE_MISUSE;
        };
        match executor::execute_with_params(pager, &sql, &params) {
            Ok(result) => {
                let Some(value) = result.rows.first().and_then(|row| row.first()) else {
                    db.set_error(SQLITE_ERROR, "no such rowid");
                    return SQLITE_ERROR;
                };
                match blob_bytes(value) {
                    Some(bytes) => {
                        self.data = bytes;
                        SQLITE_OK
                    }
                    None => {
                        db.set_error(SQLITE_ERROR, "cannot open value of this type");
                        SQLITE_ERROR
                    }
                }
            }
            Err(err) => {
                let code = code_for(&err);
                db.set_error(code, message_for(&err));
                code
            }
        }
    }
}

/// The byte content of a value usable as a blob, or `None`.
fn blob_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Blob(bytes) => Some(bytes.clone()),
        Value::Text(text) => Some(text.as_bytes().to_vec()),
        Value::Null | Value::Integer(_) | Value::Real(_) => None,
    }
}

unsafe fn sqlite3_blob_open_inner(
    db: *mut sqlite3,
    z_db: *const c_char,
    z_table: *const c_char,
    z_column: *const c_char,
    i_row: i64,
    flags: c_int,
    pp_blob: *mut *mut sqlite3_blob,
) -> c_int {
    if !pp_blob.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pp_blob = core::ptr::null_mut() };
    }
    if db.is_null() || pp_blob.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db_ref = unsafe { &mut *db };
    if flags & !1 != 0 {
        db_ref.set_error(SQLITE_ERROR, "invalid blob open flags");
        return SQLITE_ERROR;
    }
    let readonly = flags & 1 != 0;
    // SAFETY: the name pointers are NULL or valid C strings.
    let schema = unsafe {
        if z_db.is_null() {
            Ok(String::new())
        } else {
            required_str(z_db, "database name")
        }
    };
    // SAFETY: the name pointers are NULL or valid C strings.
    let (schema, table, column) = unsafe {
        (
            schema,
            required_str(z_table, "table name"),
            required_str(z_column, "column name"),
        )
    };
    let (schema, table, column) = match (schema, table, column) {
        (Ok(schema), Ok(table), Ok(column)) => (schema, table, column),
        (Err(message), _, _) | (_, Err(message), _) | (_, _, Err(message)) => {
            db_ref.set_error(SQLITE_ERROR, message);
            return SQLITE_ERROR;
        }
    };
    let Some(pager) = db_ref.pager.as_ref() else {
        db_ref.set_error(SQLITE_MISUSE, "database connection is not open");
        return SQLITE_MISUSE;
    };
    if !readonly && !pager.is_writable() {
        db_ref.set_error(SQLITE_READONLY, "attempt to write a readonly database");
        return SQLITE_READONLY;
    }

    let table_ref = if schema.is_empty() || schema.eq_ignore_ascii_case("main") {
        quote_identifier(&table)
    } else {
        format!("{}.{}", quote_identifier(&schema), quote_identifier(&table))
    };
    let mut handle = Box::new(sqlite3_blob {
        db,
        table: table_ref,
        column: quote_identifier(&column),
        rowid: i_row,
        data: Vec::new(),
        readonly,
    });
    let code = handle.reload(db_ref);
    if code != SQLITE_OK {
        return code;
    }
    // SAFETY: the handle came from Box::into_raw and is registered on the
    // connection until sqlite3_blob_close.
    let raw = Box::into_raw(handle);
    db_ref.blobs.push(raw);
    // SAFETY: pp_blob is non-null and writable per the caller contract.
    unsafe { *pp_blob = raw };
    SQLITE_OK
}

/// Opens a blob handle on a column value (`sqlite3_blob_open`).
///
/// `flags` is 0 for read/write or 1 for read-only. `i_row` is the rowid of the
/// row. Returns an error when the row or column does not exist, the value is
/// not BLOB/TEXT, or the database is read-only for a writable handle.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `z_db`, `z_table` and `z_column`
/// must be NULL or valid NUL-terminated strings; `pp_blob` must be NULL or
/// writable for one pointer.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_blob_open(
    db: *mut sqlite3,
    z_db: *const c_char,
    z_table: *const c_char,
    z_column: *const c_char,
    i_row: i64,
    flags: c_int,
    pp_blob: *mut *mut sqlite3_blob,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_blob_open_inner(db, z_db, z_table, z_column, i_row, flags, pp_blob) })
}

/// Looks up a live blob handle, or `None` for NULL.
///
/// # Safety
///
/// `blob` must be NULL or a live handle.
unsafe fn blob_mut<'a>(blob: *mut sqlite3_blob) -> Option<&'a mut sqlite3_blob> {
    if blob.is_null() {
        None
    } else {
        // SAFETY: non-null and valid per the caller contract.
        Some(unsafe { &mut *blob })
    }
}

unsafe fn sqlite3_blob_read_inner(
    blob: *mut sqlite3_blob,
    buffer: *mut c_void,
    n: c_int,
    i_offset: c_int,
) -> c_int {
    // SAFETY: blob is NULL or valid per the caller contract.
    let Some(blob) = (unsafe { blob_mut(blob) }) else {
        return SQLITE_MISUSE;
    };
    if n < 0 || i_offset < 0 {
        return SQLITE_ERROR;
    }
    let (Ok(n), Ok(offset)) = (usize::try_from(n), usize::try_from(i_offset)) else {
        return SQLITE_ERROR;
    };
    let Some(end) = offset.checked_add(n) else {
        return SQLITE_ERROR;
    };
    if end > blob.data.len() {
        return SQLITE_ERROR;
    }
    if n > 0 && buffer.is_null() {
        return SQLITE_MISUSE;
    }
    if n > 0 {
        // SAFETY: the range is inside blob.data and buffer has n writable
        // bytes per the caller contract.
        unsafe {
            core::ptr::copy_nonoverlapping(blob.data.as_ptr().add(offset), buffer.cast::<u8>(), n);
        }
    }
    SQLITE_OK
}

/// Reads bytes from a blob (`sqlite3_blob_read`).
///
/// # Safety
///
/// `blob` must be a live handle and `buffer` must be writable for `n` bytes.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_blob_read(
    blob: *mut sqlite3_blob,
    buffer: *mut c_void,
    n: c_int,
    i_offset: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_blob_read_inner(blob, buffer, n, i_offset) })
}

unsafe fn sqlite3_blob_write_inner(
    blob: *mut sqlite3_blob,
    buffer: *const c_void,
    n: c_int,
    i_offset: c_int,
) -> c_int {
    // SAFETY: blob is NULL or valid per the caller contract.
    let Some(blob) = (unsafe { blob_mut(blob) }) else {
        return SQLITE_MISUSE;
    };
    if blob.readonly {
        return SQLITE_READONLY;
    }
    if n < 0 || i_offset < 0 {
        return SQLITE_ERROR;
    }
    let (Ok(n), Ok(offset)) = (usize::try_from(n), usize::try_from(i_offset)) else {
        return SQLITE_ERROR;
    };
    let Some(end) = offset.checked_add(n) else {
        return SQLITE_ERROR;
    };
    if end > blob.data.len() {
        return SQLITE_ERROR;
    }
    if n > 0 && buffer.is_null() {
        return SQLITE_MISUSE;
    }
    if n > 0 {
        // SAFETY: the range is inside blob.data and buffer has n readable
        // bytes per the caller contract.
        unsafe {
            core::ptr::copy_nonoverlapping(
                buffer.cast::<u8>(),
                blob.data.as_mut_ptr().add(offset),
                n,
            );
        }
    }
    // SAFETY: db outlives the blob per the C API contract.
    let db = unsafe { &mut *blob.db };
    let sql = format!(
        "UPDATE {} SET {} = ?1 WHERE rowid = ?2 RETURNING rowid",
        blob.table, blob.column
    );
    let mut params = Params::new();
    params.push(Value::Blob(blob.data.clone()));
    params.push(Value::Integer(blob.rowid));
    let Some(pager) = db.pager.as_mut() else {
        db.set_error(SQLITE_MISUSE, "database connection is not open");
        return SQLITE_MISUSE;
    };
    match executor::execute_with_params(pager, &sql, &params) {
        Ok(result) if !result.rows.is_empty() => SQLITE_OK,
        Ok(_) => {
            db.set_error(SQLITE_ERROR, "no such rowid");
            SQLITE_ERROR
        }
        Err(err) => {
            let code = code_for(&err);
            db.set_error(code, message_for(&err));
            code
        }
    }
}

/// Writes bytes to a blob (`sqlite3_blob_write`).
///
/// The write is applied with an `UPDATE ... RETURNING rowid`, so it is visible
/// immediately and fails cleanly when the row disappeared.
///
/// # Safety
///
/// `blob` must be a live handle and `buffer` must be readable for `n` bytes.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_blob_write(
    blob: *mut sqlite3_blob,
    buffer: *const c_void,
    n: c_int,
    i_offset: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_blob_write_inner(blob, buffer, n, i_offset) })
}

unsafe fn sqlite3_blob_bytes_inner(blob: *mut sqlite3_blob) -> c_int {
    // SAFETY: blob is NULL or valid per the caller contract.
    let Some(blob) = (unsafe { blob_mut(blob) }) else {
        return 0;
    };
    c_int::try_from(blob.data.len()).unwrap_or(c_int::MAX)
}

/// Size in bytes of a blob (`sqlite3_blob_bytes`).
///
/// # Safety
///
/// `blob` must be NULL or a live handle.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_blob_bytes(blob: *mut sqlite3_blob) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_blob_bytes_inner(blob) })
}

unsafe fn sqlite3_blob_close_inner(blob: *mut sqlite3_blob) -> c_int {
    if blob.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: blob came from Box::into_raw and is closed once.
    let handle = unsafe { Box::from_raw(blob) };
    let db = handle.db;
    drop(handle);
    if !db.is_null() {
        // SAFETY: the connection outlives the blob per the C API contract.
        let db_ref = unsafe { &mut *db };
        db_ref.blobs.retain(|entry| *entry != blob);
        // A connection closed with sqlite3_close_v2 is freed when its last
        // blob handle goes away.
        // SAFETY: db is still live (zombie) or an ordinary open connection.
        unsafe { crate::db::finish_zombie(db) };
    }
    SQLITE_OK
}

/// Closes a blob handle (`sqlite3_blob_close`).
///
/// Returns `SQLITE_OK`; every write has already been applied.
///
/// # Safety
///
/// `blob` must be NULL or a handle from [`sqlite3_blob_open`] that has not been
/// closed yet.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_blob_close(blob: *mut sqlite3_blob) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_blob_close_inner(blob) })
}

unsafe fn sqlite3_blob_reopen_inner(blob: *mut sqlite3_blob, rowid: i64) -> c_int {
    // SAFETY: blob is NULL or valid per the caller contract.
    let Some(blob) = (unsafe { blob_mut(blob) }) else {
        return SQLITE_MISUSE;
    };
    blob.rowid = rowid;
    // SAFETY: db outlives the blob per the C API contract.
    let db = unsafe { &mut *blob.db };
    blob.reload(db)
}

/// Moves a blob handle to a different row (`sqlite3_blob_reopen`).
///
/// # Safety
///
/// `blob` must be a live handle.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_blob_reopen(blob: *mut sqlite3_blob, rowid: i64) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_blob_reopen_inner(blob, rowid) })
}
