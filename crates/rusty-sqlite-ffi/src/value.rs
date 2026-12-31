//! `sqlite3_value` and `sqlite3_context`: the callback-side of the C ABI.
//!
//! Applications only ever see these types through function callbacks, but the
//! accessor and result setters are implemented in full so that a future
//! engine dispatch hook can drive them. Every accessor accepts a NULL handle
//! and returns SQLite's default (NULL/0) instead of dereferencing it.

use core::ffi::{c_char, c_int, c_void};
use std::{collections::HashMap, ptr, slice};

use rusty_sqlite::storage::record::Value;

use crate::{
    SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_TEXT, SQLITE_TOOBIG,
    db::sqlite3, sqlite3_destructor_type,
};

/// An opaque SQL value, the C-side `sqlite3_value`.
pub struct sqlite3_value {
    pub(crate) value: Value,
    /// Whether the value came from a bound parameter rather than SQL text.
    pub(crate) from_bind: bool,
    text_cache: Option<Vec<u8>>,
    text16_cache: Option<Vec<u8>>,
    text16le_cache: Option<Vec<u8>>,
    text16be_cache: Option<Vec<u8>>,
    blob_cache: Option<Vec<u8>>,
}

impl sqlite3_value {
    pub(crate) fn new(value: Value) -> Self {
        Self {
            value,
            from_bind: false,
            text_cache: None,
            text16_cache: None,
            text16le_cache: None,
            text16be_cache: None,
            blob_cache: None,
        }
    }

    fn text(&mut self) -> Option<&[u8]> {
        if self.text_cache.is_none() {
            self.text_cache = value_text_bytes(&self.value);
        }
        self.text_cache.as_deref()
    }

    fn text16(&mut self) -> Option<&[u8]> {
        if self.text16_cache.is_none() {
            self.text16_cache = value_text16_bytes(&self.value);
        }
        self.text16_cache.as_deref()
    }

    fn text16_endian(&mut self, big_endian: bool) -> Option<&[u8]> {
        if big_endian == native_big_endian() {
            return self.text16();
        }
        let cache = if big_endian {
            &mut self.text16be_cache
        } else {
            &mut self.text16le_cache
        };
        if cache.is_none() {
            *cache = value_text_string(&self.value).map(|text| utf16_nul(&text, big_endian));
        }
        cache.as_deref()
    }

    fn blob(&mut self) -> Option<&[u8]> {
        if self.blob_cache.is_none() {
            self.blob_cache = value_blob_bytes(&self.value);
        }
        self.blob_cache.as_deref()
    }
}

/// The platform's UTF-16 byte order: big endian on big-endian targets.
pub(crate) const fn native_big_endian() -> bool {
    cfg!(target_endian = "big")
}

/// Decodes a UTF-16 byte string into a Rust `String`.
///
/// `bytes` must have an even length. Unpaired surrogates make the result
/// `None`, matching SQLite's refusal of ill-formed text.
pub(crate) fn utf16_to_utf8(bytes: &[u8], big_endian: bool) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let units = pairs.iter().map(|pair| {
        if big_endian {
            u16::from_be_bytes(*pair)
        } else {
            u16::from_le_bytes(*pair)
        }
    });
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

/// Encodes a string as UTF-16 bytes (no terminator).
pub(crate) fn utf8_to_utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        let pair = if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        };
        out.extend_from_slice(&pair);
    }
    out
}

/// A string as NUL-terminated UTF-16 in the platform byte order.
pub(crate) fn utf16_native_nul(text: &str) -> Vec<u8> {
    utf16_nul(text, native_big_endian())
}

/// A string as NUL-terminated UTF-16 in the requested byte order.
pub(crate) fn utf16_nul(text: &str, big_endian: bool) -> Vec<u8> {
    let mut out = utf8_to_utf16(text, big_endian);
    out.extend_from_slice(&[0, 0]);
    out
}

/// The text form of a value, or `None` for SQL NULL.
fn value_text_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Integer(integer) => Some(integer.to_string()),
        Value::Real(real) => Some(format_real(*real)),
        Value::Text(text) => Some(text.clone()),
        Value::Blob(blob) => Some(String::from_utf8_lossy(blob).into_owned()),
    }
}

/// The C UTF-16 text form of a value, NUL-terminated in native byte order.
pub(crate) fn value_text16_bytes(value: &Value) -> Option<Vec<u8>> {
    value_text_string(value).map(|text| utf16_native_nul(&text))
}

/// A function-invocation context, the C-side `sqlite3_context`.
pub struct sqlite3_context {
    pub(crate) db: *mut sqlite3,
    pub(crate) user_data: *mut c_void,
    result: Value,
    error: Option<String>,
    error_code: c_int,
    subtype: u32,
    /// The registered function name, used by the `STRICT_SUBTYPE` check.
    function_name: String,
    /// Whether the function was registered with `SQLITE_RESULT_SUBTYPE`.
    result_subtype: bool,
    aux: Option<Vec<u8>>,
    /// Per-argument auxiliary data from `sqlite3_set_auxdata`, with its
    /// destructors.
    auxdata: HashMap<c_int, (*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>)>,
    pointer: Option<(*mut c_void, sqlite3_destructor_type)>,
}

impl Drop for sqlite3_context {
    fn drop(&mut self) {
        if let Some((pointer, destructor)) = self.pointer {
            // SAFETY: the destructor was registered with this pointer and is
            // called exactly once when the result is replaced or dropped.
            unsafe { crate::invoke_destructor(pointer, destructor) };
        }
        for (_, (pointer, destructor)) in self.auxdata.drain() {
            // SAFETY: the destructor was registered with this pointer.
            unsafe { crate::invoke_destructor(pointer, destructor) };
        }
    }
}

impl sqlite3_context {
    /// Creates the context for one function invocation.
    pub(crate) fn new(
        db: *mut crate::db::sqlite3,
        user_data: *mut c_void,
        function_name: &str,
        result_subtype: bool,
    ) -> Self {
        Self {
            db,
            user_data,
            result: Value::Null,
            error: None,
            error_code: 0,
            subtype: 0,
            function_name: function_name.to_owned(),
            result_subtype,
            aux: None,
            auxdata: std::collections::HashMap::new(),
            pointer: None,
        }
    }

    /// Returns what the callback produced: its value, or its error.
    pub(crate) fn take_result(&mut self) -> rusty_sqlite::error::Result<Value> {
        if let Some(error) = self.error.take() {
            return Err(rusty_sqlite::Error::Message(error));
        }
        if self.error_code != 0 {
            return Err(rusty_sqlite::Error::Callback(self.error_code));
        }
        Ok(std::mem::replace(&mut self.result, Value::Null))
    }
}

/// The C text representation of a value, NUL-terminated.
pub(crate) fn value_text_bytes(value: &Value) -> Option<Vec<u8>> {
    let mut bytes = match value {
        Value::Null => return None,
        Value::Integer(integer) => integer.to_string().into_bytes(),
        Value::Real(real) => format_real(*real).into_bytes(),
        Value::Text(text) => text.as_bytes().to_vec(),
        Value::Blob(blob) => blob.clone(),
    };
    bytes.push(0);
    Some(bytes)
}

/// The C blob representation of a value, NUL-terminated.
///
/// SQLite converts non-BLOB values to text first, so integers and reals
/// produce their text form and TEXT keeps its bytes.
pub(crate) fn value_blob_bytes(value: &Value) -> Option<Vec<u8>> {
    value_text_bytes(value)
}

/// Renders a REAL the way SQLite's text conversions do (shortest round-trip,
/// with `.0` kept for integral values).
pub(crate) fn format_real(real: f64) -> String {
    if real.is_nan() {
        return "NULL".to_owned();
    }
    if real.is_infinite() {
        return if real.is_sign_negative() {
            "-Inf".to_owned()
        } else {
            "Inf".to_owned()
        };
    }
    if real.fract() == 0.0 && real.abs() < 1e15 {
        format!("{real:.1}")
    } else {
        format!("{real}")
    }
}

/// SQLite's numeric coercion of a value to a 64-bit integer.
pub(crate) fn value_to_i64(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::Integer(integer) => *integer,
        Value::Real(real) => *real as i64,
        Value::Text(text) => parse_prefix_i64(text),
        Value::Blob(blob) => parse_prefix_i64(&String::from_utf8_lossy(blob)),
    }
}

fn parse_prefix_i64(text: &str) -> i64 {
    let text = text.trim_start();
    if let Ok(value) = text.parse::<i64>() {
        return value;
    }
    if let Ok(value) = text.parse::<f64>() {
        return value as i64;
    }
    0
}

/// SQLite's numeric coercion of a value to a double.
pub(crate) fn value_to_f64(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Integer(integer) => *integer as f64,
        Value::Real(real) => *real,
        Value::Text(text) => text.trim_start().parse::<f64>().unwrap_or(0.0),
        Value::Blob(blob) => String::from_utf8_lossy(blob)
            .trim_start()
            .parse::<f64>()
            .unwrap_or(0.0),
    }
}

/// Storage class of a value as a `SQLITE_*` constant.
fn storage_class(value: &Value) -> c_int {
    match value {
        Value::Null => SQLITE_NULL,
        Value::Integer(_) => SQLITE_INTEGER,
        Value::Real(_) => SQLITE_FLOAT,
        Value::Text(_) => SQLITE_TEXT,
        Value::Blob(_) => SQLITE_BLOB,
    }
}

unsafe fn sqlite3_value_type_inner(value: *mut sqlite3_value) -> c_int {

    if value.is_null() {
        return SQLITE_NULL;
    }
    // SAFETY: value is a live handle per the caller contract.
    storage_class(&unsafe { &*value }.value)
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_type(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_type_inner(value) })
}

unsafe fn sqlite3_value_numeric_type_inner(value: *mut sqlite3_value) -> c_int {

    if value.is_null() {
        return SQLITE_NULL;
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    value.value = value
        .value
        .apply_affinity(rusty_sqlite::storage::record::Affinity::Numeric);
    value.text_cache = None;
    value.text16_cache = None;
    value.text16le_cache = None;
    value.text16be_cache = None;
    value.blob_cache = None;
    storage_class(&value.value)
}

/// The numeric storage class after applying NUMERIC affinity
/// (`sqlite3_value_numeric_type`).
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_numeric_type(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_numeric_type_inner(value) })
}

unsafe fn sqlite3_value_int_inner(value: *mut sqlite3_value) -> c_int {

    // SAFETY: forwarded contract; value_int64 checks NULL.
    unsafe { sqlite3_value_int64(value) as c_int }
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_int(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_int_inner(value) })
}

unsafe fn sqlite3_value_int64_inner(value: *mut sqlite3_value) -> i64 {

    if value.is_null() {
        return 0;
    }
    // SAFETY: value is a live handle per the caller contract.
    value_to_i64(&unsafe { &*value }.value)
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_int64(value: *mut sqlite3_value) -> i64 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_int64_inner(value) })
}

unsafe fn sqlite3_value_double_inner(value: *mut sqlite3_value) -> f64 {

    if value.is_null() {
        return 0.0;
    }
    // SAFETY: value is a live handle per the caller contract.
    value_to_f64(&unsafe { &*value }.value)
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_double(value: *mut sqlite3_value) -> f64 {
    crate::ffi_catch_unwind(0.0, || unsafe { sqlite3_value_double_inner(value) })
}

unsafe fn sqlite3_value_text_inner(value: *mut sqlite3_value) -> *const c_char {

    if value.is_null() {
        return ptr::null();
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    value
        .text()
        .map_or(ptr::null(), |bytes| bytes.as_ptr().cast::<c_char>())
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_text(value: *mut sqlite3_value) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_value_text_inner(value) })
}

unsafe fn sqlite3_value_text16_inner(value: *mut sqlite3_value) -> *const c_void {

    if value.is_null() {
        return ptr::null();
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    value
        .text16()
        .map_or(ptr::null(), |bytes| bytes.as_ptr().cast::<c_void>())
}

/// UTF-16 text form of a value in the platform byte order
/// (`sqlite3_value_text16`).
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_text16(value: *mut sqlite3_value) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_value_text16_inner(value) })
}

unsafe fn sqlite3_value_text16le_inner(value: *mut sqlite3_value) -> *const c_void {

    if value.is_null() {
        return ptr::null();
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    value
        .text16_endian(false)
        .map_or(ptr::null(), |bytes| bytes.as_ptr().cast::<c_void>())
}

/// UTF-16LE text form of a value (`sqlite3_value_text16le`).
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_text16le(value: *mut sqlite3_value) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_value_text16le_inner(value) })
}

unsafe fn sqlite3_value_text16be_inner(value: *mut sqlite3_value) -> *const c_void {

    if value.is_null() {
        return ptr::null();
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    value
        .text16_endian(true)
        .map_or(ptr::null(), |bytes| bytes.as_ptr().cast::<c_void>())
}

/// UTF-16BE text form of a value (`sqlite3_value_text16be`).
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_text16be(value: *mut sqlite3_value) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_value_text16be_inner(value) })
}

unsafe fn sqlite3_value_bytes16_inner(value: *mut sqlite3_value) -> c_int {

    if value.is_null() {
        return 0;
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    let length = value
        .text16()
        .map_or(0, |bytes| bytes.len().saturating_sub(2));
    c_int::try_from(length).unwrap_or(c_int::MAX)
}

/// Size in bytes of the UTF-16 text form of a value, excluding the
/// terminator (`sqlite3_value_bytes16`).
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_bytes16(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_bytes16_inner(value) })
}

unsafe fn sqlite3_value_blob_inner(value: *mut sqlite3_value) -> *const c_void {

    if value.is_null() {
        return ptr::null();
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    value
        .blob()
        .map_or(ptr::null(), |bytes| bytes.as_ptr().cast::<c_void>())
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_blob(value: *mut sqlite3_value) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_value_blob_inner(value) })
}

unsafe fn sqlite3_value_bytes_inner(value: *mut sqlite3_value) -> c_int {

    if value.is_null() {
        return 0;
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &mut *value };
    let length = value
        .text()
        .map_or(0, |bytes| bytes.len().saturating_sub(1));
    c_int::try_from(length).unwrap_or(c_int::MAX)
}

/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_bytes(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_bytes_inner(value) })
}

unsafe fn sqlite3_value_pointer_inner(
    value: *mut sqlite3_value,
    _type_name: *const c_char,
) -> *mut c_void {

    let _ = value;
    ptr::null_mut()
}

/// Pointer payload of a value (`sqlite3_value_pointer`).
///
/// Pointer values are not representable in this ABI yet, so this always
/// returns NULL.
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`; `type_name` must be NULL or
/// a valid NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_pointer(
    value: *mut sqlite3_value,
    _type_name: *const c_char,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_value_pointer_inner(value, _type_name) })
}

unsafe fn sqlite3_value_subtype_inner(value: *mut sqlite3_value) -> u32 {

    let _ = value;
    0
}

/// Subtype of a value (`sqlite3_value_subtype`); always 0 here.
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_subtype(value: *mut sqlite3_value) -> u32 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_subtype_inner(value) })
}

unsafe fn sqlite3_value_encoding_inner(value: *mut sqlite3_value) -> c_int {

    let _ = value;
    crate::SQLITE_UTF8
}

/// Text encoding of a value (`sqlite3_value_encoding`).
///
/// Values are stored as UTF-8 here, so this always returns `SQLITE_UTF8`.
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_encoding(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_encoding_inner(value) })
}

unsafe fn sqlite3_value_frombind_inner(value: *mut sqlite3_value) -> c_int {

    if value.is_null() {
        return 0;
    }
    // SAFETY: value is live per the caller contract.
    c_int::from(unsafe { &*value }.from_bind)
}

/// Whether a value came from a bound parameter (`sqlite3_value_frombind`).
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_frombind(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_frombind_inner(value) })
}

unsafe fn sqlite3_value_nochange_inner(value: *mut sqlite3_value) -> c_int {

    let _ = value;
    0
}

/// Whether a value is unchanged in an UPDATE of a virtual table
/// (`sqlite3_value_nochange`).
///
/// Virtual tables are not supported, so this is always 0.
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_nochange(value: *mut sqlite3_value) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_value_nochange_inner(value) })
}

unsafe fn sqlite3_value_dup_inner(value: *const sqlite3_value) -> *mut sqlite3_value {

    if value.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &*value };
    let mut copy = sqlite3_value::new(value.value.clone());
    copy.from_bind = value.from_bind;
    Box::into_raw(Box::new(copy))
}

/// Duplicates a value (`sqlite3_value_dup`).
///
/// The result is owned by the caller and must be freed with
/// [`sqlite3_value_free`].
///
/// # Safety
///
/// `value` must be NULL or a live `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_dup(value: *const sqlite3_value) -> *mut sqlite3_value {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_value_dup_inner(value) })
}

unsafe fn sqlite3_value_free_inner(value: *mut sqlite3_value) {

    if value.is_null() {
        return;
    }
    // SAFETY: value came from Box::into_raw in sqlite3_value_dup.
    drop(unsafe { Box::from_raw(value) });
}

/// Frees a copy made by [`sqlite3_value_dup`] (`sqlite3_value_free`).
///
/// # Safety
///
/// `value` must be NULL or a pointer returned by `sqlite3_value_dup` that has
/// not been freed yet.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_free(value: *mut sqlite3_value) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_value_free_inner(value) })
}

unsafe fn sqlite3_result_null_inner(context: *mut sqlite3_context) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.result = Value::Null;
    }
}

/// Replaces the context's result with SQL NULL (`sqlite3_result_null`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_null(context: *mut sqlite3_context) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_null_inner(context) })
}

unsafe fn sqlite3_result_int_inner(context: *mut sqlite3_context, value: c_int) {

    // SAFETY: context is NULL or valid; result_int64 checks NULL.
    unsafe { sqlite3_result_int64(context, i64::from(value)) };
}

/// Sets an integer result (`sqlite3_result_int`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_int(context: *mut sqlite3_context, value: c_int) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_int_inner(context, value) })
}

unsafe fn sqlite3_result_int64_inner(context: *mut sqlite3_context, value: i64) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.result = Value::Integer(value);
    }
}

/// Sets a 64-bit integer result (`sqlite3_result_int64`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_int64(context: *mut sqlite3_context, value: i64) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_int64_inner(context, value) })
}

unsafe fn sqlite3_result_double_inner(context: *mut sqlite3_context, value: f64) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.result = Value::Real(value);
    }
}

/// Sets a double result (`sqlite3_result_double`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_double(context: *mut sqlite3_context, value: f64) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_double_inner(context, value) })
}

unsafe fn sqlite3_result_text_inner(
    context: *mut sqlite3_context,
    text: *const c_char,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        // SAFETY: SQLite's contract requires the destructor to run even on
        // failure; the sentinel and NULL pointer are excluded by the helper.
        unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
        return;
    };
    if text.is_null() {
        context.result = Value::Null;
        return;
    }
    // SAFETY: text points to readable bytes per the caller contract.
    let bytes = unsafe {
        if n < 0 {
            std::ffi::CStr::from_ptr(text).to_bytes()
        } else {
            slice::from_raw_parts(text.cast::<u8>(), n as usize)
        }
    };
    context.result = Value::Text(String::from_utf8_lossy(bytes).into_owned());
    // SAFETY: the bytes were copied; the destructor runs once now that SQLite
    // is done with the original buffer.
    unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
}

/// Sets a text result (`sqlite3_result_text`).
///
/// The bytes are copied, then a custom `destructor` is invoked because SQLite
/// is done with the buffer. `SQLITE_STATIC` and `SQLITE_TRANSIENT` are never
/// invoked. Non-UTF-8 input is stored lossily because the engine's text is a
/// Rust `String`.
///
/// # Safety
///
/// `context` must be NULL or live; `text` must be NULL or point to at least
/// `n` readable bytes (or a NUL-terminated string when `n` is negative).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text(
    context: *mut sqlite3_context,
    text: *const c_char,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_text_inner(context, text, n, destructor) })
}

/// Reads a UTF-16 argument: `n` bytes, or up to the first NUL unit when
/// negative.
///
/// # Safety
///
/// `text` must point to the readable bytes described by `n`.
unsafe fn utf16_arg<'a>(text: *const c_void, n: c_int) -> &'a [u8] {
    // SAFETY: guaranteed by the caller.
    unsafe {
        if n < 0 {
            // Count code units and enforce the shared cap so a missing NUL
            // terminator cannot read past it; on overflow the scan stops and
            // returns the bounded prefix instead of failing (this helper has
            // no error channel).
            let mut units = 0usize;
            while crate::utf16_scan_within_limit(units, crate::MAX_UTF16_UNITS) {
                let length = units * 2;
                let unit = slice::from_raw_parts(text.cast::<u8>().add(length), 2);
                if unit[0] == 0 && unit[1] == 0 {
                    break;
                }
                units += 1;
            }
            slice::from_raw_parts(text.cast::<u8>(), units * 2)
        } else {
            slice::from_raw_parts(text.cast::<u8>(), n as usize)
        }
    }
}

/// Shared body of the `sqlite3_result_text16*` family.
///
/// # Safety
///
/// `context` must be NULL or live and `text` must be NULL or readable.
unsafe fn result_text16(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    big_endian: bool,
    destructor: sqlite3_destructor_type,
) {
    let Some(context) = (unsafe { context_mut(context) }) else {
        // SAFETY: the destructor must still run on failure.
        unsafe { crate::invoke_destructor(text.cast_mut(), destructor) };
        return;
    };
    if text.is_null() {
        context.result = Value::Null;
        return;
    }
    // SAFETY: text is readable per the caller contract.
    let bytes = unsafe { utf16_arg(text, n) };
    match utf16_to_utf8(bytes, big_endian) {
        Some(text) => context.result = Value::Text(text),
        None => context.error = Some("result text is not valid UTF-16".to_owned()),
    }
    // SAFETY: the UTF-16 bytes were consumed; SQLite is done with the buffer.
    unsafe { crate::invoke_destructor(text.cast_mut(), destructor) };
}

unsafe fn sqlite3_result_text16_inner(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {

    // SAFETY: forwarded contract from the caller.
    unsafe { result_text16(context, text, n, native_big_endian(), destructor) };
}

/// Sets a UTF-16 text result in the platform byte order
/// (`sqlite3_result_text16`).
///
/// # Safety
///
/// `context` must be NULL or live; `text` must be NULL or point to at least
/// `n` readable bytes (or a NUL-terminated UTF-16 string when `n` is negative).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text16(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_text16_inner(context, text, n, destructor) })
}

unsafe fn sqlite3_result_text16le_inner(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {

    // SAFETY: forwarded contract from the caller.
    unsafe { result_text16(context, text, n, false, destructor) };
}

/// Sets a UTF-16LE text result (`sqlite3_result_text16le`).
///
/// # Safety
///
/// See [`sqlite3_result_text16`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text16le(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_text16le_inner(context, text, n, destructor) })
}

unsafe fn sqlite3_result_text16be_inner(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {

    // SAFETY: forwarded contract from the caller.
    unsafe { result_text16(context, text, n, true, destructor) };
}

/// Sets a UTF-16BE text result (`sqlite3_result_text16be`).
///
/// # Safety
///
/// See [`sqlite3_result_text16`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text16be(
    context: *mut sqlite3_context,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_text16be_inner(context, text, n, destructor) })
}

unsafe fn sqlite3_result_blob_inner(
    context: *mut sqlite3_context,
    blob: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        // SAFETY: the destructor must still run on failure.
        unsafe { crate::invoke_destructor(blob.cast_mut(), destructor) };
        return;
    };
    if blob.is_null() {
        context.result = Value::Null;
        return;
    }
    // SAFETY: blob points to readable bytes per the caller contract.
    let bytes = unsafe { slice::from_raw_parts(blob.cast::<u8>(), n.max(0) as usize) };
    context.result = Value::Blob(bytes.to_vec());
    // SAFETY: the bytes were copied; SQLite is done with the original buffer.
    unsafe { crate::invoke_destructor(blob.cast_mut(), destructor) };
}

/// Sets a blob result (`sqlite3_result_blob`).
///
/// The bytes are copied, then a custom `destructor` is invoked. `SQLITE_STATIC`
/// and `SQLITE_TRANSIENT` are never invoked.
///
/// # Safety
///
/// `context` must be NULL or live; `blob` must be NULL or point to at least
/// `n` readable bytes.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_blob(
    context: *mut sqlite3_context,
    blob: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_blob_inner(context, blob, n, destructor) })
}

unsafe fn sqlite3_result_text64_inner(
    context: *mut sqlite3_context,
    text: *const c_char,
    n: u64,
    destructor: sqlite3_destructor_type,
    encoding: u8,
) {

    if encoding == crate::SQLITE_UTF8 as u8 {
        let Ok(n) = c_int::try_from(n) else {
            // SAFETY: context is NULL or live.
            unsafe { sqlite3_result_error_toobig(context) };
            // SAFETY: the oversized buffer was not copied; run its destructor.
            unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
            return;
        };
        // SAFETY: forwarded contract from the caller.
        unsafe { sqlite3_result_text(context, text, n, destructor) };
        return;
    }
    let Ok(n) = c_int::try_from(n) else {
        // SAFETY: context is NULL or live.
        unsafe { sqlite3_result_error_toobig(context) };
        // SAFETY: the oversized buffer was not copied; run its destructor.
        unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
        return;
    };
    match encoding as c_int {
        crate::SQLITE_UTF16LE => {
            // SAFETY: forwarded contract from the caller.
            unsafe { sqlite3_result_text16le(context, text.cast(), n, destructor) };
        }
        crate::SQLITE_UTF16BE => {
            // SAFETY: forwarded contract from the caller.
            unsafe { sqlite3_result_text16be(context, text.cast(), n, destructor) };
        }
        crate::SQLITE_UTF16 => {
            // SAFETY: forwarded contract from the caller.
            unsafe { sqlite3_result_text16(context, text.cast(), n, destructor) };
        }
        _ => {
            // SAFETY: context is NULL or live.
            unsafe {
                sqlite3_result_error(context, c"unsupported text encoding".as_ptr(), -1);
            }
            // SAFETY: the input was not consumed by a result setter; run its
            // destructor.
            unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
        }
    }
}

/// Sets a text result with an explicit encoding (`sqlite3_result_text64`).
///
/// UTF-8 is stored directly; UTF-16 (little endian, big endian or native) is
/// converted to UTF-8 first, as the engine stores text as UTF-8.
///
/// # Safety
///
/// See [`sqlite3_result_text`]; `n` is the byte count.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text64(
    context: *mut sqlite3_context,
    text: *const c_char,
    n: u64,
    destructor: sqlite3_destructor_type,
    encoding: u8,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_text64_inner(context, text, n, destructor, encoding) })
}

unsafe fn sqlite3_result_blob64_inner(
    context: *mut sqlite3_context,
    blob: *const c_void,
    n: u64,
    destructor: sqlite3_destructor_type,
) {

    let Ok(n) = c_int::try_from(n) else {
        // SAFETY: context is NULL or live.
        unsafe { sqlite3_result_error_toobig(context) };
        // SAFETY: the oversized buffer was not copied; run its destructor.
        unsafe { crate::invoke_destructor(blob.cast_mut(), destructor) };
        return;
    };
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_result_blob(context, blob, n, destructor) };
}

/// Sets a blob result with a 64-bit length (`sqlite3_result_blob64`).
///
/// # Safety
///
/// See [`sqlite3_result_blob`]; `n` is the byte count.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_blob64(
    context: *mut sqlite3_context,
    blob: *const c_void,
    n: u64,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_blob64_inner(context, blob, n, destructor) })
}

unsafe fn sqlite3_result_zeroblob_inner(context: *mut sqlite3_context, n: c_int) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.result = Value::Blob(vec![0; n.max(0) as usize]);
    }
}

/// Sets a zero-filled blob result (`sqlite3_result_zeroblob`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_zeroblob(context: *mut sqlite3_context, n: c_int) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_zeroblob_inner(context, n) })
}

unsafe fn sqlite3_result_zeroblob64_inner(context: *mut sqlite3_context, n: u64) {

    let Ok(n) = c_int::try_from(n) else {
        // SAFETY: context is NULL or live.
        unsafe { sqlite3_result_error_toobig(context) };
        return;
    };
    // SAFETY: forwarded contract.
    unsafe { sqlite3_result_zeroblob(context, n) };
}

/// Sets a zero-filled blob result with a 64-bit length
/// (`sqlite3_result_zeroblob64`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_zeroblob64(context: *mut sqlite3_context, n: u64) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_zeroblob64_inner(context, n) })
}

unsafe fn sqlite3_result_value_inner(
    context: *mut sqlite3_context,
    value: *mut sqlite3_value,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return;
    };
    if value.is_null() {
        context.result = Value::Null;
        return;
    }
    // SAFETY: value is a live handle per the caller contract.
    context.result = unsafe { &*value }.value.clone();
}

/// Copies another value into the result (`sqlite3_result_value`).
///
/// # Safety
///
/// `context` must be NULL or live; `value` must be NULL or a live
/// `sqlite3_value`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_value(
    context: *mut sqlite3_context,
    value: *mut sqlite3_value,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_value_inner(context, value) })
}

unsafe fn sqlite3_result_error_inner(
    context: *mut sqlite3_context,
    message: *const c_char,
    n: c_int,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return;
    };
    if message.is_null() {
        context.error = Some(String::new());
        return;
    }
    // SAFETY: message points to readable bytes per the caller contract.
    let bytes = unsafe {
        if n < 0 {
            std::ffi::CStr::from_ptr(message).to_bytes()
        } else {
            slice::from_raw_parts(message.cast::<u8>(), n as usize)
        }
    };
    context.error = Some(String::from_utf8_lossy(bytes).into_owned());
    context.result = Value::Null;
}

/// Sets an error result with a message (`sqlite3_result_error`).
///
/// # Safety
///
/// `context` must be NULL or live; `message` must be NULL or point to at
/// least `n` readable bytes (or a NUL-terminated string when `n` is negative).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error(
    context: *mut sqlite3_context,
    message: *const c_char,
    n: c_int,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_error_inner(context, message, n) })
}

unsafe fn sqlite3_result_error16_inner(
    context: *mut sqlite3_context,
    message: *const c_void,
    n: c_int,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return;
    };
    if message.is_null() {
        context.error = Some(String::new());
        return;
    }
    // SAFETY: message points to readable bytes per the caller contract.
    let bytes = unsafe { utf16_arg(message, n) };
    let text = utf16_to_utf8(bytes, native_big_endian()).unwrap_or_default();
    context.error = Some(text);
    context.result = Value::Null;
}

/// Sets an error result from UTF-16 text (`sqlite3_result_error16`).
///
/// # Safety
///
/// `context` must be NULL or live and `message` must be NULL or point to at
/// least `n` readable bytes (or a NUL-terminated UTF-16 string when `n` is
/// negative).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error16(
    context: *mut sqlite3_context,
    message: *const c_void,
    n: c_int,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_error16_inner(context, message, n) })
}

unsafe fn sqlite3_result_str_inner(
    context: *mut sqlite3_context,
    string: *mut crate::str::sqlite3_str,
    flags: c_int,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        if !string.is_null() && flags == 2 {
            // SAFETY: the handle came from Box::into_raw and SQLITE_FINISH
            // transfers ownership here even when the context is NULL.
            drop(unsafe { Box::from_raw(string) });
        }
        return;
    };
    if string.is_null() {
        context.result = Value::Null;
        return;
    }
    // SAFETY: string is live per the caller contract.
    let string_ref = unsafe { &mut *string };
    if string_ref.errcode() != crate::error::SQLITE_OK {
        let code = string_ref.errcode();
        context.error = Some("string too large or out of memory".to_owned());
        context.error_code = code;
        context.result = Value::Null;
    } else {
        let bytes = string_ref.bytes().to_vec();
        context.result = Value::Text(String::from_utf8_lossy(&bytes).into_owned());
    }
    match flags {
        1 => string_ref.reset(),
        2 => {
            // SAFETY: the handle is freed exactly once by SQLITE_FINISH.
            drop(unsafe { Box::from_raw(string) });
        }
        _ => {}
    }
}

/// Sets a result from a dynamic string (`sqlite3_result_str`).
///
/// `flags` is `SQLITE_COPY` (0, the string is left intact), `SQLITE_XFER`
/// (1, the string is reset to empty) or `SQLITE_FINISH` (2, the string is
/// freed). A string that recorded an error reports it as the result error.
///
/// # Safety
///
/// `context` must be NULL or live and `string` must be NULL or a live
/// `sqlite3_str`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_str(
    context: *mut sqlite3_context,
    string: *mut crate::str::sqlite3_str,
    flags: c_int,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_str_inner(context, string, flags) })
}

unsafe fn sqlite3_result_error_code_inner(context: *mut sqlite3_context, code: c_int) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.error_code = code;
    }
}

/// Overrides the result code of an error result (`sqlite3_result_error_code`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error_code(context: *mut sqlite3_context, code: c_int) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_error_code_inner(context, code) })
}

unsafe fn sqlite3_result_error_nomem_inner(context: *mut sqlite3_context) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.error_code = crate::SQLITE_NOMEM;
    }
}

/// Reports an out-of-memory error (`sqlite3_result_error_nomem`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error_nomem(context: *mut sqlite3_context) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_error_nomem_inner(context) })
}

unsafe fn sqlite3_result_error_toobig_inner(context: *mut sqlite3_context) {

    if let Some(context) = unsafe { context_mut(context) } {
        context.error_code = SQLITE_TOOBIG;
    }
}

/// Reports a too-large result error (`sqlite3_result_error_toobig`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error_toobig(context: *mut sqlite3_context) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_error_toobig_inner(context) })
}

unsafe fn sqlite3_result_subtype_inner(context: *mut sqlite3_context, subtype: u32) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return;
    };
    if !context.result_subtype {
        context.error = Some(format!(
            "misuse of sqlite3_result_subtype() by {}()",
            context.function_name
        ));
        context.result = Value::Null;
        return;
    }
    context.subtype = subtype & 0xff;
}

/// Sets the result subtype (`sqlite3_result_subtype`).
///
/// With the `STRICT_SUBTYPE` compile option active, calling this from a
/// function registered without `SQLITE_RESULT_SUBTYPE` records the same
/// "misuse" error as SQLite instead of setting a subtype.
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_subtype(context: *mut sqlite3_context, subtype: u32) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_subtype_inner(context, subtype) })
}

unsafe fn sqlite3_result_pointer_inner(
    context: *mut sqlite3_context,
    pointer: *mut c_void,
    _type_name: *const c_char,
    destructor: sqlite3_destructor_type,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return;
    };
    if let Some((old, old_destructor)) = context.pointer.take() {
        // SAFETY: the old pointer was paired with this destructor.
        unsafe { crate::invoke_destructor(old, old_destructor) };
    }
    context.pointer = Some((pointer, destructor));
    context.result = Value::Null;
}

/// Sets a pointer result (`sqlite3_result_pointer`).
///
/// The destructor runs when the result is replaced or the context is dropped.
///
/// # Safety
///
/// `context` must be NULL or live; `pointer` must be NULL or valid for
/// `destructor`, and `type_name` must be NULL or a valid C string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_pointer(
    context: *mut sqlite3_context,
    pointer: *mut c_void,
    _type_name: *const c_char,
    destructor: sqlite3_destructor_type,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_result_pointer_inner(context, pointer, _type_name, destructor) })
}

unsafe fn sqlite3_aggregate_context_inner(
    context: *mut sqlite3_context,
    n_bytes: c_int,
) -> *mut c_void {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return ptr::null_mut();
    };
    if n_bytes <= 0 {
        return context
            .aux
            .as_mut()
            .map_or(ptr::null_mut(), |buffer| buffer.as_mut_ptr().cast());
    }
    let buffer = context.aux.get_or_insert_with(|| vec![0; n_bytes as usize]);
    buffer.as_mut_ptr().cast()
}

/// Aggregate state storage (`sqlite3_aggregate_context`).
///
/// Allocates `n_bytes` of zeroed state on first use and returns the same
/// buffer on later calls. `n_bytes == 0` only queries the existing buffer.
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_aggregate_context(
    context: *mut sqlite3_context,
    n_bytes: c_int,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_aggregate_context_inner(context, n_bytes) })
}

unsafe fn sqlite3_get_auxdata_inner(
    context: *mut sqlite3_context,
    n: c_int,
) -> *mut c_void {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return ptr::null_mut();
    };
    context
        .auxdata
        .get(&n)
        .map_or(ptr::null_mut(), |(pointer, _)| *pointer)
}

/// Auxiliary data held for argument `n` (`sqlite3_get_auxdata`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_auxdata(
    context: *mut sqlite3_context,
    n: c_int,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_get_auxdata_inner(context, n) })
}

unsafe fn sqlite3_set_auxdata_inner(
    context: *mut sqlite3_context,
    n: c_int,
    data: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) {

    let Some(context) = (unsafe { context_mut(context) }) else {
        return;
    };
    let previous = if data.is_null() {
        context.auxdata.remove(&n)
    } else {
        context.auxdata.insert(n, (data, destructor))
    };
    if let Some((pointer, Some(destructor))) = previous
        && !pointer.is_null()
    {
        // SAFETY: the destructor was registered with this pointer.
        unsafe { destructor(pointer) };
    }
}

/// Stores auxiliary data for argument `n` (`sqlite3_set_auxdata`).
///
/// A NULL `data` removes the entry. Replacing or removing an entry calls its
/// destructor; remaining entries are destroyed when the invocation ends.
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`, and `data`/`destructor`
/// follow SQLite's contract (the destructor runs once).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_auxdata(
    context: *mut sqlite3_context,
    n: c_int,
    data: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_set_auxdata_inner(context, n, data, destructor) })
}

unsafe fn sqlite3_user_data_inner(context: *mut sqlite3_context) -> *mut c_void {

    match unsafe { context_mut(context) } {
        Some(context) => context.user_data,
        None => ptr::null_mut(),
    }
}

/// Application data registered with the function (`sqlite3_user_data`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_user_data(context: *mut sqlite3_context) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_user_data_inner(context) })
}

unsafe fn sqlite3_context_db_handle_inner(context: *mut sqlite3_context) -> *mut sqlite3 {

    match unsafe { context_mut(context) } {
        Some(context) => context.db,
        None => ptr::null_mut(),
    }
}

/// The connection a context belongs to (`sqlite3_context_db_handle`).
///
/// # Safety
///
/// `context` must be NULL or a live `sqlite3_context`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_context_db_handle(context: *mut sqlite3_context) -> *mut sqlite3 {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_context_db_handle_inner(context) })
}

/// Looks up a mutable context, or `None` for NULL.
///
/// # Safety
///
/// `context` must be NULL or a valid pointer to a live `sqlite3_context`.
unsafe fn context_mut<'a>(context: *mut sqlite3_context) -> Option<&'a mut sqlite3_context> {
    if context.is_null() {
        None
    } else {
        // SAFETY: non-null and valid per the caller contract.
        Some(unsafe { &mut *context })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> sqlite3_context {
        sqlite3_context {
            db: ptr::null_mut(),
            user_data: ptr::null_mut(),
            result: Value::Null,
            error: None,
            error_code: 0,
            subtype: 0,
            function_name: String::new(),
            result_subtype: false,
            aux: None,
            auxdata: HashMap::new(),
            pointer: None,
        }
    }

    static AUX_DROPS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    unsafe extern "C" fn aux_destructor(_pointer: *mut c_void) {
        AUX_DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn auxdata_is_stored_and_destroyed() {
        let mut context = context();
        let payload = 5usize as *mut c_void;
        // SAFETY: context is a live stack context and the destructor pairs
        // with the pointer.
        unsafe {
            assert!(sqlite3_get_auxdata(&mut context, 1).is_null());
            sqlite3_set_auxdata(&mut context, 1, payload, Some(aux_destructor));
            assert_eq!(sqlite3_get_auxdata(&mut context, 1), payload);
            sqlite3_set_auxdata(&mut context, 1, ptr::null_mut(), None);
        }
        assert_eq!(AUX_DROPS.load(std::sync::atomic::Ordering::SeqCst), 1);
        // SAFETY: as above; the entry is destroyed when the context drops.
        unsafe { sqlite3_set_auxdata(&mut context, 2, payload, Some(aux_destructor)) };
        drop(context);
        assert_eq!(AUX_DROPS.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn result_str_copies_the_builder() {
        let mut context = context();
        // SAFETY: the builder is live and the context is a stack value.
        unsafe {
            let builder = crate::str::sqlite3_str_new(ptr::null_mut());
            crate::str::sqlite3_str_appendall(builder, c"hi".as_ptr());
            sqlite3_result_str(&mut context, builder, 0);
            assert_eq!(context.result, Value::Text("hi".to_owned()));
            crate::str::sqlite3_str_free(builder);
        }
    }

    #[test]
    fn value_accessors_convert_like_sqlite() {
        let mut value = sqlite3_value::new(Value::Integer(42));
        // SAFETY: value is a live stack value.
        unsafe {
            assert_eq!(sqlite3_value_type(&mut value), SQLITE_INTEGER);
            assert_eq!(sqlite3_value_int64(&mut value), 42);
            assert_eq!(sqlite3_value_double(&mut value), 42.0);
            let text = sqlite3_value_text(&mut value);
            assert_eq!(std::ffi::CStr::from_ptr(text.cast()).to_bytes(), b"42");
            assert_eq!(sqlite3_value_bytes(&mut value), 2);
        }
    }

    #[test]
    fn value_blob_converts_text_and_numbers() {
        let mut value = sqlite3_value::new(Value::Text("hi".to_owned()));
        // SAFETY: value is a live stack value.
        unsafe {
            assert_eq!(sqlite3_value_type(&mut value), SQLITE_TEXT);
            let blob = sqlite3_value_blob(&mut value);
            assert_eq!(slice::from_raw_parts(blob.cast::<u8>(), 2), b"hi");
        }
    }

    #[test]
    fn result_setters_fill_the_context() {
        let mut context = context();
        // SAFETY: context is a live stack value; the string literal is valid.
        unsafe {
            sqlite3_result_int(&mut context, 7);
            assert_eq!(context.result, Value::Integer(7));
            sqlite3_result_double(&mut context, 1.5);
            assert_eq!(context.result, Value::Real(1.5));
            sqlite3_result_text(&mut context, c"abc".as_ptr(), -1, None);
            assert_eq!(context.result, Value::Text("abc".to_owned()));
            sqlite3_result_zeroblob(&mut context, 3);
            assert_eq!(context.result, Value::Blob(vec![0, 0, 0]));
            sqlite3_result_error(&mut context, c"bad".as_ptr(), -1);
            assert_eq!(context.error.as_deref(), Some("bad"));
        }
    }

    #[test]
    fn aggregate_context_is_stable_and_zeroed() {
        let mut context = context();
        // SAFETY: context is a live stack value.
        unsafe {
            let first = sqlite3_aggregate_context(&mut context, 8).cast::<u8>();
            assert!(!first.is_null());
            assert_eq!(slice::from_raw_parts(first, 8), &[0u8; 8]);
            *first = 9;
            let second = sqlite3_aggregate_context(&mut context, 8).cast::<u8>();
            assert_eq!(first, second);
            assert_eq!(*second, 9);
        }
    }

    #[test]
    fn real_formatting_keeps_integral_dot_zero() {
        assert_eq!(format_real(1.0), "1.0");
        assert_eq!(format_real(1.5), "1.5");
        assert_eq!(format_real(f64::NAN), "NULL");
    }

    #[test]
    fn invalid_utf8_result_text_is_lossy() {
        let mut context = context();
        let bytes = [0xffu8, b'a'];
        // SAFETY: bytes is a valid 2-byte buffer; context is live.
        unsafe {
            sqlite3_result_text(&mut context, bytes.as_ptr().cast(), 2, None);
        }
        assert!(matches!(context.result, Value::Text(ref text) if text.ends_with('a')));
    }

    #[test]
    fn utf16_value_and_result_accessors() {
        let mut value = sqlite3_value::new(Value::Text("hé".to_owned()));
        // SAFETY: value is a live stack value.
        unsafe {
            let native = sqlite3_value_text16(&mut value);
            assert!(!native.is_null());
            let bytes = slice::from_raw_parts(native.cast::<u8>(), 6);
            assert_eq!(
                utf16_to_utf8(&bytes[..4], native_big_endian()).as_deref(),
                Some("hé")
            );
            assert_eq!(sqlite3_value_bytes16(&mut value), 4);

            let le = sqlite3_value_text16le(&mut value);
            assert!(!le.is_null());
            let bytes = slice::from_raw_parts(le.cast::<u8>(), 4);
            assert_eq!(utf16_to_utf8(bytes, false).as_deref(), Some("hé"));
            let be = sqlite3_value_text16be(&mut value);
            assert!(!be.is_null());
            let bytes = slice::from_raw_parts(be.cast::<u8>(), 4);
            assert_eq!(utf16_to_utf8(bytes, true).as_deref(), Some("hé"));
        }

        let mut context = context();
        let text = utf16_nul("ok", false);
        // SAFETY: text is a valid UTF-16LE buffer and context is live.
        unsafe {
            sqlite3_result_text16le(&mut context, text.as_ptr().cast(), -1, None);
        }
        assert_eq!(context.result, Value::Text("ok".to_owned()));
    }

    #[test]
    fn value_dup_round_trips() {
        let value = sqlite3_value::new(Value::Text("x".to_owned()));
        // SAFETY: value is live; the duplicate is freed once.
        unsafe {
            let copy = sqlite3_value_dup(&value);
            assert!(!copy.is_null());
            assert_eq!((*copy).value, Value::Text("x".to_owned()));
            sqlite3_value_free(copy);
        }
    }

    #[test]
    fn utf16_scan_bound_constant_and_predicate() {
        // The shared cap mirrors SQLITE_MAX_LENGTH (1_000_000_000 bytes / 2).
        assert_eq!(crate::MAX_UTF16_UNITS, 500_000_000);

        // Exercise the exact boundary predicate with a tiny stand-in limit so
        // no 500-million-unit buffer is allocated.
        let limit = 4usize;
        for units in 0..limit {
            assert!(crate::utf16_scan_within_limit(units, limit));
        }
        assert!(!crate::utf16_scan_within_limit(limit, limit));
        assert!(!crate::utf16_scan_within_limit(limit + 1, limit));

        // The production cap has the same off-by-one boundary.
        assert!(crate::utf16_scan_within_limit(
            crate::MAX_UTF16_UNITS - 1,
            crate::MAX_UTF16_UNITS
        ));
        assert!(!crate::utf16_scan_within_limit(
            crate::MAX_UTF16_UNITS,
            crate::MAX_UTF16_UNITS
        ));
    }
}
