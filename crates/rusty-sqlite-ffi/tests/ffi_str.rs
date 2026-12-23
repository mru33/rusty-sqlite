//! ABI tests for the printf/string library and the `sqlite3_str` builder.

use std::ffi::{CStr, CString};
use std::ptr;

use rusty_sqlite_ffi::{
    sqlite3_free, sqlite3_mprintf, sqlite3_snprintf, sqlite3_str_appendall, sqlite3_str_appendchar,
    sqlite3_str_appendf, sqlite3_str_finish, sqlite3_str_free, sqlite3_str_length, sqlite3_str_new,
    sqlite3_str_reset, sqlite3_str_truncate, sqlite3_str_value, sqlite3_strglob, sqlite3_stricmp,
    sqlite3_strlike, sqlite3_strnicmp,
};

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

unsafe fn take_string(pointer: *mut std::ffi::c_char) -> String {
    assert!(!pointer.is_null());
    // SAFETY: pointer is a NUL-terminated allocation from the API.
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: the allocation came from sqlite3_malloc-family and is freed once.
    unsafe { sqlite3_free(pointer.cast()) };
    text
}

#[test]
fn mprintf_formats_integers_strings_and_escapes() {
    let name = c("world");
    // SAFETY: the format and its string argument are valid C strings.
    let rendered = unsafe {
        take_string(sqlite3_mprintf(
            c("%d %s %05d %x").as_ptr(),
            42usize,
            name.as_ptr() as usize,
            7usize,
            255usize,
            0,
            0,
            0,
            0,
        ))
    };
    assert_eq!(rendered, "42 world 00007 ff");

    // SAFETY: %q takes a C string.
    let escaped = unsafe {
        take_string(sqlite3_mprintf(
            c("%q").as_ptr(),
            c("it's").as_ptr() as usize,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ))
    };
    assert_eq!(escaped, "it''s");

    // SAFETY: %Q with a NULL pointer renders NULL.
    let null = unsafe {
        take_string(sqlite3_mprintf(
            c("%Q").as_ptr(),
            ptr::null::<std::ffi::c_char>() as usize,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ))
    };
    assert_eq!(null, "NULL");
}

#[test]
fn snprintf_truncates_and_terminates() {
    let mut buffer = [0i8; 8];
    // SAFETY: buffer has 8 writable bytes; format and argument are valid.
    unsafe {
        sqlite3_snprintf(
            8,
            buffer.as_mut_ptr(),
            c("%s-%d").as_ptr(),
            c("abcdef").as_ptr() as usize,
            9usize,
            0,
            0,
            0,
            0,
            0,
            0,
        );
        let text = CStr::from_ptr(buffer.as_ptr()).to_str().unwrap();
        assert_eq!(text, "abcdef-");
    }
}

#[test]
fn string_builder_round_trips() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let builder = sqlite3_str_new(ptr::null_mut());
        assert!(!builder.is_null());
        sqlite3_str_appendall(builder, c("abc").as_ptr());
        sqlite3_str_appendchar(builder, 2, b'x' as i8);
        sqlite3_str_appendf(builder, c("-%d").as_ptr(), 7usize, 0, 0, 0, 0, 0, 0, 0);
        assert_eq!(sqlite3_str_length(builder), 7);
        let value = sqlite3_str_value(builder);
        assert_eq!(CStr::from_ptr(value).to_str().unwrap(), "abcxx-7");
        sqlite3_str_truncate(builder, 3);
        assert_eq!(
            CStr::from_ptr(sqlite3_str_value(builder)).to_str().unwrap(),
            "abc"
        );
        sqlite3_str_reset(builder);
        assert_eq!(sqlite3_str_length(builder), 0);
        sqlite3_str_appendall(builder, c("done").as_ptr());
        let finished = sqlite3_str_finish(builder);
        assert_eq!(take_string(finished), "done");

        // Freeing without finishing is also allowed.
        let second = sqlite3_str_new(ptr::null_mut());
        sqlite3_str_free(second);
    }
}

#[test]
fn glob_like_and_case_comparison() {
    // SAFETY: all arguments are valid C strings.
    unsafe {
        assert_eq!(sqlite3_strglob(c("*.db").as_ptr(), c("x.db").as_ptr()), 0);
        assert_ne!(sqlite3_strglob(c("*.db").as_ptr(), c("x.txt").as_ptr()), 0);
        assert_eq!(sqlite3_strglob(c("a[0-9]?").as_ptr(), c("a5z").as_ptr()), 0);
        assert_eq!(sqlite3_strglob(c("a[^0-9]").as_ptr(), c("ab").as_ptr()), 0);

        assert_eq!(
            sqlite3_strlike(c("a%").as_ptr(), c("ABC").as_ptr(), b'\\' as u32),
            0
        );
        assert_ne!(
            sqlite3_strlike(c("a_").as_ptr(), c("abc").as_ptr(), b'\\' as u32),
            0
        );
        assert_eq!(
            sqlite3_strlike(c("100\\%").as_ptr(), c("100%").as_ptr(), b'\\' as u32),
            0
        );

        assert_eq!(sqlite3_stricmp(c("AbC").as_ptr(), c("aBc").as_ptr()), 0);
        assert!(sqlite3_stricmp(c("a").as_ptr(), c("b").as_ptr()) < 0);
        assert_eq!(
            sqlite3_strnicmp(c("ABCx").as_ptr(), c("abcy").as_ptr(), 3),
            0
        );
        assert!(sqlite3_strnicmp(c("ABCx").as_ptr(), c("abcy").as_ptr(), 4) < 0);
    }
}
