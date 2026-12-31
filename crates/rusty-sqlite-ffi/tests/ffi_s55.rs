//! ABI tests for the extended surface: backup, blob I/O, serialize,
//! deserialize, configuration, limits, interrupt, busy handler, pointer
//! bindings, UTF-16 accessors, hooks and thread modes.
//!
//! Like the other ABI tests, this drives the exported `extern "C"` functions
//! with raw pointers because the WSL image has no C compiler.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};

use rusty_sqlite_ffi::{
    SQLITE_CONFIG_MULTITHREAD, SQLITE_DBCONFIG_ENABLE_FKEY, SQLITE_DBCONFIG_MAINDBNAME,
    SQLITE_DONE, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_INTERRUPT, SQLITE_LIMIT_SQL_LENGTH,
    SQLITE_LIMIT_VARIABLE_NUMBER, SQLITE_NOTADB, SQLITE_OK, SQLITE_ROW, SQLITE_TEXT, SQLITE_TOOBIG,
    sqlite3,
    sqlite3_backup, sqlite3_backup_finish, sqlite3_backup_init, sqlite3_backup_pagecount,
    sqlite3_backup_remaining, sqlite3_backup_step, sqlite3_bind_int, sqlite3_bind_pointer,
    sqlite3_bind_text16, sqlite3_blob, sqlite3_blob_bytes, sqlite3_blob_close, sqlite3_blob_open,
    sqlite3_blob_read, sqlite3_blob_reopen, sqlite3_blob_write, sqlite3_busy_handler,
    sqlite3_busy_timeout, sqlite3_close, sqlite3_column_bytes16, sqlite3_column_name16,
    sqlite3_column_text16, sqlite3_commit_hook, sqlite3_config, sqlite3_db_config,
    sqlite3_db_filename, sqlite3_deserialize, sqlite3_exec, sqlite3_finalize, sqlite3_free,
    sqlite3_interrupt, sqlite3_libversion, sqlite3_limit, sqlite3_malloc, sqlite3_msize,
    sqlite3_mutex_alloc, sqlite3_mutex_enter, sqlite3_mutex_free, sqlite3_mutex_held,
    sqlite3_mutex_leave,
    sqlite3_mutex_try, sqlite3_open, sqlite3_prepare_v2, sqlite3_preupdate_hook,
    sqlite3_rollback_hook, sqlite3_serialize, sqlite3_step, sqlite3_stmt, sqlite3_threadsafe,
    sqlite3_update_hook, sqlite3_wal_hook,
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

unsafe fn scalar_i64(db: *mut sqlite3, sql: &str) -> i64 {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a current row.
    let value = unsafe { rusty_sqlite_ffi::sqlite3_column_int64(stmt, 0) };
    // SAFETY: stmt is live and finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);
    value
}

unsafe fn scalar_text(db: *mut sqlite3, sql: &str) -> String {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a current row and column 0 is text.
    let text = unsafe { rusty_sqlite_ffi::sqlite3_column_text(stmt, 0) };
    assert!(!text.is_null());
    // SAFETY: text is NUL-terminated.
    let value = unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: stmt is live and finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);
    value
}

#[test]
fn backup_copies_the_database() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let source = open_memory();
        assert_eq!(
            exec(
                source,
                "CREATE TABLE t(a INTEGER, b TEXT); INSERT INTO t VALUES(1,'x'),(2,'y')"
            ),
            SQLITE_OK
        );
        let dest = open_memory();

        let backup: *mut sqlite3_backup =
            sqlite3_backup_init(dest, ptr::null(), source, ptr::null());
        assert!(!backup.is_null());
        assert!(sqlite3_backup_pagecount(backup) >= 1);
        assert_eq!(sqlite3_backup_step(backup, 1), SQLITE_OK);
        assert!(sqlite3_backup_remaining(backup) >= 0);
        assert_eq!(sqlite3_backup_step(backup, -1), SQLITE_DONE);
        assert_eq!(sqlite3_backup_remaining(backup), 0);
        assert_eq!(sqlite3_backup_finish(backup), SQLITE_OK);

        assert_eq!(scalar_i64(dest, "SELECT count(*) FROM t"), 2);
        assert_eq!(scalar_i64(dest, "SELECT sum(a) FROM t"), 3);

        assert_eq!(sqlite3_close(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(source), SQLITE_OK);
    }
}

#[test]
fn blob_io_reads_writes_and_reopens() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(
                db,
                "CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB); INSERT INTO t VALUES(1, x'01020304')"
            ),
            SQLITE_OK
        );
        let mut blob: *mut sqlite3_blob = ptr::null_mut();
        let schema = c("main");
        let table = c("t");
        let column = c("b");
        assert_eq!(
            sqlite3_blob_open(
                db,
                schema.as_ptr(),
                table.as_ptr(),
                column.as_ptr(),
                1,
                0,
                &mut blob
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_blob_bytes(blob), 4);
        let mut buffer = [0u8; 4];
        assert_eq!(
            sqlite3_blob_read(blob, buffer.as_mut_ptr().cast(), 4, 0),
            SQLITE_OK
        );
        assert_eq!(buffer, [1, 2, 3, 4]);
        let replacement = [9u8, 9];
        assert_eq!(
            sqlite3_blob_write(blob, replacement.as_ptr().cast(), 2, 1),
            SQLITE_OK
        );
        assert_eq!(sqlite3_blob_close(blob), SQLITE_OK);

        // The write is visible to SQL.
        assert_eq!(
            scalar_text(db, "SELECT hex(b) FROM t WHERE id = 1"),
            "01090904"
        );

        // Reopen and move the handle to the same row.
        let mut blob: *mut sqlite3_blob = ptr::null_mut();
        assert_eq!(
            sqlite3_blob_open(
                db,
                ptr::null(),
                table.as_ptr(),
                column.as_ptr(),
                1,
                1,
                &mut blob
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_blob_reopen(blob, 1), SQLITE_OK);
        assert_eq!(sqlite3_blob_bytes(blob), 4);
        assert_eq!(sqlite3_blob_close(blob), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn serialize_and_deserialize_round_trip() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let source = open_memory();
        assert_eq!(
            exec(source, "CREATE TABLE t(a); INSERT INTO t VALUES(7),(8)"),
            SQLITE_OK
        );
        let mut size: i64 = 0;
        let image = sqlite3_serialize(source, ptr::null(), &mut size, 0);
        assert!(!image.is_null());
        assert!(size > 0);

        let dest = open_memory();
        assert_eq!(
            sqlite3_deserialize(dest, ptr::null(), image, size, size, 0),
            SQLITE_OK
        );
        assert_eq!(scalar_i64(dest, "SELECT count(*) FROM t"), 2);
        assert_eq!(scalar_i64(dest, "SELECT sum(a) FROM t"), 15);
        // Without FREEONCLOSE the caller still owns the image.
        sqlite3_free(image.cast());

        // FREEONCLOSE transfers ownership to the connection.
        let mut size: i64 = 0;
        let image = sqlite3_serialize(source, ptr::null(), &mut size, 0);
        let owned = sqlite3_malloc(size as i32);
        ptr::copy_nonoverlapping(image.cast::<u8>(), owned.cast::<u8>(), size as usize);
        sqlite3_free(image.cast());
        assert_eq!(
            sqlite3_deserialize(dest, ptr::null(), owned.cast(), size, size, 1),
            SQLITE_OK
        );
        assert_eq!(scalar_i64(dest, "SELECT count(*) FROM t"), 2);
        assert_eq!(sqlite3_close(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(source), SQLITE_OK);
    }
}

#[test]
fn config_limits_and_interrupt() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let mut out = -1;
        assert_eq!(
            sqlite3_db_config(
                db,
                SQLITE_DBCONFIG_ENABLE_FKEY,
                ptr::dangling_mut::<core::ffi::c_void>(),
                &mut out
            ),
            SQLITE_OK
        );
        assert_eq!(out, 1);
        let main = c("main");
        assert_eq!(
            sqlite3_db_config(
                db,
                SQLITE_DBCONFIG_MAINDBNAME,
                main.as_ptr().cast_mut().cast(),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert!(!sqlite3_db_filename(db, ptr::null()).is_null());

        let old = sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, 16);
        assert!(old > 16);
        let long = c("SELECT 1, 2, 3, 4, 5, 6");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, long.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_TOOBIG
        );
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, old), 16);

        let old = sqlite3_limit(db, SQLITE_LIMIT_VARIABLE_NUMBER, 1);
        let many = c("SELECT ?1, ?2");
        assert_eq!(
            sqlite3_prepare_v2(db, many.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            rusty_sqlite_ffi::SQLITE_ERROR
        );
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_VARIABLE_NUMBER, old), 1);

        let sql = c("SELECT 1");
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        sqlite3_interrupt(db);
        assert_eq!(sqlite3_step(stmt), SQLITE_INTERRUPT);
        assert!(sqlite3_finalize(stmt) != SQLITE_OK);

        // The interrupt flag is cleared by the step that observed it.
        let sql = c("SELECT 1");
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_ROW);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);

        assert_eq!(sqlite3_busy_timeout(db, 50), SQLITE_OK);
        assert_eq!(sqlite3_busy_handler(db, None, ptr::null_mut()), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static DESTROYED: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn destroy(_pointer: *mut core::ffi::c_void) {
    DESTROYED.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn pointer_bindings_run_their_destructor_once() {
    DESTROYED.store(0, Ordering::SeqCst);
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("SELECT ?1");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        let type_name = c("test");
        assert_eq!(
            sqlite3_bind_pointer(
                stmt,
                1,
                ptr::null_mut::<core::ffi::c_void>().wrapping_add(8),
                type_name.as_ptr(),
                Some(destroy)
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_int(stmt, 1, 3), SQLITE_OK);
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);

        // A pointer left bound is destroyed when the statement is finalized.
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3_bind_pointer(
                stmt,
                1,
                ptr::null_mut::<core::ffi::c_void>().wrapping_add(8),
                type_name.as_ptr(),
                Some(destroy)
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 2);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

fn utf16_native(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_ne_bytes());
    }
    out.push(0);
    out.push(0);
    out
}

fn from_utf16_native(bytes: &[u8]) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .map(|pair| u16::from_ne_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16(&units).unwrap()
}

#[test]
fn utf16_text_and_column_variants() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("SELECT ?1 AS \"hé\"");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        let bound = utf16_native("héllo");
        assert_eq!(
            sqlite3_bind_text16(stmt, 1, bound.as_ptr().cast(), -1, None),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_ROW);
        assert_eq!(rusty_sqlite_ffi::sqlite3_column_type(stmt, 0), SQLITE_TEXT);
        let text16 = sqlite3_column_text16(stmt, 0);
        assert!(!text16.is_null());
        let byte_len = usize::try_from(sqlite3_column_bytes16(stmt, 0)).unwrap();
        // SAFETY: text16 is NUL-terminated and byte_len bytes precede the NUL.
        let bytes = std::slice::from_raw_parts(text16.cast::<u8>(), byte_len + 2);
        assert_eq!(from_utf16_native(bytes), "héllo");

        let name16 = sqlite3_column_name16(stmt, 0);
        assert!(!name16.is_null());
        let mut name_len = 0;
        loop {
            let unit = std::slice::from_raw_parts(name16.cast::<u8>().add(name_len), 2);
            if unit[0] == 0 && unit[1] == 0 {
                break;
            }
            name_len += 2;
        }
        // SAFETY: the loop found the terminator.
        let name_bytes = std::slice::from_raw_parts(name16.cast::<u8>(), name_len + 2);
        assert_eq!(from_utf16_native(name_bytes), "hé");
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

unsafe extern "C" fn update_cb(
    _arg: *mut core::ffi::c_void,
    _op: core::ffi::c_int,
    _db: *const core::ffi::c_char,
    _table: *const core::ffi::c_char,
    _rowid: i64,
) {
}

unsafe extern "C" fn commit_cb(_arg: *mut core::ffi::c_void) -> core::ffi::c_int {
    0
}

unsafe extern "C" fn rollback_cb(_arg: *mut core::ffi::c_void) {}

unsafe extern "C" fn wal_cb(
    _arg: *mut core::ffi::c_void,
    _db: *mut sqlite3,
    _name: *const core::ffi::c_char,
    _frames: core::ffi::c_int,
) -> core::ffi::c_int {
    0
}

unsafe extern "C" fn preupdate_cb(
    _arg: *mut core::ffi::c_void,
    _db: *mut sqlite3,
    _op: core::ffi::c_int,
    _dbname: *const core::ffi::c_char,
    _table: *const core::ffi::c_char,
    _rowid_before: i64,
    _rowid_after: i64,
) {
}

#[test]
fn hook_registration_returns_the_previous_argument() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let mut token = 0u8;
        let arg = (&raw mut token).cast();
        assert!(sqlite3_update_hook(db, Some(update_cb), arg).is_null());
        assert_eq!(sqlite3_update_hook(db, Some(update_cb), arg), arg);
        assert_eq!(sqlite3_update_hook(db, None, ptr::null_mut()), arg);
        assert!(sqlite3_update_hook(db, None, ptr::null_mut()).is_null());

        assert!(sqlite3_commit_hook(db, Some(commit_cb), arg).is_null());
        assert_eq!(sqlite3_commit_hook(db, None, ptr::null_mut()), arg);
        assert!(sqlite3_rollback_hook(db, Some(rollback_cb), arg).is_null());
        assert_eq!(sqlite3_rollback_hook(db, None, ptr::null_mut()), arg);
        assert!(sqlite3_wal_hook(db, Some(wal_cb), arg).is_null());
        assert_eq!(sqlite3_wal_hook(db, None, ptr::null_mut()), arg);
        assert!(sqlite3_preupdate_hook(db, Some(preupdate_cb), arg).is_null());
        assert_eq!(sqlite3_preupdate_hook(db, None, ptr::null_mut()), arg);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn thread_modes_and_mutexes() {
    // SAFETY: the mutex comes from the API and is used per its contract.
    unsafe {
        // No connection mutex: connections/statements are single-threaded,
        // so the advertised mode is SQLITE_THREADSAFE=0.
        assert_eq!(sqlite3_threadsafe(), 0);
        assert_eq!(
            sqlite3_config(SQLITE_CONFIG_MULTITHREAD, ptr::null_mut(), ptr::null_mut()),
            SQLITE_OK
        );
        // A recursive mutex can be re-entered and tried by its owner.
        let mutex = sqlite3_mutex_alloc(1);
        assert!(!mutex.is_null());
        sqlite3_mutex_enter(mutex);
        assert_eq!(sqlite3_mutex_try(mutex), SQLITE_OK);
        assert_eq!(sqlite3_mutex_held(mutex), 1);
        sqlite3_mutex_leave(mutex);
        sqlite3_mutex_leave(mutex);
        assert_eq!(sqlite3_mutex_held(mutex), 0);
        sqlite3_mutex_free(mutex);

        // A fast mutex is not recursive: a second try reports busy.
        let fast = sqlite3_mutex_alloc(0);
        assert!(!fast.is_null());
        sqlite3_mutex_enter(fast);
        assert_eq!(
            sqlite3_mutex_try(fast),
            rusty_sqlite_ffi::SQLITE_BUSY
        );
        assert_eq!(sqlite3_mutex_held(fast), 1);
        sqlite3_mutex_leave(fast);
        sqlite3_mutex_free(fast);

        // Static mutexes are shared and never freed.
        let main = sqlite3_mutex_alloc(2);
        assert_eq!(main, sqlite3_mutex_alloc(2));
        sqlite3_mutex_enter(main);
        sqlite3_mutex_leave(main);
        assert!(sqlite3_mutex_alloc(-1).is_null());
    }
}

#[test]
fn library_identity_and_value_types() {
    // SAFETY: the returned pointer is static.
    unsafe {
        assert_eq!(CStr::from_ptr(sqlite3_libversion()).to_bytes(), b"3.55.0");
    }
    // Storage class constants stay stable for C callers.
    assert_eq!((SQLITE_INTEGER, SQLITE_FLOAT, SQLITE_TEXT), (1, 2, 3));
    // A malloc'd buffer reports its size and frees cleanly.
    // SAFETY: the buffer comes from the API and is freed once.
    unsafe {
        let buffer = sqlite3_malloc(24);
        assert!(!buffer.is_null());
        assert_eq!(sqlite3_msize(buffer), 24);
        sqlite3_free(buffer);
    }
}

#[test]
fn in_memory_connections_are_memory_backed() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let name = sqlite3_db_filename(db, ptr::null());
        assert!(!name.is_null());
        // SAFETY: sqlite3_db_filename returns a NUL-terminated string.
        assert_eq!(CStr::from_ptr(name).to_bytes(), b"");

        // A fresh in-memory database serializes to a valid one-page image.
        let mut size: i64 = 0;
        let image = sqlite3_serialize(db, ptr::null(), &mut size, 0);
        assert!(!image.is_null());
        assert_eq!(size, 4096);

        assert_eq!(exec(db, "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1)"), SQLITE_OK);
        let other = open_memory();
        assert_eq!(scalar_i64(other, "SELECT count(*) FROM sqlite_master"), 0);
        assert_eq!(
            exec(other, "CREATE TABLE u(b); INSERT INTO u VALUES(2)"),
            SQLITE_OK
        );
        assert_eq!(scalar_i64(db, "SELECT sum(a) FROM t"), 1);
        assert_eq!(scalar_i64(other, "SELECT sum(b) FROM u"), 2);

        // Deserializing a corrupt image fails without damaging the database.
        let bad = c("not a database image");
        assert_eq!(
            sqlite3_deserialize(
                db,
                ptr::null(),
                bad.as_ptr().cast_mut().cast(),
                bad.as_bytes().len() as i64,
                bad.as_bytes().len() as i64,
                0
            ),
            SQLITE_NOTADB
        );
        assert_eq!(scalar_i64(db, "SELECT sum(a) FROM t"), 1);

        sqlite3_free(image.cast());
        assert_eq!(sqlite3_close(other), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
