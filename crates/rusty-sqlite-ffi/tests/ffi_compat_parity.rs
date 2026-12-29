//! Targeted C ABI parity tests for utility, filename, configuration and
//! status entry points whose behavior was aligned with SQLite 3.55.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_CONFIG_LOG, SQLITE_DBCONFIG_DQS_DDL, SQLITE_DBCONFIG_DQS_DML,
    SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE, SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE,
    SQLITE_DBCONFIG_ENABLE_COMMENTS, SQLITE_DBCONFIG_ENABLE_FKEY,
    SQLITE_DBCONFIG_ENABLE_TRIGGER, SQLITE_DBCONFIG_ENABLE_VIEW,
    SQLITE_DBCONFIG_LEGACY_FILE_FORMAT, SQLITE_DBCONFIG_MAINDBNAME, SQLITE_ERROR, SQLITE_FULL,
    SQLITE_LIMIT_CTES, SQLITE_LIMIT_PARSER_DEPTH, SQLITE_LIMIT_SCHEMA,
    SQLITE_LIMIT_TRIGGER_STEPS, SQLITE_MISUSE, SQLITE_NOMEM, SQLITE_OK,
    SQLITE_STATUS_MALLOC_COUNT, SQLITE_STATUS_MALLOC_SIZE, SQLITE_TOOBIG, SQLITE_UTF8, sqlite3,
    sqlite3_close, sqlite3_context, sqlite3_create_filename, sqlite3_create_function_v2,
    sqlite3_db_config, sqlite3_errcode, sqlite3_errmsg, sqlite3_extended_errcode,
    sqlite3_filename_database, sqlite3_filename_journal, sqlite3_filename_wal, sqlite3_finalize,
    sqlite3_free, sqlite3_free_filename, sqlite3_limit, sqlite3_malloc, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_result_error_code, sqlite3_result_error_nomem,
    sqlite3_result_error_toobig, sqlite3_sleep, sqlite3_status64, sqlite3_step, sqlite3_stmt,
    sqlite3_uri_boolean, sqlite3_uri_int64, sqlite3_uri_key, sqlite3_uri_parameter,
    sqlite3_value, sqlite3_value_int,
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

fn string_at(pointer: *const core::ffi::c_char) -> Option<String> {
    if pointer.is_null() {
        None
    } else {
        // SAFETY: the returned pointers are NUL-terminated for the duration of
        // the test's use.
        Some(
            unsafe { CStr::from_ptr(pointer) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

#[test]
fn sleep_returns_requested_milliseconds() {
    assert_eq!(sqlite3_sleep(0), 0);
    assert_eq!(sqlite3_sleep(-100), 0);
    assert_eq!(sqlite3_sleep(1), 1);
    assert_eq!(sqlite3_sleep(2), 2);
}

#[test]
fn filenames_keep_database_and_parameters_separate() {
    let database = c("file:test.db");
    let journal = c("test.db-journal");
    let wal = c("test.db-wal");
    let keys = [c("mode"), c("cache"), c("flag")];
    let values = [c("ro"), c("shared"), c("")];
    let mut parameters = [
        keys[0].as_ptr(),
        values[0].as_ptr(),
        keys[1].as_ptr(),
        values[1].as_ptr(),
        keys[2].as_ptr(),
        values[2].as_ptr(),
    ];
    // SAFETY: all pointers are valid C strings and the array has 2*3 entries.
    unsafe {
        let filename = sqlite3_create_filename(
            database.as_ptr(),
            journal.as_ptr(),
            wal.as_ptr(),
            3,
            parameters.as_mut_ptr(),
        );
        assert!(!filename.is_null());
        assert_eq!(string_at(sqlite3_filename_database(filename)).as_deref(), Some("file:test.db"));
        assert_eq!(
            string_at(sqlite3_filename_journal(filename)).as_deref(),
            Some("test.db-journal")
        );
        assert_eq!(
            string_at(sqlite3_filename_wal(filename)).as_deref(),
            Some("test.db-wal")
        );
        assert_eq!(
            string_at(sqlite3_uri_parameter(filename, c("mode").as_ptr())).as_deref(),
            Some("ro")
        );
        assert_eq!(
            string_at(sqlite3_uri_parameter(filename, c("flag").as_ptr())).as_deref(),
            Some("")
        );
        assert!(sqlite3_uri_parameter(filename, c("missing").as_ptr()).is_null());
        assert_eq!(
            string_at(sqlite3_uri_key(filename, 0)).as_deref(),
            Some("mode")
        );
        assert_eq!(
            string_at(sqlite3_uri_key(filename, 2)).as_deref(),
            Some("flag")
        );
        assert!(sqlite3_uri_key(filename, 3).is_null());

        // The journal and WAL pointers also identify the same filename object,
        // as SQLite 3.31+ documents for the alternate filename pointers.
        let journal_pointer = sqlite3_filename_journal(filename);
        let wal_pointer = sqlite3_filename_wal(filename);
        assert_eq!(
            string_at(sqlite3_filename_database(journal_pointer)).as_deref(),
            Some("file:test.db")
        );
        assert_eq!(
            string_at(sqlite3_uri_parameter(wal_pointer, c("cache").as_ptr())).as_deref(),
            Some("shared")
        );

        sqlite3_free_filename(filename);
        assert!(sqlite3_uri_parameter(filename, c("mode").as_ptr()).is_null());
    }
}

#[test]
fn uri_boolean_and_int64_follow_sqlite_parsing() {
    let uri = c(
        "file:x.db?b01=01&bhex=0x10&byes=YES&btrue=true&bon=on&bno=NO&boff=off&bfalse=false&bt=t&bxyz=xyz&negative=0&ded= 42&plus=+5&hex=0x10&upper=0X1f&zero=0x&bad=0x1zz&overflow=0x10000000000000000&neg=-5&spaces=42  ",
    );
    // SAFETY: all pointers are valid C strings.
    unsafe {
        let boolean = |name: &str, default: i32| {
            sqlite3_uri_boolean(uri.as_ptr(), c(name).as_ptr(), default)
        };
        assert_eq!(boolean("b01", 0), 1);
        assert_eq!(boolean("bhex", 0), 1);
        assert_eq!(boolean("byes", 0), 1);
        assert_eq!(boolean("btrue", 0), 1);
        assert_eq!(boolean("bon", 0), 1);
        assert_eq!(boolean("bno", 7), 0);
        assert_eq!(boolean("boff", 7), 0);
        assert_eq!(boolean("bfalse", 7), 0);
        // SQLite only recognizes yes/true/on/no/false/off, not y/t/f.
        assert_eq!(boolean("bt", 0), 0);
        assert_eq!(boolean("bt", 1), 1);
        assert_eq!(boolean("bxyz", 0), 0);
        assert_eq!(boolean("bxyz", 1), 1);
        assert_eq!(boolean("negative", 5), 0);

        let int64 = |name: &str, default: i64| {
            sqlite3_uri_int64(uri.as_ptr(), c(name).as_ptr(), default)
        };
        assert_eq!(int64("ded", 7), 42);
        assert_eq!(int64("plus", 7), 5);
        assert_eq!(int64("hex", 7), 16);
        assert_eq!(int64("upper", 7), 31);
        assert_eq!(int64("zero", 7), 0);
        assert_eq!(int64("bad", 7), 7);
        assert_eq!(int64("overflow", 7), 7);
        assert_eq!(int64("neg", 7), -5);
        assert_eq!(int64("spaces", 7), 42);
        assert_eq!(int64("missing", 7), 7);
    }
}

#[test]
fn db_config_constants_query_and_changes() {
    // Values from the SQLite 3.55 sqlite3.h header.
    assert_eq!(SQLITE_DBCONFIG_MAINDBNAME, 1000);
    assert_eq!(SQLITE_DBCONFIG_ENABLE_VIEW, 1015);
    assert_eq!(SQLITE_DBCONFIG_LEGACY_FILE_FORMAT, 1016);
    assert_eq!(SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE, 1020);
    assert_eq!(SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE, 1021);
    assert_eq!(SQLITE_DBCONFIG_ENABLE_COMMENTS, 1022);
    assert_eq!(SQLITE_CONFIG_LOG, 16);

    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let query = |op: i32| {
            let mut out = -1;
            let rc = sqlite3_db_config(
                db,
                op,
                (-1isize) as *mut core::ffi::c_void,
                &mut out,
            );
            (rc, out)
        };
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_TRIGGER), (SQLITE_OK, 1));
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_VIEW), (SQLITE_OK, 1));
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_COMMENTS), (SQLITE_OK, 1));
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE), (SQLITE_OK, 1));
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE), (SQLITE_OK, 1));
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_FKEY), (SQLITE_OK, 0));
        assert_eq!(query(SQLITE_DBCONFIG_DQS_DML), (SQLITE_OK, 0));
        assert_eq!(query(SQLITE_DBCONFIG_DQS_DDL), (SQLITE_OK, 0));
        assert_eq!(query(SQLITE_DBCONFIG_LEGACY_FILE_FORMAT), (SQLITE_OK, 0));

        let mut out = -1;
        // SAFETY: db is live, the value is an int, out is writable.
        assert_eq!(
            sqlite3_db_config(
                db,
                SQLITE_DBCONFIG_ENABLE_FKEY,
                1usize as *mut core::ffi::c_void,
                &mut out
            ),
            SQLITE_OK
        );
        assert_eq!(out, 1);
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_FKEY), (SQLITE_OK, 1));
        // Setting 0 clears it; -1 queries without changing.
        // SAFETY: as above, 0 is a null pointer carrying the int value 0.
        assert_eq!(
            sqlite3_db_config(
                db,
                SQLITE_DBCONFIG_ENABLE_FKEY,
                ptr::null_mut(),
                &mut out
            ),
            SQLITE_OK
        );
        assert_eq!(out, 0);
        assert_eq!(query(SQLITE_DBCONFIG_ENABLE_FKEY), (SQLITE_OK, 0));
        assert_eq!(query(9999), (SQLITE_ERROR, -1));
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn sqlite_355_limit_categories_are_present() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_PARSER_DEPTH, -1), 2500);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_SCHEMA, -1), 10_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_TRIGGER_STEPS, -1), 65_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_CTES, -1), 50_000);

        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_PARSER_DEPTH, 100), 2500);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_PARSER_DEPTH, -1), 100);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_SCHEMA, 20_000_000), 10_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_SCHEMA, -1), 10_000_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_CTES, 0), 50_000);
        assert_eq!(sqlite3_limit(db, SQLITE_LIMIT_CTES, -1), 0);
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn status_peaks_and_unknown_op_match_sqlite() {
    // SAFETY: the allocation comes from the API and is freed once.
    unsafe {
        let pointer = sqlite3_malloc(65_536);
        assert!(!pointer.is_null());
        let mut current = 0i64;
        let mut high = 0i64;
        assert_eq!(
            sqlite3_status64(SQLITE_STATUS_MALLOC_SIZE, &mut current, &mut high, 0),
            SQLITE_OK
        );
        assert!(high >= 65_536, "high={high}");
        assert_eq!(
            sqlite3_status64(SQLITE_STATUS_MALLOC_COUNT, &mut current, &mut high, 0),
            SQLITE_OK
        );
        assert!(current >= 1);
        // Other tests in this binary can allocate concurrently; the peak
        // is always at least one allocation observed here.
        assert!(high >= 1);
        assert_eq!(
            sqlite3_status64(9999, &mut current, &mut high, 0),
            SQLITE_MISUSE
        );
        sqlite3_free(pointer);
    }
}

#[test]
fn incomplete_input_has_no_error_offset() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("SELECT 1 +");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_ERROR
        );
        assert!(stmt.is_null());
        assert_eq!(rusty_sqlite_ffi::sqlite3_error_offset(db), -1);
        assert_eq!(
            string_at(sqlite3_errmsg(db)).as_deref(),
            Some("incomplete input")
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

unsafe extern "C" fn failing_result(
    context: *mut sqlite3_context,
    _argc: core::ffi::c_int,
    argv: *mut *mut sqlite3_value,
) {
    // SAFETY: argv has one live value per the callback contract.
    let mode = unsafe { sqlite3_value_int(*argv) };
    // SAFETY: context is the live invocation context.
    unsafe {
        match mode {
            0 => sqlite3_result_error_code(context, SQLITE_FULL),
            1 => sqlite3_result_error_nomem(context),
            _ => sqlite3_result_error_toobig(context),
        }
    }
}

#[test]
fn result_error_codes_produce_sqlite_codes_and_messages() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let name = c("failing_result");
        assert_eq!(
            sqlite3_create_function_v2(
                db,
                name.as_ptr(),
                1,
                SQLITE_UTF8,
                ptr::null_mut(),
                Some(failing_result),
                None,
                None,
                None,
            ),
            SQLITE_OK
        );
        let cases = [
            ("SELECT failing_result(0)", SQLITE_FULL, "database or disk is full"),
            ("SELECT failing_result(1)", SQLITE_NOMEM, "out of memory"),
            ("SELECT failing_result(2)", SQLITE_TOOBIG, "string or blob too big"),
        ];
        for (sql, expected_code, expected_message) in cases {
            let sql = c(sql);
            let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
            assert_eq!(
                sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
                SQLITE_OK
            );
            assert_eq!(sqlite3_step(stmt), expected_code);
            assert_eq!(sqlite3_errcode(db), expected_code);
            assert_eq!(sqlite3_extended_errcode(db), expected_code);
            assert_eq!(string_at(sqlite3_errmsg(db)).as_deref(), Some(expected_message));
            assert_eq!(sqlite3_finalize(stmt), expected_code);
        }
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
