//! Record encoding: SQLite's row format.
//!
//! A record is a header of serial types followed by the values' bodies.
//! See <https://sqlite.org/fileformat2.html#record_format>.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::BTreeMap,
    rc::Rc,
};

use crate::{
    error::{Error, Result},
    storage::pager::TextEncoding,
};

use super::varint;

thread_local! {
    /// Text encoding of the database the current statement runs against.
    ///
    /// The executor installs it for the duration of a statement so comparison
    /// helpers that do not carry a [`crate::exec::eval::RowContext`] still
    /// compare text as SQLite does. Callers that do have a context use its
    /// encoding directly.
    static TEXT_ENCODING: Cell<TextEncoding> = const { Cell::new(TextEncoding::Utf8) };
}

/// Text encoding of the database the current statement runs against.
#[must_use]
pub fn current_text_encoding() -> TextEncoding {
    TEXT_ENCODING.with(Cell::get)
}

/// Installs `encoding` until the guard is dropped, restoring the previous one.
pub fn enter_text_encoding(encoding: TextEncoding) -> TextEncodingGuard {
    let previous = TEXT_ENCODING.with(|current| current.replace(encoding));
    TextEncodingGuard(previous)
}

/// Restores the previous text encoding when dropped.
pub struct TextEncodingGuard(TextEncoding);

impl Drop for TextEncodingGuard {
    fn drop(&mut self) {
        TEXT_ENCODING.with(|current| current.set(self.0));
    }
}

/// A host comparison function.
type CollationCallback = Rc<dyn Fn(&[u8], &[u8]) -> Ordering>;

/// A collation registered by the host at run time.
struct CustomCollation {
    /// Uppercase name as SQLite reports it, owned by the registry entry.
    name: Box<str>,
    compare: CollationCallback,
}

/// The host collation registry.
struct CollationRegistry {
    /// Next id to hand out. Ids are never reused, so an unregistered
    /// [`Collation::Custom`] handle can never alias a later registration.
    next_id: u32,
    /// Active collations keyed by their stable id. Iterating the map visits
    /// entries in registration order because ids increase monotonically.
    entries: BTreeMap<u32, CustomCollation>,
}

thread_local! {
    /// Registered custom collations by id. Removing an entry on
    /// unregistration drops its name and callback, and live
    /// [`Collation::Custom`] values then fall back to BINARY instead of
    /// calling a dangling callback.
    static CUSTOM_COLLATIONS: RefCell<CollationRegistry> = const {
        RefCell::new(CollationRegistry {
            next_id: 0,
            entries: BTreeMap::new(),
        })
    };
}

/// Registers a host collation under `name` and returns its handle.
///
/// A name that is already registered (case-insensitively) is replaced, so
/// existing handles start using the new callback.
pub fn register_collation(name: &str, compare: CollationCallback) -> Collation {
    CUSTOM_COLLATIONS.with(|registry| {
        let mut registry = registry.borrow_mut();
        if let Some(id) = registry
            .entries
            .iter()
            .find_map(|(&id, entry)| entry.name.eq_ignore_ascii_case(name).then_some(id))
        {
            if let Some(entry) = registry.entries.get_mut(&id) {
                entry.compare = compare;
            }
            return Collation::Custom(id);
        }
        let id = registry.next_id;
        registry.next_id = registry.next_id.wrapping_add(1);
        registry.entries.insert(
            id,
            CustomCollation {
                name: name.to_ascii_uppercase().into_boxed_str(),
                compare,
            },
        );
        Collation::Custom(id)
    })
}

/// Removes every host collation registered under `name`.
pub fn unregister_collation(name: &str) {
    CUSTOM_COLLATIONS.with(|registry| {
        registry
            .borrow_mut()
            .entries
            .retain(|_, entry| !entry.name.eq_ignore_ascii_case(name));
    });
}

/// Names of the host collations currently registered, in registration order.
#[must_use]
pub fn custom_collation_names() -> Vec<String> {
    CUSTOM_COLLATIONS.with(|registry| {
        registry
            .borrow()
            .entries
            .values()
            .map(|entry| entry.name.to_string())
            .collect()
    })
}

/// The callback of a registered collation, if it is still live.
///
/// Only clones the `Rc` callback: the name is never touched or copied on the
/// comparison hot path.
fn custom_collation_callback(id: u32) -> Option<CollationCallback> {
    CUSTOM_COLLATIONS.with(|registry| {
        registry
            .borrow()
            .entries
            .get(&id)
            .map(|entry| Rc::clone(&entry.compare))
    })
}

/// The name of a registered collation, if it is still live.
fn custom_collation_name(id: u32) -> Option<String> {
    CUSTOM_COLLATIONS.with(|registry| {
        registry
            .borrow()
            .entries
            .get(&id)
            .map(|entry| entry.name.to_string())
    })
}

/// The handle of a registered collation by name.
fn custom_collation_by_name(name: &str) -> Option<Collation> {
    CUSTOM_COLLATIONS.with(|registry| {
        registry
            .borrow()
            .entries
            .iter()
            .find_map(|(&id, entry)| {
                entry.name.eq_ignore_ascii_case(name).then_some(Collation::Custom(id))
            })
    })
}

/// A SQLite value (one of the five storage classes).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// A signed 64-bit integer.
    Integer(i64),
    /// An IEEE 754 double.
    Real(f64),
    /// UTF-8 text.
    Text(String),
    /// Arbitrary bytes.
    Blob(Vec<u8>),
}

/// Text comparison rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Collation {
    /// Raw byte comparison.
    #[default]
    Binary,
    /// ASCII case-insensitive comparison.
    NoCase,
    /// Like BINARY but ignoring trailing spaces.
    RTrim,
    /// Numeric comparison of decimal text (SQLite's `decimal` collation).
    Decimal,
    /// BINARY, except embedded digit runs compare as unsigned integers
    /// (SQLite's `uint` collation).
    Uint,
    /// A collation registered by the host at run time, by registry id.
    Custom(u32),
}

/// The built-in collations in the order SQLite registers them, which is the
/// order `PRAGMA collation_list` reports.
pub const BUILTIN_COLLATIONS: [Collation; 5] = [
    Collation::Decimal,
    Collation::Binary,
    Collation::NoCase,
    Collation::RTrim,
    Collation::Uint,
];

impl Collation {
    /// Resolves a collation name (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "BINARY" => Some(Self::Binary),
            "NOCASE" => Some(Self::NoCase),
            "RTRIM" => Some(Self::RTrim),
            "DECIMAL" => Some(Self::Decimal),
            "UINT" => Some(Self::Uint),
            _ => custom_collation_by_name(name),
        }
    }

    /// The name SQLite reports for this collation.
    #[must_use]
    pub fn name(self) -> Cow<'static, str> {
        match self {
            Self::Binary => Cow::Borrowed("BINARY"),
            Self::NoCase => Cow::Borrowed("NOCASE"),
            Self::RTrim => Cow::Borrowed("RTRIM"),
            Self::Decimal => Cow::Borrowed("decimal"),
            Self::Uint => Cow::Borrowed("uint"),
            Self::Custom(id) => custom_collation_name(id)
                .map_or(Cow::Borrowed("BINARY"), Cow::Owned),
        }
    }

    /// Compares two text values as bytes.
    #[must_use]
    pub fn compare(self, left: &[u8], right: &[u8]) -> Ordering {
        match self {
            Self::Binary => left.cmp(right),
            Self::RTrim => trim_end_spaces(left).cmp(trim_end_spaces(right)),
            Self::NoCase => nocase_compare(left, right),
            Self::Decimal => decimal_compare(left, right),
            Self::Uint => uint_compare(left, right),
            Self::Custom(id) => match custom_collation_callback(id) {
                Some(compare) => compare(left, right),
                // The collation was unregistered: fall back to BINARY.
                None => left.cmp(right),
            },
        }
    }

    /// Compares two text values the way SQLite does in a database using
    /// `encoding`.
    ///
    /// BINARY is a raw byte comparison of the text in the database encoding,
    /// so in a UTF-16 database it orders by UTF-16 bytes (which is not code
    /// point order). NOCASE and RTRIM work on the UTF-8 form.
    #[must_use]
    pub fn compare_text(self, left: &str, right: &str, encoding: TextEncoding) -> Ordering {
        match (self, encoding) {
            (Self::Binary, TextEncoding::Utf8) => left.as_bytes().cmp(right.as_bytes()),
            (Self::Binary, _) => encode_text(left, encoding).cmp(&encode_text(right, encoding)),
            (Self::RTrim, _) => {
                trim_end_spaces(left.as_bytes()).cmp(trim_end_spaces(right.as_bytes()))
            }
            (Self::NoCase, _) => nocase_compare(left.as_bytes(), right.as_bytes()),
            // The decimal and uint collations parse ASCII text; they work on
            // the UTF-8 form whatever the database encoding.
            (Self::Decimal, _) => decimal_compare(left.as_bytes(), right.as_bytes()),
            (Self::Uint, _) => uint_compare(left.as_bytes(), right.as_bytes()),
            // Host collations receive the UTF-8 text.
            (Self::Custom(id), _) => match custom_collation_callback(id) {
                Some(compare) => compare(left.as_bytes(), right.as_bytes()),
                None => left.as_bytes().cmp(right.as_bytes()),
            },
        }
    }
}

fn trim_end_spaces(mut bytes: &[u8]) -> &[u8] {
    while bytes.last() == Some(&b' ') {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn ascii_lower(byte: u8) -> u8 {
    byte.to_ascii_lowercase()
}

/// SQLite's NOCASE: ASCII folding that stops at a NUL in the left operand.
fn nocase_compare(left: &[u8], right: &[u8]) -> Ordering {
    let n = left.len().min(right.len());
    let mut index = 0;
    while index < n {
        if left[index] == 0 || ascii_lower(left[index]) != ascii_lower(right[index]) {
            break;
        }
        index += 1;
    }
    if index < n {
        let difference = i32::from(ascii_lower(left[index])) - i32::from(ascii_lower(right[index]));
        if difference != 0 {
            return difference.cmp(&0);
        }
    }
    left.len().cmp(&right.len())
}

/// A port of SQLite's `decimal.c` arbitrary-precision decimal, limited to
/// what the collating function needs.
///
/// `n_digit` and `n_frac` are signed like the C original so that malformed
/// text (for example a lone exponent) normalizes the same way.
struct Decimal {
    sign: bool,
    n_digit: i32,
    n_frac: i32,
    digits: Vec<u8>,
}

/// SQLite's `SQLITE_DECIMAL_MAX_DIGIT`.
const DECIMAL_MAX_DIGIT: i32 = 10_000_000;

/// C's `isspace` in the default locale.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

impl Decimal {
    /// Port of `decimalNewFromText`: parses as much of the text as a decimal
    /// number, or returns `None` when the C code would fail (too many digits).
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
                digits.resize(n_digit as usize + extra, 0);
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
                let extra = exp as usize;
                let old = n_digit.max(0) as usize;
                let mut expanded = vec![0u8; extra];
                expanded.extend_from_slice(&digits[..old]);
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
            n_digit,
            n_frac,
            digits,
        })
    }

    fn digit(&self, index: i32) -> u8 {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.digits.get(index).copied())
            .unwrap_or(0)
    }
}

/// Port of `decimal_cmp`: compares the magnitudes, with signs handled.
fn decimal_cmp(a: &mut Decimal, b: &mut Decimal) -> i32 {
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
    if a.sign {
        std::mem::swap(a, b);
    }
    let mut ia = 0;
    while ia < a.n_digit - a.n_frac && a.digit(ia) == 0 {
        ia += 1;
    }
    let mut ib = 0;
    while ib < b.n_digit - b.n_frac && b.digit(ib) == 0 {
        ib += 1;
    }
    let significant_a = a.n_digit - a.n_frac - ia;
    let significant_b = b.n_digit - b.n_frac - ib;
    if significant_a != significant_b {
        return significant_a - significant_b;
    }
    let n = (a.n_digit - ia).min(b.n_digit - ib);
    let mut rc = 0;
    for offset in 0..n {
        let difference = i32::from(a.digit(ia + offset)) - i32::from(b.digit(ib + offset));
        if difference != 0 {
            rc = difference;
            break;
        }
    }
    if rc == 0 {
        rc = (a.n_digit - ia) - (b.n_digit - ib);
    }
    rc
}

/// SQLite's `decimal` collation: compare text as decimal numbers.
fn decimal_compare(left: &[u8], right: &[u8]) -> Ordering {
    match (Decimal::from_text(left), Decimal::from_text(right)) {
        (Some(mut a), Some(mut b)) => decimal_cmp(&mut a, &mut b).cmp(&0),
        // The C collation treats an allocation/parse failure as equality.
        _ => Ordering::Equal,
    }
}

/// SQLite's `uint` collation: BINARY, except digit runs compare as unsigned
/// integers, ignoring leading zeros and any sign or decimal point.
fn uint_compare(left: &[u8], right: &[u8]) -> Ordering {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < left.len() && j < right.len() {
        let difference = i32::from(left[i]) - i32::from(right[j]);
        if left[i].is_ascii_digit() {
            if !right[j].is_ascii_digit() {
                return difference.cmp(&0);
            }
            while i < left.len() && left[i] == b'0' {
                i += 1;
            }
            while j < right.len() && right[j] == b'0' {
                j += 1;
            }
            let mut k = 0usize;
            while i + k < left.len()
                && left[i + k].is_ascii_digit()
                && j + k < right.len()
                && right[j + k].is_ascii_digit()
            {
                k += 1;
            }
            if i + k < left.len() && left[i + k].is_ascii_digit() {
                return Ordering::Greater;
            } else if j + k < right.len() && right[j + k].is_ascii_digit() {
                return Ordering::Less;
            }
            let ordering = left[i..i + k].cmp(&right[j..j + k]);
            if ordering != Ordering::Equal {
                return ordering;
            }
            i += k;
            j += k;
        } else if difference != 0 {
            return difference.cmp(&0);
        } else {
            i += 1;
            j += 1;
        }
    }
    (left.len() - i).cmp(&(right.len() - j))
}

/// Column affinity, per SQLite's type-name rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Affinity {
    /// No conversion (`BLOB` or no type).
    #[default]
    Blob,
    /// Convert numbers to text.
    Text,
    /// Convert text that looks numeric; keep integers and reals.
    Numeric,
    /// Like NUMERIC.
    Integer,
    /// Like NUMERIC, but force integers to reals.
    Real,
}

impl Affinity {
    /// Determines affinity from a declared type name.
    #[must_use]
    pub fn of_type(type_name: Option<&str>) -> Self {
        let Some(name) = type_name else {
            // Rule 3: no type specified means BLOB affinity.
            return Self::Blob;
        };
        let name = name.to_ascii_uppercase();
        if name.contains("INT") {
            Self::Integer
        } else if name.contains("CHAR") || name.contains("CLOB") || name.contains("TEXT") {
            Self::Text
        } else if name.contains("BLOB") {
            // Rule 3: a type containing "BLOB" means BLOB affinity. An
            // explicitly-given empty type name is not "no type" and falls
            // through to rule 5 (NUMERIC), matching SQLite.
            Self::Blob
        } else if name.contains("REAL") || name.contains("FLOA") || name.contains("DOUB") {
            Self::Real
        } else {
            Self::Numeric
        }
    }

    /// Whether this affinity is one of the numeric kinds.
    #[must_use]
    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Numeric | Self::Integer | Self::Real)
    }
}

/// Parses text that is entirely a number (surrounding whitespace allowed).
pub(crate) fn parse_full_number(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if !trimmed
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    // Rust's f64 parser accepts inf/infinity/nan tokens; SQLite does not.
    let after_sign = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if after_sign.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    if let Ok(value) = trimmed.parse::<i64>() {
        return Some(Value::Integer(value));
    }
    trimmed.parse::<f64>().ok().map(Value::Real)
}

/// Integral reals become integers for column affinity, as in
/// SQLite's `sqlite3VdbeIntegerAffinity`.
#[allow(clippy::float_cmp)]
pub(crate) fn normalize_number(value: Value) -> Value {
    match value {
        Value::Real(real) => {
            let integer = real as i64;
            if real >= i64::MIN as f64 && real < i64::MAX as f64 && real == integer as f64 {
                Value::Integer(integer)
            } else {
                Value::Real(real)
            }
        }
        other => other,
    }
}

/// Like [`normalize_number`], for CAST text to NUMERIC, which only converts
/// values below `2^51` exactly.
#[allow(clippy::float_cmp)]
pub(crate) fn normalize_cast_number(value: Value) -> Value {
    const MAX_EXACT: f64 = 2_251_798_813_685_248.0; // 2^51
    match value {
        Value::Real(real) => {
            let integer = real as i64;
            if real.abs() < MAX_EXACT
                && real == integer as f64
                && integer > i64::MIN
                && (integer != 0 || real >= 0.0)
            {
                Value::Integer(integer)
            } else {
                Value::Real(real)
            }
        }
        other => other,
    }
}

impl Value {
    /// Applies a column affinity, as SQLite does when storing a value.
    #[must_use]
    pub fn apply_affinity(&self, affinity: Affinity) -> Value {
        match affinity {
            Affinity::Blob => self.clone(),
            Affinity::Text => match self {
                Value::Integer(integer) => Value::Text(integer.to_string()),
                Value::Real(real) => Value::Text(format_real(*real)),
                other => other.clone(),
            },
            Affinity::Numeric | Affinity::Integer => match self {
                Value::Text(text) => {
                    parse_full_number(text).map_or_else(|| self.clone(), normalize_number)
                }
                Value::Real(_) => normalize_number(self.clone()),
                other => other.clone(),
            },
            Affinity::Real => match self {
                Value::Text(text) => match parse_full_number(text) {
                    Some(Value::Integer(integer)) => Value::Real(integer as f64),
                    Some(value) => value,
                    None => self.clone(),
                },
                Value::Integer(integer) => Value::Real(*integer as f64),
                other => other.clone(),
            },
        }
    }
}

impl Value {
    /// Compares two values using `collation` for text.
    ///
    /// Follows SQLite's storage class ordering (NULL < numbers < text < blob).
    /// Returns `None` when either value is NULL.
    #[must_use]
    pub fn compare_with(&self, other: &Self, collation: Collation) -> Option<Ordering> {
        self.compare_with_encoding(other, collation, current_text_encoding())
    }

    /// Like [`Value::compare_with`], comparing text as stored in a database
    /// with `encoding`.
    #[must_use]
    pub fn compare_with_encoding(
        &self,
        other: &Self,
        collation: Collation,
        encoding: TextEncoding,
    ) -> Option<Ordering> {
        if self.is_nan() || other.is_nan() {
            // SQLite treats NaN like NULL.
            return None;
        }
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            _ if self.class() != other.class() => Some(self.class().cmp(&other.class())),
            (Self::Text(left), Self::Text(right)) => {
                Some(collation.compare_text(left, right, encoding))
            }
            (Self::Blob(left), Self::Blob(right)) => Some(left.cmp(right)),
            _ => Some(compare_numbers(self, other)),
        }
    }

    /// Total order for sorting with `collation`: NULL and NaN sort first.
    #[must_use]
    pub fn sort_cmp_with(&self, other: &Self, collation: Collation) -> Ordering {
        self.sort_cmp_with_encoding(other, collation, current_text_encoding())
    }

    /// Like [`Value::sort_cmp_with`], comparing text as stored in a database
    /// with `encoding`.
    #[must_use]
    pub fn sort_cmp_with_encoding(
        &self,
        other: &Self,
        collation: Collation,
        encoding: TextEncoding,
    ) -> Ordering {
        let self_null = self.is_null() || self.is_nan();
        let other_null = other.is_null() || other.is_nan();
        match (self_null, other_null) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => self
                .compare_with_encoding(other, collation, encoding)
                .unwrap_or(Ordering::Equal),
        }
    }

    /// Whether this value is SQL NULL.
    #[must_use]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Whether this value is a NaN real (which SQLite treats as NULL).
    #[must_use]
    pub fn is_nan(&self) -> bool {
        matches!(self, Self::Real(real) if real.is_nan())
    }

    /// Renders the value the way the `sqlite3` shell does in list mode.
    #[must_use]
    pub fn to_cli_string(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Integer(value) => value.to_string(),
            Self::Real(value) => format_real(*value),
            Self::Text(value) => value.clone(),
            Self::Blob(value) => String::from_utf8_lossy(value).into_owned(),
        }
    }

    /// Compares two values with SQLite's storage class ordering
    /// (NULL < numbers < text < blob). Returns `None` when either is NULL.
    #[must_use]
    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        self.compare_with(other, Collation::Binary)
    }

    /// Total order for sorting: NULL sorts before every other value.
    #[must_use]
    pub fn sort_cmp(&self, other: &Self) -> Ordering {
        self.sort_cmp_with(other, Collation::Binary)
    }

    /// Storage class rank: NULL < numbers < text < blob.
    fn class(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Integer(_) | Self::Real(_) => 1,
            Self::Text(_) => 2,
            Self::Blob(_) => 3,
        }
    }
}

fn compare_numbers(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
        (Value::Real(left), Value::Real(right)) => {
            left.partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        (Value::Integer(left), Value::Real(right)) => compare_int_float(*left, *right),
        (Value::Real(left), Value::Integer(right)) => compare_int_float(*right, *left).reverse(),
        _ => Ordering::Equal,
    }
}

/// Exact integer/real comparison, like SQLite's `sqlite3IntFloatCompare`.
fn compare_int_float(integer: i64, real: f64) -> Ordering {
    const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
    if real >= TWO_TO_63 {
        return Ordering::Less;
    }
    if real < -TWO_TO_63 {
        return Ordering::Greater;
    }
    let truncated = real as i64;
    match integer.cmp(&truncated) {
        Ordering::Equal => (integer as f64)
            .partial_cmp(&real)
            .unwrap_or(Ordering::Equal),
        other => other,
    }
}

/// `pow2to10(y)` from SQLite's `sqlite3FpDecode`: `floor(log10(2^y))`.
#[inline]
fn fp_pow2_to_10(y: i32) -> i32 {
    (y * 78913) >> 18
}

/// `pow10to2(p)` from SQLite's `sqlite3FpDecode`: `floor(log2(10^p))`.
#[inline]
fn fp_pow10_to_2(p: i32) -> i32 {
    (p * 108_853) >> 15
}

/// Upper 96 bits of the 160-bit product `((a << 32) + a_lo) * b`,
/// returning `(upper 64 bits, middle 32 bits)`.
#[inline]
fn fp_multiply160(a: u64, a_lo: u32, b: u64) -> (u64, u32) {
    let mut r = u128::from(a) * u128::from(b);
    r = r.wrapping_add((u128::from(a_lo) * u128::from(b)) >> 32);
    ((r >> 64) as u64, ((r >> 32) & 0xffff_ffff) as u32)
}

/// Lookup tables for `fp_power_of_ten` (SQLite `powerOfTen` constants).
const FP_A_BASE: [u64; 27] = [
    0x8000_0000_0000_0000,
    0xa000_0000_0000_0000,
    0xc800_0000_0000_0000,
    0xfa00_0000_0000_0000,
    0x9c40_0000_0000_0000,
    0xc350_0000_0000_0000,
    0xf424_0000_0000_0000,
    0x9896_8000_0000_0000,
    0xbebc_2000_0000_0000,
    0xee6b_2800_0000_0000,
    0x9502_f900_0000_0000,
    0xba43_b740_0000_0000,
    0xe8d4_a510_0000_0000,
    0x9184_e72a_0000_0000,
    0xb5e6_20f4_8000_0000,
    0xe35f_a931_a000_0000,
    0x8e1b_c9bf_0400_0000,
    0xb1a2_bc2e_c500_0000,
    0xde0b_6b3a_7640_0000,
    0x8ac7_2304_89e8_0000,
    0xad78_ebc5_ac62_0000,
    0xd8d7_26b7_177a_8000,
    0x8786_7832_6eac_9000,
    0xa968_163f_0a57_b400,
    0xd3c2_1bce_cced_a100,
    0x8459_5161_4014_84a0,
    0xa56f_a5b9_9019_a5c8,
];
const FP_A_SCALE: [u64; 26] = [
    0x8049_a4ac_0c58_11ae,
    0xcf42_894a_5dce_35ea,
    0xa76c_5823_38ed_2621,
    0x873e_4f75_e222_4e68,
    0xda7f_5bf5_9096_6848,
    0xb080_392c_c434_9dec,
    0x8e93_8662_882a_f53e,
    0xe658_29b3_046b_0afa,
    0xba12_1a46_50e4_ddeb,
    0x964e_858c_91ba_2655,
    0xf2d5_6790_ab41_c2a2,
    0xc428_d05a_a475_1e4c,
    0x9e74_d1b7_91e0_7e48,
    0xcccc_cccc_cccc_cccc,
    0xcecb_8f27_f420_0f3a,
    0xa70c_3c40_a64e_6c51,
    0x86f0_ac99_b4e8_dafd,
    0xda01_ee64_1a70_8de9,
    0xb01a_e745_b101_e9e4,
    0x8e41_ade9_fbeb_c27d,
    0xe5d3_ef28_2a24_2e81,
    0xb9a7_4a06_37ce_2ee1,
    0x95f8_3d0a_1fb6_9cd9,
    0xf24a_01a7_3cf2_dccf,
    0xc3b8_3581_09e8_4f07,
    0x9e19_db92_b4e3_1ba9,
];
const FP_A_SCALE_LO: [u32; 26] = [
    0x205b_896d,
    0x5206_4cad,
    0xaf2a_f2b8,
    0x5a77_44a7,
    0xaf39_a475,
    0xbd8d_794e,
    0x547e_b47b,
    0x0cb4_a5a3,
    0x92f3_4d62,
    0x3a6a_07f9,
    0xfae2_7299,
    0xaa97_e14c,
    0x775e_a265,
    0xcccc_cccc,
    0x0000_0000,
    0x9990_90b6,
    0x69a0_28bb,
    0xe80e_6f48,
    0x5ec0_5dd0,
    0x1458_8f14,
    0x8f16_68c9,
    0x6d95_3e2c,
    0x4abd_af10,
    0xbc63_3b39,
    0x0a86_2f81,
    0x6c07_a2c2,
];

/// Most significant 64 bits of `10^p`, matching SQLite's `powerOfTen()`.
fn fp_power_of_ten(power: i32) -> u64 {
    let (group, remainder) = if power < 0 {
        if power == -1 {
            return FP_A_SCALE[13];
        }
        let mut group = power / 27;
        let mut remainder = power % 27;
        if remainder != 0 {
            group -= 1;
            remainder += 27;
        }
        (group, remainder)
    } else if power < 27 {
        return FP_A_BASE[power as usize];
    } else {
        (power / 27, power % 27)
    };
    let scale = FP_A_SCALE[(group + 13) as usize];
    if remainder == 0 {
        return scale;
    }
    let (mut result, low) =
        fp_multiply160(scale, FP_A_SCALE_LO[(group + 13) as usize], FP_A_BASE[remainder as usize]);
    if (result & (1 << 63)) == 0 {
        result = (result << 1) | u64::from((low >> 31) & 1);
    }
    result
}

/// Produces the significant digits and decimal point position for the
/// decimal expansion used by SQLite's `sqlite3FpDecode` when formatting with
/// `%!0.17g`.
///
/// SQLite requests 18 significant digits via `sqlite3Fp2Convert10`, which can
/// yield 18, 19 or 20 digits, then rounds to 17 and strips trailing zeros.
/// Reproducing the same digit string matters at the rounding boundaries, for
/// example `1.0/9.0` renders as `0.1111111111111111`.
fn fp_decode_digits(magnitude: f64) -> (Vec<u8>, i32) {
    let bits = magnitude.to_bits();
    let mut e = ((bits >> 52) & 0x7ff) as i32;
    let mut v = bits & 0x000f_ffff_ffff_ffff;
    if e == 0 {
        let shift = v.leading_zeros() as i32;
        v <<= shift;
        e = -1074 - shift;
    } else {
        v = (v << 11) | (1 << 63);
        e -= 1086;
    }

    // sqlite3Fp2Convert10(v, e, 18, &v, &exp).
    let p = 17 - fp_pow2_to_10(e + 63);
    let product = u128::from(v) * u128::from(fp_power_of_ten(p));
    let mut h = (product >> 64) as u64;
    let shift = -(e + fp_pow10_to_2(p) + 2);
    h >>= shift as u32;
    let rounded = h.wrapping_add((h << 1) & 2) >> 1;

    // Extract decimal digits of `rounded`.
    let mut digits = Vec::with_capacity(20);
    let mut rest = rounded;
    while rest >= 10 {
        digits.push((rest % 10) as u8);
        rest /= 10;
    }
    digits.push(rest as u8);
    digits.reverse();
    let i_dp = digits.len() as i32 - p;
    (digits, i_dp)
}

/// Formats a float like SQLite 3.55 (`%!0.17g` with round-trip reduction).
#[allow(clippy::too_many_lines, clippy::float_cmp)]
fn format_real(value: f64) -> String {
    use std::fmt::Write as _;

    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Inf".to_owned()
        } else {
            "-Inf".to_owned()
        };
    }
    if value == 0.0 {
        return "0.0".to_owned();
    }

    let negative = value < 0.0;
    let magnitude = value.abs();

    // SQLite decodes the value into 18-20 significant digits and then rounds
    // them to 17, so the extra guard digits are part of the observable result.
    let (mut digits, mut i_dp) = fp_decode_digits(magnitude);
    let mut n = digits.len();

    // SQLite reduces the precision when a shorter decimal round-trips.
    let mut round = 17;
    let round_trips = |prefix: u128, exponent: i32| -> bool {
        format!("{prefix}e{exponent}")
            .parse::<f64>()
            .is_ok_and(|parsed| parsed == magnitude)
    };
    if digits[15] == 9 && digits[14] == 9 {
        let mut jj = 14;
        while jj > 0 && digits[jj - 1] == 9 {
            jj -= 1;
        }
        let mut prefix: u128 = 0;
        for &digit in &digits[..jj] {
            prefix = prefix * 10 + u128::from(digit);
        }
        prefix += 1;
        if round_trips(prefix, i_dp - jj as i32) {
            round = jj + 1;
        }
    } else if i_dp >= n as i32 || (digits[15] == 0 && digits[14] == 0 && digits[13] == 0) {
        let mut jj = 13;
        while jj > 0 && digits[jj - 1] == 0 {
            jj -= 1;
        }
        let mut prefix: u128 = 0;
        for &digit in &digits[..jj] {
            prefix = prefix * 10 + u128::from(digit);
        }
        if round_trips(prefix, i_dp - jj as i32) {
            round = jj + 1;
        }
    }

    n = round;
    if n < digits.len() && digits[n] >= 5 {
        let mut j = n - 1;
        loop {
            digits[j] += 1;
            if digits[j] <= 9 {
                break;
            }
            digits[j] = 0;
            if j == 0 {
                digits.insert(0, 1);
                n += 1;
                i_dp += 1;
                break;
            }
            j -= 1;
        }
    }
    while n > 1 && digits[n - 1] == 0 {
        n -= 1;
    }

    let digits = &digits[..n];
    let mut out = String::new();
    if negative {
        out.push('-');
    }

    let exponent = i_dp - 1;
    if !(-4..17).contains(&exponent) {
        out.push(char::from(b'0' + digits[0]));
        out.push('.');
        if n > 1 {
            for &digit in &digits[1..] {
                out.push(char::from(b'0' + digit));
            }
        } else {
            out.push('0');
        }
        out.push('e');
        let _ = write!(
            out,
            "{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.abs()
        );
        return out;
    }

    if i_dp <= 0 {
        out.push_str("0.");
        for _ in 0..(-i_dp) {
            out.push('0');
        }
        for &digit in digits {
            out.push(char::from(b'0' + digit));
        }
    } else if i_dp as usize >= n {
        for &digit in digits {
            out.push(char::from(b'0' + digit));
        }
        for _ in 0..(i_dp as usize - n) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        for (index, &digit) in digits.iter().enumerate() {
            if index == i_dp as usize {
                out.push('.');
            }
            out.push(char::from(b'0' + digit));
        }
    }
    out
}

/// Reads and validates the record header size, returning `(header_size,
/// varint_len)`.
#[inline]
fn read_header_size(payload: &[u8]) -> Result<(usize, usize)> {
    if let Some(&first) = payload.first()
        && first < 0x80
    {
        let header_size = usize::from(first);
        if header_size == 0 || header_size > payload.len() {
            return Err(Error::InvalidDatabase("record header size out of range"));
        }
        return Ok((header_size, 1));
    }
    let (header_size, varint_len) = varint::read(payload)?;
    let header_size = usize::try_from(header_size)
        .map_err(|_| Error::InvalidDatabase("record header too large"))?;
    if header_size < varint_len || header_size > payload.len() {
        return Err(Error::InvalidDatabase("record header size out of range"));
    }
    Ok((header_size, varint_len))
}

/// Reads one serial type from the record header.
///
/// The caller guarantees `header < header_size <= payload.len()`.
#[inline]
fn read_serial_type(payload: &[u8], header: usize, header_size: usize) -> Result<(u64, usize)> {
    let first = *payload
        .get(header)
        .ok_or(Error::InvalidDatabase("record header truncated"))?;
    if first < 0x80 {
        Ok((u64::from(first), 1))
    } else {
        varint::read(&payload[header..header_size])
    }
}

/// Validates the header and body bounds of a record whose header size has
/// already been read.
#[inline]
fn validate_record_body(payload: &[u8], header_size: usize, varint_len: usize) -> Result<()> {
    let mut header = varint_len;
    let mut body = header_size;
    let payload_len = payload.len();
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        body = end;
    }
    Ok(())
}

/// Parses a record payload into its values, assuming UTF-8 text.
pub fn parse(payload: &[u8]) -> Result<Vec<Value>> {
    parse_with(payload, TextEncoding::Utf8)
}

/// Parses a record payload into its values, decoding TEXT fields from
/// `encoding` into UTF-8.
#[inline]
pub fn parse_with(payload: &[u8], encoding: TextEncoding) -> Result<Vec<Value>> {
    let (header_size, varint_len) = read_header_size(payload)?;

    // Walk the header and body with two cursors: no intermediate Vec of
    // serial types, and the values are built in one pass. Each serial type
    // takes at least one header byte, so the header bounds the field count.
    let mut values = Vec::with_capacity(header_size - varint_len);
    let mut header = varint_len;
    let mut body = header_size;
    let payload_len = payload.len();
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        values.push(decode(serial_type, &payload[body..end], encoding)?);
        body = end;
    }
    Ok(values)
}

/// Number of fields stored in a record payload.
pub fn field_count(payload: &[u8]) -> Result<usize> {
    let (header_size, varint_len) = read_header_size(payload)?;
    let mut header = varint_len;
    let mut count = 0;
    while header < header_size {
        // Restrict the serial-type varint to the header, exactly like `parse`:
        // it must never consume the first body byte.
        let (_, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        count += 1;
    }
    Ok(count)
}

/// One requested field of a projected decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldTarget {
    /// Field position in the record.
    pub field: usize,
    /// Destination slot in the output slice.
    pub out: usize,
}

/// A borrowed view of one field inside a record payload.
///
/// The body bytes are borrowed directly from the record, in the database's
/// text encoding for TEXT fields. No string or blob is allocated, so callers
/// can inspect or compare a field before deciding to decode it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawField<'a> {
    /// Field position in the record.
    pub field: usize,
    /// SQLite serial type of the field.
    pub serial_type: u64,
    /// Encoded body bytes, borrowed from the record payload.
    pub bytes: &'a [u8],
}

impl RawField<'_> {
    /// Whether this field is SQL NULL (including reserved serial types).
    #[must_use]
    pub fn is_null(&self) -> bool {
        matches!(self.serial_type, 0 | 10 | 11)
    }

    /// Whether this field is TEXT.
    #[must_use]
    pub fn is_text(&self) -> bool {
        self.serial_type >= 13 && self.serial_type % 2 == 1
    }

    /// Whether this field is BLOB.
    #[must_use]
    pub fn is_blob(&self) -> bool {
        self.serial_type >= 12 && self.serial_type % 2 == 0
    }

    /// Decodes this field into a value, decoding TEXT from `encoding`.
    pub fn decode(&self, encoding: TextEncoding) -> Result<Value> {
        decode(self.serial_type, self.bytes, encoding)
    }

    /// Returns the integer value of an INTEGER field without building a
    /// [`Value`].
    ///
    /// Returns `None` for NULL, REAL, TEXT and BLOB fields.
    #[inline]
    pub fn integer(&self) -> Option<i64> {
        match self.serial_type {
            1..=6 => {
                let width = serial_size(self.serial_type);
                (self.bytes.len() == width).then(|| read_signed_be(self.bytes))
            }
            8 => Some(0),
            9 => Some(1),
            _ => None,
        }
    }
}

/// Decodes only the requested fields of a record payload, assuming UTF-8
/// text.
///
/// The header and body are walked in lockstep; skipped fields only advance
/// the body offset, so their values are never copied. Requested values are
/// written to `out[target.out]`; the caller should pre-fill `out` with NULL
/// for fields that may be absent from the record.
pub fn decode_projected(payload: &[u8], targets: &[FieldTarget], out: &mut [Value]) -> Result<()> {
    decode_projected_with(payload, targets, out, TextEncoding::Utf8)
}

/// Like [`decode_projected`], decoding TEXT fields from `encoding`.
#[inline]
pub fn decode_projected_with(
    payload: &[u8],
    targets: &[FieldTarget],
    out: &mut [Value],
    encoding: TextEncoding,
) -> Result<()> {
    let (header_size, varint_len) = read_header_size(payload)?;
    let payload_len = payload.len();

    // Empty targets only need the whole record validated.
    if targets.is_empty() {
        return validate_record_body(payload, header_size, varint_len);
    }

    // Single-target projections (the common scan shape) avoid the
    // cursor/target bookkeeping entirely.
    if let [target] = targets {
        let target_field = target.field;
        let target_out = target.out;
        if target_out >= out.len() {
            return Err(Error::InvalidDatabase(
                "projected decode output slot out of range",
            ));
        }
        let mut header = varint_len;
        let mut body = header_size;
        let mut field = 0usize;
        let mut found = false;
        while header < header_size {
            let (serial_type, len) = read_serial_type(payload, header, header_size)?;
            header += len;
            let Some(end) = body.checked_add(serial_size(serial_type)) else {
                return Err(Error::InvalidDatabase("record body size overflow"));
            };
            if end > payload_len {
                return Err(Error::InvalidDatabase("record body truncated"));
            }
            if !found && field == target_field {
                out[target_out] = decode(serial_type, &payload[body..end], encoding)?;
                found = true;
            }
            body = end;
            field += 1;
        }
        return Ok(());
    }

    // Validate every slot once, even for fields the record does not have.
    if targets.iter().any(|target| target.out >= out.len()) {
        return Err(Error::InvalidDatabase(
            "projected decode output slot out of range",
        ));
    }

    // Sorted targets (the common identity projection) advance a cursor
    // instead of rescanning the list for every field.
    let sorted = targets
        .windows(2)
        .all(|pair| pair[0].field <= pair[1].field);
    let mut header = varint_len;
    let mut body = header_size;
    let mut field = 0usize;
    let mut cursor = 0usize;
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        if sorted {
            let begin = cursor;
            while cursor < targets.len() && targets[cursor].field == field {
                cursor += 1;
            }
            if begin != cursor {
                assign_targets(
                    &targets[begin..cursor],
                    out,
                    serial_type,
                    &payload[body..end],
                    encoding,
                )?;
            }
        } else if targets.iter().any(|target| target.field == field) {
            assign_filtered_targets(
                targets,
                field,
                out,
                serial_type,
                &payload[body..end],
                encoding,
            )?;
        }
        body = end;
        field += 1;
    }
    Ok(())
}

/// Projects selected fields of a record payload into `out[target.out]`,
/// decoding TEXT from `encoding`.
///
/// This is [`decode_projected_with`] with the encoding next to the payload,
/// for callers such as predicate prefilters and key projections. Skipped
/// fields only advance the body offset and their body slices are never
/// materialized or decoded. The whole record is validated even when
/// `targets` is empty or names only absent trailing fields; absent targets
/// leave their output slots untouched.
pub fn project_fields(
    payload: &[u8],
    encoding: TextEncoding,
    targets: &[FieldTarget],
    out: &mut [Value],
) -> Result<()> {
    decode_projected_with(payload, targets, out, encoding)
}

/// Visits the selected fields of a record payload without allocating.
///
/// `visit` is called once per matching target, in record field order, with
/// the target and a borrowed [`RawField`]. Fields that no target names are
/// skipped without slicing their body or decoding them. Every field in the
/// record is still bounds-checked, so malformed or truncated records fail
/// even when the requested field is absent or `targets` is empty.
#[inline]
pub fn visit_fields<'a, F>(
    payload: &'a [u8],
    targets: &[FieldTarget],
    mut visit: F,
) -> Result<()>
where
    F: FnMut(FieldTarget, RawField<'a>) -> Result<()>,
{
    let (header_size, varint_len) = read_header_size(payload)?;
    if targets.is_empty() {
        return validate_record_body(payload, header_size, varint_len);
    }
    let payload_len = payload.len();

    if let [target] = targets {
        return visit_single_field(payload, *target, varint_len, header_size, &mut visit);
    }

    // Two sorted targets (the common filter/aggregate shape) need no target
    // cursor bookkeeping: compare each field against both directly.
    if let [first, second] = targets {
        return visit_two_fields(payload, *first, *second, varint_len, header_size, &mut visit);
    }

    let sorted = targets
        .windows(2)
        .all(|pair| pair[0].field <= pair[1].field);
    let mut header = varint_len;
    let mut body = header_size;
    let mut field = 0usize;
    let mut cursor = 0usize;
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        if sorted {
            let begin = cursor;
            while cursor < targets.len() && targets[cursor].field == field {
                cursor += 1;
            }
            if begin != cursor {
                let bytes = &payload[body..end];
                for target in &targets[begin..cursor] {
                    visit(
                        *target,
                        RawField {
                            field,
                            serial_type,
                            bytes,
                        },
                    )?;
                }
            }
        } else {
            for target in targets {
                if target.field == field {
                    visit(
                        *target,
                        RawField {
                            field,
                            serial_type,
                            bytes: &payload[body..end],
                        },
                    )?;
                }
            }
        }
        body = end;
        field += 1;
    }
    Ok(())
}

/// Returns the encoded body of one field without allocating, or `None` when
/// the record has fewer fields.
///
/// The whole record is validated, including fields after `field`.
pub fn raw_field(payload: &[u8], field: usize) -> Result<Option<RawField<'_>>> {
    let (header_size, varint_len) = read_header_size(payload)?;
    let payload_len = payload.len();
    let mut header = varint_len;
    let mut body = header_size;
    let mut index = 0usize;
    let mut found = None;
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        if index == field {
            found = Some(RawField {
                field: index,
                serial_type,
                bytes: &payload[body..end],
            });
        }
        body = end;
        index += 1;
    }
    Ok(found)
}

/// Byte length of one field's encoded body, or `None` when the record has
/// fewer fields.
///
/// The whole record is validated, including fields after `field`.
pub fn field_len(payload: &[u8], field: usize) -> Result<Option<usize>> {
    Ok(raw_field(payload, field)?.map(|raw| raw.bytes.len()))
}

/// Decodes one field once and writes it to every matching target slot.
fn assign_targets(
    targets: &[FieldTarget],
    out: &mut [Value],
    serial_type: u64,
    bytes: &[u8],
    encoding: TextEncoding,
) -> Result<()> {
    let Some((first, rest)) = targets.split_first() else {
        return Ok(());
    };
    let value = decode(serial_type, bytes, encoding)?;
    for target in rest {
        out[target.out] = value.clone();
    }
    out[first.out] = value;
    Ok(())
}

/// Like [`assign_targets`], for unsorted target lists.
fn assign_filtered_targets(
    targets: &[FieldTarget],
    field: usize,
    out: &mut [Value],
    serial_type: u64,
    bytes: &[u8],
    encoding: TextEncoding,
) -> Result<()> {
    let mut matches = targets.iter().filter(|target| target.field == field);
    let Some(first) = matches.next() else {
        return Ok(());
    };
    let value = decode(serial_type, bytes, encoding)?;
    for target in matches {
        out[target.out] = value.clone();
    }
    out[first.out] = value;
    Ok(())
}

/// Encodes values into a record payload, storing TEXT as UTF-8.
pub fn encode(values: &[Value]) -> Vec<u8> {
    encode_with(values, TextEncoding::Utf8)
}

/// Encodes values into a record payload, storing TEXT in `encoding`.
pub fn encode_with(values: &[Value], encoding: TextEncoding) -> Vec<u8> {
    // Size the header and body first so the output is allocated once. Keep
    // the computed serial types so each value is classified only once.
    let mut serials: Vec<u64> = Vec::with_capacity(values.len());
    let mut serial_bytes = 0usize;
    let mut body_len = 0usize;
    for value in values {
        let (st, bsize) = serial_type_and_size(value, encoding);
        serial_bytes += if st <= 0x7f {
            1
        } else {
            varint::encoded_len(st)
        };
        body_len += bsize;
        serials.push(st);
    }

    // The header size includes its own varint, so solve for it.
    let mut header_size = serial_bytes + 1;
    loop {
        let size_len = if header_size <= 0x7f {
            1
        } else {
            varint::encoded_len(header_size as u64)
        };
        if serial_bytes + size_len == header_size {
            break;
        }
        header_size = serial_bytes + size_len;
    }

    let mut out = Vec::with_capacity(header_size + body_len);
    if header_size <= 0x7f {
        out.push(header_size as u8);
    } else {
        varint::encode_into(header_size as u64, &mut out);
    }
    for &st in &serials {
        if st <= 0x7f {
            out.push(st as u8);
        } else {
            varint::encode_into(st, &mut out);
        }
    }
    for (value, &st) in values.iter().zip(&serials) {
        encode_body(value, st, encoding, &mut out);
    }
    out
}

/// Encodes selected columns from `values` into a record payload.
///
/// For each index in `indices`, uses `values[*index]` or `NULL` when the
/// index is out of bounds. This avoids cloning values into an intermediate
/// record vector on hot paths such as INSERT.
pub fn encode_projected(values: &[Value], indices: &[usize], encoding: TextEncoding) -> Vec<u8> {
    let mut serials = Vec::with_capacity(indices.len());
    let mut out = Vec::new();
    encode_projected_into(values, indices, encoding, &mut serials, &mut out);
    out
}

/// Encodes selected columns from `values` into `out`, reusing `out` and the
/// `serials` scratch buffer to avoid per-row allocations on hot paths.
///
/// `out` is cleared before writing. `serials` is cleared and reused to hold the
/// serial types computed during the header pass, so each value's serial type is
/// computed only once.
#[inline]
pub fn encode_projected_into(
    values: &[Value],
    indices: &[usize],
    encoding: TextEncoding,
    serials: &mut Vec<u64>,
    out: &mut Vec<u8>,
) {
    serials.clear();
    if serials.capacity() < indices.len() {
        serials.reserve(indices.len() - serials.capacity());
    }

    let mut serial_bytes = 0usize;
    let mut body_len = 0usize;
    let values_len = values.len();
    for &index in indices {
        let value = if index < values_len {
            &values[index]
        } else {
            &Value::Null
        };
        let (st, bsize) = serial_type_and_size(value, encoding);
        serial_bytes += if st <= 0x7f {
            1
        } else {
            varint::encoded_len(st)
        };
        body_len += bsize;
        serials.push(st);
    }

    let mut header_size = serial_bytes + 1;
    loop {
        let size_len = if header_size <= 0x7f {
            1
        } else {
            varint::encoded_len(header_size as u64)
        };
        if serial_bytes + size_len == header_size {
            break;
        }
        header_size = serial_bytes + size_len;
    }

    out.clear();
    let total = header_size + body_len;
    if out.capacity() < total {
        out.reserve(total - out.capacity());
    }

    if header_size <= 0x7f {
        out.push(header_size as u8);
    } else {
        varint::encode_into(header_size as u64, out);
    }

    for &st in serials.iter() {
        if st <= 0x7f {
            out.push(st as u8);
        } else {
            varint::encode_into(st, out);
        }
    }

    for (&index, &st) in indices.iter().zip(serials.iter()) {
        let value = if index < values_len {
            &values[index]
        } else {
            &Value::Null
        };
        encode_body(value, st, encoding, out);
    }
}

#[inline]
fn integer_serial_and_size(value: i64) -> (u64, usize) {
    match value {
        0 => (8, 0),
        1 => (9, 0),
        -128..=127 => (1, 1),
        -32_768..=32_767 => (2, 2),
        -8_388_608..=8_388_607 => (3, 3),
        _ => {
            if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&value) {
                (4, 4)
            } else if (-(1_i64 << 47)..(1_i64 << 47)).contains(&value) {
                (5, 6)
            } else {
                (6, 8)
            }
        }
    }
}

/// Computes serial type and body size together so encode hot paths avoid
/// redundant type/size recomputation.
#[inline]
fn serial_type_and_size(value: &Value, encoding: TextEncoding) -> (u64, usize) {
    match value {
        Value::Null => (0, 0),
        Value::Integer(value) => integer_serial_and_size(*value),
        Value::Real(_) => (7, 8),
        Value::Text(text) => {
            let len = encoded_text_len(text, encoding);
            (13 + 2 * len as u64, len)
        }
        Value::Blob(blob) => {
            let len = blob.len();
            (12 + 2 * len as u64, len)
        }
    }
}

#[inline]
fn encode_body(value: &Value, st: u64, encoding: TextEncoding, body: &mut Vec<u8>) {
    match value {
        Value::Null => {}
        Value::Integer(value) => match st {
            8 | 9 => {}
            1 => body.push(*value as u8),
            2 => body.extend_from_slice(&(*value as i16).to_be_bytes()),
            3 => body.extend_from_slice(&(*value as i32).to_be_bytes()[1..]),
            4 => body.extend_from_slice(&(*value as i32).to_be_bytes()),
            5 => body.extend_from_slice(&value.to_be_bytes()[2..]),
            6 => body.extend_from_slice(&value.to_be_bytes()),
            _ => {
                let width = integer_width_from_serial(st);
                if width != 0 {
                    let bytes = value.to_be_bytes();
                    body.extend_from_slice(&bytes[8 - width..]);
                }
            }
        },
        Value::Real(value) => body.extend_from_slice(&value.to_be_bytes()),
        Value::Text(text) => encode_text_into(text, encoding, body),
        Value::Blob(blob) => body.extend_from_slice(blob),
    }
}

#[inline]
fn integer_width_from_serial(serial_type: u64) -> usize {
    match serial_type {
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        _ => 0,
    }
}

/// Byte length of `text` once stored in `encoding`.
#[inline]
fn encoded_text_len(text: &str, encoding: TextEncoding) -> usize {
    match encoding {
        TextEncoding::Utf8 => text.len(),
        // Every char is one or two UTF-16 code units.
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => text.encode_utf16().count() * 2,
    }
}

/// Decodes TEXT stored in `encoding` to UTF-8.
///
/// UTF-16 follows SQLite's lenient conversion: unpaired surrogates become
/// U+FFFD and a trailing odd byte is ignored. UTF-8 stays strict and reports
/// invalid text as [`Error::Unsupported`].
#[inline]
pub fn decode_text(bytes: &[u8], encoding: TextEncoding) -> Result<String> {
    match encoding {
        TextEncoding::Utf8 => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| Error::Unsupported("non-UTF-8 text")),
        TextEncoding::Utf16Le => Ok(decode_utf16(bytes, u16::from_le_bytes)),
        TextEncoding::Utf16Be => Ok(decode_utf16(bytes, u16::from_be_bytes)),
    }
}

/// Converts UTF-16 bytes to UTF-8 the way SQLite does.
fn decode_utf16(bytes: &[u8], unit: impl Fn([u8; 2]) -> u16) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut units = bytes.as_chunks::<2>().0.iter();
    while let Some(first) = units.next() {
        let code_unit = unit(*first);
        let code = if (0xD800..=0xDFFF).contains(&code_unit) {
            // SQLite combines any surrogate with the following unit without
            // checking that it is the matching half of a pair; a surrogate
            // with nothing after it becomes the replacement character.
            units.next().map(|next| {
                0x1_0000
                    + (u32::from(code_unit & 0x3FF) << 10)
                    + u32::from(unit(*next) & 0x3FF)
            })
        } else {
            Some(u32::from(code_unit))
        };
        out.push(code.and_then(char::from_u32).unwrap_or('\u{FFFD}'));
    }
    out
}

/// Encodes UTF-8 text for storage in `encoding`.
#[must_use]
pub fn encode_text(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            let mut out = Vec::with_capacity(text.len() * 2);
            encode_text_into(text, encoding, &mut out);
            out
        }
    }
}

#[inline]
fn encode_text_into(text: &str, encoding: TextEncoding, out: &mut Vec<u8>) {
    match encoding {
        TextEncoding::Utf8 => out.extend_from_slice(text.as_bytes()),
        TextEncoding::Utf16Le => {
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
        TextEncoding::Utf16Be => {
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
}

/// Compares two encoded records field by field, like SQLite's index order.
#[must_use]
pub fn compare_records(left: &[u8], right: &[u8]) -> Ordering {
    match (parse(left), parse(right)) {
        (Ok(left), Ok(right)) => {
            for (a, b) in left.iter().zip(&right) {
                let ordering = a.sort_cmp(b);
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            left.len().cmp(&right.len())
        }
        // Truncated (overflow) records fall back to a byte comparison.
        _ => left.cmp(right),
    }
}

#[inline]
fn serial_size(serial_type: u64) -> usize {
    match serial_type {
        0 | 8 | 9 | 10 | 11 => 0, // empty, integer 0/1, reserved
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        n => usize::try_from((n - 12) / 2).unwrap_or(usize::MAX),
    }
}

#[inline]
fn decode(serial_type: u64, body: &[u8], encoding: TextEncoding) -> Result<Value> {
    Ok(match serial_type {
        0 | 10 | 11 => Value::Null,
        1 => Value::Integer(i64::from(body[0] as i8)),
        2 => Value::Integer(i64::from(i16::from_be_bytes([body[0], body[1]]))),
        3..=6 => Value::Integer(read_signed_be(body)),
        7 => {
            let real = f64::from_be_bytes(
                body.try_into()
                    .map_err(|_| Error::InvalidDatabase("bad real value"))?,
            );
            // SQLite reads a stored NaN as NULL.
            if real.is_nan() {
                Value::Null
            } else {
                Value::Real(real)
            }
        }
        8 => Value::Integer(0),
        9 => Value::Integer(1),
        n if n % 2 == 0 => Value::Blob(body.to_vec()),
        _ => Value::Text(decode_text(body, encoding)?),
    })
}

/// Reads a big-endian two's-complement integer of 1 to 8 bytes.
#[inline]
fn read_signed_be(bytes: &[u8]) -> i64 {
    match bytes {
        [b0] => i64::from(*b0 as i8),
        [b0, b1] => i64::from(i16::from_be_bytes([*b0, *b1])),
        [b0, b1, b2] => {
            let raw = i32::from_be_bytes([*b0, *b1, *b2, 0]);
            i64::from(raw >> 8)
        }
        [b0, b1, b2, b3] => i64::from(i32::from_be_bytes([*b0, *b1, *b2, *b3])),
        [b0, b1, b2, b3, b4, b5] => {
            let raw = u64::from_be_bytes([*b0, *b1, *b2, *b3, *b4, *b5, 0, 0]);
            (raw as i64) >> 16
        }
        [b0, b1, b2, b3, b4, b5, b6, b7] => {
            i64::from_be_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7])
        }
        _ => {
            let mut value: i64 = 0;
            for &byte in bytes {
                value = (value << 8) | i64::from(byte);
            }
            let bits = bytes.len() * 8;
            if bits < 64 && bytes.first().is_some_and(|byte| byte & 0x80 != 0) {
                value -= 1 << bits;
            }
            value
        }
    }
}

/// Visits the one requested field in a record.
fn visit_single_field<'a, F>(
    payload: &'a [u8],
    target: FieldTarget,
    varint_len: usize,
    header_size: usize,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(FieldTarget, RawField<'a>) -> Result<()>,
{
    let payload_len = payload.len();
    let mut header = varint_len;
    let mut body = header_size;
    let mut field = 0usize;
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        if field == target.field {
            visit(
                target,
                RawField {
                    field,
                    serial_type,
                    bytes: &payload[body..end],
                },
            )?;
        }
        body = end;
        field += 1;
    }
    Ok(())
}



/// Visits the two requested fields in a record in a single scan.
#[allow(clippy::too_many_arguments)]
fn visit_two_fields<'a, F>(
    payload: &'a [u8],
    first: FieldTarget,
    second: FieldTarget,
    varint_len: usize,
    header_size: usize,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(FieldTarget, RawField<'a>) -> Result<()>,
{
    if first.field > second.field {
        return Ok(());
    }
    let payload_len = payload.len();
    let mut header = varint_len;
    let mut body = header_size;
    let mut field = 0usize;
    while header < header_size {
        let (serial_type, len) = read_serial_type(payload, header, header_size)?;
        header += len;
        let Some(end) = body.checked_add(serial_size(serial_type)) else {
            return Err(Error::InvalidDatabase("record body size overflow"));
        };
        if end > payload_len {
            return Err(Error::InvalidDatabase("record body truncated"));
        }
        if field == first.field {
            let bytes = &payload[body..end];
            visit(
                first,
                RawField {
                    field,
                    serial_type,
                    bytes,
                },
            )?;
            if second.field == first.field {
                visit(
                    second,
                    RawField {
                        field,
                        serial_type,
                        bytes,
                    },
                )?;
            }
        } else if field == second.field {
            let bytes = &payload[body..end];
            visit(
                second,
                RawField {
                    field,
                    serial_type,
                    bytes,
                },
            )?;
        }
        body = end;
        field += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a record assuming every serial type fits in one header byte.
    fn record(serial_types: &[u64], body: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; serial_types.len() + 1];
        for (index, serial_type) in serial_types.iter().enumerate() {
            assert!(*serial_type < 128);
            out[index + 1] = u8::try_from(*serial_type).unwrap();
        }
        out[0] = u8::try_from(serial_types.len() + 1).unwrap();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parses_nulls_and_small_integers() {
        let values = parse(&record(&[0, 8, 9], &[])).unwrap();
        assert_eq!(
            values,
            vec![Value::Null, Value::Integer(0), Value::Integer(1)]
        );
    }

    #[test]
    fn parses_signed_integers() {
        let mut body = vec![0xff, 0x80, 0x00];
        body.extend_from_slice(&[0xff; 8]);
        let values = parse(&record(&[1, 2, 6], &body)).unwrap();
        assert_eq!(values[0], Value::Integer(-1));
        assert_eq!(values[1], Value::Integer(-32_768));
        assert_eq!(values[2], Value::Integer(-1));
    }

    #[test]
    fn parses_real_text_and_blob() {
        let text = b"hello";
        let blob = [1u8, 2, 3];
        let mut body = 1.5f64.to_be_bytes().to_vec();
        body.extend_from_slice(text);
        body.extend_from_slice(&blob);

        let values = parse(&record(&[7, 13 + 2 * 5, 12 + 2 * 3], &body)).unwrap();
        assert_eq!(values[0], Value::Real(1.5));
        assert_eq!(values[1], Value::Text("hello".to_owned()));
        assert_eq!(values[2], Value::Blob(blob.to_vec()));
    }

    #[test]
    fn renders_reals_like_the_shell() {
        assert_eq!(Value::Real(1.5).to_cli_string(), "1.5");
        assert_eq!(Value::Real(2.0).to_cli_string(), "2.0");
        assert_eq!(Value::Real(-2.25).to_cli_string(), "-2.25");
    }

    #[test]
    fn renders_repeating_and_extreme_reals_like_sqlite() {
        let cases = [
            (-5.0 / 15.0, "-0.33333333333333332"),
            (1.0 / 3.0, "0.33333333333333332"),
            (2.0 / 3.0, "0.66666666666666663"),
            (1.0 / 9.0, "0.1111111111111111"),
            (1.0 / 7.0, "0.14285714285714285"),
            (1.025_641_025_641_025_6, "1.0256410256410256"),
            (49.47, "49.47"),
            (0.1, "0.1"),
            (1e16, "10000000000000000.0"),
            (1e17, "1.0e+17"),
            (1e-5, "1.0e-05"),
            (1e-4, "0.0001"),
            (5e-324, "4.9406564584124654e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (-0.0, "0.0"),
            (f64::INFINITY, "Inf"),
            (f64::NEG_INFINITY, "-Inf"),
        ];
        for (value, expected) in cases {
            assert_eq!(
                Value::Real(value).to_cli_string(),
                expected,
                "formatting {value:e}"
            );
        }
        assert_eq!(Value::Real(f64::NAN).to_cli_string(), "NaN");
    }

    #[test]
    fn rejects_truncated_body() {
        assert!(matches!(
            parse(&record(&[4], &[0x00, 0x01])),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn projected_decode_matches_parse_for_every_serial_type() {
        // Values chosen so `encode` emits every integer width (serial types
        // 1..=6), the 0/1 shortcuts (8, 9), REAL (7), TEXT and BLOB.
        let values = vec![
            Value::Null,
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(-1),
            Value::Integer(300),
            Value::Integer(-70_000),
            Value::Integer(1_000_000),
            Value::Integer(1 << 40),
            Value::Integer(i64::MIN),
            Value::Real(1.5),
            Value::Text("hello".into()),
            Value::Blob(vec![0, 1, 2]),
        ];
        let payload = encode(&values);
        let parsed = parse(&payload).unwrap();
        assert_eq!(parsed, values);

        // Every field, in one shot.
        let targets: Vec<FieldTarget> = (0..values.len())
            .map(|field| FieldTarget { field, out: field })
            .collect();
        let mut out = vec![Value::Null; values.len()];
        decode_projected(&payload, &targets, &mut out).unwrap();
        assert_eq!(out, parsed);

        // One field at a time, including the last one.
        for (field, expected) in parsed.iter().enumerate() {
            let targets = [FieldTarget { field, out: 0 }];
            let mut out = [Value::Null];
            decode_projected(&payload, &targets, &mut out).unwrap();
            assert_eq!(out[0], *expected);
        }
    }

    #[test]
    fn projected_decode_skips_fields() {
        let payload = encode(&[
            Value::Text("skip me".into()),
            Value::Blob(vec![9; 4]),
            Value::Integer(42),
        ]);
        let targets = [FieldTarget { field: 2, out: 0 }];
        let mut out = [Value::Null];
        decode_projected(&payload, &targets, &mut out).unwrap();
        assert_eq!(out[0], Value::Integer(42));
    }

    #[test]
    fn reserved_serial_types_and_nan_decode_as_null() {
        // Header of two fields with serial types 10 and 11: both are NULL.
        assert_eq!(
            parse(&[0x03, 0x0a, 0x0b]).unwrap(),
            vec![Value::Null, Value::Null]
        );
        // A stored quiet NaN is read as NULL, like SQLite.
        let mut payload = vec![0x02, 0x07];
        payload.extend_from_slice(&f64::NAN.to_be_bytes());
        assert_eq!(parse(&payload).unwrap(), vec![Value::Null]);
    }

    #[test]
    fn serial_type_varint_may_not_cross_the_header_end() {
        // Header size 2, then a two-byte serial-type varint that would
        // otherwise consume the first body byte.
        assert!(matches!(
            parse(&[0x02, 0x80, 0x01, 0x2a]),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn projected_decode_validates_slots_up_front() {
        // The target names a field the record does not have, but its slot
        // is still validated before walking.
        let targets = [FieldTarget { field: 5, out: 9 }];
        let mut out = [Value::Null];
        assert!(matches!(
            decode_projected(&[0x02, 0x00], &targets, &mut out),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn projected_decode_subset_out_of_order_missing_trailing_and_types() {
        let payload = encode(&[
            Value::Integer(7),
            Value::Real(3.5),
            Value::Text("hi".into()),
            Value::Blob(vec![0xaa, 0x00]),
            Value::Null,
        ]);

        // Out-of-order targets, subset, and one field requested twice into
        // different slots. Field 9 is missing from the record and must leave
        // its pre-filled NULL in place.
        let targets = [
            FieldTarget { field: 3, out: 2 },
            FieldTarget { field: 1, out: 0 },
            FieldTarget { field: 9, out: 3 },
            FieldTarget { field: 1, out: 1 },
        ];
        let mut out = vec![
            Value::Text("stale".into()),
            Value::Null,
            Value::Null,
            Value::Null,
        ];
        decode_projected(&payload, &targets, &mut out).unwrap();
        assert_eq!(
            out,
            vec![
                Value::Real(3.5),
                Value::Real(3.5),
                Value::Blob(vec![0xaa, 0x00]),
                Value::Null,
            ]
        );
    }

    #[test]
    fn projected_decode_rejects_truncated_body() {
        let payload = record(&[4], &[0x00, 0x01]); // declares 4-byte int, only 2 bytes present
        let targets = [FieldTarget { field: 0, out: 0 }];
        let mut out = [Value::Null];
        assert!(matches!(
            decode_projected(&payload, &targets, &mut out),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn encode_round_trips() {
        let values = vec![
            Value::Null,
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(-1),
            Value::Integer(300),
            Value::Integer(-100_000),
            Value::Integer(i64::MIN),
            Value::Real(1.5),
            Value::Text("hello".into()),
            Value::Blob(vec![0, 1, 2]),
        ];
        assert_eq!(parse(&encode(&values)).unwrap(), values);
    }

    /// Deterministic xorshift64 PRNG: property tests need no dependency and
    /// reproduce exactly on every run.
    fn xorshift(state: &mut u64) -> u64 {
        let mut value = *state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *state = value;
        value
    }

    /// One value per integer width boundary (serial types 1..=6, 8 and 9).
    const INTEGER_BOUNDARIES: &[i64] = &[
        i64::MIN,
        i64::MIN + 1,
        -(1i64 << 47) - 1,
        -(1i64 << 47),
        -(1i64 << 47) + 1,
        (1i64 << 47) - 1,
        1i64 << 47,
        (1i64 << 47) + 1,
        i32::MIN as i64 - 1,
        i32::MIN as i64,
        i32::MIN as i64 + 1,
        i32::MAX as i64 - 1,
        i32::MAX as i64,
        i32::MAX as i64 + 1,
        -8_388_609,
        -8_388_608,
        8_388_607,
        8_388_608,
        -32_769,
        -32_768,
        32_767,
        32_768,
        -129,
        -128,
        127,
        128,
        -2,
        -1,
        0,
        1,
        2,
        i64::MAX - 1,
        i64::MAX,
    ];

    fn random_integer(state: &mut u64) -> i64 {
        if xorshift(state) & 1 == 0 {
            let index = (xorshift(state) as usize) % INTEGER_BOUNDARIES.len();
            INTEGER_BOUNDARIES[index]
        } else {
            xorshift(state) as i64
        }
    }

    fn random_text(state: &mut u64) -> String {
        const CHARS: &[char] = &[
            'a', 'Z', '0', ' ', '\0', '\u{7f}', 'é', '漢', '😀', '\u{301}',
        ];
        let len = (xorshift(state) % 12) as usize;
        (0..len)
            .map(|_| CHARS[(xorshift(state) as usize) % CHARS.len()])
            .collect()
    }

    fn random_blob(state: &mut u64) -> Vec<u8> {
        let len = (xorshift(state) % 16) as usize;
        (0..len).map(|_| xorshift(state) as u8).collect()
    }

    /// Random value of every storage class. NaN reals are excluded because
    /// they intentionally decode as NULL; they have their own test.
    fn random_value(state: &mut u64) -> Value {
        match xorshift(state) % 5 {
            0 => Value::Null,
            1 => Value::Integer(random_integer(state)),
            2 => {
                let real = f64::from_bits(xorshift(state));
                Value::Real(if real.is_nan() { 0.5 } else { real })
            }
            3 => Value::Text(random_text(state)),
            _ => Value::Blob(random_blob(state)),
        }
    }

    #[test]
    fn integer_boundaries_use_the_smallest_width_and_round_trip() {
        for &value in INTEGER_BOUNDARIES {
            let payload = encode(&[Value::Integer(value)]);
            assert_eq!(
                parse(&payload).unwrap(),
                vec![Value::Integer(value)],
                "{value}"
            );
            // Integer serial types are always one byte here, so payload[1] is
            // the serial type and the rest is the body.
            let expected_width = match value {
                0 | 1 => 0,
                v if (-128..=127).contains(&v) => 1,
                v if (-32_768..=32_767).contains(&v) => 2,
                v if (-8_388_608..=8_388_607).contains(&v) => 3,
                v if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&v) => 4,
                v if (-(1i64 << 47)..(1i64 << 47)).contains(&v) => 6,
                _ => 8,
            };
            assert_eq!(payload.len(), 2 + expected_width, "{value}");
        }
    }

    #[test]
    fn extreme_integers_encode_as_eight_byte_two_s_complement() {
        let payload = encode(&[Value::Integer(i64::MIN)]);
        assert_eq!(&payload[2..], &i64::MIN.to_be_bytes());
        let payload = encode(&[Value::Integer(i64::MAX)]);
        assert_eq!(&payload[2..], &i64::MAX.to_be_bytes());
    }

    #[test]
    fn real_edge_cases_round_trip_and_nan_reads_as_null() {
        let reals = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            std::f64::consts::PI,
            1.0e308,
            5.0e-324,
        ];
        for real in reals {
            let payload = encode(&[Value::Real(real)]);
            assert_eq!(parse(&payload).unwrap(), vec![Value::Real(real)], "{real}");
        }
        // Every NaN bit pattern (quiet, signaling, negative) reads as NULL,
        // like SQLite.
        for bits in [
            f64::NAN.to_bits(),
            (-f64::NAN).to_bits(),
            0x7ff0_0000_0000_0001,
            0xfff8_0000_0000_0000,
        ] {
            let mut payload = vec![0x02, 0x07];
            payload.extend_from_slice(&bits.to_be_bytes());
            assert_eq!(parse(&payload).unwrap(), vec![Value::Null], "{bits:#x}");
        }
    }

    #[test]
    fn text_and_blob_edge_cases_round_trip() {
        let values = vec![
            Value::Text(String::new()),
            Value::Blob(Vec::new()),
            Value::Text("a\0b".to_owned()),
            Value::Text("\0".to_owned()),
            Value::Text("é漢😀".to_owned()),
            Value::Blob(vec![0]),
            Value::Blob(vec![0xff; 3]),
        ];
        let payload = encode(&values);
        assert_eq!(parse(&payload).unwrap(), values);
        // Empty text is serial 13 and the empty blob serial 12; both have no
        // body bytes.
        assert_eq!(encode(&[Value::Text(String::new())]), vec![0x02, 13]);
        assert_eq!(encode(&[Value::Blob(Vec::new())]), vec![0x02, 12]);
    }

    #[test]
    fn utf16_text_decodes_like_sqlite() {
        // BMP text in both byte orders.
        assert_eq!(decode_text(b"h\0i\0", TextEncoding::Utf16Le).unwrap(), "hi");
        assert_eq!(
            decode_text(&[0x00, 0x68, 0x00, 0x69], TextEncoding::Utf16Be).unwrap(),
            "hi"
        );
        // Surrogate pairs become one char.
        assert_eq!(
            decode_text(&[0x3D, 0xD8, 0x00, 0xDE], TextEncoding::Utf16Le).unwrap(),
            "😀"
        );
        assert_eq!(
            decode_text(&[0xD8, 0x3D, 0xDE, 0x00], TextEncoding::Utf16Be).unwrap(),
            "😀"
        );
        // Embedded NUL code units are preserved.
        assert_eq!(
            decode_text(&[0x61, 0x00, 0x00, 0x00, 0x62, 0x00], TextEncoding::Utf16Le).unwrap(),
            "a\0b"
        );
        // A surrogate with nothing after it becomes U+FFFD, but SQLite
        // blindly combines any surrogate with the next unit when there is
        // one (even a normal character or another surrogate).
        assert_eq!(
            decode_text(&[0x3D, 0xD8], TextEncoding::Utf16Le).unwrap(),
            "\u{FFFD}"
        );
        assert_eq!(
            decode_text(&[0x00, 0xDE], TextEncoding::Utf16Le).unwrap(),
            "\u{FFFD}"
        );
        assert_eq!(
            decode_text(&[0x3D, 0xD8, 0x42, 0x00], TextEncoding::Utf16Le).unwrap(),
            "\u{1F442}"
        );
        assert_eq!(
            decode_text(&[0x3D, 0xD8, 0x3D, 0xD8, 0x00, 0xDE], TextEncoding::Utf16Le).unwrap(),
            "\u{1F43D}\u{FFFD}"
        );
        // A trailing odd byte is ignored.
        assert_eq!(
            decode_text(&[0x41, 0x00, 0x42], TextEncoding::Utf16Le).unwrap(),
            "A"
        );
    }

    #[test]
    fn text_encodes_and_round_trips_in_every_encoding() {
        for encoding in [
            TextEncoding::Utf8,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
        ] {
            for text in ["", "a", "héllo", "😀", "漢字", "a\0b", "\u{FFFD}"] {
                let bytes = encode_text(text, encoding);
                assert_eq!(
                    decode_text(&bytes, encoding).unwrap(),
                    text,
                    "{encoding:?} {text:?}"
                );
            }
        }
        assert_eq!(encode_text("A", TextEncoding::Utf16Le), vec![0x41, 0x00]);
        assert_eq!(encode_text("A", TextEncoding::Utf16Be), vec![0x00, 0x41]);
        assert_eq!(
            encode_text("😀", TextEncoding::Utf16Le),
            vec![0x3D, 0xD8, 0x00, 0xDE]
        );
    }

    #[test]
    fn records_round_trip_in_every_encoding() {
        let values = vec![
            Value::Text("héllo".into()),
            Value::Blob(vec![0, 0xff]),
            Value::Text("a\0b".into()),
            Value::Integer(-5),
            Value::Null,
        ];
        for encoding in [
            TextEncoding::Utf8,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
        ] {
            let payload = encode_with(&values, encoding);
            assert_eq!(parse_with(&payload, encoding).unwrap(), values);
            let targets: Vec<FieldTarget> = (0..values.len())
                .map(|field| FieldTarget { field, out: field })
                .collect();
            let mut out = vec![Value::Null; values.len()];
            decode_projected_with(&payload, &targets, &mut out, encoding).unwrap();
            assert_eq!(out, values);
        }
    }

    #[test]
    fn binary_collation_compares_raw_utf16_bytes() {
        // In a UTF-16 database BINARY compares the stored bytes, so "😀"
        // (D83D DE00) sorts before 'z' (007A) in little endian.
        assert_eq!(
            Collation::Binary.compare_text("😀", "z", TextEncoding::Utf16Le),
            Ordering::Less
        );
        assert_eq!(
            Collation::Binary.compare_text("😀", "z", TextEncoding::Utf16Be),
            Ordering::Greater
        );
        // UTF-8 and the other collations keep their usual order.
        assert_eq!(
            Collation::Binary.compare_text("😀", "z", TextEncoding::Utf8),
            Ordering::Greater
        );
        assert_eq!(
            Collation::NoCase.compare_text("AbC", "aBc", TextEncoding::Utf16Le),
            Ordering::Equal
        );
        assert_eq!(
            Collation::RTrim.compare_text("a ", "a", TextEncoding::Utf16Le),
            Ordering::Equal
        );
    }

    #[test]
    fn large_payloads_round_trip() {
        // Big enough that the field serial types and the header size itself
        // need multi-byte varints.
        let text = "ab\0é".repeat(40_000);
        let blob: Vec<u8> = (0..100_000).map(|index| (index % 251) as u8).collect();
        let values = vec![Value::Text(text), Value::Blob(blob), Value::Null];
        let payload = encode(&values);
        assert_ne!(payload[1] & 0x80, 0, "serial type should be multi-byte");
        assert_eq!(parse(&payload).unwrap(), values);
        assert_eq!(field_count(&payload).unwrap(), 3);

        // Enough fields that the header size itself needs a multi-byte varint.
        let many = vec![Value::Null; 200];
        let payload = encode(&many);
        assert_ne!(payload[0] & 0x80, 0, "header size should be multi-byte");
        assert_eq!(parse(&payload).unwrap(), many);
        assert_eq!(field_count(&payload).unwrap(), 200);
    }

    #[test]
    fn invalid_utf8_text_is_a_clear_error() {
        // serial = 13 + 2 * len for TEXT; each body is invalid UTF-8.
        for body in [vec![0x80], vec![0xc3, 0x28], vec![0xed, 0xa0, 0x80]] {
            let serial = 13 + 2 * body.len() as u64;
            let mut payload = vec![0x02, u8::try_from(serial).unwrap()];
            payload.extend_from_slice(&body);
            match parse(&payload) {
                Err(Error::Unsupported(what)) => assert_eq!(what, "non-UTF-8 text"),
                other => panic!("expected an Unsupported error, got {other:?}"),
            }
            let targets = [FieldTarget { field: 0, out: 0 }];
            let mut out = [Value::Null];
            assert!(matches!(
                decode_projected(&payload, &targets, &mut out),
                Err(Error::Unsupported("non-UTF-8 text"))
            ));
            // field_count only walks the header, so it still counts the field.
            assert_eq!(field_count(&payload).unwrap(), 1);
        }
    }

    #[test]
    fn malformed_headers_are_rejected() {
        // Header size 0 is impossible: the size varint itself is one byte.
        assert!(matches!(parse(&[0x00]), Err(Error::InvalidDatabase(_))));
        // Header size beyond the payload.
        assert!(matches!(
            parse(&[0x05, 0x00]),
            Err(Error::InvalidDatabase(_))
        ));
        // Header claims a body byte the payload does not have.
        assert!(matches!(
            parse(&[0x02, 0x04]),
            Err(Error::InvalidDatabase(_))
        ));
        // Empty payload: not even the header size can be read.
        assert!(matches!(parse(&[]), Err(Error::InvalidDatabase(_))));
        // A header with no fields is a valid empty record.
        assert_eq!(parse(&[0x01]).unwrap(), Vec::new());
        assert_eq!(field_count(&[0x01]).unwrap(), 0);
    }

    #[test]
    fn field_count_does_not_read_past_the_header() {
        // Header size 2, then a two-byte serial-type varint that would
        // otherwise consume the first body byte.
        let payload = [0x02, 0x80, 0x01, 0x2a];
        assert!(matches!(parse(&payload), Err(Error::InvalidDatabase(_))));
        assert!(matches!(
            field_count(&payload),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn random_records_round_trip() {
        let mut state = 0x0123_4567_89ab_cdef;
        for _ in 0..1000 {
            let len = (xorshift(&mut state) % 16) as usize;
            let values: Vec<Value> = (0..len).map(|_| random_value(&mut state)).collect();
            let payload = encode(&values);
            assert_eq!(parse(&payload).unwrap(), values);
            assert_eq!(field_count(&payload).unwrap(), values.len());

            let targets: Vec<FieldTarget> = (0..values.len())
                .map(|field| FieldTarget { field, out: field })
                .collect();
            let mut out = vec![Value::Null; values.len()];
            decode_projected(&payload, &targets, &mut out).unwrap();
            assert_eq!(out, values);
        }
    }

    /// The state `decode_projected` must leave behind: fields are visited in
    /// record order, so for a shared output slot the later field wins, and
    /// absent fields leave the slot untouched.
    fn expected_projection(
        values: &[Value],
        targets: &[FieldTarget],
        out_len: usize,
    ) -> Vec<Value> {
        let mut out = vec![Value::Null; out_len];
        for (field, value) in values.iter().enumerate() {
            for target in targets.iter().filter(|target| target.field == field) {
                out[target.out] = value.clone();
            }
        }
        out
    }

    #[test]
    fn projected_decode_matches_full_decode_for_random_targets() {
        let mut state = 0xdead_beef_cafe_f00d;
        for _ in 0..500 {
            let len = (xorshift(&mut state) % 10) as usize;
            let values: Vec<Value> = (0..len).map(|_| random_value(&mut state)).collect();
            let payload = encode(&values);
            let out_len = 1 + (xorshift(&mut state) % 8) as usize;
            let target_count = (xorshift(&mut state) % 10) as usize;
            // Fields may be absent (>= len), repeated, and share slots.
            let mut targets: Vec<FieldTarget> = (0..target_count)
                .map(|_| FieldTarget {
                    field: (xorshift(&mut state) % (len as u64 + 3)) as usize,
                    out: (xorshift(&mut state) % out_len as u64) as usize,
                })
                .collect();
            let expected = expected_projection(&values, &targets, out_len);

            // Sorted targets take the cursor fast path.
            targets.sort_by_key(|target| target.field);
            let mut out = vec![Value::Null; out_len];
            decode_projected(&payload, &targets, &mut out).unwrap();
            assert_eq!(out, expected, "sorted {targets:?}");

            // Shuffled targets take the rescanning path. The expected result
            // is unchanged because a shared slot is decided by field order.
            for index in (1..targets.len()).rev() {
                let swap = (xorshift(&mut state) % (index as u64 + 1)) as usize;
                targets.swap(index, swap);
            }
            let mut out = vec![Value::Null; out_len];
            decode_projected(&payload, &targets, &mut out).unwrap();
            assert_eq!(out, expected, "shuffled {targets:?}");
        }
    }

    #[test]
    fn projected_decode_handles_duplicate_and_unsorted_targets() {
        let values = vec![
            Value::Text("zero".into()),
            Value::Real(2.5),
            Value::Integer(-7),
            Value::Blob(vec![1, 2, 3]),
        ];
        let payload = encode(&values);

        // The same field twice, into two slots.
        let targets = [
            FieldTarget { field: 2, out: 0 },
            FieldTarget { field: 2, out: 1 },
        ];
        let mut out = vec![Value::Null; 2];
        decode_projected(&payload, &targets, &mut out).unwrap();
        assert_eq!(out, vec![Value::Integer(-7), Value::Integer(-7)]);

        // Unsorted targets, two fields sharing one output slot: the later
        // field wins because fields are visited in record order.
        let targets = [
            FieldTarget { field: 3, out: 0 },
            FieldTarget { field: 1, out: 0 },
            FieldTarget { field: 0, out: 1 },
        ];
        let mut out = vec![Value::Null; 2];
        decode_projected(&payload, &targets, &mut out).unwrap();
        // fields are visited 0, 1, 3: the last write to slot 0 is field 3.
        assert_eq!(out, vec![values[3].clone(), values[0].clone()]);
    }

    #[test]
    fn projected_decode_leaves_absent_fields_untouched() {
        let payload = encode(&[Value::Integer(5)]);
        let targets = [
            FieldTarget { field: 0, out: 0 },
            FieldTarget { field: 5, out: 1 },
        ];
        let sentinel = Value::Text("sentinel".into());
        let mut out = vec![sentinel.clone(), sentinel];
        decode_projected(&payload, &targets, &mut out).unwrap();
        assert_eq!(out, vec![Value::Integer(5), Value::Text("sentinel".into())]);
    }

    fn invalid_message<T: std::fmt::Debug>(result: Result<T>) -> &'static str {
        match result {
            Err(Error::InvalidDatabase(message)) => message,
            other => panic!("expected InvalidDatabase, got {other:?}"),
        }
    }

    fn assert_invalid<T: std::fmt::Debug>(result: Result<T>, expected: &str) {
        assert_eq!(invalid_message(result), expected);
    }

    #[test]
    fn raw_field_access_matches_parse_for_every_serial_type() {
        // Values chosen so `encode` emits every integer width (serial types
        // 1..=6), the 0/1 shortcuts (8, 9), REAL (7), TEXT and BLOB.
        let values = vec![
            Value::Null,
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(-1),
            Value::Integer(300),
            Value::Integer(-70_000),
            Value::Integer(1_000_000),
            Value::Integer(1 << 40),
            Value::Integer(i64::MIN),
            Value::Real(1.5),
            Value::Text("hello".into()),
            Value::Blob(vec![0, 1, 2]),
        ];
        for encoding in [
            TextEncoding::Utf8,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
        ] {
            let payload = encode_with(&values, encoding);
            let parsed = parse_with(&payload, encoding).unwrap();

            for (field, expected) in parsed.iter().enumerate() {
                let raw = raw_field(&payload, field).unwrap().unwrap();
                assert_eq!(raw.field, field);
                assert_eq!(
                    field_len(&payload, field).unwrap(),
                    Some(raw.bytes.len()),
                    "{encoding:?} field {field}"
                );
                assert_eq!(raw.decode(encoding).unwrap(), *expected);
                let expected_integer = match expected {
                    Value::Integer(integer) => Some(*integer),
                    _ => None,
                };
                assert_eq!(raw.integer(), expected_integer);
                assert_eq!(raw.is_null(), matches!(expected, Value::Null));
                assert_eq!(raw.is_blob(), matches!(expected, Value::Blob(_)));
                assert_eq!(raw.is_text(), matches!(expected, Value::Text(_)));
            }

            // Missing trailing fields are absent, not errors.
            assert!(raw_field(&payload, values.len()).unwrap().is_none());
            assert_eq!(field_len(&payload, values.len() + 5).unwrap(), None);

            // `project_fields` writes the same values as a full parse.
            let targets: Vec<FieldTarget> = (0..values.len())
                .map(|field| FieldTarget { field, out: field })
                .collect();
            let mut out = vec![Value::Null; values.len()];
            project_fields(&payload, encoding, &targets, &mut out).unwrap();
            assert_eq!(out, parsed);

            // `visit_fields` visits every requested field once, in record
            // order, with the same borrowed bytes.
            let mut visited = Vec::new();
            visit_fields(&payload, &targets, |target, raw| {
                visited.push((target, raw));
                Ok(())
            })
            .unwrap();
            assert_eq!(visited.len(), values.len());
            for (field, (target, raw)) in visited.into_iter().enumerate() {
                assert_eq!(target, FieldTarget { field, out: field });
                assert_eq!(raw.field, field);
                assert_eq!(raw.decode(encoding).unwrap(), parsed[field]);
            }
        }
    }

    #[test]
    fn raw_field_classifies_reserved_and_empty_serial_types() {
        // Serial types 0/10/11 are NULL, 12 is the empty blob, 13 is empty
        // text, and 7 is an eight-byte real.
        let payload = record(&[0, 10, 11, 12, 13, 7], &[0; 8]);
        let parsed = parse(&payload).unwrap();
        assert_eq!(
            parsed,
            vec![
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Blob(Vec::new()),
                Value::Text(String::new()),
                Value::Real(0.0),
            ]
        );
        for field in 0..3 {
            let raw = raw_field(&payload, field).unwrap().unwrap();
            assert!(raw.is_null() && !raw.is_text() && !raw.is_blob());
            assert_eq!(raw.bytes, &[]);
        }
        let blob = raw_field(&payload, 3).unwrap().unwrap();
        assert!(blob.is_blob() && !blob.is_null() && !blob.is_text());
        assert_eq!(blob.bytes, &[]);

        let text = raw_field(&payload, 4).unwrap().unwrap();
        assert!(text.is_text() && !text.is_blob() && !text.is_null());
        assert_eq!(text.bytes, &[]);

        let real = raw_field(&payload, 5).unwrap().unwrap();
        assert!(!real.is_text() && !real.is_blob() && !real.is_null());
        assert_eq!(real.bytes.len(), 8);
        assert_eq!(real.decode(TextEncoding::Utf8).unwrap(), Value::Real(0.0));
    }

    #[test]
    fn visit_fields_handles_out_of_order_duplicate_and_missing_targets() {
        let values = vec![
            Value::Integer(7),
            Value::Real(3.5),
            Value::Text("hi".into()),
            Value::Blob(vec![0xaa, 0x00]),
            Value::Null,
        ];
        let payload = encode(&values);

        // Out-of-order targets, a repeated field going to two slots, and a
        // missing trailing field.
        let targets = [
            FieldTarget { field: 3, out: 2 },
            FieldTarget { field: 1, out: 0 },
            FieldTarget { field: 9, out: 3 },
            FieldTarget { field: 1, out: 1 },
        ];
        let mut seen = Vec::new();
        visit_fields(&payload, &targets, |target, raw| {
            seen.push((target, raw.field, raw.bytes.to_vec()));
            Ok(())
        })
        .unwrap();
        // Fields are visited in record order; within a field, targets keep
        // their input order. Field 9 is absent and never visited.
        assert_eq!(
            seen,
            vec![
                (FieldTarget { field: 1, out: 0 }, 1, 3.5f64.to_be_bytes().to_vec()),
                (FieldTarget { field: 1, out: 1 }, 1, 3.5f64.to_be_bytes().to_vec()),
                (
                    FieldTarget { field: 3, out: 2 },
                    3,
                    vec![0xaa, 0x00]
                ),
            ]
        );

        // The same targets through `project_fields`; field 9 leaves its slot
        // untouched and the repeated field fills both slots.
        let sentinel = Value::Text("sentinel".into());
        let mut out = vec![sentinel.clone(), sentinel.clone(), sentinel.clone(), sentinel];
        project_fields(&payload, TextEncoding::Utf8, &targets, &mut out).unwrap();
        assert_eq!(
            out,
            vec![
                values[1].clone(),
                values[1].clone(),
                values[3].clone(),
                Value::Text("sentinel".into()),
            ]
        );

        // Sorted targets still write shared output slots in record order, so
        // the later field wins.
        let targets = [
            FieldTarget { field: 1, out: 0 },
            FieldTarget { field: 3, out: 0 },
            FieldTarget { field: 0, out: 1 },
        ];
        let mut out = vec![Value::Null; 2];
        project_fields(&payload, TextEncoding::Utf8, &targets, &mut out).unwrap();
        assert_eq!(out, vec![values[3].clone(), values[0].clone()]);
    }

    #[test]
    fn visit_fields_propagates_visitor_errors() {
        let payload = encode(&[Value::Integer(1), Value::Integer(2)]);
        let targets = [
            FieldTarget { field: 0, out: 0 },
            FieldTarget { field: 1, out: 1 },
        ];
        let mut visits = 0;
        let result = visit_fields(&payload, &targets, |target, _| {
            visits += 1;
            if target.field == 0 {
                Err(Error::Unsupported("stop here"))
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(Error::Unsupported("stop here"))));
        assert_eq!(visits, 1);
    }

    #[test]
    fn raw_and_projected_apis_preserve_record_errors() {
        // (payload, expected message) covering malformed headers, a serial
        // type varint crossing the header end, a truncated body and an
        // empty payload.
        let cases: [(&[u8], &str); 5] = [
            (&[], "truncated varint"),
            (&[0x00], "record header size out of range"),
            (&[0x05, 0x00], "record header size out of range"),
            (&[0x02, 0x80, 0x01, 0x2a], "truncated varint"),
            (&[0x02, 0x04, 0x00], "record body truncated"),
        ];
        let targets = [FieldTarget { field: 0, out: 0 }];
        for (payload, expected) in cases {
            assert_invalid(parse(payload), expected);
            assert_invalid(parse_with(payload, TextEncoding::Utf8), expected);
            assert_invalid(
                decode_projected(payload, &targets, &mut [Value::Null]),
                expected,
            );
            assert_invalid(
                decode_projected(payload, &[], &mut []),
                expected,
            );
            assert_invalid(
                project_fields(
                    payload,
                    TextEncoding::Utf8,
                    &targets,
                    &mut [Value::Null],
                ),
                expected,
            );
            assert_invalid(
                project_fields(payload, TextEncoding::Utf8, &[], &mut []),
                expected,
            );
            assert_invalid(raw_field(payload, 0), expected);
            assert_invalid(field_len(payload, 0), expected);
            assert_invalid(
                visit_fields(payload, &[], |_, _| panic!("must not visit")),
                expected,
            );
            assert_invalid(
                visit_fields(payload, &targets, |_, _| panic!("must not visit")),
                expected,
            );
        }

        // Slot validation happens after the header check, matching
        // `decode_projected`: a bad slot on a well-formed record reports the
        // slot, while a malformed header is reported first.
        let bad_slot = [FieldTarget { field: 0, out: 1 }];
        assert_invalid(
            project_fields(
                &[0x02, 0x00],
                TextEncoding::Utf8,
                &bad_slot,
                &mut [Value::Null],
            ),
            "projected decode output slot out of range",
        );
        assert_invalid(
            project_fields(&[0x00], TextEncoding::Utf8, &bad_slot, &mut [Value::Null]),
            "record header size out of range",
        );
    }

    #[test]
    fn empty_targets_still_validate_the_whole_record() {
        // A valid record with no requested fields succeeds without visiting.
        let payload = encode(&[Value::Text("hello".into()), Value::Integer(3)]);
        let mut visits = 0;
        visit_fields(&payload, &[], |_, _| {
            visits += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(visits, 0);
        assert_invalid(
            visit_fields(&[0x02, 0x04, 0x00], &[], |_, _| panic!("must not visit")),
            "record body truncated",
        );
    }

    #[test]
    fn raw_text_field_reports_invalid_utf8_when_decoded() {
        // serial = 13 + 2 * len for TEXT; the body is invalid UTF-8.
        let payload = [0x02, 15, 0x80];
        let raw = raw_field(&payload, 0).unwrap().unwrap();
        assert!(raw.is_text());
        assert_eq!(raw.bytes, &[0x80]);
        assert!(matches!(
            raw.decode(TextEncoding::Utf8),
            Err(Error::Unsupported("non-UTF-8 text"))
        ));
        // The raw access itself does not decode the text.
        assert_eq!(field_len(&payload, 0).unwrap(), Some(1));
    }

    fn active_collations() -> usize {
        CUSTOM_COLLATIONS.with(|registry| registry.borrow().entries.len())
    }

    #[test]
    fn custom_collation_registry_does_not_grow_across_register_unregister_cycles() {
        unregister_collation("ffi7_cycle");
        assert_eq!(active_collations(), 0);

        let first = register_collation("ffi7_cycle", Rc::new(|_, _| Ordering::Equal));
        assert_eq!(first.name().as_ref(), "FFI7_CYCLE");
        assert_eq!(active_collations(), 1);
        unregister_collation("FFI7_CYCLE");
        assert_eq!(active_collations(), 0);
        assert_eq!(custom_collation_names(), Vec::<String>::new());

        // Repeated cycles with distinct names keep exactly one active entry and
        // release each name on unregistration.
        for cycle in 0..2_000u32 {
            let name = format!("ffi7_cycle_{cycle}");
            let handle = register_collation(&name, Rc::new(std::cmp::Ord::cmp));
            assert_eq!(handle.name().as_ref(), name.to_ascii_uppercase());
            assert_eq!(active_collations(), 1);
            assert_eq!(custom_collation_names(), vec![name.to_ascii_uppercase()]);
            unregister_collation(&name);
            assert_eq!(active_collations(), 0);
            assert_eq!(custom_collation_names(), Vec::<String>::new());
        }
    }

    #[test]
    fn re_registering_custom_collation_updates_live_handles() {
        unregister_collation("ffi7_update");
        let handle = register_collation("ffi7_update", Rc::new(std::cmp::Ord::cmp));
        assert_eq!(handle.compare(b"a", b"b"), Ordering::Less);
        assert_eq!(
            handle.compare_text("a", "b", TextEncoding::Utf8),
            Ordering::Less
        );
        assert_eq!(active_collations(), 1);

        let replacement = register_collation("FFI7_UPDATE", Rc::new(|left, right| right.cmp(left)));
        assert_eq!(replacement, handle);
        assert_eq!(handle.compare(b"a", b"b"), Ordering::Greater);
        assert_eq!(
            handle.compare_text("a", "b", TextEncoding::Utf8),
            Ordering::Greater
        );
        assert_eq!(Collation::from_name("FfI7_Update"), Some(handle));
        assert_eq!(custom_collation_names(), vec!["FFI7_UPDATE".to_owned()]);
        assert_eq!(active_collations(), 1);

        unregister_collation("FFI7_UPDATE");
        assert_eq!(active_collations(), 0);
    }

    #[test]
    fn unregistered_custom_collation_falls_back_to_binary() {
        unregister_collation("ffi7_gone");
        let handle = register_collation("ffi7_gone", Rc::new(|_, _| Ordering::Equal));
        assert_eq!(handle.compare(b"a", b"b"), Ordering::Equal);
        assert_eq!(
            handle.compare_text("a", "b", TextEncoding::Utf8),
            Ordering::Equal
        );
        assert_eq!(handle.name().as_ref(), "FFI7_GONE");
        assert_eq!(Collation::from_name("ffi7_gone"), Some(handle));

        unregister_collation("FFI7_GONE");
        assert_eq!(handle.compare(b"a", b"b"), Ordering::Less);
        assert_eq!(
            handle.compare_text("b", "a", TextEncoding::Utf8),
            Ordering::Greater
        );
        assert_eq!(handle.name().as_ref(), "BINARY");
        assert_eq!(Collation::from_name("ffi7_gone"), None);
        assert_eq!(custom_collation_names(), Vec::<String>::new());
        assert_eq!(active_collations(), 0);
    }

    #[test]
    fn pragma_collation_list_includes_custom_collations_in_registration_order() {
        unregister_collation("ffi7_first");
        unregister_collation("ffi7_second");
        let first = register_collation("ffi7_first", Rc::new(std::cmp::Ord::cmp));
        let second = register_collation("ffi7_second", Rc::new(|_, _| Ordering::Equal));

        // Re-registering updates the callback and keeps the existing id and
        // registration position.
        let updated = register_collation("FFI7_FIRST", Rc::new(|left, right| right.cmp(left)));
        assert_eq!(updated, first);
        assert_eq!(first.compare(b"a", b"b"), Ordering::Greater);
        assert_eq!(second.compare(b"a", b"b"), Ordering::Equal);

        let mut pager = crate::storage::pager::Pager::open_memory().unwrap();
        let list = |pager: &mut crate::storage::pager::Pager| -> Vec<String> {
            crate::exec::executor::execute(pager, "PRAGMA collation_list;")
                .unwrap()
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(Value::to_cli_string)
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect()
        };
        assert_eq!(
            list(&mut pager),
            vec![
                "0|decimal",
                "1|BINARY",
                "2|NOCASE",
                "3|RTRIM",
                "4|uint",
                "5|FFI7_FIRST",
                "6|FFI7_SECOND",
            ]
        );

        unregister_collation("FFI7_FIRST");
        assert_eq!(
            list(&mut pager),
            vec![
                "0|decimal",
                "1|BINARY",
                "2|NOCASE",
                "3|RTRIM",
                "4|uint",
                "5|FFI7_SECOND",
            ]
        );
        assert_eq!(first.compare(b"a", b"b"), Ordering::Less);
        assert_eq!(second.compare(b"a", b"b"), Ordering::Equal);

        unregister_collation("ffi7_second");
        assert_eq!(
            list(&mut pager),
            vec![
                "0|decimal",
                "1|BINARY",
                "2|NOCASE",
                "3|RTRIM",
                "4|uint",
            ]
        );
        assert_eq!(second.compare(b"a", b"b"), Ordering::Less);
        assert_eq!(active_collations(), 0);
    }
}