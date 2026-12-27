//! A dependency-free SHA-3 (FIPS 202) implementation for `.sha3sum`.
//!
//! The reference shell hashes database content through the `sha3_query()`
//! SQL function; this module provides the same hash primitive so the CLI can
//! reproduce those digests without loading an extension.

/// The Keccak-f[1600] round constants.
const ROUND_CONSTANTS: [u64; 24] = [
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

/// Rotation offsets, indexed `[x][y]` like the FIPS 202 lane coordinates.
const ROTATION: [[u32; 5]; 5] = [
    [0, 36, 3, 41, 18],
    [1, 44, 10, 45, 2],
    [62, 6, 43, 15, 61],
    [28, 55, 25, 21, 56],
    [27, 20, 39, 8, 14],
];

/// A SHA-3 hash in progress.
pub struct Sha3 {
    /// The 5x5 lane state, indexed `[x + 5*y]`.
    lanes: [u64; 25],
    /// Bytes absorbed per permutation (the rate).
    rate: usize,
    /// Bytes absorbed into the current block.
    loaded: usize,
    /// Digest size in bytes.
    digest: usize,
}

impl Sha3 {
    /// Starts a hash with a 224, 256, 384 or 512 bit digest.
    ///
    /// Non-standard sizes follow the oracle's `sha3_agg()` rule: anything that
    /// is not 224, 384 or 512 is treated as 256.
    pub fn new(bits: usize) -> Self {
        let bits = match bits {
            224 | 384 | 512 => bits,
            _ => 256,
        };
        let rate = (1600 - 2 * bits) / 8;
        Self {
            lanes: [0; 25],
            rate,
            loaded: 0,
            digest: bits / 8,
        }
    }

    /// Absorbs `data`.
    pub fn update(&mut self, data: &[u8]) {
        for &byte in data {
            self.lanes[self.loaded / 8] ^= u64::from(byte) << (8 * (self.loaded % 8));
            self.loaded += 1;
            if self.loaded == self.rate {
                keccak_f1600(&mut self.lanes);
                self.loaded = 0;
            }
        }
    }

    /// Pads, permutes and returns the digest.
    pub fn finalize(mut self) -> Vec<u8> {
        // SHA-3 domain separation: 0x06, zero fill, then 0x80 in the last
        // byte of the block (0x86 when only one byte is left).
        let mut padding = vec![0u8; self.rate - self.loaded];
        padding[0] = 0x06;
        if let Some(last) = padding.last_mut() {
            *last |= 0x80;
        }
        self.update(&padding);
        let mut out = Vec::with_capacity(self.digest);
        loop {
            for index in 0..self.rate / 8 {
                let bytes = self.lanes[index].to_le_bytes();
                let take = (self.digest - out.len()).min(8);
                out.extend_from_slice(&bytes[..take]);
                if out.len() == self.digest {
                    return out;
                }
            }
            keccak_f1600(&mut self.lanes);
        }
    }
}

/// Hashes `data` with `bits`-bit SHA-3.
#[cfg(test)]
pub fn digest(bits: usize, data: &[u8]) -> Vec<u8> {
    let mut hash = Sha3::new(bits);
    hash.update(data);
    hash.finalize()
}

/// The Keccak-f[1600] permutation.
fn keccak_f1600(lanes: &mut [u64; 25]) {
    for &round_constant in &ROUND_CONSTANTS {
        // Theta: mix each column's parity into every lane.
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
        // Rho and pi: rotate each lane, then move it to its new position.
        let mut moved = [0u64; 25];
        for x in 0..5 {
            for y in 0..5 {
                moved[y + 5 * ((2 * x + 3 * y) % 5)] = lanes[x + 5 * y].rotate_left(ROTATION[x][y]);
            }
        }
        // Chi: the non-linear row mixing.
        for y in 0..5 {
            for x in 0..5 {
                lanes[x + 5 * y] =
                    moved[x + 5 * y] ^ (!moved[(x + 1) % 5 + 5 * y] & moved[(x + 2) % 5 + 5 * y]);
            }
        }
        // Iota.
        lanes[0] ^= round_constant;
    }
}

#[cfg(test)]
mod tests {
    use super::digest;

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    #[test]
    fn known_vectors() {
        assert_eq!(
            hex(&digest(224, b"")),
            "6b4e03423667dbb73b6e15454f0eb1abd4597f9a1b078e3f5b5a6bc7"
        );
        assert_eq!(
            hex(&digest(256, b"abc")),
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        assert_eq!(
            hex(&digest(384, b"abc")),
            "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b2\
             98d88cea927ac7f539f1edf228376d25"
        );
        assert_eq!(
            hex(&digest(512, b"abc")),
            "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e\
             10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"
        );
    }

    #[test]
    fn multi_block_input() {
        // 200 bytes crosses the 144-byte SHA3-224 rate more than once.
        let data = vec![0xab; 200];
        assert_eq!(
            hex(&digest(224, &data)),
            "99416af48b2c5c00fee356c07143f88f7ad070f0fd1c1db17b4769aa"
        );
        let once = digest(224, &data);
        let mut hash = super::Sha3::new(224);
        for chunk in data.chunks(7) {
            hash.update(chunk);
        }
        assert_eq!(once, hash.finalize());
    }

    #[test]
    fn padding_at_block_boundary() {
        // 143 bytes leaves exactly one byte in the SHA3-224 block, so the
        // padding is the single byte 0x86.
        assert_eq!(
            hex(&digest(224, &[0x5a; 143])),
            "d6efde0b9838de47835bd6e3f96e67d67c9adb85533e62446f779878"
        );
        assert_eq!(
            hex(&digest(224, b"abc")),
            "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf"
        );
    }
}
