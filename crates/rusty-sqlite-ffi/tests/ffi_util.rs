//! ABI tests for lexical utilities: completeness, keywords, get_table,
//! sleep, randomness and the version data symbol.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_EMPTY, SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, sqlite3, sqlite3_close, sqlite3_complete,
    sqlite3_create_filename, sqlite3_db_filename, sqlite3_exec, sqlite3_filename_database,
    sqlite3_filename_journal, sqlite3_filename_wal, sqlite3_finalize, sqlite3_free,
    sqlite3_free_filename, sqlite3_free_table, sqlite3_get_table, sqlite3_incomplete,
    sqlite3_keyword_check, sqlite3_keyword_count, sqlite3_keyword_name, sqlite3_normalized_sql,
    sqlite3_open, sqlite3_prepare_v2, sqlite3_randomness, sqlite3_sleep, sqlite3_stmt,
    sqlite3_table_column_metadata, sqlite3_uri_boolean, sqlite3_uri_int64, sqlite3_uri_key,
    sqlite3_uri_parameter, sqlite3_version,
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

#[test]
fn filename_objects_expose_their_parts() {
    // SAFETY: every argument is a valid C string or writable pointer.
    unsafe {
        let database = c("file:test.db");
        let journal = c("test.db-journal");
        let wal = c("test.db-wal");
        let mode_key = c("mode");
        let mode_value = c("ro");
        let cache_key = c("cache");
        let cache_value = c("shared");
        let mut parameters = [
            mode_key.as_ptr(),
            mode_value.as_ptr(),
            cache_key.as_ptr(),
            cache_value.as_ptr(),
        ];
        let filename = sqlite3_create_filename(
            database.as_ptr(),
            journal.as_ptr(),
            wal.as_ptr(),
            2,
            parameters.as_mut_ptr(),
        );
        assert!(!filename.is_null());
        assert_eq!(
            CStr::from_ptr(sqlite3_filename_database(filename))
                .to_str()
                .unwrap(),
            "file:test.db"
        );
        assert_eq!(
            CStr::from_ptr(sqlite3_filename_journal(filename))
                .to_str()
                .unwrap(),
            "test.db-journal"
        );
        assert_eq!(
            CStr::from_ptr(sqlite3_filename_wal(filename))
                .to_str()
                .unwrap(),
            "test.db-wal"
        );
        // URI parameters supplied at creation are visible through uri_*.
        assert_eq!(
            CStr::from_ptr(sqlite3_uri_parameter(filename, c("mode").as_ptr()))
                .to_str()
                .unwrap(),
            "ro"
        );
        sqlite3_free_filename(filename);

        // Missing journal/WAL names are derived from the database name.
        let filename = sqlite3_create_filename(
            database.as_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            ptr::null_mut(),
        );
        assert_eq!(
            CStr::from_ptr(sqlite3_filename_journal(filename))
                .to_str()
                .unwrap(),
            "file:test.db-journal"
        );
        assert_eq!(
            CStr::from_ptr(sqlite3_filename_wal(filename))
                .to_str()
                .unwrap(),
            "file:test.db-wal"
        );
        sqlite3_free_filename(filename);

        // A connection's filename is a filename object too.
        let db = open_memory();
        let name = sqlite3_db_filename(db, ptr::null());
        assert!(!name.is_null());
        assert_eq!(sqlite3_filename_database(name), name);
        let journal = CStr::from_ptr(sqlite3_filename_journal(name))
            .to_string_lossy()
            .into_owned();
        assert!(journal.ends_with("-journal"), "{journal}");
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn completeness() {
    // SAFETY: every argument is a valid C string.
    unsafe {
        assert_eq!(sqlite3_complete(c("SELECT 1;").as_ptr()), 1);
        assert_eq!(sqlite3_complete(c("SELECT 1").as_ptr()), 0);
        // A `--` line comment is incomplete unless it ends with a newline.
        assert_eq!(sqlite3_complete(c("SELECT ';'; -- trailing").as_ptr()), 0);
        assert_eq!(sqlite3_complete(c("SELECT ';'; -- trailing\n").as_ptr()), 1);
        // An unterminated block comment is incomplete; a closed one is not.
        assert_eq!(sqlite3_complete(c("SELECT 1; /* block */").as_ptr()), 1);
        assert_eq!(sqlite3_complete(c("SELECT 1; /* block").as_ptr()), 0);
        assert_eq!(sqlite3_complete(c("SELECT 'unterminated;").as_ptr()), 0);
        assert_eq!(
            sqlite3_complete(c("CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1;").as_ptr()),
            0
        );
        assert_eq!(
            sqlite3_complete(c("CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1; END;").as_ptr()),
            1
        );

        assert_eq!(sqlite3_incomplete(ptr::null()), i64::from(SQLITE_MISUSE));
        assert_eq!(
            sqlite3_incomplete(c("  -- only a comment\n").as_ptr()),
            SQLITE_EMPTY
        );
        assert_eq!(sqlite3_incomplete(c("SELECT 1;").as_ptr()), 0);
        let incomplete = sqlite3_incomplete(c("SELECT 1").as_ptr());
        assert_ne!(incomplete, 0);
        assert_ne!(incomplete, i64::from(SQLITE_EMPTY));
        assert_eq!(incomplete & 0xff, i64::from(SQLITE_ERROR));
        // An unterminated comment means incomplete, not "empty/comment-only".
        let line = sqlite3_incomplete(c("-- comment").as_ptr());
        assert_ne!(line, 0);
        assert_ne!(line, i64::from(SQLITE_EMPTY));
        assert_eq!(line & 0xff, i64::from(SQLITE_ERROR));
        let block = sqlite3_incomplete(c("/* unterminated").as_ptr());
        assert_ne!(block, 0);
        assert_ne!(block, i64::from(SQLITE_EMPTY));
        assert_eq!(block & 0xff, i64::from(SQLITE_ERROR));
        assert_eq!(sqlite3_incomplete(c("-- comment\n").as_ptr()), i64::from(SQLITE_EMPTY));
        assert_eq!(sqlite3_incomplete(c("/* comment */").as_ptr()), i64::from(SQLITE_EMPTY));
    }
}

#[test]
fn completeness_trigger_body_case_end_is_not_final_end() {
    // SAFETY: every argument is a valid C string.
    unsafe {
        // CASE ... END inside a trigger body must not be mistaken for the
        // trigger's final END; the statement is complete only after END;.
        let incomplete_case = c(
            "CREATE TRIGGER t AFTER INSERT ON x BEGIN \
             SELECT CASE WHEN 1 THEN 1 END;",
        );
        let complete_case = c(
            "CREATE TRIGGER t AFTER INSERT ON x BEGIN \
             SELECT CASE WHEN 1 THEN 1 END; END;",
        );
        let incomplete_update = c(
            "CREATE TRIGGER t AFTER INSERT ON x BEGIN \
             UPDATE y SET a=CASE WHEN 1 THEN 2 END WHERE 1;",
        );
        let complete_update = c(
            "CREATE TRIGGER t AFTER INSERT ON x BEGIN \
             UPDATE y SET a=CASE WHEN 1 THEN 2 END WHERE 1; END;",
        );

        assert_eq!(sqlite3_complete(incomplete_case.as_ptr()), 0);
        assert_eq!(sqlite3_complete(complete_case.as_ptr()), 1);
        assert_eq!(sqlite3_complete(incomplete_update.as_ptr()), 0);
        assert_eq!(sqlite3_complete(complete_update.as_ptr()), 1);

        assert_ne!(
            sqlite3_incomplete(incomplete_case.as_ptr()),
            0,
            "trigger body with CASE END but no final END must be incomplete"
        );
        assert_eq!(sqlite3_incomplete(complete_case.as_ptr()), 0);
    }
}

#[test]
fn keywords() {
    // SAFETY: the output pointers are writable and the text is a valid string.
    unsafe {
        assert_eq!(sqlite3_keyword_count(), 147);
        let mut name: *const std::ffi::c_char = ptr::null();
        let mut len: core::ffi::c_int = 0;
        // Oracle 3.55.0 keyword order/name/length (differential).
        assert_eq!(sqlite3_keyword_name(0, &mut name, &mut len), SQLITE_OK);
        assert_eq!(
            std::str::from_utf8(std::slice::from_raw_parts(name.cast::<u8>(), len as usize)).unwrap(),
            "REINDEX"
        );
        assert_eq!(sqlite3_keyword_name(1, &mut name, &mut len), SQLITE_OK);
        assert_eq!(
            std::str::from_utf8(std::slice::from_raw_parts(name.cast::<u8>(), len as usize)).unwrap(),
            "INDEXED"
        );
        assert_eq!(sqlite3_keyword_name(146, &mut name, &mut len), SQLITE_OK);
        assert_eq!(
            std::str::from_utf8(std::slice::from_raw_parts(name.cast::<u8>(), len as usize)).unwrap(),
            "PRIMARY"
        );
        // out of range
        let mut out_name: *const std::ffi::c_char = ptr::null();
        let mut out_len: core::ffi::c_int = 99;
        assert_eq!(sqlite3_keyword_name(147, &mut out_name, &mut out_len), SQLITE_ERROR);
        assert_eq!(sqlite3_keyword_name(-1, &mut out_name, &mut out_len), SQLITE_ERROR);

        assert_eq!(sqlite3_keyword_check(c("select").as_ptr(), -1), 1);
        assert_eq!(sqlite3_keyword_check(c("SeLeCt").as_ptr(), 6), 1);
        assert_eq!(sqlite3_keyword_check(c("selectx").as_ptr(), -1), 0);
        assert_eq!(sqlite3_keyword_check(c("sele").as_ptr(), 4), 0);
    }
}

#[test]
fn version_symbol_and_misc() {
    assert_eq!(&sqlite3_version, b"3.55.0\0");
    assert_eq!(sqlite3_sleep(0), 0);
    assert_eq!(sqlite3_sleep(-5), 0);
    assert_eq!(sqlite3_sleep(1), 1);
    let mut bytes = [0u8; 32];
    // SAFETY: bytes is a writable 32-byte buffer.
    unsafe { sqlite3_randomness(32, bytes.as_mut_ptr().cast()) };
    assert!(bytes.iter().any(|byte| *byte != 0));
}

#[test]
fn get_table_returns_names_and_rows() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("CREATE TABLE t(a,b); INSERT INTO t VALUES(1,'x'),(2,NULL)");
        assert_eq!(
            rusty_sqlite_ffi::sqlite3_exec(
                db,
                sql.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        let query = c("SELECT a,b FROM t ORDER BY a");
        let mut az: *mut *mut std::ffi::c_char = ptr::null_mut();
        let mut rows = 0;
        let mut columns = 0;
        assert_eq!(
            sqlite3_get_table(
                db,
                query.as_ptr(),
                &mut az,
                &mut rows,
                &mut columns,
                ptr::null_mut()
            ),
            SQLITE_OK
        );
        assert_eq!((rows, columns), (2, 2));
        let text = |index: usize| {
            let pointer = *az.add(index);
            if pointer.is_null() {
                None
            } else {
                Some(CStr::from_ptr(pointer).to_str().unwrap().to_owned())
            }
        };
        assert_eq!(text(0).as_deref(), Some("a"));
        assert_eq!(text(1).as_deref(), Some("b"));
        assert_eq!(text(2).as_deref(), Some("1"));
        assert_eq!(text(3).as_deref(), Some("x"));
        assert_eq!(text(4).as_deref(), Some("2"));
        assert_eq!(text(5), None);
        sqlite3_free_table(az);

        let mut error: *mut std::ffi::c_char = ptr::null_mut();
        let bad = c("SELECT * FROM missing");
        assert_ne!(
            sqlite3_get_table(
                db,
                bad.as_ptr(),
                &mut az,
                &mut rows,
                &mut columns,
                &mut error
            ),
            SQLITE_OK
        );
        assert!(!error.is_null());
        sqlite3_free(error.cast());
        assert_eq!(rusty_sqlite_ffi::sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn uri_parameters_are_parsed() {
    let uri = c("file:test.db?mode=ro&cache=shared&flag&x=0&n=42");
    // SAFETY: every argument is a valid C string.
    unsafe {
        let text = |name: &str| {
            let pointer = sqlite3_uri_parameter(uri.as_ptr(), c(name).as_ptr());
            if pointer.is_null() {
                None
            } else {
                Some(CStr::from_ptr(pointer).to_str().unwrap().to_owned())
            }
        };
        assert_eq!(text("mode").as_deref(), Some("ro"));
        assert_eq!(text("flag").as_deref(), Some(""));
        assert_eq!(text("missing"), None);

        assert_eq!(sqlite3_uri_boolean(uri.as_ptr(), c("x").as_ptr(), 1), 0);
        assert_eq!(sqlite3_uri_boolean(uri.as_ptr(), c("mode").as_ptr(), 1), 1);
        assert_eq!(sqlite3_uri_boolean(uri.as_ptr(), c("n").as_ptr(), 0), 1);
        assert_eq!(sqlite3_uri_int64(uri.as_ptr(), c("n").as_ptr(), 7), 42);
        assert_eq!(sqlite3_uri_int64(uri.as_ptr(), c("missing").as_ptr(), 7), 7);
        assert_eq!(sqlite3_uri_int64(uri.as_ptr(), c("mode").as_ptr(), 7), 7);

        let key = |index: i32| {
            let pointer = sqlite3_uri_key(uri.as_ptr(), index);
            if pointer.is_null() {
                None
            } else {
                Some(CStr::from_ptr(pointer).to_str().unwrap().to_owned())
            }
        };
        assert_eq!(key(0).as_deref(), Some("mode"));
        assert_eq!(key(2).as_deref(), Some("flag"));
        assert_eq!(key(3).as_deref(), Some("x"));
        assert_eq!(key(5), None);
        assert_eq!(key(-1), None);

        // Non-URI filenames have no parameters.
        let plain = c("test.db");
        assert!(sqlite3_uri_parameter(plain.as_ptr(), c("mode").as_ptr()).is_null());
        assert_eq!(
            sqlite3_uri_boolean(plain.as_ptr(), c("mode").as_ptr(), 1),
            1
        );
    }
}

#[test]
fn table_column_metadata_describes_columns() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c(
            "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b TEXT NOT NULL COLLATE NOCASE, c)",
        );
        assert_eq!(
            sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()),
            SQLITE_OK
        );
        let table = c("t");
        let mut data_type: *const std::ffi::c_char = ptr::null();
        let mut collation: *const std::ffi::c_char = ptr::null();
        let mut not_null = 0;
        let mut primary_key = 0;
        let mut autoincrement = 0;

        let column = c("a");
        assert_eq!(
            sqlite3_table_column_metadata(
                db,
                ptr::null(),
                table.as_ptr(),
                column.as_ptr(),
                &mut data_type,
                &mut collation,
                &mut not_null,
                &mut primary_key,
                &mut autoincrement,
            ),
            SQLITE_OK
        );
        assert_eq!(CStr::from_ptr(data_type).to_str().unwrap(), "INTEGER");
        assert_eq!(CStr::from_ptr(collation).to_str().unwrap(), "BINARY");
        assert_eq!((not_null, primary_key, autoincrement), (1, 1, 1));

        let column = c("b");
        assert_eq!(
            sqlite3_table_column_metadata(
                db,
                ptr::null(),
                table.as_ptr(),
                column.as_ptr(),
                &mut data_type,
                &mut collation,
                &mut not_null,
                &mut primary_key,
                &mut autoincrement,
            ),
            SQLITE_OK
        );
        assert_eq!(CStr::from_ptr(data_type).to_str().unwrap(), "TEXT");
        assert_eq!(CStr::from_ptr(collation).to_str().unwrap(), "NOCASE");
        assert_eq!((not_null, primary_key, autoincrement), (1, 0, 0));

        let column = c("c");
        assert_eq!(
            sqlite3_table_column_metadata(
                db,
                ptr::null(),
                table.as_ptr(),
                column.as_ptr(),
                &mut data_type,
                &mut collation,
                &mut not_null,
                &mut primary_key,
                &mut autoincrement,
            ),
            SQLITE_OK
        );
        assert!(data_type.is_null());
        assert_eq!(CStr::from_ptr(collation).to_str().unwrap(), "BINARY");
        assert_eq!((not_null, primary_key, autoincrement), (0, 0, 0));

        // A NULL column only checks the table.
        assert_eq!(
            sqlite3_table_column_metadata(
                db,
                ptr::null(),
                table.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            ),
            SQLITE_OK
        );
        let missing = c("nope");
        assert_eq!(
            sqlite3_table_column_metadata(
                db,
                ptr::null(),
                table.as_ptr(),
                missing.as_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            ),
            SQLITE_ERROR
        );
        let absent = c("absent");
        assert_eq!(
            sqlite3_table_column_metadata(
                db,
                ptr::null(),
                absent.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            ),
            SQLITE_ERROR
        );
        assert_eq!(rusty_sqlite_ffi::sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn normalized_sql_replaces_literals() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        let sql = c("SELECT 1, 'x' FROM t; -- comment");
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        let normalized = sqlite3_normalized_sql(stmt);
        assert!(!normalized.is_null());
        assert_eq!(
            CStr::from_ptr(normalized).to_str().unwrap(),
            "SELECT?,?FROM t;"
        );
        assert_eq!(sqlite3_normalized_sql(ptr::null_mut()), ptr::null());
        assert_eq!(sqlite3_finalize(stmt), SQLITE_OK);
        assert_eq!(rusty_sqlite_ffi::sqlite3_close(db), SQLITE_OK);
    }
}

#[test]
fn incomplete_reports_statement_state() {
    // SAFETY: every argument is a valid C string.
    unsafe {
        // Empty / whitespace / comment-only => SQLITE_EMPTY.
        assert_eq!(sqlite3_incomplete(c("").as_ptr()), i64::from(SQLITE_EMPTY));
        assert_eq!(
            sqlite3_incomplete(c("  \t\n -- comment\n").as_ptr()),
            i64::from(SQLITE_EMPTY)
        );
        // Complete statements => 0.
        assert_eq!(sqlite3_incomplete(c("SELECT 1;").as_ptr()), 0);
        assert_eq!(sqlite3_incomplete(c("BEGIN;").as_ptr()), 0);
        // Incomplete statements return a non-zero code whose low byte is
        // SQLITE_ERROR (1) and whose upper byte is non-zero (parser state).
        // The oracle's base "incomplete statement" code is 257.
        let sel = sqlite3_incomplete(c("SELECT 1").as_ptr());
        assert_ne!(sel, 0);
        assert_ne!(sel, i64::from(SQLITE_EMPTY));
        assert_eq!(sel & 0xff, i64::from(SQLITE_ERROR));
        assert_eq!(sel, 257);

        let begin = sqlite3_incomplete(c("BEGIN").as_ptr());
        assert_eq!(begin & 0xff, i64::from(SQLITE_ERROR));
        assert_eq!(begin, 257);
    }
}
