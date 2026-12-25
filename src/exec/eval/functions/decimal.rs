//! Arbitrary-precision decimal arithmetic, ported from SQLite's
//! `ext/misc/decimal.c`.
//!
//! The SQLite shell registers this extension for the `decimal`,
//! `decimal_add`, `decimal_sub`, `decimal_mul`, `decimal_cmp`, `decimal_exp`,
//! `decimal_pow2` and `decimal_sum` functions (and the `decimal` collation,
//! which the storage layer implements separately).

use std::fmt::Write as _;

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

use super::shell::value_i64;

/// SQLite's `SQLITE_DECIMAL_MAX_DIGIT`.
const DECIMAL_MAX_DIGIT: i32 = 10_000_000;

/// C's `isspace` in the default locale.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// A decimal number: sign, total digit count, fractional digit count and the
/// most-significant-first digit array.
#[derive(Clone, Debug)]
pub(super) struct Decimal {
    sign: bool,
    is_null: bool,
    n_digit: i32,
    n_frac: i32,
    a: Vec<u8>,
}

impl Decimal {
    /// Port of `decimalNewFromText`.
    #[allow(clippy::too_many_lines)]
    fn from_text(input: &[u8]) -> Option<Self> {
        let n = input.len();
        let mut sign = false;
        let mut digits: Vec<u8> = Vec::with_capacity(n + 1);
        let mut n_frac: i32 = 0;
        let mut i_exp: i32 = 0;
        let mut i = 0usize;

        while i < n && is_space(input[i]) {
            i += 1;
        }
        if i < n && input[i] == b'-' {
            sign = true;
            i += 1;
        } else if i < n && input[i] == b'+' {
            i += 1;
        }
        while i < n && input[i] == b'0' {
            i += 1;
        }
        while i < n {
            let c = input[i];
            if c.is_ascii_digit() {
                digits.push(c - b'0');
            } else if c == b'.' {
                n_frac = digits.len() as i32 + 1;
            } else if c == b'e' || c == b'E' {
                let mut j = i + 1;
                let mut neg = false;
                if j >= n {
                    break;
                }
                if input[j] == b'-' {
                    neg = true;
                    j += 1;
                } else if input[j] == b'+' {
                    j += 1;
                }
                while j < n && i_exp < 1_000_000 {
                    if input[j].is_ascii_digit() {
                        i_exp = i_exp.saturating_mul(10) + i32::from(input[j] - b'0');
                    }
                    j += 1;
                }
                if neg {
                    i_exp = -i_exp;
                }
                break;
            }
            i += 1;
        }
        let mut n_digit = digits.len() as i32;
        if n_frac != 0 {
            n_frac = n_digit - (n_frac - 1);
        }
        if i_exp > 0 {
            if n_frac > 0 {
                if i_exp <= n_frac {
                    n_frac -= i_exp;
                    i_exp = 0;
                } else {
                    i_exp -= n_frac;
                    n_frac = 0;
                }
            }
            if i_exp > 0 {
                let extra = i_exp as usize;
                digits.resize(digits.len() + extra, 0);
                n_digit += i_exp;
            }
        } else if i_exp < 0 {
            let mut exp = -i_exp;
            let n_extra = n_digit - n_frac - 1;
            if n_extra != 0 {
                if n_extra >= exp {
                    n_frac += exp;
                    exp = 0;
                } else {
                    exp -= n_extra;
                    n_frac = n_digit - 1;
                }
            }
            if exp > 0 {
                let mut expanded = vec![0u8; exp as usize];
                expanded.extend_from_slice(&digits);
                digits = expanded;
                n_digit += exp;
                n_frac += exp;
            }
        }
        if sign && digits.iter().all(|&digit| digit == 0) {
            sign = false;
        }
        if n_digit > DECIMAL_MAX_DIGIT {
            return None;
        }
        Some(Self {
            sign,
            is_null: false,
            n_digit,
            n_frac,
            a: digits,
        })
    }

    fn digit(&self, index: i32) -> u8 {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.a.get(index).copied())
            .unwrap_or(0)
    }

    fn set_digit(&mut self, index: i32, value: u8) {
        if let Ok(index) = usize::try_from(index) {
            if index >= self.a.len() {
                self.a.resize(index + 1, 0);
            }
            self.a[index] = value;
        }
    }

    /// Port of `decimalNewFromText("1.0", 3)` style constants.
    fn constant(text: &str) -> Self {
        Self::from_text(text.as_bytes()).expect("constant decimal fits")
    }

    /// Port of `decimal_new` from an SQL value.
    fn from_value(value: &Value, text_only: bool) -> Option<Self> {
        if text_only && matches!(value, Value::Real(_) | Value::Blob(_)) {
            let text = value.to_cli_string();
            return Self::from_text(text.as_bytes());
        }
        match value {
            Value::Null => None,
            Value::Integer(integer) => Self::from_text(integer.to_string().as_bytes()),
            Value::Real(real) => Self::from_double(*real),
            Value::Text(text) => Self::from_text(text.as_bytes()),
            Value::Blob(blob) => {
                if blob.len() != 8 {
                    return None;
                }
                let mut bits = 0u64;
                for &byte in blob {
                    bits = (bits << 8) | u64::from(byte);
                }
                Self::from_double(f64::from_bits(bits))
            }
        }
    }

    /// Port of `decimalFromDouble`.
    fn from_double(mut r: f64) -> Option<Self> {
        let is_neg = r < 0.0;
        if is_neg {
            r = -r;
        }
        let bits = r.to_bits() as i64;
        let (e, m) = if bits == 0 || bits == i64::MIN {
            (0i64, 0i64)
        } else {
            let mut exponent = bits >> 52;
            let mut mantissa = bits & ((1i64 << 52) - 1);
            if exponent == 0 {
                mantissa <<= 1;
            } else {
                mantissa |= 1i64 << 52;
            }
            while exponent < 1075 && mantissa > 0 && (mantissa & 1) == 0 {
                mantissa >>= 1;
                exponent += 1;
            }
            if is_neg {
                mantissa = -mantissa;
            }
            let exponent = exponent - 1075;
            if exponent > 971 {
                return Some(Self {
                    sign: false,
                    is_null: true,
                    n_digit: 0,
                    n_frac: 0,
                    a: Vec::new(),
                });
            }
            (exponent, mantissa)
        };
        let mut p_a = Self::from_text(m.to_string().as_bytes())?;
        let mut p_x = Self::pow2(e as i32)?;
        p_a.mul(&mut p_x);
        Some(p_a)
    }

    /// Port of `decimal_pow2`.
    fn pow2(mut n: i32) -> Option<Self> {
        if !(-20_000..=20_000).contains(&n) {
            return None;
        }
        let mut p_a = Self::constant("1.0");
        if n == 0 {
            return Some(p_a);
        }
        let mut p_x = if n > 0 {
            Self::constant("2.0")
        } else {
            n = -n;
            Self::constant("0.5")
        };
        loop {
            if n & 1 != 0 {
                p_a.mul(&mut p_x);
            }
            n >>= 1;
            if n == 0 {
                break;
            }
            let mut square = p_x.clone();
            p_x.mul(&mut square);
        }
        Some(p_a)
    }

    /// Port of `decimal_expand`.
    fn expand(&mut self, n_digit: i32, n_frac: i32) {
        let n_add_frac = n_frac - self.n_frac;
        let n_add_sig = (n_digit - self.n_digit) - n_add_frac;
        if n_add_frac == 0 && n_add_sig == 0 {
            return;
        }
        if n_digit + 1 > DECIMAL_MAX_DIGIT {
            return;
        }
        if n_add_sig < 0 || n_add_frac < 0 {
            return;
        }
        let old_digits = self.n_digit.max(0) as usize;
        let mut new_digits = vec![0u8; n_digit.max(0) as usize];
        let copy_len = old_digits.min(self.a.len());
        let start = n_add_sig as usize;
        if start + copy_len <= new_digits.len() {
            new_digits[start..start + copy_len].copy_from_slice(&self.a[..copy_len]);
        }
        self.a = new_digits;
        self.n_digit = old_digits as i32 + n_add_sig + n_add_frac;
        self.n_frac += n_add_frac;
    }

    /// Port of `decimal_add`: `self := self + other`.
    fn add(&mut self, other: &mut Self) {
        if self.is_null || other.is_null {
            self.is_null = true;
            return;
        }
        let mut n_sig = self.n_digit - self.n_frac;
        if n_sig != 0 && self.digit(0) == 0 {
            n_sig -= 1;
        }
        if n_sig < other.n_digit - other.n_frac {
            n_sig = other.n_digit - other.n_frac;
        }
        let n_frac = self.n_frac.max(other.n_frac);
        let n_digit = n_sig + n_frac + 1;
        self.expand(n_digit, n_frac);
        other.expand(n_digit, n_frac);
        if self.sign == other.sign {
            let mut carry = 0i32;
            for i in (0..n_digit).rev() {
                let x = i32::from(self.digit(i)) + i32::from(other.digit(i)) + carry;
                if x >= 10 {
                    carry = 1;
                    self.set_digit(i, (x - 10) as u8);
                } else {
                    carry = 0;
                    self.set_digit(i, x as u8);
                }
            }
        } else {
            let mut borrow = 0i32;
            let self_less = {
                let mut cmp = 0i32;
                for i in 0..n_digit {
                    let left = self.digit(i);
                    let right = other.digit(i);
                    if left != right {
                        cmp = i32::from(left) - i32::from(right);
                        break;
                    }
                }
                cmp < 0
            };
            let borrow_sign = self_less;
            if self_less {
                self.sign = !self.sign;
            }
            for i in (0..n_digit).rev() {
                let (minuend, subtrahend) = if borrow_sign {
                    (other.digit(i), self.digit(i))
                } else {
                    (self.digit(i), other.digit(i))
                };
                let x = i32::from(minuend) - i32::from(subtrahend) - borrow;
                if x < 0 {
                    self.set_digit(i, (x + 10) as u8);
                    borrow = 1;
                } else {
                    self.set_digit(i, x as u8);
                    borrow = 0;
                }
            }
        }
    }

    /// Port of `decimalMul`: `self := self * other`.
    fn mul(&mut self, other: &mut Self) {
        if self.is_null || other.is_null {
            return;
        }
        let sum_digit = self.n_digit + other.n_digit + 2;
        if sum_digit > DECIMAL_MAX_DIGIT {
            return;
        }
        let mut acc = vec![0u8; sum_digit.max(0) as usize];
        let min_frac = self.n_frac.min(other.n_frac);
        for i in (0..self.n_digit).rev() {
            let f = self.digit(i);
            let mut carry = 0i32;
            let mut k = i + other.n_digit - 1 + 3;
            let mut j = other.n_digit - 1;
            while j >= 0 {
                let x =
                    i32::from(acc[k as usize]) + i32::from(f) * i32::from(other.digit(j)) + carry;
                acc[k as usize] = (x % 10) as u8;
                carry = x / 10;
                j -= 1;
                k -= 1;
            }
            let x = i32::from(acc[k as usize]) + carry;
            acc[k as usize] = (x % 10) as u8;
            acc[(k - 1) as usize] += (x / 10) as u8;
        }
        self.a = acc;
        self.n_digit += other.n_digit + 2;
        self.n_frac += other.n_frac;
        self.sign ^= other.sign;
        while self.n_frac > min_frac && self.n_digit > 0 && self.digit(self.n_digit - 1) == 0 {
            self.n_frac -= 1;
            self.n_digit -= 1;
        }
    }

    /// Port of `decimal_round`.
    fn round(&mut self, mut n: i32) {
        if n < 1 || self.n_digit <= n {
            return;
        }
        let mut zeroes = 0i32;
        while zeroes < self.n_digit && self.digit(zeroes) == 0 {
            zeroes += 1;
        }
        n += zeroes;
        if self.n_digit <= n {
            return;
        }
        if self.digit(n) >= 5 {
            let mut i = 0;
            while i < n && self.digit(i) == 9 {
                i += 1;
            }
            if i == n {
                let old_digit = self.n_digit;
                self.expand(old_digit + 1, self.n_frac);
            }
            let last = self.digit(n - 1);
            self.set_digit(n - 1, last + 1);
            let mut i = n - 1;
            while i > 0 && self.digit(i) > 9 {
                self.set_digit(i, 0);
                let previous = self.digit(i - 1);
                self.set_digit(i - 1, previous + 1);
                i -= 1;
            }
        }
        for i in n..self.n_digit {
            self.set_digit(i, 0);
        }
    }

    /// Port of `decimal_result`: full decimal text.
    fn result_text(&mut self) -> String {
        if self.sign && (0..self.n_digit).all(|i| self.digit(i) == 0) {
            self.sign = false;
        }
        let mut out = String::new();
        if self.sign {
            out.push('-');
        }
        let mut n = self.n_digit - self.n_frac;
        if n <= 0 {
            out.push('0');
        }
        let mut j = 0i32;
        while n > 1 && self.digit(j) == 0 {
            j += 1;
            n -= 1;
        }
        while n > 0 {
            out.push(char::from(self.digit(j) + b'0'));
            j += 1;
            n -= 1;
        }
        if self.n_frac != 0 {
            out.push('.');
            loop {
                out.push(char::from(self.digit(j) + b'0'));
                j += 1;
                if j >= self.n_digit {
                    break;
                }
            }
        }
        out
    }

    /// Port of `decimal_result_sci`.
    fn result_sci(&mut self, mut n: i32) -> String {
        if n < 1 {
            n = 0;
        }
        let mut n_digit = self.n_digit;
        while n_digit > n && self.digit(n_digit - 1) == 0 {
            n_digit -= 1;
        }
        let mut n_zero = 0i32;
        while n_zero < n_digit && self.digit(n_zero) == 0 {
            n_zero += 1;
        }
        let mut n_frac = self.n_frac + (n_digit - self.n_digit);
        n_digit -= n_zero;
        let digits: Vec<u8> = if n_digit == 0 {
            n_frac = 0;
            vec![0]
        } else {
            (n_zero..n_zero + n_digit).map(|i| self.digit(i)).collect()
        };
        let n_digit = digits.len() as i32;
        let mut out = String::new();
        if self.sign {
            out.push('-');
        } else {
            out.push('+');
        }
        out.push(char::from(digits[0] + b'0'));
        out.push('.');
        if n_digit == 1 {
            out.push('0');
        } else {
            for &digit in &digits[1..] {
                out.push(char::from(digit + b'0'));
            }
        }
        let exp = n_digit - n_frac - 1;
        let _ = write!(out, "e{exp:+03}");
        out
    }
}

fn decimal_value(decimal: &mut Decimal) -> Value {
    if decimal.is_null {
        Value::Null
    } else {
        Value::Text(decimal.result_text())
    }
}

fn decimal_sci_value(decimal: &mut Decimal, n: i32) -> Value {
    if decimal.is_null {
        Value::Null
    } else {
        Value::Text(decimal.result_sci(n))
    }
}

/// SQLite's `decimal_cmp` helper.
fn compare(a: &mut Decimal, b: &mut Decimal) -> i32 {
    while a.n_frac > 0 && a.n_digit > 0 && a.digit(a.n_digit - 1) == 0 {
        a.n_digit -= 1;
        a.n_frac -= 1;
    }
    while b.n_frac > 0 && b.n_digit > 0 && b.digit(b.n_digit - 1) == 0 {
        b.n_digit -= 1;
        b.n_frac -= 1;
    }
    if a.sign != b.sign {
        return if a.sign { -1 } else { 1 };
    }
    let (a, b) = if a.sign { (b, a) } else { (a, b) };
    let mut i_a = 0i32;
    while i_a < a.n_digit - a.n_frac && a.digit(i_a) == 0 {
        i_a += 1;
    }
    let mut i_b = 0i32;
    while i_b < b.n_digit - b.n_frac && b.digit(i_b) == 0 {
        i_b += 1;
    }
    let left_sig = a.n_digit - a.n_frac - i_a;
    let right_sig = b.n_digit - b.n_frac - i_b;
    if left_sig != right_sig {
        return left_sig - right_sig;
    }
    let n = (a.n_digit - i_a).min(b.n_digit - i_b);
    for offset in 0..n {
        let difference = i32::from(a.digit(i_a + offset)) - i32::from(b.digit(i_b + offset));
        if difference != 0 {
            return difference;
        }
    }
    (a.n_digit - i_a) - (b.n_digit - i_b)
}

/// Extracts a 32-bit integer or reports the reference range error.
fn safe_int(value: &Value) -> Result<i32> {
    let ii = value_i64(value);
    if !(-2_147_483_648..=2_147_483_647).contains(&ii) {
        return Err(Error::Message(format!(
            "value {ii} is too large: range limit -2147483648..+2147483647"
        )));
    }
    Ok(ii as i32)
}

/// `decimal(X[,N])` and `decimal_exp(X[,N])`.
pub(super) fn decimal_fn(name: &str, args: &[Value]) -> Result<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let mut p = Decimal::from_value(&args[0], false);
    let mut n = 0i32;
    if args.len() == 2 {
        n = safe_int(&args[1])?;
        if n > 0
            && let Some(decimal) = p.as_mut()
        {
            decimal.round(n);
        }
    }
    let Some(decimal) = p.as_mut() else {
        return Ok(Value::Null);
    };
    if name.eq_ignore_ascii_case("decimal_exp") {
        Ok(decimal_sci_value(decimal, n))
    } else {
        Ok(decimal_value(decimal))
    }
}

/// `decimal_cmp(X,Y)`.
pub(super) fn decimal_cmp(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let (Some(mut a), Some(mut b)) = (
        Decimal::from_value(&args[0], true),
        Decimal::from_value(&args[1], true),
    ) else {
        return Ok(Value::Null);
    };
    // Overflow doubles produce an is_null decimal that represents 0 for
    // arithmetic, matching decimal.c's decimal_new/decimal_cmp behavior.
    a.is_null = false;
    b.is_null = false;
    let mut rc = compare(&mut a, &mut b);
    if rc < 0 {
        rc = -1;
    } else if rc > 0 {
        rc = 1;
    }
    Ok(Value::Integer(i64::from(rc)))
}

/// `decimal_add(X,Y)` and `decimal_sub(X,Y)`.
pub(super) fn decimal_add_sub(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let (Some(mut a), Some(mut b)) = (
        Decimal::from_value(&args[0], true),
        Decimal::from_value(&args[1], true),
    ) else {
        return Ok(Value::Null);
    };
    if name.eq_ignore_ascii_case("decimal_sub") {
        b.sign = !b.sign;
    }
    // Overflow doubles are NULL for decimal()/decimal_exp() but act as 0 in
    // arithmetic, so clear the overflow flag before computing.
    a.is_null = false;
    b.is_null = false;
    a.add(&mut b);
    Ok(decimal_value(&mut a))
}

/// `decimal_mul(X,Y)`.
pub(super) fn decimal_mul(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let (Some(mut a), Some(mut b)) = (
        Decimal::from_value(&args[0], true),
        Decimal::from_value(&args[1], true),
    ) else {
        return Ok(Value::Null);
    };
    a.is_null = false;
    b.is_null = false;
    a.mul(&mut b);
    Ok(decimal_value(&mut a))
}

/// `decimal_pow2(N)`.
pub(super) fn decimal_pow2(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Integer(_)] => {
            let n = safe_int(&args[0])?;
            let Some(mut p) = Decimal::pow2(n) else {
                return Ok(Value::Null);
            };
            Ok(decimal_sci_value(&mut p, 0))
        }
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// Running state of the `decimal_sum` aggregate.
#[derive(Clone, Debug, Default)]
pub struct DecimalSum {
    state: Option<Decimal>,
}

impl DecimalSum {
    pub fn new() -> Self {
        Self { state: None }
    }

    pub fn step(&mut self, value: &Value) {
        if self.state.is_none() {
            self.state = Some(Decimal {
                sign: false,
                is_null: false,
                n_digit: 1,
                n_frac: 0,
                a: vec![0],
            });
        }
        if value.is_null() {
            return;
        }
        let Some(mut argument) = Decimal::from_value(value, true) else {
            return;
        };
        if let Some(state) = self.state.as_mut() {
            state.add(&mut argument);
        }
    }

    pub fn finish(mut self) -> Value {
        match self.state.as_mut() {
            Some(state) => decimal_value(state),
            None => Value::Null,
        }
    }
}
