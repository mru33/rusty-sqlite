//! ABI tests for the authorizer, legacy trace and legacy profile callbacks.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{
    Mutex,
    atomic::{AtomicI32, Ordering},
};

use rusty_sqlite_ffi::{
    SQLITE_AUTH, SQLITE_FUNCTION, SQLITE_INSERT, SQLITE_OK, SQLITE_READ, SQLITE_SELECT, sqlite3,
    sqlite3_close, sqlite3_errcode, sqlite3_errmsg, sqlite3_exec, sqlite3_finalize, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_profile, sqlite3_set_authorizer, sqlite3_step, sqlite3_stmt,
    sqlite3_trace,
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

static ACTIONS: Mutex<Vec<(i32, String, String)>> = Mutex::new(Vec::new());
static DENY: AtomicI32 = AtomicI32::new(-1);

unsafe extern "C" fn authorizer(
    _arg: *mut core::ffi::c_void,
    action: i32,
    a1: *const core::ffi::c_char,
    a2: *const core::ffi::c_char,
    _a3: *const core::ffi::c_char,
    _a4: *const core::ffi::c_char,
) -> i32 {
    let text = |ptr: *const core::ffi::c_char| {
        if ptr.is_null() {
            String::new()
        } else {
            // SAFETY: SQLite passes NUL-terminated strings during the callback.
            unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
        }
    };
    let a1 = text(a1);
    let a2 = text(a2);
    ACTIONS.lock().unwrap().push((action, a1, a2));
    if action == DENY.load(Ordering::SeqCst) {
        rusty_sqlite_ffi::SQLITE_DENY
    } else {
        SQLITE_OK
    }
}

#[test]
fn authorizer_allows_reports_and_denies_actions() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(a, b)"), SQLITE_OK);

        ACTIONS.lock().unwrap().clear();
        DENY.store(-1, Ordering::SeqCst);
        assert_eq!(sqlite3_set_authorizer(db, Some(authorizer), ptr::null_mut()), SQLITE_OK);
        let sql = c("SELECT a FROM t");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        {
            let actions = ACTIONS.lock().unwrap();
            assert!(actions.contains(&(SQLITE_SELECT, String::new(), String::new())));
            assert!(actions.contains(&(SQLITE_READ, "t".to_owned(), "a".to_owned())));
        }

        // Denying a READ aborts preparation with SQLITE_AUTH.
        ACTIONS.lock().unwrap().clear();
        DENY.store(SQLITE_READ, Ordering::SeqCst);
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_AUTH
        );
        assert!(stmt.is_null());
        assert_eq!(sqlite3_errcode(db), SQLITE_AUTH);
        assert_eq!(CStr::from_ptr(sqlite3_errmsg(db)).to_str().unwrap(), "not authorized");
        assert!(
            ACTIONS
                .lock()
                .unwrap()
                .contains(&(SQLITE_READ, "t".to_owned(), "a".to_owned()))
        );

        // Denying INSERT or SELECT blocks those statements too.
        DENY.store(SQLITE_INSERT, Ordering::SeqCst);
        let insert = c("INSERT INTO t VALUES(1, 2)");
        assert_eq!(
            sqlite3_prepare_v2(db, insert.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_AUTH
        );
        DENY.store(SQLITE_SELECT, Ordering::SeqCst);
        let select = c("SELECT 1");
        assert_eq!(
            sqlite3_prepare_v2(db, select.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_AUTH
        );
        DENY.store(SQLITE_FUNCTION, Ordering::SeqCst);
        let function = c("SELECT abs(1)");
        assert_eq!(
            sqlite3_prepare_v2(db, function.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_AUTH
        );

        // Removing the authorizer restores normal preparation.
        DENY.store(-1, Ordering::SeqCst);
        assert_eq!(sqlite3_set_authorizer(db, None, ptr::null_mut()), SQLITE_OK);
        assert_eq!(
            sqlite3_prepare_v2(db, select.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static TRACED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static PROFILED: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_trace(_arg: *mut core::ffi::c_void, sql: *const core::ffi::c_char) {
    // SAFETY: SQLite passes a NUL-terminated SQL string.
    let text = unsafe { CStr::from_ptr(sql) }.to_string_lossy().into_owned();
    TRACED.lock().unwrap().push(text);
}

unsafe extern "C" fn on_profile(
    _arg: *mut core::ffi::c_void,
    sql: *const core::ffi::c_char,
    elapsed: u64,
) {
    // SAFETY: SQLite passes a NUL-terminated SQL string.
    let text = unsafe { CStr::from_ptr(sql) }.to_string_lossy().into_owned();
    PROFILED.lock().unwrap().push((text, elapsed));
}

#[test]
fn legacy_trace_and_profile_callbacks_run() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let marker = 0x55usize as *mut core::ffi::c_void;
        assert!(sqlite3_trace(db, Some(on_trace), marker).is_null());
        assert_eq!(sqlite3_trace(db, Some(on_trace), ptr::null_mut()), marker);
        // Registering NULL removes the callback and returns the old argument.
        assert!(sqlite3_trace(db, None, ptr::null_mut()).is_null());
        assert_eq!(sqlite3_trace(db, Some(on_trace), ptr::null_mut()), ptr::null_mut());

        assert!(sqlite3_profile(db, Some(on_profile), marker).is_null());
        assert_eq!(sqlite3_profile(db, Some(on_profile), ptr::null_mut()), marker);
        assert_eq!(sqlite3_profile(db, None, ptr::null_mut()), ptr::null_mut());
        assert_eq!(sqlite3_profile(db, Some(on_profile), ptr::null_mut()), ptr::null_mut());

        TRACED.lock().unwrap().clear();
        PROFILED.lock().unwrap().clear();
        let sql = c("SELECT 42");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert!(TRACED.lock().unwrap().is_empty());
        assert_eq!(sqlite3_step(stmt), 100);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(TRACED.lock().unwrap().as_slice(), ["SELECT 42"]);
        let profiled = PROFILED.lock().unwrap();
        assert_eq!(profiled.len(), 1);
        assert_eq!(profiled[0].0, "SELECT 42");

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
