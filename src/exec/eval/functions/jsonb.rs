//! Binary JSON (`JSONB`) functions.
//!
//! SQLite's JSONB is a compact binary encoding of a JSON document: every
//! element is a header byte (payload size in the high nibble, element type in
//! the low nibble) followed by its payload. This module decodes and encodes
//! that format and implements the `jsonb_*` function family on top of it.
//!
//! Containers keep their children in order and text elements keep their
//! original payload, so extracting an untouched subtree reproduces its bytes
//! exactly. JSON text input is parsed with [`super::json::parse_json`], which
//! loses the original spelling of escaped strings; re-encoding therefore
//! normalises `\uXXXX` escapes (the payload stays semantically identical).

use crate::error::{Error, Result};
use crate::storage::record::Value;

use super::json::{self, Json, Step};

// JSONB element types (low nibble of the header).
const T_NULL: u8 = 0;
const T_TRUE: u8 = 1;
const T_FALSE: u8 = 2;
const T_INT: u8 = 3;
const T_INT5: u8 = 4;
const T_FLOAT: u8 = 5;
const T_FLOAT5: u8 = 6;
const T_TEXT: u8 = 7;
const T_TEXTJ: u8 = 8;
const T_TEXT5: u8 = 9;
const T_TEXTRAW: u8 = 10;
const T_ARRAY: u8 = 11;
const T_OBJECT: u8 = 12;

fn malformed() -> Error {
    Error::Message("malformed JSON".to_owned())
}

fn bad_blob() -> Error {
    Error::Message("JSON cannot hold BLOB values".to_owned())
}

/// One decoded JSONB element.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BVal {
    Null,
    Bool(bool),
    /// A number with its payload text and element type.
    Number {
        text: String,
        op: u8,
    },
    /// Text with its payload and element type.
    Text {
        payload: String,
        op: u8,
    },
    Array(Vec<BVal>),
    Object(Vec<(BVal, BVal)>),
}

// ---------------------------------------------------------------------------
// Encoding and decoding
// ---------------------------------------------------------------------------

fn push_header(out: &mut Vec<u8>, op: u8, size: usize) {
    if size <= 11 {
        out.push(op | ((size as u8) << 4));
    } else if size <= 0xff {
        out.push(op | 0xc0);
        out.push(size as u8);
    } else if size <= 0xffff {
        out.push(op | 0xd0);
        out.push((size >> 8) as u8);
        out.push(size as u8);
    } else {
        out.push(op | 0xe0);
        out.push((size >> 24) as u8);
        out.push((size >> 16) as u8);
        out.push((size >> 8) as u8);
        out.push(size as u8);
    }
}

/// Encodes a JSONB value.
pub(crate) fn encode(value: &BVal) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

fn encode_into(value: &BVal, out: &mut Vec<u8>) {
    match value {
        BVal::Null => out.push(T_NULL),
        BVal::Bool(true) => out.push(T_TRUE),
        BVal::Bool(false) => out.push(T_FALSE),
        BVal::Number { text, op } => {
            push_header(out, *op, text.len());
            out.extend_from_slice(text.as_bytes());
        }
        BVal::Text { payload, op } => {
            push_header(out, *op, payload.len());
            out.extend_from_slice(payload.as_bytes());
        }
        BVal::Array(items) => {
            let mut payload = Vec::new();
            for item in items {
                encode_into(item, &mut payload);
            }
            push_header(out, T_ARRAY, payload.len());
            out.extend_from_slice(&payload);
        }
        BVal::Object(members) => {
            let mut payload = Vec::new();
            for (key, member) in members {
                encode_into(key, &mut payload);
                encode_into(member, &mut payload);
            }
            push_header(out, T_OBJECT, payload.len());
            out.extend_from_slice(&payload);
        }
    }
}

/// Decodes a JSONB element at `offset`, returning it and the offset after it.
fn decode_at(bytes: &[u8], offset: usize) -> Option<(BVal, usize)> {
    let header = *bytes.get(offset)?;
    let op = header & 0x0f;
    let (size, header_len) = match header >> 4 {
        small @ 0..=11 => (usize::from(small), 1),
        12 => (usize::from(*bytes.get(offset + 1)?), 2),
        13 => {
            let high = *bytes.get(offset + 1)?;
            let low = *bytes.get(offset + 2)?;
            (usize::from(u16::from_be_bytes([high, low])), 3)
        }
        14 => {
            let mut word = [0u8; 4];
            word.copy_from_slice(bytes.get(offset + 1..offset + 5)?);
            (u32::from_be_bytes(word) as usize, 5)
        }
        _ => {
            let mut word = [0u8; 4];
            word.copy_from_slice(bytes.get(offset + 5..offset + 9)?);
            if bytes.get(offset + 1..offset + 5)? != [0, 0, 0, 0] {
                return None;
            }
            (u32::from_be_bytes(word) as usize, 9)
        }
    };
    let payload_start = offset + header_len;
    let end = payload_start.checked_add(size)?;
    let payload = bytes.get(payload_start..end)?;
    let text = || String::from_utf8(payload.to_vec()).ok();
    let value = match op {
        T_NULL => {
            if size != 0 {
                return None;
            }
            BVal::Null
        }
        T_TRUE => {
            if size != 0 {
                return None;
            }
            BVal::Bool(true)
        }
        T_FALSE => {
            if size != 0 {
                return None;
            }
            BVal::Bool(false)
        }
        T_INT | T_INT5 | T_FLOAT | T_FLOAT5 => BVal::Number { text: text()?, op },
        T_TEXT | T_TEXTJ | T_TEXT5 | T_TEXTRAW => BVal::Text {
            payload: text()?,
            op,
        },
        T_ARRAY => {
            let mut items = Vec::new();
            let mut index = 0;
            while index < size {
                let (item, next) = decode_at(payload, index)?;
                items.push(item);
                index = next;
            }
            BVal::Array(items)
        }
        T_OBJECT => {
            let mut members = Vec::new();
            let mut index = 0;
            while index < size {
                let (key, next) = decode_at(payload, index)?;
                if !matches!(key, BVal::Text { .. }) {
                    return None;
                }
                let (member, after) = decode_at(payload, next)?;
                members.push((key, member));
                index = after;
            }
            BVal::Object(members)
        }
        _ => return None,
    };
    Some((value, end))
}

/// Decodes a complete JSONB blob.
pub(crate) fn decode(bytes: &[u8]) -> Option<BVal> {
    let (value, end) = decode_at(bytes, 0)?;
    (end == bytes.len()).then_some(value)
}

/// Decodes a JSONB blob and renders it as compact JSON text.
pub(crate) fn decode_to_json_text(bytes: &[u8]) -> Option<String> {
    decode(bytes).map(|value| json::render(&to_json(&value)))
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

/// Converts parsed JSON text (from [`super::json::parse_json`]) to JSONB.
fn from_json(value: &Json) -> BVal {
    match value {
        Json::Null => BVal::Null,
        Json::Bool(flag) => BVal::Bool(*flag),
        Json::Number(text) => {
            let op = if text.contains(['.', 'e', 'E']) {
                T_FLOAT
            } else {
                T_INT
            };
            BVal::Number {
                text: text.clone(),
                op,
            }
        }
        Json::String(text) => text_node(text),
        Json::Array(items) => BVal::Array(items.iter().map(from_json).collect()),
        Json::Object(members) => BVal::Object(
            members
                .iter()
                .map(|(key, member)| (text_node(key), from_json(member)))
                .collect(),
        ),
    }
}

/// Parses JSON text into JSONB.
pub(crate) fn from_text(text: &str) -> Result<BVal> {
    json::parse_json(text)
        .map(|value| from_json(&value))
        .map_err(|_| malformed())
}

/// A text element from SQL text, escaping it when JSON requires it.
fn text_node(text: &str) -> BVal {
    let mut payload = String::new();
    let mut escaped = false;
    for character in text.chars() {
        match character {
            '"' => {
                payload.push_str("\\\"");
                escaped = true;
            }
            '\\' => {
                payload.push_str("\\\\");
                escaped = true;
            }
            '\u{8}' => {
                payload.push_str("\\b");
                escaped = true;
            }
            '\u{c}' => {
                payload.push_str("\\f");
                escaped = true;
            }
            '\n' => {
                payload.push_str("\\n");
                escaped = true;
            }
            '\r' => {
                payload.push_str("\\r");
                escaped = true;
            }
            '\t' => {
                payload.push_str("\\t");
                escaped = true;
            }
            control if (control as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(payload, "\\u{:04x}", control as u32);
                escaped = true;
            }
            other => payload.push(other),
        }
    }
    BVal::Text {
        payload,
        op: if escaped { T_TEXTJ } else { T_TEXT },
    }
}

/// A text element for a key created from a JSON path.
fn path_key(key: &str) -> BVal {
    BVal::Text {
        payload: key.to_owned(),
        op: T_TEXTRAW,
    }
}

/// Unescapes a JSON string payload.
fn unescape(payload: &str) -> String {
    let mut out = String::with_capacity(payload.len());
    let mut chars = payload.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('/') => out.push('/'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('u') => {
                let mut code = 0u32;
                let mut digits = 0;
                while digits < 4 {
                    let Some(digit) = chars.next().and_then(|c| c.to_digit(16)) else {
                        break;
                    };
                    code = code * 16 + digit;
                    digits += 1;
                }
                out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// The SQL text of a text element.
fn text_sql(value: &BVal) -> Option<String> {
    match value {
        BVal::Text { payload, op } => Some(match *op {
            T_TEXT | T_TEXTRAW => payload.clone(),
            _ => unescape(payload),
        }),
        _ => None,
    }
}

/// Converts one SQL value to JSONB for the `jsonb_array`-style builders.
pub(crate) fn from_sql(value: &Value) -> Result<BVal> {
    Ok(match value {
        Value::Null => BVal::Null,
        Value::Integer(integer) => BVal::Number {
            text: integer.to_string(),
            op: T_INT,
        },
        Value::Real(_) => BVal::Number {
            text: value.to_cli_string(),
            op: T_FLOAT,
        },
        Value::Text(text) => text_node(text),
        Value::Blob(bytes) => decode(bytes).ok_or_else(bad_blob)?,
    })
}

/// Parses a JSONB function's document argument (JSONB blob or JSON text).
fn parse_input(value: &Value) -> Result<BVal> {
    match value {
        Value::Blob(bytes) => decode(bytes).ok_or_else(malformed),
        other => from_text(&other.to_cli_string()),
    }
}

/// Converts a JSONB element to the JSON tree the text functions use.
pub(crate) fn to_json(value: &BVal) -> Json {
    match value {
        BVal::Null => Json::Null,
        BVal::Bool(flag) => Json::Bool(*flag),
        BVal::Number { text, .. } => Json::Number(text.clone()),
        BVal::Text { .. } => Json::String(text_sql(value).unwrap_or_default()),
        BVal::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        BVal::Object(members) => Json::Object(
            members
                .iter()
                .map(|(key, member)| (text_sql(key).unwrap_or_default(), to_json(member)))
                .collect(),
        ),
    }
}

/// Converts a JSONB element back to a SQL value.
fn to_sql(value: &BVal) -> Value {
    match value {
        BVal::Null => Value::Null,
        BVal::Bool(flag) => Value::Integer(i64::from(*flag)),
        BVal::Number { text, op } => match *op {
            T_INT5 => match i64::from_str_radix(
                text.trim_start_matches("0x").trim_start_matches("0X"),
                16,
            ) {
                Ok(integer) => Value::Integer(integer),
                Err(_) => Value::Real(text.parse().unwrap_or(0.0)),
            },
            T_INT => match text.parse::<i64>() {
                Ok(integer) => Value::Integer(integer),
                Err(_) => match text.parse::<f64>() {
                    Ok(real) => Value::Real(real),
                    Err(_) => Value::Text(text.clone()),
                },
            },
            _ => match text.parse::<f64>() {
                Ok(real) => Value::Real(real),
                Err(_) => Value::Text(text.clone()),
            },
        },
        BVal::Text { .. } => Value::Text(text_sql(value).unwrap_or_default()),
        BVal::Array(_) | BVal::Object(_) => Value::Blob(encode(value)),
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

fn key_matches(key: &BVal, wanted: &str) -> bool {
    text_sql(key).is_some_and(|text| text == wanted)
}

#[cfg(test)]
fn select<'a>(value: &'a BVal, steps: &[Step]) -> Option<&'a BVal> {
    let mut current = value;
    for step in steps {
        current = match (step, current) {
            (Step::Key(key), BVal::Object(members)) => {
                &members.iter().find(|(name, _)| key_matches(name, key))?.1
            }
            (Step::Index(index), BVal::Array(items)) => items.get(*index)?,
            (Step::FromEnd(distance), BVal::Array(items)) => {
                items.get(items.len().checked_sub(*distance)?)?
            }
            _ => return None,
        };
    }
    Some(current)
}

fn select_chars<'a>(
    value: &'a BVal,
    path: &[char],
    original: &str,
) -> Result<Option<&'a BVal>> {
    if path.is_empty() {
        return Ok(Some(value));
    }
    match path[0] {
        '.' => {
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(None);
            };
            let BVal::Object(members) = value else {
                return Ok(None);
            };
            let Some((_, child)) = members
                .iter()
                .find(|(name, _)| key_matches(name, &key))
            else {
                return Ok(None);
            };
            select_chars(child, &path[consumed..], original)
        }
        '[' => {
            let BVal::Array(items) = value else {
                return Ok(None);
            };
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let next = &path[consumed..];
            let child = match step {
                Step::Index(index) => items.get(index),
                Step::FromEnd(distance) => items
                    .len()
                    .checked_sub(distance)
                    .and_then(|index| items.get(index)),
                Step::Key(_) => None,
            };
            let Some(child) = child else {
                return Ok(None);
            };
            select_chars(child, next, original)
        }
        _ => Err(json::bad_path(original)),
    }
}

fn empty_for_char(first: char) -> BVal {
    if first == '.' {
        BVal::Object(Vec::new())
    } else {
        BVal::Array(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// Editing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditMode {
    Set,
    Insert,
    Replace,
}

fn edit_chars(
    document: &mut BVal,
    path: &[char],
    original: &str,
    value: BVal,
    mode: EditMode,
) -> Result<bool> {
    match path[0] {
        '.' => {
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(false);
            };
            let rest = &path[consumed..];
            let BVal::Object(members) = document else {
                return Ok(false);
            };
            if let Some(index) = members
                .iter()
                .position(|(name, _)| key_matches(name, &key))
            {
                if rest.is_empty() {
                    if mode != EditMode::Insert {
                        members[index].1 = value;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                return edit_chars(&mut members[index].1, rest, original, value, mode);
            }
            if rest.is_empty() {
                if mode != EditMode::Replace {
                    members.push((path_key(&key), value));
                    return Ok(true);
                }
                return Ok(false);
            }
            if mode != EditMode::Replace {
                let mut child = empty_for_char(rest[0]);
                if edit_chars(&mut child, rest, original, value, mode)? {
                    members.push((path_key(&key), child));
                    return Ok(true);
                }
            }
            Ok(false)
        }
        '[' => {
            let BVal::Array(items) = document else {
                return Ok(false);
            };
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let rest = &path[consumed..];
            match step {
                Step::Index(index) => {
                    if index < items.len() {
                        if rest.is_empty() {
                            if mode != EditMode::Insert {
                                items[index] = value;
                                return Ok(true);
                            }
                            return Ok(false);
                        }
                        return edit_chars(&mut items[index], rest, original, value, mode);
                    }
                    if index == items.len() && mode != EditMode::Replace {
                        if rest.is_empty() {
                            items.push(value);
                            return Ok(true);
                        }
                        let mut child = empty_for_char(rest[0]);
                        if edit_chars(&mut child, rest, original, value, mode)? {
                            items.push(child);
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                Step::FromEnd(distance) => {
                    let Some(index) = items.len().checked_sub(distance) else {
                        return Ok(false);
                    };
                    if index < items.len() {
                        if rest.is_empty() {
                            if mode != EditMode::Insert {
                                items[index] = value;
                                return Ok(true);
                            }
                            return Ok(false);
                        }
                        return edit_chars(&mut items[index], rest, original, value, mode);
                    }
                    if index == items.len() && mode != EditMode::Replace {
                        if rest.is_empty() {
                            items.push(value);
                            return Ok(true);
                        }
                        let mut child = empty_for_char(rest[0]);
                        if edit_chars(&mut child, rest, original, value, mode)? {
                            items.push(child);
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                Step::Key(_) => Ok(false),
            }
        }
        _ => Err(json::bad_path(original)),
    }
}

fn remove_chars(document: &mut BVal, path: &[char], original: &str) -> Result<bool> {
    match path[0] {
        '.' => {
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(false);
            };
            let rest = &path[consumed..];
            let BVal::Object(members) = document else {
                return Ok(false);
            };
            let Some(index) = members
                .iter()
                .position(|(name, _)| key_matches(name, &key))
            else {
                return Ok(false);
            };
            if rest.is_empty() {
                members.remove(index);
                Ok(true)
            } else {
                remove_chars(&mut members[index].1, rest, original)
            }
        }
        '[' => {
            let BVal::Array(items) = document else {
                return Ok(false);
            };
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let rest = &path[consumed..];
            let index = match step {
                Step::Index(index) => Some(index),
                Step::FromEnd(distance) => items.len().checked_sub(distance),
                Step::Key(_) => None,
            };
            let Some(index) = index else {
                return Ok(false);
            };
            if index >= items.len() {
                return Ok(false);
            }
            if rest.is_empty() {
                items.remove(index);
                Ok(true)
            } else {
                remove_chars(&mut items[index], rest, original)
            }
        }
        _ => Err(json::bad_path(original)),
    }
}

fn array_insert_chars(
    document: &mut BVal,
    path: &[char],
    original: &str,
    value: BVal,
) -> Result<bool> {
    match path[0] {
        '.' => {
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(false);
            };
            let rest = &path[consumed..];
            let BVal::Object(members) = document else {
                return Ok(false);
            };
            if let Some(index) = members
                .iter()
                .position(|(name, _)| key_matches(name, &key))
            {
                if rest.is_empty() {
                    return Err(Error::Message(format!(
                        "not an array element: '{original}'"
                    )));
                }
                return array_insert_chars(&mut members[index].1, rest, original, value);
            }
            if rest.is_empty() || rest.last() != Some(&']') {
                return Err(Error::Message(format!(
                    "not an array element: '{original}'"
                )));
            }
            let mut child = empty_for_char(rest[0]);
            if array_insert_chars(&mut child, rest, original, value)? {
                members.push((path_key(&key), child));
                return Ok(true);
            }
            Ok(false)
        }
        '[' => {
            let BVal::Array(items) = document else {
                return Ok(false);
            };
            let (step, consumed) =
                json::parse_path_step(path).ok_or_else(|| json::bad_path(original))?;
            let rest = &path[consumed..];
            let index = match step {
                Step::Index(index) => Some(index),
                Step::FromEnd(distance) => items.len().checked_sub(distance),
                Step::Key(_) => None,
            };
            let Some(index) = index else {
                return Ok(false);
            };
            if rest.is_empty() {
                if index <= items.len() {
                    items.insert(index, value);
                    return Ok(true);
                }
                return Ok(false);
            }
            if index < items.len() {
                return array_insert_chars(&mut items[index], rest, original, value);
            }
            if index == items.len() {
                let mut child = empty_for_char(rest[0]);
                if array_insert_chars(&mut child, rest, original, value)? {
                    items.push(child);
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Err(json::bad_path(original)),
    }
}

fn merge_patch(target: BVal, patch: &BVal) -> BVal {
    let BVal::Object(changes) = patch else {
        return patch.clone();
    };
    let mut members = match target {
        BVal::Object(members) => members,
        _ => Vec::new(),
    };
    for (key, value) in changes {
        if matches!(value, BVal::Null) {
            members.retain(|(name, _)| text_sql(name) != text_sql(key));
            continue;
        }
        match members
            .iter()
            .position(|(name, _)| text_sql(name) == text_sql(key))
        {
            Some(index) => {
                let existing = std::mem::replace(&mut members[index].1, BVal::Null);
                members[index].1 = merge_patch(existing, value);
            }
            None => members.push((key.clone(), merge_patch(BVal::Null, value))),
        }
    }
    BVal::Object(members)
}

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

/// `jsonb()`: validate JSON text and return its JSONB encoding.
pub(super) fn jsonb(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Blob(encode(&from_text(&value.to_cli_string())?)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `jsonb_array()`.
pub(super) fn jsonb_array(name: &str, args: &[Value]) -> Result<Value> {
    let _ = name;
    let mut items = Vec::with_capacity(args.len());
    for arg in args {
        items.push(from_sql(arg)?);
    }
    Ok(Value::Blob(encode(&BVal::Array(items))))
}

/// `jsonb_object()`.
pub(super) fn jsonb_object(name: &str, args: &[Value]) -> Result<Value> {
    if !args.len().is_multiple_of(2) {
        return Err(Error::Message(
            "json_object() requires an even number of arguments".to_owned(),
        ));
    }
    let _ = name;
    let mut members = Vec::with_capacity(args.len() / 2);
    let (pairs, _) = args.as_chunks::<2>();
    for pair in pairs {
        let Value::Text(key) = &pair[0] else {
            return Err(Error::Message(
                "json_object() labels must be TEXT".to_owned(),
            ));
        };
        members.push((text_node(key), from_sql(&pair[1])?));
    }
    Ok(Value::Blob(encode(&BVal::Object(members))))
}

/// `jsonb_extract()`.
pub(super) fn jsonb_extract(name: &str, args: &[Value]) -> Result<Value> {
    let Some((value, paths)) = args.split_first() else {
        return Err(Error::Function(name.to_owned()));
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let document = parse_input(value)?;
    if paths.is_empty() {
        return Ok(Value::Null);
    }
    if let [path] = paths {
        let text = path.to_cli_string();
        let chars: Vec<char> = text.chars().collect();
        if chars.first() != Some(&'$') {
            return Err(json::bad_path(&text));
        }
        return Ok(select_chars(&document, &chars[1..], &text)?
            .map_or(Value::Null, to_sql));
    }
    let mut selected = Vec::with_capacity(paths.len());
    for path in paths {
        let text = path.to_cli_string();
        let chars: Vec<char> = text.chars().collect();
        if chars.first() != Some(&'$') {
            return Err(json::bad_path(&text));
        }
        selected.push(
            select_chars(&document, &chars[1..], &text)?
                .cloned()
                .unwrap_or(BVal::Null),
        );
    }
    Ok(Value::Blob(encode(&BVal::Array(selected))))
}

/// `jsonb_set()`, `jsonb_insert()` and `jsonb_replace()`.
pub(super) fn jsonb_edit(name: &str, args: &[Value]) -> Result<Value> {
    let mode = match name.to_ascii_lowercase().as_str() {
        "jsonb_insert" => EditMode::Insert,
        "jsonb_replace" => EditMode::Replace,
        _ => EditMode::Set,
    };
    let Some((value, rest)) = args.split_first() else {
        return Err(Error::Function(name.to_owned()));
    };
    if !rest.len().is_multiple_of(2) {
        return Err(Error::Message(format!(
            "{name}() needs an odd number of arguments"
        )));
    }
    if value.is_null() {
        return Ok(Value::Null);
    }
    let mut document = parse_input(value)?;
    let (pairs, _) = rest.as_chunks::<2>();
    for pair in pairs {
        let path = pair[0].to_cli_string();
        let chars: Vec<char> = path.chars().collect();
        if chars.first() != Some(&'$') {
            return Err(json::bad_path(&path));
        }
        let new_value = from_sql(&pair[1])?;
        let rest = &chars[1..];
        if rest.is_empty() {
            // A bare `$` path targets the document root: set/replace swap
            // the document for the new value, insert leaves it alone.
            if mode != EditMode::Insert {
                document = new_value;
            }
            continue;
        }
        edit_chars(&mut document, rest, &path, new_value, mode)?;
    }
    Ok(Value::Blob(encode(&document)))
}

/// `jsonb_remove()`.
pub(super) fn jsonb_remove(name: &str, args: &[Value]) -> Result<Value> {
    let Some((value, paths)) = args.split_first() else {
        return Err(Error::Function(name.to_owned()));
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let mut document = parse_input(value)?;
    for path in paths {
        let text = path.to_cli_string();
        let chars: Vec<char> = text.chars().collect();
        if chars.first() != Some(&'$') {
            return Err(json::bad_path(&text));
        }
        let rest = &chars[1..];
        if rest.is_empty() {
            // A bare `$` path targets the document root: removing it
            // yields NULL, and later paths are not processed.
            return Ok(Value::Null);
        }
        remove_chars(&mut document, rest, &text)?;
    }
    Ok(Value::Blob(encode(&document)))
}

/// `jsonb_patch()`.
pub(super) fn jsonb_patch(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [target, patch] => {
            if target.is_null() || patch.is_null() {
                return Ok(Value::Null);
            }
            let target = parse_input(target)?;
            let patch = parse_input(patch)?;
            Ok(Value::Blob(encode(&merge_patch(target, &patch))))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `jsonb_array_insert()`.
pub(super) fn jsonb_array_insert(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value, path, new_value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            if path.is_null() {
                return Ok(value.clone());
            }
            let path = path.to_cli_string();
            let mut document = parse_input(value)?;
            let chars: Vec<char> = path.chars().collect();
            if chars.first() != Some(&'$') {
                return Err(json::bad_path(&path));
            }
            let rest = &chars[1..];
            let new_value = from_sql(new_value)?;
            if rest.is_empty() {
                return Err(Error::Message(format!("not an array element: '{path}'")));
            }
            array_insert_chars(&mut document, rest, &path, new_value)?;
            Ok(Value::Blob(encode(&document)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// Renders the JSONB array built by `jsonb_group_array`.
pub(crate) fn group_array(items: &[Value]) -> Result<Value> {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        values.push(from_sql(item)?);
    }
    Ok(Value::Blob(encode(&BVal::Array(values))))
}

/// Renders the JSONB object built by `jsonb_group_object`.
pub(crate) fn group_object(pairs: &[(Value, Value)]) -> Result<Value> {
    let mut members = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        let key = match key {
            Value::Text(text) => text_node(text),
            other => text_node(&other.to_cli_string()),
        };
        members.push((key, from_sql(value)?));
    }
    Ok(Value::Blob(encode(&BVal::Object(members))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes.iter().fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02X}");
            out
        })
    }

    #[test]
    fn encode_matches_the_pinned_oracle() {
        // Expected bytes were taken from SQLite 3.55.0.
        assert_eq!(
            hex(&encode(
                &from_text("{\"a\":1,\"b\":[true,null,\"x\"]}").unwrap()
            )),
            "BC1761133117624B01001778"
        );
        assert_eq!(
            hex(&encode(&from_text("[1,2.5,-3,1e2]").unwrap())),
            "CB0D133135322E35232D3335316532"
        );
        assert_eq!(hex(&encode(&from_text("\"abc\"").unwrap())), "37616263");
        assert_eq!(hex(&encode(&from_text("\"a\\nb\"").unwrap())), "48615C6E62");
        assert_eq!(hex(&encode(&from_text("null").unwrap())), "00");
        assert_eq!(hex(&encode(&from_text("true").unwrap())), "01");
    }

    #[test]
    fn decode_roundtrips() {
        for text in [
            "{\"a\":1,\"b\":[true,null,\"x\"]}",
            "[1,2.5,-3,1e2]",
            "\"a\\nb\"",
            "{}",
            "[]",
            "{\"\":\"\"}",
        ] {
            let value = from_text(text).unwrap();
            assert_eq!(decode(&encode(&value)), Some(value), "{text}");
        }
    }

    #[test]
    fn malformed_blobs_are_rejected() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[0xff]), None);
        // An array header claiming a payload that is not there.
        assert_eq!(decode(&[0x2b, 0x17]), None);
        // An object whose key has no value.
        assert_eq!(decode(&[0x2c, 0x17, 0x61]), None);
        // A container whose child runs past its payload.
        assert_eq!(decode(&[0x1b, 0x17]), None);
    }

    #[test]
    fn text_nodes_escape_and_unescape() {
        let value = text_node("a\"b\n");
        assert_eq!(hex(&encode(&value)), "68615C22625C6E");
        assert_eq!(text_sql(&value).unwrap(), "a\"b\n");
        // Plain text needs no escaping.
        assert_eq!(hex(&encode(&text_node("ab"))), "276162");
    }

    #[test]
    fn extract_returns_scalars_and_subtrees() {
        let document = from_text("{\"a\":1,\"b\":[2,3]}").unwrap();
        let path = json::parse_path("$.a").unwrap();
        assert_eq!(to_sql(select(&document, &path).unwrap()), Value::Integer(1));
        let path = json::parse_path("$.b").unwrap();
        assert_eq!(
            to_sql(select(&document, &path).unwrap()),
            Value::Blob(vec![0x4b, 0x13, 0x32, 0x13, 0x33])
        );
    }

    #[test]
    fn jsonb_builders() {
        let array =
            jsonb_array("jsonb_array", &[Value::Integer(1), Value::Text("a".into())]).unwrap();
        assert_eq!(hex(&encode(&from_sql(&array).unwrap())), "4B13311761");
        let object = jsonb_object(
            "jsonb_object",
            &[Value::Text("a".into()), Value::Integer(1)],
        )
        .unwrap();
        assert_eq!(hex(&encode(&from_sql(&object).unwrap())), "4C17611331");
    }
}
