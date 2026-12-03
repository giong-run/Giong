//! SHA-3 and SHAKE (FIPS 202): as much of them as ML-KEM needs, since *ring*
//! has neither.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

/// The round constants of Keccak-f[1600] (FIPS 202, section 3.2.5).
const ROUND: [u64; 24] = [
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

/// How far each lane turns in the rho step, in the order the pi step visits
/// the lanes.
const TURN: [u32; 24] = [
    1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
];

/// Where the pi step moves each lane.
const MOVE: [usize; 24] = [
    10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
];

/// Keccak-f[1600]: the permutation under every function here.
fn permute(a: &mut [u64; 25]) {
    for round in ROUND {
        // Theta.
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        // Rho and pi.
        let mut carried = a[1];
        for i in 0..24 {
            let to = MOVE[i];
            let next = a[to];
            a[to] = carried.rotate_left(TURN[i]);
            carried = next;
        }
        // Chi.
        for y in 0..5 {
            let row = [
                a[5 * y],
                a[5 * y + 1],
                a[5 * y + 2],
                a[5 * y + 3],
                a[5 * y + 4],
            ];
            for x in 0..5 {
                a[5 * y + x] = row[x] ^ (!row[(x + 1) % 5] & row[(x + 2) % 5]);
            }
        }
        // Iota.
        a[0] ^= round;
    }
}

/// The bytes of a block for SHAKE128.
pub(crate) const SHAKE128_RATE: usize = 168;
const SHAKE256_RATE: usize = 136;
const SHA3_256_RATE: usize = 136;
const SHA3_512_RATE: usize = 72;

/// What ends the input of the SHA-3 hashes, and of the SHAKE functions.
const SHA3: u8 = 0x06;
const SHAKE: u8 = 0x1f;

/// A sponge: input is absorbed, then output is squeezed. Its state may hold
/// a secret, so it is wiped when dropped.
pub(crate) struct Sponge {
    state: [u64; 25],
    rate: usize,
    at: usize,
}

impl Sponge {
    fn new(rate: usize) -> Self {
        Self {
            state: [0; 25],
            rate,
            at: 0,
        }
    }

    fn absorb(&mut self, data: &[u8]) {
        for &byte in data {
            self.state[self.at / 8] ^= u64::from(byte) << (8 * (self.at % 8));
            self.at += 1;
            if self.at == self.rate {
                permute(&mut self.state);
                self.at = 0;
            }
        }
    }

    /// Ends the input: nothing is absorbed after this.
    fn finish(&mut self, suffix: u8) {
        self.state[self.at / 8] ^= u64::from(suffix) << (8 * (self.at % 8));
        let last = self.rate - 1;
        self.state[last / 8] ^= 0x80 << (8 * (last % 8));
        permute(&mut self.state);
        self.at = 0;
    }

    /// The next bytes of the output.
    pub(crate) fn squeeze(&mut self, out: &mut [u8]) {
        for byte in out {
            if self.at == self.rate {
                permute(&mut self.state);
                self.at = 0;
            }
            *byte = (self.state[self.at / 8] >> (8 * (self.at % 8))) as u8;
            self.at += 1;
        }
    }

    fn of(rate: usize, suffix: u8, parts: &[&[u8]]) -> Self {
        let mut sponge = Self::new(rate);
        for part in parts {
            sponge.absorb(part);
        }
        sponge.finish(suffix);
        sponge
    }
}

impl Drop for Sponge {
    fn drop(&mut self) {
        super::wipe(&mut self.state);
    }
}

/// SHA3-256 of the parts, one after the other.
pub(crate) fn sha3_256(parts: &[&[u8]]) -> [u8; 32] {
    let mut out = [0; 32];
    Sponge::of(SHA3_256_RATE, SHA3, parts).squeeze(&mut out);
    out
}

/// SHA3-512 of the parts, one after the other.
pub(crate) fn sha3_512(parts: &[&[u8]]) -> [u8; 64] {
    let mut out = [0; 64];
    Sponge::of(SHA3_512_RATE, SHA3, parts).squeeze(&mut out);
    out
}

/// The first `N` bytes of SHAKE256 of the parts.
pub(crate) fn shake256<const N: usize>(parts: &[&[u8]]) -> [u8; N] {
    let mut out = [0; N];
    Sponge::of(SHAKE256_RATE, SHAKE, parts).squeeze(&mut out);
    out
}

/// SHAKE128 of the parts, to squeeze as much as is needed.
pub(crate) fn shake128(parts: &[&[u8]]) -> Sponge {
    Sponge::of(SHAKE128_RATE, SHAKE, parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The published values for the empty message and for "abc" (NIST's
    /// examples for FIPS 202).
    #[test]
    fn the_hashes_match_the_published_examples() {
        assert_eq!(
            hex(&sha3_256(&[])),
            "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a"
        );
        assert_eq!(
            hex(&sha3_256(&[b"abc"])),
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        assert_eq!(
            hex(&sha3_512(&[])),
            "a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a6\
             15b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26"
        );
        assert_eq!(
            hex(&sha3_512(&[b"abc"])),
            "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e\
             10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"
        );
        assert_eq!(
            hex(&shake256::<32>(&[])),
            "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f"
        );
        let mut out = [0; 32];
        shake128(&[]).squeeze(&mut out);
        assert_eq!(
            hex(&out),
            "7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef26"
        );
    }

    /// Input and output in pieces, across block boundaries, give what one
    /// piece gives.
    #[test]
    fn pieces_give_what_the_whole_gives() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let whole = sha3_256(&[&data]);
        for cut in [0, 1, 71, 72, 135, 136, 137, 168, 500, 999, 1000] {
            let (a, b) = data.split_at(cut);
            assert_eq!(sha3_256(&[a, b]), whole, "cut at {cut}");
            assert_eq!(
                sha3_512(&[a, b]),
                sha3_512(&[&data]),
                "SHA3-512 cut at {cut}"
            );
        }
        let mut long = [0; 500];
        shake128(&[&data]).squeeze(&mut long);
        let mut pieces = shake128(&[&data]);
        let mut joined = Vec::new();
        for len in [1, 167, 168, 1, 163] {
            let mut piece = vec![0; len];
            pieces.squeeze(&mut piece);
            joined.extend(piece);
        }
        assert_eq!(joined, long);
        assert_eq!(shake256::<200>(&[&data])[..32], shake256::<32>(&[&data]));
    }
}
