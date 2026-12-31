//! General-purpose functions.

use std::cmp::Ordering;
use std::fmt::Write as _;

use crate::error::{Error, Result};
use crate::storage::record::Value;

use super::super::{numeric, truthy};

/// `coalesce()` and `ifnull()`.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn coalesce(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(args
        .iter()
        .find(|value| !value.is_null())
        .cloned()
        .unwrap_or(Value::Null))
}

/// `nullif()`.
pub(super) fn nullif(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [left, right] => Ok(if left.compare(right) == Some(Ordering::Equal) {
            Value::Null
        } else {
            left.clone()
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `typeof()`.
pub(super) fn type_of(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(Value::Text(
            match value {
                Value::Null => "null",
                Value::Integer(_) => "integer",
                Value::Real(_) => "real",
                Value::Text(_) => "text",
                Value::Blob(_) => "blob",
            }
            .to_owned(),
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// Multi-argument `min()` and `max()` (the aggregate forms are elsewhere).
pub(super) fn minmax(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() < 2 {
        return Err(Error::Function(name.to_owned()));
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let mut best = args[0].clone();
    for value in &args[1..] {
        let ordering = value.sort_cmp(&best);
        let replace = if name.eq_ignore_ascii_case("min") {
            ordering == Ordering::Less
        } else {
            ordering == Ordering::Greater
        };
        if replace {
            best = value.clone();
        }
    }
    Ok(if best.is_null() { Value::Null } else { best })
}

/// `quote()`.
pub(super) fn quote(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(Value::Text(quote_value(value))),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `hex()`.
pub(super) fn hex(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(Value::Text(hex_value(value))),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `iif()`.
pub(super) fn iif(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() < 2 {
        return Err(Error::FunctionArity(name.to_owned()));
    }
    let mut i = 0;
    while i + 1 < args.len() {
        if truthy(&args[i]) {
            return Ok(args[i + 1].clone());
        }
        i += 2;
    }
    if i < args.len() {
        Ok(args[i].clone())
    } else {
        Ok(Value::Null)
    }
}

/// SQLite's `quote()` representation of a value.
fn quote_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Real(real) if real.is_infinite() => {
            if *real < 0.0 {
                "-9.0e+999".to_owned()
            } else {
                "9.0e+999".to_owned()
            }
        }
        Value::Integer(_) | Value::Real(_) => value.to_cli_string(),
        // SQLite renders text as a C string: the part before any NUL.
        Value::Text(text) => format!("'{}'", super::super::c_text(text).replace('\'', "''")),
        Value::Blob(blob) => {
            let mut out = String::from("X'");
            for byte in blob {
                let _ = write!(out, "{byte:02X}");
            }
            out.push('\'');
            out
        }
    }
}

/// Uppercase hex of a value's bytes.
fn hex_value(value: &Value) -> String {
    let bytes: Vec<u8> = match value {
        Value::Null => return String::new(),
        // Text is hexed as stored, in the database encoding.
        Value::Text(text) => crate::storage::record::encode_text(
            text,
            crate::storage::record::current_text_encoding(),
        ),
        Value::Blob(blob) => blob.clone(),
        other => other.to_cli_string().into_bytes(),
    };
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02X}");
        out
    })
}

/// `sign()`: -1, 0 or 1 for numbers; NULL for NULL and non-numeric values.
pub(super) fn sign(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(match super::math::number(value) {
            None => Value::Null,
            Some(number) if number < 0.0 => Value::Integer(-1),
            Some(number) if number > 0.0 => Value::Integer(1),
            Some(_) => Value::Integer(0),
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `likelihood()`: a hint that returns its first argument.
pub(super) fn likelihood(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value, weight] => {
            let weight = numeric(weight).map_or(0.0, |number| number.to_f64());
            if !(0.0..=1.0).contains(&weight) {
                return Err(Error::Message(
                    "second argument to likelihood() must be a constant between 0.0 and 1.0"
                        .to_owned(),
                ));
            }
            Ok(value.clone())
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `likely()`: `likelihood(X, 0.9375)`.
pub(super) fn likely(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(value.clone()),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `unlikely()`: `likelihood(X, 0.0625)`.
pub(super) fn unlikely(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(value.clone()),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sqlite_version()`: the SQLite version this engine targets.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn sqlite_version(_name: &str, _args: &[Value]) -> Result<Value> {
    Ok(Value::Text("3.55.0".to_owned()))
}

/// `sqlite_source_id()`: identifies the source this engine was built from.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn sqlite_source_id(_name: &str, _args: &[Value]) -> Result<Value> {
    Ok(Value::Text(
        "2026-12-07 14:18:39 c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985".to_owned(),
    ))
}

/// `sqlite_compileoption_used(X)`: whether the build used the named option.
pub(super) fn sqlite_compileoption_used(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(Value::Integer(i64::from(crate::compile_options::used(
            &value.to_cli_string(),
        )))),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sqlite_compileoption_get(N)`: the Nth compile option, or NULL.
pub(super) fn sqlite_compileoption_get(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            let index = numeric(value).map_or(0, |number| number.to_i64());
            let option = usize::try_from(index)
                .ok()
                .and_then(crate::compile_options::get);
            Ok(option.map_or(Value::Null, |option| Value::Text(option.to_owned())))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sqlite_log(CODE, MESSAGE)`: a debugging no-op that always returns NULL.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn sqlite_log(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [_, _] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sqlite_offset(X)`: the file offset of a column value.
///
/// The expression evaluator has no access to where a column's bytes live in
/// the database file, so this only implements the non-column cases SQLite
/// reports as NULL.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn sqlite_offset(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `unknown(X)`: an argument marker that always evaluates to NULL.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn unknown(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `subtype(X)`: the JSON subtype of a value.
///
/// [`Value`] does not carry subtypes, so every value reports 0 (no subtype).
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn subtype(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [_] => Ok(Value::Integer(0)),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `changes()`: rows changed by the most recent INSERT, UPDATE or DELETE.
pub(super) fn changes(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [] => Ok(Value::Integer(
            crate::exec::eval::connection_stats().changes,
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `total_changes()`: rows changed since the connection opened.
pub(super) fn total_changes(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [] => Ok(Value::Integer(
            crate::exec::eval::connection_stats().total_changes,
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `last_insert_rowid()`: the rowid of the most recent insert.
pub(super) fn last_insert_rowid(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [] => Ok(Value::Integer(
            crate::exec::eval::connection_stats().last_insert_rowid,
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `load_extension()`: shared-library loading is not supported.
pub(super) fn load_extension(_name: &str, _args: &[Value]) -> Result<Value> {
    if !crate::host_functions_enabled() {
        return Err(Error::Message("host function is disabled in this context".to_owned()));
    }
    Err(Error::Unsupported("load_extension()"))
}
