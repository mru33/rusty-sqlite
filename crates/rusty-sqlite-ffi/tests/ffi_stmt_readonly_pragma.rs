//! Oracle-differential check for `sqlite3_stmt_readonly` on PRAGMA forms.
//! Expected values were verified against the system libsqlite3 oracle.

use std::ffi::CString;
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_OK, sqlite3, sqlite3_close, sqlite3_finalize, sqlite3_open, sqlite3_prepare_v2,
    sqlite3_stmt, sqlite3_stmt_readonly,
};

fn c(sql: &str) -> CString {
    CString::new(sql).unwrap()
}

fn prepare(db: *mut sqlite3, sql: &str) -> *mut sqlite3_stmt {
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    let sql = c(sql);
    let rc = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    assert_eq!(rc, SQLITE_OK, "prepare failed for: {sql:?}");
    assert!(!stmt.is_null());
    stmt
}

#[test]
fn pragma_readonly_matches_oracle() {
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(c(":memory:").as_ptr(), &mut db), SQLITE_OK);

        // Oracle (system libsqlite3 / SQLite 3.55.0 behavior): journal_mode and
        // wal_checkpoint are reported as not readonly in both read and set forms.
        let cases: &[(&str, i32)] = &[
            ("PRAGMA journal_mode", 0),
            ("PRAGMA journal_mode=delete", 0),
            ("PRAGMA wal_checkpoint", 0),
            ("PRAGMA wal_checkpoint(PASSIVE)", 0),
            ("PRAGMA user_version", 1),
            ("PRAGMA user_version=5", 0),
        ];

        for (sql, expected) in cases {
            let stmt = prepare(db, sql);
            let got = sqlite3_stmt_readonly(stmt);
            assert_eq!(got, *expected, "sqlite3_stmt_readonly mismatch for: {sql}");
            assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        }

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
