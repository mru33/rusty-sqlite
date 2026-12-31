//! ABI tests for the exec surface: the remaining bind/column variants,
//! change counters and function/collation registration.
//!
//! Like `ffi_smoke.rs`, this drives the exported `extern "C"` functions with
//! raw pointers exactly as a C caller would, because the WSL image has no C
//! compiler.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::Mutex;

use rusty_sqlite_ffi::{
    SQLITE_ABORT, SQLITE_DONE, SQLITE_MISUSE, SQLITE_NULL, SQLITE_OK, SQLITE_ROW,
    SQLITE_SCANSTAT_EXPLAIN, SQLITE_SCANSTAT_NAME, SQLITE_SCANSTAT_NLOOP, SQLITE_SCANSTAT_NVISIT,
    SQLITE_TEXT, SQLITE_UTF8, sqlite3, sqlite3_bind_int, sqlite3_bind_parameter_index,
    sqlite3_bind_parameter_name, sqlite3_bind_text, sqlite3_bind_value, sqlite3_bind_zeroblob,
    sqlite3_busy_timeout, sqlite3_changes, sqlite3_close, sqlite3_collation_needed,
    sqlite3_column_blob, sqlite3_column_bytes, sqlite3_column_database_name,
    sqlite3_column_decltype, sqlite3_column_double, sqlite3_column_int, sqlite3_column_int64,
    sqlite3_column_text, sqlite3_column_type, sqlite3_column_value, sqlite3_context,
    sqlite3_context_db_handle, sqlite3_create_collation_v2, sqlite3_create_function_v2, sqlite3_create_window_function,
    sqlite3_data_count, sqlite3_errmsg, sqlite3_exec, sqlite3_expanded_sql, sqlite3_finalize,
    sqlite3_free, sqlite3_last_insert_rowid, sqlite3_next_stmt, sqlite3_open,
    sqlite3_overload_function,
    sqlite3_prepare_v2, sqlite3_result_int64, sqlite3_sql, sqlite3_step, sqlite3_stmt,
    sqlite3_stmt_scanstatus, sqlite3_stmt_scanstatus_reset, sqlite3_total_changes,
    sqlite3_user_data, sqlite3_value, sqlite3_value_int64,
};

fn c(sql: &str) -> CString {
    CString::new(sql).unwrap()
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

#[derive(Default)]
struct Collected {
    rows: Vec<Vec<Option<String>>>,
    names: Vec<String>,
}

unsafe extern "C" fn collect(
    arg: *mut core::ffi::c_void,
    count: core::ffi::c_int,
    names: *mut *mut core::ffi::c_char,
    values: *mut *mut core::ffi::c_char,
) -> core::ffi::c_int {
    // SAFETY: exec passes the `&mut Collected` we gave it, and the arrays have
    // `count` entries valid for the duration of the callback.
    let collected = unsafe { &mut *arg.cast::<Collected>() };
    let count = usize::try_from(count).unwrap_or(0);
    let mut row = Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: index is within the arrays provided by exec.
        let name = unsafe { *names.add(index) };
        if !name.is_null() && collected.names.len() == index {
            collected.names.push(
                unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        // SAFETY: as above.
        let value = unsafe { *values.add(index) };
        row.push(if value.is_null() {
            None
        } else {
            // SAFETY: a non-NULL value is NUL-terminated.
            Some(
                unsafe { CStr::from_ptr(value) }
                    .to_string_lossy()
                    .into_owned(),
            )
        });
    }
    collected.rows.push(row);
    0
}

struct FinalizeActiveArg {
    db: *mut sqlite3,
    calls: core::ffi::c_int,
}

/// Row callback that rediscovers the statement `sqlite3_exec` is stepping
/// and finalizes it, returning 0 (continue) to the exec loop.
unsafe extern "C" fn finalize_active_stmt(
    arg: *mut core::ffi::c_void,
    _count: core::ffi::c_int,
    _names: *mut *mut core::ffi::c_char,
    _values: *mut *mut core::ffi::c_char,
) -> core::ffi::c_int {
    // SAFETY: exec passes the `&mut FinalizeActiveArg` we gave it, and db
    // is the live connection the statement belongs to.
    let state = unsafe { &mut *arg.cast::<FinalizeActiveArg>() };
    state.calls += 1;
    if state.calls == 1 {
        // SAFETY: db is live and the statement returned is its active one.
        let stmt = unsafe { sqlite3_next_stmt(state.db, ptr::null_mut()) };
        assert!(!stmt.is_null());
        // SAFETY: stmt is live and finalized exactly once, here.
        unsafe { sqlite3_finalize(stmt) };
    }
    0
}

unsafe extern "C" fn abort_after_first(
    _arg: *mut core::ffi::c_void,
    _count: core::ffi::c_int,
    _names: *mut *mut core::ffi::c_char,
    _values: *mut *mut core::ffi::c_char,
) -> core::ffi::c_int {
    1
}

#[test]
fn exec_runs_batches_and_calls_back() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(
                db,
                "CREATE TABLE t(a INTEGER, b TEXT); INSERT INTO t VALUES(1,'x'),(2,NULL)"
            ),
            SQLITE_OK
        );

        let mut collected = Collected::default();
        let query = c("SELECT a, b FROM t ORDER BY a");
        let rc = sqlite3_exec(
            db,
            query.as_ptr(),
            Some(collect),
            (&raw mut collected).cast(),
            ptr::null_mut(),
        );
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(collected.names, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(
            collected.rows,
            vec![
                vec![Some("1".to_owned()), Some("x".to_owned())],
                vec![Some("2".to_owned()), None],
            ]
        );

        // A callback that returns non-zero stops execution with SQLITE_ABORT.
        let rc = sqlite3_exec(
            db,
            query.as_ptr(),
            Some(abort_after_first),
            ptr::null_mut(),
            ptr::null_mut(),
        );
        assert_eq!(rc, SQLITE_ABORT);

        // Errors fill errmsg, which the caller releases with sqlite3_free.
        let bad = c("SELECT * FROM missing");
        let mut errmsg: *mut core::ffi::c_char = ptr::null_mut();
        let rc = sqlite3_exec(db, bad.as_ptr(), None, ptr::null_mut(), &mut errmsg);
        assert_ne!(rc, SQLITE_OK);
        assert!(!errmsg.is_null());
        assert!(!CStr::from_ptr(errmsg).to_bytes().is_empty());
        sqlite3_free(errmsg.cast());

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn exec_callback_finalizing_active_stmt_does_not_double_free() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let mut state = FinalizeActiveArg {
            db,
            calls: 0,
        };
        let query = c("SELECT 1 UNION ALL SELECT 2");
        let rc = sqlite3_exec(
            db,
            query.as_ptr(),
            Some(finalize_active_stmt),
            (&raw mut state).cast(),
            ptr::null_mut(),
        );
        // The callback finalized the active statement and returned 0, so
        // exec stops without touching the freed statement and reports OK.
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(state.calls, 1);
        // The connection is still usable for a subsequent simple query.
        assert_eq!(exec(db, "SELECT 1"), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn bind_and_column_variants_round_trip() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(db, "CREATE TABLE t(a INTEGER, b TEXT, c BLOB, d REAL)"),
            SQLITE_OK
        );

        let insert = c("INSERT INTO t VALUES(?, ?, ?, ?)");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, insert.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_int(stmt, 1, 42), SQLITE_OK);
        let text = c("hello");
        assert_eq!(
            sqlite3_bind_text(stmt, 2, text.as_ptr(), -1, None),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_zeroblob(stmt, 3, 5), SQLITE_OK);
        // SAFETY: stmt is live.
        assert_eq!(sqlite3_step(stmt), SQLITE_DONE);

        let select = c("SELECT a, b, c, d FROM t");
        let mut query: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, select.as_ptr(), -1, &mut query, ptr::null_mut()),
            SQLITE_OK
        );
        // No row yet: data_count is 0 even though the statement has columns.
        assert_eq!(sqlite3_data_count(query), 0);
        assert_eq!(sqlite3_step(query), SQLITE_ROW);
        assert_eq!(sqlite3_data_count(query), 4);
        assert_eq!(
            sqlite3_column_type(query, 0),
            rusty_sqlite_ffi::SQLITE_INTEGER
        );
        assert_eq!(sqlite3_column_int64(query, 0), 42);
        assert_eq!(sqlite3_column_bytes(query, 2), 5);
        assert!(!sqlite3_column_blob(query, 2).is_null());
        assert_eq!(sqlite3_column_type(query, 3), SQLITE_NULL);
        assert_eq!(sqlite3_column_double(query, 3), 0.0);

        // column_value produces a handle that bind_value accepts.
        let value = sqlite3_column_value(query, 0);
        assert!(!value.is_null());
        let param = c("SELECT ?");
        let mut bound: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, param.as_ptr(), -1, &mut bound, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_value(bound, 1, value.cast_const()), SQLITE_OK);
        assert_eq!(sqlite3_step(bound), SQLITE_ROW);
        assert_eq!(sqlite3_column_int(bound, 0), 42);
        assert_eq!(
            sqlite3_column_type(bound, 0),
            rusty_sqlite_ffi::SQLITE_INTEGER
        );

        // Metadata: the main database is known; declared types are not.
        assert!(!sqlite3_column_database_name(query, 0).is_null());
        assert_eq!(
            CStr::from_ptr(sqlite3_column_database_name(query, 0)).to_bytes(),
            b"main"
        );
        assert!(sqlite3_column_decltype(query, 0).is_null());

        assert_eq!(sqlite3_step(query), SQLITE_DONE);
        assert_eq!(sqlite3_data_count(query), 0);

        assert_eq!(sqlite3_finalize(query), SQLITE_OK);
        assert_eq!(sqlite3_finalize(bound), SQLITE_OK);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn sql_expansion_and_parameter_names() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("SELECT ?1 + :two");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_bind_int(stmt, 1, 2), SQLITE_OK);
        assert_eq!(sqlite3_bind_int(stmt, 2, 3), SQLITE_OK);

        let name = sqlite3_bind_parameter_name(stmt, 2);
        assert_eq!(CStr::from_ptr(name).to_bytes(), b":two");
        let two = c(":two");
        assert_eq!(sqlite3_bind_parameter_index(stmt, two.as_ptr()), 2);
        let one = c("?1");
        assert_eq!(sqlite3_bind_parameter_index(stmt, one.as_ptr()), 1);

        let original = sqlite3_sql(stmt);
        assert_eq!(CStr::from_ptr(original).to_bytes(), b"SELECT ?1 + :two");

        let expanded = sqlite3_expanded_sql(stmt);
        assert!(!expanded.is_null());
        assert_eq!(CStr::from_ptr(expanded).to_bytes(), b"SELECT 2 + 3");
        sqlite3_free(expanded.cast());

        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn change_counters_and_last_rowid() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(x)"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES(1),(2),(3)"), SQLITE_OK);
        assert_eq!(sqlite3_changes(db), 3);
        assert_eq!(sqlite3_total_changes(db), 3);
        assert_eq!(sqlite3_last_insert_rowid(db), 3);

        assert_eq!(exec(db, "UPDATE t SET x = x + 10 WHERE x >= 2"), SQLITE_OK);
        assert_eq!(sqlite3_changes(db), 2);
        assert_eq!(sqlite3_total_changes(db), 5);
        // UPDATE does not move the last insert rowid.
        assert_eq!(sqlite3_last_insert_rowid(db), 3);

        assert_eq!(exec(db, "DELETE FROM t WHERE x = 1"), SQLITE_OK);
        assert_eq!(sqlite3_changes(db), 1);
        assert_eq!(sqlite3_total_changes(db), 6);

        // A non-DML statement leaves the counters alone.
        assert_eq!(exec(db, "SELECT count(*) FROM t"), SQLITE_OK);
        assert_eq!(sqlite3_changes(db), 1);

        assert_eq!(sqlite3_busy_timeout(db, 250), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static NEEDED: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn case_insensitive_compare(
    _arg: *mut core::ffi::c_void,
    n1: core::ffi::c_int,
    a: *const core::ffi::c_void,
    n2: core::ffi::c_int,
    b: *const core::ffi::c_void,
) -> core::ffi::c_int {
    // SAFETY: the engine passes n valid bytes for each text argument.
    let left = unsafe { std::slice::from_raw_parts(a.cast::<u8>(), n1.max(0) as usize) };
    // SAFETY: as above.
    let right = unsafe { std::slice::from_raw_parts(b.cast::<u8>(), n2.max(0) as usize) };
    let left = String::from_utf8_lossy(left).to_ascii_lowercase();
    let right = String::from_utf8_lossy(right).to_ascii_lowercase();
    match left.cmp(&right) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

unsafe extern "C" fn on_collation_needed(
    _arg: *mut core::ffi::c_void,
    db: *mut sqlite3,
    encoding: core::ffi::c_int,
    name: *const core::ffi::c_char,
) {
    assert_eq!(encoding, SQLITE_UTF8);
    // SAFETY: the engine passes a NUL-terminated name for the call.
    let name = unsafe { CStr::from_ptr(name) };
    let owned = name.to_string_lossy().into_owned();
    NEEDED.lock().unwrap().push(owned.clone());
    let c_name = CString::new(owned).unwrap();
    // SAFETY: the connection and strings are valid during the callback; the
    // callback registers the collation the C contract expects.
    assert_eq!(
        unsafe {
            sqlite3_create_collation_v2(
                db,
                c_name.as_ptr(),
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(case_insensitive_compare),
                None,
            )
        },
        SQLITE_OK
    );
}

#[test]
fn scanstatus_reports_table_loops() {
    // SAFETY: handles come from the API and out-pointers are live locals.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES (1),(2),(3)"), SQLITE_OK);

        let sql = c("SELECT a FROM t WHERE a > 1");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        // Nothing is recorded before the statement runs.
        let mut loop_count = -1;
        assert_eq!(
            sqlite3_stmt_scanstatus(stmt, 0, SQLITE_SCANSTAT_NLOOP, (&raw mut loop_count).cast()),
            0
        );
        while sqlite3_step(stmt) == SQLITE_ROW {}

        assert_eq!(
            sqlite3_stmt_scanstatus(stmt, 0, SQLITE_SCANSTAT_NLOOP, (&raw mut loop_count).cast()),
            1
        );
        assert_eq!(loop_count, 1);
        let mut visit_count = -1;
        assert_eq!(
            sqlite3_stmt_scanstatus(
                stmt,
                0,
                SQLITE_SCANSTAT_NVISIT,
                (&raw mut visit_count).cast()
            ),
            1
        );
        assert_eq!(visit_count, 3);

        let mut name: *const std::ffi::c_char = ptr::null();
        assert_eq!(
            sqlite3_stmt_scanstatus(stmt, 0, SQLITE_SCANSTAT_NAME, (&raw mut name).cast()),
            1
        );
        assert_eq!(CStr::from_ptr(name).to_bytes(), b"t");
        let mut explain: *const std::ffi::c_char = ptr::null();
        assert_eq!(
            sqlite3_stmt_scanstatus(stmt, 0, SQLITE_SCANSTAT_EXPLAIN, (&raw mut explain).cast()),
            1
        );
        assert_eq!(CStr::from_ptr(explain).to_bytes(), b"SCAN t");

        // An out-of-range loop index is unavailable.
        assert_eq!(
            sqlite3_stmt_scanstatus(
                stmt,
                99,
                SQLITE_SCANSTAT_NLOOP,
                (&raw mut loop_count).cast()
            ),
            0
        );
        // Resetting discards the recorded loops.
        sqlite3_stmt_scanstatus_reset(stmt);
        assert_eq!(
            sqlite3_stmt_scanstatus(stmt, 0, SQLITE_SCANSTAT_NLOOP, (&raw mut loop_count).cast()),
            0
        );
        sqlite3_finalize(stmt);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn overload_function_registers_an_invalid_placeholder() {
    unsafe extern "C" fn square(
        context: *mut sqlite3_context,
        argc: core::ffi::c_int,
        argv: *mut *mut sqlite3_value,
    ) {
        let mut value = 0;
        if argc == 1 && !argv.is_null() {
            // SAFETY: the engine passes argc valid argument pointers.
            value = unsafe { sqlite3_value_int64(*argv) };
        }
        // SAFETY: context is the live invocation context.
        unsafe { sqlite3_result_int64(context, value * value) };
    }

    // SAFETY: handles come from the API; the callback is valid forever.
    unsafe {
        let db = open_memory();
        let name = c("overloaded");
        assert_eq!(sqlite3_overload_function(db, name.as_ptr(), 1), SQLITE_OK);
        // A second declaration for the same name and arity is a no-op.
        assert_eq!(sqlite3_overload_function(db, name.as_ptr(), 1), SQLITE_OK);

        // Calling the placeholder reports SQLite's "requested context" error.
        assert_eq!(
            exec(db, "SELECT overloaded(1)"),
            rusty_sqlite_ffi::SQLITE_ERROR
        );
        let message = CStr::from_ptr(sqlite3_errmsg(db))
            .to_string_lossy()
            .into_owned();
        assert!(
            message.contains("unable to use function overloaded"),
            "{message}"
        );

        // A real implementation replaces the placeholder.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(square),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(exec(db, "SELECT overloaded(3)"), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn collation_needed_registers_the_missing_collation() {
    // SAFETY: handles come from the API; callbacks are valid forever.
    unsafe {
        let db = open_memory();
        NEEDED.lock().unwrap().clear();
        assert_eq!(
            sqlite3_collation_needed(db, ptr::null_mut(), Some(on_collation_needed)),
            SQLITE_OK
        );
        let sql = c("SELECT 'abc' = 'ABC' COLLATE AUTO");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_ROW);
        assert_eq!(sqlite3_column_int64(stmt, 0), 1);
        sqlite3_finalize(stmt);
        assert_eq!(NEEDED.lock().unwrap().as_slice(), ["AUTO"]);

        // Once registered, the callback is not asked again.
        assert_eq!(exec(db, "SELECT 'abc' = 'ABC' COLLATE AUTO"), SQLITE_OK);
        assert_eq!(NEEDED.lock().unwrap().len(), 1);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn registered_collation_orders_rows() {
    unsafe extern "C" fn reverse(
        _arg: *mut core::ffi::c_void,
        n1: core::ffi::c_int,
        a: *const core::ffi::c_void,
        n2: core::ffi::c_int,
        b: *const core::ffi::c_void,
    ) -> core::ffi::c_int {
        // SAFETY: the engine passes n valid bytes for each text argument.
        let left = unsafe { std::slice::from_raw_parts(a.cast::<u8>(), n1.max(0) as usize) };
        // SAFETY: as above.
        let right = unsafe { std::slice::from_raw_parts(b.cast::<u8>(), n2.max(0) as usize) };
        match right.cmp(left) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }

    // SAFETY: handles come from the API; the callback is valid forever.
    unsafe {
        let db = open_memory();
        let name = c("REVERSE");
        assert_eq!(
            sqlite3_create_collation_v2(
                db,
                name.as_ptr(),
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(reverse),
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(
            exec(db, "CREATE TABLE t(x TEXT COLLATE REVERSE)"),
            SQLITE_OK
        );
        assert_eq!(
            exec(db, "INSERT INTO t VALUES ('a'),('b'),('c')"),
            SQLITE_OK
        );

        let sql = c("SELECT x FROM t ORDER BY x");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        let mut rows = Vec::new();
        while sqlite3_step(stmt) == SQLITE_ROW {
            // The current row has one text column; the enclosing block is
            // unsafe.
            let text = CStr::from_ptr(sqlite3_column_text(stmt, 0).cast());
            rows.push(text.to_string_lossy().into_owned());
        }
        sqlite3_finalize(stmt);
        assert_eq!(rows, ["c", "b", "a"]);

        // Unregistering makes the name unknown to later statements.
        assert_eq!(
            sqlite3_create_collation_v2(
                db,
                name.as_ptr(),
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(
            exec(db, "SELECT x FROM t ORDER BY x"),
            rusty_sqlite_ffi::SQLITE_ERROR
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn registered_scalar_function_is_callable() {
    unsafe extern "C" fn triple(
        context: *mut sqlite3_context,
        argc: core::ffi::c_int,
        argv: *mut *mut sqlite3_value,
    ) {
        let mut value = 0;
        if argc == 1 && !argv.is_null() {
            // SAFETY: the engine passes argc valid argument pointers.
            value = unsafe { sqlite3_value_int64(*argv) };
        }
        // SAFETY: context is the live invocation context.
        unsafe { sqlite3_result_int64(context, value * 3) };
    }
    unsafe extern "C" fn app_data(
        context: *mut sqlite3_context,
        _argc: core::ffi::c_int,
        _argv: *mut *mut sqlite3_value,
    ) {
        // SAFETY: context is the live invocation context.
        let pointer = unsafe { sqlite3_user_data(context) } as i64;
        unsafe { sqlite3_result_int64(context, pointer) };
    }
    unsafe extern "C" fn db_pointer(
        context: *mut sqlite3_context,
        _argc: core::ffi::c_int,
        _argv: *mut *mut sqlite3_value,
    ) {
        // SAFETY: context is the live invocation context.
        let db = unsafe { sqlite3_context_db_handle(context) } as usize as i64;
        unsafe { sqlite3_result_int64(context, db) };
    }

    /// Runs `sql` and returns the first column of its first row.
    unsafe fn first_int(db: *mut sqlite3, sql: &str) -> i64 {
        let sql = c(sql);
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        // SAFETY: db is live and the out-pointers are writable locals.
        assert_eq!(
            unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
            SQLITE_OK
        );
        // SAFETY: stmt is live until finalized.
        assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_ROW);
        let value = unsafe { sqlite3_column_int64(stmt, 0) };
        unsafe { sqlite3_finalize(stmt) };
        value
    }

    // SAFETY: handles come from the API; the callbacks are valid forever.
    unsafe {
        let db = open_memory();
        let name = c("triple");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(triple),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(first_int(db, "SELECT triple(7)"), 21);
        // Registered functions see their application data and connection.
        let data = c("appdata");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                data.as_ptr(),
                0,
                SQLITE_UTF8,
                42usize as *mut core::ffi::c_void,
                Some(app_data),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(first_int(db, "SELECT appdata()"), 42);
        let pointer = c("dbpointer");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                pointer.as_ptr(),
                0,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(db_pointer),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(first_int(db, "SELECT dbpointer()"), db as usize as i64);

        // Wrong arity is not the registered function: "no such function".
        assert_eq!(
            exec(db, "SELECT triple(1, 2)"),
            rusty_sqlite_ffi::SQLITE_ERROR
        );

        // Unregistering removes it.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(exec(db, "SELECT triple(7)"), rusty_sqlite_ffi::SQLITE_ERROR);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn function_and_collation_registration() {
    unsafe extern "C" fn scalar(
        _ctx: *mut rusty_sqlite_ffi::sqlite3_context,
        _argc: core::ffi::c_int,
        _argv: *mut *mut rusty_sqlite_ffi::sqlite3_value,
    ) {
    }
    unsafe extern "C" fn compare(
        _arg: *mut core::ffi::c_void,
        _n1: core::ffi::c_int,
        _a: *const core::ffi::c_void,
        _n2: core::ffi::c_int,
        _b: *const core::ffi::c_void,
    ) -> core::ffi::c_int {
        0
    }

    // SAFETY: handles come from the API; the callbacks are valid and live for
    // the whole process.
    unsafe {
        let db = open_memory();
        let name = c("myfunc");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(scalar),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        // Registering again replaces the entry.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(scalar),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        // Unregister by passing no implementations.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        // Mixing scalar and aggregate callbacks is misuse.
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(scalar),
                Some(scalar),
                None,
                None,
            ),
            SQLITE_MISUSE
        );

        let collation = c("MYCOLL");
        assert_eq!(
            sqlite3_create_collation_v2(
                db,
                collation.as_ptr(),
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(compare),
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3_create_collation_v2(
                db,
                collation.as_ptr(),
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
            ),
            SQLITE_OK
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn column_text_of_text_value() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(db, "CREATE TABLE t(v TEXT); INSERT INTO t VALUES('abc')"),
            SQLITE_OK
        );
        let sql = c("SELECT v FROM t");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(stmt), SQLITE_ROW);
        assert_eq!(sqlite3_column_type(stmt, 0), SQLITE_TEXT);
        assert_eq!(
            CStr::from_ptr(sqlite3_column_text(stmt, 0)).to_bytes(),
            b"abc"
        );
        assert_eq!(sqlite3_column_bytes(stmt, 0), 3);
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn window_function_registration_is_stored_and_destroyed() {
    use std::sync::atomic::{AtomicI32, Ordering};
    static DESTROYED: AtomicI32 = AtomicI32::new(0);
    unsafe extern "C" fn step(
        _ctx: *mut sqlite3_context,
        _argc: core::ffi::c_int,
        _argv: *mut *mut sqlite3_value,
    ) {
    }
    unsafe extern "C" fn value(ctx: *mut sqlite3_context) {
        // SAFETY: ctx is the live invocation context.
        unsafe { sqlite3_result_int64(ctx, 0) };
    }
    unsafe extern "C" fn destroy(_pointer: *mut core::ffi::c_void) {
        DESTROYED.fetch_add(1, Ordering::SeqCst);
    }
    // SAFETY: handles come from the API; callbacks are valid for the process.
    unsafe {
        let db = open_memory();
        let name = c("mywin");
        assert_eq!(
            sqlite3_create_window_function(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(step),
                Some(value),
                Some(value),
                Some(step),
                Some(destroy),
            ),
            SQLITE_OK
        );
        assert_eq!(
            sqlite3_create_window_function(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        assert!(DESTROYED.load(Ordering::SeqCst) >= 1);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
