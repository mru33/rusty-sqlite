//! ABI tests for `sqlite3_limit` enforcement.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_ERROR, SQLITE_LIMIT_ATTACHED, SQLITE_LIMIT_COLUMN, SQLITE_LIMIT_COMPOUND_SELECT,
    SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_FUNCTION_ARG, SQLITE_LIMIT_LENGTH,
    SQLITE_LIMIT_SQL_LENGTH, SQLITE_LIMIT_VARIABLE_NUMBER, SQLITE_OK, SQLITE_TOOBIG, sqlite3,
    sqlite3_close, sqlite3_errmsg, sqlite3_limit, sqlite3_open, sqlite3_prepare_v2,
    sqlite3_stmt,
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

unsafe fn prepare(db: *mut sqlite3, sql: &str) -> i32 {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live, sql is a C string, stmt is writable.
    let rc = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if !stmt.is_null() {
        // SAFETY: stmt was just prepared.
        unsafe { rusty_sqlite_ffi::sqlite3_finalize(stmt) };
    }
    rc
}

fn message(db: *mut sqlite3) -> String {
    // SAFETY: db is live and sqlite3_errmsg returns a NUL-terminated string.
    unsafe { CStr::from_ptr(sqlite3_errmsg(db)) }
        .to_str()
        .unwrap()
        .to_owned()
}

#[test]
fn default_limits_match_sqlite() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1), 1_000_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, -1), 1_000_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_COLUMN, -1), 2000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_EXPR_DEPTH, -1), 1000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_COMPOUND_SELECT, -1), 500);
        assert_eq!(
            sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_VDBE_OP, -1),
            250_000_000
        );
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_FUNCTION_ARG, -1), 1000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_ATTACHED, -1), 10);
        assert_eq!(
            sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, -1),
            50_000
        );
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_VARIABLE_NUMBER, -1), 32_766);
        assert_eq!(
            sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_TRIGGER_DEPTH, -1),
            1000
        );
        assert_eq!(
            sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_WORKER_THREADS, -1),
            0
        );
        assert_eq!(sqlite3_limit(db, 99, -1), -1);
        assert_eq!(sqlite3_limit(db, 99, 5), -1);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn limits_are_enforced_while_preparing() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();

        sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, 8);
        assert_eq!(prepare(db, "SELECT 1, 2, 3"), SQLITE_TOOBIG);
        assert_eq!(message(db), "string or blob too big");
        sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, 1_000_000_000);

        sqlite3_limit(db, SQLITE_LIMIT_VARIABLE_NUMBER, 2);
        assert_eq!(prepare(db, "SELECT ?1, ?2, ?3"), SQLITE_ERROR);
        assert_eq!(message(db), "variable number must be between ?1 and ?2");
        sqlite3_limit(db, SQLITE_LIMIT_VARIABLE_NUMBER, 32_766);

        sqlite3_limit(db, SQLITE_LIMIT_COLUMN, 2);
        assert_eq!(prepare(db, "CREATE TABLE t(a, b, c)"), SQLITE_ERROR);
        assert_eq!(message(db), "too many columns on t");
        assert_eq!(prepare(db, "SELECT 1, 2, 3"), SQLITE_ERROR);
        assert_eq!(message(db), "too many columns in result set");
        sqlite3_limit(db, SQLITE_LIMIT_COLUMN, 2000);

        sqlite3_limit(db, SQLITE_LIMIT_EXPR_DEPTH, 3);
        assert_eq!(prepare(db, "SELECT 1+1+1+1+1+1"), SQLITE_ERROR);
        assert_eq!(message(db), "Expression tree is too large (maximum depth 3)");
        assert_eq!(prepare(db, "SELECT ((((((((1))))))))"), SQLITE_OK, "{}", message(db));
        sqlite3_limit(db, SQLITE_LIMIT_EXPR_DEPTH, 1000);

        sqlite3_limit(db, SQLITE_LIMIT_COMPOUND_SELECT, 2);
        assert_eq!(
            prepare(db, "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3"),
            SQLITE_ERROR
        );
        assert_eq!(message(db), "too many terms in compound SELECT");
        sqlite3_limit(db, SQLITE_LIMIT_COMPOUND_SELECT, 500);

        sqlite3_limit(db, SQLITE_LIMIT_FUNCTION_ARG, 2);
        assert_eq!(prepare(db, "SELECT substr('abc', 1, 2)"), SQLITE_ERROR);
        assert_eq!(message(db), "too many arguments on function substr");
        sqlite3_limit(db, SQLITE_LIMIT_FUNCTION_ARG, 1000);

        sqlite3_limit(db, SQLITE_LIMIT_ATTACHED, 0);
        let attach = c("ATTACH ':memory:' AS aux");
        assert_eq!(
            rusty_sqlite_ffi::sqlite3_exec(
                db,
                attach.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut()
            ),
            SQLITE_ERROR
        );
        assert_eq!(message(db), "too many attached databases - max 0");
        sqlite3_limit(db, SQLITE_LIMIT_ATTACHED, 10);

        // SQLITE_LIMIT_LENGTH has a floor of 30 (SQLITE_MIN_LENGTH), so a
        // request for 4 leaves the limit at 30 and binding 31 bytes fails.
        sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 4);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1), 30);
        let sql = c("SELECT ?1");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        let too_long = c(&"x".repeat(31));
        assert_eq!(
            rusty_sqlite_ffi::sqlite3_bind_text(stmt, 1, too_long.as_ptr(), 31, None),
            SQLITE_TOOBIG
        );
        assert_eq!(rusty_sqlite_ffi::sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn limit_clamps_to_hard_bounds_like_sqlite() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();

        // Above the hard max clamps to the hard max.
        let old = sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 2_147_483_647);
        assert_eq!(old, 1_000_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1), 1_000_000_000);

        // LENGTH has a minimum floor of 30 (SQLITE_MIN_LENGTH).
        let old = sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 0);
        assert_eq!(old, 1_000_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1), 30);
        let old = sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 1);
        assert_eq!(old, 30);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1), 30);

        // Other limits accept 0 (no LENGTH-style floor).
        let old = sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, 0);
        assert_eq!(old, 1_000_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, -1), 0);

        // Worker threads clamp to hard max 8.
        let old = sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_WORKER_THREADS, 999);
        assert_eq!(old, 0);
        assert_eq!(
            sqlite3_limit(db, rusty_sqlite_ffi::SQLITE_LIMIT_WORKER_THREADS, -1),
            8
        );

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
