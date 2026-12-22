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

/// Number of bytes `value` occupies when encoded as a varint.
pub(crate) fn encoded_len(value: u64) -> usize {
    if value <= 0x7f {
        1
    } else if value > 0x00ff_ffff_ffff_ffff {
        9
    } else {
        // Bits needed, rounded up to whole 7-bit groups.
        let bits = 64 - value.leading_zeros() as usize;
        bits.div_ceil(7)
    }
}

/// Encodes a value as a varint, appending to `out`.
pub fn encode_into(mut value: u64, out: &mut Vec<u8>) {
    if value <= 0x7f {
        out.push(value as u8);
        return;
    }
    // Values needing more than 56 bits use the full 8 bits of the 9th byte.
    if value > 0x00ff_ffff_ffff_ffff {
        let low = (value & 0xff) as u8;
        value >>= 8;
        for shift in (0..8).rev() {
            out.push((((value >> (shift * 7)) & 0x7f) as u8) | 0x80);
        }
        out.push(low);
        return;
    }
    // Most significant group first; every group but the last continues.
    for index in (0..encoded_len(value)).rev() {
        let mut byte = ((value >> (index * 7)) & 0x7f) as u8;
        if index != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

/// Encodes a value as a varint.
pub fn encode(value: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(encoded_len(value));
    encode_into(value, &mut out);
    out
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

    #[test]
    fn encode_into_matches_encode_and_round_trips() {
        let values = [
            0,
            1,
            127,
            128,
            255,
            16_383,
            16_384,
            1 << 32,
            (1 << 56) - 1,
            1 << 56,
            u64::MAX,
        ];
        for value in values {
            let mut out = Vec::new();
            encode_into(value, &mut out);
            assert_eq!(out, encode(value), "{value}");
            assert_eq!(out.len(), encoded_len(value), "{value}");
            assert_eq!(read(&out).unwrap(), (value, out.len()), "{value}");
        }
    }

    #[test]
    fn encode_into_appends_to_existing_bytes() {
        let mut out = b"prefix".to_vec();
        encode_into(300, &mut out);
        assert_eq!(&out[..6], b"prefix");
        assert_eq!(read(&out[6..]).unwrap(), (300, 2));
    }
}
