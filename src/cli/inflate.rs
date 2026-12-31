//! A minimal zlib/DEFLATE decompressor for extracting compressed SQLAR
//! members. Creating compressed data is not needed, so there is no deflate.

/// Absolute cap on decompressed output, matching the engine's
/// `SQLITE_MAX_LENGTH` (the CLI module cannot see the engine constant).
const MAX_INFLATE: usize = 1_000_000_000;

/// Decompresses a zlib stream (RFC 1950) wrapping DEFLATE data (RFC 1951).
pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("zlib stream is too short".to_owned());
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0f != 8 || cmf >> 4 > 7 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
        return Err("invalid zlib header".to_owned());
    }
    if flg & 0x20 != 0 {
        return Err("zlib preset dictionaries are not supported".to_owned());
    }
    let mut reader = BitReader::new(&data[2..data.len() - 4]);
    let mut out = Vec::new();
    inflate(&mut reader, &mut out, MAX_INFLATE)?;
    if reader.has_trailing_bytes() {
        return Err("zlib stream has trailing data".to_owned());
    }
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

/// Decompresses a raw DEFLATE stream (RFC 1951), as stored in ZIP entries.
pub fn raw_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::new();
    inflate(&mut reader, &mut out, MAX_INFLATE)?;
    if reader.has_trailing_bytes() {
        return Err("deflate stream has trailing data".to_owned());
    }
    Ok(out)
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
    b << 16 | a
}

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
    fn read(&mut self, n: u32) -> Result<u32, String> {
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
    fn byte(&mut self) -> Result<u8, String> {
        self.align();
        let Some(&byte) = self.data.get(self.position) else {
            return Err("unexpected end of DEFLATE stream".to_owned());
        };
        self.position += 1;
        Ok(byte)
    }

    /// Whether there are unconsumed bytes after the end of the DEFLATE
    /// stream. Padding bits in the final partially-consumed byte do not
    /// count.
    fn has_trailing_bytes(&self) -> bool {
        self.position < self.data.len()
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
    fn decode(&self, reader: &mut BitReader) -> Result<u16, String> {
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

/// Base lengths for the length codes, and their extra bits.
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
/// Base distances and extra bits.
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12_289, 16_385, 24_577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// Order in which code-length code lengths are stored.
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Fails before the output grows past `max_out`, so a high-compression bomb
/// cannot force an unbounded allocation.
fn ensure_output_room(out: &[u8], max_out: usize) -> Result<(), String> {
    if out.len() >= max_out {
        return Err("inflated output too large".to_owned());
    }
    Ok(())
}

/// Decompresses a full DEFLATE stream into `out`.
fn inflate(reader: &mut BitReader, out: &mut Vec<u8>, max_out: usize) -> Result<(), String> {
    loop {
        let last = reader.read(1)? != 0;
        match reader.read(2)? {
            0 => inflate_stored(reader, out, max_out)?,
            1 => {
                let (literals, distances) = fixed_tables();
                inflate_block(reader, out, &literals, &distances, max_out)?;
            }
            2 => {
                let (literals, distances) = dynamic_tables(reader)?;
                inflate_block(reader, out, &literals, &distances, max_out)?;
            }
            _ => return Err("invalid DEFLATE block type".to_owned()),
        }
        if last {
            return Ok(());
        }
    }
}

/// Copies a stored (uncompressed) block.
fn inflate_stored(
    reader: &mut BitReader,
    out: &mut Vec<u8>,
    max_out: usize,
) -> Result<(), String> {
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

/// Reads the dynamic Huffman tables of a block.
fn dynamic_tables(reader: &mut BitReader) -> Result<(Huffman, Huffman), String> {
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

/// Decodes one Huffman-coded block.
fn inflate_block(
    reader: &mut BitReader,
    out: &mut Vec<u8>,
    literals: &Huffman,
    distances: &Huffman,
    max_out: usize,
) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use super::zlib_decompress;

    fn unhex(text: &str) -> Vec<u8> {
        text.split_whitespace()
            .map(|pair| u8::from_str_radix(pair, 16).unwrap())
            .collect()
    }

    #[test]
    fn stored_and_fixed_blocks() {
        // python3 -c "import zlib;print(zlib.compress(b'hello world'))"
        let data = unhex("78 9c cb 48 cd c9 c9 57 28 cf 2f ca 49 01 00 1a 0b 04 5d");
        assert_eq!(zlib_decompress(&data).unwrap(), b"hello world");
    }

    #[test]
    fn dynamic_huffman_block() {
        // A long, skewed input forces a dynamic Huffman block; the expected
        // output was generated alongside the compressed stream.
        let compressed = include_bytes!("testdata/dynamic.zlib");
        let expected = include_bytes!("testdata/dynamic.expected");
        let result = zlib_decompress(compressed).unwrap();
        assert_eq!(result, expected);
    }
}
