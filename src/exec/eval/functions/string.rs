//! String and text functions.

use std::cmp::Ordering;
use std::fmt::Write as _;

use crate::error::{Error, Result};
use crate::storage::record::Value;

use super::super::numeric;

/// `length()`: characters for text, bytes for blobs.
pub(super) fn length(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [Value::Blob(blob)] => Ok(Value::Integer(blob.len() as i64)),
        // SQLite walks text as a C string here, so an embedded NUL ends it.
        [Value::Text(text)] => Ok(Value::Integer(
            super::super::c_text(text).chars().count() as i64
        )),
        [value] => Ok(Value::Integer(value.to_cli_string().chars().count() as i64)),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `lower()` and `upper()`: ASCII-only case folding, like SQLite.
pub(super) fn case(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [value] => {
            let text = value.to_cli_string();
            Ok(Value::Text(if name.eq_ignore_ascii_case("lower") {
                text.to_ascii_lowercase()
            } else {
                text.to_ascii_uppercase()
            }))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `substr()` and `substring()`.
pub(super) fn substr(name: &str, args: &[Value]) -> Result<Value> {
    let (value, start, value_len) = match args {
        [value, start] => (value, start, None),
        [value, start, value_len] => (value, start, Some(value_len)),
        _ => return Err(Error::Function(name.to_owned())),
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let Some(start) = numeric(start) else {
        return Ok(Value::Null);
    };
    let length = match value_len {
        Some(value_len) => {
            let Some(length) = numeric(value_len) else {
                return Ok(Value::Null);
            };
            Some(length.to_i64())
        }
        None => None,
    };
    if let Value::Blob(blob) = value {
        return Ok(substr_blob(blob, start.to_i64(), length));
    }
    // SQLite measures text as a C string, so an embedded NUL ends it.
    let text = value.to_cli_string();
    let text = match value {
        Value::Text(_) => super::super::c_text(&text),
        _ => &text,
    };
    Ok(substr_value(text, start.to_i64(), length))
}

/// `trim()`, `ltrim()` and `rtrim()`.
pub(super) fn trim(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] if value.is_null() => Ok(Value::Null),
        [value] => {
            let text = value.to_cli_string();
            Ok(Value::Text(match name.to_ascii_lowercase().as_str() {
                "trim" => text.trim_matches(' ').to_owned(),
                "ltrim" => text.trim_start_matches(' ').to_owned(),
                _ => text.trim_end_matches(' ').to_owned(),
            }))
        }
        [value, chars] => {
            if value.is_null() || chars.is_null() {
                return Ok(Value::Null);
            }
            let text = value.to_cli_string();
            let chars = chars.to_cli_string();
            // SQLite treats the removal set as a C string (NUL-terminated).
            let chars = super::super::c_text(&chars);
            let set: Vec<char> = chars.chars().collect();
            let trimmed = match name.to_ascii_lowercase().as_str() {
                "trim" => text.trim_matches(|c| set.contains(&c)),
                "ltrim" => text.trim_start_matches(|c| set.contains(&c)),
                _ => text.trim_end_matches(|c| set.contains(&c)),
            };
            Ok(Value::Text(trimmed.to_owned()))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `replace()`.
pub(super) fn replace(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value, from, to] => Ok(if value.is_null() || from.is_null() || to.is_null() {
            Value::Null
        } else {
            let text = value.to_cli_string();
            let from = from.to_cli_string();
            if from.is_empty() {
                Value::Text(text)
            } else {
                Value::Text(text.replace(&from, &to.to_cli_string()))
            }
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `instr()`: 1-based character position, 0 when absent.
pub(super) fn instr(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [haystack, needle] => Ok(if haystack.is_null() || needle.is_null() {
            Value::Null
        } else {
            let haystack = haystack.to_cli_string();
            let needle = needle.to_cli_string();
            let position = if needle.is_empty() {
                1
            } else if let Some(byte) = haystack.find(&needle) {
                haystack[..byte].chars().count() + 1
            } else {
                0
            };
            Value::Integer(position as i64)
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `concat()`: NULL arguments are skipped.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn concat(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(Value::Text(
        args.iter()
            .filter(|value| !value.is_null())
            .map(Value::to_cli_string)
            .collect(),
    ))
}

/// SQLite's `substr`: 1-based, negative starts count from the end.
fn substr_value(text: &str, start: i64, length: Option<i64>) -> Value {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len() as i64;

    // With a start of 0 the length is reduced by one (SQLite's rule).
    let length = match start.cmp(&0) {
        Ordering::Equal => length.map(|length| length - 1),
        _ => length,
    };
    let mut begin = match start.cmp(&0) {
        Ordering::Greater => start - 1,
        Ordering::Equal => 0,
        Ordering::Less => n.saturating_add(start).max(0),
    };
    let end = match length {
        None => n,
        Some(length) if length >= 0 => begin.saturating_add(length),
        Some(length) => {
            // Negative length: the characters before the start position.
            let count = length.saturating_neg();
            let end = begin;
            begin = begin.saturating_sub(count).max(0);
            end
        }
    };

    let begin = usize::try_from(begin.clamp(0, n)).unwrap_or(0);
    let end = usize::try_from(end.clamp(0, n)).unwrap_or(0);
    if end <= begin {
        Value::Text(String::new())
    } else {
        Value::Text(chars[begin..end].iter().collect())
    }
}

/// `substr()` on a blob: byte-indexed and returns a blob.
fn substr_blob(blob: &[u8], start: i64, length: Option<i64>) -> Value {
    let n = blob.len() as i64;

    let length = match start.cmp(&0) {
        Ordering::Equal => length.map(|length| length - 1),
        _ => length,
    };
    let mut begin = match start.cmp(&0) {
        Ordering::Greater => start - 1,
        Ordering::Equal => 0,
        Ordering::Less => n.saturating_add(start).max(0),
    };
    let end = match length {
        None => n,
        Some(length) if length >= 0 => begin.saturating_add(length),
        Some(length) => {
            let count = length.saturating_neg();
            let end = begin;
            begin = begin.saturating_sub(count).max(0);
            end
        }
    };

    let begin = usize::try_from(begin.clamp(0, n)).unwrap_or(0);
    let end = usize::try_from(end.clamp(0, n)).unwrap_or(0);
    if end <= begin {
        Value::Blob(Vec::new())
    } else {
        Value::Blob(blob[begin..end].to_vec())
    }
}

/// `concat_ws()`: joins the non-NULL arguments with the first argument.
pub(super) fn concat_ws(name: &str, args: &[Value]) -> Result<Value> {
    let Some((separator, rest)) = args.split_first() else {
        return Err(Error::Function(name.to_owned()));
    };
    if rest.is_empty() {
        return Err(Error::Function(name.to_owned()));
    }
    if separator.is_null() {
        return Ok(Value::Null);
    }
    let separator = separator.to_cli_string();
    let joined = rest
        .iter()
        .filter(|value| !value.is_null())
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join(&separator);
    Ok(Value::Text(joined))
}

/// `char()`: one character per code point argument.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn char_fn(_name: &str, args: &[Value]) -> Result<Value> {
    let mut out = String::new();
    for arg in args {
        let code = numeric(arg).map_or(0, |number| number.to_i64());
        match u32::try_from(code).ok().and_then(char::from_u32) {
            Some(character) => out.push(character),
            // SQLite encodes surrogates and out-of-range values as UTF-8
            // anyway; Rust strings cannot hold those, so use the replacement.
            None => out.push('\u{FFFD}'),
        }
    }
    Ok(Value::Text(out))
}

/// `unicode()`: code point of the first character, NULL for empty text.
pub(super) fn unicode(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let text = value.to_cli_string();
            // The shell truncates text at the first NUL, and so does SQLite.
            let first = text.split('\0').next().unwrap_or("").chars().next();
            Ok(first.map_or(Value::Null, |character| Value::Integer(character as i64)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `octet_length()`: number of bytes in the value's text or blob form.
pub(super) fn octet_length(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(match value {
            Value::Null => Value::Null,
            Value::Blob(blob) => Value::Integer(blob.len() as i64),
            Value::Text(text) => Value::Integer(text.len() as i64),
            other => Value::Integer(other.to_cli_string().len() as i64),
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `unistr()`: SQL text with backslash Unicode escapes.
pub(super) fn unistr(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Text(unescape_unistr(&value.to_cli_string())?))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn invalid_unicode_escape() -> Error {
    Error::Message("invalid Unicode escape".to_owned())
}

fn unescape_unistr(text: &str) -> Result<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        index += 1;
        if character != '\\' {
            out.push(character);
            continue;
        }
        let Some(&escape) = chars.get(index) else {
            return Err(invalid_unicode_escape());
        };
        if escape == '\\' {
            out.push('\\');
            index += 1;
            continue;
        }
        let (digits, skip) = match escape {
            'u' => (4, 1),
            'U' => (8, 1),
            '+' => (6, 1),
            _ => (4, 0),
        };
        let start = index + skip;
        let end = start + digits;
        if end > chars.len() {
            return Err(invalid_unicode_escape());
        }
        let mut code: u32 = 0;
        for digit in &chars[start..end] {
            let Some(value) = digit.to_digit(16) else {
                return Err(invalid_unicode_escape());
            };
            code = code * 16 + value;
        }
        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
        index = end;
    }
    Ok(out)
}

/// `unistr_quote()`: a SQL literal that round-trips through `unistr()`.
pub(super) fn unistr_quote(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(match value {
            Value::Null => Value::Text("NULL".to_owned()),
            Value::Blob(blob) => Value::Text(format!("X'{}'", hex_bytes(blob))),
            Value::Text(text) => Value::Text(quote_unistr(text)),
            other => Value::Text(other.to_cli_string()),
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn quote_unistr(text: &str) -> String {
    let needs_escape = text.chars().any(|character| (character as u32) < 0x20);
    if !needs_escape {
        return format!("'{}'", text.replace('\'', "''"));
    }
    let mut out = String::from("unistr('");
    for character in text.chars() {
        match character {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            control if (control as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out.push_str("')");
    out
}

/// `unhex()`: hexadecimal text to a blob; NULL on invalid input.
///
/// The optional second argument names characters to ignore in the input. An
/// ignored character is allowed only at a byte boundary; a hex digit is always
/// consumed as a hex digit.
pub(super) fn unhex(name: &str, args: &[Value]) -> Result<Value> {
    let (value, ignore) = match args {
        [value] => (value, None),
        [value, ignore] => (value, Some(ignore)),
        _ => return Err(Error::Function(name.to_owned())),
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let ignore = match ignore {
        None => None,
        Some(ignore) if ignore.is_null() => return Ok(Value::Null),
        Some(ignore) => Some(ignore.to_cli_string()),
    };
    let text = value.to_cli_string();
    let mut bytes = Vec::with_capacity(text.len() / 2);
    let mut high: Option<u8> = None;
    for character in text.chars() {
        if let Some(digit) = character.to_digit(16) {
            let digit = digit as u8;
            if let Some(high_nibble) = high.take() {
                bytes.push(high_nibble << 4 | digit);
            } else {
                high = Some(digit);
            }
            continue;
        }
        let ignored = ignore
            .as_ref()
            .is_some_and(|set| set.contains(character));
        if ignored && high.is_none() {
            continue;
        }
        return Ok(Value::Null);
    }
    if high.is_some() {
        return Ok(Value::Null);
    }
    Ok(Value::Blob(bytes))
}

/// `glob(X, Y)`: case-sensitive shell wildcard match.
pub(super) fn glob(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [pattern, text] => {
            if let Some(pattern) = super::super::to_text(pattern) {
                crate::exec::executor::check_like_pattern(&pattern)?;
            }
            Ok(super::super::glob(text, pattern))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `like(X, Y[, Z])`: the function form of the `LIKE` operator.
pub(super) fn like_fn(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [pattern, text] => super::super::like(text, pattern, None),
        [pattern, text, escape] => super::super::like(text, pattern, Some(escape)),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `printf()` and its alias `format()`.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn printf(_name: &str, args: &[Value]) -> Result<Value> {
    let Some(format) = args.first() else {
        return Ok(Value::Null);
    };
    if format.is_null() {
        return Ok(Value::Null);
    }
    let format = format.to_cli_string();
    Ok(Value::Text(format_text(&format, &args[1..])?))
}

#[derive(Default, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // printf flags are independent booleans.
struct FormatFlags {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alternate: bool,
    comma: bool,
}

fn argument(args: &[Value], index: &mut usize) -> Value {
    let value = args.get(*index).cloned().unwrap_or(Value::Null);
    *index += 1;
    value
}

fn integer_of(value: &Value) -> i64 {
    numeric(value).map_or(0, |number| number.to_i64())
}

fn real_of(value: &Value) -> f64 {
    numeric(value).map_or(0.0, |number| number.to_f64())
}

#[allow(clippy::too_many_lines)]
fn format_text(format: &str, args: &[Value]) -> Result<String> {
    let chars: Vec<char> = format.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    let mut arg_index = 0;
    while index < chars.len() {
        let character = chars[index];
        index += 1;
        if character != '%' {
            out.push(character);
            crate::exec::executor::check_length(out.len())?;
            continue;
        }
        if chars.get(index) == Some(&'%') {
            out.push('%');
            index += 1;
            crate::exec::executor::check_length(out.len())?;
            continue;
        }
        let mut flags = FormatFlags::default();
        loop {
            match chars.get(index) {
                Some('-') => flags.left = true,
                Some('+') => flags.plus = true,
                Some(' ') => flags.space = true,
                Some('0') => flags.zero = true,
                Some('#') => flags.alternate = true,
                Some(',') => flags.comma = true,
                Some('!') => flags.comma = false,
                _ => break,
            }
            index += 1;
        }
        let mut width: Option<usize> = None;
        if chars.get(index) == Some(&'*') {
            index += 1;
            let value = integer_of(&argument(args, &mut arg_index));
            if value < 0 {
                flags.left = true;
                width = usize::try_from(value.unsigned_abs()).ok();
            } else {
                width = usize::try_from(value).ok();
            }
        } else {
            let mut value = 0usize;
            let mut any = false;
            while let Some(digit) = chars.get(index).and_then(|c| c.to_digit(10)) {
                any = true;
                value = value.saturating_mul(10).saturating_add(digit as usize);
                index += 1;
            }
            if any {
                width = Some(value);
            }
        }
        let mut precision: Option<usize> = None;
        if chars.get(index) == Some(&'.') {
            index += 1;
            if chars.get(index) == Some(&'*') {
                index += 1;
                let value = integer_of(&argument(args, &mut arg_index));
                if value >= 0 {
                    precision = usize::try_from(value).ok();
                }
            } else {
                let mut value = 0usize;
                while let Some(digit) = chars.get(index).and_then(|c| c.to_digit(10)) {
                    value = value.saturating_mul(10).saturating_add(digit as usize);
                    index += 1;
                }
                precision = Some(value);
            }
        }
        // SQLite accepts (and ignores) the C length modifiers `l` and `ll`.
        if chars.get(index) == Some(&'l') {
            index += 1;
            if chars.get(index) == Some(&'l') {
                index += 1;
            }
        }
        let conversion = chars.get(index).copied().unwrap_or('%');
        if conversion == '%' {
            out.push('%');
            crate::exec::executor::check_length(out.len())?;
            continue;
        }
        index += 1;
        if let Some(width) = width {
            crate::exec::executor::check_length(width)?;
        }
        if let Some(precision) = precision {
            crate::exec::executor::check_length(precision)?;
        }
        let value = argument(args, &mut arg_index);
        out.push_str(&format_conversion(
            &value, conversion, flags, width, precision,
        ));
        crate::exec::executor::check_length(out.len())?;
    }
    Ok(out)
}

fn format_conversion(
    value: &Value,
    conversion: char,
    flags: FormatFlags,
    width: Option<usize>,
    precision: Option<usize>,
) -> String {
    match conversion {
        'd' | 'i' => format_integer(value, 10, false, true, flags, width, precision),
        'u' => format_integer(value, 10, false, false, flags, width, precision),
        'x' => format_integer(value, 16, false, false, flags, width, precision),
        'X' => format_integer(value, 16, true, false, flags, width, precision),
        'o' => format_integer(value, 8, false, false, flags, width, precision),
        'f' | 'e' | 'E' | 'g' | 'G' => format_float(value, conversion, flags, width, precision),
        'c' => {
            let text = value.to_cli_string();
            pad_text(text.chars().take(1).collect(), flags, width)
        }
        'q' => pad_text(quote_field(value, false), flags, width),
        'Q' => pad_text(quote_field(value, true), flags, width),
        'w' => pad_text(quote_json(value), flags, width),
        // `%b` renders nothing in SQLite 3.55 for ordinary values.
        'b' => pad_text(String::new(), flags, width),
        // `%s`, `%z` and anything unknown render as text.
        _ => {
            let text = value.to_cli_string();
            let text = match precision {
                Some(precision) => text.chars().take(precision).collect(),
                None => text,
            };
            pad_text(text, flags, width)
        }
    }
}

fn quote_field(value: &Value, with_quotes: bool) -> String {
    match value {
        Value::Null => {
            if with_quotes {
                "NULL".to_owned()
            } else {
                "(NULL)".to_owned()
            }
        }
        other => {
            // SQLite's %q/%Q use the C-string text form, which stops at the
            // first embedded NUL (important for blob inputs).
            let raw = other.to_cli_string();
            let text = raw.split('\0').next().unwrap_or("").replace('\'', "''");
            if with_quotes {
                format!("'{text}'")
            } else {
                text
            }
        }
    }
}

fn quote_json(value: &Value) -> String {
    match value {
        Value::Null => "(NULL)".to_owned(),
        other => other.to_cli_string().replace('"', "\"\""),
    }
}

fn pad_text(body: String, flags: FormatFlags, width: Option<usize>) -> String {
    let length = body.chars().count();
    let Some(width) = width.filter(|width| *width > length) else {
        return body;
    };
    let padding = " ".repeat(width - length);
    if flags.left {
        body + &padding
    } else {
        padding + &body
    }
}

fn to_digits(mut value: u64, base: u32, upper: bool) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        let digit = (value % u64::from(base)) as u32;
        digits.push(char::from_digit(digit, base).unwrap_or('?'));
        value /= u64::from(base);
    }
    digits.reverse();
    let text: String = digits.into_iter().collect();
    if upper { text.to_uppercase() } else { text }
}

fn group_digits(digits: &str) -> String {
    let mut out = String::new();
    let length = digits.len();
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (length - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(character);
    }
    out
}

fn pad_number(
    prefix: &str,
    digits: &str,
    flags: FormatFlags,
    width: Option<usize>,
    has_precision: bool,
) -> String {
    let length = prefix.chars().count() + digits.chars().count();
    let padding = width.unwrap_or(0).saturating_sub(length);
    if padding == 0 {
        return format!("{prefix}{digits}");
    }
    if flags.left {
        return format!("{prefix}{digits}{}", " ".repeat(padding));
    }
    if flags.zero && !has_precision {
        return format!("{prefix}{}{digits}", "0".repeat(padding));
    }
    format!("{}{prefix}{digits}", " ".repeat(padding))
}

fn format_integer(
    value: &Value,
    base: u32,
    upper: bool,
    signed: bool,
    flags: FormatFlags,
    width: Option<usize>,
    precision: Option<usize>,
) -> String {
    let integer = integer_of(value);
    let negative = signed && integer < 0;
    let magnitude = if signed {
        integer.unsigned_abs()
    } else {
        integer as u64
    };
    let mut digits = to_digits(magnitude, base, upper);
    if let Some(precision) = precision {
        while digits.len() < precision {
            digits.insert(0, '0');
        }
    }
    if flags.comma && base == 10 {
        digits = group_digits(&digits);
    }
    let mut prefix = String::new();
    if negative {
        prefix.push('-');
    } else if signed {
        if flags.plus {
            prefix.push('+');
        } else if flags.space {
            prefix.push(' ');
        }
    }
    if flags.alternate {
        match (base, upper) {
            (16, false) if magnitude != 0 => prefix.push_str("0x"),
            (16, true) if magnitude != 0 => prefix.push_str("0X"),
            (8, _) if !digits.starts_with('0') => prefix.push('0'),
            _ => {}
        }
    }
    pad_number(&prefix, &digits, flags, width, precision.is_some())
}

fn format_float(
    value: &Value,
    conversion: char,
    flags: FormatFlags,
    width: Option<usize>,
    precision: Option<usize>,
) -> String {
    let number = real_of(value);
    let precision = precision.unwrap_or(6);
    let negative = number.is_sign_negative() && !number.is_nan();
    let magnitude = number.abs();
    let body = match conversion {
        'f' => fixed_body(magnitude, precision),
        'e' => exp_body(magnitude, precision, false),
        'E' => exp_body(magnitude, precision, true),
        'g' => general_body(magnitude, precision, false, flags.alternate),
        'G' => general_body(magnitude, precision, true, flags.alternate),
        _ => unreachable!("only float conversions reach here"),
    };
    let mut prefix = String::new();
    if negative {
        prefix.push('-');
    } else if flags.plus {
        prefix.push('+');
    } else if flags.space {
        prefix.push(' ');
    }
    pad_number(&prefix, &body, flags, width, false)
}

fn round_half_away(value: f64, precision: usize) -> f64 {
    let scale = 10f64.powi(i32::try_from(precision).unwrap_or(i32::MAX));
    if scale.is_finite() && (value * scale).is_finite() {
        (value * scale).round() / scale
    } else {
        value
    }
}

fn fixed_body(value: f64, precision: usize) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return "Inf".to_owned();
    }
    let rounded = round_half_away(value, precision);
    if rounded.is_finite() {
        format!("{rounded:.precision$}")
    } else {
        format!("{value:.precision$}")
    }
}

fn exp_body(value: f64, precision: usize, upper: bool) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return "Inf".to_owned();
    }
    let (mantissa, exponent) = if value == 0.0 {
        (0.0, 0)
    } else {
        let mut exponent = value.log10().floor() as i32;
        let mut mantissa = value / 10f64.powi(exponent);
        while mantissa >= 10.0 {
            mantissa /= 10.0;
            exponent += 1;
        }
        while mantissa < 1.0 {
            mantissa *= 10.0;
            exponent -= 1;
        }
        let rounded = round_half_away(mantissa, precision);
        if rounded >= 10.0 {
            (rounded / 10.0, exponent + 1)
        } else {
            (rounded, exponent)
        }
    };
    let marker = if upper { 'E' } else { 'e' };
    let sign = if exponent < 0 { '-' } else { '+' };
    format!(
        "{mantissa:.precision$}{marker}{sign}{:02}",
        exponent.unsigned_abs()
    )
}

fn strip_zeros(text: String) -> String {
    if !text.contains('.') {
        return text;
    }
    let trimmed = text.trim_end_matches('0');
    trimmed.trim_end_matches('.').to_owned()
}

pub(super) fn general_body(value: f64, precision: usize, upper: bool, alternate: bool) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return "Inf".to_owned();
    }
    let precision = precision.max(1);
    let exponent = if value == 0.0 {
        0
    } else {
        value.abs().log10().floor() as i32
    };
    if exponent >= -4 && exponent < i32::try_from(precision).unwrap_or(i32::MAX) {
        let decimals = usize::try_from((precision as i32 - 1 - exponent).max(0)).unwrap_or(0);
        let text = fixed_body(value, decimals);
        if alternate { text } else { strip_zeros(text) }
    } else {
        let text = exp_body(value, precision - 1, upper);
        if alternate {
            return text;
        }
        match text.find(['e', 'E']) {
            Some(position) => {
                let (mantissa, exponent) = text.split_at(position);
                format!("{}{exponent}", strip_zeros(mantissa.to_owned()))
            }
            None => text,
        }
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        let _ = write!(out, "{byte:02X}");
    }
    out
}
