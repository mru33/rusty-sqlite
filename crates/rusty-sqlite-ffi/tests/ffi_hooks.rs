//! ABI tests for the update, commit and rollback hooks.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{
    Mutex,
    atomic::{AtomicI32, Ordering},
};

use rusty_sqlite_ffi::{
    SQLITE_DELETE, SQLITE_ERROR, SQLITE_INSERT, SQLITE_OK, SQLITE_UPDATE, sqlite3, sqlite3_close,
    sqlite3_commit_hook, sqlite3_exec, sqlite3_open, sqlite3_rollback_hook, sqlite3_update_hook,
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

static CHANGES: Mutex<Vec<(i32, String, String, i64)>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_update(
    _arg: *mut c_void,
    operation: c_int,
    database: *const c_char,
    table: *const c_char,
    rowid: i64,
) {
    // SAFETY: the engine passes NUL-terminated names for the call only.
    let database = unsafe { CStr::from_ptr(database) }
        .to_string_lossy()
        .into_owned();
    let table = unsafe { CStr::from_ptr(table) }
        .to_string_lossy()
        .into_owned();
    CHANGES
        .lock()
        .unwrap()
        .push((operation, database, table, rowid));
}

#[test]
fn update_hook_reports_row_changes() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(db, "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)"),
            SQLITE_OK
        );
        let arg = 0x55usize as *mut c_void;
        assert!(sqlite3_update_hook(db, Some(on_update), arg).is_null());
        CHANGES.lock().unwrap().clear();

        assert_eq!(exec(db, "INSERT INTO t(b) VALUES ('x')"), SQLITE_OK);
        assert_eq!(exec(db, "UPDATE t SET b='y' WHERE a=1"), SQLITE_OK);
        assert_eq!(exec(db, "DELETE FROM t WHERE a=1"), SQLITE_OK);
        {
            let changes = CHANGES.lock().unwrap();
            assert_eq!(
                changes.as_slice(),
                &[
                    (SQLITE_INSERT, "main".to_owned(), "t".to_owned(), 1),
                    (SQLITE_UPDATE, "main".to_owned(), "t".to_owned(), 1),
                    (SQLITE_DELETE, "main".to_owned(), "t".to_owned(), 1),
                ]
            );
        }

        // Re-registering returns the previous argument; NULL removes it.
        assert_eq!(
            sqlite3_update_hook(db, Some(on_update), ptr::null_mut()),
            arg
        );
        assert_eq!(
            sqlite3_update_hook(db, None, ptr::null_mut()),
            ptr::null_mut()
        );
        assert_eq!(exec(db, "INSERT INTO t(b) VALUES ('z')"), SQLITE_OK);
        assert_eq!(CHANGES.lock().unwrap().len(), 3);

        // WITHOUT ROWID tables never report changes.
        assert_eq!(
            exec(db, "CREATE TABLE w(a TEXT PRIMARY KEY) WITHOUT ROWID"),
            SQLITE_OK
        );
        sqlite3_update_hook(db, Some(on_update), arg);
        assert_eq!(exec(db, "INSERT INTO w VALUES ('k')"), SQLITE_OK);
        assert_eq!(CHANGES.lock().unwrap().len(), 3);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static VETO: AtomicI32 = AtomicI32::new(0);
static COMMITS: AtomicI32 = AtomicI32::new(0);
static ROLLBACKS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn on_commit(_arg: *mut c_void) -> c_int {
    COMMITS.fetch_add(1, Ordering::SeqCst);
    VETO.load(Ordering::SeqCst)
}

unsafe extern "C" fn on_rollback(_arg: *mut c_void) {
    ROLLBACKS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn count_rows(
    arg: *mut c_void,
    _count: c_int,
    _values: *mut *mut c_char,
    _names: *mut *mut c_char,
) -> c_int {
    // SAFETY: the test passes a pointer to a live i32.
    unsafe { *arg.cast::<i32>() += 1 };
    0
}

unsafe fn row_count(db: *mut sqlite3) -> i32 {
    let mut count = 0i32;
    let sql = c("SELECT * FROM t");
    // SAFETY: db is live, the callback only touches `count`, which outlives
    // the call.
    unsafe {
        sqlite3_exec(
            db,
            sql.as_ptr(),
            Some(count_rows),
            (&raw mut count).cast(),
            ptr::null_mut(),
        )
    };
    count
}

#[test]
fn commit_hook_can_veto_and_rollback_hook_runs() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert!(sqlite3_commit_hook(db, Some(on_commit), ptr::null_mut()).is_null());
        assert!(sqlite3_rollback_hook(db, Some(on_rollback), ptr::null_mut()).is_null());

        COMMITS.store(0, Ordering::SeqCst);
        ROLLBACKS.store(0, Ordering::SeqCst);
        VETO.store(1, Ordering::SeqCst);
        // A vetoed commit is converted into a rollback and reports an error.
        assert_eq!(exec(db, "INSERT INTO t VALUES (1)"), SQLITE_ERROR);
        assert!(COMMITS.load(Ordering::SeqCst) >= 1);
        assert_eq!(ROLLBACKS.load(Ordering::SeqCst), 1);
        assert_eq!(row_count(db), 0);

        // Without a veto the commit succeeds and nothing is rolled back.
        VETO.store(0, Ordering::SeqCst);
        let commits = COMMITS.load(Ordering::SeqCst);
        assert_eq!(exec(db, "INSERT INTO t VALUES (2)"), SQLITE_OK);
        assert!(COMMITS.load(Ordering::SeqCst) > commits);
        assert_eq!(ROLLBACKS.load(Ordering::SeqCst), 1);
        assert_eq!(row_count(db), 1);

        // An explicit ROLLBACK notifies the rollback hook.
        assert_eq!(exec(db, "BEGIN"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES (3)"), SQLITE_OK);
        assert_eq!(exec(db, "ROLLBACK"), SQLITE_OK);
        assert_eq!(ROLLBACKS.load(Ordering::SeqCst), 2);
        assert_eq!(row_count(db), 1);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
