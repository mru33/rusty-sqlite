//! Record encoding: SQLite's row format.
//!
//! A record is a header of serial types followed by the values' bodies.
//! See <https://sqlite.org/fileformat2.html#record_format>.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    storage::pager::TextEncoding,
};

use super::varint;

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
}

impl Collation {
    /// Resolves a collation name (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "BINARY" => Some(Self::Binary),
            "NOCASE" => Some(Self::NoCase),
            "RTRIM" => Some(Self::RTrim),
            _ => None,
        }
    }

    /// Compares two text values as bytes.
    #[must_use]
    pub fn compare(self, left: &[u8], right: &[u8]) -> Ordering {
        match self {
            Self::Binary => left.cmp(right),
            Self::RTrim => trim_end_spaces(left).cmp(trim_end_spaces(right)),
            Self::NoCase => nocase_compare(left, right),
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
            return Self::Blob;
        };
        let name = name.to_ascii_uppercase();
        if name.contains("INT") {
            Self::Integer
        } else if name.contains("CHAR") || name.contains("CLOB") || name.contains("TEXT") {
            Self::Text
        } else if name.contains("BLOB") || name.trim().is_empty() {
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
        self.compare_with_encoding(other, collation, TextEncoding::Utf8)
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
        self.sort_cmp_with_encoding(other, collation, TextEncoding::Utf8)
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

/// Formats a float like SQLite 3.55 (`%!.17g` with round-trip reduction).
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

    // 17 correctly rounded significant digits and the decimal exponent.
    let scientific = format!("{magnitude:.16e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let mut digits: Vec<u8> = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|byte| byte - b'0')
        .collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    // Position of the decimal point relative to the digits.
    let mut i_dp = exponent + 1;
    let mut n = digits.len();

    // SQLite reduces the precision when a shorter decimal round-trips.
    let mut round = digits.len();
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

/// Parses a record payload into its values, assuming UTF-8 text.
pub fn parse(payload: &[u8]) -> Result<Vec<Value>> {
    parse_with(payload, TextEncoding::Utf8)
}

/// Parses a record payload into its values, decoding TEXT fields from
/// `encoding` into UTF-8.
pub fn parse_with(payload: &[u8], encoding: TextEncoding) -> Result<Vec<Value>> {
    let (header_size, varint_len) = varint::read(payload)?;
    let header_size = usize::try_from(header_size)
        .map_err(|_| Error::InvalidDatabase("record header too large"))?;
    if header_size < varint_len || header_size > payload.len() {
        return Err(Error::InvalidDatabase("record header size out of range"));
    }

    // Walk the header and body with two cursors: no intermediate Vec of
    // serial types, and the values are built in one pass.
    let mut values = Vec::new();
    let mut header = varint_len;
    let mut body = header_size;
    while header < header_size {
        let (serial_type, len) = varint::read(&payload[header..header_size])?;
        header += len;
        let end = body
            .checked_add(serial_size(serial_type))
            .ok_or(Error::InvalidDatabase("record body size overflow"))?;
        let value = payload
            .get(body..end)
            .ok_or(Error::InvalidDatabase("record body truncated"))?;
        values.push(decode(serial_type, value, encoding)?);
        body = end;
    }
    Ok(values)
}

/// Number of fields stored in a record payload.
pub fn field_count(payload: &[u8]) -> Result<usize> {
    let (header_size, varint_len) = varint::read(payload)?;
    let header_size = usize::try_from(header_size)
        .map_err(|_| Error::InvalidDatabase("record header too large"))?;
    if header_size < varint_len || header_size > payload.len() {
        return Err(Error::InvalidDatabase("record header size out of range"));
    }
    let mut header = varint_len;
    let mut count = 0;
    while header < header_size {
        // Restrict the serial-type varint to the header, exactly like `parse`:
        // it must never consume the first body byte.
        let (_, len) = varint::read(&payload[header..header_size])?;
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
pub fn decode_projected_with(
    payload: &[u8],
    targets: &[FieldTarget],
    out: &mut [Value],
    encoding: TextEncoding,
) -> Result<()> {
    let (header_size, varint_len) = varint::read(payload)?;
    let header_size = usize::try_from(header_size)
        .map_err(|_| Error::InvalidDatabase("record header too large"))?;
    if header_size < varint_len || header_size > payload.len() {
        return Err(Error::InvalidDatabase("record header size out of range"));
    }
    // Validate every slot once, even for fields the record does not have.
    if targets.iter().any(|target| target.out >= out.len()) {
        return Err(Error::InvalidDatabase(
            "projected decode output slot out of range",
        ));
    }

    let mut header = varint_len;
    let mut body = header_size;
    let mut field = 0;
    // Sorted targets (the common identity projection) advance a cursor
    // instead of rescanning the list for every field.
    let sorted = targets
        .windows(2)
        .all(|pair| pair[0].field <= pair[1].field);
    let mut cursor = 0;
    while header < header_size {
        let (serial_type, len) = varint::read(&payload[header..header_size])?;
        header += len;
        let size = serial_size(serial_type);
        let end = body
            .checked_add(size)
            .ok_or(Error::InvalidDatabase("record body size overflow"))?;
        let bytes = payload
            .get(body..end)
            .ok_or(Error::InvalidDatabase("record body truncated"))?;
        if sorted {
            while cursor < targets.len() && targets[cursor].field < field {
                cursor += 1;
            }
            let start = cursor;
            while cursor < targets.len() && targets[cursor].field == field {
                cursor += 1;
            }
            assign_targets(
                targets[start..cursor].iter(),
                out,
                serial_type,
                bytes,
                encoding,
            )?;
        } else {
            assign_targets(
                targets.iter().filter(|target| target.field == field),
                out,
                serial_type,
                bytes,
                encoding,
            )?;
        }
        body = end;
        field += 1;
    }
    Ok(())
}

/// Decodes one field once and writes it to every target slot.
fn assign_targets<'a>(
    targets: impl Iterator<Item = &'a FieldTarget>,
    out: &mut [Value],
    serial_type: u64,
    bytes: &[u8],
    encoding: TextEncoding,
) -> Result<()> {
    let mut decoded: Option<Value> = None;
    for target in targets {
        let slot = out.get_mut(target.out).ok_or(Error::InvalidDatabase(
            "projected decode output slot out of range",
        ))?;
        *slot = if let Some(value) = &decoded {
            value.clone()
        } else {
            let value = decode(serial_type, bytes, encoding)?;
            decoded = Some(value.clone());
            value
        };
    }
    Ok(())
}

/// Encodes values into a record payload, storing TEXT as UTF-8.
pub fn encode(values: &[Value]) -> Vec<u8> {
    encode_with(values, TextEncoding::Utf8)
}

/// Encodes values into a record payload, storing TEXT in `encoding`.
pub fn encode_with(values: &[Value], encoding: TextEncoding) -> Vec<u8> {
    // Size the header and body first so the output is allocated once. The
    // serial type of a value is cheap to recompute when writing, so no
    // intermediate vectors are needed.
    let mut serial_bytes = 0usize;
    let mut body_len = 0usize;
    for value in values {
        let serial_type = serial_type(value, encoding);
        serial_bytes += varint::encoded_len(serial_type);
        body_len += serial_size(serial_type);
    }

    // The header size includes its own varint, so solve for it.
    let mut header_size = serial_bytes + 1;
    loop {
        let size_len = varint::encoded_len(header_size as u64);
        if serial_bytes + size_len == header_size {
            break;
        }
        header_size = serial_bytes + size_len;
    }

    let mut out = Vec::with_capacity(header_size + body_len);
    varint::encode_into(header_size as u64, &mut out);
    for value in values {
        varint::encode_into(serial_type(value, encoding), &mut out);
    }
    for value in values {
        encode_body(value, encoding, &mut out);
    }
    out
}

fn integer_serial(value: i64) -> u64 {
    match value {
        0 => 8,
        1 => 9,
        v if (-128..=127).contains(&v) => 1,
        v if (-32_768..=32_767).contains(&v) => 2,
        v if (-8_388_608..=8_388_607).contains(&v) => 3,
        v if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&v) => 4,
        v if (-(1 << 47)..(1 << 47)).contains(&v) => 5,
        _ => 6,
    }
}

fn integer_width(serial_type: u64) -> usize {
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

fn serial_type(value: &Value, encoding: TextEncoding) -> u64 {
    match value {
        Value::Null => 0,
        Value::Integer(value) => integer_serial(*value),
        Value::Real(_) => 7,
        Value::Text(text) => 13 + 2 * encoded_text_len(text, encoding) as u64,
        Value::Blob(blob) => 12 + 2 * blob.len() as u64,
    }
}

fn encode_body(value: &Value, encoding: TextEncoding, body: &mut Vec<u8>) {
    match value {
        Value::Null => {}
        Value::Integer(value) => {
            let width = integer_width(integer_serial(*value));
            let bytes = value.to_be_bytes();
            body.extend_from_slice(&bytes[8 - width..]);
        }
        Value::Real(value) => body.extend_from_slice(&value.to_be_bytes()),
        Value::Text(text) => body.extend_from_slice(&encode_text(text, encoding)),
        Value::Blob(blob) => body.extend_from_slice(blob),
    }
}

/// Byte length of `text` once stored in `encoding`.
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
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(unit).collect();
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        index += 1;
        match unit {
            0xD800..=0xDBFF => {
                // A high surrogate only combines with a following low one;
                // anything else becomes the replacement character.
                let low = units.get(index).copied();
                match low {
                    Some(low) if (0xDC00..=0xDFFF).contains(&low) => {
                        let code = 0x1_0000
                            + ((u32::from(unit) - 0xD800) << 10)
                            + (u32::from(low) - 0xDC00);
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        index += 1;
                    }
                    _ => out.push('\u{FFFD}'),
                }
            }
            0xDC00..=0xDFFF => out.push('\u{FFFD}'),
            _ => out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')),
        }
    }
    out
}

/// Encodes UTF-8 text for storage in `encoding`.
#[must_use]
pub fn encode_text(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf16Le => {
            let mut out = Vec::with_capacity(text.len() * 2);
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            out
        }
        TextEncoding::Utf16Be => {
            let mut out = Vec::with_capacity(text.len() * 2);
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            out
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

fn decode(serial_type: u64, body: &[u8], encoding: TextEncoding) -> Result<Value> {
    Ok(match serial_type {
        0 | 10 | 11 => Value::Null,
        1..=6 => Value::Integer(read_signed_be(body)),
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
fn read_signed_be(bytes: &[u8]) -> i64 {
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
        // Unpaired surrogates become U+FFFD; a high surrogate not followed
        // by a low one does not consume the next unit.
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
            "\u{FFFD}B"
        );
        assert_eq!(
            decode_text(&[0x3D, 0xD8, 0x3D, 0xD8, 0x00, 0xDE], TextEncoding::Utf16Le).unwrap(),
            "\u{FFFD}😀"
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
}
