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

/// What Keccak does to a lane, so that one text of the permutation serves
/// one state and four states side by side.
trait Lane:
    Copy
    + std::ops::BitXor<Output = Self>
    + std::ops::BitAnd<Output = Self>
    + std::ops::Not<Output = Self>
{
    /// The lane turned left by `n` bits, `0 < n < 64`.
    fn turn(self, n: u32) -> Self;
    /// The lane with a round's constant mixed in.
    fn iota(self, round: u64) -> Self;
}

impl Lane for u64 {
    #[inline(always)]
    fn turn(self, n: u32) -> Self {
        self.rotate_left(n)
    }
    #[inline(always)]
    fn iota(self, round: u64) -> Self {
        self ^ round
    }
}

/// Keccak-f\[1600\]: the permutation under every function here. The 25 lanes
/// are kept in variables and every step is written out, which is about
/// half the instructions of loops over an array.
#[inline(always)]
fn keccak<L: Lane>(a: &mut [L; 25]) {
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
        let d0 = c4 ^ c1.turn(1);
        let d1 = c0 ^ c2.turn(1);
        let d2 = c1 ^ c3.turn(1);
        let d3 = c2 ^ c4.turn(1);
        let d4 = c3 ^ c0.turn(1);
        // Rho and pi: each lane turned and moved; then chi, a row at a
        // time; iota on the first lane.
        let b0 = a0 ^ d0;
        let b1 = (a6 ^ d1).turn(44);
        let b2 = (a12 ^ d2).turn(43);
        let b3 = (a18 ^ d3).turn(21);
        let b4 = (a24 ^ d4).turn(14);
        let n0 = b0 ^ (!b1 & b2);
        let n1 = b1 ^ (!b2 & b3);
        let n2 = b2 ^ (!b3 & b4);
        let n3 = b3 ^ (!b4 & b0);
        let n4 = b4 ^ (!b0 & b1);
        let b0 = (a3 ^ d3).turn(28);
        let b1 = (a9 ^ d4).turn(20);
        let b2 = (a10 ^ d0).turn(3);
        let b3 = (a16 ^ d1).turn(45);
        let b4 = (a22 ^ d2).turn(61);
        let n5 = b0 ^ (!b1 & b2);
        let n6 = b1 ^ (!b2 & b3);
        let n7 = b2 ^ (!b3 & b4);
        let n8 = b3 ^ (!b4 & b0);
        let n9 = b4 ^ (!b0 & b1);
        let b0 = (a1 ^ d1).turn(1);
        let b1 = (a7 ^ d2).turn(6);
        let b2 = (a13 ^ d3).turn(25);
        let b3 = (a19 ^ d4).turn(8);
        let b4 = (a20 ^ d0).turn(18);
        let n10 = b0 ^ (!b1 & b2);
        let n11 = b1 ^ (!b2 & b3);
        let n12 = b2 ^ (!b3 & b4);
        let n13 = b3 ^ (!b4 & b0);
        let n14 = b4 ^ (!b0 & b1);
        let b0 = (a4 ^ d4).turn(27);
        let b1 = (a5 ^ d0).turn(36);
        let b2 = (a11 ^ d1).turn(10);
        let b3 = (a17 ^ d2).turn(15);
        let b4 = (a23 ^ d3).turn(56);
        let n15 = b0 ^ (!b1 & b2);
        let n16 = b1 ^ (!b2 & b3);
        let n17 = b2 ^ (!b3 & b4);
        let n18 = b3 ^ (!b4 & b0);
        let n19 = b4 ^ (!b0 & b1);
        let b0 = (a2 ^ d2).turn(62);
        let b1 = (a8 ^ d3).turn(55);
        let b2 = (a14 ^ d4).turn(39);
        let b3 = (a15 ^ d0).turn(41);
        let b4 = (a21 ^ d1).turn(2);
        let n20 = b0 ^ (!b1 & b2);
        let n21 = b1 ^ (!b2 & b3);
        let n22 = b2 ^ (!b3 & b4);
        let n23 = b3 ^ (!b4 & b0);
        let n24 = b4 ^ (!b0 & b1);
        a0 = n0.iota(round);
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

wide! {
/// Keccak-f\[1600\] on one state.
fn permute(a: &mut [u64; 25]) {
    keccak(a)
}
}

/// Keccak on four states at once, in the 256-bit registers of AVX2: the
/// text of [`keccak`] with a lane that is the same lane of four states.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_loadu_si256, _mm256_or_si256, _mm256_set1_epi64x,
        _mm256_sll_epi64, _mm256_srl_epi64, _mm256_storeu_si256, _mm256_xor_si256,
        _mm_cvtsi32_si128,
    };

    use super::Lane;

    /// The same lane of four states.
    ///
    /// One exists only where the processor has AVX2: [`permute4`], which
    /// needs it, is the one place that makes a `Y4` from anything but
    /// another `Y4`. That is what lets the operations below use AVX2.
    #[derive(Clone, Copy)]
    struct Y4(__m256i);

    impl std::ops::BitXor for Y4 {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, other: Self) -> Self {
            // SAFETY: there is a `Y4`, so the processor has AVX2.
            Y4(unsafe { _mm256_xor_si256(self.0, other.0) })
        }
    }

    impl std::ops::BitAnd for Y4 {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, other: Self) -> Self {
            // SAFETY: there is a `Y4`, so the processor has AVX2.
            Y4(unsafe { _mm256_and_si256(self.0, other.0) })
        }
    }

    impl std::ops::Not for Y4 {
        type Output = Self;
        #[inline(always)]
        fn not(self) -> Self {
            // SAFETY: there is a `Y4`, so the processor has AVX2.
            Y4(unsafe { _mm256_xor_si256(self.0, _mm256_set1_epi64x(-1)) })
        }
    }

    impl Lane for Y4 {
        #[inline(always)]
        fn turn(self, n: u32) -> Self {
            // SAFETY: there is a `Y4`, so the processor has AVX2 (and the
            // SSE2 the counts are made with, as every x86-64 processor).
            unsafe {
                let left = _mm256_sll_epi64(self.0, _mm_cvtsi32_si128(n as i32));
                let right = _mm256_srl_epi64(self.0, _mm_cvtsi32_si128(64 - n as i32));
                Y4(_mm256_or_si256(left, right))
            }
        }
        #[inline(always)]
        fn iota(self, round: u64) -> Self {
            // SAFETY: there is a `Y4`, so the processor has AVX2.
            Y4(unsafe { _mm256_xor_si256(self.0, _mm256_set1_epi64x(round as i64)) })
        }
    }

    /// Keccak-f\[1600\] on four states: `a[lane][state]`.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn permute4(a: &mut [[u64; 4]; 25]) {
        load_permute_store(a)
    }

    /// The body of [`permute4`] and [`permute4_avx512`], compiled for
    /// what each of them is compiled for.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[inline(always)]
    unsafe fn load_permute_store(a: &mut [[u64; 4]; 25]) {
        // The first and only `Y4`s made from something else: the caller
        // answers for AVX2.
        let mut lanes = [Y4(_mm256_set1_epi64x(0)); 25];
        for (lane, from) in lanes.iter_mut().zip(a.iter()) {
            // SAFETY: a lane of `a` is four `u64`: the 32 bytes read
            // here, from wherever they lie.
            *lane = Y4(unsafe { _mm256_loadu_si256(from.as_ptr().cast()) });
        }
        super::keccak(&mut lanes);
        for (lane, out) in lanes.iter().zip(a.iter_mut()) {
            // SAFETY: as above, the 32 bytes of a lane written.
            unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), lane.0) };
        }
    }

    /// [`permute4`] compiled for AVX-512VL as well, still on 256-bit
    /// registers: the compiler joins the operations of [`super::keccak`]
    /// into its three-input logic and turn instructions, and has 32
    /// registers for the 25 lanes instead of 16.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2, AVX-512F and AVX-512VL.
    #[cfg(giong_avx512)]
    #[target_feature(enable = "avx2,avx512f,avx512vl")]
    pub(super) unsafe fn permute4_avx512(a: &mut [[u64; 4]; 25]) {
        load_permute_store(a)
    }
}

/// Keccak-f\[1600\] on four states at once: `a[lane][state]`. With AVX2
/// the four take the time of two; without, they are permuted in turn.
fn permute4(a: &mut [[u64; 4]; 25]) {
    #[cfg(all(target_arch = "x86_64", giong_avx512))]
    if super::has_avx512() {
        // SAFETY: the processor has AVX2, AVX-512F and AVX-512VL:
        // `has_avx512` asked it.
        unsafe { avx2::permute4_avx512(a) };
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        unsafe { avx2::permute4(a) };
        return;
    }
    for state in 0..4 {
        let mut one: [u64; 25] = std::array::from_fn(|lane| a[lane][state]);
        permute(&mut one);
        for (lane, one) in a.iter_mut().zip(&one) {
            lane[state] = *one;
        }
        super::wipe(&mut one);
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

/// Four SHAKE sponges side by side, each over one block of input at most:
/// what ML-KEM samples its matrix and its noise from. One permutation
/// serves the four.
pub(crate) struct Sponge4 {
    state: [[u64; 4]; 25],
    rate: usize,
}

impl Sponge4 {
    /// SHAKE128 (`rate` 168) or SHAKE256 (136) of `shared` (32 or 64
    /// bytes) followed by each of the `tails`, ready for `read`.
    fn shake(rate: usize, shared: &[u8], tails: [&[u8]; 4]) -> Self {
        debug_assert!(shared.len() % 8 == 0 && shared.len() + 8 < rate);
        let mut state = [[0u64; 4]; 25];
        for (lane, bytes) in state.iter_mut().zip(shared.chunks_exact(8)) {
            *lane = [u64::from_le_bytes(bytes.try_into().expect("8 bytes")); 4];
        }
        for (k, tail) in tails.iter().enumerate() {
            // A tail is a byte or two: it and the byte that ends the
            // input share the lane after `shared`.
            debug_assert!(tail.len() < 8);
            let mut last = u64::from(SHAKE) << (8 * tail.len());
            for (i, byte) in tail.iter().enumerate() {
                last |= u64::from(*byte) << (8 * i);
            }
            state[shared.len() / 8][k] = last;
            state[rate / 8 - 1][k] ^= 0x80 << 56;
        }
        permute4(&mut state);
        Self { state, rate }
    }

    /// The first `B` bytes of the block of output each sponge is at: a
    /// number of lanes, and no more than a block.
    pub(crate) fn read<const B: usize>(&self, out: &mut [[u8; B]; 4]) {
        debug_assert!(B % 8 == 0 && B <= self.rate);
        for (k, out) in out.iter_mut().enumerate() {
            for (bytes, lane) in out.chunks_exact_mut(8).zip(&self.state) {
                bytes.copy_from_slice(&lane[k].to_le_bytes());
            }
        }
    }

    /// Moves every sponge to its next block.
    pub(crate) fn next(&mut self) {
        permute4(&mut self.state);
    }
}

impl Drop for Sponge4 {
    fn drop(&mut self) {
        for lane in &mut self.state {
            super::wipe(lane);
        }
    }
}

/// Four SHAKE128 sponges, each over `shared` and one of the `tails`.
pub(crate) fn shake128x4(shared: &[u8; 32], tails: [&[u8]; 4]) -> Sponge4 {
    Sponge4::shake(SHAKE128_RATE, shared, tails)
}

/// Four SHAKE256 sponges, each over `shared` (32 or 64 bytes: a seed of
/// ML-KEM or ML-DSA) and one of the `tails`.
pub(crate) fn shake256x4(shared: &[u8], tails: [&[u8]; 4]) -> Sponge4 {
    Sponge4::shake(SHAKE256_RATE, shared, tails)
}

/// SHAKE128 of the parts, to squeeze as much as is needed.
pub(crate) fn shake128(parts: &[&[u8]]) -> Sponge {
    Sponge::of(SHAKE128_RATE, SHAKE, parts)
}

/// SHAKE256 of the parts, to squeeze as much as is needed: what ML-DSA
/// draws its challenge from.
pub(crate) fn shake256_reader(parts: &[&[u8]]) -> Sponge {
    Sponge::of(SHAKE256_RATE, SHAKE, parts)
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

    /// Four different states, every bit of them in use.
    fn states() -> [[u64; 4]; 25] {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        std::array::from_fn(|_| {
            std::array::from_fn(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            })
        })
    }

    #[test]
    fn four_states_at_once_are_each_permuted_as_alone() {
        fn check() {
            let mut four = states();
            for round in 0..3 {
                let mut alone: [[u64; 25]; 4] =
                    std::array::from_fn(|state| std::array::from_fn(|lane| four[lane][state]));
                permute4(&mut four);
                for (state, alone) in alone.iter_mut().enumerate() {
                    permute(alone);
                    for (lane, expected) in alone.iter().enumerate() {
                        assert_eq!(four[lane][state], *expected, "{round} {state} {lane}");
                    }
                }
            }
        }
        check();
        super::super::portable(check);
        // And the two codes agree with each other.
        let mut wide = states();
        permute4(&mut wide);
        let mut any = states();
        super::super::portable(|| permute4(&mut any));
        assert_eq!(wide, any);
        // The AVX2 code alone too, where AVX-512 would be taken instead.
        #[cfg(target_arch = "x86_64")]
        if super::super::has_wide() {
            let mut avx2 = states();
            // SAFETY: the processor has AVX2: `has_wide` asked it.
            unsafe { avx2::permute4(&mut avx2) };
            assert_eq!(avx2, any);
        }
    }

    #[test]
    fn four_sponges_give_what_each_gives_alone() {
        fn check() {
            let shared: [u8; 32] = std::array::from_fn(|i| (i * 11 + 5) as u8);
            // Tails of two bytes, as the matrix has, over five blocks.
            let tails = [[0u8, 0], [2, 1], [0xff, 0x80], [7, 0x1f]];
            let mut four = shake128x4(&shared, [&tails[0], &tails[1], &tails[2], &tails[3]]);
            let mut alone = tails.map(|tail| shake128(&[&shared[..], &tail[..]]));
            for block in 0..5 {
                let mut blocks = [[0u8; SHAKE128_RATE]; 4];
                four.read(&mut blocks);
                for (got, alone) in blocks.iter().zip(&mut alone) {
                    let mut expected = [0u8; SHAKE128_RATE];
                    alone.squeeze(&mut expected);
                    assert_eq!(got, &expected, "block {block}");
                }
                four.next();
            }
            // Tails of one byte, as the noise has, and less than a block.
            let tails = [[0u8], [1], [0x80], [0xff]];
            let four = shake256x4(&shared, [&tails[0], &tails[1], &tails[2], &tails[3]]);
            let mut blocks = [[0u8; 128]; 4];
            four.read(&mut blocks);
            for (got, tail) in blocks.iter().zip(&tails) {
                assert_eq!(got, &shake256::<128>(&[&shared[..], &tail[..]]));
            }
        }
        check();
        super::super::portable(check);
    }
}
