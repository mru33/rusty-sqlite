//! Targeted C API parity test for `sqlite3_db_name`.

use std::ffi::CStr;
use std::ptr;

use rusty_sqlite_ffi::{SQLITE_OK, sqlite3, sqlite3_close, sqlite3_db_name, sqlite3_open};

#[test]
fn db_name_main_and_temp_slots() {
    // SAFETY: raw pointers come from this API and are used per contract.
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        let name = c":memory:".as_ptr();
        assert_eq!(sqlite3_open(name, &mut db), SQLITE_OK);
        assert!(!db.is_null());

        let main = sqlite3_db_name(db, 0);
        assert!(!main.is_null());
        assert_eq!(CStr::from_ptr(main).to_bytes(), b"main");

        // SQLite always exposes the temp schema slot at index 1.
        let temp = sqlite3_db_name(db, 1);
        assert!(!temp.is_null());
        assert_eq!(CStr::from_ptr(temp).to_bytes(), b"temp");

        assert!(sqlite3_db_name(db, 2).is_null());
        assert!(sqlite3_db_name(ptr::null_mut(), 0).is_null());

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
