//! Lexical and introspection utilities: statement completeness, keywords,
//! `sqlite3_get_table`, sleeping and randomness.

use core::ffi::{c_char, c_int, c_void};
use std::{
    ptr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::sql::lexer::{self, Keyword, Punct, Token, TokenKind};

use crate::{
    db::sqlite3,
    error::{SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK},
    memory::{alloc_bytes, alloc_raw, allocation_size, free_raw},
    stmt::{
        sqlite3_column_count, sqlite3_column_name, sqlite3_column_text, sqlite3_column_type,
        sqlite3_finalize, sqlite3_prepare_v2, sqlite3_step, sqlite3_stmt,
    },
};

/// The library version string as a data symbol (`sqlite3_version`).
#[unsafe(no_mangle)]
pub static sqlite3_version: [u8; 7] = *b"3.55.0\0";

/// `sqlite3_incomplete` result for input that is only whitespace/comments.
pub const SQLITE_EMPTY: i64 = 16;

/// Whether the token's source text equals `word`, ASCII case-insensitively.
fn token_is_word(sql: &str, token: &Token, word: &str) -> bool {
    sql.get(token.start..token.end)
        .is_some_and(|text| text.eq_ignore_ascii_case(word))
}

/// Whether `sql` ends inside a `--` line comment with no newline or an
/// unterminated `/* ... */` block comment.
fn ends_in_unterminated_comment(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        i += 1;
                        if bytes.get(i) == Some(&b'\'') {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'"' | b'`' => {
                let quote = b;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        i += 1;
                        if bytes.get(i) == Some(&quote) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'[' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b']' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                in_line_comment = true;
                i += 2;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block_comment = true;
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    in_line_comment || in_block_comment
}

/// Whether `sql` ends in a complete statement, like `sqlite3_complete`.
fn complete(sql: &str) -> bool {
    if ends_in_unterminated_comment(sql) {
        return false;
    }
    let Ok(tokens) = lexer::tokenize(sql) else {
        return false;
    };
    let meaningful: Vec<&Token> = tokens
        .iter()
        .filter(|token| !matches!(token.kind, TokenKind::Eof))
        .collect();
    if meaningful.is_empty() {
        return false;
    }
    // First significant token, skipping leading semicolons.
    let first = meaningful
        .iter()
        .position(|token| !matches!(token.kind, TokenKind::Punct(Punct::Semicolon)))
        .unwrap_or(meaningful.len());
    let starts_trigger = meaningful
        .get(first)
        .is_some_and(|token| token_is_word(sql, token, "create"))
        && {
            let mut index = first + 1;
            if meaningful.get(index).is_some_and(|token| {
                token_is_word(sql, token, "temp") || token_is_word(sql, token, "temporary")
            }) {
                index += 1;
            }
            meaningful
                .get(index)
                .is_some_and(|token| token_is_word(sql, token, "trigger"))
        };
    if !starts_trigger {
        return matches!(
            meaningful.last().map(|token| &token.kind),
            Some(TokenKind::Punct(Punct::Semicolon))
        );
    }
    // Inside a CREATE TRIGGER a semicolon only terminates the statement after
    // the body's END. Track block depth so CASE ... END inside the body is not
    // mistaken for the trigger's final END.
    let mut body_depth: i32 = 0;
    for token in &meaningful[first..] {
        match &token.kind {
            TokenKind::Keyword(Keyword::Begin) => {
                body_depth += 1;
            }
            TokenKind::Keyword(Keyword::Case) if body_depth > 0 => {
                body_depth += 1;
            }
            TokenKind::Keyword(Keyword::End) => {
                if body_depth > 0 {
                    body_depth -= 1;
                }
            }
            TokenKind::Punct(Punct::Semicolon) if body_depth == 0 => return true,
            _ => {}
        }
    }
    false
}

unsafe fn sqlite3_complete_inner(sql: *const c_char) -> c_int {
    if sql.is_null() {
        return 0;
    }
    // SAFETY: sql is a valid NUL-terminated string per the caller contract.
    let text = unsafe { std::ffi::CStr::from_ptr(sql) }.to_string_lossy();
    c_int::from(complete(&text))
}

/// Whether `sql` ends in a complete statement (`sqlite3_complete`).
///
/// # Safety
///
/// `sql` must be NULL or a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_complete(sql: *const c_char) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_complete_inner(sql) })
}

unsafe fn sqlite3_complete16_inner(sql: *const c_void) -> c_int {
    if sql.is_null() {
        return 0;
    }
    let mut units = Vec::new();
    let mut index = 0usize;
    // SAFETY: sql is a NUL-terminated UTF-16 string per the caller contract.
    loop {
        // Bound the NUL scan so a missing terminator cannot read or grow the
        // buffer without limit; an over-long/malformed input is not complete.
        if !crate::utf16_scan_within_limit(index, crate::MAX_UTF16_UNITS) {
            return 0;
        }
        let unit = unsafe { sql.cast::<u16>().add(index).read() };
        if unit == 0 {
            break;
        }
        units.push(unit);
        index += 1;
    }
    let Some(text) = String::from_utf16(&units).ok() else {
        return 0;
    };
    c_int::from(complete(&text))
}

/// Whether a UTF-16 statement is complete (`sqlite3_complete16`).
///
/// # Safety
///
/// `sql` must be NULL or a NUL-terminated UTF-16 string in native byte order.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_complete16(sql: *const c_void) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_complete16_inner(sql) })
}

unsafe fn sqlite3_incomplete_inner(sql: *const c_char) -> i64 {
    if sql.is_null() {
        return i64::from(SQLITE_MISUSE);
    }
    // SAFETY: sql is a valid NUL-terminated string per the caller contract.
    let bytes = unsafe { std::ffi::CStr::from_ptr(sql) }.to_bytes();
    // Incomplete SQL returns (parser-state << 8) | SQLITE_ERROR; 257 is the
    // base "statement incomplete" code, which matches the oracle for the
    // common case (the parser state is opaque, but the low byte is always
    // SQLITE_ERROR and a non-zero upper byte signals incompleteness).
    const INCOMPLETE: i64 = (1_i64 << 8) | (SQLITE_ERROR as i64);
    let Ok(text) = std::str::from_utf8(bytes) else {
        return INCOMPLETE;
    };
    match lexer::tokenize(text) {
        Ok(tokens)
            if tokens
                .iter()
                .all(|token| matches!(token.kind, TokenKind::Eof)) =>
        {
            if ends_in_unterminated_comment(text) {
                INCOMPLETE
            } else {
                SQLITE_EMPTY
            }
        }
        Ok(_) if complete(text) => 0,
        _ => INCOMPLETE,
    }
}

/// How much more input is needed for `sql` (`sqlite3_incomplete`).
///
/// Returns `SQLITE_OK` when complete, `SQLITE_EMPTY` for whitespace/comments
/// only, `SQLITE_MISUSE` for NULL and a non-zero error code when incomplete.
///
/// # Safety
///
/// `sql` must be NULL or a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_incomplete(sql: *const c_char) -> i64 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_incomplete_inner(sql) })
}

/// The keywords SQLite recognises, in oracle (3.55.0) order.
static KEYWORDS: [&[u8]; 147] = [
    b"REINDEX\0",
    b"INDEXED\0",
    b"INDEX\0",
    b"DESC\0",
    b"ESCAPE\0",
    b"EACH\0",
    b"CHECK\0",
    b"KEY\0",
    b"BEFORE\0",
    b"FOREIGN\0",
    b"FOR\0",
    b"IGNORE\0",
    b"REGEXP\0",
    b"EXPLAIN\0",
    b"INSTEAD\0",
    b"ADD\0",
    b"DATABASE\0",
    b"AS\0",
    b"SELECT\0",
    b"TABLE\0",
    b"LEFT\0",
    b"THEN\0",
    b"END\0",
    b"DEFERRABLE\0",
    b"ELSE\0",
    b"EXCLUDE\0",
    b"DELETE\0",
    b"TEMPORARY\0",
    b"TEMP\0",
    b"OR\0",
    b"ISNULL\0",
    b"NULLS\0",
    b"SAVEPOINT\0",
    b"INTERSECT\0",
    b"TIES\0",
    b"NOTNULL\0",
    b"NOT\0",
    b"NO\0",
    b"NULL\0",
    b"LIKE\0",
    b"EXCEPT\0",
    b"TRANSACTION\0",
    b"ACTION\0",
    b"ON\0",
    b"NATURAL\0",
    b"ALTER\0",
    b"RAISE\0",
    b"EXCLUSIVE\0",
    b"EXISTS\0",
    b"CONSTRAINT\0",
    b"INTO\0",
    b"OFFSET\0",
    b"OF\0",
    b"SET\0",
    b"TRIGGER\0",
    b"RANGE\0",
    b"GENERATED\0",
    b"DETACH\0",
    b"HAVING\0",
    b"GLOB\0",
    b"BEGIN\0",
    b"INNER\0",
    b"REFERENCES\0",
    b"UNIQUE\0",
    b"QUERY\0",
    b"WITHOUT\0",
    b"WITH\0",
    b"OUTER\0",
    b"RELEASE\0",
    b"ATTACH\0",
    b"BETWEEN\0",
    b"NOTHING\0",
    b"GROUPS\0",
    b"GROUP\0",
    b"CASCADE\0",
    b"ASC\0",
    b"DEFAULT\0",
    b"CASE\0",
    b"COLLATE\0",
    b"CREATE\0",
    b"CURRENT_DATE\0",
    b"IMMEDIATE\0",
    b"JOIN\0",
    b"INSERT\0",
    b"MATCH\0",
    b"PLAN\0",
    b"ANALYZE\0",
    b"PRAGMA\0",
    b"MATERIALIZED\0",
    b"DEFERRED\0",
    b"DISTINCT\0",
    b"IS\0",
    b"UPDATE\0",
    b"VALUES\0",
    b"VIRTUAL\0",
    b"ALWAYS\0",
    b"WHEN\0",
    b"WHERE\0",
    b"RECURSIVE\0",
    b"ABORT\0",
    b"AFTER\0",
    b"RENAME\0",
    b"AND\0",
    b"DROP\0",
    b"PARTITION\0",
    b"AUTOINCREMENT\0",
    b"TO\0",
    b"IN\0",
    b"CAST\0",
    b"COLUMN\0",
    b"COMMIT\0",
    b"CONFLICT\0",
    b"CROSS\0",
    b"CURRENT_TIMESTAMP\0",
    b"CURRENT_TIME\0",
    b"CURRENT\0",
    b"PRECEDING\0",
    b"FAIL\0",
    b"LAST\0",
    b"FILTER\0",
    b"REPLACE\0",
    b"FIRST\0",
    b"FOLLOWING\0",
    b"FROM\0",
    b"FULL\0",
    b"LIMIT\0",
    b"IF\0",
    b"ORDER\0",
    b"RESTRICT\0",
    b"OTHERS\0",
    b"OVER\0",
    b"RETURNING\0",
    b"RIGHT\0",
    b"ROLLBACK\0",
    b"ROWS\0",
    b"ROW\0",
    b"UNBOUNDED\0",
    b"UNION\0",
    b"USING\0",
    b"VACUUM\0",
    b"VIEW\0",
    b"WINDOW\0",
    b"DO\0",
    b"BY\0",
    b"INITIALLY\0",
    b"ALL\0",
    b"PRIMARY\0",
];


fn sqlite3_keyword_count_inner() -> c_int {
    c_int::try_from(KEYWORDS.len()).unwrap_or(c_int::MAX)
}

/// Number of SQL keywords (`sqlite3_keyword_count`).
#[unsafe(no_mangle)]
///
/// # Safety
///
/// Callers must uphold the inner contract.
pub extern "C" fn sqlite3_keyword_count() -> c_int {
    crate::ffi_catch_unwind(0, || sqlite3_keyword_count_inner())
}

unsafe fn sqlite3_keyword_name_inner(
    n: c_int,
    name: *mut *const c_char,
    size: *mut c_int,
) -> c_int {
    let Ok(index) = usize::try_from(n) else {
        return SQLITE_ERROR;
    };
    let Some(keyword) = KEYWORDS.get(index) else {
        return SQLITE_ERROR;
    };
    let len = keyword.len().saturating_sub(1);
    if !name.is_null() {
        // SAFETY: name is writable per the caller contract.
        unsafe { *name = keyword.as_ptr().cast::<c_char>() };
    }
    if !size.is_null() {
        // SAFETY: size is writable per the caller contract.
        unsafe { *size = c_int::try_from(len).unwrap_or(c_int::MAX) };
    }
    SQLITE_OK
}

/// Name of the `n`-th keyword (`sqlite3_keyword_name`).
///
/// Returns `SQLITE_OK` on success and stores a pointer to the keyword in
/// `*name` and its length in `*size`, or `SQLITE_ERROR` when `n` is out of
/// range. The string is not NUL-terminated, matching SQLite's contract.
///
/// # Safety
///
/// `name` and `size` must be NULL or writable for one value each.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_keyword_name(
    n: c_int,
    name: *mut *const c_char,
    size: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_keyword_name_inner(n, name, size) })
}

thread_local! {
    /// Per-thread scratch buffer for strings returned by `sqlite3_uri_parameter`
    /// and `sqlite3_uri_key` when the filename is a plain `file:` URI rather
    /// than a `sqlite3_create_filename`/`sqlite3_db_filename` object.
    ///
    /// Reusing one buffer bounds memory: a returned pointer stays valid until
    /// the next such call on this thread. For filename objects created by
    /// `sqlite3_create_filename`/`sqlite3_db_filename` the returned pointers
    /// instead live inside the filename object until `sqlite3_free_filename`.
    static URI_SCRATCH: std::cell::RefCell<std::ffi::CString> =
        std::cell::RefCell::new(std::ffi::CString::default());
}

/// Copies `value` into the thread's URI scratch buffer and returns a pointer
/// to it.
fn scratch_uri_string(value: &str) -> *const c_char {
    let owned = std::ffi::CString::new(value).unwrap_or_default();
    URI_SCRATCH.with(|cell| {
        let mut slot = cell.borrow_mut();
        *slot = owned;
        slot.as_ptr()
    })
}

/// Looks up a URI query parameter and returns an owned copy.
///
/// Used by the numeric URI accessors and as the fallback for plain `file:`
/// URI strings, so no pointers are retained for them.
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated C string.
unsafe fn lookup_uri_parameter(filename: *const c_char, name: &str) -> Option<String> {
    match crate::filename::object_parameter(filename, name) {
        Some(value) => return value,
        None => {}
    }
    // SAFETY: filename is NULL or a valid C string per the caller contract.
    let filename = unsafe { std::ffi::CStr::from_ptr(filename) }.to_string_lossy();
    uri_pairs(&filename)
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_owned())
}

/// The query string of a `file:` URI.
fn uri_query(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix("file:")?;
    rest.split_once('?').map(|(_, query)| query)
}

/// Iterates the (name, value) pairs of a URI query.
fn uri_pairs(uri: &str) -> impl Iterator<Item = (&str, &str)> {
    uri_query(uri)
        .into_iter()
        .flat_map(|query| query.split('&'))
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
}

unsafe fn sqlite3_uri_parameter_inner(
    filename: *const c_char,
    name: *const c_char,
) -> *const c_char {
    if filename.is_null() || name.is_null() {
        return ptr::null();
    }
    // SAFETY: name is a valid C string per the caller contract.
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
    match crate::filename::object_parameter_ptr(filename, &name) {
        Some(Some(value)) => return value,
        Some(None) => return ptr::null(),
        None => {}
    }
    // SAFETY: filename is a valid C string per the caller contract.
    let filename = unsafe { std::ffi::CStr::from_ptr(filename) }.to_string_lossy();
    uri_pairs(&filename)
        .find(|(key, _)| *key == name)
        .map_or(ptr::null(), |(_, value)| scratch_uri_string(value))
}

/// Value of a URI query parameter (`sqlite3_uri_parameter`).
///
/// Returns NULL when the filename has no `file:` URI form or the parameter is
/// absent. A parameter without `=` yields an empty string.
///
/// # Safety
///
/// `filename` must be NULL or a valid C string and `name` must be NULL or a
/// valid C string.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_uri_parameter(
    filename: *const c_char,
    name: *const c_char,
) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_uri_parameter_inner(filename, name) })
}

/// SQLite's `sqlite3GetInt32`: parses the leading decimal or `0x` hex
/// integer the way `sqlite3_uri_boolean` does.
fn get_int32(text: &[u8]) -> Option<i32> {
    let mut index = 0usize;
    let mut negative = false;
    if text.first() == Some(&b'-') {
        negative = true;
        index += 1;
    } else if text.first() == Some(&b'+') {
        index += 1;
    } else if text.len() >= 3
        && text[0] == b'0'
        && (text[1] == b'x' || text[1] == b'X')
        && text[2].is_ascii_hexdigit()
    {
        index = 2;
        while text.get(index) == Some(&b'0') {
            index += 1;
        }
        let mut value: u32 = 0;
        let mut digits = 0usize;
        while digits < 8 {
            let Some(&byte) = text.get(index) else {
                break;
            };
            let Some(digit) = hex_digit(byte) else {
                break;
            };
            value = value * 16 + digit;
            index += 1;
            digits += 1;
        }
        let next_is_hex = text.get(index).is_some_and(|byte| byte.is_ascii_hexdigit());
        if (value & 0x8000_0000) == 0 && !next_is_hex {
            return Some(value as i32);
        }
        return None;
    }
    if !text.get(index).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    while text.get(index) == Some(&b'0') {
        index += 1;
    }
    let mut value: i64 = 0;
    let mut digits = 0usize;
    while digits < 11 {
        let Some(&byte) = text.get(index) else {
            break;
        };
        if !byte.is_ascii_digit() {
            break;
        }
        value = value * 10 + i64::from(byte - b'0');
        index += 1;
        digits += 1;
    }
    if digits > 10 {
        return None;
    }
    if value - i64::from(negative) > 2_147_483_647 {
        return None;
    }
    if negative {
        value = -value;
    }
    Some(value as i32)
}

/// SQLite's `sqlite3GetBoolean`: exact named values, or a numeric prefix.
fn get_boolean(text: &[u8], default: c_int) -> c_int {
    if text.first().is_some_and(u8::is_ascii_digit) {
        return c_int::from(get_int32(text).unwrap_or(0) != 0);
    }
    if text.eq_ignore_ascii_case(b"on")
        || text.eq_ignore_ascii_case(b"yes")
        || text.eq_ignore_ascii_case(b"true")
    {
        return 1;
    }
    if text.eq_ignore_ascii_case(b"no")
        || text.eq_ignore_ascii_case(b"off")
        || text.eq_ignore_ascii_case(b"false")
    {
        return 0;
    }
    c_int::from(default != 0)
}

fn hex_digit(byte: u8) -> Option<u32> {
    match byte {
        b'0'..=b'9' => Some(u32::from(byte - b'0')),
        b'a'..=b'f' => Some(u32::from(byte - b'a') + 10),
        b'A'..=b'F' => Some(u32::from(byte - b'A') + 10),
        _ => None,
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// SQLite's `sqlite3DecOrHexToI64`: decimal (with optional surrounding
/// whitespace and sign) or `0x` hexadecimal.
fn decode_or_hex_to_i64(text: &[u8]) -> Option<i64> {
    if text.len() >= 2 && text[0] == b'0' && (text[1] == b'x' || text[1] == b'X') {
        let mut index = 2usize;
        while text.get(index) == Some(&b'0') {
            index += 1;
        }
        let start = index;
        let mut value: u128 = 0;
        while let Some(&byte) = text.get(index) {
            let Some(digit) = hex_digit(byte) else {
                break;
            };
            value = value.wrapping_mul(16).wrapping_add(u128::from(digit));
            index += 1;
        }
        if index - start > 16 || index != text.len() {
            return None;
        }
        return Some((value as u64) as i64);
    }
    let mut index = 0usize;
    while text.get(index).is_some_and(|byte| is_space(*byte)) {
        index += 1;
    }
    let mut negative = false;
    if text.get(index) == Some(&b'-') {
        negative = true;
        index += 1;
    } else if text.get(index) == Some(&b'+') {
        index += 1;
    }
    let mut saw_digit = false;
    while text.get(index) == Some(&b'0') {
        saw_digit = true;
        index += 1;
    }
    let mut value: u128 = 0;
    let mut digits = 0usize;
    while let Some(&byte) = text.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        saw_digit = true;
        value = value * 10 + u128::from(byte - b'0');
        digits += 1;
        index += 1;
    }
    if !saw_digit || digits > 19 {
        return None;
    }
    while text.get(index).is_some_and(|byte| is_space(*byte)) {
        index += 1;
    }
    if index != text.len() {
        return None;
    }
    let limit: u128 = 1u128 << 63;
    if value > limit || (value == limit && !negative) {
        return None;
    }
    if negative {
        Some((-(value as i128)) as i64)
    } else {
        Some(value as i64)
    }
}

unsafe fn sqlite3_uri_boolean_inner(
    filename: *const c_char,
    name: *const c_char,
    default: c_int,
) -> c_int {
    if filename.is_null() || name.is_null() {
        return c_int::from(default != 0);
    }
    // SAFETY: name is a valid C string per the caller contract.
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
    // SAFETY: filename is non-NULL and valid per the caller contract.
    let Some(value) = (unsafe { lookup_uri_parameter(filename, &name) }) else {
        return c_int::from(default != 0);
    };
    get_boolean(value.as_bytes(), default)
}

/// Boolean value of a URI query parameter (`sqlite3_uri_boolean`).
///
/// Matches SQLite's `sqlite3GetBoolean`: exact case-insensitive
/// `yes`/`true`/`on` are true, `no`/`false`/`off` are false, and a value
/// beginning with a digit is parsed as an integer (true when non-zero).
/// Anything else, or an absent parameter, yields `default != 0`.
///
/// # Safety
///
/// See [`sqlite3_uri_parameter`].
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_uri_boolean(
    filename: *const c_char,
    name: *const c_char,
    default: c_int,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_uri_boolean_inner(filename, name, default) })
}

unsafe fn sqlite3_uri_int64_inner(
    filename: *const c_char,
    name: *const c_char,
    default: i64,
) -> i64 {
    if filename.is_null() || name.is_null() {
        return default;
    }
    // SAFETY: name is a valid C string per the caller contract.
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
    // SAFETY: filename is non-NULL and valid per the caller contract.
    let Some(value) = (unsafe { lookup_uri_parameter(filename, &name) }) else {
        return default;
    };
    decode_or_hex_to_i64(value.as_bytes()).unwrap_or(default)
}

/// 64-bit integer value of a URI query parameter (`sqlite3_uri_int64`).
///
/// Parses decimal integers (with optional surrounding whitespace and sign)
/// and `0x` hexadecimal integers, like SQLite's `sqlite3DecOrHexToI64`.
/// Returns `default` when the parameter is absent or is not an integer.
///
/// # Safety
///
/// See [`sqlite3_uri_parameter`].
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_uri_int64(
    filename: *const c_char,
    name: *const c_char,
    default: i64,
) -> i64 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_uri_int64_inner(filename, name, default) })
}

unsafe fn sqlite3_uri_key_inner(filename: *const c_char, n: c_int) -> *const c_char {
    if filename.is_null() || n < 0 {
        return ptr::null();
    }
    match crate::filename::object_key_ptr(filename, n as usize) {
        Some(Some(key)) => return key,
        Some(None) => return ptr::null(),
        None => {}
    }
    // SAFETY: filename is a valid C string per the caller contract.
    let filename = unsafe { std::ffi::CStr::from_ptr(filename) }.to_string_lossy();
    uri_pairs(&filename)
        .nth(n as usize)
        .map_or(ptr::null(), |(key, _)| scratch_uri_string(key))
}

/// Name of the `n`-th URI query parameter (`sqlite3_uri_key`).
///
/// `n` is zero-based; out-of-range indexes return NULL.
///
/// # Safety
///
/// `filename` must be NULL or a valid C string.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_uri_key(filename: *const c_char, n: c_int) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_uri_key_inner(filename, n) })
}

unsafe fn sqlite3_keyword_check_inner(text: *const c_char, n: c_int) -> c_int {
    if text.is_null() {
        return 0;
    }
    let bytes = if n < 0 {
        // SAFETY: text is NUL-terminated per the caller contract.
        unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes()
    } else {
        // SAFETY: text has n readable bytes per the caller contract.
        unsafe { std::slice::from_raw_parts(text.cast::<u8>(), n as usize) }
    };
    c_int::from(KEYWORDS.iter().any(|keyword| {
        keyword.len() - 1 == bytes.len() && keyword[..bytes.len()].eq_ignore_ascii_case(bytes)
    }))
}

/// Whether the `n` bytes at `text` are a SQL keyword
/// (`sqlite3_keyword_check`).
///
/// A negative `n` means NUL-terminated. Matching is ASCII case-insensitive.
///
/// # Safety
///
/// `text` must point to at least `n` readable bytes, or be NUL-terminated when
/// `n` is negative.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_keyword_check(text: *const c_char, n: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_keyword_check_inner(text, n) })
}

fn sqlite3_sleep_inner(milliseconds: c_int) -> c_int {
    let milliseconds = if milliseconds < 0 {
        0
    } else if milliseconds > 2_147_483 {
        2_147_483
    } else {
        milliseconds
    };
    if milliseconds > 0 {
        std::thread::sleep(Duration::from_millis(milliseconds as u64));
    }
    milliseconds
}

/// Suspends the calling thread for `milliseconds` (`sqlite3_sleep`).
///
/// A negative argument sleeps for zero milliseconds, and the request is
/// capped at 2147483 milliseconds like SQLite's default VFS. Returns the
/// number of milliseconds of sleep requested (0 for a non-positive delay).
#[unsafe(no_mangle)]
///
/// # Safety
///
/// Callers must uphold the inner contract.
pub extern "C" fn sqlite3_sleep(milliseconds: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || sqlite3_sleep_inner(milliseconds))
}

/// Pseudo-random state shared by all callers.
static RANDOM_STATE: AtomicU64 = AtomicU64::new(0);

fn seed_random() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    let address = (&RANDOM_STATE as *const AtomicU64) as u64;
    nanos ^ address.rotate_left(17) ^ u64::from(std::process::id())
}

fn next_random() -> u64 {
    let mut state = RANDOM_STATE.load(Ordering::Relaxed);
    loop {
        let seeded = if state == 0 { seed_random() } else { state };
        // xorshift64*
        let mut next = seeded;
        next ^= next >> 12;
        next ^= next << 25;
        next ^= next >> 27;
        next = next.wrapping_mul(0x2545_F491_4F6C_DD1D);
        match RANDOM_STATE.compare_exchange_weak(state, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return next,
            Err(current) => state = current,
        }
    }
}

unsafe fn sqlite3_randomness_inner(n: c_int, buffer: *mut c_void) {
    if buffer.is_null() || n <= 0 {
        return;
    }
    let bytes = n as usize;
    let mut written = 0;
    while written < bytes {
        let chunk = next_random().to_ne_bytes();
        let take = (bytes - written).min(chunk.len());
        // SAFETY: buffer has n writable bytes per the caller contract.
        unsafe {
            ptr::copy_nonoverlapping(chunk.as_ptr(), buffer.cast::<u8>().add(written), take);
        }
        written += take;
    }
}

/// Fills `n` bytes at `buffer` with pseudo-random data (`sqlite3_randomness`).
///
/// The generator is a seeded xorshift, not a cryptographic source.
///
/// # Safety
///
/// `buffer` must point to at least `n` writable bytes.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_randomness(n: c_int, buffer: *mut c_void) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_randomness_inner(n, buffer) })
}

/// Copies a C string into a new `sqlite3_malloc` allocation.
fn copy_c_string(text: *const c_char) -> *mut c_char {
    if text.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: text is a valid C string from the statement.
    let bytes = unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes_with_nul();
    alloc_bytes(bytes).cast::<c_char>()
}

unsafe fn sqlite3_get_table_inner(
    db: *mut sqlite3,
    sql: *const c_char,
    result: *mut *mut *mut c_char,
    rows: *mut c_int,
    columns: *mut c_int,
    errmsg: *mut *mut c_char,
) -> c_int {
    if !result.is_null() {
        // SAFETY: result is writable per the caller contract.
        unsafe { *result = ptr::null_mut() };
    }
    if !rows.is_null() {
        // SAFETY: rows is writable per the caller contract.
        unsafe { *rows = 0 };
    }
    if !columns.is_null() {
        // SAFETY: columns is writable per the caller contract.
        unsafe { *columns = 0 };
    }
    if !errmsg.is_null() {
        // SAFETY: errmsg is writable per the caller contract.
        unsafe { *errmsg = ptr::null_mut() };
    }
    if db.is_null() || sql.is_null() || result.is_null() {
        return SQLITE_MISUSE;
    }

    let mut entries: Vec<*mut c_char> = Vec::new();
    let mut column_count: c_int = -1;
    let mut row_count: c_int = 0;
    let mut cursor = sql;
    let failure = loop {
        let mut statement: *mut sqlite3_stmt = ptr::null_mut();
        let mut tail: *const c_char = ptr::null();
        // SAFETY: db is live, cursor is a C string and the outputs are local.
        let code = unsafe { sqlite3_prepare_v2(db, cursor, -1, &mut statement, &mut tail) };
        if code != SQLITE_OK {
            break code;
        }
        if statement.is_null() {
            break SQLITE_OK;
        }
        // SAFETY: statement is live.
        let mut step = unsafe { sqlite3_step(statement) };
        if column_count < 0 {
            // SAFETY: statement is live; metadata exists after the first step.
            let count = unsafe { sqlite3_column_count(statement) };
            if count > 0 {
                column_count = count;
                for index in 0..column_count {
                    // SAFETY: statement is live and index is in range.
                    let name = unsafe { sqlite3_column_name(statement, index) };
                    entries.push(copy_c_string(name));
                }
            }
        }
        while step == crate::error::SQLITE_ROW && column_count > 0 {
            row_count = row_count.saturating_add(1);
            for index in 0..column_count {
                // SAFETY: statement has a current row and index is in range.
                let kind = unsafe { sqlite3_column_type(statement, index) };
                if kind == crate::SQLITE_NULL {
                    entries.push(ptr::null_mut());
                } else {
                    // SAFETY: as above; text is valid for the current row.
                    let text = unsafe { sqlite3_column_text(statement, index) };
                    entries.push(
                        alloc_bytes(unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes_with_nul())
                            .cast(),
                    );
                }
            }
            // SAFETY: statement is live.
            step = unsafe { sqlite3_step(statement) };
        }
        if step != crate::error::SQLITE_DONE {
            // SAFETY: statement is live and finalized once.
            unsafe { sqlite3_finalize(statement) };
            break step;
        }
        // SAFETY: statement is live and finalized once.
        unsafe { sqlite3_finalize(statement) };
        if tail.is_null() {
            break SQLITE_OK;
        }
        // SAFETY: tail points into the caller's C string.
        if unsafe { *tail } == 0 {
            break SQLITE_OK;
        }
        cursor = tail;
    };

    if failure != SQLITE_OK {
        for entry in entries {
            if !entry.is_null() {
                free_raw(entry.cast());
            }
        }
        if !errmsg.is_null() {
            // SAFETY: errmsg is writable; db is live.
            unsafe { *errmsg = copy_c_string(crate::db::sqlite3_errmsg(db)) };
        }
        return failure;
    }

    let count = entries.len().max(1);
    let array = alloc_raw(count * std::mem::size_of::<*mut c_char>()).cast::<*mut c_char>();
    if array.is_null() {
        for entry in entries {
            if !entry.is_null() {
                free_raw(entry.cast());
            }
        }
        return crate::error::SQLITE_NOMEM;
    }
    // SAFETY: array has count pointer slots.
    unsafe {
        for (index, entry) in entries.into_iter().enumerate() {
            array.add(index).write(entry);
        }
    }
    // SAFETY: result is writable per the caller contract.
    unsafe { *result = array };
    if !rows.is_null() {
        // SAFETY: rows is writable.
        unsafe { *rows = row_count };
    }
    if !columns.is_null() {
        // SAFETY: columns is writable.
        unsafe { *columns = column_count.max(0) };
    }
    SQLITE_OK
}

/// Runs SQL and returns the whole result set as a flat string array
/// (`sqlite3_get_table`).
///
/// The array has `(rows + 1) * columns` entries: the column names first, then
/// the row values in text form, with NULL values as NULL pointers. Release it
/// with [`sqlite3_free_table`].
///
/// # Safety
///
/// `db` must be NULL or a live connection, `sql` must be NULL or a valid C
/// string, and each output pointer must be NULL or writable.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_get_table(
    db: *mut sqlite3,
    sql: *const c_char,
    result: *mut *mut *mut c_char,
    rows: *mut c_int,
    columns: *mut c_int,
    errmsg: *mut *mut c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_get_table_inner(db, sql, result, rows, columns, errmsg) })
}

unsafe fn sqlite3_expired_inner(_stmt: *mut sqlite3_stmt) -> c_int {
    0
}

/// Whether a statement expired (`sqlite3_expired`), a deprecated interface.
///
/// Statements never expire automatically here, so this returns 0.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_expired(_stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_expired_inner(_stmt) })
}

unsafe fn sqlite3_aggregate_count_inner(
    _context: *mut crate::value::sqlite3_context,
) -> c_int {
    0
}

/// Aggregate step count (`sqlite3_aggregate_count`), a deprecated interface.
///
/// The context does not track a step count, so this returns 0.
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_aggregate_count(
    _context: *mut crate::value::sqlite3_context,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_aggregate_count_inner(_context) })
}

fn sqlite3_global_recover_inner() -> c_int {
    SQLITE_OK
}

/// Deprecated no-op (`sqlite3_global_recover`); returns `SQLITE_OK`.
#[unsafe(no_mangle)]
///
/// # Safety
///
/// Callers must uphold the inner contract.
pub extern "C" fn sqlite3_global_recover() -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || sqlite3_global_recover_inner())
}

fn sqlite3_thread_cleanup_inner() {}

/// Deprecated no-op (`sqlite3_thread_cleanup`).
#[unsafe(no_mangle)]
///
/// # Safety
///
/// Callers must uphold the inner contract.
pub extern "C" fn sqlite3_thread_cleanup() {
    crate::ffi_catch_unwind((), || sqlite3_thread_cleanup_inner())
}

unsafe fn sqlite3_memory_alarm_inner(
    _callback: Option<unsafe extern "C" fn(*mut c_void, i64, c_int)>,
    _argument: *mut c_void,
    _milliseconds: i64,
) -> c_int {
    SQLITE_OK
}

/// Deprecated memory alarm (`sqlite3_memory_alarm`).
///
/// No alarm is ever fired; returns `SQLITE_OK`.
///
/// # Safety
///
/// The callback/argument follow SQLite's contract; neither is invoked.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_memory_alarm(
    _callback: Option<unsafe extern "C" fn(*mut c_void, i64, c_int)>,
    _argument: *mut c_void,
    _milliseconds: i64,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_memory_alarm_inner(_callback, _argument, _milliseconds) })
}

fn sqlite3_soft_heap_limit_inner(limit: c_int) {
    crate::memory::sqlite3_soft_heap_limit64(i64::from(limit));
}

/// Deprecated soft heap limit setter (`sqlite3_soft_heap_limit`).
#[unsafe(no_mangle)]
///
/// # Safety
///
/// Callers must uphold the inner contract.
pub extern "C" fn sqlite3_soft_heap_limit(limit: c_int) {
    crate::ffi_catch_unwind((), || sqlite3_soft_heap_limit_inner(limit))
}

fn sqlite3_enable_shared_cache_inner(_enabled: c_int) -> c_int {
    SQLITE_OK
}

/// Deprecated shared-cache switch (`sqlite3_enable_shared_cache`).
///
/// Shared cache is not supported; returns `SQLITE_OK`.
#[unsafe(no_mangle)]
///
/// # Safety
///
/// Callers must uphold the inner contract.
pub extern "C" fn sqlite3_enable_shared_cache(_enabled: c_int) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || sqlite3_enable_shared_cache_inner(_enabled))
}

unsafe fn sqlite3_db_release_memory_inner(_db: *mut sqlite3) -> c_int {
    SQLITE_OK
}

/// Releases per-connection memory (`sqlite3_db_release_memory`).
///
/// The engine holds no reclaimable caches, so this returns `SQLITE_OK`.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_db_release_memory(_db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_db_release_memory_inner(_db) })
}

unsafe fn sqlite3_profile_inner(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void, *const c_char, u64)>,
    argument: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: db is live per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .profile_legacy
        .take()
        .map_or(ptr::null_mut(), |(_, argument)| argument);
    if let Some(callback) = callback {
        db.profile_legacy = Some((callback, argument));
    }
    previous
}

/// Deprecated profiling callback registration (`sqlite3_profile`).
///
/// Installs the callback invoked with the SQL text and execution time in
/// nanoseconds after each statement runs. Returns the previous argument, or
/// NULL. Passing NULL removes the callback.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `argument` must stay valid while registered.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_profile(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void, *const c_char, u64)>,
    argument: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_profile_inner(db, callback, argument) })
}

unsafe fn sqlite3_trace_inner(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
    argument: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: db is live per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .trace_legacy
        .take()
        .map_or(ptr::null_mut(), |(_, argument)| argument);
    if let Some(callback) = callback {
        db.trace_legacy = Some((callback, argument));
    }
    previous
}

/// Deprecated tracing callback registration (`sqlite3_trace`).
///
/// Installs the callback invoked with the SQL text just before a statement
/// first runs. Returns the previous argument, or NULL. Passing NULL removes
/// the callback.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `argument` must stay valid while registered.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_trace(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
    argument: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_trace_inner(db, callback, argument) })
}

unsafe fn sqlite3_test_control_inner(
    _op: c_int,
    _a1: usize,
    _a2: usize,
    _a3: usize,
    _a4: usize,
) -> c_int {
    0
}

/// Test-only control interface (`sqlite3_test_control`).
///
/// The real function is variadic and only meaningful for SQLite's own test
/// suite; this shim accepts four machine words and returns 0.
///
/// # Safety
///
/// Arguments follow SQLite's test-control contract; none are interpreted.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_test_control(
    _op: c_int,
    _a1: usize,
    _a2: usize,
    _a3: usize,
    _a4: usize,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_test_control_inner(_op, _a1, _a2, _a3, _a4) })
}

unsafe fn sqlite3_free_table_inner(result: *mut *mut c_char) {
    if result.is_null() {
        return;
    }
    // SAFETY: result came from alloc_raw with count pointer slots.
    let count = allocation_size(result.cast()) / std::mem::size_of::<*mut c_char>();
    for index in 0..count {
        // SAFETY: index is within the allocation.
        let entry = unsafe { result.add(index).read() };
        if !entry.is_null() {
            free_raw(entry.cast());
        }
    }
    free_raw(result.cast());
}

/// Releases a result table from [`sqlite3_get_table`]
/// (`sqlite3_free_table`).
///
/// # Safety
///
/// `result` must be NULL or the value returned by `sqlite3_get_table`, freed
/// once.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_free_table(result: *mut *mut c_char) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_free_table_inner(result) })
}
