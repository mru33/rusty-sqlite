//! Regression tests for FFI handle lifetime and destructor contracts.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};

use rusty_sqlite_ffi::{
    SQLITE_BUSY, SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, SQLITE_RANGE, SQLITE_ROW, SQLITE_UTF16LE,
    SQLITE_UTF8, sqlite3, sqlite3_backup, sqlite3_backup_finish, sqlite3_backup_init,
    sqlite3_backup_step, sqlite3_bind_blob, sqlite3_bind_blob64, sqlite3_bind_pointer,
    sqlite3_bind_text, sqlite3_bind_text16, sqlite3_bind_text64, sqlite3_blob, sqlite3_blob_bytes,
    sqlite3_blob_close, sqlite3_blob_open, sqlite3_close, sqlite3_close_v2, sqlite3_column_text,
    sqlite3_config, sqlite3_context, sqlite3_create_function_v2, sqlite3_errmsg, sqlite3_exec,
    sqlite3_finalize, sqlite3_log, sqlite3_open, sqlite3_overload_function,
    sqlite3_prepare_v2, sqlite3_reset, sqlite3_result_blob, sqlite3_result_blob64,
    sqlite3_result_text, sqlite3_result_text16, sqlite3_result_text64, sqlite3_session,
    sqlite3_step, sqlite3_stmt, sqlite3_value, sqlite3_value_int, sqlite3session_create,
    sqlite3session_delete, sqlite3session_enable, SQLITE_CONFIG_LOG,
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

unsafe fn exec(db: *mut sqlite3, sql: &str) -> c_int {
    let sql = c(sql);
    // SAFETY: db is live, sql is NUL-terminated, no callback/errmsg.
    unsafe { sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) }
}

unsafe fn prepare(db: *mut sqlite3, sql: &str) -> *mut sqlite3_stmt {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    stmt
}

#[test]
fn close_is_busy_while_blob_is_open() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(
                db,
                "CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB); \
                 INSERT INTO t VALUES(1, x'0102')"
            ),
            SQLITE_OK
        );
        let mut blob: *mut sqlite3_blob = ptr::null_mut();
        let table = c("t");
        let column = c("b");
        assert_eq!(
            sqlite3_blob_open(
                db,
                ptr::null(),
                table.as_ptr(),
                column.as_ptr(),
                1,
                0,
                &mut blob
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_close(db), SQLITE_BUSY);
        // The handle is still valid after the refused close.
        assert_eq!(sqlite3_blob_bytes(blob), 2);
        assert_eq!(sqlite3_blob_close(blob), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn close_is_busy_while_backup_is_live() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let source = open_memory();
        assert_eq!(
            exec(
                source,
                "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1),(2)"
            ),
            SQLITE_OK
        );
        let dest = open_memory();
        let backup: *mut sqlite3_backup =
            sqlite3_backup_init(dest, ptr::null(), source, ptr::null());
        assert!(!backup.is_null());
        assert_eq!(sqlite3_close(dest), SQLITE_BUSY);
        assert_eq!(sqlite3_close(source), SQLITE_BUSY);
        assert_eq!(sqlite3_backup_step(backup, -1), rusty_sqlite_ffi::SQLITE_DONE);
        assert_eq!(sqlite3_backup_finish(backup), SQLITE_OK);
        assert_eq!(sqlite3_close(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(source), SQLITE_OK);
    }
}

#[test]
fn close_is_busy_while_session_is_live() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let main = c("main");
        let mut session: *mut sqlite3_session = ptr::null_mut();
        assert_eq!(
            sqlite3session_create(db, main.as_ptr(), &mut session),
            SQLITE_OK
        );
        assert!(!session.is_null());
        assert_eq!(sqlite3_close(db), SQLITE_BUSY);
        sqlite3session_delete(session);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn close_v2_defers_until_blob_and_backup_and_session_are_gone() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        // Blob plus statement: finalizing the statement must not free the
        // connection while the blob is still open.
        let db = open_memory();
        assert_eq!(
            exec(
                db,
                "CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB); \
                 INSERT INTO t VALUES(1, x'0102')"
            ),
            SQLITE_OK
        );
        let mut blob: *mut sqlite3_blob = ptr::null_mut();
        let table = c("t");
        let column = c("b");
        assert_eq!(
            sqlite3_blob_open(
                db,
                ptr::null(),
                table.as_ptr(),
                column.as_ptr(),
                1,
                0,
                &mut blob
            ),
            SQLITE_OK
        );
        let stmt = prepare(db, "SELECT 1");
        assert_eq!(sqlite3_close_v2(db), SQLITE_OK);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_blob_bytes(blob), 2);
        assert_eq!(sqlite3_blob_close(blob), SQLITE_OK);

        // Backup on two connections.
        let source = open_memory();
        let dest = open_memory();
        let backup: *mut sqlite3_backup =
            sqlite3_backup_init(dest, ptr::null(), source, ptr::null());
        assert!(!backup.is_null());
        assert_eq!(sqlite3_close_v2(dest), SQLITE_OK);
        assert_eq!(sqlite3_close_v2(source), SQLITE_OK);
        assert_eq!(sqlite3_backup_step(backup, -1), rusty_sqlite_ffi::SQLITE_DONE);
        assert_eq!(sqlite3_backup_finish(backup), SQLITE_OK);

        // Session.
        let db = open_memory();
        let main = c("main");
        let mut session: *mut sqlite3_session = ptr::null_mut();
        assert_eq!(
            sqlite3session_create(db, main.as_ptr(), &mut session),
            SQLITE_OK
        );
        assert_eq!(sqlite3_close_v2(db), SQLITE_OK);
        assert_eq!(sqlite3session_enable(session, -1), 1);
        sqlite3session_delete(session);
    }
}

#[test]
fn overload_function_error_message_is_exact_and_known_function_is_kept() {
    unsafe extern "C" fn square(
        context: *mut sqlite3_context,
        argc: c_int,
        argv: *mut *mut sqlite3_value,
    ) {
        let mut value = 0;
        if argc == 1 && !argv.is_null() {
            // SAFETY: the engine passes argc valid argument pointers.
            value = unsafe { rusty_sqlite_ffi::sqlite3_value_int64(*argv) };
        }
        // SAFETY: context is the live invocation context.
        unsafe { rusty_sqlite_ffi::sqlite3_result_int64(context, value * value) };
    }

    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let unknown = c("overloaded_function_with_a_long_name");
        assert_eq!(sqlite3_overload_function(db, unknown.as_ptr(), 1), SQLITE_OK);
        assert_eq!(
            exec(db, "SELECT overloaded_function_with_a_long_name(1)"),
            SQLITE_ERROR
        );
        let message = CStr::from_ptr(sqlite3_errmsg(db))
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            message,
            "unable to use function overloaded_function_with_a_long_name in the requested context"
        );

        // An existing function is not replaced by the placeholder.
        let known = c("known_square");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                known.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(square),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_overload_function(db, known.as_ptr(), 1), SQLITE_OK);
        assert_eq!(exec(db, "SELECT known_square(4)"), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static BIND_DESTROYS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn destroy_bind(_pointer: *mut c_void) {
    BIND_DESTROYS.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn bind_text_and_blob_variants_invoke_custom_destructors() {
    BIND_DESTROYS.store(0, Ordering::SeqCst);
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let stmt = prepare(db, "SELECT ?1");
        let text = c("héllo");
        let blob = [1u8, 2, 3];
        let utf16 = [b'h' as u8, 0, b'i' as u8, 0, 0, 0];

        assert_eq!(
            sqlite3_bind_text(stmt, 1, text.as_ptr(), -1, Some(destroy_bind)),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 1);
        assert_eq!(sqlite3_step(stmt), SQLITE_ROW);
        assert_eq!(
            CStr::from_ptr(sqlite3_column_text(stmt, 0)).to_bytes(),
            "héllo".as_bytes()
        );
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);

        assert_eq!(
            sqlite3_bind_blob(
                stmt,
                1,
                blob.as_ptr().cast(),
                blob.len() as c_int,
                Some(destroy_bind)
            ),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 2);
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);

        assert_eq!(
            sqlite3_bind_text16(
                stmt,
                1,
                utf16.as_ptr().cast(),
                -1,
                Some(destroy_bind)
            ),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 3);
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);

        assert_eq!(
            sqlite3_bind_text64(
                stmt,
                1,
                text.as_ptr(),
                5,
                Some(destroy_bind),
                SQLITE_UTF8 as u8
            ),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 4);
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);

        assert_eq!(
            sqlite3_bind_text64(
                stmt,
                1,
                utf16.as_ptr().cast(),
                4,
                Some(destroy_bind),
                SQLITE_UTF16LE as u8
            ),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 5);
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);

        assert_eq!(
            sqlite3_bind_blob64(
                stmt,
                1,
                blob.as_ptr().cast(),
                blob.len() as u64,
                Some(destroy_bind)
            ),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 6);
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);

        // Failure paths still destroy the buffer.
        assert_eq!(
            sqlite3_bind_text(stmt, 99, text.as_ptr(), -1, Some(destroy_bind)),
            SQLITE_RANGE
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 7);
        assert_eq!(
            sqlite3_bind_text(
                ptr::null_mut(),
                1,
                text.as_ptr(),
                -1,
                Some(destroy_bind)
            ),
            SQLITE_MISUSE
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 8);

        // A NULL data pointer does not invoke the destructor.
        assert_eq!(
            sqlite3_bind_text(stmt, 1, ptr::null(), -1, Some(destroy_bind)),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 8);

        // The SQLITE_TRANSIENT sentinel (-1) is not called either.
        // SAFETY: the sentinel is only compared as an address, never called.
        let transient = std::mem::transmute::<
            usize,
            rusty_sqlite_ffi::sqlite3_destructor_type,
        >(usize::MAX);
        assert_eq!(
            sqlite3_bind_text(stmt, 1, text.as_ptr(), -1, transient),
            SQLITE_OK
        );
        assert_eq!(BIND_DESTROYS.load(Ordering::SeqCst), 8);

        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static RESULT_DESTROYS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn destroy_result(_pointer: *mut c_void) {
    RESULT_DESTROYS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn produce_result(
    context: *mut sqlite3_context,
    argc: c_int,
    argv: *mut *mut sqlite3_value,
) {
    let mode = if argc == 1 && !argv.is_null() {
        // SAFETY: the engine passes argc valid argument pointers.
        unsafe { sqlite3_value_int(*argv) }
    } else {
        0
    };
    let text = c("hello");
    let utf16 = [b'h' as u8, 0, b'i' as u8, 0, 0, 0];
    let blob = [1u8, 2, 3];
    // SAFETY: context is live and each pointer is valid for the call.
    unsafe {
        match mode {
            0 => sqlite3_result_text(context, text.as_ptr(), -1, Some(destroy_result)),
            1 => sqlite3_result_text16(
                context,
                utf16.as_ptr().cast(),
                -1,
                Some(destroy_result),
            ),
            2 => sqlite3_result_blob(
                context,
                blob.as_ptr().cast(),
                blob.len() as c_int,
                Some(destroy_result),
            ),
            3 => sqlite3_result_text64(
                context,
                text.as_ptr(),
                5,
                Some(destroy_result),
                SQLITE_UTF8 as u8,
            ),
            4 => sqlite3_result_blob64(
                context,
                blob.as_ptr().cast(),
                blob.len() as u64,
                Some(destroy_result),
            ),
            5 => sqlite3_result_text(context, ptr::null(), 0, Some(destroy_result)),
            6 => {
                let transient = std::mem::transmute::<
                    usize,
                    rusty_sqlite_ffi::sqlite3_destructor_type,
                >(usize::MAX);
                sqlite3_result_text(context, text.as_ptr(), -1, transient);
            }
            _ => {}
        }
    }
}

#[test]
fn result_text_and_blob_variants_invoke_custom_destructors() {
    RESULT_DESTROYS.store(0, Ordering::SeqCst);
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let name = c("produce_result");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(produce_result),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );

        for (mode, expected) in [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)] {
            assert_eq!(exec(db, &format!("SELECT produce_result({mode})")), SQLITE_OK);
            assert_eq!(RESULT_DESTROYS.load(Ordering::SeqCst), expected);
        }

        // NULL text and SQLITE_TRANSIENT never run a destructor.
        assert_eq!(exec(db, "SELECT produce_result(5)"), SQLITE_OK);
        assert_eq!(RESULT_DESTROYS.load(Ordering::SeqCst), 5);
        assert_eq!(exec(db, "SELECT produce_result(6)"), SQLITE_OK);
        assert_eq!(RESULT_DESTROYS.load(Ordering::SeqCst), 5);

        // A NULL context still runs the destructor for a non-NULL buffer.
        let text = c("x");
        sqlite3_result_text(ptr::null_mut(), text.as_ptr(), -1, Some(destroy_result));
        assert_eq!(RESULT_DESTROYS.load(Ordering::SeqCst), 6);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static FUNCTION_DESTROYS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn destroy_function(_pointer: *mut c_void) {
    FUNCTION_DESTROYS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn dummy_scalar(
    _context: *mut sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut sqlite3_value,
) {
}

#[test]
fn create_function_v2_failures_invoke_x_destroy() {
    FUNCTION_DESTROYS.store(0, Ordering::SeqCst);
    // SAFETY: handles come from the API and callbacks are valid forever.
    unsafe {
        let db = open_memory();
        let name = c("f");

        // Invalid argument count.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                -2,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(dummy_scalar),
                None,
                None,
                Some(destroy_function),
            ),
            SQLITE_MISUSE
        );
        assert_eq!(FUNCTION_DESTROYS.load(Ordering::SeqCst), 1);

        // NULL name.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                ptr::null(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(dummy_scalar),
                None,
                None,
                Some(destroy_function),
            ),
            SQLITE_MISUSE
        );
        assert_eq!(FUNCTION_DESTROYS.load(Ordering::SeqCst), 2);

        // Scalar plus aggregate callbacks.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(dummy_scalar),
                Some(dummy_scalar),
                None,
                Some(destroy_function),
            ),
            SQLITE_MISUSE
        );
        assert_eq!(FUNCTION_DESTROYS.load(Ordering::SeqCst), 3);

        // Aggregate missing xFinal.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                Some(dummy_scalar),
                None,
                Some(destroy_function),
            ),
            SQLITE_MISUSE
        );
        assert_eq!(FUNCTION_DESTROYS.load(Ordering::SeqCst), 4);

        // NULL connection.
        assert_eq!(
            sqlite3_create_function_v2(
                ptr::null_mut(),
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(dummy_scalar),
                None,
                None,
                Some(destroy_function),
            ),
            SQLITE_MISUSE
        );
        assert_eq!(FUNCTION_DESTROYS.load(Ordering::SeqCst), 5);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static POINTER_DESTROYS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn destroy_pointer(_pointer: *mut c_void) {
    POINTER_DESTROYS.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn bind_pointer_failures_invoke_destructor() {
    POINTER_DESTROYS.store(0, Ordering::SeqCst);
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let stmt = prepare(db, "SELECT ?1");
        let type_name = c("test");
        let pointer = ptr::dangling_mut::<c_void>();

        assert_eq!(
            sqlite3_bind_pointer(stmt, 99, pointer, type_name.as_ptr(), Some(destroy_pointer)),
            SQLITE_RANGE
        );
        assert_eq!(POINTER_DESTROYS.load(Ordering::SeqCst), 1);

        assert_eq!(
            sqlite3_bind_pointer(
                ptr::null_mut(),
                1,
                pointer,
                type_name.as_ptr(),
                Some(destroy_pointer)
            ),
            SQLITE_MISUSE
        );
        assert_eq!(POINTER_DESTROYS.load(Ordering::SeqCst), 2);

        // A successful bind owns the pointer until finalized.
        assert_eq!(
            sqlite3_bind_pointer(stmt, 1, pointer, type_name.as_ptr(), Some(destroy_pointer)),
            SQLITE_OK
        );
        assert_eq!(POINTER_DESTROYS.load(Ordering::SeqCst), 2);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(POINTER_DESTROYS.load(Ordering::SeqCst), 3);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static LOG_ARGS: AtomicI32 = AtomicI32::new(0);
static LOG_CALLS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn paired_logger(
    argument: *mut c_void,
    _code: c_int,
    _message: *const c_char,
) {
    LOG_CALLS.fetch_add(1, Ordering::SeqCst);
    if argument == 7usize as *mut c_void {
        LOG_ARGS.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn log_callback_receives_its_registered_argument() {
    LOG_ARGS.store(0, Ordering::SeqCst);
    LOG_CALLS.store(0, Ordering::SeqCst);
    // SAFETY: the callback is a valid function pointer and the argument is
    // a tagged integer, never dereferenced.
    unsafe {
        assert_eq!(
            sqlite3_config(
                SQLITE_CONFIG_LOG,
                paired_logger as *mut c_void,
                7usize as *mut c_void
            ),
            SQLITE_OK
        );
        sqlite3_log(
            1,
            c("message").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        );
        assert_eq!(sqlite3_config(SQLITE_CONFIG_LOG, ptr::null_mut(), ptr::null_mut()), SQLITE_OK);
    }
    assert_eq!(LOG_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(LOG_ARGS.load(Ordering::SeqCst), 1);
}
