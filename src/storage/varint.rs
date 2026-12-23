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

    #[test]
    fn encoded_len_matches_the_byte_boundaries() {
        assert_eq!(encoded_len(0), 1);
        assert_eq!(encoded_len(0x7f), 1);
        assert_eq!(encoded_len(0x80), 2);
        // A k-byte varint (k < 9) carries 7*k bits, so it spans
        // 2^(7*(k-1)) ..= 2^(7*k) - 1.
        for width in 2..=8u32 {
            let min = 1u64 << (7 * (width - 1));
            let max = (1u64 << (7 * width)) - 1;
            assert_eq!(encoded_len(min), width as usize, "min of {width}");
            assert_eq!(encoded_len(max), width as usize, "max of {width}");
            assert_eq!(encoded_len(min - 1), width as usize - 1, "below {width}");
            assert_eq!(encoded_len(max + 1), width as usize + 1, "above {width}");
        }
        // The ninth byte carries a full 8 bits, so everything above
        // 2^56 - 1 needs nine bytes.
        assert_eq!(encoded_len(1 << 56), 9);
        assert_eq!(encoded_len(u64::MAX), 9);
    }

    #[test]
    fn every_short_value_round_trips() {
        for value in 0..=2000u64 {
            let encoded = encode(value);
            assert_eq!(encoded.len(), encoded_len(value), "{value}");
            assert_eq!(read(&encoded).unwrap(), (value, encoded.len()), "{value}");
        }
    }

    #[test]
    fn random_values_round_trip() {
        let mut state = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..10_000 {
            let value = xorshift(&mut state);
            let encoded = encode(value);
            assert_eq!(encoded.len(), encoded_len(value), "{value}");
            assert_eq!(read(&encoded).unwrap(), (value, encoded.len()), "{value}");
            let mut appended = Vec::new();
            encode_into(value, &mut appended);
            assert_eq!(appended, encoded, "{value}");
        }
    }

    #[test]
    fn accepts_non_canonical_padding() {
        // Redundant leading 0x80 groups decode to the same value; SQLite's
        // reader accepts them too.
        assert_eq!(read(&[0x80, 0x00]).unwrap(), (0, 2));
        assert_eq!(read(&[0x80, 0x81, 0x00]).unwrap(), (128, 3));
        assert_eq!(read(&[0x80, 0x80, 0x01]).unwrap(), (1, 3));
    }

    #[test]
    fn truncated_nine_byte_varint_errors_at_every_prefix() {
        let encoded = encode(u64::MAX);
        assert_eq!(encoded.len(), 9);
        for len in 0..encoded.len() {
            assert!(
                matches!(read(&encoded[..len]), Err(Error::InvalidDatabase(_))),
                "prefix of length {len} was accepted"
            );
        }
    }

    #[test]
    fn read_stops_at_the_first_terminal_byte() {
        let mut buf = encode(300);
        let consumed = buf.len();
        buf.extend_from_slice(&[0xff, 0xff, 0xff]);
        assert_eq!(read(&buf).unwrap(), (300, consumed));
    }

    #[test]
    fn concatenated_varints_decode_in_sequence() {
        let values = [0, 127, 128, u64::MAX, (1 << 56) - 1, 1 << 56, 42];
        let mut buf = Vec::new();
        for value in values {
            encode_into(value, &mut buf);
        }
        let mut offset = 0;
        for value in values {
            let (decoded, len) = read(&buf[offset..]).unwrap();
            assert_eq!(decoded, value);
            offset += len;
        }
        assert_eq!(offset, buf.len());
    }
}
