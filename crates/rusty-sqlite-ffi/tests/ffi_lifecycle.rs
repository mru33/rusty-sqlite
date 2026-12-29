//! ABI tests for connection/statement lifecycle: close vs close_v2,
//! statement iteration, db handle/name, statement introspection, status
//! counters and binding transfer.

use std::ffi::CString;
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_BUSY, SQLITE_ERROR, SQLITE_OK, SQLITE_ROW, SQLITE_STMTSTATUS_RUNS, sqlite3,
    sqlite3_bind_int, sqlite3_close, sqlite3_close_v2, sqlite3_column_int, sqlite3_db_handle,
    sqlite3_db_name, sqlite3_exec, sqlite3_finalize, sqlite3_next_stmt, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_reset, sqlite3_step, sqlite3_stmt, sqlite3_stmt_busy,
    sqlite3_stmt_explain, sqlite3_stmt_isexplain, sqlite3_stmt_readonly, sqlite3_stmt_status,
    sqlite3_transfer_bindings,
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

unsafe fn prepare(db: *mut sqlite3, sql: &str) -> *mut sqlite3_stmt {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    stmt
}

#[test]
fn close_refuses_live_statements_then_succeeds() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let stmt = prepare(db, "SELECT 1");
        assert_eq!(sqlite3_close(db), SQLITE_BUSY);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn close_v2_defers_free_until_last_statement() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let first = prepare(db, "SELECT 1");
        let second = prepare(db, "SELECT 2");
        assert_eq!(sqlite3_close_v2(db), SQLITE_OK);
        // The connection stays usable through its statements.
        assert_eq!(sqlite3_step(first), SQLITE_ROW);
        assert_eq!(sqlite3_finalize(first), SQLITE_OK);
        assert_eq!(sqlite3_finalize(second), SQLITE_OK);
        // The connection was freed with the last statement; nothing to close.
    }
}

#[test]
fn next_stmt_walks_the_registry() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let first = prepare(db, "SELECT 1");
        let second = prepare(db, "SELECT 2");
        let mut seen = Vec::new();
        let mut cursor = sqlite3_next_stmt(db, ptr::null_mut());
        while !cursor.is_null() {
            seen.push(cursor);
            cursor = sqlite3_next_stmt(db, cursor);
        }
        assert_eq!(seen.len(), 2);
        assert!(seen.contains(&first));
        assert!(seen.contains(&second));
        assert_eq!(sqlite3_finalize(first), SQLITE_OK);
        assert_eq!(sqlite3_finalize(second), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn db_handle_and_db_name() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let stmt = prepare(db, "SELECT 1");
        assert_eq!(sqlite3_db_handle(stmt), db);
        let main = sqlite3_db_name(db, 0);
        assert!(!main.is_null());
        assert_eq!(std::ffi::CStr::from_ptr(main).to_str().unwrap(), "main");
        let temp = sqlite3_db_name(db, 1);
        assert!(!temp.is_null());
        assert_eq!(std::ffi::CStr::from_ptr(temp).to_str().unwrap(), "temp");
        assert!(sqlite3_db_name(db, 2).is_null());
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn statement_introspection() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let query = prepare(db, "SELECT 1");
        assert_eq!(sqlite3_stmt_readonly(query), 1);
        assert_eq!(sqlite3_stmt_busy(query), 0);
        assert_eq!(sqlite3_step(query), SQLITE_ROW);
        assert_eq!(sqlite3_stmt_busy(query), 1);
        assert_eq!(sqlite3_stmt_status(query, SQLITE_STMTSTATUS_RUNS, 0), 1);
        assert_eq!(sqlite3_stmt_status(query, SQLITE_STMTSTATUS_RUNS, 1), 1);
        assert_eq!(sqlite3_stmt_status(query, SQLITE_STMTSTATUS_RUNS, 0), 0);
        assert_eq!(sqlite3_reset(query), SQLITE_OK);
        assert_eq!(sqlite3_stmt_busy(query), 0);
        assert_eq!(sqlite3_stmt_isexplain(query), 0);
        assert_eq!(sqlite3_stmt_explain(query, 0), SQLITE_OK);
        assert_eq!(sqlite3_stmt_explain(query, 1), SQLITE_ERROR);
        assert_eq!(sqlite3_finalize(query), SQLITE_OK);

        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        let insert = prepare(db, "INSERT INTO t VALUES(1)");
        assert_eq!(sqlite3_stmt_readonly(insert), 0);
        assert_eq!(sqlite3_finalize(insert), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn transfer_bindings_moves_values() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let source = prepare(db, "SELECT ?1");
        let dest = prepare(db, "SELECT ?1 + 1");
        assert_eq!(sqlite3_bind_int(source, 1, 41), SQLITE_OK);
        assert_eq!(sqlite3_transfer_bindings(source, dest), SQLITE_OK);
        assert_eq!(sqlite3_step(dest), SQLITE_ROW);
        assert_eq!(sqlite3_column_int(dest, 0), 42);
        // The source lost its binding.
        assert_eq!(sqlite3_step(source), SQLITE_ROW);
        assert_eq!(sqlite3_column_int(source, 0), 0);
        assert_eq!(sqlite3_finalize(source), SQLITE_OK);
        assert_eq!(sqlite3_finalize(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn reset_null_returns_ok() {
    // SQLite documents: "If S is a NULL pointer, then sqlite3_reset(S) returns SQLITE_OK."
    // SAFETY: passing NULL is the case under test.
    unsafe {
        assert_eq!(sqlite3_reset(std::ptr::null_mut()), SQLITE_OK);
    }
}
