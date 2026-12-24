//! ABI tests for the session extension: recording changes, changesets,
//! patchsets, iterators, apply and invert.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_CHANGESET_ABORT, SQLITE_CHANGESET_CONFLICT, SQLITE_CHANGESET_OMIT,
    SQLITE_DONE, SQLITE_INSERT, SQLITE_OK, SQLITE_ROW, SQLITE_SESSION_OBJCONFIG_SIZE,
    SQLITE_UPDATE, sqlite3, sqlite3_changeset_iter, sqlite3_close,
    sqlite3_exec, sqlite3_finalize, sqlite3_free, sqlite3_open, sqlite3_prepare_v2, sqlite3_session, sqlite3_step,
    sqlite3_stmt, sqlite3changeset_apply, sqlite3changeset_finalize, sqlite3changeset_invert,
    sqlite3changeset_new, sqlite3changeset_next, sqlite3changeset_old, sqlite3changeset_op,
    sqlite3changeset_pk, sqlite3changeset_start, sqlite3session_attach,
    sqlite3session_changeset, sqlite3session_changeset_size, sqlite3session_create,
    sqlite3session_delete, sqlite3session_isempty, sqlite3session_object_config,
    sqlite3session_patchset,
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

unsafe fn scalar_text(db: *mut sqlite3, sql: &str) -> String {
    let sql = c(sql);
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    // SAFETY: db is live and sql is a valid C string.
    assert_eq!(
        unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
        SQLITE_OK
    );
    // SAFETY: stmt is live.
    assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
    // SAFETY: stmt has a current row.
    let text = unsafe { rusty_sqlite_ffi::sqlite3_column_text(stmt, 0) };
    // SAFETY: text is NUL-terminated.
    let value = unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned();
    // SAFETY: stmt is finalized once.
    assert_eq!(unsafe { sqlite3_finalize(stmt) }, SQLITE_OK);
    value
}

unsafe fn create(db: *mut sqlite3) {
    assert_eq!(
        unsafe {
            exec(
                db,
                "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c REAL); \
                 CREATE TABLE other(x INTEGER PRIMARY KEY, y);",
            )
        },
        SQLITE_OK
    );
}

unsafe extern "C" fn conflict_abort(
    _ctx: *mut core::ffi::c_void,
    _kind: i32,
    _iter: *mut sqlite3_changeset_iter,
) -> i32 {
    SQLITE_CHANGESET_ABORT
}

#[test]
fn session_records_changes_and_applies_changeset() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let source = open_memory();
        let dest = open_memory();
        create(source);
        create(dest);
        assert_eq!(
            exec(
                source,
                "INSERT INTO t VALUES(0, 'zero', 0.5);"
            ),
            SQLITE_OK
        );
        assert_eq!(exec(dest, "INSERT INTO t VALUES(0, 'zero', 0.5);"), SQLITE_OK);

        let mut session: *mut sqlite3_session = ptr::null_mut();
        let main = c("main");
        assert_eq!(
            sqlite3session_create(source, main.as_ptr(), &mut session),
            SQLITE_OK
        );
        assert!(sqlite3session_isempty(session) != 0);
        let table = c("t");
        let mut size_enabled: i32 = 1;
        assert_eq!(
            sqlite3session_object_config(
                session,
                SQLITE_SESSION_OBJCONFIG_SIZE,
                (&raw mut size_enabled).cast()
            ),
            SQLITE_OK
        );
        assert_eq!(size_enabled, 1);
        assert_eq!(sqlite3session_attach(session, table.as_ptr()), SQLITE_OK);

        assert_eq!(
            exec(
                source,
                "INSERT INTO t VALUES(1, 'one', 1.5), (2, 'two', 2.5), (3, 'three', 3.5); \
                 UPDATE t SET b = 'ZERO' WHERE a = 0; \
                 UPDATE t SET b = 'ONE' WHERE a = 1; \
                 DELETE FROM t WHERE a = 3;"
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3session_isempty(session), 0);
        assert!(sqlite3session_changeset_size(session) > 0);

        let mut n_changeset: i32 = 0;
        let mut changeset: *mut core::ffi::c_void = ptr::null_mut();
        assert_eq!(
            sqlite3session_changeset(session, &mut n_changeset, &mut changeset),
            SQLITE_OK
        );
        assert!(!changeset.is_null());
        assert!(n_changeset > 0);

        // Iterating reports the INSERT and UPDATE (the INSERT+DELETE pair for
        // row 3 cancels out).
        let mut iter: *mut sqlite3_changeset_iter = ptr::null_mut();
        assert_eq!(
            sqlite3changeset_start(&mut iter, n_changeset, changeset),
            SQLITE_OK
        );
        let mut ops = Vec::new();
        let mut inserted_values = Vec::new();
        let mut visited = 0;
        loop {
            let rc = sqlite3changeset_next(iter);
            if rc != SQLITE_ROW {
                assert_eq!(rc, SQLITE_DONE);
                break;
            }
            visited += 1;
            let mut table_name: *const core::ffi::c_char = ptr::null();
            let mut n_col: i32 = 0;
            let mut op: i32 = 0;
            let mut indirect: i32 = 0;
            assert_eq!(
                sqlite3changeset_op(
                    iter,
                    &mut table_name,
                    &mut n_col,
                    &mut op,
                    &mut indirect
                ),
                SQLITE_OK
            );
            assert_eq!(CStr::from_ptr(table_name).to_str().unwrap(), "t");
            assert_eq!(n_col, 3);
            assert_eq!(indirect, 0);
            ops.push(op);
            let mut pk: *mut u8 = ptr::null_mut();
            let mut pk_cols: i32 = 0;
            assert_eq!(sqlite3changeset_pk(iter, &mut pk, &mut pk_cols), SQLITE_OK);
            assert_eq!(pk_cols, 3);
            // SAFETY: pk points to pk_cols bytes.
            let flags = std::slice::from_raw_parts(pk, 3);
            assert_eq!(flags, &[1, 0, 0]);
            if op == SQLITE_INSERT {
                let mut value: *mut rusty_sqlite_ffi::sqlite3_value = ptr::null_mut();
                assert_eq!(sqlite3changeset_new(iter, 0, &mut value), SQLITE_OK);
                assert!(!value.is_null());
                inserted_values.push(rusty_sqlite_ffi::sqlite3_value_int64(value));
            } else {
                assert_eq!(op, SQLITE_UPDATE);
                let mut old_value: *mut rusty_sqlite_ffi::sqlite3_value = ptr::null_mut();
                assert_eq!(sqlite3changeset_old(iter, 1, &mut old_value), SQLITE_OK);
                assert!(!old_value.is_null());
                assert_eq!(
                    CStr::from_ptr(rusty_sqlite_ffi::sqlite3_value_text(old_value))
                        .to_str()
                        .unwrap(),
                    "zero"
                );
                let mut new_value: *mut rusty_sqlite_ffi::sqlite3_value = ptr::null_mut();
                assert_eq!(sqlite3changeset_new(iter, 1, &mut new_value), SQLITE_OK);
                assert_eq!(
                    CStr::from_ptr(rusty_sqlite_ffi::sqlite3_value_text(new_value))
                        .to_str()
                        .unwrap(),
                    "ZERO"
                );
            }
        }
        assert_eq!(visited, 3);
        assert_eq!(inserted_values, [1, 2]);
        assert!(ops.contains(&SQLITE_INSERT));
        assert!(ops.contains(&SQLITE_UPDATE));
        assert_eq!(sqlite3changeset_finalize(iter), SQLITE_OK);

        // Apply the changeset to the destination database.
        assert_eq!(
            sqlite3changeset_apply(
                dest,
                n_changeset,
                changeset,
                None,
                Some(conflict_abort),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert_eq!(
            scalar_text(
                dest,
                "SELECT group_concat(a || ':' || b || ':' || c, ',') FROM (SELECT a,b,c FROM t ORDER BY a)"
            ),
            "0:ZERO:0.5,1:ONE:1.5,2:two:2.5"
        );
        assert_eq!(scalar_text(dest, "SELECT count(*) FROM t"), "3");

        // Invert the changeset and apply it; the destination returns to empty.
        let mut n_inverse: i32 = 0;
        let mut inverse: *mut core::ffi::c_void = ptr::null_mut();
        assert_eq!(
            sqlite3changeset_invert(n_changeset, changeset, &mut n_inverse, &mut inverse),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3changeset_apply(
                dest,
                n_inverse,
                inverse,
                None,
                Some(conflict_abort),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert_eq!(scalar_text(dest, "SELECT count(*) FROM t"), "1");
        assert_eq!(scalar_text(dest, "SELECT b FROM t WHERE a = 0"), "zero");

        sqlite3_free(inverse);
        sqlite3_free(changeset);
        sqlite3session_delete(session);
        assert_eq!(sqlite3_close(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(source), SQLITE_OK);
    }
}

#[test]
fn session_patchset_round_trip() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let source = open_memory();
        let dest = open_memory();
        create(source);
        create(dest);

        let mut session: *mut sqlite3_session = ptr::null_mut();
        let main = c("main");
        assert_eq!(
            sqlite3session_create(source, main.as_ptr(), &mut session),
            SQLITE_OK
        );
        let table = c("t");
        assert_eq!(sqlite3session_attach(session, table.as_ptr()), SQLITE_OK);
        assert_eq!(
            exec(
                source,
                "INSERT INTO t VALUES(10, 'ten', 10.0); UPDATE t SET c = 11.0 WHERE a = 10;"
            ),
            SQLITE_OK
        );
        let mut n_patchset: i32 = 0;
        let mut patchset: *mut core::ffi::c_void = ptr::null_mut();
        assert_eq!(
            sqlite3session_patchset(session, &mut n_patchset, &mut patchset),
            SQLITE_OK
        );
        assert!(!patchset.is_null());
        assert_eq!(
            sqlite3changeset_apply(
                dest,
                n_patchset,
                patchset,
                None,
                Some(conflict_abort),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert_eq!(scalar_text(dest, "SELECT b || ':' || c FROM t WHERE a = 10"), "ten:11.0");
        sqlite3_free(patchset);
        sqlite3session_delete(session);
        assert_eq!(sqlite3_close(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(source), SQLITE_OK);
    }
}

#[test]
fn session_table_filter_and_conflict_handler() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let source = open_memory();
        let dest = open_memory();
        create(source);
        create(dest);

        unsafe extern "C" fn filter(
            _ctx: *mut core::ffi::c_void,
            table: *const core::ffi::c_char,
        ) -> i32 {
            // SAFETY: table is NUL-terminated during the callback.
            i32::from(unsafe { CStr::from_ptr(table) }.to_bytes() == b"t")
        }

        let mut session: *mut sqlite3_session = ptr::null_mut();
        let main = c("main");
        assert_eq!(
            sqlite3session_create(source, main.as_ptr(), &mut session),
            SQLITE_OK
        );
        rusty_sqlite_ffi::sqlite3session_table_filter(session, Some(filter), ptr::null_mut());
        assert_eq!(sqlite3session_attach(session, ptr::null()), SQLITE_OK);
        assert_eq!(
            exec(
                source,
                "INSERT INTO t VALUES(1, 'x', 1.0); INSERT INTO other VALUES(1, 2);"
            ),
            SQLITE_OK
        );
        let mut n: i32 = 0;
        let mut changeset: *mut core::ffi::c_void = ptr::null_mut();
        assert_eq!(
            sqlite3session_changeset(session, &mut n, &mut changeset),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3changeset_apply(
                dest,
                n,
                changeset,
                None,
                Some(conflict_abort),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert_eq!(scalar_text(dest, "SELECT count(*) FROM t"), "1");
        assert_eq!(scalar_text(dest, "SELECT count(*) FROM other"), "0");

        // A duplicate INSERT invokes the conflict handler; OMIT leaves the row.
        assert_eq!(
            exec(
                dest,
                "DELETE FROM t WHERE a = 1; INSERT INTO t VALUES(1, 'existing', 9.0);"
            ),
            SQLITE_OK
        );
        unsafe extern "C" fn omit_conflict(
            _ctx: *mut core::ffi::c_void,
            kind: i32,
            _iter: *mut sqlite3_changeset_iter,
        ) -> i32 {
            if kind == SQLITE_CHANGESET_CONFLICT {
                SQLITE_CHANGESET_OMIT
            } else {
                SQLITE_CHANGESET_ABORT
            }
        }
        assert_eq!(
            sqlite3changeset_apply(
                dest,
                n,
                changeset,
                None,
                Some(omit_conflict),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert_eq!(scalar_text(dest, "SELECT b FROM t WHERE a = 1"), "existing");

        sqlite3_free(changeset);
        sqlite3session_delete(session);
        assert_eq!(sqlite3_close(dest), SQLITE_OK);
        assert_eq!(sqlite3_close(source), SQLITE_OK);
    }
}
