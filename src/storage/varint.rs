//! SQLite variable-length integers.
//!
//! A varint is 1 to 9 bytes, big endian, carrying 7 bits per byte with the
//! high bit as a continuation flag. The ninth byte carries 8 bits, so a
//! varint can encode any `u64`.
//!
//! See <https://sqlite.org/fileformat2.html#varint>.

use crate::error::{Error, Result};

/// Decodes a varint, returning the value and the number of bytes consumed.
pub fn read(buf: &[u8]) -> Result<(u64, usize)> {
    // Most varints in a database are one byte (small serial types, short
    // payload lengths).
    let first = *buf
        .first()
        .ok_or(Error::InvalidDatabase("truncated varint"))?;
    if first & 0x80 == 0 {
        return Ok((u64::from(first), 1));
    }
    let mut value: u64 = u64::from(first & 0x7f);
    for index in 1..9 {
        let byte = *buf
            .get(index)
            .ok_or(Error::InvalidDatabase("truncated varint"))?;
        if index == 8 {
            return Ok(((value << 8) | u64::from(byte), 9));
        }
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
    }
    unreachable!("the loop always returns at index 8")
}

/// Encodes a value as a varint.
pub fn encode(mut value: u64) -> Vec<u8> {
    if value <= 0x7f {
        return vec![value as u8];
    }
    // Values needing more than 56 bits use the full 8 bits of the 9th byte.
    if value > 0x00ff_ffff_ffff_ffff {
        let low = (value & 0xff) as u8;
        value >>= 8;
        let mut out = Vec::with_capacity(9);
        for shift in (0..8).rev() {
            out.push((((value >> (shift * 7)) & 0x7f) as u8) | 0x80);
        }
        out.push(low);
        return out;
    }
    let mut groups = Vec::new();
    while value > 0 {
        groups.push((value & 0x7f) as u8);
        value >>= 7;
    }
    groups.reverse();
    let last = groups.len() - 1;
    for (index, byte) in groups.iter_mut().enumerate() {
        if index != last {
            *byte |= 0x80;
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_single_byte() {
        assert_eq!(read(&[0x00]).unwrap(), (0, 1));
        assert_eq!(read(&[0x7f]).unwrap(), (127, 1));
    }

    #[test]
    fn decodes_multi_byte() {
        assert_eq!(read(&[0x81, 0x00]).unwrap(), (128, 2));
        assert_eq!(read(&[0xff, 0x7f]).unwrap(), (16_383, 2));
        assert_eq!(read(&[0x81, 0x80, 0x00]).unwrap(), (16_384, 3));
    }

    #[test]
    fn decodes_nine_byte_maximum() {
        let bytes = [0xff; 9];
        assert_eq!(read(&bytes).unwrap(), (u64::MAX, 9));
    }

    #[test]
    fn rejects_truncated_input() {
        assert!(matches!(read(&[0x81]), Err(Error::InvalidDatabase(_))));
        assert!(matches!(read(&[]), Err(Error::InvalidDatabase(_))));
    }

    #[test]
    fn encode_round_trips() {
        for value in [0, 1, 127, 128, 16_383, 16_384, 1 << 32, u64::MAX] {
            let encoded = encode(value);
            assert_eq!(read(&encoded).unwrap(), (value, encoded.len()), "{value}");
        }
    }
}
