//! ABI tests for extended result codes, byte offsets and error state resets.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_CONSTRAINT, SQLITE_CONSTRAINT_CHECK, SQLITE_CONSTRAINT_FOREIGNKEY,
    SQLITE_CONSTRAINT_NOTNULL, SQLITE_CONSTRAINT_PRIMARYKEY, SQLITE_CONSTRAINT_UNIQUE,
    SQLITE_ERROR, SQLITE_NOMEM, SQLITE_OK, sqlite3, sqlite3_close, sqlite3_errcode,
    sqlite3_error_offset, sqlite3_errmsg, sqlite3_errstr, sqlite3_exec, sqlite3_extended_errcode,
    sqlite3_extended_result_codes, sqlite3_open, sqlite3_prepare_v2, sqlite3_stmt, sqlite3_step,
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

#[test]
fn extended_result_codes_follow_the_connection_flag() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(
                db,
                "CREATE TABLE p(id INTEGER PRIMARY KEY); \
                 CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT NOT NULL UNIQUE, \
                 c CHECK(c > 0), pid REFERENCES p(id)); PRAGMA foreign_keys = ON;"
            ),
            SQLITE_OK
        );
        assert_eq!(exec(db, "INSERT INTO p VALUES(1)"), SQLITE_OK);
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(1,'x',1,1)"),
            SQLITE_OK
        );

        // With extended result codes disabled the API returns the primary code.
        assert_eq!(exec(db, "INSERT INTO t VALUES(1,'y',1,1)"), SQLITE_CONSTRAINT);
        assert_eq!(sqlite3_errcode(db), SQLITE_CONSTRAINT);
        assert_eq!(sqlite3_extended_errcode(db), SQLITE_CONSTRAINT_PRIMARYKEY);
        assert_eq!(
            CStr::from_ptr(sqlite3_errmsg(db)).to_str().unwrap(),
            "UNIQUE constraint failed: t.a"
        );

        assert_eq!(exec(db, "INSERT INTO t VALUES(2,'x',1,1)"), SQLITE_CONSTRAINT);
        assert_eq!(sqlite3_extended_errcode(db), SQLITE_CONSTRAINT_UNIQUE);
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,NULL,1,1)"),
            SQLITE_CONSTRAINT
        );
        assert_eq!(sqlite3_extended_errcode(db), SQLITE_CONSTRAINT_NOTNULL);
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,'z',-1,1)"),
            SQLITE_CONSTRAINT
        );
        assert_eq!(sqlite3_extended_errcode(db), SQLITE_CONSTRAINT_CHECK);
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,'z',1,99)"),
            SQLITE_CONSTRAINT
        );
        assert_eq!(sqlite3_extended_errcode(db), SQLITE_CONSTRAINT_FOREIGNKEY);

        // Enabling extended result codes makes both the return and errcode extended.
        assert_eq!(sqlite3_extended_result_codes(db, 1), SQLITE_OK);
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(1,'y',1,1)"),
            SQLITE_CONSTRAINT_PRIMARYKEY
        );
        assert_eq!(sqlite3_errcode(db), SQLITE_CONSTRAINT_PRIMARYKEY);
        assert_eq!(
            sqlite3_extended_errcode(db),
            SQLITE_CONSTRAINT_PRIMARYKEY
        );
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,'x',1,1)"),
            SQLITE_CONSTRAINT_UNIQUE
        );
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,NULL,1,1)"),
            SQLITE_CONSTRAINT_NOTNULL
        );
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,'z',-1,1)"),
            SQLITE_CONSTRAINT_CHECK
        );
        assert_eq!(
            exec(db, "INSERT INTO t VALUES(2,'z',1,99)"),
            SQLITE_CONSTRAINT_FOREIGNKEY
        );
        assert_eq!(sqlite3_extended_result_codes(db, 0), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES(2,'x',1,1)"), SQLITE_CONSTRAINT);
        assert_eq!(sqlite3_errcode(db), SQLITE_CONSTRAINT);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn error_offset_reports_syntax_positions_and_success_clears_error() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("SELEC 1");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_ERROR
        );
        assert!(stmt.is_null());
        assert_eq!(sqlite3_errcode(db), SQLITE_ERROR);
        assert_eq!(sqlite3_extended_errcode(db), SQLITE_ERROR);
        assert_eq!(sqlite3_error_offset(db), 0);

        let sql = c("SELECT 1");
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        // A successful prepare clears the previous error state.
        assert_eq!(sqlite3_errcode(db), SQLITE_OK);
        assert_eq!(
            CStr::from_ptr(sqlite3_errmsg(db)).to_str().unwrap(),
            "not an error"
        );
        assert_eq!(sqlite3_error_offset(db), -1);
        assert_eq!(sqlite3_step(stmt), 100);
        assert_eq!(rusty_sqlite_ffi::sqlite3_finalize(stmt), SQLITE_OK);

        // Parse errors carry their byte offset; later errors clear it.
        let sql = c("SELECT 1 2");
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_ERROR
        );
        assert_eq!(sqlite3_error_offset(db), 9);

        assert_eq!(
            exec(db, "CREATE TABLE t(a INTEGER PRIMARY KEY)"),
            SQLITE_OK
        );
        assert_eq!(exec(db, "INSERT INTO t VALUES(1)"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES(1)"), SQLITE_CONSTRAINT);
        assert_eq!(sqlite3_error_offset(db), -1);

        // An unknown column in a SELECT reports the column token's offset.
        let sql = c("SELECT nosuch FROM t");
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_ERROR);
        assert_eq!(sqlite3_error_offset(db), 7);
        assert_eq!(rusty_sqlite_ffi::sqlite3_finalize(stmt), SQLITE_ERROR);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn null_handle_error_codes_match_sqlite_contract() {
    // SAFETY: passing NULL is the case under test; the C API defines it.
    unsafe {
        assert_eq!(sqlite3_errcode(ptr::null_mut()), SQLITE_NOMEM);
        assert_eq!(sqlite3_extended_errcode(ptr::null_mut()), SQLITE_NOMEM);
        assert_eq!(
            CStr::from_ptr(sqlite3_errmsg(ptr::null_mut()))
                .to_str()
                .unwrap(),
            "out of memory"
        );
    }
}

#[test]
fn errstr_matches_sqlite_primary_codes() {
    // Strings match SQLite 3.55 (sqlite3.c sqlite3ErrStr).
    unsafe fn s(code: i32) -> String {
        // SAFETY: sqlite3_errstr returns a static NUL-terminated string.
        unsafe { CStr::from_ptr(sqlite3_errstr(code)) }
            .to_str()
            .unwrap()
            .to_owned()
    }
    // SAFETY: returns static strings.
    unsafe {
        assert_eq!(s(SQLITE_OK), "not an error");
        assert_eq!(s(SQLITE_ERROR), "SQL logic error");
        assert_eq!(s(2), "unknown error"); // SQLITE_INTERNAL
        assert_eq!(s(3), "access permission denied"); // SQLITE_PERM
        assert_eq!(s(4), "query aborted");
        assert_eq!(s(5), "database is locked");
        assert_eq!(s(6), "database table is locked");
        assert_eq!(s(7), "out of memory");
        assert_eq!(s(8), "attempt to write a readonly database");
        assert_eq!(s(9), "interrupted");
        assert_eq!(s(10), "disk I/O error");
        assert_eq!(s(11), "database disk image is malformed");
        assert_eq!(s(12), "unknown operation");
        assert_eq!(s(13), "database or disk is full");
        assert_eq!(s(14), "unable to open database file");
        assert_eq!(s(15), "locking protocol");
        assert_eq!(s(17), "database schema has changed");
        assert_eq!(s(18), "string or blob too big");
        assert_eq!(s(19), "constraint failed");
        assert_eq!(s(20), "datatype mismatch");
        assert_eq!(s(21), "bad parameter or other API misuse");
        assert_eq!(s(23), "authorization denied");
        assert_eq!(s(25), "column index out of range");
        assert_eq!(s(26), "file is not a database");
        assert_eq!(s(27), "notification message");
        assert_eq!(s(28), "warning message");
        assert_eq!(s(100), "another row available");
        assert_eq!(s(101), "no more rows available");
        // unknown / unmapped
        assert_eq!(s(999), "unknown error");
        // extended code masks to primary
        assert_eq!(s(SQLITE_CONSTRAINT_PRIMARYKEY), "constraint failed");
    }
}

#[test]
fn errstr_uses_full_extended_code_like_sqlite() {
    unsafe fn s(code: i32) -> String {
        // SAFETY: returns a static NUL-terminated string.
        unsafe { CStr::from_ptr(sqlite3_errstr(code)) }
            .to_str()
            .unwrap()
            .to_owned()
    }

    // SAFETY: returns static strings.
    unsafe {
        // Oracle special case: ABORT_ROLLBACK has its own message.
        assert_eq!(s(516), "abort due to ROLLBACK"); // SQLITE_ABORT_ROLLBACK
        assert_eq!(s(4), "query aborted"); // primary ABORT
        // Other extended codes fall back to the primary message.
        assert_eq!(s(1555), "constraint failed"); // CONSTRAINT_PRIMARYKEY
        assert_eq!(s(2067), "constraint failed"); // CONSTRAINT_UNIQUE
        assert_eq!(s(787), "constraint failed");  // CONSTRAINT_FOREIGNKEY
        assert_eq!(s(1299), "constraint failed"); // CONSTRAINT_NOTNULL
        assert_eq!(s(275), "constraint failed");  // CONSTRAINT_CHECK
        assert_eq!(s(261), "database is locked");  // BUSY_RECOVERY
        assert_eq!(s(539), "notification message"); // NOTICE_RECOVER_WAL
        assert_eq!(s(256), "not an error"); // OK_LOAD_PERMANENTLY
        // Unknown / out of range still unknown.
        assert_eq!(s(999), "unknown error");
        assert_eq!(s(-1), "unknown error");
    }
}
