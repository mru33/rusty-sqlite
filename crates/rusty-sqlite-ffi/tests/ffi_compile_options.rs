//! ABI tests for the compile-option entry points.
//!
//! `sqlite3_compileoption_get()` and `sqlite3_compileoption_used()` have to
//! report the same list as `PRAGMA compile_options`, so the C caller and the
//! SQL caller never disagree about the build.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    sqlite3, sqlite3_close, sqlite3_compileoption_get, sqlite3_compileoption_used, sqlite3_open,
};

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

/// The options the C entry points report.
fn options() -> Vec<String> {
    let mut list = Vec::new();
    let mut index = 0;
    loop {
        let pointer = sqlite3_compileoption_get(index);
        if pointer.is_null() {
            break;
        }
        // SAFETY: the pointer comes from the library and stays valid.
        let text = unsafe { CStr::from_ptr(pointer) }.to_string_lossy().into_owned();
        list.push(text);
        index += 1;
    }
    list
}

#[test]
fn the_options_are_reported() {
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = c(":memory:");
    // SAFETY: name is a valid C string and db is writable.
    assert_eq!(unsafe { sqlite3_open(name.as_ptr(), &mut db) }, 0);

    let list = options();
    assert!(!list.is_empty(), "no compile options are reported");
    assert!(
        list.iter().any(|option| option.starts_with("MAX_COLUMN=")),
        "the column limit is missing"
    );

    // The same option is found by name, with and without the prefix.
    let option = c("MAX_COLUMN");
    // SAFETY: the pointer is a valid C string.
    assert_eq!(unsafe { sqlite3_compileoption_used(option.as_ptr()) }, 1);
    let prefixed = c("SQLITE_MAX_COLUMN");
    // SAFETY: the pointer is a valid C string.
    assert_eq!(unsafe { sqlite3_compileoption_used(prefixed.as_ptr()) }, 1);
    let unknown = c("NO_SUCH_OPTION");
    // SAFETY: the pointer is a valid C string.
    assert_eq!(unsafe { sqlite3_compileoption_used(unknown.as_ptr()) }, 0);

    // An index outside the list has no option.
    assert!(sqlite3_compileoption_get(-1).is_null());
    assert!(sqlite3_compileoption_get(1000).is_null());

    // SAFETY: the database was opened above and is not used afterwards.
    assert_eq!(unsafe { sqlite3_close(db) }, 0);
}

#[test]
fn the_options_match_the_engine() {
    let engine: Vec<String> = rusty_sqlite::compile_options::COMPILE_OPTIONS
        .iter()
        .map(|option| (*option).to_owned())
        .collect();
    assert_eq!(options(), engine);
}
