//! ZIP/SQLAR support for the SQLite shell extension functions.
//!
//! Contains a small dependency-free DEFLATE compressor and the matching
//! zlib/DEFLATE decompressor used by `sqlar_compress()`, `sqlar_uncompress()`
//! and the `zipfile()` aggregate.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

use super::shell::{value_i32, value_i64};

// ---------------------------------------------------------------------------
// CRC-32, Adler-32 and zlib framing

/// Standard CRC-32 (IEEE 802.3) as used by ZIP files.
pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, slot) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                0xedb8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        let index = ((crc ^ u32::from(byte)) & 0xff) as usize;
        crc = table[index] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

/// Adler-32 checksum used by the zlib trailer.
fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

// ---------------------------------------------------------------------------
// DEFLATE encoder (fixed Huffman blocks + greedy LZ77)

struct BitWriter {
    out: Vec<u8>,
    byte: u32,
    bits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            byte: 0,
            bits: 0,
        }
    }

    fn put_bit(&mut self, bit: u32) {
        self.byte |= (bit & 1) << self.bits;
        self.bits += 1;
        if self.bits == 8 {
            self.out.push(self.byte as u8);
            self.byte = 0;
            self.bits = 0;
        }
    }

    /// Writes `count` bits least-significant bit first.
    fn put_bits(&mut self, value: u32, count: u32) {
        for shift in 0..count {
            self.put_bit((value >> shift) & 1);
        }
    }

    /// Writes a Huffman code most-significant bit first.
    fn put_code(&mut self, code: u32, count: u32) {
        for shift in (0..count).rev() {
            self.put_bit((code >> shift) & 1);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push(self.byte as u8);
        }
        self.out
    }
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12_289, 16_385, 24_577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn fixed_literal(writer: &mut BitWriter, symbol: u16) {
    if symbol <= 143 {
        writer.put_code(0x30 + u32::from(symbol), 8);
    } else if symbol <= 255 {
        writer.put_code(0x190 + u32::from(symbol - 144), 9);
    } else if symbol <= 279 {
        writer.put_code(u32::from(symbol - 256), 7);
    } else {
        writer.put_code(0xc0 + u32::from(symbol - 280), 8);
    }
}

fn write_length(writer: &mut BitWriter, length: usize) {
    let code = LENGTH_BASE
        .iter()
        .rposition(|&base| usize::from(base) <= length)
        .unwrap_or(0);
    fixed_literal(writer, 257 + code as u16);
    let extra_bits = u32::from(LENGTH_EXTRA[code]);
    if extra_bits > 0 {
        writer.put_bits((length - usize::from(LENGTH_BASE[code])) as u32, extra_bits);
    }
}

fn write_distance(writer: &mut BitWriter, distance: usize) {
    let code = DISTANCE_BASE
        .iter()
        .rposition(|&base| usize::from(base) <= distance)
        .unwrap_or(0);
    writer.put_code(code as u32, 5);
    let extra_bits = u32::from(DISTANCE_EXTRA[code]);
    if extra_bits > 0 {
        writer.put_bits(
            (distance - usize::from(DISTANCE_BASE[code])) as u32,
            extra_bits,
        );
    }
}

enum Token {
    Literal(u8),
    Match { length: usize, distance: usize },
}

/// Deflate tuning parameters from zlib's configuration table for levels 6
/// (used by `compress()`) and 9 (used by `zipfileDeflate()`).
struct DeflateParams {
    good_length: usize,
    nice_length: usize,
    max_chain: usize,
}

const LEVEL6: DeflateParams = DeflateParams {
    good_length: 8,
    nice_length: 128,
    max_chain: 128,
};
const LEVEL9: DeflateParams = DeflateParams {
    good_length: 32,
    nice_length: 258,
    max_chain: 4096,
};

const NIL: usize = usize::MAX;

/// zlib-compatible lazy LZ77 tokenization.
///
/// zlib's hash chains treat window position 0 as NIL and defer a match by
/// one byte to see whether the next position has a longer one; reproducing
/// both rules makes fixed-Huffman blocks byte-identical to zlib's.
#[allow(clippy::too_many_lines)]
fn lz77(input: &[u8], params: &DeflateParams) -> Vec<Token> {
    use std::collections::HashMap;

    const MAX_MATCH: usize = 258;
    const MAX_DIST: usize = 32_768;

    let n = input.len();
    if n == 0 {
        return Vec::new();
    }
    let mut head: HashMap<u32, usize> = HashMap::new();
    let mut prev: HashMap<usize, usize> = HashMap::new();
    let mut tokens = Vec::new();
    let mut prev_length = 2usize;
    let mut prev_match = NIL;
    let mut match_available = false;
    let mut strstart = 0usize;

    let hash_at = |position: usize| -> u32 {
        ((u32::from(input[position]) << 10)
            ^ (u32::from(input[position + 1]) << 5)
            ^ u32::from(input[position + 2]))
            & 0x7fff
    };

    let insert = |position: usize,
                  head: &mut HashMap<u32, usize>,
                  prev: &mut HashMap<usize, usize>|
     -> usize {
        let hash = hash_at(position);
        let old = head.get(&hash).copied().unwrap_or(NIL);
        prev.insert(position, old);
        head.insert(hash, position);
        old
    };

    let longest_match = |position: usize,
                         head_position: usize,
                         prev_length: usize,
                         prev_match: usize,
                         prev: &HashMap<usize, usize>|
     -> (usize, usize) {
        let mut best_len = prev_length;
        let mut best_pos = prev_match;
        let mut chain = if prev_length >= params.good_length {
            params.max_chain >> 2
        } else {
            params.max_chain
        };
        let limit = MAX_MATCH.min(n - position);
        let mut current = head_position;
        while current != NIL && current != 0 && chain > 0 {
            if position - current > MAX_DIST {
                break;
            }
            if limit > best_len {
                let mut len = 0usize;
                while len < limit && input[current + len] == input[position + len] {
                    len += 1;
                }
                if len > best_len {
                    best_len = len;
                    best_pos = current;
                    if best_len >= params.nice_length {
                        break;
                    }
                }
            }
            current = prev.get(&current).copied().unwrap_or(NIL);
            chain -= 1;
        }
        (best_len, best_pos)
    };

    while strstart < n {
        let lookahead = n - strstart;
        let hash_head = if lookahead >= 3 {
            insert(strstart, &mut head, &mut prev)
        } else {
            NIL
        };
        let mut match_length = 2usize;
        let mut match_start = prev_match;
        if hash_head != NIL && hash_head != 0 && strstart - hash_head <= MAX_DIST {
            (match_length, match_start) =
                longest_match(strstart, hash_head, prev_length, prev_match, &prev);
        }
        if prev_length >= 3 && match_length <= prev_length {
            tokens.push(Token::Match {
                length: prev_length,
                distance: strstart - 1 - prev_match,
            });
            let max_insert = strstart + lookahead - 3;
            let last_insert = (strstart + prev_length - 1).min(max_insert + 1);
            for position in strstart + 1..last_insert {
                insert(position, &mut head, &mut prev);
            }
            strstart += prev_length - 1;
            match_available = false;
            match_length = 2;
            match_start = prev_match;
        } else if match_available {
            tokens.push(Token::Literal(input[strstart - 1]));
            strstart += 1;
        } else {
            match_available = true;
            strstart += 1;
        }
        prev_length = match_length;
        if match_length >= 3 {
            prev_match = match_start;
        }
    }
    if match_available {
        tokens.push(Token::Literal(input[n - 1]));
    }
    tokens
}

/// Raw DEFLATE (fixed Huffman blocks) of `input`, tuned like zlib level 6.
pub(super) fn deflate_raw(input: &[u8]) -> Vec<u8> {
    deflate_raw_with_params(input, &LEVEL6)
}

/// Raw DEFLATE with explicit zlib-compatible tuning (level 9 for `zipfile()`).
pub(super) fn deflate_raw_level9(input: &[u8]) -> Vec<u8> {
    deflate_raw_with_params(input, &LEVEL9)
}

fn deflate_raw_with_params(input: &[u8], params: &DeflateParams) -> Vec<u8> {
    let mut writer = BitWriter::new();
    // Final block, fixed Huffman codes (BTYPE = 01).
    writer.put_bits(1, 1);
    writer.put_bits(1, 2);
    for token in lz77(input, params) {
        match token {
            Token::Literal(byte) => fixed_literal(&mut writer, u16::from(byte)),
            Token::Match { length, distance } => {
                write_length(&mut writer, length);
                write_distance(&mut writer, distance);
            }
        }
    }
    fixed_literal(&mut writer, 256);
    writer.finish()
}

/// zlib (RFC 1950) wrapper around [`deflate_raw`].
pub(super) fn zlib_compress(input: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x9c];
    out.extend_from_slice(&deflate_raw(input));
    out.extend_from_slice(&adler32(input).to_be_bytes());
    out
}

// ---------------------------------------------------------------------------
// DEFLATE decoder

/// Reads bits least-significant first, as DEFLATE requires.
struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
    bits: u32,
    count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            bits: 0,
            count: 0,
        }
    }

    /// Reads `n` (at most 16) bits.
    fn read(&mut self, n: u32) -> std::result::Result<u32, String> {
        while self.count < n {
            let Some(&byte) = self.data.get(self.position) else {
                return Err("unexpected end of DEFLATE stream".to_owned());
            };
            self.position += 1;
            self.bits |= u32::from(byte) << self.count;
            self.count += 8;
        }
        let value = self.bits & ((1 << n) - 1);
        self.bits >>= n;
        self.count -= n;
        Ok(value)
    }

    /// Discards bits up to the next byte boundary.
    fn align(&mut self) {
        self.bits = 0;
        self.count = 0;
    }

    /// Reads one whole byte after aligning.
    fn byte(&mut self) -> std::result::Result<u8, String> {
        self.align();
        let Some(&byte) = self.data.get(self.position) else {
            return Err("unexpected end of DEFLATE stream".to_owned());
        };
        self.position += 1;
        Ok(byte)
    }
}

/// A canonical Huffman decoding table.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    /// Builds a table from code lengths (zero means unused).
    fn new(lengths: &[u8]) -> Self {
        let mut counts = [0u16; 16];
        for &length in lengths {
            counts[usize::from(length)] += 1;
        }
        counts[0] = 0;
        let mut offsets = [0u16; 16];
        for length in 1..16 {
            offsets[length] = offsets[length - 1] + counts[length - 1];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                symbols[usize::from(offsets[usize::from(length)])] = symbol as u16;
                offsets[usize::from(length)] += 1;
            }
        }
        Self { counts, symbols }
    }

    /// Decodes one symbol.
    fn decode(&self, reader: &mut BitReader) -> std::result::Result<u16, String> {
        let mut code: u32 = 0;
        let mut first: u32 = 0;
        let mut index: usize = 0;
        for length in 1..=15 {
            code |= reader.read(1)?;
            let count = u32::from(self.counts[length]);
            if code < first + count {
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid Huffman code".to_owned())
    }
}

/// Order in which code-length code lengths are stored.
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// The fixed literal/length and distance tables.
fn fixed_tables() -> (Huffman, Huffman) {
    let mut literals = [0u8; 288];
    for (symbol, length) in literals.iter_mut().enumerate() {
        *length = match symbol {
            0..=143 | 280..=287 => 8,
            144..=255 => 9,
            _ => 7,
        };
    }
    (Huffman::new(&literals), Huffman::new(&[5u8; 32]))
}

fn dynamic_tables(reader: &mut BitReader) -> std::result::Result<(Huffman, Huffman), String> {
    let literal_count = reader.read(5)? as usize + 257;
    let distance_count = reader.read(5)? as usize + 1;
    let code_length_count = reader.read(4)? as usize + 4;
    let mut code_lengths = [0u8; 19];
    for &index in CODE_LENGTH_ORDER.iter().take(code_length_count) {
        code_lengths[index] = reader.read(3)? as u8;
    }
    let code_length_table = Huffman::new(&code_lengths);
    let mut lengths = vec![0u8; literal_count + distance_count];
    let mut index = 0;
    while index < lengths.len() {
        let symbol = code_length_table.decode(reader)?;
        match symbol {
            0..=15 => {
                lengths[index] = symbol as u8;
                index += 1;
            }
            16 => {
                if index == 0 {
                    return Err("repeat with no previous length".to_owned());
                }
                let previous = lengths[index - 1];
                let repeat = 3 + reader.read(2)? as usize;
                for _ in 0..repeat {
                    if index >= lengths.len() {
                        return Err("code length repeat overflows".to_owned());
                    }
                    lengths[index] = previous;
                    index += 1;
                }
            }
            17 | 18 => {
                let repeat = if symbol == 17 {
                    3 + reader.read(3)? as usize
                } else {
                    11 + reader.read(7)? as usize
                };
                index += repeat;
            }
            _ => return Err("invalid code length symbol".to_owned()),
        }
    }
    if index > lengths.len() {
        return Err("code length repeat overflows".to_owned());
    }
    Ok((
        Huffman::new(&lengths[..literal_count]),
        Huffman::new(&lengths[literal_count..]),
    ))
}

/// Fails before the output grows past `max_out`, so a high-compression bomb
/// cannot force an unbounded allocation.
fn ensure_output_room(out: &[u8], max_out: usize) -> std::result::Result<(), String> {
    if out.len() >= max_out {
        return Err("inflated output too large".to_owned());
    }
    Ok(())
}

fn inflate_stored(
    reader: &mut BitReader,
    out: &mut Vec<u8>,
    max_out: usize,
) -> std::result::Result<(), String> {
    reader.align();
    let length = u32::from(reader.byte()?) | u32::from(reader.byte()?) << 8;
    let complement = u32::from(reader.byte()?) | u32::from(reader.byte()?) << 8;
    if length != !complement & 0xffff {
        return Err("invalid stored block length".to_owned());
    }
    for _ in 0..length {
        ensure_output_room(out, max_out)?;
        out.push(reader.byte()?);
    }
    Ok(())
}

fn inflate_block(
    reader: &mut BitReader,
    out: &mut Vec<u8>,
    literals: &Huffman,
    distances: &Huffman,
    max_out: usize,
) -> std::result::Result<(), String> {
    loop {
        let symbol = literals.decode(reader)?;
        match symbol {
            0..=255 => {
                ensure_output_room(out, max_out)?;
                out.push(symbol as u8);
            }
            256 => return Ok(()),
            257..=285 => {
                let index = usize::from(symbol - 257);
                let length =
                    u32::from(LENGTH_BASE[index]) + reader.read(u32::from(LENGTH_EXTRA[index]))?;
                let distance_symbol = distances.decode(reader)?;
                if usize::from(distance_symbol) >= DISTANCE_BASE.len() {
                    return Err("invalid distance code".to_owned());
                }
                let distance = usize::from(DISTANCE_BASE[usize::from(distance_symbol)])
                    + reader.read(u32::from(DISTANCE_EXTRA[usize::from(distance_symbol)]))?
                        as usize;
                if distance == 0 || distance > out.len() {
                    return Err("distance reaches before the output".to_owned());
                }
                for _ in 0..length {
                    ensure_output_room(out, max_out)?;
                    let byte = out[out.len() - distance];
                    out.push(byte);
                }
            }
            _ => return Err("invalid literal/length code".to_owned()),
        }
    }
}

/// Decompresses a raw DEFLATE stream, failing once the output exceeds
/// `max_out` bytes.
pub(crate) fn inflate_raw_bounded(
    data: &[u8],
    max_out: usize,
) -> std::result::Result<Vec<u8>, String> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::new();
    loop {
        let last = reader.read(1)? != 0;
        match reader.read(2)? {
            0 => inflate_stored(&mut reader, &mut out, max_out)?,
            1 => {
                let (literals, distances) = fixed_tables();
                inflate_block(&mut reader, &mut out, &literals, &distances, max_out)?;
            }
            2 => {
                let (literals, distances) = dynamic_tables(&mut reader)?;
                inflate_block(&mut reader, &mut out, &literals, &distances, max_out)?;
            }
            _ => return Err("invalid DEFLATE block type".to_owned()),
        }
        if last {
            return Ok(out);
        }
    }
}

/// Decompresses a raw DEFLATE stream, capped at the engine-wide SQL length
/// limit.
pub(crate) fn inflate_raw(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    inflate_raw_bounded(data, crate::exec::executor::MAX_LENGTH)
}

/// Decompresses a zlib stream wrapping DEFLATE data, failing once the output
/// exceeds `max_out` bytes.
pub(super) fn zlib_decompress(
    data: &[u8],
    max_out: usize,
) -> std::result::Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("zlib stream is too short".to_owned());
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0f != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
        return Err("invalid zlib header".to_owned());
    }
    if flg & 0x20 != 0 {
        return Err("zlib preset dictionaries are not supported".to_owned());
    }
    let out = inflate_raw_bounded(&data[2..data.len() - 4], max_out)?;
    let expected = u32::from_be_bytes([
        data[data.len() - 4],
        data[data.len() - 3],
        data[data.len() - 2],
        data[data.len() - 1],
    ]);
    if adler32(&out) != expected {
        return Err("zlib checksum mismatch".to_owned());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// SQL functions

/// `sqlar_compress(X)`.
pub(super) fn sqlar_compress(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [Value::Blob(blob)] => {
            let compressed = zlib_compress(blob);
            if compressed.len() < blob.len() {
                Ok(Value::Blob(compressed))
            } else {
                Ok(Value::Blob(blob.clone()))
            }
        }
        [_] => Ok(args[0].clone()),
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// `sqlar_uncompress(X,SZ)`.
pub(super) fn sqlar_uncompress(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value, size] => {
            let size = value_i64(size);
            let data_len = match value {
                Value::Blob(blob) => blob.len() as i64,
                Value::Null => 0,
                other => other.to_cli_string().len() as i64,
            };
            if size <= 0 || size == data_len {
                return Ok(value.clone());
            }
            let bytes = match value {
                Value::Blob(blob) => blob.as_slice(),
                Value::Null => &[],
                other => {
                    let text = other.to_cli_string();
                    // Keep the temporary alive through the decompression.
                    return decompress_text(text.as_bytes(), size);
                }
            };
            let decompressed = zlib_decompress(bytes, inflate_cap(size))
                .map_err(|_| Error::Message("error in uncompress()".to_owned()))?;
            if decompressed.len() as i64 > size {
                return Err(Error::Message("error in uncompress()".to_owned()));
            }
            Ok(Value::Blob(decompressed))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

/// Chooses the inflation cap: the attacker-declared uncompressed size when it
/// is a sane positive value, otherwise the engine's SQL length ceiling. The
/// engine limit is always the absolute ceiling.
fn inflate_cap(declared_size: i64) -> usize {
    if declared_size > 0 {
        declared_size.min(crate::exec::executor::MAX_LENGTH as i64) as usize
    } else {
        crate::exec::executor::MAX_LENGTH
    }
}

fn decompress_text(bytes: &[u8], size: i64) -> Result<Value> {
    let decompressed = zlib_decompress(bytes, inflate_cap(size))
        .map_err(|_| Error::Message("error in uncompress()".to_owned()))?;
    if decompressed.len() as i64 > size {
        return Err(Error::Message("error in uncompress()".to_owned()));
    }
    Ok(Value::Blob(decompressed))
}

/// `zipfile_cds(...)`: unusable without a zipfile virtual-table cursor.
pub(super) fn zipfile_cds(_name: &str, _args: &[Value]) -> Result<Value> {
    Err(Error::Message(
        "unable to use function zipfile_cds in the requested context".to_owned(),
    ))
}

// ---------------------------------------------------------------------------
// zipfile() aggregate

const ZIPFILE_MX_NAME: usize = 250;
const ZIPFILE_MX_ENTRY: usize = 65_535;
const ZIPFILE_EXTRA_TIMESTAMP: u16 = 0x5455;
const ZIPFILE_NEWENTRY_MADEBY: u16 = (3 << 8) + 30;
const ZIPFILE_NEWENTRY_REQUIRED: u16 = 20;
const ZIPFILE_NEWENTRY_FLAGS: u16 = 0x800;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

/// Running state of the `zipfile()` aggregate function.
#[derive(Clone, Debug, Default)]
pub struct ZipfileAggregate {
    n_entry: usize,
    body: Vec<u8>,
    cds: Vec<u8>,
    error: Option<String>,
}

struct ZipfileEntry {
    version_made_by: u16,
    version_extract: u16,
    flags: u16,
    compression: u16,
    mtime: u16,
    mdate: u16,
    crc32: u32,
    sz_compressed: u32,
    sz_uncompressed: u32,
    n_file: u16,
    external_attr: u32,
    offset: u32,
    name: Vec<u8>,
    m_unix_time: u32,
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Port of `zipfileMtimeToDos`.
#[allow(clippy::many_single_char_names)]
fn mtime_to_dos(m_unix_time: u32) -> (u16, u16) {
    if m_unix_time <= 315_532_800 {
        return (0x0001, 0x0021);
    }
    let jd = 2_440_588i64 + i64::from(m_unix_time) / (24 * 60 * 60);
    let a0 = ((jd as f64 - 1_867_216.25) / 36_524.25) as i32;
    let a = jd as i32 + 1 + a0 - (a0 / 4);
    let b = a + 1524;
    let c = ((f64::from(b) - 122.1) / 365.25) as i32;
    let d = (36_525 * (c & 32_767)) / 100;
    let e = ((f64::from(b - d)) / 30.6001) as i32;
    let day = b - d - (30.6001 * f64::from(e)) as i32;
    let mon = if e < 14 { e - 1 } else { e - 13 };
    let yr = if mon > 2 { c - 4716 } else { c - 4715 };
    let seconds = m_unix_time % (24 * 60 * 60);
    let hr = seconds / (60 * 60);
    let min = (m_unix_time % (60 * 60)) / 60;
    let sec = m_unix_time % 60;
    let mdate = (day + (mon << 5) + ((yr - 1980) << 9)) as u16;
    let mtime = (sec / 2 + (min << 5) + (hr << 11)) as u16;
    (mtime, mdate)
}

fn now_unix() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as u32)
}

/// SQLite `sqlite3_value_text()` semantics: text up to the first embedded NUL.
fn value_text_cstr(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Blob(bytes) => {
            let end = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        }
        _ => {
            let text = value.to_cli_string();
            match text.find('\0') {
                Some(end) => text[..end].to_owned(),
                None => text,
            }
        }
    }
}

fn zipfile_get_mode(value: Option<&Value>, is_dir: bool) -> std::result::Result<u32, String> {
    let text = value.and_then(|value| {
        if value.is_null() {
            None
        } else {
            Some(value_text_cstr(value))
        }
    });
    let mode = match text {
        None => {
            if is_dir {
                S_IFDIR + 0o755
            } else {
                S_IFREG + 0o644
            }
        }
        Some(text) => {
            let bytes = text.as_bytes();
            if bytes.first().is_some_and(u8::is_ascii_digit) {
                value.map_or(0, value_i32) as u32
            } else {
                let template = b"-rwxrwxrwx";
                if bytes.len() != 10 {
                    return Err(format!("zipfile: parse error in mode: {text}"));
                }
                let mut mode = match bytes[0] {
                    b'-' => S_IFREG,
                    b'd' => S_IFDIR,
                    b'l' => S_IFLNK,
                    _ => return Err(format!("zipfile: parse error in mode: {text}")),
                };
                for index in 1..10 {
                    if bytes[index] == template[index] {
                        mode |= 1 << (9 - index);
                    } else if bytes[index] != b'-' {
                        return Err(format!("zipfile: parse error in mode: {text}"));
                    }
                }
                mode
            }
        }
    };
    if ((mode & S_IFDIR) == 0) == is_dir {
        return Err("zipfile: mode does not match data".to_owned());
    }
    Ok(mode)
}

impl ZipfileAggregate {
    /// Creates an empty archive in progress.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn fail(&mut self, message: String) {
        if self.error.is_none() {
            self.error = Some(message);
        }
    }

    /// Folds one row of arguments into the archive.
    #[allow(clippy::too_many_lines)]
    pub fn step(&mut self, args: &[Value]) {
        if self.error.is_some() {
            return;
        }
        if !matches!(args.len(), 2 | 4 | 5) {
            self.fail("wrong number of arguments to function zipfile()".to_owned());
            return;
        }
        let name_value = &args[0];
        let (mode_value, mtime_value, data_value, method_value) = if args.len() == 2 {
            (None, None, Some(&args[1]), None)
        } else {
            (
                Some(&args[1]),
                Some(&args[2]),
                Some(&args[3]),
                if args.len() == 5 {
                    Some(&args[4])
                } else {
                    None
                },
            )
        };
        if name_value.is_null() {
            self.fail("first argument to zipfile() must be non-NULL".to_owned());
            return;
        }
        let name = value_text_cstr(name_value);
        let mut name_bytes = name.into_bytes();
        if name_bytes.len() > ZIPFILE_MX_NAME {
            self.fail(format!(
                "filename argument to zipfile() too big; max: {ZIPFILE_MX_NAME} bytes"
            ));
            return;
        }
        if self.n_entry >= ZIPFILE_MX_ENTRY {
            self.fail(format!(
                "too many entries for zipfile(); max: {ZIPFILE_MX_ENTRY}"
            ));
            return;
        }
        let mut method: i32 = -1;
        if let Some(method_arg) = method_value
            && !method_arg.is_null()
        {
            method = value_i64(method_arg) as i32;
            if method != 0 && method != 8 {
                self.fail(format!("illegal method value: {method}"));
                return;
            }
        }
        let is_dir;
        let compressed_data: Vec<u8>;
        let uncompressed_size;
        let mut crc = 0u32;
        if data_value.is_none_or(Value::is_null) {
            is_dir = true;
            method = 0;
            compressed_data = Vec::new();
            uncompressed_size = 0;
        } else {
            let data = data_value.expect("checked above");
            let raw = match data {
                Value::Blob(blob) => blob.clone(),
                other => other.to_cli_string().into_bytes(),
            };
            uncompressed_size = raw.len() as u32;
            crc = crc32(&raw);
            if method < 0 || method == 8 {
                let deflated = deflate_raw_level9(&raw);
                if method == 8 || deflated.len() < raw.len() {
                    compressed_data = deflated;
                    method = 8;
                } else {
                    compressed_data = raw;
                    method = 0;
                }
            } else {
                compressed_data = raw;
            }
            is_dir = false;
        }
        let mode = match zipfile_get_mode(mode_value, is_dir) {
            Ok(mode) => mode,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        let m_unix_time = match mtime_value {
            Some(Value::Null) | None => now_unix(),
            Some(value) => value_i64(value) as u32,
        };
        if !is_dir {
            if name_bytes.last() == Some(&b'/') {
                self.fail("non-directory name must not end with /".to_owned());
                return;
            }
        } else if name_bytes.last() != Some(&b'/') {
            name_bytes.push(b'/');
        } else {
            while name_bytes.len() > 1 && name_bytes[name_bytes.len() - 2] == b'/' {
                name_bytes.pop();
            }
        }
        let (mtime, mdate) = mtime_to_dos(m_unix_time);
        let entry = ZipfileEntry {
            version_made_by: ZIPFILE_NEWENTRY_MADEBY,
            version_extract: ZIPFILE_NEWENTRY_REQUIRED,
            flags: ZIPFILE_NEWENTRY_FLAGS,
            compression: method as u16,
            mtime,
            mdate,
            crc32: crc,
            sz_compressed: compressed_data.len() as u32,
            sz_uncompressed: uncompressed_size,
            n_file: name_bytes.len() as u16,
            external_attr: mode << 16,
            offset: self.body.len() as u32,
            name: name_bytes,
            m_unix_time,
        };
        let lfh = serialize_lfh(&entry);
        self.body.extend_from_slice(&lfh);
        self.body.extend_from_slice(&compressed_data);
        let cds = serialize_cds(&entry);
        self.cds.extend_from_slice(&cds);
        self.n_entry += 1;
    }

    /// The finished ZIP archive, or NULL for no entries.
    pub fn finish(self) -> Result<Value> {
        if let Some(error) = self.error {
            return Err(Error::Message(error));
        }
        if self.n_entry == 0 {
            return Ok(Value::Null);
        }
        let body_len = self.body.len() as u32;
        let mut out = self.body;
        out.extend_from_slice(&self.cds);
        let mut eocd = Vec::with_capacity(22);
        put_u32(&mut eocd, 0x0605_4b50);
        put_u16(&mut eocd, 0);
        put_u16(&mut eocd, 0);
        put_u16(&mut eocd, self.n_entry as u16);
        put_u16(&mut eocd, self.n_entry as u16);
        put_u32(&mut eocd, self.cds.len() as u32);
        put_u32(&mut eocd, body_len);
        put_u16(&mut eocd, 0);
        out.extend_from_slice(&eocd);
        Ok(Value::Blob(out))
    }
}

fn serialize_lfh(entry: &ZipfileEntry) -> Vec<u8> {
    let mut out = Vec::with_capacity(30 + entry.name.len() + 9);
    put_u32(&mut out, 0x0403_4b50);
    put_u16(&mut out, entry.version_extract);
    put_u16(&mut out, entry.flags);
    put_u16(&mut out, entry.compression);
    put_u16(&mut out, entry.mtime);
    put_u16(&mut out, entry.mdate);
    put_u32(&mut out, entry.crc32);
    put_u32(&mut out, entry.sz_compressed);
    put_u32(&mut out, entry.sz_uncompressed);
    put_u16(&mut out, entry.n_file);
    put_u16(&mut out, 9);
    out.extend_from_slice(&entry.name);
    put_u16(&mut out, ZIPFILE_EXTRA_TIMESTAMP);
    put_u16(&mut out, 5);
    out.push(1);
    put_u32(&mut out, entry.m_unix_time);
    out
}

fn serialize_cds(entry: &ZipfileEntry) -> Vec<u8> {
    let mut out = Vec::with_capacity(46 + entry.name.len() + 9);
    put_u32(&mut out, 0x0201_4b50);
    put_u16(&mut out, entry.version_made_by);
    put_u16(&mut out, entry.version_extract);
    put_u16(&mut out, entry.flags);
    put_u16(&mut out, entry.compression);
    put_u16(&mut out, entry.mtime);
    put_u16(&mut out, entry.mdate);
    put_u32(&mut out, entry.crc32);
    put_u32(&mut out, entry.sz_compressed);
    put_u32(&mut out, entry.sz_uncompressed);
    put_u16(&mut out, entry.n_file);
    put_u16(&mut out, 9);
    put_u16(&mut out, 0);
    put_u16(&mut out, 0);
    put_u16(&mut out, 0);
    put_u32(&mut out, entry.external_attr);
    put_u32(&mut out, entry.offset);
    out.extend_from_slice(&entry.name);
    put_u16(&mut out, ZIPFILE_EXTRA_TIMESTAMP);
    put_u16(&mut out, 5);
    out.push(1);
    put_u32(&mut out, entry.m_unix_time);
    out
}

#[cfg(test)]
mod tests {
    use super::inflate_raw_bounded;

    // Raw DEFLATE (RFC 1951) encoding of `b"hello world"`: the zlib header
    // (`78 9c`) and Adler-32 trailer (`1a 0b 04 5d`) are stripped from
    // `78 9c cb 48 cd c9 c9 57 28 cf 2f ca 49 01 00 1a 0b 04 5d`.
    const HELLO_WORLD_RAW: [u8; 13] = [
        0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x01, 0x00,
    ];

    #[test]
    fn inflate_bounded_rejects_output_past_cap() {
        // The stream expands to 11 bytes; a 4-byte cap must fail while the
        // output is growing, not after the full payload is allocated.
        let error = inflate_raw_bounded(&HELLO_WORLD_RAW, 4).unwrap_err();
        assert!(
            error.contains("too large"),
            "expected an output-cap error, got {error}"
        );

        // The same stream under a generous cap decodes normally.
        let output = inflate_raw_bounded(&HELLO_WORLD_RAW, 1024).unwrap();
        assert_eq!(output, b"hello world");
    }

    #[test]
    fn inflate_bounded_allows_output_equal_to_cap() {
        let output = inflate_raw_bounded(&HELLO_WORLD_RAW, b"hello world".len()).unwrap();
        assert_eq!(output, b"hello world");
    }
}
