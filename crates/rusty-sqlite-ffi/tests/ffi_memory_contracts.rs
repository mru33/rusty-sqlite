//! Memory-ownership regression tests: repeated URI lookups, result builders,
//! and failed deserialization with FREEONCLOSE must not leak.

use core::ffi::c_char;
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::Mutex;

use rusty_sqlite_ffi::{
    SQLITE_DESERIALIZE_FREEONCLOSE, SQLITE_ERROR, SQLITE_MISUSE, SQLITE_NOTADB, SQLITE_OK,
    sqlite3, sqlite3_close, sqlite3_create_filename, sqlite3_deserialize, sqlite3_free_filename,
    sqlite3_malloc, sqlite3_memory_used, sqlite3_open, sqlite3_result_str, sqlite3_str_appendall,
    sqlite3_str_new, sqlite3_uri_boolean, sqlite3_uri_int64, sqlite3_uri_key,
    sqlite3_uri_parameter,
};

/// Serializes the memory assertions within this test binary.
static MEMORY_TEST_LOCK: Mutex<()> = Mutex::new(());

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

fn string_at(pointer: *const c_char) -> Option<String> {
    if pointer.is_null() {
        None
    } else {
        // SAFETY: pointer is NUL-terminated for the duration of the call.
        Some(
            unsafe { CStr::from_ptr(pointer) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

#[test]
fn repeated_uri_lookups_do_not_leak_and_objects_keep_pointers_valid() {
    let _guard = MEMORY_TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // SAFETY: all pointers come from valid C strings.
    unsafe {
        let uri = c("file:test.db?mode=ro&n=42&flag=yes");
        let mode = c("mode");
        let number = c("n");
        let flag = c("flag");

        // Warm up any thread-local scratch allocation.
        let _ = sqlite3_uri_parameter(uri.as_ptr(), mode.as_ptr());
        let _ = sqlite3_uri_key(uri.as_ptr(), 0);

        let baseline = sqlite3_memory_used();
        for _ in 0..20_000 {
            let value = sqlite3_uri_parameter(uri.as_ptr(), mode.as_ptr());
            // SAFETY: the returned pointer is valid until the next URI call.
            assert_eq!(CStr::from_ptr(value).to_bytes(), b"ro");
            assert_eq!(sqlite3_uri_boolean(uri.as_ptr(), flag.as_ptr(), 0), 1);
            assert_eq!(sqlite3_uri_int64(uri.as_ptr(), number.as_ptr(), 0), 42);
            let key = sqlite3_uri_key(uri.as_ptr(), 0);
            // SAFETY: the returned pointer is valid until the next URI call.
            assert_eq!(CStr::from_ptr(key).to_bytes(), b"mode");
        }
        let after = sqlite3_memory_used();
        assert!(
            after < baseline + 64 * 1024,
            "URI lookups leaked memory: baseline={baseline} after={after}"
        );

        // For filename objects, returned pointers live inside the object and
        // stay stable across repeated lookups until sqlite3_free_filename.
        let database = c("file:test.db");
        let keys = [c("mode"), c("flag")];
        let values = [c("ro"), c("yes")];
        let mut parameters = [
            keys[0].as_ptr(),
            values[0].as_ptr(),
            keys[1].as_ptr(),
            values[1].as_ptr(),
        ];
        let filename = sqlite3_create_filename(
            database.as_ptr(),
            ptr::null(),
            ptr::null(),
            2,
            parameters.as_mut_ptr(),
        );
        assert!(!filename.is_null());
        let first = sqlite3_uri_parameter(filename, mode.as_ptr());
        let second = sqlite3_uri_parameter(filename, mode.as_ptr());
        assert!(!first.is_null());
        assert_eq!(first, second);
        assert_eq!(string_at(first).as_deref(), Some("ro"));
        let first_key = sqlite3_uri_key(filename, 0);
        let second_key = sqlite3_uri_key(filename, 0);
        assert!(!first_key.is_null());
        assert_eq!(first_key, second_key);
        assert_eq!(string_at(first_key).as_deref(), Some("mode"));
        sqlite3_free_filename(filename);
    }
}

#[test]
fn deserialize_freeonclose_frees_data_on_every_failure_path() {
    let _guard = MEMORY_TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // SAFETY: handles and buffers come from the API and are used per its
    // contract.
    unsafe {
        let db = open_memory();
        let schema = c("temp");

        // Allocate a sizable invalid buffer so a leak is unambiguous.
        let run_failure = |schema: *const c_char,
                            db: *mut sqlite3,
                            sz_db: i64,
                            sz_buf: i64,
                            expected: i32| {
            let before = sqlite3_memory_used();
            let data = sqlite3_malloc(4096);
            assert!(!data.is_null());
            ptr::write_bytes(data.cast::<u8>(), 0xA5, 4096);
            let rc = sqlite3_deserialize(
                db,
                schema,
                data.cast(),
                sz_db,
                sz_buf,
                SQLITE_DESERIALIZE_FREEONCLOSE,
            );
            assert_eq!(rc, expected);
            let after = sqlite3_memory_used();
            assert!(
                after < before + 1024,
                "FREEONCLOSE buffer leaked: before={before} after={after}"
            );
        };

        // Invalid magic.
        run_failure(ptr::null(), db, 4096, 4096, SQLITE_NOTADB);
        // Wrong schema.
        run_failure(schema.as_ptr(), db, 4096, 4096, SQLITE_ERROR);
        // Invalid sizes.
        run_failure(ptr::null(), db, -1, 4096, SQLITE_ERROR);
        run_failure(ptr::null(), db, 4097, 4096, SQLITE_ERROR);
        // NULL connection.
        run_failure(ptr::null(), ptr::null_mut(), 4096, 4096, SQLITE_MISUSE);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn result_str_finish_with_null_context_frees_the_builder() {
    let _guard = MEMORY_TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // SAFETY: builders come from sqlite3_str_new and are finished exactly once.
    unsafe {
        let text = c("abc");
        let baseline = sqlite3_memory_used();
        for _ in 0..20_000 {
            let builder = sqlite3_str_new(ptr::null_mut());
            assert!(!builder.is_null());
            sqlite3_str_appendall(builder, text.as_ptr());
            sqlite3_result_str(ptr::null_mut(), builder, 2);
        }
        let after = sqlite3_memory_used();
        assert!(
            after < baseline + 64 * 1024,
            "sqlite3_result_str(SQLITE_FINISH, NULL) leaked: baseline={baseline} after={after}"
        );
    }
}
