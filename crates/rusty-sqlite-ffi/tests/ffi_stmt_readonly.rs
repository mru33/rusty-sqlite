//! Oracle-differential check for `sqlite3_stmt_readonly`.
//! Expected values were verified against the bundled SQLite 3.55.0 oracle.

use std::ffi::CString;
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_OK, sqlite3, sqlite3_close, sqlite3_exec, sqlite3_finalize, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_stmt, sqlite3_stmt_readonly,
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
fn readonly_matches_oracle_for_explain_and_reindex() {
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(c(":memory:").as_ptr(), &mut db), SQLITE_OK);
        assert_eq!(
            sqlite3_exec(
                db,
                c("CREATE TABLE t(x)").as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            ),
            SQLITE_OK
        );

        let cases: &[(&str, i32)] = &[
            ("SELECT 1", 1),
            ("EXPLAIN SELECT 1", 1),
            ("EXPLAIN QUERY PLAN SELECT 1", 1),
            ("EXPLAIN BEGIN", 1),
            ("EXPLAIN INSERT INTO t VALUES(1)", 0),
            ("EXPLAIN QUERY PLAN INSERT INTO t VALUES(1)", 0),
            ("EXPLAIN VACUUM", 0),
            ("EXPLAIN REINDEX", 1),
            ("REINDEX", 1),
            ("REINDEX t", 1),
            ("ANALYZE", 0),
            ("VACUUM", 0),
            ("INSERT INTO t VALUES(1)", 0),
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
