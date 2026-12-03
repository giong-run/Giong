//! SHA-3 and SHAKE (FIPS 202): as much of them as ML-KEM needs, since *ring*
//! has neither.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

/// The round constants of Keccak-f\[1600\] (FIPS 202, section 3.2.5).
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

/// Keccak-f\[1600\]: the permutation under every function here. The 25 lanes
/// are kept in variables and every step is written out, which is about
/// half the instructions of loops over an array.
fn permute(a: &mut [u64; 25]) {
    let (mut a0, mut a1, mut a2, mut a3, mut a4) = (a[0], a[1], a[2], a[3], a[4]);
    let (mut a5, mut a6, mut a7, mut a8, mut a9) = (a[5], a[6], a[7], a[8], a[9]);
    let (mut a10, mut a11, mut a12, mut a13, mut a14) = (a[10], a[11], a[12], a[13], a[14]);
    let (mut a15, mut a16, mut a17, mut a18, mut a19) = (a[15], a[16], a[17], a[18], a[19]);
    let (mut a20, mut a21, mut a22, mut a23, mut a24) = (a[20], a[21], a[22], a[23], a[24]);
    for round in ROUND {
        // Theta: the parity of each column, mixed into its neighbours.
        let c0 = a0 ^ a5 ^ a10 ^ a15 ^ a20;
        let c1 = a1 ^ a6 ^ a11 ^ a16 ^ a21;
        let c2 = a2 ^ a7 ^ a12 ^ a17 ^ a22;
        let c3 = a3 ^ a8 ^ a13 ^ a18 ^ a23;
        let c4 = a4 ^ a9 ^ a14 ^ a19 ^ a24;
        let d0 = c4 ^ c1.rotate_left(1);
        let d1 = c0 ^ c2.rotate_left(1);
        let d2 = c1 ^ c3.rotate_left(1);
        let d3 = c2 ^ c4.rotate_left(1);
        let d4 = c3 ^ c0.rotate_left(1);
        // Rho and pi: each lane turned and moved; then chi, a row at a
        // time; iota on the first lane.
        let b0 = a0 ^ d0;
        let b1 = (a6 ^ d1).rotate_left(44);
        let b2 = (a12 ^ d2).rotate_left(43);
        let b3 = (a18 ^ d3).rotate_left(21);
        let b4 = (a24 ^ d4).rotate_left(14);
        let n0 = b0 ^ (!b1 & b2);
        let n1 = b1 ^ (!b2 & b3);
        let n2 = b2 ^ (!b3 & b4);
        let n3 = b3 ^ (!b4 & b0);
        let n4 = b4 ^ (!b0 & b1);
        let b0 = (a3 ^ d3).rotate_left(28);
        let b1 = (a9 ^ d4).rotate_left(20);
        let b2 = (a10 ^ d0).rotate_left(3);
        let b3 = (a16 ^ d1).rotate_left(45);
        let b4 = (a22 ^ d2).rotate_left(61);
        let n5 = b0 ^ (!b1 & b2);
        let n6 = b1 ^ (!b2 & b3);
        let n7 = b2 ^ (!b3 & b4);
        let n8 = b3 ^ (!b4 & b0);
        let n9 = b4 ^ (!b0 & b1);
        let b0 = (a1 ^ d1).rotate_left(1);
        let b1 = (a7 ^ d2).rotate_left(6);
        let b2 = (a13 ^ d3).rotate_left(25);
        let b3 = (a19 ^ d4).rotate_left(8);
        let b4 = (a20 ^ d0).rotate_left(18);
        let n10 = b0 ^ (!b1 & b2);
        let n11 = b1 ^ (!b2 & b3);
        let n12 = b2 ^ (!b3 & b4);
        let n13 = b3 ^ (!b4 & b0);
        let n14 = b4 ^ (!b0 & b1);
        let b0 = (a4 ^ d4).rotate_left(27);
        let b1 = (a5 ^ d0).rotate_left(36);
        let b2 = (a11 ^ d1).rotate_left(10);
        let b3 = (a17 ^ d2).rotate_left(15);
        let b4 = (a23 ^ d3).rotate_left(56);
        let n15 = b0 ^ (!b1 & b2);
        let n16 = b1 ^ (!b2 & b3);
        let n17 = b2 ^ (!b3 & b4);
        let n18 = b3 ^ (!b4 & b0);
        let n19 = b4 ^ (!b0 & b1);
        let b0 = (a2 ^ d2).rotate_left(62);
        let b1 = (a8 ^ d3).rotate_left(55);
        let b2 = (a14 ^ d4).rotate_left(39);
        let b3 = (a15 ^ d0).rotate_left(41);
        let b4 = (a21 ^ d1).rotate_left(2);
        let n20 = b0 ^ (!b1 & b2);
        let n21 = b1 ^ (!b2 & b3);
        let n22 = b2 ^ (!b3 & b4);
        let n23 = b3 ^ (!b4 & b0);
        let n24 = b4 ^ (!b0 & b1);
        a0 = n0 ^ round;
        a1 = n1;
        a2 = n2;
        a3 = n3;
        a4 = n4;
        a5 = n5;
        a6 = n6;
        a7 = n7;
        a8 = n8;
        a9 = n9;
        a10 = n10;
        a11 = n11;
        a12 = n12;
        a13 = n13;
        a14 = n14;
        a15 = n15;
        a16 = n16;
        a17 = n17;
        a18 = n18;
        a19 = n19;
        a20 = n20;
        a21 = n21;
        a22 = n22;
        a23 = n23;
        a24 = n24;
    }
    *a = [
        a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11, a12, a13, a14, a15, a16, a17, a18, a19,
        a20, a21, a22, a23, a24,
    ];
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

    fn absorb(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.at % 8 == 0 && data.len() >= 8 && self.rate - self.at >= 8 {
                // A whole lane at once.
                let (lane, rest) = data.split_at(8);
                self.state[self.at / 8] ^= u64::from_le_bytes(lane.try_into().expect("8 bytes"));
                self.at += 8;
                data = rest;
            } else {
                self.state[self.at / 8] ^= u64::from(data[0]) << (8 * (self.at % 8));
                self.at += 1;
                data = &data[1..];
            }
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
    pub(crate) fn squeeze(&mut self, mut out: &mut [u8]) {
        while !out.is_empty() {
            if self.at == self.rate {
                permute(&mut self.state);
                self.at = 0;
            }
            if self.at % 8 == 0 && out.len() >= 8 && self.rate - self.at >= 8 {
                // A whole lane at once.
                let (lane, rest) = out.split_at_mut(8);
                lane.copy_from_slice(&self.state[self.at / 8].to_le_bytes());
                self.at += 8;
                out = rest;
            } else {
                out[0] = (self.state[self.at / 8] >> (8 * (self.at % 8))) as u8;
                self.at += 1;
                out = &mut out[1..];
            }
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
