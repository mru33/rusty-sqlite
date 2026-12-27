//! ABI tests for connection state and diagnostics: autocommit, transaction
//! state, interrupt flag, client data, error override and the error log.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{
    Mutex,
    atomic::{AtomicI32, Ordering},
};

use rusty_sqlite_ffi::{
    SQLITE_CONFIG_LOG, SQLITE_INTERRUPT, SQLITE_OK, SQLITE_TXN_NONE, SQLITE_TXN_READ, sqlite3,
    sqlite3_close, sqlite3_config, sqlite3_errcode, sqlite3_errmsg, sqlite3_exec,
    sqlite3_get_autocommit, sqlite3_get_clientdata, sqlite3_interrupt, sqlite3_is_interrupted,
    sqlite3_log, sqlite3_open, sqlite3_progress_handler, sqlite3_set_clientdata,
    sqlite3_set_errmsg, sqlite3_txn_state,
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
        assert_eq!(exec(db, "CREATE TABLE t(a)"), rusty_sqlite_ffi::SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES(1)"), rusty_sqlite_ffi::SQLITE_OK);
        assert_eq!(
            sqlite3_txn_state(db, ptr::null()),
            rusty_sqlite_ffi::SQLITE_TXN_WRITE
        );
        assert_eq!(exec(db, "COMMIT"), SQLITE_OK);
        assert_eq!(sqlite3_get_autocommit(db), 1);

        assert_eq!(sqlite3_is_interrupted(db), 0);
        sqlite3_interrupt(db);
        assert_eq!(sqlite3_is_interrupted(db), 1);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn txn_state_schema_names() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let main = c("main");
        let temp = c("temp");
        let temp_upper = c("TEMP");
        let bogus = c("bogus");
        let empty = c("");

        // NULL and known schema names are accepted; temp is a known schema.
        assert_eq!(sqlite3_txn_state(db, ptr::null()), SQLITE_TXN_NONE);
        assert_eq!(sqlite3_txn_state(db, main.as_ptr()), SQLITE_TXN_NONE);
        assert_eq!(sqlite3_txn_state(db, temp.as_ptr()), SQLITE_TXN_NONE);
        assert_eq!(sqlite3_txn_state(db, temp_upper.as_ptr()), SQLITE_TXN_NONE);
        // Unknown schema names return -1.
        assert_eq!(sqlite3_txn_state(db, bogus.as_ptr()), -1);
        assert_eq!(sqlite3_txn_state(db, empty.as_ptr()), -1);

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

static PROGRESS_CALLS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn progress_count(_argument: *mut std::ffi::c_void) -> i32 {
    PROGRESS_CALLS.fetch_add(1, Ordering::SeqCst);
    0
}

unsafe extern "C" fn progress_abort(_argument: *mut std::ffi::c_void) -> i32 {
    PROGRESS_CALLS.fetch_add(1, Ordering::SeqCst);
    1
}

unsafe extern "C" fn progress_interrupt(argument: *mut std::ffi::c_void) -> i32 {
    // SAFETY: the test registers the connection itself as the argument and it
    // stays open for the whole statement.
    unsafe { sqlite3_interrupt(argument.cast()) };
    0
}

#[test]
fn progress_handler_runs_and_aborts() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert_eq!(
            exec(
                db,
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<200) \
                 INSERT INTO t SELECT x FROM c"
            ),
            SQLITE_OK
        );

        // A callback that keeps returning 0 observes the statement.
        PROGRESS_CALLS.store(0, Ordering::SeqCst);
        sqlite3_progress_handler(db, 1, Some(progress_count), ptr::null_mut());
        assert_eq!(exec(db, "SELECT a FROM t WHERE a > 0"), SQLITE_OK);
        // The callback runs repeatedly while the statement scans rows, not
        // only once at statement entry.
        assert!(PROGRESS_CALLS.load(Ordering::SeqCst) > 1);

        // A non-zero return aborts the running statement.
        PROGRESS_CALLS.store(0, Ordering::SeqCst);
        sqlite3_progress_handler(db, 1, Some(progress_abort), ptr::null_mut());
        assert_eq!(
            exec(db, "SELECT count(*) FROM t WHERE a > 0"),
            SQLITE_INTERRUPT
        );
        assert!(PROGRESS_CALLS.load(Ordering::SeqCst) > 0);

        // Interrupting from inside the callback also stops the statement, and
        // the interrupt flag is cleared once it has taken effect.
        sqlite3_progress_handler(db, 1, Some(progress_interrupt), db.cast());
        assert_eq!(
            exec(db, "SELECT count(*) FROM t WHERE a > 0"),
            SQLITE_INTERRUPT
        );
        assert_eq!(sqlite3_is_interrupted(db), 0);

        // Removing the handler restores normal execution.
        sqlite3_progress_handler(db, 0, None, ptr::null_mut());
        assert_eq!(exec(db, "SELECT count(*) FROM t"), SQLITE_OK);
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

static BUSY_HANDLER_CALLS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn counting_busy_handler(_ptr: *mut std::ffi::c_void, _count: i32) -> i32 {
    BUSY_HANDLER_CALLS.fetch_add(1, Ordering::SeqCst);
    0
}

#[test]
fn busy_timeout_clears_busy_handler() {
    // Oracle parity: sqlite3_busy_timeout() replaces any busy handler installed
    // by sqlite3_busy_handler(), and sqlite3_busy_handler() clears a timeout.
    unsafe {
        let dir = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = dir.join(format!("rusty_sqlite_busy_{}_{}.db", std::process::id(), nanos));
        let _ = std::fs::remove_file(&path);
        let cpath = CString::new(path.to_str().unwrap()).unwrap();

        let mut db1: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(cpath.as_ptr(), &mut db1), SQLITE_OK);
        assert_eq!(exec(db1, "PRAGMA journal_mode=DELETE; CREATE TABLE t(x); BEGIN EXCLUSIVE;"), SQLITE_OK);

        let mut db2: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(cpath.as_ptr(), &mut db2), SQLITE_OK);

        BUSY_HANDLER_CALLS.store(0, Ordering::SeqCst);
        assert_eq!(rusty_sqlite_ffi::sqlite3_busy_handler(db2, Some(counting_busy_handler), ptr::null_mut()), SQLITE_OK);
        // busy_timeout must clear the custom handler (oracle returns BUSY after
        // sleeping, and never calls the old handler).
        assert_eq!(rusty_sqlite_ffi::sqlite3_busy_timeout(db2, 200), SQLITE_OK);

        let start = std::time::Instant::now();
        let rc = exec(db2, "INSERT INTO t VALUES(1);");
        let elapsed = start.elapsed();

        assert_eq!(rc, rusty_sqlite_ffi::SQLITE_BUSY);
        assert_eq!(BUSY_HANDLER_CALLS.load(Ordering::SeqCst), 0, "busy_timeout should have cleared the custom handler");
        assert!(elapsed.as_millis() >= 100, "busy_timeout should have waited, elapsed={}ms", elapsed.as_millis());

        // And busy_handler(NULL) must clear the timeout.
        assert_eq!(rusty_sqlite_ffi::sqlite3_busy_timeout(db2, 500), SQLITE_OK);
        assert_eq!(rusty_sqlite_ffi::sqlite3_busy_handler(db2, None, ptr::null_mut()), SQLITE_OK);
        let start2 = std::time::Instant::now();
        let rc2 = exec(db2, "INSERT INTO t VALUES(1);");
        let elapsed2 = start2.elapsed();
        assert_eq!(rc2, rusty_sqlite_ffi::SQLITE_BUSY);
        assert!(elapsed2.as_millis() < 200, "busy_handler(NULL) should have cleared the timeout, elapsed={}ms", elapsed2.as_millis());

        assert_eq!(exec(db1, "ROLLBACK"), SQLITE_OK);
        assert_eq!(sqlite3_close(db2), SQLITE_OK);
        assert_eq!(sqlite3_close(db1), SQLITE_OK);
        let _ = std::fs::remove_file(&path);
        // also clean up -wal/-shm if any
        let _ = std::fs::remove_file(path.with_extension("db-journal"));
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
}
