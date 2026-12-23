//! ABI tests for the encoding/text surface: UTF-16 open and prepare
//! variants, errmsg16 and the UTF-16 column metadata accessors.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_OK, SQLITE_ROW, SQLITE_UTF8, sqlite3, sqlite3_close, sqlite3_column_database_name16,
    sqlite3_column_int, sqlite3_create_function16, sqlite3_errmsg16, sqlite3_finalize,
    sqlite3_open16, sqlite3_prepare_v2, sqlite3_prepare_v3, sqlite3_prepare16,
    sqlite3_prepare16_v2, sqlite3_prepare16_v3, sqlite3_step, sqlite3_stmt, sqlite3_value_encoding,
    sqlite3_value_frombind, sqlite3_value_nochange,
};

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

/// NUL-terminated UTF-16 in native byte order.
fn utf16(text: &str) -> Vec<u8> {
    let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_ne_bytes).collect();
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

fn decode_utf16(pointer: *const std::ffi::c_void) -> String {
    assert!(!pointer.is_null());
    let mut units = Vec::new();
    let mut index = 0usize;
    loop {
        // SAFETY: the API returns a NUL-terminated UTF-16 string.
        let unit = unsafe { pointer.cast::<u16>().add(index).read() };
        if unit == 0 {
            break;
        }
        units.push(unit);
        index += 1;
    }
    String::from_utf16(&units).unwrap()
}

#[test]
fn open16_accepts_a_utf16_filename() {
    let name = utf16(":memory:");
    let mut db: *mut sqlite3 = ptr::null_mut();
    // SAFETY: name is a NUL-terminated UTF-16 string and db is writable.
    assert_eq!(
        unsafe { sqlite3_open16(name.as_ptr().cast(), &mut db) },
        SQLITE_OK
    );
    assert!(!db.is_null());
    // SAFETY: db comes from open16 and is closed once.
    assert_eq!(unsafe { sqlite3_close(db) }, SQLITE_OK);
}

#[test]
fn prepare16_variants_and_tail() {
    let sql = utf16("SELECT 42; SELECT 7;");
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    let mut tail: *const std::ffi::c_void = ptr::null();
    // SAFETY: sql is UTF-16 and the outputs are writable locals.
    assert_eq!(
        unsafe {
            sqlite3_prepare16(
                ptr::null_mut(),
                sql.as_ptr().cast(),
                -1,
                &mut stmt,
                ptr::null_mut(),
            )
        },
        rusty_sqlite_ffi::SQLITE_MISUSE
    );
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = utf16(":memory:");
    // SAFETY: name is UTF-16 and db is writable.
    assert_eq!(
        unsafe { sqlite3_open16(name.as_ptr().cast(), &mut db) },
        SQLITE_OK
    );

    // SAFETY: db is live, sql is UTF-16, outputs are writable.
    assert_eq!(
        unsafe { sqlite3_prepare16_v2(db, sql.as_ptr().cast(), -1, &mut stmt, &mut tail) },
        SQLITE_OK
    );
    assert!(!tail.is_null());
    // The tail must point at the second statement.
    assert_eq!(decode_utf16(tail), " SELECT 7;");
    // SAFETY: stmt is live.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a row.
    assert_eq!(unsafe { sqlite3_column_int(stmt, 0) }, 42);
    // SAFETY: stmt is finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);

    let mut second: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: tail is inside sql; second is writable.
    assert_eq!(
        unsafe { sqlite3_prepare16_v3(db, tail, -1, 0, &mut second, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: second is live.
    assert_eq!(unsafe { sqlite3_step(second) }, SQLITE_ROW);
    // SAFETY: second has a row.
    assert_eq!(unsafe { sqlite3_column_int(second, 0) }, 7);
    // SAFETY: second is finalized once.
    assert_eq!(unsafe { sqlite3_finalize(second) }, SQLITE_OK);
    // SAFETY: db is closed once.
    assert_eq!(unsafe { sqlite3_close(db) }, SQLITE_OK);
}

#[test]
fn prepare_aliases_and_errmsg16() {
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = utf16(":memory:");
    // SAFETY: name is UTF-16 and db is writable.
    assert_eq!(
        unsafe { sqlite3_open16(name.as_ptr().cast(), &mut db) },
        SQLITE_OK
    );
    let sql = c("SELECT 1");
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v3(db, sql.as_ptr(), -1, 0, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);

    let bad = c("SELEC 1");
    // SAFETY: db is live and bad is a C string.
    assert_ne!(
        unsafe { sqlite3_prepare_v2(db, bad.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: db is live.
    let message = decode_utf16(unsafe { sqlite3_errmsg16(db) });
    assert!(!message.is_empty());
    // SAFETY: db is closed once.
    assert_eq!(unsafe { sqlite3_close(db) }, SQLITE_OK);
}

#[test]
fn bind_text64_accepts_utf16_and_zeroblob64_honours_the_limit() {
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = utf16(":memory:");
    // SAFETY: name is UTF-16 and db is writable.
    assert_eq!(
        unsafe { sqlite3_open16(name.as_ptr().cast(), &mut db) },
        SQLITE_OK
    );
    let sql = c("SELECT ?1");
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    let text = "héllo";
    let units: Vec<u8> = text.encode_utf16().flat_map(u16::to_ne_bytes).collect();
    // SAFETY: units holds the UTF-16 bytes; stmt is live.
    assert_eq!(
        unsafe {
            rusty_sqlite_ffi::sqlite3_bind_text64(
                stmt,
                1,
                units.as_ptr().cast(),
                units.len() as u64,
                None,
                rusty_sqlite_ffi::SQLITE_UTF16 as u8,
            )
        },
        SQLITE_OK
    );
    // SAFETY: stmt is live.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a row and column 0 is text.
    let bound = unsafe { CStr::from_ptr(rusty_sqlite_ffi::sqlite3_column_text(stmt, 0)) }
        .to_str()
        .unwrap();
    assert_eq!(bound, text);
    // SAFETY: stmt is finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);

    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, c("SELECT ?1").as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: db and stmt are live.
    unsafe {
        rusty_sqlite_ffi::sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_LENGTH, 16);
        assert_eq!(
            rusty_sqlite_ffi::sqlite3_bind_zeroblob64(stmt, 1, 64),
            rusty_sqlite_ffi::SQLITE_TOOBIG
        );
        assert_eq!(
            rusty_sqlite_ffi::sqlite3_bind_zeroblob64(stmt, 1, 8),
            SQLITE_OK
        );
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn column_database_name16_and_value_metadata() {
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = utf16(":memory:");
    // SAFETY: name is UTF-16 and db is writable.
    assert_eq!(
        unsafe { sqlite3_open16(name.as_ptr().cast(), &mut db) },
        SQLITE_OK
    );
    let sql = c("SELECT 1");
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a row and column 0.
    assert_eq!(
        decode_utf16(unsafe { sqlite3_column_database_name16(stmt, 0) }),
        "main"
    );
    // SAFETY: stmt is finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);

    // SAFETY: NULL values are accepted by all accessors.
    unsafe {
        assert_eq!(sqlite3_value_encoding(ptr::null_mut()), SQLITE_UTF8);
        assert_eq!(sqlite3_value_frombind(ptr::null_mut()), 0);
        assert_eq!(sqlite3_value_nochange(ptr::null_mut()), 0);
    }

    // Registering a UTF-16 named function succeeds (dispatch is a separate gap).
    let function = utf16("myfunc");
    // SAFETY: db is live and function is a UTF-16 name.
    assert_eq!(
        unsafe {
            sqlite3_create_function16(
                db,
                function.as_ptr().cast(),
                0,
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
                None,
            )
        },
        SQLITE_OK
    );
    // SAFETY: db is closed once.
    assert_eq!(unsafe { sqlite3_close(db) }, SQLITE_OK);
}
