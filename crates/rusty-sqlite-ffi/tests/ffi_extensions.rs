//! C ABI tests for auto-extensions and loadable extensions.
//!
//! The dynamic-loading test compiles a small extension against the bundled
//! SQLite 3.55 `sqlite3ext.h` when a C compiler is available; it is skipped
//! cleanly otherwise.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::ptr;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusty_sqlite_ffi::{
    SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION, SQLITE_ERROR, SQLITE_OK, SQLITE_ROW, SQLITE_UTF8,
    sqlite3, sqlite3_auto_extension, sqlite3_cancel_auto_extension, sqlite3_close,
    sqlite3_column_int, sqlite3_context, sqlite3_create_function_v2, sqlite3_db_config,
    sqlite3_enable_load_extension, sqlite3_errcode, sqlite3_errmsg, sqlite3_exec,
    sqlite3_finalize, sqlite3_free, sqlite3_load_extension, sqlite3_malloc, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_reset_auto_extension, sqlite3_result_int, sqlite3_step,
    sqlite3_stmt, sqlite3_value,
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

fn errmsg(db: *mut sqlite3) -> String {
    // SAFETY: db is live and sqlite3_errmsg returns a NUL-terminated string.
    unsafe { CStr::from_ptr(sqlite3_errmsg(db)) }
        .to_string_lossy()
        .into_owned()
}

unsafe fn scalar_int(db: *mut sqlite3, sql: &str) -> i64 {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live and was just prepared.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a current row with an integer column.
    let value = i64::from(unsafe { sqlite3_column_int(stmt, 0) });
    // SAFETY: stmt is live and finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);
    value
}

/// Serializes the two tests: auto-extensions are process-wide and would
/// otherwise be invoked by connections opened by the other test.
static TEST_LOCK: Mutex<()> = Mutex::new(());

static AUTO_CALLS: AtomicUsize = AtomicUsize::new(0);
static AUTO_SAW_DB: AtomicUsize = AtomicUsize::new(0);
static AUTO_SAW_ERRMSG_SLOT: AtomicUsize = AtomicUsize::new(0);
static AUTO_SAW_API: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn auto_scalar(
    context: *mut sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut sqlite3_value,
) {
    // SAFETY: context is the live invocation context.
    unsafe { sqlite3_result_int(context, 42) };
}

unsafe extern "C" fn auto_extension_entry(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    api: *const c_void,
) -> c_int {
    AUTO_CALLS.fetch_add(1, Ordering::SeqCst);
    if !db.is_null() {
        AUTO_SAW_DB.store(1, Ordering::SeqCst);
    }
    if !pz_err_msg.is_null() {
        AUTO_SAW_ERRMSG_SLOT.store(1, Ordering::SeqCst);
    }
    if !api.is_null() {
        AUTO_SAW_API.store(1, Ordering::SeqCst);
    }
    let name = c("auto_scalar");
    // SAFETY: db is live, name is NUL-terminated and the callback lives for
    // the process.
    unsafe {
        sqlite3_create_function_v2(
            db,
            name.as_ptr(),
            0,
            SQLITE_UTF8,
            ptr::null_mut(),
            Some(auto_scalar),
            None,
            None,
            None,
        )
    }
}

unsafe extern "C" fn failing_auto_extension(
    _db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    _api: *const c_void,
) -> c_int {
    AUTO_CALLS.fetch_add(1, Ordering::SeqCst);
    if !pz_err_msg.is_null() {
        // SAFETY: allocate a 5-byte NUL-terminated message with the
        // sqlite3_malloc family, as the SQLite extension contract requires.
        unsafe {
            let buffer = sqlite3_malloc(5).cast::<u8>();
            if !buffer.is_null() {
                ptr::copy_nonoverlapping(b"boom\0".as_ptr(), buffer, 5);
                *pz_err_msg = buffer.cast();
            }
        }
    }
    SQLITE_ERROR
}

#[test]
fn auto_extensions_register_run_fail_and_cancel() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    AUTO_CALLS.store(0, Ordering::SeqCst);
    AUTO_SAW_DB.store(0, Ordering::SeqCst);
    AUTO_SAW_ERRMSG_SLOT.store(0, Ordering::SeqCst);
    AUTO_SAW_API.store(0, Ordering::SeqCst);

    // Registering the same entry point twice is a no-op, and cancel reports
    // whether it removed anything.
    // SAFETY: the callback lives for the process.
    unsafe {
        sqlite3_reset_auto_extension();
        assert_eq!(sqlite3_auto_extension(Some(auto_extension_entry)), SQLITE_OK);
        assert_eq!(sqlite3_auto_extension(Some(auto_extension_entry)), SQLITE_OK);
    }
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(AUTO_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(AUTO_SAW_DB.load(Ordering::SeqCst), 1);
        assert_eq!(AUTO_SAW_ERRMSG_SLOT.load(Ordering::SeqCst), 1);
        assert_eq!(AUTO_SAW_API.load(Ordering::SeqCst), 1);
        assert_eq!(scalar_int(db, "SELECT auto_scalar()"), 42);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
    // SAFETY: the callback lives for the process.
    unsafe {
        assert_eq!(sqlite3_cancel_auto_extension(Some(auto_extension_entry)), 1);
        assert_eq!(sqlite3_cancel_auto_extension(Some(auto_extension_entry)), 0);
    }

    // A failing auto-extension fails the open, sets the standard diagnostic,
    // and still returns a connection handle the caller can close.
    AUTO_CALLS.store(0, Ordering::SeqCst);
    // SAFETY: the callback lives for the process.
    unsafe {
        assert_eq!(
            sqlite3_auto_extension(Some(failing_auto_extension)),
            SQLITE_OK
        );
        let mut db: *mut sqlite3 = ptr::null_mut();
        let name = c(":memory:");
        let rc = sqlite3_open(name.as_ptr(), &mut db);
        assert_eq!(rc, SQLITE_ERROR);
        assert!(!db.is_null());
        assert_eq!(AUTO_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(sqlite3_errcode(db), SQLITE_ERROR);
        assert_eq!(errmsg(db), "automatic extension loading failed: boom");
        assert_eq!(sqlite3_close(db), SQLITE_OK);
        assert_eq!(sqlite3_cancel_auto_extension(Some(failing_auto_extension)), 1);
    }

    // reset removes everything and no callback runs afterwards.
    AUTO_CALLS.store(0, Ordering::SeqCst);
    // SAFETY: the callback lives for the process.
    unsafe {
        assert_eq!(sqlite3_auto_extension(Some(auto_extension_entry)), SQLITE_OK);
        sqlite3_reset_auto_extension();
        let db = open_memory();
        assert_eq!(AUTO_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

/// Compiles the tiny extension used by the dynamic-loading test.
fn build_test_extension() -> Option<(PathBuf, PathBuf)> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include = manifest.join("../../no rust/sqlite-amalgamation-3550000");
    if !include.join("sqlite3ext.h").is_file() {
        return None;
    }
    let probe = Command::new("cc").arg("--version").output().ok()?;
    if !probe.status.success() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-ffi-ext-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join("ext.c");
    let library = dir.join("libtestext.so");
    std::fs::write(
        &source,
        r#"#include "sqlite3ext.h"
SQLITE_EXTENSION_INIT1
static void add(sqlite3_context *ctx, int argc, sqlite3_value **argv){
  int a = sqlite3_value_int(argv[0]);
  int b = sqlite3_value_int(argv[1]);
  sqlite3_result_int(ctx, a + b);
}
int sqlite3_extension_init(sqlite3 *db, char **pzErrMsg,
                            const sqlite3_api_routines *pApi){
  SQLITE_EXTENSION_INIT2(pApi);
  return sqlite3_create_function(db, "ext_add", 2, SQLITE_UTF8, 0,
                                  add, 0, 0);
}
"#,
    )
    .ok()?;
    let output = Command::new("cc")
        .arg("-shared")
        .arg("-fPIC")
        .arg("-O2")
        .arg(format!("-I{}", include.display()))
        .arg(&source)
        .arg("-o")
        .arg(&library)
        .output()
        .ok()?;
    if !output.status.success() {
        eprintln!(
            "skipping extension loading test: cc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    Some((dir, library))
}

#[test]
fn loadable_extensions_match_sqlite_enable_and_errors() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some((dir, library)) = build_test_extension() else {
        eprintln!("skipping loadable extension test: no C compiler or sqlite3ext.h");
        return;
    };
    let library_text = library.to_string_lossy().into_owned();
    let library_c = c(&library_text);
    let missing_c = c("/nonexistent/rusty-sqlite-missing-extension");

    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let mut error: *mut c_char = ptr::null_mut();
        // Extension loading is disabled by default.
        assert_eq!(
            sqlite3_load_extension(
                db,
                missing_c.as_ptr(),
                ptr::null(),
                &mut error
            ),
            SQLITE_ERROR
        );
        assert!(!error.is_null());
        assert_eq!(
            CStr::from_ptr(error).to_str().unwrap(),
            "not authorized"
        );
        sqlite3_free(error.cast());
        assert_eq!(sqlite3_errcode(db), SQLITE_OK);

        assert_eq!(sqlite3_enable_load_extension(db, 1), SQLITE_OK);
        error = ptr::null_mut();
        assert_eq!(
            sqlite3_load_extension(
                db,
                missing_c.as_ptr(),
                ptr::null(),
                &mut error
            ),
            SQLITE_ERROR
        );
        assert!(!error.is_null());
        let message = CStr::from_ptr(error).to_str().unwrap().to_owned();
        assert!(message.contains("rusty-sqlite-missing-extension"), "{message}");
        sqlite3_free(error.cast());

        // Loading the real extension runs its entry point with the thunk and
        // registers a function that itself calls through the thunk.
        error = ptr::null_mut();
        assert_eq!(
            sqlite3_load_extension(db, library_c.as_ptr(), ptr::null(), &mut error),
            SQLITE_OK
        );
        assert!(error.is_null());
        assert_eq!(scalar_int(db, "SELECT ext_add(2, 3)"), 5);

        // An explicitly requested missing entry point fails.
        error = ptr::null_mut();
        let missing_entry = c("definitely_not_an_entry_point");
        assert_eq!(
            sqlite3_load_extension(
                db,
                library_c.as_ptr(),
                missing_entry.as_ptr(),
                &mut error
            ),
            SQLITE_ERROR
        );
        assert!(!error.is_null());
        sqlite3_free(error.cast());

        // Disabling the C API loader rejects further loads.
        assert_eq!(sqlite3_enable_load_extension(db, 0), SQLITE_OK);
        error = ptr::null_mut();
        assert_eq!(
            sqlite3_load_extension(db, library_c.as_ptr(), ptr::null(), &mut error),
            SQLITE_ERROR
        );
        assert_eq!(
            CStr::from_ptr(error).to_str().unwrap(),
            "not authorized"
        );
        sqlite3_free(error.cast());
        assert_eq!(sqlite3_close(db), SQLITE_OK);

        // The SQL load_extension() function follows the same flags, and via
        // db_config only the C API is enabled while the SQL function stays
        // disabled.
        let db = open_memory();
        let mut err: *mut c_char = ptr::null_mut();
        let sql = c("SELECT load_extension('/nonexistent/rusty-sqlite-missing-extension')");
        assert_eq!(
            sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), &mut err),
            SQLITE_ERROR
        );
        assert_eq!(CStr::from_ptr(err).to_str().unwrap(), "not authorized");
        sqlite3_free(err.cast());

        let mut out = -1;
        assert_eq!(
            sqlite3_db_config(
                db,
                SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION,
                1usize as *mut c_void,
                &mut out
            ),
            SQLITE_OK
        );
        assert_eq!(out, 1);
        // C API is enabled ...
        assert_eq!(
            sqlite3_load_extension(db, library_c.as_ptr(), ptr::null(), ptr::null_mut()),
            SQLITE_OK
        );
        // ... but the SQL function is still disabled.
        err = ptr::null_mut();
        assert_eq!(
            sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), &mut err),
            SQLITE_ERROR
        );
        assert_eq!(CStr::from_ptr(err).to_str().unwrap(), "not authorized");
        sqlite3_free(err.cast());
        assert_eq!(scalar_int(db, "SELECT ext_add(4, 5)"), 9);

        // sqlite3_enable_load_extension enables the SQL function too.
        assert_eq!(sqlite3_enable_load_extension(db, 1), SQLITE_OK);
        assert_eq!(exec(db, &format!("SELECT load_extension('{library_text}')")), SQLITE_OK);
        assert_eq!(scalar_int(db, "SELECT ext_add(6, 7)"), 13);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
