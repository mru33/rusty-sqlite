//! Rust-side smoke test for the C ABI surface.
//!
//! This exercises the exported `extern "C"` functions exactly as a C caller
//! would (raw pointers, `unsafe` calls). It exists because the WSL image used
//! for development does not always ship a C compiler; `tests/smoke.c` is the
//! canonical C test when one is available.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_DONE, SQLITE_OK, SQLITE_RANGE, SQLITE_ROW, sqlite3, sqlite3_bind_int,
    sqlite3_bind_parameter_count, sqlite3_bind_text, sqlite3_close, sqlite3_column_count,
    sqlite3_column_int, sqlite3_column_text, sqlite3_errmsg, sqlite3_finalize, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_reset, sqlite3_step, sqlite3_stmt,
};

fn c(sql: &str) -> CString {
    CString::new(sql).unwrap()
}

#[test]
fn open_prepare_step_bind_and_columns() {
    // SAFETY: every pointer below comes from this API and is used according
    // to its documented contract; strings are NUL-terminated CStrings that
    // outlive the calls.
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        let name = c(":memory:");
        assert_eq!(sqlite3_open(name.as_ptr(), &mut db), SQLITE_OK);
        assert!(!db.is_null());

        let ddl = c("CREATE TABLE t(a INTEGER, b TEXT)");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, ddl.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_DONE);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);

        let insert = c("INSERT INTO t VALUES (?, ?)");
        let mut tail: *const core::ffi::c_char = ptr::null();
        assert_eq!(
            sqlite3_prepare_v2(db, insert.as_ptr(), -1, &mut stmt, &mut tail),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_parameter_count(stmt), 2);
        assert_eq!(sqlite3_bind_int(stmt, 1, 42), SQLITE_OK);
        let answer = c("answer");
        assert_eq!(
            sqlite3_bind_text(stmt, 2, answer.as_ptr(), -1, None),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_DONE);
        assert_eq!(sqlite3_reset(stmt), SQLITE_OK);
        assert_eq!(sqlite3_bind_int(stmt, 1, 7), SQLITE_OK);
        let seven = c("seven");
        assert_eq!(
            sqlite3_bind_text(stmt, 2, seven.as_ptr(), -1, None),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_DONE);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);

        let select = c("SELECT a, b FROM t ORDER BY a");
        assert_eq!(
            sqlite3_prepare_v2(db, select.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        let mut rows = Vec::new();
        loop {
            let rc = sqlite3_step(stmt);
            if rc != SQLITE_ROW {
                assert_eq!(rc, SQLITE_DONE);
                break;
            }
            assert_eq!(sqlite3_column_count(stmt), 2);
            let a = sqlite3_column_int(stmt, 0);
            let b = sqlite3_column_text(stmt, 1);
            assert!(!b.is_null());
            rows.push((a, CStr::from_ptr(b.cast()).to_string_lossy().into_owned()));
        }
        assert_eq!(
            rows,
            vec![(7, "seven".to_owned()), (42, "answer".to_owned())]
        );
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);

        let param = c("SELECT ?");
        assert_eq!(
            sqlite3_prepare_v2(db, param.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_int(stmt, 2, 1), SQLITE_RANGE);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);

        let bad = c("SELEC 1");
        assert_ne!(
            sqlite3_prepare_v2(db, bad.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert!(!sqlite3_errmsg(db).is_null());

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
