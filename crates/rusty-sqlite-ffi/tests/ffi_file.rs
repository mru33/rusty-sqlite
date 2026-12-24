//! ABI tests for the file-level controls: cache flush, lock timeout and
//! `sqlite3_file_control`.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_DBSTATUS_CACHE_MISS, SQLITE_DBSTATUS_CACHE_USED, SQLITE_DBSTATUS_STMT_USED,
    SQLITE_ERROR, SQLITE_FCNTL_FILE_POINTER, SQLITE_FCNTL_LOCKSTATE, SQLITE_FCNTL_VFSNAME,
    SQLITE_LOCK_EXCLUSIVE, SQLITE_LOCK_NONE, SQLITE_NOTFOUND, SQLITE_OK, sqlite3, sqlite3_close,
    sqlite3_db_cacheflush, sqlite3_db_status, sqlite3_exec, sqlite3_file_control, sqlite3_finalize,
    sqlite3_free, sqlite3_open, sqlite3_prepare_v2, sqlite3_setlk_timeout, sqlite3_stmt,
};

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "rusty-sqlite-ffi-{tag}-{}-{nanos}.db",
        std::process::id()
    ))
}

fn remove_db(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
    }
}

unsafe fn exec(db: *mut sqlite3, sql: &str) -> i32 {
    let sql = c(sql);
    // SAFETY: db is live, sql is NUL-terminated, no callback/errmsg.
    unsafe { sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) }
}

#[test]
fn db_status_reports_cache_and_statement_memory() {
    let path = temp_db_path("status");
    let name = c(path.to_str().unwrap());
    // SAFETY: handles come from the API and pointers are to live locals.
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(name.as_ptr(), &mut db), SQLITE_OK);
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES (1),(2),(3)"), SQLITE_OK);

        let mut current = -1;
        let mut highwater = -1;
        assert_eq!(
            sqlite3_db_status(
                db,
                SQLITE_DBSTATUS_CACHE_USED,
                &mut current,
                &mut highwater,
                0
            ),
            SQLITE_OK
        );
        assert!(current > 0);
        assert_eq!(highwater, 0);

        // A live prepared statement counts towards STMT_USED.
        let sql = c("SELECT * FROM t");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3_db_status(
                db,
                SQLITE_DBSTATUS_STMT_USED,
                &mut current,
                &mut highwater,
                0
            ),
            SQLITE_OK
        );
        assert!(current > 0);
        sqlite3_finalize(stmt);

        // Cache misses accumulate and a reset clears them.
        assert_eq!(exec(db, "SELECT * FROM t"), SQLITE_OK);
        assert_eq!(
            sqlite3_db_status(
                db,
                SQLITE_DBSTATUS_CACHE_MISS,
                &mut current,
                &mut highwater,
                0
            ),
            SQLITE_OK
        );
        assert!(current > 0);
        assert_eq!(
            sqlite3_db_status(
                db,
                SQLITE_DBSTATUS_CACHE_MISS,
                &mut current,
                &mut highwater,
                1
            ),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3_db_status(
                db,
                SQLITE_DBSTATUS_CACHE_MISS,
                &mut current,
                &mut highwater,
                0
            ),
            SQLITE_OK
        );
        assert_eq!(current, 0);

        // Unknown status codes are an error.
        assert_eq!(
            sqlite3_db_status(db, 999, &mut current, &mut highwater, 0),
            SQLITE_ERROR
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
    remove_db(&path);
}

#[test]
fn file_controls_and_cache_flush() {
    let path = temp_db_path("file");
    let name = c(path.to_str().unwrap());
    // SAFETY: handles come from the API and pointers are to live locals.
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(name.as_ptr(), &mut db), SQLITE_OK);
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES (1)"), SQLITE_OK);

        // Flushing without a pending transaction is fine.
        assert_eq!(sqlite3_db_cacheflush(db), SQLITE_OK);

        let mut lock_state: c_int = -1;
        assert_eq!(
            sqlite3_file_control(
                db,
                ptr::null(),
                SQLITE_FCNTL_LOCKSTATE,
                (&raw mut lock_state).cast::<c_void>(),
            ),
            SQLITE_OK
        );
        assert!((SQLITE_LOCK_NONE..=SQLITE_LOCK_EXCLUSIVE).contains(&lock_state));

        let mut descriptor: c_int = -1;
        assert_eq!(
            sqlite3_file_control(
                db,
                c("main").as_ptr(),
                SQLITE_FCNTL_FILE_POINTER,
                (&raw mut descriptor).cast::<c_void>(),
            ),
            SQLITE_OK
        );
        assert!(descriptor >= 0);

        // VFSNAME returns a string the caller frees.
        let mut vfsname: *mut c_char = ptr::null_mut();
        assert_eq!(
            sqlite3_file_control(
                db,
                ptr::null(),
                SQLITE_FCNTL_VFSNAME,
                (&raw mut vfsname).cast::<c_void>(),
            ),
            SQLITE_OK
        );
        assert!(!vfsname.is_null());
        assert_eq!(CStr::from_ptr(vfsname).to_bytes(), b"unix");
        sqlite3_free(vfsname.cast());

        // Unknown ops report SQLITE_NOTFOUND, as a VFS would.
        assert_eq!(
            sqlite3_file_control(db, ptr::null(), 999, ptr::null_mut()),
            SQLITE_NOTFOUND
        );
        // Unknown databases are an error.
        assert_eq!(
            sqlite3_file_control(
                db,
                c("other").as_ptr(),
                SQLITE_FCNTL_LOCKSTATE,
                ptr::null_mut()
            ),
            rusty_sqlite_ffi::SQLITE_ERROR
        );

        // Lock timeout configuration.
        assert_eq!(sqlite3_setlk_timeout(db, 100, 0), SQLITE_OK);
        assert_eq!(sqlite3_setlk_timeout(db, -1, 0), SQLITE_OK);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
    remove_db(&path);
}
