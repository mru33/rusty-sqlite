//! String builder, `printf` formatting, glob/LIKE matching and the
//! `sqlite3_str` dynamic string API.
//!
//! SQLite's `printf`-style entry points are C variadics, which stable Rust
//! cannot define. They are exported as fixed-arity shims taking eight
//! machine-word arguments: integer, pointer and string conversions work,
//! while floating-point conversions read the argument's bit pattern (a Rust
//! caller can pass `f64::to_bits`). The header documents the same limit.

use core::ffi::{c_char, c_int};
use std::ptr;

use crate::memory::alloc_bytes;

/// An opaque growable string, the C-side `sqlite3_str` handle.
pub struct sqlite3_str {
    /// Content plus a trailing NUL, so `sqlite3_str_value` can hand out a
    /// C string at any time.
    content: Vec<u8>,
    errcode: c_int,
}

impl sqlite3_str {
    fn new() -> Self {
        Self {
            content: vec![0],
            errcode: crate::error::SQLITE_OK,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.content[..self.content.len() - 1]
    }

    /// The recorded error code.
    pub(crate) fn errcode(&self) -> c_int {
        self.errcode
    }

    /// The current content, without the trailing NUL.
    pub(crate) fn bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    /// Empties the string.
    pub(crate) fn reset(&mut self) {
        self.content.clear();
        self.content.push(0);
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let nul = self.content.pop();
        self.content.extend_from_slice(bytes);
        self.content.extend(nul);
    }
}

/// Reads a NUL-terminated C string as bytes; NULL is the empty string.
///
/// # Safety
///
/// `text` must be NULL or a valid NUL-terminated C string.
unsafe fn c_bytes<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        return &[];
    }
    // SAFETY: text is a valid NUL-terminated string per the caller contract.
    unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes()
}

/// Formats `fmt` with the fixed-arity argument shim.
pub(crate) fn format(fmt: &[u8], args: &[usize]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut next = 0usize;
    let mut index = 0usize;
    while index < fmt.len() {
        let byte = fmt[index];
        index += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        if index < fmt.len() && fmt[index] == b'%' {
            out.push(b'%');
            index += 1;
            continue;
        }
        // Flags.
        let mut left = false;
        let mut zero = false;
        let mut plus = false;
        let mut space = false;
        let mut alternate = false;
        while index < fmt.len() {
            match fmt[index] {
                b'-' => left = true,
                b'0' => zero = true,
                b'+' => plus = true,
                b' ' => space = true,
                b'#' => alternate = true,
                _ => break,
            }
            index += 1;
        }
        // Width.
        let mut width = 0usize;
        if index < fmt.len() && fmt[index] == b'*' {
            width = args.get(next).copied().unwrap_or(0);
            next += 1;
            index += 1;
        } else {
            while index < fmt.len() && fmt[index].is_ascii_digit() {
                width = width
                    .saturating_mul(10)
                    .saturating_add(usize::from(fmt[index] - b'0'));
                index += 1;
            }
        }
        // Precision.
        let mut precision = None;
        if index < fmt.len() && fmt[index] == b'.' {
            index += 1;
            let mut value = 0usize;
            if index < fmt.len() && fmt[index] == b'*' {
                value = args.get(next).copied().unwrap_or(0);
                next += 1;
                index += 1;
            } else {
                while index < fmt.len() && fmt[index].is_ascii_digit() {
                    value = value
                        .saturating_mul(10)
                        .saturating_add(usize::from(fmt[index] - b'0'));
                    index += 1;
                }
            }
            precision = Some(value);
        }
        // Length modifiers (accepted and ignored: every argument is 64-bit).
        while index < fmt.len() && matches!(fmt[index], b'l' | b'h' | b'z' | b'j' | b't' | b'L') {
            index += 1;
        }
        let Some(&conversion) = fmt.get(index) else {
            break;
        };
        index += 1;
        let mut argument = || {
            let value = args.get(next).copied().unwrap_or(0);
            next += 1;
            value
        };
        let mut text = Vec::new();
        let mut numeric = false;
        match conversion {
            b'd' | b'i' => {
                let value = argument() as isize;
                let magnitude = value.unsigned_abs();
                text.extend_from_slice(magnitude.to_string().as_bytes());
                if let Some(precision) = precision {
                    while text.len() < precision {
                        text.insert(0, b'0');
                    }
                }
                if value < 0 {
                    text.insert(0, b'-');
                } else if plus {
                    text.insert(0, b'+');
                } else if space {
                    text.insert(0, b' ');
                }
                numeric = true;
            }
            b'u' => {
                text.extend_from_slice(argument().to_string().as_bytes());
                numeric = true;
            }
            b'x' | b'X' | b'o' => {
                let value = argument();
                text.extend_from_slice(
                    match conversion {
                        b'o' => format!("{value:o}"),
                        b'X' => format!("{value:X}"),
                        _ => format!("{value:x}"),
                    }
                    .as_bytes(),
                );
                if alternate {
                    match conversion {
                        b'o' => text.insert(0, b'0'),
                        b'X' => {
                            text.splice(0..0, *b"0X");
                        }
                        _ => {
                            text.splice(0..0, *b"0x");
                        }
                    }
                }
                numeric = true;
            }
            b'c' => text.push(argument() as u8),
            b's' | b'z' => {
                // SAFETY: the shim argument is a C string pointer, or NULL.
                let bytes = unsafe { c_bytes(argument() as *const c_char) };
                text.extend_from_slice(bytes);
                if let Some(precision) = precision {
                    text.truncate(precision);
                }
            }
            b'q' | b'Q' | b'w' => {
                let pointer = argument() as *const c_char;
                if pointer.is_null() {
                    if conversion == b'Q' {
                        text.extend_from_slice(b"NULL");
                    }
                } else {
                    // SAFETY: the shim argument is a C string pointer.
                    let bytes = unsafe { c_bytes(pointer) };
                    let quote = if conversion == b'w' { b'"' } else { b'\'' };
                    if conversion != b'q' {
                        text.push(quote);
                    }
                    for &byte in bytes {
                        if byte == quote {
                            text.push(quote);
                        }
                        text.push(byte);
                    }
                    if conversion != b'q' {
                        text.push(quote);
                    }
                }
            }
            b'p' => {
                let value = argument();
                if value == 0 {
                    text.extend_from_slice(b"(nil)");
                } else {
                    text.extend_from_slice(format!("0x{value:x}").as_bytes());
                }
            }
            b'f' | b'e' | b'g' | b'E' | b'G' => {
                let value = f64::from_bits(argument() as u64);
                let rendered = match conversion {
                    b'f' => format!("{value:.6}"),
                    b'e' | b'E' => format!("{value:e}"),
                    _ => format!("{value}"),
                };
                text.extend_from_slice(rendered.as_bytes());
                numeric = true;
            }
            b'n' => {
                // Stores the count so far through the pointer; unsupported
                // arguments are skipped.
                next += 1;
            }
            other => {
                text.push(b'%');
                text.push(other);
            }
        }
        if width > text.len() {
            let pad = width - text.len();
            let fill = if zero && numeric && !left { b'0' } else { b' ' };
            if left {
                text.extend(std::iter::repeat_n(b' ', pad));
            } else if fill == b'0' && matches!(text.first(), Some(b'-' | b'+')) {
                // Keep the sign in front of zero padding.
                let sign = text.remove(0);
                text.splice(0..0, std::iter::repeat_n(b'0', pad));
                text.insert(0, sign);
            } else {
                text.splice(0..0, std::iter::repeat_n(fill, pad));
            }
        }
        out.extend_from_slice(&text);
    }
    out
}

/// Allocates a NUL-terminated copy for C.
fn alloc_c_string(bytes: &[u8]) -> *mut c_char {
    let mut owned = Vec::with_capacity(bytes.len() + 1);
    owned.extend_from_slice(bytes);
    owned.push(0);
    alloc_bytes(&owned)
}

unsafe fn sqlite3_str_new_inner(_db: *mut crate::db::sqlite3) -> *mut sqlite3_str {

    Box::into_raw(Box::new(sqlite3_str::new()))
}

/// Creates a new dynamic string (`sqlite3_str_new`).
///
/// `db` is accepted for error reporting and otherwise ignored.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_new(_db: *mut crate::db::sqlite3) -> *mut sqlite3_str {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_str_new_inner(_db) })
}

unsafe fn sqlite3_str_finish_inner(str: *mut sqlite3_str) -> *mut c_char {

    if str.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: str came from Box::into_raw and is finished once.
    let owned = unsafe { Box::from_raw(str) };
    if owned.errcode != crate::error::SQLITE_OK {
        return ptr::null_mut();
    }
    alloc_c_string(owned.as_bytes())
}

/// Finishes a dynamic string (`sqlite3_str_finish`).
///
/// Returns the content in a `sqlite3_malloc` allocation (release with
/// `sqlite3_free`) and frees the `sqlite3_str`. Returns NULL for a NULL handle
/// or after an error was recorded.
///
/// # Safety
///
/// `str` must be NULL or a handle from `sqlite3_str_new` that has not been
/// finished or freed.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_finish(str: *mut sqlite3_str) -> *mut c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_str_finish_inner(str) })
}

unsafe fn sqlite3_str_free_inner(str: *mut sqlite3_str) {

    if !str.is_null() {
        // SAFETY: str came from Box::into_raw and is freed once.
        drop(unsafe { Box::from_raw(str) });
    }
}

/// Frees a dynamic string without returning its content
/// (`sqlite3_str_free`).
///
/// # Safety
///
/// `str` must be NULL or a handle from `sqlite3_str_new` that has not been
/// finished or freed.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_free(str: *mut sqlite3_str) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_free_inner(str) })
}

unsafe fn sqlite3_str_append_inner(str: *mut sqlite3_str, text: *const c_char, n: c_int) {

    if str.is_null() || text.is_null() {
        return;
    }
    // SAFETY: str is live per the caller contract.
    let str = unsafe { &mut *str };
    let bytes = if n < 0 {
        // SAFETY: text is NUL-terminated per the caller contract.
        unsafe { c_bytes(text) }
    } else {
        // SAFETY: text has n readable bytes per the caller contract.
        unsafe { std::slice::from_raw_parts(text.cast::<u8>(), n as usize) }
    };
    str.push_bytes(bytes);
}

/// Appends `n` bytes to a dynamic string (`sqlite3_str_append`).
///
/// A negative `n` appends the NUL-terminated text.
///
/// # Safety
///
/// `str` must be NULL or a live string, and `text` must point to at least `n`
/// readable bytes (or be NUL-terminated when `n` is negative).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_append(str: *mut sqlite3_str, text: *const c_char, n: c_int) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_append_inner(str, text, n) })
}

unsafe fn sqlite3_str_appendall_inner(str: *mut sqlite3_str, text: *const c_char) {

    // SAFETY: forwarded contract; -1 means NUL-terminated.
    unsafe { sqlite3_str_append(str, text, -1) };
}

/// Appends a NUL-terminated string (`sqlite3_str_appendall`).
///
/// # Safety
///
/// `str` must be NULL or a live string, and `text` must be NULL or a valid C
/// string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendall(str: *mut sqlite3_str, text: *const c_char) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_appendall_inner(str, text) })
}

unsafe fn sqlite3_str_appendchar_inner(str: *mut sqlite3_str, n: c_int, ch: c_char) {

    if str.is_null() || n <= 0 {
        return;
    }
    // SAFETY: str is live per the caller contract.
    let str = unsafe { &mut *str };
    str.push_bytes(&vec![ch as u8; n as usize]);
}

/// Appends `n` copies of a byte (`sqlite3_str_appendchar`).
///
/// # Safety
///
/// `str` must be NULL or a live string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendchar(str: *mut sqlite3_str, n: c_int, ch: c_char) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_appendchar_inner(str, n, ch) })
}

unsafe fn sqlite3_str_reset_inner(str: *mut sqlite3_str) {

    if str.is_null() {
        return;
    }
    // SAFETY: str is live per the caller contract.
    let str = unsafe { &mut *str };
    str.content.clear();
    str.content.push(0);
}

/// Resets a dynamic string to empty (`sqlite3_str_reset`).
///
/// # Safety
///
/// `str` must be NULL or a live string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_reset(str: *mut sqlite3_str) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_reset_inner(str) })
}

unsafe fn sqlite3_str_truncate_inner(str: *mut sqlite3_str, n: c_int) {

    if str.is_null() || n < 0 {
        return;
    }
    // SAFETY: str is live per the caller contract.
    let str = unsafe { &mut *str };
    let length = str.content.len() - 1;
    let keep = (n as usize).min(length);
    str.content.truncate(keep);
    str.content.push(0);
}

/// Truncates a dynamic string to `n` bytes (`sqlite3_str_truncate`).
///
/// # Safety
///
/// `str` must be NULL or a live string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_truncate(str: *mut sqlite3_str, n: c_int) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_truncate_inner(str, n) })
}

unsafe fn sqlite3_str_length_inner(str: *mut sqlite3_str) -> c_int {

    if str.is_null() {
        return 0;
    }
    // SAFETY: str is live per the caller contract.
    let length = unsafe { &*str }.as_bytes().len();
    c_int::try_from(length).unwrap_or(c_int::MAX)
}

/// Current length of a dynamic string (`sqlite3_str_length`).
///
/// # Safety
///
/// `str` must be NULL or a live string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_length(str: *mut sqlite3_str) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_str_length_inner(str) })
}

unsafe fn sqlite3_str_value_inner(str: *mut sqlite3_str) -> *const c_char {

    if str.is_null() {
        return c"".as_ptr();
    }
    // SAFETY: str is live per the caller contract.
    unsafe { &*str }.content.as_ptr().cast::<c_char>()
}

/// Current content of a dynamic string (`sqlite3_str_value`).
///
/// The pointer is borrowed and valid until the next change to the string.
///
/// # Safety
///
/// `str` must be NULL or a live string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_value(str: *mut sqlite3_str) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_str_value_inner(str) })
}

unsafe fn sqlite3_str_errcode_inner(str: *mut sqlite3_str) -> c_int {

    if str.is_null() {
        return crate::error::SQLITE_NOMEM;
    }
    // SAFETY: str is live per the caller contract.
    unsafe { &*str }.errcode
}

/// Error code recorded by a dynamic string (`sqlite3_str_errcode`).
///
/// # Safety
///
/// `str` must be NULL or a live string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_errcode(str: *mut sqlite3_str) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_str_errcode_inner(str) })
}

unsafe fn sqlite3_str_appendf_inner(
    str: *mut sqlite3_str,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) {

    // SAFETY: str is NULL or live, fmt is NULL or a C string.
    let (Some(str), fmt) = (unsafe { str.as_mut() }, unsafe { c_bytes(fmt) }) else {
        return;
    };
    str.push_bytes(&format(fmt, &[a1, a2, a3, a4, a5, a6, a7, a8]));
}

/// Formats and appends to a dynamic string (`sqlite3_str_appendf`).
///
/// # Safety
///
/// `str` must be NULL or a live string and `fmt` must be NULL or a valid C
/// string. The fixed-arity arguments are read as described in the module
/// documentation.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendf(
    str: *mut sqlite3_str,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_appendf_inner(str, fmt, a1, a2, a3, a4, a5, a6, a7, a8) })
}

unsafe fn sqlite3_str_vappendf_inner(
    str: *mut sqlite3_str,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) {

    // SAFETY: forwarded contract.
    unsafe { sqlite3_str_appendf(str, fmt, a1, a2, a3, a4, a5, a6, a7, a8) };
}

/// Formats and appends to a dynamic string from an argument list
/// (`sqlite3_str_vappendf`).
///
/// The `va_list` is not readable from Rust; this shim takes the same
/// fixed-arity arguments as [`sqlite3_str_appendf`].
///
/// # Safety
///
/// See [`sqlite3_str_appendf`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_vappendf(
    str: *mut sqlite3_str,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_str_vappendf_inner(str, fmt, a1, a2, a3, a4, a5, a6, a7, a8) })
}

unsafe fn sqlite3_mprintf_inner(
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {
    // SAFETY: fmt is NULL or a C string per the caller contract.
    let fmt = unsafe { c_bytes(fmt) };
    alloc_c_string(&format(fmt, &[a1, a2, a3, a4, a5, a6, a7, a8]))
}

/// Formats a string into a `sqlite3_malloc` allocation (free with
/// `sqlite3_free`).
///
/// # Safety
///
/// `fmt` must be NULL or a valid C string; string arguments must be
/// valid C strings. Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mprintf(
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_mprintf_inner(fmt, a1, a2, a3, a4, a5, a6, a7, a8)
    })
}

unsafe fn sqlite3_vmprintf_inner(
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {
    // SAFETY: fmt is NULL or a C string per the caller contract.
    let fmt = unsafe { c_bytes(fmt) };
    alloc_c_string(&format(fmt, &[a1, a2, a3, a4, a5, a6, a7, a8]))
}

/// Formats a string into a `sqlite3_malloc` allocation (free with
/// `sqlite3_free`).
///
/// # Safety
///
/// `fmt` must be NULL or a valid C string; string arguments must be
/// valid C strings. Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vmprintf(
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_vmprintf_inner(fmt, a1, a2, a3, a4, a5, a6, a7, a8)
    })
}

unsafe fn sqlite3_snprintf_inner(
    n: c_int,
    buffer: *mut c_char,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {

    if buffer.is_null() {
        return buffer;
    }
    // SAFETY: fmt is NULL or a C string per the caller contract.
    let fmt = unsafe { c_bytes(fmt) };
    let text = format(fmt, &[a1, a2, a3, a4, a5, a6, a7, a8]);
    copy_into(n, buffer, &text);
    buffer
}

/// Formats into a caller buffer (`sqlite3_snprintf`).
///
/// At most `n - 1` bytes plus a NUL are written; the buffer is returned.
///
/// # Safety
///
/// `buffer` must point to at least `n` writable bytes and `fmt` must be NULL
/// or a valid C string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snprintf(
    n: c_int,
    buffer: *mut c_char,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_snprintf_inner(n, buffer, fmt, a1, a2, a3, a4, a5, a6, a7, a8) })
}

unsafe fn sqlite3_vsnprintf_inner(
    n: c_int,
    buffer: *mut c_char,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {

    // SAFETY: forwarded contract.
    unsafe { sqlite3_snprintf(n, buffer, fmt, a1, a2, a3, a4, a5, a6, a7, a8) }
}

/// Formats into a caller buffer from an argument list
/// (`sqlite3_vsnprintf`).
///
/// The `va_list` is not readable from Rust; this shim takes the same
/// fixed-arity arguments as [`sqlite3_snprintf`].
///
/// # Safety
///
/// See [`sqlite3_snprintf`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vsnprintf(
    n: c_int,
    buffer: *mut c_char,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) -> *mut c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_vsnprintf_inner(n, buffer, fmt, a1, a2, a3, a4, a5, a6, a7, a8) })
}

/// Copies `text` and a NUL into a buffer of `n` bytes.
fn copy_into(n: c_int, buffer: *mut c_char, text: &[u8]) {
    if n <= 0 {
        return;
    }
    let room = (n as usize).saturating_sub(1).min(text.len());
    // SAFETY: buffer has n writable bytes per the caller contract.
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), buffer.cast::<u8>(), room);
        buffer.add(room).write(0);
    }
}

unsafe fn sqlite3_stricmp_inner(a: *const c_char, b: *const c_char) -> c_int {

    // SAFETY: both pointers are NULL or valid C strings.
    let (a, b) = unsafe { (c_bytes(a), c_bytes(b)) };
    compare_ascii_nocase(a, b, usize::MAX)
}

/// Compares two C strings as UTF-8 case-insensitively, ASCII only
/// (`sqlite3_stricmp`).
///
/// # Safety
///
/// `a` and `b` must be NULL or valid C strings.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stricmp(a: *const c_char, b: *const c_char) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_stricmp_inner(a, b) })
}

unsafe fn sqlite3_strnicmp_inner(a: *const c_char, b: *const c_char, n: c_int) -> c_int {

    // SAFETY: both pointers are NULL or valid C strings.
    let (a, b) = unsafe { (c_bytes(a), c_bytes(b)) };
    compare_ascii_nocase(a, b, if n < 0 { usize::MAX } else { n as usize })
}

/// Compares at most `n` bytes of two C strings, case-insensitively
/// (`sqlite3_strnicmp`).
///
/// # Safety
///
/// `a` and `b` must be NULL or valid C strings.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strnicmp(a: *const c_char, b: *const c_char, n: c_int) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_strnicmp_inner(a, b, n) })
}

fn compare_ascii_nocase(a: &[u8], b: &[u8], limit: usize) -> c_int {
    for index in 0..limit {
        let left = a.get(index).copied().map(|byte| byte.to_ascii_lowercase());
        let right = b.get(index).copied().map(|byte| byte.to_ascii_lowercase());
        match (left, right) {
            (Some(left), Some(right)) if left == right => {}
            (Some(left), Some(right)) => return c_int::from(left) - c_int::from(right),
            (Some(left), None) => return c_int::from(left),
            (None, Some(right)) => return -c_int::from(right),
            (None, None) => return 0,
        }
    }
    0
}

unsafe fn sqlite3_strglob_inner(pattern: *const c_char, text: *const c_char) -> c_int {

    // SAFETY: both pointers are NULL or valid C strings.
    let (pattern, text) = unsafe { (c_bytes(pattern), c_bytes(text)) };
    c_int::from(!glob_match(pattern, text))
}

/// Matches a string against a GLOB pattern (`sqlite3_strglob`).
///
/// Returns 0 on a match and non-zero otherwise. `*` matches any sequence,
/// `?` one character and `[...]` a character class.
///
/// # Safety
///
/// `pattern` and `text` must be NULL or valid C strings.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strglob(pattern: *const c_char, text: *const c_char) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_strglob_inner(pattern, text) })
}

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let mut p = 0;
    let mut t = 0;
    while p < pattern.len() {
        match pattern[p] {
            b'*' => {
                p += 1;
                if p == pattern.len() {
                    return true;
                }
                for skip in t..=text.len() {
                    if glob_match(&pattern[p..], &text[skip..]) {
                        return true;
                    }
                }
                return false;
            }
            b'?' => {
                if t >= text.len() {
                    return false;
                }
                p += 1;
                t += 1;
            }
            b'[' => {
                if t >= text.len() {
                    return false;
                }
                let (matched, consumed) = match_class(&pattern[p..], text[t]);
                if !matched {
                    return false;
                }
                p += consumed;
                t += 1;
            }
            literal => {
                if t >= text.len() || text[t] != literal {
                    return false;
                }
                p += 1;
                t += 1;
            }
        }
    }
    t == text.len()
}

/// Matches one byte against a `[...]` class; returns the class length.
fn match_class(pattern: &[u8], byte: u8) -> (bool, usize) {
    let mut index = 1;
    let mut negate = false;
    if pattern.get(index) == Some(&b'^') {
        negate = true;
        index += 1;
    }
    let mut matched = false;
    while index < pattern.len() && pattern[index] != b']' {
        if index + 2 < pattern.len() && pattern[index + 1] == b'-' && pattern[index + 2] != b']' {
            if pattern[index] <= byte && byte <= pattern[index + 2] {
                matched = true;
            }
            index += 3;
        } else {
            if pattern[index] == byte {
                matched = true;
            }
            index += 1;
        }
    }
    if index < pattern.len() {
        index += 1;
    }
    (matched != negate, index)
}

unsafe fn sqlite3_strlike_inner(
    pattern: *const c_char,
    text: *const c_char,
    escape: u32,
) -> c_int {

    // SAFETY: both pointers are NULL or valid C strings.
    let (pattern, text) = unsafe { (c_bytes(pattern), c_bytes(text)) };
    c_int::from(!like_match(pattern, text, escape as u8))
}

/// Matches a string against a LIKE pattern (`sqlite3_strlike`).
///
/// Returns 0 on a match and non-zero otherwise. `%` matches any sequence,
/// `_` one character and `escape` escapes the next character. Matching is
/// ASCII case-insensitive.
///
/// # Safety
///
/// `pattern` and `text` must be NULL or valid C strings.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strlike(
    pattern: *const c_char,
    text: *const c_char,
    escape: u32,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_strlike_inner(pattern, text, escape) })
}

fn like_match(pattern: &[u8], text: &[u8], escape: u8) -> bool {
    let mut p = 0;
    let mut t = 0;
    while p < pattern.len() {
        let byte = pattern[p];
        if byte == escape && escape != 0 && p + 1 < pattern.len() {
            if t >= text.len() || !text[t].eq_ignore_ascii_case(&pattern[p + 1]) {
                return false;
            }
            p += 2;
            t += 1;
        } else if byte == b'%' {
            p += 1;
            if p == pattern.len() {
                return true;
            }
            for skip in t..=text.len() {
                if like_match(&pattern[p..], &text[skip..], escape) {
                    return true;
                }
            }
            return false;
        } else if byte == b'_' {
            if t >= text.len() {
                return false;
            }
            p += 1;
            t += 1;
        } else {
            if t >= text.len() || !text[t].eq_ignore_ascii_case(&byte) {
                return false;
            }
            p += 1;
            t += 1;
        }
    }
    t == text.len()
}
