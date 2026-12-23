//! ABI tests for connection state and diagnostics: autocommit, transaction
//! state, interrupt flag, client data, error override and the error log.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{
    Mutex,
    atomic::{AtomicI32, Ordering},
};

use rusty_sqlite_ffi::{
    SQLITE_CONFIG_LOG, SQLITE_OK, SQLITE_TXN_NONE, SQLITE_TXN_READ, sqlite3, sqlite3_close,
    sqlite3_config, sqlite3_errcode, sqlite3_errmsg, sqlite3_exec, sqlite3_get_autocommit,
    sqlite3_get_clientdata, sqlite3_interrupt, sqlite3_is_interrupted, sqlite3_log, sqlite3_open,
    sqlite3_set_clientdata, sqlite3_set_errmsg, sqlite3_txn_state,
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

static DROPS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn count_drop(_pointer: *mut std::ffi::c_void) {
    DROPS.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn autocommit_txn_state_and_interrupt() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(sqlite3_get_autocommit(db), 1);
        assert_eq!(sqlite3_txn_state(db, ptr::null()), SQLITE_TXN_NONE);
        assert_eq!(exec(db, "BEGIN"), SQLITE_OK);
        assert_eq!(sqlite3_get_autocommit(db), 0);
        assert_eq!(sqlite3_txn_state(db, ptr::null()), SQLITE_TXN_READ);
        assert_eq!(exec(db, "COMMIT"), SQLITE_OK);
        assert_eq!(sqlite3_get_autocommit(db), 1);

        assert_eq!(sqlite3_is_interrupted(db), 0);
        sqlite3_interrupt(db);
        assert_eq!(sqlite3_is_interrupted(db), 1);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn client_data_lifecycle() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let name = c("payload");
        let marker = 0x1234usize as *mut std::ffi::c_void;
        assert_eq!(
            sqlite3_set_clientdata(db, name.as_ptr(), marker, Some(count_drop)),
            SQLITE_OK
        );
        assert_eq!(sqlite3_get_clientdata(db, name.as_ptr()), marker);
        // Replacing calls the old destructor.
        let before = DROPS.load(Ordering::SeqCst);
        assert_eq!(
            sqlite3_set_clientdata(db, name.as_ptr(), ptr::null_mut(), None),
            SQLITE_OK
        );
        assert_eq!(DROPS.load(Ordering::SeqCst), before + 1);
        assert!(sqlite3_get_clientdata(db, name.as_ptr()).is_null());
        assert_eq!(
            sqlite3_set_clientdata(db, ptr::null(), marker, None),
            rusty_sqlite_ffi::SQLITE_MISUSE
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn set_errmsg_overrides_diagnostics() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let message = c("boom");
        assert_eq!(
            sqlite3_set_errmsg(db, rusty_sqlite_ffi::SQLITE_CONSTRAINT, message.as_ptr()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_errcode(db), rusty_sqlite_ffi::SQLITE_CONSTRAINT);
        assert_eq!(CStr::from_ptr(sqlite3_errmsg(db)).to_str().unwrap(), "boom");
        // A NULL message falls back to the code's default text.
        assert_eq!(
            sqlite3_set_errmsg(db, rusty_sqlite_ffi::SQLITE_BUSY, ptr::null()),
            SQLITE_OK
        );
        assert!(!CStr::from_ptr(sqlite3_errmsg(db)).to_bytes().is_empty());
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn logger(
    _argument: *mut std::ffi::c_void,
    code: i32,
    message: *const std::ffi::c_char,
) {
    // SAFETY: the message is NUL-terminated while the callback runs.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    LOG.lock().unwrap().push(format!("{code}:{text}"));
}

#[test]
fn error_log_receives_formatted_messages() {
    LOG.lock().unwrap().clear();
    // SAFETY: the callback is a valid function pointer and lives forever.
    unsafe {
        assert_eq!(
            sqlite3_config(
                SQLITE_CONFIG_LOG,
                logger as *mut std::ffi::c_void,
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        let name = c("value");
        sqlite3_log(
            7,
            c("code %d for %s").as_ptr(),
            7usize,
            name.as_ptr() as usize,
            0,
            0,
            0,
            0,
            0,
            0,
        );
        assert_eq!(
            sqlite3_config(SQLITE_CONFIG_LOG, ptr::null_mut(), ptr::null_mut()),
            SQLITE_OK
        );
    }
    assert_eq!(LOG.lock().unwrap().as_slice(), ["7:code 7 for value"]);
}
