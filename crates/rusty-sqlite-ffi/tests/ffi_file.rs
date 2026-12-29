//! ABI tests for the file-level controls: cache flush, lock timeout and
//! `sqlite3_file_control`.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_DBSTATUS_CACHE_MISS, SQLITE_DBSTATUS_CACHE_USED, SQLITE_DBSTATUS_STMT_USED,
    SQLITE_ERROR, SQLITE_FCNTL_FILE_POINTER, SQLITE_FCNTL_LAST_ERRNO, SQLITE_FCNTL_LOCKSTATE,
    SQLITE_FCNTL_MMAP_SIZE, SQLITE_FCNTL_OVERWRITE, SQLITE_FCNTL_PERSIST_WAL,
    SQLITE_FCNTL_SIZE_HINT, SQLITE_FCNTL_SYNC, SQLITE_FCNTL_SYNC_OMITTED,
    SQLITE_FCNTL_TEMPFILENAME, SQLITE_FCNTL_TEMPNAME, SQLITE_FCNTL_VFSNAME,
    SQLITE_FCNTL_WAL_BLOCK, SQLITE_FCNTL_WAL_BLOCK_SIZE, SQLITE_LOCK_EXCLUSIVE, SQLITE_LOCK_NONE,
    SQLITE_NOTFOUND, SQLITE_OK, SQLITE_ROW, sqlite3, sqlite3_autovacuum_pages, sqlite3_close,
    sqlite3_column_int64, sqlite3_db_cacheflush, sqlite3_db_status, sqlite3_exec,
    sqlite3_file_control, sqlite3_finalize, sqlite3_free, sqlite3_open, sqlite3_prepare_v2,
    sqlite3_setlk_timeout, sqlite3_step, sqlite3_stmt,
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

static AUTOVACUUM_CALLS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static AUTOVACUUM_REMOVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static AUTOVACUUM_DROPS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

unsafe extern "C" fn on_autovacuum(
    _arg: *mut c_void,
    database: *const c_char,
    db_pages: u32,
    free_pages: u32,
    page_size: u32,
) -> u32 {
    assert_eq!(unsafe { CStr::from_ptr(database) }.to_bytes(), b"main");
    assert!(db_pages > 0);
    assert!(page_size > 0);
    AUTOVACUUM_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _ = free_pages;
    AUTOVACUUM_REMOVE.load(std::sync::atomic::Ordering::SeqCst)
}

unsafe extern "C" fn autovacuum_destructor(_arg: *mut c_void) {
    AUTOVACUUM_DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

#[test]
fn autovacuum_pages_callback_decides_compaction() {
    let path = temp_db_path("autovacuum");
    let name = c(path.to_str().unwrap());
    // SAFETY: handles come from the API and pointers are to live locals.
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(name.as_ptr(), &mut db), SQLITE_OK);
        assert_eq!(exec(db, "PRAGMA auto_vacuum=FULL"), SQLITE_OK);
        assert_eq!(exec(db, "VACUUM"), SQLITE_OK);
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        for _ in 0..100 {
            assert_eq!(
                exec(db, "INSERT INTO t VALUES (printf('%0500d', 1))"),
                SQLITE_OK
            );
        }

        assert_eq!(
            sqlite3_autovacuum_pages(
                db,
                Some(on_autovacuum),
                ptr::null_mut(),
                Some(autovacuum_destructor)
            ),
            SQLITE_OK
        );
        AUTOVACUUM_REMOVE.store(0, std::sync::atomic::Ordering::SeqCst);
        let before = page_count(db);

        // Zero free pages removed: the database keeps its size.
        assert_eq!(exec(db, "DELETE FROM t"), SQLITE_OK);
        assert!(AUTOVACUUM_CALLS.load(std::sync::atomic::Ordering::SeqCst) > 0);
        let kept = page_count(db);
        assert!(kept >= before - 1, "{kept} vs {before}");

        // Remove everything: the next committed change shrinks the file.
        AUTOVACUUM_REMOVE.store(u32::MAX, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(exec(db, "INSERT INTO t VALUES ('x')"), SQLITE_OK);
        assert_eq!(exec(db, "DELETE FROM t"), SQLITE_OK);
        assert!(page_count(db) < kept);

        // Replacing the callback runs the old destructor.
        let drops = AUTOVACUUM_DROPS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            sqlite3_autovacuum_pages(db, None, ptr::null_mut(), None),
            SQLITE_OK
        );
        assert_eq!(
            AUTOVACUUM_DROPS.load(std::sync::atomic::Ordering::SeqCst),
            drops + 1
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
    remove_db(&path);
}

/// Reads the first column of `PRAGMA page_count`.
unsafe fn page_count(db: *mut sqlite3) -> i64 {
    let sql = c("PRAGMA page_count");
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and the out-pointers are writable locals.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live until finalized.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: the current row has one column.
    let value = unsafe { sqlite3_column_int64(stmt, 0) };
    // SAFETY: stmt is live and finalized once.
    unsafe { sqlite3_finalize(stmt) };
    value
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
    // Constants match SQLite 3.55's sqlite3.h.
    assert_eq!(SQLITE_FCNTL_LOCKSTATE, 1);
    assert_eq!(SQLITE_FCNTL_LAST_ERRNO, 4);
    assert_eq!(SQLITE_FCNTL_SIZE_HINT, 5);
    assert_eq!(SQLITE_FCNTL_FILE_POINTER, 7);
    assert_eq!(SQLITE_FCNTL_SYNC_OMITTED, 8);
    assert_eq!(SQLITE_FCNTL_PERSIST_WAL, 10);
    assert_eq!(SQLITE_FCNTL_OVERWRITE, 11);
    assert_eq!(SQLITE_FCNTL_VFSNAME, 12);
    assert_eq!(SQLITE_FCNTL_TEMPFILENAME, 16);
    assert_eq!(SQLITE_FCNTL_TEMPNAME, 16);
    assert_eq!(SQLITE_FCNTL_MMAP_SIZE, 18);
    assert_eq!(SQLITE_FCNTL_SYNC, 21);
    assert_eq!(SQLITE_FCNTL_WAL_BLOCK, 24);
    assert_eq!(SQLITE_FCNTL_WAL_BLOCK_SIZE, 24);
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

        // FILE_POINTER expects a `sqlite3_file*` slot; since no sqlite3_file
        // exists here the op is reported unsupported and the slot is untouched.
        let sentinel = ptr::dangling_mut::<c_char>();
        let mut file_pointer: *mut c_char = sentinel;
        assert_eq!(
            sqlite3_file_control(
                db,
                c("main").as_ptr(),
                SQLITE_FCNTL_FILE_POINTER,
                (&raw mut file_pointer).cast::<c_void>(),
            ),
            SQLITE_NOTFOUND
        );
        assert_eq!(file_pointer, sentinel);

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
