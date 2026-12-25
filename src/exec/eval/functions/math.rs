//! Mathematical functions.

use crate::error::{Error, Result};
use crate::storage::record::{Affinity, Value};

use super::super::{numeric, real_result};

/// A numeric view of a value for the math functions.
///
/// SQLite's math functions accept numbers and numeric text, but return NULL for
/// NULL, non-numeric text and blobs.
pub(super) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Null | Value::Blob(_) => None,
        Value::Integer(integer) => Some(*integer as f64),
        Value::Real(real) => Some(*real),
        Value::Text(_) => match value.apply_affinity(Affinity::Numeric) {
            Value::Integer(integer) => Some(integer as f64),
            Value::Real(real) => Some(real),
            _ => None,
        },
    }
}

/// A math function result: NaN becomes NULL, infinities are kept.
fn math_result(value: f64) -> Value {
    if value.is_nan() {
        Value::Null
    } else {
        Value::Real(value)
    }
}

fn unary(name: &str, args: &[Value], op: impl Fn(f64) -> f64) -> Result<Value> {
    match args {
        [value] => Ok(number(value).map_or(Value::Null, |number| math_result(op(number)))),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `abs()`.
pub(super) fn abs(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(match value {
            Value::Null => Value::Null,
            Value::Integer(integer) => match integer.checked_abs() {
                Some(value) => Value::Integer(value),
                None => return Err(Error::Message("integer overflow".to_owned())),
            },
            Value::Real(real) => real_result(real.abs()),
            // Text and blobs are treated as doubles, always REAL.
            Value::Text(_) | Value::Blob(_) => {
                Value::Real(numeric(value).map_or(0.0, |number| number.to_f64()).abs())
            }
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `round()`.
pub(super) fn round(name: &str, args: &[Value]) -> Result<Value> {
    fn normalize_zero(value: f64) -> f64 {
        // SQLite never returns -0.0 from round().
        if value == 0.0 { 0.0 } else { value }
    }
    match args {
        [value] => Ok(match numeric(value) {
            Some(number) => Value::Real(normalize_zero(number.to_f64().round())),
            None => Value::Null,
        }),
        [value, digits] => Ok(match (numeric(value), numeric(digits)) {
            (Some(number), Some(digits)) => {
                let digits = usize::try_from(digits.to_i64().clamp(0, 30)).unwrap_or(0);
                let rounded = if digits == 0 {
                    number.to_f64().round()
                } else {
                    // SQLite rounds the decimal representation, not the
                    // product of the value and a power of ten.
                    let text = format!("{:.digits$}", number.to_f64());
                    text.parse::<f64>().unwrap_or(0.0)
                };
                Value::Real(normalize_zero(rounded))
            }
            _ => Value::Null,
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `ceil()` and `ceiling()`.
pub(super) fn ceil(name: &str, args: &[Value]) -> Result<Value> {
    rounding(name, args, f64::ceil)
}

/// `floor()`.
pub(super) fn floor(name: &str, args: &[Value]) -> Result<Value> {
    rounding(name, args, f64::floor)
}

/// `trunc()`.
pub(super) fn trunc(name: &str, args: &[Value]) -> Result<Value> {
    rounding(name, args, f64::trunc)
}

/// One numeric argument, keeping SQLite's integer/real distinction.
enum NumericArg {
    Integer(i64),
    Real(f64),
}

fn numeric_arg(value: &Value) -> Option<NumericArg> {
    match value {
        Value::Null | Value::Blob(_) => None,
        Value::Integer(integer) => Some(NumericArg::Integer(*integer)),
        Value::Real(real) => Some(NumericArg::Real(*real)),
        Value::Text(text) => {
            let trimmed = text.trim();
            if let Ok(integer) = trimmed.parse::<i64>() {
                Some(NumericArg::Integer(integer))
            } else if trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
            {
                trimmed.parse::<f64>().ok().map(NumericArg::Real)
            } else {
                None
            }
        }
    }
}

/// `ceil`/`floor`/`trunc` return the integer unchanged for integer input and a
/// REAL for REAL input.
fn rounding(name: &str, args: &[Value], op: impl Fn(f64) -> f64) -> Result<Value> {
    match args {
        [value] => Ok(match numeric_arg(value) {
            None => Value::Null,
            Some(NumericArg::Integer(integer)) => Value::Integer(integer),
            Some(NumericArg::Real(real)) => math_result(op(real)),
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sqrt()`: NULL for negative inputs.
pub(super) fn sqrt(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, |value| {
        if value < 0.0 { f64::NAN } else { value.sqrt() }
    })
}

/// `exp()`.
pub(super) fn exp(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::exp)
}

/// `ln()`: NULL for non-positive inputs.
pub(super) fn ln(name: &str, args: &[Value]) -> Result<Value> {
    unary(
        name,
        args,
        |value| {
            if value <= 0.0 { f64::NAN } else { value.ln() }
        },
    )
}

/// `log10()`.
pub(super) fn log10(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, |value| {
        if value <= 0.0 {
            f64::NAN
        } else {
            value.log10()
        }
    })
}

/// `log2()`.
pub(super) fn log2(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, |value| {
        if value <= 0.0 { f64::NAN } else { value.log2() }
    })
}

/// `log()`: base 10 with one argument, arbitrary base with two.
#[allow(clippy::float_cmp)] // SQLite treats a base of exactly 1 as invalid.
pub(super) fn log(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(number(value).map_or(Value::Null, |value| {
            math_result(if value <= 0.0 {
                f64::NAN
            } else {
                value.log10()
            })
        })),
        [base, value] => Ok(match (number(base), number(value)) {
            (Some(base), Some(value)) if base > 0.0 && base != 1.0 && value > 0.0 => {
                math_result(value.ln() / base.ln())
            }
            _ => Value::Null,
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `pow()` and `power()`.
pub(super) fn pow(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [base, exponent] => Ok(match (number(base), number(exponent)) {
            (Some(base), Some(exponent)) => math_result(base.powf(exponent)),
            _ => Value::Null,
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `mod()`: floating point remainder.
pub(super) fn modulo(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [left, right] => Ok(match (number(left), number(right)) {
            (Some(left), Some(right)) => math_result(left % right),
            _ => Value::Null,
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `degrees()`.
pub(super) fn degrees(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::to_degrees)
}

/// `radians()`.
pub(super) fn radians(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::to_radians)
}

/// `pi()`.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn pi(_name: &str, _args: &[Value]) -> Result<Value> {
    Ok(Value::Real(std::f64::consts::PI))
}

/// `sin()`.
pub(super) fn sin(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::sin)
}

/// `cos()`.
pub(super) fn cos(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::cos)
}

/// `tan()`.
pub(super) fn tan(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::tan)
}

/// `asin()`.
pub(super) fn asin(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::asin)
}

/// `acos()`.
pub(super) fn acos(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::acos)
}

/// `atan()`.
pub(super) fn atan(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::atan)
}

/// `atan2()`.
pub(super) fn atan2(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [y, x] => Ok(match (number(y), number(x)) {
            (Some(y), Some(x)) => math_result(y.atan2(x)),
            _ => Value::Null,
        }),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sinh()`.
pub(super) fn sinh(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::sinh)
}

/// `cosh()`.
pub(super) fn cosh(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::cosh)
}

/// `tanh()`.
pub(super) fn tanh(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::tanh)
}

/// `asinh()`.
pub(super) fn asinh(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::asinh)
}

/// `acosh()`.
pub(super) fn acosh(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::acosh)
}

/// `atanh()`.
pub(super) fn atanh(name: &str, args: &[Value]) -> Result<Value> {
    unary(name, args, f64::atanh)
}
