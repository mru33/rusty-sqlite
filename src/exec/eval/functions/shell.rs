//! Functions contributed by the SQLite command-line shell's built-in
//! extensions.
//!
//! The reference shell registers a collection of extensions (base64, base85,
//! shathree, sha1, decimal, ieee754, regexp, zipfile, sqlar, ...) on every
//! connection. The engine exposes the same names so `PRAGMA function_list`
//! matches and the SQL works in embedded use as well as in the CLI.

use std::{
    fmt::Write as _,
    io::Write as _,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    error::{Error, Result},
    exec::eval::c_text,
    storage::record::Value,
};

use super::{super::numeric, SqlRunner};

/// Parse an integer from text the way SQLite's `sqlite3Atoi64()` does:
/// skip leading whitespace, read an optional sign and decimal digits, and
/// stop at the first non-digit. Overflow saturates to `INT64_MIN/MAX`.
fn parse_int64_text(text: &str) -> i64 {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        i += 1;
    }
    if i >= bytes.len() {
        return 0;
    }
    let negative = match bytes[i] {
        b'-' => {
            i += 1;
            true
        }
        b'+' => {
            i += 1;
            false
        }
        _ => false,
    };
    let start = i;
    let mut value: u64 = 0;
    let mut overflow = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let digit = u64::from(bytes[i] - b'0');
        if value > (u64::MAX - digit) / 10 {
            overflow = true;
        } else {
            value = value * 10 + digit;
        }
        i += 1;
    }
    if i == start {
        return 0;
    }
    if negative {
        let limit = (i64::MAX as u64) + 1;
        if overflow || value >= limit {
            i64::MIN
        } else {
            -(value as i64)
        }
    } else if overflow || value > i64::MAX as u64 {
        i64::MAX
    } else {
        value as i64
    }
}

/// SQLite's `sqlite3_value_int64()` conversion.
pub(super) fn value_i64(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::Integer(integer) => *integer,
        Value::Real(real) => *real as i64,
        Value::Text(text) => parse_int64_text(text),
        Value::Blob(bytes) => parse_int64_text(&String::from_utf8_lossy(bytes)),
    }
}

/// `zeroblob()`: a blob of N zero bytes.
pub(super) fn zeroblob(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            let count = value_i64(value);
            let count = usize::try_from(count.max(0)).unwrap_or(0);
            crate::exec::executor::check_length(count)?;
            Ok(Value::Blob(vec![0; count]))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `random()`: a pseudo-random 64-bit integer.
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn random(_name: &str, _args: &[Value]) -> Result<Value> {
    Ok(Value::Integer(next_random() as i64))
}

/// `randomblob()`: N pseudo-random bytes (at least one).
pub(super) fn randomblob(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            let count = value_i64(value);
            let count = usize::try_from(count.max(1)).unwrap_or(1);
            crate::exec::executor::check_length(count)?;
            let mut bytes = vec![0u8; count];
            for byte in &mut bytes {
                *byte = next_random() as u8;
            }
            Ok(Value::Blob(bytes))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

static RANDOM_STATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RANDOM_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// xorshift64* seeded from the clock and a counter.
fn next_random() -> u64 {
    use std::sync::atomic::Ordering as AtomicOrdering;
    let mut state = RANDOM_STATE.load(AtomicOrdering::Relaxed);
    if state == 0 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        let seed = (nanos
            ^ RANDOM_COUNTER
                .fetch_add(1, AtomicOrdering::Relaxed)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15))
            | 1;
        state = match RANDOM_STATE.compare_exchange(
            0,
            seed,
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => seed,
            Err(actual) => actual,
        };
    }
    loop {
        let mut next = state;
        next ^= next << 13;
        next ^= next >> 7;
        next ^= next << 17;
        match RANDOM_STATE.compare_exchange_weak(
            state,
            next,
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => return next.wrapping_mul(0x2545_F491_4F6C_DD1D),
            Err(actual) => state = actual,
        }
    }
}

/// SQLite's `sqlite3_value_int()` conversion (32-bit truncation).
pub(super) fn value_i32(value: &Value) -> i32 {
    value_i64(value) as i32
}

/// SQLite's `sqlite3_value_double()` conversion.
pub(super) fn value_double(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Integer(integer) => *integer as f64,
        Value::Real(real) => *real,
        Value::Text(_) | Value::Blob(_) => numeric(value).map_or(0.0, |n| n.to_f64()),
    }
}

/// The non-NULL text rendering of a value, as `sqlite3_value_text()`.
fn value_text(value: &Value) -> Option<String> {
    if value.is_null() {
        None
    } else {
        Some(value.to_cli_string())
    }
}

/// A numeric conversion result, normalising NaN to SQL NULL like
/// `sqlite3_result_double()` does.
fn double_result(value: f64) -> Value {
    if value.is_nan() {
        Value::Null
    } else {
        Value::Real(value)
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// ---------------------------------------------------------------------------
// base64

const B64_NUMERALS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_DARK_MAX: usize = 72;

/// Decoding table classes, matching base64.c.
const B64_PAD: u8 = 0x80;
const B64_WS: u8 = 0x81;
const B64_ND: u8 = 0x82;

fn b64_class(c: u8) -> u8 {
    match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        b'=' | 0x80..=0xff => B64_PAD,
        b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r' => B64_WS,
        _ => B64_ND,
    }
}

fn is_b64_digit(class: u8) -> bool {
    class < 0x80
}

fn base64_numeral(digit: u8) -> char {
    char::from(B64_NUMERALS[usize::from(digit)])
}

fn to_base64(input: &[u8]) -> String {
    let mut out = String::new();
    let mut index = 0;
    let mut column = 0usize;
    while input.len() - index >= 3 {
        out.push(base64_numeral(input[index] >> 2));
        out.push(base64_numeral(
            ((input[index] << 4) | (input[index + 1] >> 4)) & 0x3f,
        ));
        out.push(base64_numeral(
            ((input[index + 1] & 0x0f) << 2) | (input[index + 2] >> 6),
        ));
        out.push(base64_numeral(input[index + 2] & 0x3f));
        index += 3;
        column += 4;
        if column >= B64_DARK_MAX || input.len() - index == 0 {
            out.push('\n');
            column = 0;
        }
    }
    if input.len() - index > 0 {
        let remaining = input.len() - index;
        let count = remaining + 1;
        let mut qv = u64::from(input[index]);
        index += 1;
        for offset in 1..3 {
            qv <<= 8;
            if offset < remaining {
                qv |= u64::from(input[index]);
                index += 1;
            }
        }
        let mut group = ['='; 4];
        for position in (0..4).rev() {
            if position < count {
                group[position] = base64_numeral((qv & 0x3f) as u8);
            }
            qv >>= 6;
        }
        for character in group {
            out.push(character);
        }
        out.push('\n');
    }
    out
}

fn from_base64(input: &[u8]) -> Vec<u8> {
    let mut remaining = input.len();
    if remaining > 0 && input[remaining - 1] == b'\n' {
        remaining -= 1;
    }
    let mut pos = 0usize;
    let mut out = Vec::new();
    let nboi = [0usize, 0, 1, 2, 3];
    while remaining > 0 && input[pos] != b'=' {
        // skipNonB64: stops on NUL as well as non-numerals.
        while remaining > 0 && input[pos] != 0 && !is_b64_digit(b64_class(input[pos])) {
            pos += 1;
            remaining -= 1;
        }
        let mut qv = 0u64;
        let mut nac = 0usize;
        let mut ndg = 0usize;
        if remaining >= 4 {
            let d0 = b64_class(input[pos]);
            let d1 = b64_class(input[pos + 1]);
            let d2 = b64_class(input[pos + 2]);
            let d3 = b64_class(input[pos + 3]);
            if is_b64_digit(d0 | d1 | d2 | d3) {
                // `d0 | d1 | d2 | d3 < 0x80` is not the same test when
                // OR-ing, so test each digit explicitly.
                if is_b64_digit(d0) && is_b64_digit(d1) && is_b64_digit(d2) && is_b64_digit(d3) {
                    qv = (u64::from(d0) << 18)
                        | (u64::from(d1) << 12)
                        | (u64::from(d2) << 6)
                        | u64::from(d3);
                    out.push(((qv >> 16) & 0xff) as u8);
                    out.push(((qv >> 8) & 0xff) as u8);
                    out.push((qv & 0xff) as u8);
                    pos += 4;
                    remaining -= 4;
                    continue;
                }
            }
        }
        while nac < 4 && remaining > 0 {
            let class = b64_class(input[pos]);
            if is_b64_digit(class) {
                qv = (qv << 6) | u64::from(class);
                nac += 1;
                ndg += 1;
            } else if class == B64_PAD {
                qv <<= 6;
                nac += 1;
            } else if class != B64_WS {
                remaining = 0;
                pos += 1;
                break;
            }
            pos += 1;
            remaining -= 1;
        }
        qv <<= 6 * (4 - nac);
        let nbo = nboi[ndg];
        if nbo >= 1 {
            out.push(((qv >> 16) & 0xff) as u8);
        }
        if nbo >= 2 {
            out.push(((qv >> 8) & 0xff) as u8);
        }
        if nbo >= 3 {
            out.push((qv & 0xff) as u8);
        }
    }
    out
}

/// `base64(X)`: blob -> base64 text, text -> blob.
pub(super) fn base64(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Blob(blob)] => Ok(Value::Text(to_base64(blob))),
        [Value::Text(text)] => Ok(Value::Blob(from_base64(text.as_bytes()))),
        [_] => Err(Error::Message(
            "base64 accepts only blob or text".to_owned(),
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

// ---------------------------------------------------------------------------
// base85

const B85_DARK_MAX: usize = 80;

fn b85_class(c: u8) -> u8 {
    u8::from(c >= b'#') + u8::from(c > b'&') + u8::from(c >= b'*') + u8::from(c > b'z')
}

fn is_b85(c: u8) -> bool {
    b85_class(c) & 1 != 0
}

fn b85_offset(class: u8) -> u8 {
    match class {
        1 => b'#',
        3 => b'*' - 4,
        _ => 0,
    }
}

fn b85_numeral(digit: u8) -> char {
    if digit < 4 {
        char::from(digit + b'#')
    } else {
        char::from(digit - 4 + b'*')
    }
}

fn to_base85(input: &[u8]) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    let mut column = 0usize;
    while input.len() - index >= 4 {
        let mut qb = (u64::from(input[index]) << 24)
            | (u64::from(input[index + 1]) << 16)
            | (u64::from(input[index + 2]) << 8)
            | u64::from(input[index + 3]);
        let mut group = ['\0'; 5];
        for position in (0..5).rev() {
            group[position] = b85_numeral((qb % 85) as u8);
            qb /= 85;
        }
        out.extend(group);
        index += 4;
        column += 5;
        if column >= B85_DARK_MAX {
            out.push('\n');
            column = 0;
        }
    }
    if input.len() - index > 0 {
        let remaining = input.len() - index;
        let count = remaining + 1;
        let mut qv = u64::from(input[index]);
        index += 1;
        for _ in 1..remaining {
            qv = (qv << 8) | u64::from(input[index]);
            index += 1;
        }
        column += count;
        let mut group = vec!['\0'; count];
        for position in (0..count).rev() {
            group[position] = b85_numeral((qv % 85) as u8);
            qv /= 85;
        }
        out.extend(group);
    }
    if column > 0 {
        out.push('\n');
    }
    out
}

fn from_base85(input: &[u8]) -> Vec<u8> {
    let mut remaining = input.len();
    if remaining > 0 && input[remaining - 1] == b'\n' {
        remaining -= 1;
    }
    let mut pos = 0usize;
    let mut out = Vec::new();
    let nboi = [0usize, 0, 1, 2, 3, 4];
    while remaining > 0 {
        while remaining > 0 && input[pos] != 0 && !is_b85(input[pos]) {
            pos += 1;
            remaining -= 1;
        }
        let mut qv = 0u64;
        let mut nti = remaining.min(5);
        let mut nbo = nboi[nti];
        if nbo == 0 {
            break;
        }
        while nti > 0 {
            let c = input[pos];
            pos += 1;
            remaining -= 1;
            let class = b85_class(c);
            if class == 0 || class & 1 == 0 {
                break;
            }
            let digit = c - b85_offset(class);
            qv = qv * 85 + u64::from(digit);
            nti -= 1;
        }
        nbo -= nti;
        if nbo >= 4 {
            out.push(((qv >> 24) & 0xff) as u8);
        }
        if nbo >= 3 {
            out.push(((qv >> 16) & 0xff) as u8);
        }
        if nbo >= 2 {
            out.push(((qv >> 8) & 0xff) as u8);
        }
        if nbo >= 1 {
            out.push((qv & 0xff) as u8);
        }
    }
    out
}

/// `base85(X)`: blob -> base85 text, text -> blob.
pub(super) fn base85(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Blob(blob)] => Ok(Value::Text(to_base85(blob))),
        [Value::Text(text)] => Ok(Value::Blob(from_base85(text.as_bytes()))),
        [_] => Err(Error::Message(
            "base85 accepts only blob or text.".to_owned(),
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `is_base85(T)`: whether text contains only base85 numerals and whitespace.
pub(super) fn is_base85(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [Value::Text(text)] => {
            let bytes = text.as_bytes();
            let mut clean = true;
            for &byte in bytes {
                if byte == 0 {
                    break;
                }
                if !is_b85(byte) && !is_space(byte) {
                    clean = false;
                    break;
                }
            }
            Ok(Value::Integer(i64::from(clean)))
        }
        [_] => Err(Error::Message(
            "is_base85 accepts only text or NULL".to_owned(),
        )),
        _ => Err(Error::Function(name.to_owned())),
    }
}

// ---------------------------------------------------------------------------
// SHA-3 and SHA-1

const SHA3_ROUND_CONSTANTS: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

const SHA3_ROTATION: [[u32; 5]; 5] = [
    [0, 36, 3, 41, 18],
    [1, 44, 10, 45, 2],
    [62, 6, 43, 15, 61],
    [28, 55, 25, 21, 56],
    [27, 20, 39, 8, 14],
];

#[derive(Clone, Debug)]
struct Sha3 {
    lanes: [u64; 25],
    rate: usize,
    loaded: usize,
    digest: usize,
}

impl Sha3 {
    fn new(bits: usize) -> Self {
        let rate = (1600 - 2 * bits.next_multiple_of(32)) / 8;
        Self {
            lanes: [0; 25],
            rate,
            loaded: 0,
            digest: bits / 8,
        }
    }

    fn update(&mut self, data: &[u8]) {
        for &byte in data {
            self.lanes[self.loaded / 8] ^= u64::from(byte) << (8 * (self.loaded % 8));
            self.loaded += 1;
            if self.loaded == self.rate {
                sha3_permute(&mut self.lanes);
                self.loaded = 0;
            }
        }
    }

    fn finalize(mut self) -> Vec<u8> {
        let mut padding = vec![0u8; self.rate - self.loaded];
        padding[0] = 0x06;
        if let Some(last) = padding.last_mut() {
            *last |= 0x80;
        }
        self.update(&padding);
        let mut out = Vec::with_capacity(self.digest);
        loop {
            for lane in &self.lanes[..self.rate / 8] {
                let bytes = lane.to_le_bytes();
                let take = (self.digest - out.len()).min(8);
                out.extend_from_slice(&bytes[..take]);
                if out.len() == self.digest {
                    return out;
                }
            }
            sha3_permute(&mut self.lanes);
        }
    }
}

fn sha3_permute(lanes: &mut [u64; 25]) {
    for &round_constant in &SHA3_ROUND_CONSTANTS {
        let mut columns = [0u64; 5];
        for x in 0..5 {
            columns[x] = lanes[x] ^ lanes[x + 5] ^ lanes[x + 10] ^ lanes[x + 15] ^ lanes[x + 20];
        }
        for x in 0..5 {
            let delta = columns[(x + 4) % 5] ^ columns[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                lanes[x + 5 * y] ^= delta;
            }
        }
        let mut moved = [0u64; 25];
        for x in 0..5 {
            for y in 0..5 {
                moved[y + 5 * ((2 * x + 3 * y) % 5)] =
                    lanes[x + 5 * y].rotate_left(SHA3_ROTATION[x][y]);
            }
        }
        for y in 0..5 {
            for x in 0..5 {
                lanes[x + 5 * y] =
                    moved[x + 5 * y] ^ (!moved[(x + 1) % 5 + 5 * y] & moved[(x + 2) % 5 + 5 * y]);
            }
        }
        lanes[0] ^= round_constant;
    }
}

fn sha3_digest(bits: usize, data: &[u8]) -> Vec<u8> {
    let mut hash = Sha3::new(bits);
    hash.update(data);
    hash.finalize()
}

struct Sha1 {
    state: [u32; 5],
    buffer: [u8; 64],
    buffered: usize,
    total: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            buffer: [0; 64],
            buffered: 0,
            total: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buffered > 0 {
            let take = (64 - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                sha1_transform(&mut self.state, &block);
                self.buffered = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            sha1_transform(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total.wrapping_mul(8);
        let mut padding = vec![0x80u8];
        let rem = (self.buffered + 1) % 64;
        let zeros = if rem <= 56 { 56 - rem } else { 120 - rem };
        padding.extend(std::iter::repeat_n(0u8, zeros));
        padding.extend_from_slice(&bit_len.to_be_bytes());
        // Avoid changing `total` while padding.
        let total = self.total;
        self.update(&padding);
        self.total = total;
        let mut out = [0u8; 20];
        for (index, word) in self.state.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

#[allow(clippy::many_single_char_names)]
fn sha1_transform(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 80];
    for (index, word) in w.iter_mut().take(16).enumerate() {
        *word = u32::from_be_bytes([
            block[index * 4],
            block[index * 4 + 1],
            block[index * 4 + 2],
            block[index * 4 + 3],
        ]);
    }
    for index in 16..80 {
        w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
    }
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    for (index, &word) in w.iter().enumerate() {
        let (f, k) = match index {
            0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
            _ => (b ^ c ^ d, 0xca62_c1d6),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut sha = Sha1::new();
    sha.update(data);
    sha.finalize()
}

/// The bytes `sha1`/`sha3` hash: blob bytes stay binary, everything else is
/// converted to its UTF-8 text representation.
fn hash_input(value: &Value) -> Vec<u8> {
    match value {
        Value::Blob(blob) => blob.clone(),
        other => other.to_cli_string().into_bytes(),
    }
}

/// `sha1(X)`: lower-case hexadecimal SHA-1 of X.
pub(super) fn sha1(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [value] => Ok(Value::Text(hex_lower(&sha1_digest(&hash_input(value))))),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sha1b(X)`: the 20-byte binary SHA-1 of X.
pub(super) fn sha1b(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [value] => Ok(Value::Blob(sha1_digest(&hash_input(value)).to_vec())),
        _ => Err(Error::Function(name.to_owned())),
    }
}

fn sha3_size(args: &[Value]) -> Result<usize> {
    if args.len() == 1 {
        return Ok(256);
    }
    let size = value_i32(&args[1]);
    if !matches!(size, 224 | 256 | 384 | 512) {
        return Err(Error::Message(
            "SHA3 size should be one of: 224 256 384 512".to_owned(),
        ));
    }
    Ok(size as usize)
}

/// `sha3(X[,SIZE])`: binary SHA-3 digest of X.
pub(super) fn sha3(name: &str, args: &[Value]) -> Result<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let size = sha3_size(args)?;
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    Ok(Value::Blob(sha3_digest(size, &hash_input(&args[0]))))
}

/// Feeds one value into a SHA-3 stream using the shell's typed encoding.
fn sha3_update_value(hash: &mut Sha3, value: &Value) {
    match value {
        Value::Null => hash.update(b"N"),
        Value::Integer(integer) => {
            hash.update(b"I");
            hash.update(&(*integer as u64).to_be_bytes());
        }
        Value::Real(real) => {
            hash.update(b"F");
            hash.update(&real.to_bits().to_be_bytes());
        }
        Value::Text(text) => {
            hash.update(format!("T{}:", text.len()).as_bytes());
            hash.update(text.as_bytes());
        }
        Value::Blob(blob) => {
            hash.update(format!("B{}:", blob.len()).as_bytes());
            hash.update(blob);
        }
    }
}

/// The size rule for `sha3_agg`: anything but 224/384/512 is 256.
pub fn sha3_agg_size(arg: Option<&Value>) -> usize {
    match arg.map(value_i32) {
        Some(224) => 224,
        Some(384) => 384,
        Some(512) => 512,
        _ => 256,
    }
}

/// A SHA-3 stream for the `sha3_agg` aggregate.
#[derive(Clone, Debug)]
pub struct Sha3Aggregate {
    hash: Sha3,
}

impl Sha3Aggregate {
    pub fn new(size: usize) -> Self {
        Self {
            hash: Sha3::new(size),
        }
    }

    pub fn step(&mut self, value: &Value) {
        sha3_update_value(&mut self.hash, value);
    }

    pub fn finish(self) -> Value {
        Value::Blob(self.hash.finalize())
    }
}

// ---------------------------------------------------------------------------
// ieee754

/// Decomposes a binary64 value into (mantissa, exponent).
fn ieee754_parts(value: &Value) -> (i64, i32) {
    let original = if let Value::Blob(blob) = value
        && blob.len() == 8
    {
        let mut bits = 0u64;
        for &byte in blob {
            bits = (bits << 8) | u64::from(byte);
        }
        f64::from_bits(bits)
    } else {
        value_double(value)
    };
    let is_negative = original < 0.0;
    let magnitude = if is_negative { -original } else { original };
    let bits = magnitude.to_bits() as i64;
    if bits == 0 {
        return (0, -1075);
    }
    if bits == i64::MIN {
        return (-1, -1996 - 1075);
    }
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
    if is_negative {
        mantissa = -mantissa;
    }
    (mantissa, (exponent - 1075) as i32)
}

/// `ieee754(X)`, `ieee754_mantissa(X)`, `ieee754_exponent(X)` and
/// `ieee754(Y,Z)`.
pub(super) fn ieee754(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() == 1 {
        let (mantissa, exponent) = ieee754_parts(&args[0]);
        return Ok(match name.to_ascii_lowercase().as_str() {
            "ieee754_mantissa" => Value::Integer(mantissa),
            "ieee754_exponent" => Value::Integer(i64::from(exponent)),
            _ => Value::Text(format!("ieee754({mantissa},{exponent})")),
        });
    }
    if args.len() != 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let mut m = value_i64(&args[0]);
    let mut e = value_i64(&args[1]).clamp(-10_000, 10_000);
    let mut negative = false;
    if m < 0 {
        if m < -9_223_372_036_854_775_807 {
            return Ok(Value::Null);
        }
        negative = true;
        m = -m;
    } else if m == 0 {
        return Ok(Value::Real(0.0));
    }
    let mut rounded = 0i64;
    let mut sticky = false;
    while (m >> 32) & 0xffe0_0000 != 0 {
        sticky |= rounded != 0;
        rounded = m & 1;
        m >>= 1;
        e += 1;
    }
    if rounded != 0 && (sticky || (m & 1) != 0) {
        m += 1;
        if m >> 53 != 0 {
            m >>= 1;
            e += 1;
        }
    }
    while m != 0 && (m >> 32) & 0xfff0_0000 == 0 {
        m <<= 1;
        e -= 1;
    }
    e += 1075;
    if e <= 0 {
        if 1 - e >= 64 {
            m = 0;
        } else {
            m >>= 1 - e;
        }
        e = 0;
    } else if e > 0x7ff {
        e = 0x7ff;
    }
    let mut bits = (m & ((1i64 << 52) - 1)) as u64;
    bits |= (e as u64) << 52;
    if negative {
        bits |= 1u64 << 63;
    }
    Ok(double_result(f64::from_bits(bits)))
}

/// `ieee754_to_blob(X)`.
pub(super) fn ieee754_to_blob(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Real(real)] => Ok(Value::Blob(real.to_bits().to_be_bytes().to_vec())),
        [Value::Integer(integer)] => Ok(Value::Blob(
            (*integer as f64).to_bits().to_be_bytes().to_vec(),
        )),
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `ieee754_from_blob(X)`.
pub(super) fn ieee754_from_blob(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Blob(blob)] if blob.len() == 8 => {
            let mut bits = 0u64;
            for &byte in blob {
                bits = (bits << 8) | u64::from(byte);
            }
            Ok(double_result(f64::from_bits(bits)))
        }
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `ieee754_from_int(X)`.
pub(super) fn ieee754_from_int(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Integer(integer)] => Ok(double_result(f64::from_bits(*integer as u64))),
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `ieee754_to_int(X)`.
pub(super) fn ieee754_to_int(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Real(real)] => Ok(Value::Integer(real.to_bits() as i64)),
        [_] => Ok(Value::Null),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `ieee754_inc(R,N)`.
pub(super) fn ieee754_inc(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [r, n] => {
            let bits = value_double(r).to_bits().wrapping_add(value_i64(n) as u64);
            Ok(double_result(f64::from_bits(bits)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

// ---------------------------------------------------------------------------
// strtod / dtostr / strdup / lsmode / dualrep

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// A small C `strtod()` implementation for decimal and hexadecimal input.
#[allow(clippy::too_many_lines)]
fn c_strtod(input: &str) -> f64 {
    let bytes = input.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && is_space(bytes[index]) {
        index += 1;
    }
    let mut negative = false;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        negative = bytes[index] == b'-';
        index += 1;
    }
    let rest = &input[index..];
    if rest.len() >= 3
        && rest.as_bytes()[..3]
            .iter()
            .map(u8::to_ascii_lowercase)
            .eq(*b"inf")
    {
        let value = f64::INFINITY;
        return if negative { -value } else { value };
    }
    if rest.len() >= 3
        && rest.as_bytes()[..3]
            .iter()
            .map(u8::to_ascii_lowercase)
            .eq(*b"nan")
    {
        return f64::NAN;
    }
    // Hexadecimal floating point: 0x1.8p3
    let hex = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"));
    if let Some(hex) = hex {
        let hex_bytes = hex.as_bytes();
        let mut pos = 0usize;
        let mut mantissa = 0.0f64;
        let mut digits = 0usize;
        let mut frac_digits = 0i32;
        let mut seen_dot = false;
        while pos < hex_bytes.len() {
            let byte = hex_bytes[pos];
            if byte == b'.' && !seen_dot {
                seen_dot = true;
                pos += 1;
                continue;
            }
            let Some(digit) = (byte as char).to_digit(16) else {
                break;
            };
            mantissa = mantissa * 16.0 + f64::from(digit);
            digits += 1;
            if seen_dot {
                frac_digits += 1;
            }
            pos += 1;
        }
        if digits == 0 {
            return 0.0;
        }
        let mut exponent = 0i32;
        if pos < hex_bytes.len() && (hex_bytes[pos] == b'p' || hex_bytes[pos] == b'P') {
            let mut exp_pos = pos + 1;
            let mut exp_negative = false;
            if exp_pos < hex_bytes.len()
                && (hex_bytes[exp_pos] == b'+' || hex_bytes[exp_pos] == b'-')
            {
                exp_negative = hex_bytes[exp_pos] == b'-';
                exp_pos += 1;
            }
            let start = exp_pos;
            while exp_pos < hex_bytes.len() && hex_bytes[exp_pos].is_ascii_digit() {
                exponent = exponent
                    .saturating_mul(10)
                    .saturating_add(i32::from(hex_bytes[exp_pos] - b'0'));
                exp_pos += 1;
            }
            if exp_pos == start {
                exponent = 0;
            } else if exp_negative {
                exponent = -exponent;
            }
        }
        let scale = exponent.saturating_sub(frac_digits * 4);
        let value = mantissa * 2f64.powi(scale);
        return if negative { -value } else { value };
    }
    // Decimal form: find the longest valid prefix.
    let decimal_bytes = rest.as_bytes();
    let mut pos = 0usize;
    while pos < decimal_bytes.len() && decimal_bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos < decimal_bytes.len() && decimal_bytes[pos] == b'.' {
        pos += 1;
        while pos < decimal_bytes.len() && decimal_bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    }
    let mantissa_end = pos;
    if pos < decimal_bytes.len() && (decimal_bytes[pos] == b'e' || decimal_bytes[pos] == b'E') {
        let mut exp_pos = pos + 1;
        if exp_pos < decimal_bytes.len()
            && (decimal_bytes[exp_pos] == b'+' || decimal_bytes[exp_pos] == b'-')
        {
            exp_pos += 1;
        }
        let start = exp_pos;
        while exp_pos < decimal_bytes.len() && decimal_bytes[exp_pos].is_ascii_digit() {
            exp_pos += 1;
        }
        if exp_pos > start {
            pos = exp_pos;
        } else {
            pos = mantissa_end;
        }
    }
    let token = &rest[..pos];
    if token.is_empty() || token == "." {
        return 0.0;
    }
    let normalized = if token.ends_with('.') {
        format!("{token}0")
    } else {
        token.to_owned()
    };
    let value = normalized.parse::<f64>().unwrap_or(0.0);
    if negative { -value } else { value }
}

/// `strtod(X)`.
pub(super) fn strtod(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [value] => {
            let text = value.to_cli_string();
            Ok(double_result(c_strtod(c_text(&text))))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `dtostr(X[,N])`: C `snprintf("%#+.*e")`.
pub(super) fn dtostr(name: &str, args: &[Value]) -> Result<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let r = value_double(&args[0]);
    let nn = if args.len() >= 2 {
        value_i64(&args[1])
    } else {
        26
    }
    .clamp(1, 350);
    let precision = usize::try_from(nn).unwrap_or(1);
    if r.is_nan() {
        let sign = if r.is_sign_negative() { '-' } else { '+' };
        return Ok(Value::Text(format!("{sign}nan")));
    }
    if r.is_infinite() {
        let sign = if r.is_sign_negative() { '-' } else { '+' };
        return Ok(Value::Text(format!("{sign}inf")));
    }
    let formatted = format!("{r:.precision$e}");
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let sign = if mantissa.starts_with('-') { "" } else { "+" };
    Ok(Value::Text(format!("{sign}{mantissa}e{exponent:+03}")))
}

/// `strdup(X)`.
pub(super) fn strdup(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [Value::Blob(blob)] => Ok(Value::Blob(blob.clone())),
        [value] => {
            let text = value.to_cli_string();
            Ok(Value::Text(c_text(&text).to_owned()))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `lsmode(MODE)`.
pub(super) fn lsmode(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            let mode = value_i32(value);
            let file_type = match mode & 0o170_000 {
                0o120_000 => 'l',
                0o100_000 => '-',
                0o040_000 => 'd',
                _ => '?',
            };
            let mut out = String::with_capacity(10);
            out.push(file_type);
            for index in 0..3 {
                let bits = mode >> ((2 - index) * 3);
                out.push(if bits & 4 != 0 { 'r' } else { '-' });
                out.push(if bits & 2 != 0 { 'w' } else { '-' });
                out.push(if bits & 1 != 0 { 'x' } else { '-' });
            }
            Ok(Value::Text(out))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `dualrep(X)`: returns X unchanged (the engine has no dual representation
/// bit to set).
pub(super) fn dualrep(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => Ok(value.clone()),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `optimize(X)`: unusable without an FTS module's overload.
pub(super) fn optimize_fn(_name: &str, _args: &[Value]) -> Result<Value> {
    Err(Error::Message(
        "unable to use function optimize in the requested context".to_owned(),
    ))
}

/// `expire(V[,N])`: returns V; statement expiration is a no-op.
pub(super) fn expire(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] | [value, _] => Ok(value.clone()),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// Maximum time a single `usleep(X)` call may block the worker thread.
///
/// SQL callers control the sleep argument, so the requested duration is
/// clamped to this bound to prevent an arbitrarily long block (`DoS`).
const MAX_SLEEP_SECONDS: u64 = 60;

/// `usleep(X)`: sleep for X microseconds and return X.
///
/// The actual sleep is clamped to [`MAX_SLEEP_SECONDS`]; the returned value
/// is still the caller-supplied `X`.
pub(super) fn usleep(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            let microseconds = value_i32(value);
            if microseconds > 0 {
                // Truncate to whole milliseconds as before, then clamp the
                // duration before blocking the thread.
                let millis = (microseconds / 1000) as u64;
                let millis = millis.min(MAX_SLEEP_SECONDS * 1_000);
                if millis > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(millis));
                }
            }
            Ok(Value::Integer(i64::from(microseconds)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

// ---------------------------------------------------------------------------
// capable()

/// VFS names exposed by the reference shell build.
const VFS_NAMES: &[&str] = &[
    "unix",
    "apndvfs",
    "memdb",
    "unix-excl",
    "unix-dotfile",
    "unix-none",
];

/// `capable(X)`.
pub(super) fn capable(name: &str, args: &[Value]) -> Result<Value> {
    let [value] = args else {
        return Err(Error::Function(name.to_owned()));
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let text = value.to_cli_string();
    let wanted = c_text(&text);
    crate::exec::executor::vtab::ensure_builtins();
    if VFS_NAMES.iter().any(|vfs| vfs.eq_ignore_ascii_case(wanted)) {
        return Ok(Value::Integer(1));
    }
    if wanted.eq_ignore_ascii_case("unsafe") {
        return Ok(Value::Integer(1));
    }
    if wanted.eq_ignore_ascii_case("unsafe-testing") {
        return Ok(Value::Integer(0));
    }
    let (wanted, invert) = match wanted.to_ascii_lowercase().as_str() {
        "vtab" => ("omit_virtualtable", true),
        "fkey" => ("omit_foreign_key", true),
        "load_ext" => ("omit_load_extension", true),
        _ => (wanted, false),
    };
    let mut found = crate::ext::module_names()
        .iter()
        .any(|module| module.eq_ignore_ascii_case(wanted));
    if !found {
        found = super::REGISTRY
            .iter()
            .any(|def| def.name.eq_ignore_ascii_case(wanted));
    }
    if !found {
        found = crate::compile_options::named(wanted);
    }
    if invert {
        found = !found;
    }
    Ok(Value::Integer(i64::from(found)))
}

// ---------------------------------------------------------------------------
// Shell schema helpers

fn sql_text_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn sql_ident_quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

const SQLITE_KEYWORDS: &[&str] = &[
    "reindex",
    "indexed",
    "index",
    "desc",
    "escape",
    "each",
    "check",
    "key",
    "before",
    "foreign",
    "for",
    "ignore",
    "regexp",
    "explain",
    "instead",
    "add",
    "database",
    "as",
    "select",
    "table",
    "left",
    "then",
    "end",
    "deferrable",
    "else",
    "exclude",
    "delete",
    "temporary",
    "temp",
    "or",
    "isnull",
    "nulls",
    "savepoint",
    "intersect",
    "ties",
    "notnull",
    "not",
    "no",
    "null",
    "like",
    "except",
    "transaction",
    "action",
    "on",
    "natural",
    "alter",
    "raise",
    "exclusive",
    "exists",
    "constraint",
    "into",
    "offset",
    "of",
    "set",
    "trigger",
    "range",
    "generated",
    "detach",
    "having",
    "glob",
    "begin",
    "inner",
    "references",
    "unique",
    "query",
    "without",
    "with",
    "outer",
    "release",
    "attach",
    "between",
    "nothing",
    "groups",
    "group",
    "cascade",
    "asc",
    "default",
    "case",
    "collate",
    "create",
    "current_date",
    "immediate",
    "join",
    "insert",
    "match",
    "plan",
    "analyze",
    "pragma",
    "materialized",
    "deferred",
    "distinct",
    "is",
    "update",
    "values",
    "virtual",
    "always",
    "when",
    "where",
    "recursive",
    "abort",
    "after",
    "rename",
    "and",
    "drop",
    "partition",
    "autoincrement",
    "to",
    "in",
    "cast",
    "column",
    "commit",
    "conflict",
    "cross",
    "current_timestamp",
    "current_time",
    "current",
    "preceding",
    "fail",
    "last",
    "filter",
    "replace",
    "first",
    "following",
    "from",
    "full",
    "limit",
    "if",
    "order",
    "restrict",
    "others",
    "over",
    "returning",
    "right",
    "rollback",
    "rows",
    "row",
    "unbounded",
    "union",
    "using",
    "vacuum",
    "view",
    "window",
    "do",
    "by",
    "initially",
    "all",
    "primary",
];

/// SQLite's `quoteChar`: returns true when the identifier needs quoting.
fn needs_quote(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || (!bytes[0].is_ascii_alphabetic() && bytes[0] != b'_')
        || !bytes
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return true;
    }
    SQLITE_KEYWORDS
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(name))
}

fn append_quoted_ident(out: &mut String, name: &str, quote: bool) {
    if quote {
        out.push('"');
        out.push_str(&name.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(name);
    }
}

fn fake_schema(runner: &mut dyn SqlRunner, schema: Option<&str>, name: &str) -> Option<String> {
    let schema_name = schema.unwrap_or("main");
    let sql = format!(
        "PRAGMA {}.table_info={};",
        sql_ident_quoted(schema_name),
        sql_text_literal(name)
    );
    let result = runner.run_sql(&sql).ok()?;
    if result.rows.is_empty() {
        return None;
    }
    let mut out = String::new();
    if let Some(schema) = schema {
        let quote = needs_quote(schema) && !schema.eq_ignore_ascii_case("temp");
        append_quoted_ident(&mut out, schema, quote);
        out.push('.');
    }
    append_quoted_ident(&mut out, name, needs_quote(name));
    let mut divider = "(";
    for row in &result.rows {
        let column = row.get(1).map_or_else(String::new, Value::to_cli_string);
        out.push_str(divider);
        divider = ",";
        append_quoted_ident(&mut out, &column, needs_quote(&column));
    }
    out.push(')');
    Some(out.replace("*/", "**"))
}

/// `shell_module_schema(X)`.
pub(super) fn shell_module_schema(
    name: &str,
    args: &[Value],
    runner: &mut dyn SqlRunner,
) -> Result<Value> {
    match args {
        [value] => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let table = value.to_cli_string();
            let table = c_text(&table);
            Ok(fake_schema(runner, None, table)
                .map_or(Value::Null, |fake| Value::Text(format!("/* {fake} */"))))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

const SCHEMA_PREFIXES: &[&str] = &[
    "TABLE",
    "INDEX",
    "UNIQUE INDEX",
    "VIEW",
    "TRIGGER",
    "VIRTUAL TABLE",
];

/// `shell_add_schema(S,X,N)`.
pub(super) fn shell_add_schema(
    name: &str,
    args: &[Value],
    runner: &mut dyn SqlRunner,
) -> Result<Value> {
    if args.len() != 3 {
        return Err(Error::Function(name.to_owned()));
    }
    let Some(input) = value_text(&args[0]) else {
        return Ok(args[0].clone());
    };
    let schema = value_text(&args[1]);
    let object_name = value_text(&args[2]);
    if let Some(rest) = input.strip_prefix("CREATE ") {
        for prefix in SCHEMA_PREFIXES {
            let n = prefix.len();
            if rest.starts_with(prefix) && rest.as_bytes().get(n) == Some(&b' ') {
                let mut out = String::new();
                if let Some(schema) = schema.as_deref() {
                    let before = &input[..7 + n];
                    let after = &input[7 + n + 1..];
                    if needs_quote(schema) && !schema.eq_ignore_ascii_case("temp") {
                        let _ = write!(out, "{before} \"{}\".{after}", schema.replace('"', "\"\""));
                    } else {
                        let _ = write!(out, "{before} {schema}.{after}");
                    }
                } else {
                    out.push_str(&input);
                }
                truncate_to_one_statement(&mut out, true);
                let completion_input = out.clone();
                append_completion(&mut out, &completion_input, 0x01);
                if let Some(object_name) = object_name.as_deref()
                    && prefix.starts_with('V')
                    && let Some(fake) = fake_schema(runner, schema.as_deref(), c_text(object_name))
                {
                    let _ = write!(out, "\n/* {fake} */");
                }
                return Ok(Value::Text(out));
            }
        }
    }
    Ok(args[0].clone())
}

// ---------------------------------------------------------------------------
// SQL completeness and shell_complete_sql()

fn id_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

/// Port of `sqlite3_incomplete()`.
#[allow(clippy::too_many_lines)]
fn sqlite_incomplete(sql: &[u8]) -> i64 {
    const TRANS: [[u8; 8]; 8] = [
        [1, 0, 2, 3, 4, 2, 2, 2],
        [1, 1, 2, 3, 4, 2, 2, 2],
        [1, 2, 2, 2, 2, 2, 2, 2],
        [1, 3, 3, 2, 4, 2, 2, 2],
        [1, 4, 2, 2, 2, 4, 5, 2],
        [6, 5, 5, 5, 5, 5, 5, 5],
        [6, 6, 5, 5, 5, 5, 5, 7],
        [1, 7, 5, 5, 5, 5, 5, 5],
    ];
    const STATEMAP: [u8; 8] = [0, 0, 1, 1, 1, 3, 2, 1];
    let mut state = 0usize;
    let mut pending = 0u8;
    let mut n_paren = 0i32;
    let mut i = 0usize;
    while i < sql.len() && sql[i] != 0 {
        let byte = sql[i];
        let token: usize;
        match byte {
            b';' => token = 0,
            b' ' | b'\r' | b'\t' | b'\n' | 0x0c => token = 1,
            b'/' => {
                if sql.get(i + 1) == Some(&b'*') {
                    i += 2;
                    while i < sql.len()
                        && sql[i] != 0
                        && !(sql[i] == b'*' && sql.get(i + 1) == Some(&b'/'))
                    {
                        i += 1;
                    }
                    if i >= sql.len() || sql[i] == 0 {
                        pending = b'/';
                        break;
                    }
                    i += 1;
                    token = 1;
                } else {
                    token = 2;
                }
            }
            b'-' => {
                if sql.get(i + 1) == Some(&b'-') {
                    while i < sql.len() && sql[i] != 0 && sql[i] != b'\n' {
                        i += 1;
                    }
                    if i >= sql.len() || sql[i] == 0 {
                        pending = b'-';
                        break;
                    }
                    token = 1;
                } else {
                    token = 2;
                }
            }
            b'[' => {
                i += 1;
                while i < sql.len() && sql[i] != 0 && sql[i] != b']' {
                    i += 1;
                }
                if i >= sql.len() || sql[i] == 0 {
                    pending = b']';
                    break;
                }
                token = 2;
            }
            b'`' | b'"' | b'\'' => {
                let quote = byte;
                i += 1;
                while i < sql.len() && sql[i] != 0 && sql[i] != quote {
                    i += 1;
                }
                if i >= sql.len() || sql[i] == 0 {
                    pending = quote;
                    break;
                }
                token = 2;
            }
            b'(' => {
                n_paren += 1;
                token = 2;
            }
            b')' => {
                n_paren -= 1;
                token = 2;
            }
            _ => {
                if id_char(byte) {
                    let start = i;
                    let mut len = 1usize;
                    while sql.get(start + len).is_some_and(|&c| id_char(c)) {
                        len += 1;
                    }
                    let word = &sql[start..start + len];
                    token = if len == 6 && word.eq_ignore_ascii_case(b"create") {
                        4
                    } else if len == 7 && word.eq_ignore_ascii_case(b"trigger") {
                        6
                    } else if (len == 4 && word.eq_ignore_ascii_case(b"temp"))
                        || (len == 9 && word.eq_ignore_ascii_case(b"temporary"))
                    {
                        5
                    } else if len == 3 && word.eq_ignore_ascii_case(b"end") {
                        7
                    } else if len == 7 && word.eq_ignore_ascii_case(b"explain") {
                        3
                    } else {
                        2
                    };
                    i += len - 1;
                } else {
                    token = 2;
                }
            }
        }
        state = usize::from(TRANS[state][token]);
        i += 1;
    }
    if state == 0 && pending == 0 {
        return 16;
    }
    if state == 1 {
        n_paren = 0;
    }
    let low = i64::from(STATEMAP[state]) << 8;
    let incomplete = i64::from(state > 1 || pending != 0);
    (i64::from(n_paren) << 32) | (i64::from(pending) << 16) | low | incomplete
}

fn sqlite_complete(sql: &[u8]) -> bool {
    sqlite_incomplete(sql) == 0
}

/// Port of `appendCompletion()`.
fn append_completion(out: &mut String, base: &str, e_flags: i32) {
    let r = sqlite_incomplete(base.as_bytes());
    let cc = ((r >> 16) & 0xff) as u8;
    let n_paren = (r >> 32) as i32;
    let e_semi = ((r >> 8) & 0xff) as i32;
    let e_stat = (r & 0xff) as i32;
    let b_semi = e_flags & 0x01 != 0;
    if cc == 0 {
        // nothing
    } else if cc == b'-' {
        if e_flags & 0x04 == 0 {
            out.push('\n');
        }
    } else if cc == b'/' {
        out.push_str("*/");
    } else {
        out.push(char::from(cc));
    }
    if n_paren > 0 {
        for _ in 0..n_paren {
            out.push(')');
        }
    }
    if e_stat == 0 || e_stat == 16 {
        // nothing to add
    } else if e_semi == 1 {
        if b_semi {
            out.push(';');
        }
    } else if e_semi == 2 {
        out.push_str("END");
        if b_semi {
            out.push(';');
        }
    } else if e_semi == 3 {
        out.push_str(";END");
        if b_semi {
            out.push(';');
        }
    }
}

/// Port of `firstStatementLen()`: byte length of the first complete
/// statement, including its semicolon.
fn first_statement_len(sql: &[u8]) -> (usize, bool) {
    let mut pos = 0usize;
    while let Some(relative) = sql[pos..].iter().position(|&byte| byte == b';') {
        let end = pos + relative + 1;
        if sqlite_complete(&sql[..end]) {
            return (end, true);
        }
        pos = end;
    }
    (sql.len(), false)
}

fn truncate_to_one_statement(out: &mut String, b_semi: bool) {
    let (mut n, complete) = first_statement_len(out.as_bytes());
    if complete && !b_semi {
        n = n.saturating_sub(1);
    }
    if n < out.len() {
        out.truncate(n);
    }
}

/// `shell_complete_sql(SQL[,FLAGS])`.
pub(super) fn shell_complete_sql(name: &str, args: &[Value]) -> Result<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let flags = if args.len() == 2 {
        (value_i64(&args[1]) & 0x0f) as i32
    } else {
        0
    };
    let Some(sql) = value_text(&args[0]) else {
        return Ok(Value::Null);
    };
    let sql = c_text(&sql);
    let mut out = String::new();
    if flags & 0x08 != 0 {
        out.push_str(sql);
        truncate_to_one_statement(&mut out, flags & 0x01 != 0);
        let base = out.clone();
        if flags & 0x02 != 0 {
            let mut completion = String::new();
            append_completion(&mut completion, c_text(&base), flags & 0x05);
            out = completion;
        } else {
            append_completion(&mut out, c_text(&base), flags & 0x05);
        }
    } else {
        if flags & 0x02 == 0 {
            out.push_str(sql);
        }
        append_completion(&mut out, sql, flags & 0x05);
    }
    Ok(Value::Text(out))
}

// ---------------------------------------------------------------------------
// shell_format_schema()

fn ws_to_eol(z: &[u8], start: usize) -> bool {
    let mut i = start;
    loop {
        let Some(&byte) = z.get(i) else {
            return true;
        };
        if byte == b'\n' {
            return true;
        }
        if is_space(byte) {
            i += 1;
            continue;
        }
        if byte == b'-' && z.get(i + 1) == Some(&b'-') {
            return true;
        }
        return false;
    }
}

/// `shell_format_schema(SQL,FLAGS)`.
#[allow(clippy::too_many_lines)]
pub(super) fn shell_format_schema(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let flags = value_i32(&args[1]);
    if flags & 0x01 == 0 {
        return Ok(args[0].clone());
    }
    if args[0].is_null() {
        return Ok(Value::Text(String::new()));
    }
    let sql = args[0].to_cli_string();
    if sql.is_empty() {
        return Ok(Value::Text(String::new()));
    }
    let upper = sql.to_ascii_uppercase();
    if upper.starts_with("CREATE VIEW") || upper.starts_with("CREATE TRIG") {
        return Ok(args[0].clone());
    }
    let is_index = upper.starts_with("CREATE INDEX") || upper.starts_with("CREATE UNIQUE INDEX");
    let mut z: Vec<u8> = sql.into_bytes();
    let mut j = 0usize;
    let mut i = 0usize;
    while i < z.len() && is_space(z[i]) {
        i += 1;
    }
    while i < z.len() {
        let c = z[i];
        if is_space(c) {
            if j > 0 && z[j - 1] == b'\r' {
                z[j - 1] = b'\n';
            }
            if j > 0 && (is_space(z[j - 1]) || z[j - 1] == b'(') {
                i += 1;
                continue;
            }
        } else if (c == b'(' || c == b')') && j > 0 && is_space(z[j - 1]) {
            j -= 1;
        }
        z[j] = c;
        j += 1;
        i += 1;
    }
    while j > 0 && is_space(z[j - 1]) {
        j -= 1;
    }
    z.truncate(j);
    if z.len() < 79 {
        return Ok(Value::Text(String::from_utf8_lossy(&z).into_owned()));
    }
    let mut out = String::new();
    let mut c_end = 0u8;
    let mut n_paren = 0i32;
    let mut n_line = 0i32;
    let mut is_where = false;
    i = 0;
    j = 0;
    while i < z.len() {
        let c = z[i];
        if c == c_end && c_end != 0 {
            c_end = 0;
        } else if c_end != 0 {
            // no-op
        } else if c == b'"' || c == b'\'' || c == b'`' {
            c_end = c;
        } else if c == b'[' {
            c_end = b']';
        } else if c == b'-' && z.get(i + 1) == Some(&b'-') {
            c_end = b'\n';
        } else if c == b'(' {
            n_paren += 1;
        } else if c == b')' {
            n_paren -= 1;
            if n_line > 0 && n_paren == 0 && j > 0 && !is_where {
                out.push_str(&String::from_utf8_lossy(&z[..j]));
                out.push('\n');
                j = 0;
            }
        } else if (c == b'w' || c == b'W')
            && n_paren == 0
            && is_index
            && z[i..].len() >= 5
            && z[i..i + 5].eq_ignore_ascii_case(b"WHERE")
        {
            let next = z.get(i + 5).copied().unwrap_or(0);
            if !next.is_ascii_alphanumeric() && next != b'_' {
                is_where = true;
            }
        } else if is_where
            && (c == b'A' || c == b'a')
            && n_paren == 0
            && z[i..].len() >= 3
            && z[i..i + 3].eq_ignore_ascii_case(b"AND")
        {
            let next = z.get(i + 3).copied().unwrap_or(0);
            if !next.is_ascii_alphanumeric() && next != b'_' {
                out.push_str(&String::from_utf8_lossy(&z[..j]));
                out.push_str("\n    ");
                j = 0;
            }
        }
        z[j] = c;
        j += 1;
        if n_paren == 1
            && c_end == 0
            && (c == b'(' || c == b'\n' || (c == b',' && !ws_to_eol(&z, i + 1)))
            && !is_where
        {
            if c == b'\n' {
                j -= 1;
            }
            out.push_str(&String::from_utf8_lossy(&z[..j]));
            out.push_str("\n  ");
            j = 0;
            n_line += 1;
            while z.get(i + 1).is_some_and(|&byte| is_space(byte)) {
                i += 1;
            }
        }
        i += 1;
    }
    out.push_str(&String::from_utf8_lossy(&z[..j]));
    Ok(Value::Text(out))
}

// ---------------------------------------------------------------------------
// shell_putsnl / shell_temp_filename / edit

/// `shell_putsnl(X)`: print X and a newline, then return X.
pub(super) fn shell_putsnl(name: &str, args: &[Value]) -> Result<Value> {
    let [value] = args else {
        return Err(Error::Function(name.to_owned()));
    };
    let text = match value {
        Value::Null => "(null)".to_owned(),
        other => {
            let rendered = other.to_cli_string();
            c_text(&rendered).to_owned()
        }
    };
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
    Ok(value.clone())
}

const TEMP_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_random_u64() -> u64 {
    let counter = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    let mut state =
        nanos ^ (u64::from(std::process::id()) << 32) ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            | 1;
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    state.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

/// `shell_temp_filename(SUFFIX)`.
pub(super) fn shell_temp_filename(name: &str, args: &[Value]) -> Result<Value> {
    let [value] = args else {
        return Err(Error::Function(name.to_owned()));
    };
    let suffix = if value.is_null() {
        String::new()
    } else {
        let text = value.to_cli_string();
        c_text(&text).to_owned()
    };
    let mut random = String::with_capacity(31);
    for _ in 0..31 {
        random.push(char::from(TEMP_ALPHABET[(next_random_u64() % 36) as usize]));
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .unwrap_or_else(|| ".".to_owned());
    Ok(Value::Text(format!("{home}/temp-{random}.{suffix}")))
}

/// `edit(VALUE[,EDITOR])`.
#[allow(clippy::too_many_lines)]
pub(super) fn edit(name: &str, args: &[Value]) -> Result<Value> {
    if !crate::host_functions_enabled() {
        return Err(Error::Message("host function is disabled in this context".to_owned()));
    }
    if args.is_empty() || args.len() > 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let editor = if args.len() == 2 {
        value_text(&args[1])
    } else {
        std::env::var("VISUAL").ok()
    };
    let Some(editor) = editor else {
        return Err(Error::Message("no editor for edit()".to_owned()));
    };
    if args[0].is_null() {
        return Err(Error::Message("NULL input to edit()".to_owned()));
    }
    let unique = format!(
        "rusty_sqlite_edit_{}_{:x}",
        std::process::id(),
        next_random_u64()
    );
    let temp_path = std::env::temp_dir().join(unique);
    let binary = matches!(args[0], Value::Blob(_));
    let (original_bytes, original_text_crlf) = match &args[0] {
        Value::Blob(blob) => (blob.clone(), false),
        other => {
            let text = other.to_cli_string();
            let has_crlf = c_text(&text).contains("\r\n");
            (text.into_bytes(), has_crlf)
        }
    };
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp_path)?;
        file.write_all(&original_bytes)?;
        file.flush()
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(Error::Message(
            if error.kind() == std::io::ErrorKind::AlreadyExists
                || error.kind() == std::io::ErrorKind::PermissionDenied
            {
                "edit() cannot open temp file".to_owned()
            } else {
                "edit() could not write the whole file".to_owned()
            },
        ));
    }
    let command = format!("{editor} \"{}\"", temp_path.display());
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .status();
    if !status.is_ok_and(|status| status.success()) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(Error::Message("EDITOR returned non-zero".to_owned()));
    }
    let Ok(bytes) = std::fs::read(&temp_path) else {
        let _ = std::fs::remove_file(&temp_path);
        return Err(Error::Message(
            "edit() cannot reopen temp file after edit".to_owned(),
        ));
    };
    let _ = std::fs::remove_file(&temp_path);
    if binary {
        return Ok(Value::Blob(bytes));
    }
    let result_bytes = if original_text_crlf {
        bytes
    } else {
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0usize;
        while index < bytes.len() {
            if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                index += 1;
            }
            out.push(bytes[index]);
            index += 1;
        }
        out
    };
    Ok(Value::Text(
        String::from_utf8_lossy(&result_bytes).into_owned(),
    ))
}

// ---------------------------------------------------------------------------
// stmtrand()

/// `->` and `->>`: the JSON arrow operators are listed as functions too.
pub(super) fn json_arrow(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value, path] => super::json::arrow(value, path, name == "->>"),
        _ => Err(Error::Function(name.to_owned())),
    }
}

thread_local! {
    static STMTRAND_STATE: std::cell::RefCell<Option<(u32, u32)>> =
        const { std::cell::RefCell::new(None) };
    static STATEMENT_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Resets per-statement shell state at the start of a top-level statement.
pub struct StatementStateGuard;

impl StatementStateGuard {
    /// Marks the start of a statement.
    #[must_use]
    pub fn enter() -> Self {
        let depth = STATEMENT_DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current + 1);
            current
        });
        if depth == 0 {
            STMTRAND_STATE.with(|state| *state.borrow_mut() = None);
        }
        Self
    }
}

impl Drop for StatementStateGuard {
    fn drop(&mut self) {
        STATEMENT_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// `stmtrand([SEED])`.
pub(super) fn stmtrand(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() > 1 {
        return Err(Error::Function(name.to_owned()));
    }
    STMTRAND_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.is_none() {
            let seed = args.first().map_or(0, value_i32) as u32;
            *state = Some((seed | 1, seed));
        }
        let (x, y) = state.expect("state initialized");
        let x = (x >> 1) ^ (1u32.wrapping_add(!(x & 1)) & 0xd000_0001);
        let y = y.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        *state = Some((x, y));
        Ok(Value::Integer(i64::from((x ^ y) & 0x7fff_ffff)))
    })
}

// ---------------------------------------------------------------------------
// sha3_query() and sha1_query()

thread_local! {
    static SHA3_QUERY_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SHA1_QUERY_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TRYEVAL_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `sql` has any token other than end-of-input (comments and
/// whitespace do not count).
fn has_sql_tokens(sql: &str) -> bool {
    match crate::sql::lexer::tokenize(sql) {
        Ok(tokens) => tokens
            .iter()
            .any(|token| !matches!(token.kind, crate::sql::lexer::TokenKind::Eof)),
        Err(_) => true,
    }
}

/// The first SQL statement of `sql`, keeping its original text (including
/// leading whitespace/comments and the terminating semicolon).
fn next_statement(sql: &str) -> Option<String> {
    if !has_sql_tokens(sql) {
        return None;
    }
    let (end, complete) = first_statement_len(sql.as_bytes());
    let len = if complete { end } else { sql.len() };
    Some(sql[..len].to_owned())
}

/// Pragmas that take an argument but only read state (`PRAGMA table_info(t)`
/// and friends). Like `sqlite3_stmt_readonly()`, these are valid queries.
fn is_query_pragma(pragma: &crate::sql::ast::Pragma) -> bool {
    if pragma.value.is_none() {
        return true;
    }
    matches!(
        pragma.name.to_ascii_lowercase().as_str(),
        "table_info"
            | "table_xinfo"
            | "table_list"
            | "index_list"
            | "index_info"
            | "index_xinfo"
            | "foreign_key_list"
            | "foreign_key_check"
            | "database_list"
            | "collation_list"
            | "function_list"
            | "module_list"
            | "pragma_list"
            | "compile_options"
            | "integrity_check"
            | "quick_check"
            | "freelist_count"
            | "page_count"
            | "page_size"
            | "encoding"
            | "user_version"
            | "application_id"
            | "schema_version"
            | "auto_vacuum"
            | "cache_size"
            | "journal_mode"
            | "synchronous"
            | "temp_store"
            | "locking_mode"
            | "max_page_count"
            | "mmap_size"
            | "secure_delete"
            | "foreign_keys"
            | "recursive_triggers"
            | "reverse_unordered_selects"
            | "case_sensitive_like"
            | "defer_foreign_keys"
            | "legacy_alter_table"
            | "read_uncommitted"
            | "ignore_check_constraints"
            | "query_only"
            | "trusted_schema"
            | "writable_schema"
    )
}

fn is_query_statement(statement: &crate::sql::ast::Statement) -> bool {
    use crate::sql::ast::Statement;
    match statement {
        Statement::Select(_)
        | Statement::Compound(_)
        | Statement::Values(_)
        | Statement::Explain { .. } => true,
        Statement::Pragma(pragma) => is_query_pragma(pragma),
        _ => false,
    }
}

/// Whether an execution error is one SQLite would report while preparing the
/// statement (and therefore gets the `error SQL statement [...]` prefix).
fn is_prepare_error(error: &Error) -> bool {
    matches!(
        error,
        Error::Syntax { .. }
            | Error::TableNotFound(_)
            | Error::NoSuchColumn(_)
            | Error::AmbiguousColumn(_)
            | Error::Function(_)
            | Error::Collation(_)
    )
}

fn query_error(statement: &str, error: Error) -> Error {
    if is_prepare_error(&error) {
        Error::Message(format!("error SQL statement [{statement}]: {error}"))
    } else {
        error
    }
}

fn query_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// SQLite resolves tables while preparing a statement, before it checks
/// whether the statement is read-only. Resolve the target of a DML statement
/// so a missing table reports the same prepare error here.
fn check_non_query_target(
    statement: &crate::sql::ast::Statement,
    runner: &mut dyn SqlRunner,
    sql: &str,
) -> Result<()> {
    use crate::sql::ast::Statement;
    let target = match statement {
        Statement::Insert(insert) => Some((&insert.schema, &insert.table)),
        Statement::Update(update) => Some((&update.schema, &update.table)),
        Statement::Delete(delete) => Some((&delete.schema, &delete.table)),
        _ => None,
    };
    if let Some((schema, table)) = target {
        let name = match schema {
            Some(schema) => format!("{}.{}", query_quote_ident(schema), query_quote_ident(table)),
            None => query_quote_ident(table),
        };
        runner
            .run_sql(&format!("SELECT 1 FROM {name} LIMIT 0"))
            .map_err(|error| query_error(sql, error))?;
    }
    Ok(())
}

/// `sha3_query(SQL[,SIZE])`.
pub(super) fn sha3_query(name: &str, args: &[Value], runner: &mut dyn SqlRunner) -> Result<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(Error::Function(name.to_owned()));
    }
    let size = sha3_size(args)?;
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    if SHA3_QUERY_DEPTH.with(std::cell::Cell::get) > 0 {
        return Err(Error::Message("recursive use of sha3_query()".to_owned()));
    }
    SHA3_QUERY_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let result = (|| -> Result<Value> {
        let sql = args[0].to_cli_string();
        let mut remaining = c_text(&sql);
        let mut hash = Sha3::new(size);
        while let Some(statement) = next_statement(remaining) {
            let parsed = crate::sql::parser::parse_statement(&statement)
                .map_err(|error| query_error(&statement, error))?;
            if !is_query_statement(&parsed) {
                check_non_query_target(&parsed, runner, &statement)?;
                return Err(Error::Message(format!("non-query: [{statement}]")));
            }
            let output = runner
                .run_sql(&statement)
                .map_err(|error| query_error(&statement, error))?;
            hash.update(format!("S{}:", statement.len()).as_bytes());
            hash.update(statement.as_bytes());
            for row in output.rows {
                hash.update(b"R");
                for value in &row {
                    sha3_update_value(&mut hash, value);
                }
            }
            remaining = &remaining[statement.len()..];
        }
        Ok(Value::Blob(hash.finalize()))
    })();
    SHA3_QUERY_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    result
}

fn sha1_update_value(hash: &mut Sha1, value: &Value) {
    match value {
        Value::Null => hash.update(b"N"),
        Value::Integer(integer) => {
            hash.update(b"I");
            hash.update(&(*integer as u64).to_be_bytes());
        }
        Value::Real(real) => {
            hash.update(b"F");
            hash.update(&real.to_bits().to_be_bytes());
        }
        Value::Text(text) => {
            hash.update(format!("T{}:", text.len()).as_bytes());
            hash.update(text.as_bytes());
        }
        Value::Blob(blob) => {
            hash.update(format!("B{}:", blob.len()).as_bytes());
            hash.update(blob);
        }
    }
}

/// `sha1_query(SQL)`.
pub(super) fn sha1_query(name: &str, args: &[Value], runner: &mut dyn SqlRunner) -> Result<Value> {
    if args.len() != 1 {
        return Err(Error::Function(name.to_owned()));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    if SHA1_QUERY_DEPTH.with(std::cell::Cell::get) > 0 {
        return Err(Error::Message("recursive use of sha1_query()".to_owned()));
    }
    SHA1_QUERY_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let result = (|| -> Result<Value> {
        let sql = args[0].to_cli_string();
        let mut remaining = c_text(&sql);
        let mut hash = Sha1::new();
        while let Some(statement) = next_statement(remaining) {
            let parsed = crate::sql::parser::parse_statement(&statement)
                .map_err(|error| query_error(&statement, error))?;
            if !is_query_statement(&parsed) {
                check_non_query_target(&parsed, runner, &statement)?;
                return Err(Error::Message(format!("non-query: [{statement}]")));
            }
            let output = runner
                .run_sql(&statement)
                .map_err(|error| query_error(&statement, error))?;
            hash.update(format!("S{}:", statement.len()).as_bytes());
            hash.update(statement.as_bytes());
            for row in output.rows {
                hash.update(b"R");
                for value in &row {
                    sha1_update_value(&mut hash, value);
                }
            }
            remaining = &remaining[statement.len()..];
        }
        Ok(Value::Text(hex_lower(&hash.finalize())))
    })();
    SHA1_QUERY_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    result
}

// ---------------------------------------------------------------------------
// tryeval()

/// `tryeval(SQL, ...)`.
pub(super) fn tryeval(name: &str, args: &[Value], runner: &mut dyn SqlRunner) -> Result<Value> {
    let _ = name;
    let depth = TRYEVAL_DEPTH.with(|depth| {
        let current = depth.get() + 1;
        depth.set(current);
        current
    });
    if depth > 10 {
        TRYEVAL_DEPTH.with(|d| d.set(d.get() - 1));
        return Err(Error::Message("tryeval() nested too deep".to_owned()));
    }
    let result = (|| -> Result<Value> {
        let mut fail = false;
        for value in args {
            let Some(sql) = value_text(value) else {
                continue;
            };
            let sql = c_text(&sql).to_owned();
            if sql == "FAIL" {
                fail = true;
                continue;
            }
            let Some(statement) = next_statement(&sql) else {
                continue;
            };
            if let Err(error) = crate::sql::parser::parse_statement(&statement) {
                if fail {
                    return Err(error);
                }
                continue;
            }
            match runner.run_sql(&statement) {
                Ok(output) => {
                    for row in output.rows {
                        if let Some(value) = row.first()
                            && !value.is_null()
                        {
                            return Ok(value.clone());
                        }
                    }
                }
                Err(error) => {
                    if fail {
                        return Err(error);
                    }
                }
            }
        }
        Ok(Value::Null)
    })();
    TRYEVAL_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    result
}

// ---------------------------------------------------------------------------
// shell_prompt_test()

fn default_prompt(continuation: bool) -> &'static str {
    let no_color = std::env::var_os("NO_COLOR").is_some();
    if continuation {
        if no_color {
            "/B/C-> "
        } else {
            "/B/e[1;/x33/:36/;m/C/e[0m-> "
        }
    } else if no_color {
        "/A-/v /f-> "
    } else {
        "/e[1;32m/A-/v /e[1;/x33/:36/;m/m/e[3m/;/f/;/e[0m-> "
    }
}

fn prompt_string(continuation: bool) -> String {
    let env_name = if continuation {
        "SQLITE_PS2"
    } else {
        "SQLITE_PS1"
    };
    if let Ok(value) = std::env::var(env_name) {
        return value;
    }
    default_prompt(continuation).to_owned()
}

fn prompt_hostname(full: bool) -> String {
    let mut host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "?".to_owned());
    if !full && let Some(position) = host.find('.') {
        host.truncate(position);
    }
    host
}

fn prompt_user() -> String {
    std::env::var("USER")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("LOGNAME").ok())
        .unwrap_or_else(|| "?".to_owned())
}

fn strftime_utc(format: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    // Civil date from days since the Unix epoch.
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (hour, minute, second) = (time / 3600, (time % 3600) / 60, time % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('Y') => {
                let _ = write!(out, "{year:04}");
            }
            Some('m') => {
                let _ = write!(out, "{month:02}");
            }
            Some('d') => {
                let _ = write!(out, "{day:02}");
            }
            Some('H') => {
                let _ = write!(out, "{hour:02}");
            }
            Some('M') => {
                let _ = write!(out, "{minute:02}");
            }
            Some('S') => {
                let _ = write!(out, "{second:02}");
            }
            Some('s') => {
                let _ = write!(out, "{seconds}");
            }
            Some('%') | None => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
}

fn ansi_escape_len(bytes: &[u8], start: usize) -> usize {
    let mut index = start;
    while bytes.get(index) == Some(&0x1b) && bytes.get(index + 1) == Some(&b'[') {
        let mut k = index + 2;
        while bytes.get(k).is_some_and(|b| (0x30..=0x3f).contains(b)) {
            k += 1;
        }
        while bytes.get(k).is_some_and(|b| (0x20..=0x2f).contains(b)) {
            k += 1;
        }
        if !bytes.get(k).is_some_and(|b| (0x40..=0x7e).contains(b)) {
            break;
        }
        index = k + 1;
    }
    index - start
}

fn delimit_ansi(text: &str) -> String {
    if !text.contains("\x1b[") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let n = ansi_escape_len(bytes, i);
            if n > 0 {
                out.push('\x01');
                out.push_str(&String::from_utf8_lossy(&bytes[i..i + n]));
                out.push('\x02');
                i += n;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn display_width(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut width = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let n = ansi_escape_len(bytes, i);
            if n > 0 {
                i += n;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        if ch != '\x01' && ch != '\x02' {
            width += 1;
        }
        i += ch.len_utf8();
    }
    width
}

fn prompt_filename(
    runner: &dyn SqlRunner,
    override_name: Option<&str>,
    memory_name: Option<&str>,
) -> Option<String> {
    let name = match override_name {
        Some(name) => name.to_owned(),
        None => runner
            .database_filename()
            .unwrap_or_else(|| ":memory:".to_owned()),
    };
    if name.is_empty() || name == ":memory:" {
        memory_name.map(str::to_owned)
    } else {
        Some(name)
    }
}

#[allow(clippy::too_many_lines)]
fn expand_prompt(
    runner: &dyn SqlRunner,
    z_prior: Option<&str>,
    z_prompt: &str,
    override_name: Option<&str>,
    delimit: bool,
) -> String {
    let bytes = z_prompt.as_bytes();
    let mut out = String::new();
    let mut position = 0usize;
    let mut m_off: u32 = 0;
    let mut idx_space: Option<usize> = None;
    let mut i_date: Option<usize> = None;
    while position < bytes.len() {
        let Some(relative) = bytes[position..].iter().position(|&byte| byte == b'/') else {
            if m_off == 0 {
                out.push_str(&String::from_utf8_lossy(&bytes[position..]));
            }
            break;
        };
        let slash = position + relative;
        if slash > position && m_off == 0 {
            out.push_str(&String::from_utf8_lossy(&bytes[position..slash]));
        }
        let Some(&c) = bytes.get(slash + 1) else {
            break;
        };
        if c == b'/' {
            if m_off == 0 {
                out.push('/');
            }
            position = slash + 2;
            continue;
        }
        if (b'0'..=b'7').contains(&c) {
            let mut value = u32::from(c - b'0');
            let mut consumed = 1usize;
            while consumed < 3 {
                let Some(&next) = bytes.get(slash + 1 + consumed) else {
                    break;
                };
                if !(b'0'..=b'7').contains(&next) {
                    break;
                }
                value = value * 8 + u32::from(next - b'0');
                consumed += 1;
            }
            if m_off == 0 {
                out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
            }
            position = slash + 1 + consumed;
            continue;
        }
        match c {
            b'e' => {
                if m_off == 0 {
                    out.push('\x1b');
                }
                position = slash + 2;
            }
            b'A' | b'V' | b'v' => {
                if m_off == 0 {
                    out.push_str(match c {
                        b'A' => "SQLite",
                        b'V' => "3.55.0",
                        _ => "3.55",
                    });
                }
                position = slash + 2;
            }
            b':' => {
                m_off ^= 1;
                position = slash + 2;
            }
            b';' => {
                m_off >>= 1;
                position = slash + 2;
            }
            b'x' | b'r' => {
                // The reference shell is not in an explicit transaction while
                // evaluating a statement, and a normal connection is
                // read-write, so both conditions take the true branch.
                m_off = (m_off << 1) | 1;
                position = slash + 2;
            }
            b'm' => {
                let bit = u32::from(prompt_filename(runner, override_name, None).is_some());
                m_off = (m_off << 1) | bit;
                position = slash + 2;
            }
            b'f' | b'F' | b'~' => {
                if m_off == 0 {
                    let mut filename =
                        prompt_filename(runner, override_name, Some("memory")).unwrap_or_default();
                    if c == b'f' {
                        if let Some(index) = filename.rfind('/')
                            && index + 1 < filename.len()
                        {
                            filename = filename[index + 1..].to_owned();
                        }
                    } else if c == b'~'
                        && let Ok(home) = std::env::var("HOME")
                        && !home.is_empty()
                        && filename.len() > home.len()
                        && filename.starts_with(&home)
                    {
                        out.push('~');
                        filename = filename[home.len()..].to_owned();
                    }
                    out.push_str(&filename);
                }
                position = slash + 2;
            }
            b'h' | b'H' => {
                if m_off == 0 {
                    out.push_str(&prompt_hostname(c == b'H'));
                }
                position = slash + 2;
            }
            b'u' => {
                if m_off == 0 {
                    out.push_str(&prompt_user());
                }
                position = slash + 2;
            }
            b'C' => {
                if m_off == 0 {
                    append_completion(&mut out, z_prior.unwrap_or(""), 0x05);
                }
                position = slash + 2;
            }
            b'B' => {
                if m_off == 0 {
                    idx_space = Some(out.len());
                }
                position = slash + 2;
            }
            b'D' => {
                if let Some(start) = i_date {
                    let format = out[start..].to_owned();
                    out.truncate(start);
                    if m_off == 0 {
                        out.push_str(&strftime_utc(&format));
                    }
                    i_date = None;
                } else {
                    i_date = Some(out.len());
                }
                position = slash + 2;
            }
            other => {
                let _ = write!(out, "UNKNOWN(\"/{}\")", char::from(other));
                position = slash + 2;
            }
        }
    }
    if let Some(index) = idx_space
        && let Some(prior) = z_prior
        && !prior.is_empty()
    {
        let main = expand_prompt(runner, None, &prompt_string(false), override_name, delimit);
        let other_width = display_width(&main);
        let this_width = display_width(&out);
        if other_width > this_width {
            out.insert_str(index, &" ".repeat(other_width - this_width));
        }
    }
    if out.is_empty() {
        out.push('\0');
    }
    if delimit { delimit_ansi(&out) } else { out }
}

/// `shell_prompt_test(PROMPT,PRIOR,FILENAME,FLAGS)`.
pub(super) fn shell_prompt_test(
    name: &str,
    args: &[Value],
    runner: &mut dyn SqlRunner,
) -> Result<Value> {
    if args.is_empty() {
        return Err(Error::Function(name.to_owned()));
    }
    let prior = args
        .get(1)
        .and_then(|value| {
            if value.is_null() {
                None
            } else {
                Some(value.to_cli_string())
            }
        })
        .filter(|text| !c_text(text).is_empty());
    let prompt = match value_text(&args[0]) {
        Some(prompt) => prompt,
        None => prompt_string(prior.is_some()),
    };
    let prompt = c_text(&prompt).to_owned();
    let override_name = args.get(2).and_then(|value| {
        if value.is_null() {
            None
        } else {
            Some(value.to_cli_string())
        }
    });
    let override_name = override_name.as_deref().map(c_text);
    let flags = args.get(3).map_or(0, value_i32);
    let delimit = flags & 0x0001 != 0;
    let result = expand_prompt(
        runner,
        prior.as_deref().map(c_text),
        &prompt,
        override_name,
        delimit,
    );
    let result = match result.split('\0').next() {
        Some(text) if result.contains('\0') => text.to_owned(),
        _ => result,
    };
    Ok(Value::Text(result))
}
