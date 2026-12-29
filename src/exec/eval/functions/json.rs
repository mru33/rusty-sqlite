//! JSON scalar functions (`json_*`).
//!
//! Values are parsed into a small tree that keeps object member order and the
//! original text of numbers, then rendered back as compact JSON.
//!
//! Subtypes are not modelled by [`Value`], so a JSON value produced by another
//! JSON function is treated as ordinary text when passed back in. The
//! `jsonb_*` variants live in [`super::jsonb`]; the `->`/`->>` operators are
//! evaluated by [`arrow`].

use std::fmt::Write as _;

use crate::error::{Error, Result};
use crate::storage::record::Value;

/// A parse result: the value, or the 1-based error position.
type Parse<T> = std::result::Result<T, usize>;

/// A parsed JSON value.
#[derive(Clone, Debug)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    /// Numbers keep their source text so `json('1e2')` stays `1e2`.
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

fn malformed() -> Error {
    Error::Message("malformed JSON".to_owned())
}

pub(crate) fn bad_path(path: &str) -> Error {
    Error::Message(format!("bad JSON path: '{path}'"))
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

struct JsonParser {
    chars: Vec<char>,
    index: usize,
}

pub(crate) fn parse_json(text: &str) -> Parse<Json> {
    let mut parser = JsonParser {
        chars: text.chars().collect(),
        index: 0,
    };
    parser.skip_whitespace();
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.index != parser.chars.len() {
        return Err(parser.index + 1);
    }
    Ok(value)
}

impl JsonParser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.index += 1;
        Some(character)
    }

    fn skip_whitespace(&mut self) {
        while self
            .peek()
            .is_some_and(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
        {
            self.index += 1;
        }
    }

    fn value(&mut self) -> Parse<Json> {
        match self.peek() {
            Some('{') => self.object(),
            Some('[') => self.array(),
            Some('"') => self.string().map(Json::String),
            Some('t') => self.literal("true", Json::Bool(true)),
            Some('f') => self.literal("false", Json::Bool(false)),
            Some('n') => self.literal("null", Json::Null),
            Some(c) if c == '-' || c.is_ascii_digit() => self.number(),
            _ => Err(self.index + 1),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Parse<Json> {
        for expected in word.chars() {
            if self.bump() != Some(expected) {
                return Err(self.index);
            }
        }
        Ok(value)
    }

    fn number(&mut self) -> Parse<Json> {
        let start = self.index;
        if self.peek() == Some('-') {
            self.index += 1;
        }
        match self.peek() {
            Some('0') => self.index += 1,
            Some('1'..='9') => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.index += 1;
                }
            }
            _ => return Err(start + 1),
        }
        if self.peek() == Some('.') {
            self.index += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(self.index + 1);
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.index += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.index += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.index += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(self.index + 1);
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.index += 1;
            }
        }
        Ok(Json::Number(self.chars[start..self.index].iter().collect()))
    }

    fn string(&mut self) -> Parse<String> {
        if self.bump() != Some('"') {
            return Err(self.index);
        }
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(self.index + 1),
                Some('"') => return Ok(out),
                Some('\\') => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('b') => out.push('\u{8}'),
                    Some('f') => out.push('\u{c}'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('u') => out.push(self.unicode_escape()?),
                    _ => return Err(self.index + 1),
                },
                Some(character) if (character as u32) < 0x20 => return Err(self.index),
                Some(character) => out.push(character),
            }
        }
    }

    fn hex4(&mut self) -> Parse<u32> {
        let mut code = 0u32;
        for _ in 0..4 {
            let Some(digit) = self.bump().and_then(|c| c.to_digit(16)) else {
                return Err(self.index + 1);
            };
            code = code * 16 + digit;
        }
        Ok(code)
    }

    fn unicode_escape(&mut self) -> Parse<char> {
        let code = self.hex4()?;
        if (0xD800..0xDC00).contains(&code) {
            // High surrogate: combine with a following low surrogate if any.
            if self.peek() == Some('\\') && self.chars.get(self.index + 1) == Some(&'u') {
                let saved = self.index;
                self.index += 2;
                let low = self.hex4()?;
                if (0xDC00..0xE000).contains(&low) {
                    let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    return Ok(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                }
                self.index = saved;
            }
            return Ok('\u{FFFD}');
        }
        Ok(char::from_u32(code).unwrap_or('\u{FFFD}'))
    }

    fn array(&mut self) -> Parse<Json> {
        self.index += 1; // '['
        self.skip_whitespace();
        let mut items = Vec::new();
        if self.peek() == Some(']') {
            self.index += 1;
            return Ok(Json::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.bump() {
                Some(',') => {}
                Some(']') => return Ok(Json::Array(items)),
                _ => return Err(self.index),
            }
        }
    }

    fn object(&mut self) -> Parse<Json> {
        self.index += 1; // '{'
        self.skip_whitespace();
        let mut members = Vec::new();
        if self.peek() == Some('}') {
            self.index += 1;
            return Ok(Json::Object(members));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some('"') {
                return Err(self.index + 1);
            }
            let key = self.string()?;
            self.skip_whitespace();
            if self.bump() != Some(':') {
                return Err(self.index + 1);
            }
            self.skip_whitespace();
            let value = self.value()?;
            members.push((key, value));
            self.skip_whitespace();
            match self.bump() {
                Some(',') => {}
                Some('}') => return Ok(Json::Object(members)),
                _ => return Err(self.index),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

pub(crate) fn render(value: &Json) -> String {
    let mut out = String::new();
    render_compact(value, &mut out);
    out
}

fn render_compact(value: &Json, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Number(text) => out.push_str(text),
        Json::String(text) => quote_string(text, out),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                render_compact(item, out);
            }
            out.push(']');
        }
        Json::Object(members) => {
            out.push('{');
            for (index, (key, member)) in members.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                quote_string(key, out);
                out.push(':');
                render_compact(member, out);
            }
            out.push('}');
        }
    }
}

fn quote_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn render_pretty(value: &Json, indent: &str, level: usize, out: &mut String) {
    match value {
        Json::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                push_indent(indent, level + 1, out);
                render_pretty(item, indent, level + 1, out);
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, level, out);
            out.push(']');
        }
        Json::Object(members) if !members.is_empty() => {
            out.push_str("{\n");
            for (index, (key, member)) in members.iter().enumerate() {
                push_indent(indent, level + 1, out);
                quote_string(key, out);
                out.push_str(": ");
                render_pretty(member, indent, level + 1, out);
                if index + 1 < members.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, level, out);
            out.push('}');
        }
        other => render_compact(other, out),
    }
}

fn push_indent(indent: &str, level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str(indent);
    }
}

/// Removes whitespace outside strings, keeping the original tokens.
fn minify(text: &str) -> String {
    let mut out = String::new();
    let mut in_string = false;
    let mut escaped = false;
    for character in text.chars() {
        if in_string {
            out.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
        } else if character == '"' {
            in_string = true;
            out.push(character);
        } else if !matches!(character, ' ' | '\t' | '\n' | '\r') {
            out.push(character);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) enum Step {
    Key(String),
    Index(usize),
    /// `[#-N]`: N from the end.
    FromEnd(usize),
}

/// Parses one path step at the start of `chars`, returning the step and how
/// many characters it consumed.
pub(crate) fn parse_path_step(chars: &[char]) -> Option<(Step, usize)> {
    match chars.first()? {
        '.' => {
            let mut index = 1;
            if chars.get(index) == Some(&'"') {
                let mut parser = JsonParser {
                    chars: chars[index..].to_vec(),
                    index: 0,
                };
                let key = parser.string().ok()?;
                index += parser.index;
                Some((Step::Key(key), index))
            } else {
                let start = index;
                while index < chars.len() && !matches!(chars[index], '.' | '[') {
                    index += 1;
                }
                if start == index {
                    return None;
                }
                Some((Step::Key(chars[start..index].iter().collect()), index))
            }
        }
        '[' => {
            let mut index = 1;
            if chars.get(index) == Some(&'#') {
                index += 1;
                if chars.get(index) == Some(&']') {
                    return Some((Step::FromEnd(0), index + 1));
                }
                if chars.get(index) != Some(&'-') {
                    return None;
                }
                index += 1;
                let start = index;
                while chars.get(index).is_some_and(char::is_ascii_digit) {
                    index += 1;
                }
                if start == index || chars.get(index) != Some(&']') {
                    return None;
                }
                let distance: usize = chars[start..index]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .ok()?;
                Some((Step::FromEnd(distance), index + 1))
            } else {
                let start = index;
                if chars.get(index) == Some(&'-') {
                    index += 1;
                }
                while chars.get(index).is_some_and(char::is_ascii_digit) {
                    index += 1;
                }
                if start == index || chars.get(index) != Some(&']') {
                    return None;
                }
                let number: i64 = chars[start..index]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .ok()?;
                let value = usize::try_from(number).ok()?;
                Some((Step::Index(value), index + 1))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn parse_path(path: &str) -> Result<Vec<Step>> {
    let chars: Vec<char> = path.chars().collect();
    if chars.first() != Some(&'$') {
        return Err(bad_path(path));
    }
    let mut steps = Vec::new();
    let mut rest = &chars[1..];
    while !rest.is_empty() {
        let (step, consumed) = parse_path_step(rest).ok_or_else(|| bad_path(path))?;
        steps.push(step);
        rest = &rest[consumed..];
    }
    Ok(steps)
}

/// Maximum path nesting SQLite's JSON lookup allows.
const JSON_MAX_DEPTH: usize = 1000;

/// Outcome of walking a JSON path, mirroring `jsonLookupStep`.
enum Lookup<'a> {
    Found(&'a Json),
    NotFound,
    PathError,
    TooDeep,
}

/// Walks `path` through `root` one step at a time.
///
/// Like SQLite, a step is only validated once the walk reaches it, so
/// `'{}' -> '$[x]'` is simply "not found" (the root is not an array) while
/// `'[1]' -> '$[x]'` is a path error.
fn lookup<'a>(root: &'a Json, path: &str) -> Lookup<'a> {
    let chars: Vec<char> = path.chars().collect();
    let mut current = root;
    let mut index = 0;
    let mut depth = 0;
    loop {
        if index >= chars.len() {
            return Lookup::Found(current);
        }
        match chars[index] {
            '.' => {
                index += 1;
                let (key, next) = if chars.get(index) == Some(&'"') {
                    let mut parser = JsonParser {
                        chars: chars[index..].to_vec(),
                        index: 0,
                    };
                    let Ok(key) = parser.string() else {
                        return Lookup::PathError;
                    };
                    (key, index + parser.index)
                } else {
                    let start = index;
                    while index < chars.len() && !matches!(chars[index], '.' | '[') {
                        index += 1;
                    }
                    if start == index {
                        return Lookup::PathError;
                    }
                    (chars[start..index].iter().collect(), index)
                };
                let Json::Object(members) = current else {
                    return Lookup::NotFound;
                };
                let Some((_, value)) = members.iter().find(|(name, _)| name == &key) else {
                    return Lookup::NotFound;
                };
                current = value;
                index = next;
            }
            '[' => {
                let Json::Array(items) = current else {
                    return Lookup::NotFound;
                };
                let mut cursor = index + 1;
                let mut wanted: u64 = 0;
                while chars.get(cursor).is_some_and(char::is_ascii_digit) {
                    wanted = wanted
                        .saturating_mul(10)
                        .saturating_add(u64::from(chars[cursor] as u8 - b'0'));
                    cursor += 1;
                }
                if cursor < index + 2 || chars.get(cursor) != Some(&']') {
                    if chars.get(index + 1) != Some(&'#') {
                        return Lookup::PathError;
                    }
                    wanted = items.len() as u64;
                    cursor = index + 2;
                    if chars.get(cursor) == Some(&'-')
                        && chars.get(cursor + 1).is_some_and(char::is_ascii_digit)
                    {
                        let mut distance: u64 = 0;
                        cursor += 1;
                        while chars.get(cursor).is_some_and(char::is_ascii_digit) {
                            distance = distance
                                .saturating_mul(10)
                                .saturating_add(u64::from(chars[cursor] as u8 - b'0'));
                            cursor += 1;
                        }
                        if distance > wanted {
                            return Lookup::NotFound;
                        }
                        wanted -= distance;
                    }
                    if chars.get(cursor) != Some(&']') {
                        return Lookup::PathError;
                    }
                }
                let Ok(wanted) = usize::try_from(wanted) else {
                    return Lookup::NotFound;
                };
                let Some(value) = items.get(wanted) else {
                    return Lookup::NotFound;
                };
                current = value;
                index = cursor + 1;
            }
            _ => return Lookup::PathError,
        }
        depth += 1;
        if depth >= JSON_MAX_DEPTH {
            return Lookup::TooDeep;
        }
    }
}

/// Walks a full `$`-rooted path, mapping SQLite's lookup outcomes to a
/// value-or-not-found result.
fn lookup_path<'a>(document: &'a Json, path: &Value) -> Result<Option<&'a Json>> {
    let text = super::super::c_text(&path.to_cli_string()).to_owned();
    let Some(walk) = text.strip_prefix('$') else {
        return Err(bad_path(&text));
    };
    match lookup(document, walk) {
        Lookup::Found(found) => Ok(Some(found)),
        Lookup::NotFound => Ok(None),
        Lookup::PathError => Err(bad_path(&text)),
        Lookup::TooDeep => Err(Error::Message("JSON path too deep".to_owned())),
    }
}

/// The `->` and `->>` operators.
///
/// `as_text` selects `->>` (SQL values); otherwise `->` always produces JSON
/// text. A path that does not start with `$` is abbreviated the way SQLite
/// does it: an integer is an array index, an alphanumeric label is an object
/// key, `[...]` is used as-is and anything else becomes a quoted key.
pub(crate) fn arrow(value: &Value, path: &Value, as_text: bool) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let document = parse_argument(value)?;
    if path.is_null() {
        return Ok(Value::Null);
    }
    let path_text = super::super::c_text(&path.to_cli_string()).to_owned();
    let mut walk = path_text.clone();
    if !path_text.starts_with('$') {
        if matches!(path, Value::Integer(_)) {
            walk = String::from("[");
            if path_text.starts_with('-') {
                walk.push('#');
            }
            walk.push_str(&path_text);
            walk.push(']');
        } else if path_text
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            walk = format!(".{path_text}");
        } else if path_text.len() >= 3 && path_text.starts_with('[') && path_text.ends_with(']') {
            walk.clone_from(&path_text);
        } else {
            walk = format!(".\"{path_text}\"");
        }
    }
    let walk = walk.strip_prefix('$').unwrap_or(&walk);
    Ok(match lookup(&document, walk) {
        Lookup::Found(found) => {
            if as_text {
                json_to_sql(found)
            } else {
                Value::Text(render(found))
            }
        }
        Lookup::NotFound => Value::Null,
        Lookup::PathError => return Err(bad_path(&path_text)),
        Lookup::TooDeep => return Err(Error::Message("JSON path too deep".to_owned())),
    })
}

// ---------------------------------------------------------------------------
// Value conversion
// ---------------------------------------------------------------------------

fn json_from_sql(value: &Value) -> Result<Json> {
    match value {
        Value::Null => Ok(Json::Null),
        Value::Integer(_) | Value::Real(_) => Ok(Json::Number(value.to_cli_string())),
        Value::Text(text) => Ok(Json::String(text.clone())),
        Value::Blob(bytes) => super::jsonb::decode(bytes)
            .map(|value| super::jsonb::to_json(&value))
            .ok_or_else(|| Error::Message("JSON cannot hold BLOB values".to_owned())),
    }
}

fn number_value(text: &str) -> Value {
    if text.contains('.') || text.contains('e') || text.contains('E') {
        text.parse::<f64>()
            .map_or_else(|_| Value::Text(text.to_owned()), Value::Real)
    } else {
        match text.parse::<i64>() {
            Ok(integer) => Value::Integer(integer),
            Err(_) => text
                .parse::<f64>()
                .map_or_else(|_| Value::Text(text.to_owned()), Value::Real),
        }
    }
}

fn json_to_sql(value: &Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Integer(i64::from(*flag)),
        Json::Number(text) => number_value(text),
        Json::String(text) => Value::Text(text.clone()),
        Json::Array(_) | Json::Object(_) => Value::Text(render(value)),
    }
}

fn type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(true) => "true",
        Json::Bool(false) => "false",
        Json::Number(text) => {
            if text.contains('.') || text.contains('e') || text.contains('E') {
                "real"
            } else {
                "integer"
            }
        }
        Json::String(_) => "text",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

fn parse_argument(value: &Value) -> Result<Json> {
    match value {
        // A JSONB blob is already a parsed document.
        Value::Blob(bytes) => super::jsonb::decode(bytes)
            .map(|value| super::jsonb::to_json(&value))
            .ok_or_else(malformed),
        other => parse_json(&other.to_cli_string()).map_err(|_| malformed()),
    }
}

/// Renders the JSON array built by `json_group_array`.
pub(crate) fn group_array(items: &[Value]) -> Result<Value> {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        values.push(json_from_sql(item)?);
    }
    Ok(Value::Text(render(&Json::Array(values))))
}

/// Renders the JSON object built by `json_group_object`.
pub(crate) fn group_object(pairs: &[(Value, Value)]) -> Result<Value> {
    let mut members = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        members.push((key.to_cli_string(), json_from_sql(value)?));
    }
    Ok(Value::Text(render(&Json::Object(members))))
}

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

/// `json()`: validates and minifies without changing any tokens.
pub(super) fn json(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            if let Value::Blob(bytes) = value {
                let document = super::jsonb::decode(bytes).ok_or_else(malformed)?;
                return Ok(Value::Text(render(&super::jsonb::to_json(&document))));
            }
            let text = value.to_cli_string();
            parse_json(&text).map_err(|_| malformed())?;
            Ok(Value::Text(minify(&text)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `json_valid()`.
pub(super) fn json_valid(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(validity(value)),
        [value, flags] => {
            let flags = super::super::numeric(flags).map_or(0, |number| number.to_i64());
            if !(1..=15).contains(&flags) {
                return Err(Error::Message(
                    "FLAGS parameter to json_valid() must be between 1 and 15".to_owned(),
                ));
            }
            if value.is_null() {
                return Ok(Value::Null);
            }
            let mut valid = false;
            if (flags & 0x03) != 0 {
                valid = parse_json(&value.to_cli_string()).is_ok();
            }
            if !valid && (flags & 0x0C) != 0 {
                if let Value::Blob(bytes) = value {
                    valid = super::jsonb::decode(bytes).is_some();
                }
            }
            Ok(Value::Integer(i64::from(valid)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn validity(value: &Value) -> Value {
    if value.is_null() {
        return Value::Null;
    }
    let valid = parse_json(&value.to_cli_string()).is_ok();
    Value::Integer(i64::from(valid))
}

/// `json_type()`.
pub(super) fn json_type(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let document = parse_argument(value)?;
            Ok(Value::Text(type_name(&document).to_owned()))
        }
        [value, path] => {
            if value.is_null() || path.is_null() {
                return Ok(Value::Null);
            }
            let document = parse_argument(value)?;
            Ok(
                lookup_path(&document, path)?.map_or(Value::Null, |selected| {
                    Value::Text(type_name(selected).to_owned())
                }),
            )
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `json_extract()`.
pub(super) fn json_extract(name: &str, args: &[Value]) -> Result<Value> {
    let Some((value, paths)) = args.split_first() else {
        return Err(Error::Function(name.to_owned()));
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let document = parse_argument(value)?;
    if paths.is_empty() {
        return Ok(Value::Null);
    }
    let mut selected = Vec::with_capacity(paths.len());
    for path in paths {
        if path.is_null() {
            return Ok(Value::Null);
        }
        let text = super::super::c_text(&path.to_cli_string()).to_owned();
        let Some(walk) = text.strip_prefix('$') else {
            return Err(bad_path(&text));
        };
        match lookup(&document, walk) {
            Lookup::Found(found) => {
                if paths.len() == 1 {
                    return Ok(json_to_sql(found));
                }
                selected.push(found.clone());
            }
            Lookup::NotFound => {
                if paths.len() == 1 {
                    return Ok(Value::Null);
                }
                selected.push(Json::Null);
            }
            Lookup::PathError => return Err(bad_path(&text)),
            Lookup::TooDeep => return Err(Error::Message("JSON path too deep".to_owned())),
        }
    }
    Ok(Value::Text(render(&Json::Array(selected))))
}

/// `json_quote()`.
pub(super) fn json_quote(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(match value {
            Value::Null => Value::Text("null".to_owned()),
            Value::Integer(_) | Value::Real(_) => Value::Text(value.to_cli_string()),
            Value::Text(text) => Value::Text(render(&Json::String(text.clone()))),
            Value::Blob(_) => {
                return Err(Error::Message("JSON cannot hold BLOB values".to_owned()));
            }
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `json_array()`.
pub(super) fn json_array(_name: &str, args: &[Value]) -> Result<Value> {
    let mut items = Vec::with_capacity(args.len());
    for arg in args {
        items.push(json_from_sql(arg)?);
    }
    Ok(Value::Text(render(&Json::Array(items))))
}

/// `json_object()`.
pub(super) fn json_object(_name: &str, args: &[Value]) -> Result<Value> {
    if !args.len().is_multiple_of(2) {
        return Err(Error::Message(
            "json_object() requires an even number of arguments".to_owned(),
        ));
    }
    let mut members = Vec::with_capacity(args.len() / 2);
    let (pairs, _) = args.as_chunks::<2>();
    for pair in pairs {
        let Value::Text(key) = &pair[0] else {
            return Err(Error::Message(
                "json_object() labels must be TEXT".to_owned(),
            ));
        };
        members.push((key.clone(), json_from_sql(&pair[1])?));
    }
    Ok(Value::Text(render(&Json::Object(members))))
}

/// `json_array_length()`.
pub(super) fn json_array_length(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let document = parse_argument(value)?;
            Ok(Value::Integer(array_length(&document)))
        }
        [value, path] => {
            if value.is_null() || path.is_null() {
                return Ok(Value::Null);
            }
            let document = parse_argument(value)?;
            Ok(
                lookup_path(&document, path)?.map_or(Value::Null, |selected| {
                    Value::Integer(array_length(selected))
                }),
            )
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn array_length(value: &Json) -> i64 {
    match value {
        Json::Array(items) => items.len() as i64,
        _ => 0,
    }
}

/// `json_patch()` over a document and a patch document.
pub(super) fn json_patch(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [target, patch] => {
            if target.is_null() || patch.is_null() {
                return Ok(Value::Null);
            }
            let target = parse_argument(target)?;
            let patch = parse_argument(patch)?;
            let merged = merge_patch(target, &patch);
            Ok(Value::Text(render(&merged)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn merge_patch(target: Json, patch: &Json) -> Json {
    let Json::Object(changes) = patch else {
        return patch.clone();
    };
    let mut members = match target {
        Json::Object(members) => members,
        _ => Vec::new(),
    };
    for (key, value) in changes {
        if matches!(value, Json::Null) {
            members.retain(|(name, _)| name != key);
            continue;
        }
        match members.iter().position(|(name, _)| name == key) {
            // Existing members keep their position.
            Some(index) => {
                let existing = std::mem::replace(&mut members[index].1, Json::Null);
                members[index].1 = merge_patch(existing, value);
            }
            None => members.push((key.clone(), merge_patch(Json::Null, value))),
        }
    }
    Json::Object(members)
}

/// `json_pretty()`.
pub(super) fn json_pretty(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => pretty(value),
        [value, indent] => {
            let indent = if indent.is_null() {
                "    ".to_owned()
            } else {
                indent.to_cli_string()
            };
            match value {
                Value::Null => Ok(Value::Null),
                other => {
                    let document = parse_argument(other)?;
                    let mut out = String::new();
                    render_pretty(&document, &indent, 0, &mut out);
                    Ok(Value::Text(out))
                }
            }
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn pretty(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let document = parse_argument(value)?;
    let mut out = String::new();
    render_pretty(&document, "    ", 0, &mut out);
    Ok(Value::Text(out))
}

/// `json_error_position()`.
pub(super) fn json_error_position(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let text = value.to_cli_string();
            Ok(Value::Integer(match parse_json(&text) {
                Ok(_) => 0,
                Err(position) => position as i64,
            }))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `json_remove()`.
pub(super) fn json_remove(name: &str, args: &[Value]) -> Result<Value> {
    let Some((value, paths)) = args.split_first() else {
        return Err(Error::Function(name.to_owned()));
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let mut document = parse_argument(value)?;
    for path in paths {
        let text = path.to_cli_string();
        let chars: Vec<char> = text.chars().collect();
        if chars.first() != Some(&'$') {
            return Err(bad_path(&text));
        }
        let rest = &chars[1..];
        if rest.is_empty() {
            // A bare `$` path targets the document root: removing it
            // yields NULL, and later paths are not processed.
            return Ok(Value::Null);
        }
        remove_chars(&mut document, rest, &text)?;
    }
    Ok(Value::Text(render(&document)))
}

fn remove_chars(document: &mut Json, path: &[char], original: &str) -> Result<bool> {
    match path[0] {
        '.' => {
            let (step, consumed) = parse_path_step(path).ok_or_else(|| bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(false);
            };
            let rest = &path[consumed..];
            let Json::Object(members) = document else {
                return Ok(false);
            };
            let Some(index) = members.iter().position(|(name, _)| name == &key) else {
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
            let Json::Array(items) = document else {
                return Ok(false);
            };
            let (step, consumed) = parse_path_step(path).ok_or_else(|| bad_path(original))?;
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
        _ => Err(bad_path(original)),
    }
}

/// How `json_set`-family functions treat an existing value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EditMode {
    Set,
    Insert,
    Replace,
}

/// `json_set()`, `json_insert()` and `json_replace()`.
pub(super) fn json_edit(name: &str, args: &[Value]) -> Result<Value> {
    let mode = match name.to_ascii_lowercase().as_str() {
        "json_insert" => EditMode::Insert,
        "json_replace" => EditMode::Replace,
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
    let mut document = parse_argument(value)?;
    let (pairs, _) = rest.as_chunks::<2>();
    for pair in pairs {
        let path = pair[0].to_cli_string();
        let chars: Vec<char> = path.chars().collect();
        if chars.first() != Some(&'$') {
            return Err(bad_path(&path));
        }
        let new_value = json_from_sql(&pair[1])?;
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
    Ok(Value::Text(render(&document)))
}

/// `json_array_insert()`: inserts a value at an array index, shifting the
/// following elements right.
pub(super) fn json_array_insert(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value, path, new_value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            if path.is_null() {
                return Ok(value.clone());
            }
            let path = path.to_cli_string();
            let mut document = parse_argument(value)?;
            let chars: Vec<char> = path.chars().collect();
            if chars.first() != Some(&'$') {
                return Err(bad_path(&path));
            }
            let rest = &chars[1..];
            let new_value = json_from_sql(new_value)?;
            if rest.is_empty() {
                return Err(Error::Message(format!("not an array element: '{path}'")));
            }
            array_insert_chars(&mut document, rest, &path, new_value)?;
            Ok(Value::Text(render(&document)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// Walks `path` (creating missing containers like `json_set` does) and
/// inserts `value` before the element named by the final path step.
fn array_insert_chars(
    document: &mut Json,
    path: &[char],
    original: &str,
    value: Json,
) -> Result<bool> {
    match path[0] {
        '.' => {
            let (step, consumed) = parse_path_step(path).ok_or_else(|| bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(false);
            };
            let rest = &path[consumed..];
            let Json::Object(members) = document else {
                return Ok(false);
            };
            if let Some(index) = members.iter().position(|(name, _)| name == &key) {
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
                members.push((key, child));
                return Ok(true);
            }
            Ok(false)
        }
        '[' => {
            let Json::Array(items) = document else {
                return Ok(false);
            };
            let (step, consumed) = parse_path_step(path).ok_or_else(|| bad_path(original))?;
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
        _ => Err(bad_path(original)),
    }
}

fn empty_for_char(first: char) -> Json {
    if first == '.' {
        Json::Object(Vec::new())
    } else {
        Json::Array(Vec::new())
    }
}

fn edit_chars(
    document: &mut Json,
    path: &[char],
    original: &str,
    value: Json,
    mode: EditMode,
) -> Result<bool> {
    match path[0] {
        '.' => {
            let (step, consumed) = parse_path_step(path).ok_or_else(|| bad_path(original))?;
            let Step::Key(key) = step else {
                return Ok(false);
            };
            let rest = &path[consumed..];
            let Json::Object(members) = document else {
                return Ok(false);
            };
            if let Some(index) = members.iter().position(|(name, _)| name == &key) {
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
                    members.push((key, value));
                    return Ok(true);
                }
                return Ok(false);
            }
            if mode != EditMode::Replace {
                let mut child = empty_for_char(rest[0]);
                if edit_chars(&mut child, rest, original, value, mode)? {
                    members.push((key, child));
                    return Ok(true);
                }
            }
            Ok(false)
        }
        '[' => {
            let Json::Array(items) = document else {
                return Ok(false);
            };
            let (step, consumed) = parse_path_step(path).ok_or_else(|| bad_path(original))?;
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
        _ => Err(bad_path(original)),
    }
}
