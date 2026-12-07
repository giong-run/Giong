//! ML-DSA key generation and signing (FIPS 204), for ML-DSA-44, ML-DSA-65
//! and ML-DSA-87: what a server needs to present a certificate with a
//! post-quantum key of its own, since *ring* has none. Verification, and
//! the arithmetic both share, are in [`mldsa`](super::mldsa).
//!
//! Unlike verification, this code holds secrets: the seed, the private
//! vectors s1 and s2, t0, the key K and the per-signature randomness. It
//! never branches on them and never uses one to choose a memory address;
//! `src/pq/ct.rs` checks that, as compiled, under Valgrind. Four things are
//! made public on purpose, each with [`public`] or [`decided`] where it
//! happens, as BoringSSL's ML-DSA does:
//!
//! - whether a half-byte of the stream ExpandS samples s1 and s2 from is
//!   rejected: the bytes of a SHAKE256 stream are independent of each other
//!   and of the seed, so which ones are thrown away says nothing about the
//!   ones kept;
//! - the commitment hash c̃ of every attempt, rejected ones included:
//!   SampleInBall's Fisher–Yates shuffle cannot hide where the challenge's
//!   nonzero coefficients go, and ML-DSA's security does not rest on it
//!   (BoringSSL makes the same choice);
//! - whether an attempt is rejected, as one bit that does not say which
//!   bound failed or at which coefficient (Dilithium's specification,
//!   round 3, section 5.5: the next attempt is independent of this one);
//! - the signature itself, once accepted, and the public key.
//!
//! Signing is hedged, as FIPS 204 recommends: 32 fresh random bytes go
//! into each signature with the private key and the message, so a fault
//! or a weak random number generator alone does not expose the key.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

use std::ops::Deref;

use super::ct::public;
use super::mldsa::{
    add_product, challenge, expand_matrix, inverse_ntt, ntt, pack, reduce32, unpack, Params, Poly,
    D, MAX_K, MAX_L, N, Q, ZERO,
};
use super::sha3::{shake256, shake256_reader, shake256x4};
use super::wipe;

/// The bytes of a SHAKE256 block: what ExpandS and ExpandMask squeeze.
const SHAKE256_RATE: usize = 136;
/// The blocks ExpandMask takes for one polynomial: 640 bytes at most.
const MASK_BLOCKS: usize = 5;

/// Bytes that hold a secret, wiped when dropped: a private key in its
/// expanded form.
pub(crate) struct SecretBytes(Vec<u8>);

impl Deref for SecretBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// `flag`, computed from secrets, made public: the program may decide on
/// it. See the top of this file for the four places this is allowed.
#[inline(always)]
fn decided(flag: bool) -> bool {
    public(&flag);
    // SAFETY: a valid, aligned reference to a local. Read through memory,
    // so the value the check marked public is the one decided on.
    unsafe { std::ptr::read_volatile(&flag) }
}

/// A number from 0 to q − 1 congruent to `a`, for `a` below 2³¹ − 2²² in
/// absolute value.
#[inline(always)]
fn freeze(a: i32) -> i32 {
    let a = reduce32(a);
    a + ((a >> 31) & Q)
}

/// The number congruent to `a` between −(q − 1)/2 and (q − 1)/2.
#[inline(always)]
fn centered(a: i32) -> i32 {
    let a = freeze(a);
    a - ((((Q - 1) / 2) - a) >> 31 & Q)
}

/// All ones when `x` is `bound` or more in absolute value, else zero.
#[inline(always)]
fn exceeds(x: i32, bound: i32) -> i32 {
    let sign = x >> 31;
    let abs = (x ^ sign) - sign;
    (bound - 1 - abs) >> 31
}

/// (r1, r0) with r = r1·2γ₂ + r0, −γ₂ < r0 ≤ γ₂, for r from 0 to q − 1
/// (Decompose, FIPS 204, algorithm 36): the one r1 that would be
/// (q − 1)/2γ₂ is 0, with r0 one less. Multiplications and shifts rather
/// than a division, as in `mldsa::use_hints`; the test below checks it
/// against the division for every r.
#[inline(always)]
fn decompose(r: i32, narrow: bool) -> (i32, i32) {
    let gamma2 = if narrow { (Q - 1) / 88 } else { (Q - 1) / 32 };
    let mut r1 = (r + 127) >> 7;
    if narrow {
        r1 = (r1 * 11_275 + (1 << 23)) >> 24;
        r1 ^= ((43 - r1) >> 31) & r1;
    } else {
        r1 = ((r1 * 1025 + (1 << 21)) >> 22) & 15;
    }
    let mut r0 = r - r1 * 2 * gamma2;
    r0 -= (((Q - 1) / 2 - r0) >> 31) & Q;
    (r1, r0)
}

/// The coefficients, `BITS` bits each and not negative, eight to `BITS`
/// bytes, the first in the low bits (BitPack, FIPS 204, algorithm 17):
/// for the 3, 4 and 13 bits of a private key.
#[inline(always)]
fn pack8<const BITS: usize>(f: &Poly, out: &mut [u8]) {
    debug_assert_eq!(out.len(), 32 * BITS);
    for (eight, out) in f.chunks_exact(8).zip(out.chunks_exact_mut(BITS)) {
        let mut word = 0u128;
        for (i, c) in eight.iter().enumerate() {
            word |= u128::from(*c as u32) << (BITS * i);
        }
        out.copy_from_slice(&word.to_le_bytes()[..BITS]);
    }
}

/// The reverse of [`pack8`] (BitUnpack, FIPS 204, algorithm 19).
#[inline(always)]
fn unpack8<const BITS: usize>(bytes: &[u8], out: &mut Poly) {
    debug_assert_eq!(bytes.len(), 32 * BITS);
    let mask = (1u32 << BITS) - 1;
    for (eight, out) in bytes.chunks_exact(BITS).zip(out.chunks_exact_mut(8)) {
        let mut word = [0u8; 16];
        word[..BITS].copy_from_slice(eight);
        let word = u128::from_le_bytes(word);
        for (i, c) in out.iter_mut().enumerate() {
            *c = ((word >> (BITS * i)) as u32 & mask) as i32;
        }
    }
}

/// s1 and s2, `l` and `k` polynomials, from ρ′ (ExpandS, FIPS 204,
/// algorithm 33, with RejBoundedPoly, algorithm 31): every half-byte of
/// SHAKE256(ρ′ ‖ r) below 15 (η = 2) or 9 (η = 4) gives a coefficient.
/// Four at a time where the processor runs Keccak on four states at once.
fn expand_s(p: &Params, rho1: &[u8; 64], s: &mut [Poly]) {
    let count = s.len();
    // Room for eight coefficients more, which `take_small` and
    // `take_small_wide` write once a polynomial is full.
    let mut room = [[0i32; ROOM]; 4];
    let mut r = 0;
    if super::has_wide() {
        let mut blocks = [[0u8; SHAKE256_RATE]; 4];
        while r < count {
            // The last one again in the lanes left over.
            let tails = [0, 1, 2, 3].map(|i| ((r + i).min(count - 1) as u16).to_le_bytes());
            let mut xof = shake256x4(rho1, [&tails[0], &tails[1], &tails[2], &tails[3]]);
            let mut n = [0; 4];
            loop {
                xof.read(&mut blocks);
                for ((room, n), block) in room.iter_mut().zip(&mut n).zip(&blocks) {
                    *n = take_small_wide(room, *n, block, p.eta);
                }
                if n.iter().all(|&n| n == N) {
                    break;
                }
                xof.next();
            }
            for (poly, room) in s[r..].iter_mut().zip(&room) {
                poly.copy_from_slice(&room[..N]);
            }
            r += 4;
        }
        for block in &mut blocks {
            wipe(block);
        }
    } else {
        let mut block = [0u8; SHAKE256_RATE];
        for (r, poly) in s.iter_mut().enumerate() {
            let mut xof = shake256_reader(&[rho1, &(r as u16).to_le_bytes()]);
            let mut n = 0;
            while n < N {
                xof.squeeze(&mut block);
                n = take_small(&mut room[0], n, &block, p.eta);
            }
            poly.copy_from_slice(&room[0][..N]);
        }
        wipe(&mut block);
    }
    wipe(room.as_flattened_mut());
}

/// The coefficients the half-bytes of `bytes` give, after the `n` there
/// are (CoeffFromHalfByte, FIPS 204, algorithm 15); how many there are
/// now, at most 256. Every candidate is written, at `n`, and counted only
/// if kept: no branch, which η = 4 (9 kept in 16) would mispredict often.
#[inline(always)]
fn take_small(f: &mut [i32; ROOM], mut n: usize, bytes: &[u8], eta: i32) -> usize {
    for &b in bytes {
        for z in [i32::from(b & 15), i32::from(b >> 4)] {
            let (kept, c) = if eta == 2 {
                // 2 − (z mod 5), the remainder without a division.
                (z < 15, 2 - (z - 5 * ((z * 205) >> 10)))
            } else {
                (z < 9, 4 - z)
            };
            f[n] = c;
            // Rejection leaks only what was thrown away (see the top).
            n += usize::from(decided(kept)) & usize::from(n < N);
        }
    }
    n
}

/// A polynomial being sampled, with room for the candidates written past
/// its end.
const ROOM: usize = N + 8;

/// [`take_small`] with AVX2 where the processor has it (the caller asks
/// [`super::has_wide`]): eight half-bytes at a time, the kept ones moved
/// together by a table indexed with the eight rejection bits, which are
/// public (see the top), as [`take_small`]'s `decided` makes each of them.
#[inline(always)]
fn take_small_wide(f: &mut [i32; ROOM], n: usize, bytes: &[u8; SHAKE256_RATE], eta: i32) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: the caller found AVX2 (`has_wide`).
        unsafe { avx2::take_small(f, n, bytes, eta) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    take_small(f, n, bytes, eta)
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        _mm256_add_epi32, _mm256_and_si256, _mm256_castsi256_ps, _mm256_cmpgt_epi32,
        _mm256_cvtepu8_epi32, _mm256_movemask_ps, _mm256_permutevar8x32_epi32, _mm256_set1_epi32,
        _mm256_storeu_si256, _mm256_sub_epi32, _mm_and_si128, _mm_loadl_epi64, _mm_set1_epi8,
        _mm_srli_epi64, _mm_srli_si128, _mm_unpacklo_epi8,
    };

    use super::{public, N, ROOM, SHAKE256_RATE};

    /// For each set of eight rejection bits, where the kept lanes are, in
    /// order (the rest 0).
    static KEPT: [[u8; 8]; 256] = {
        let mut table = [[0u8; 8]; 256];
        let mut mask = 0;
        while mask < 256 {
            let (mut lane, mut at) = (0, 0);
            while lane < 8 {
                if mask >> lane & 1 == 1 {
                    table[mask][at] = lane as u8;
                    at += 1;
                }
                lane += 1;
            }
            mask += 1;
        }
        table
    };

    /// See [`super::take_small_wide`].
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn take_small(
        f: &mut [i32; ROOM],
        mut n: usize,
        bytes: &[u8; SHAKE256_RATE],
        eta: i32,
    ) -> usize {
        let low = _mm_set1_epi8(15);
        let (five, bound) = (
            _mm256_set1_epi32(5),
            _mm256_set1_epi32(if eta == 2 { 15 } else { 9 }),
        );
        let (four, nine, eta_v) = (
            _mm256_set1_epi32(4),
            _mm256_set1_epi32(9),
            _mm256_set1_epi32(eta),
        );
        // 17 groups of eight bytes, sixteen half-bytes each.
        for eight in bytes.chunks_exact(8) {
            if n >= N {
                break;
            }
            // SAFETY: `eight` is eight bytes.
            let b = unsafe { _mm_loadl_epi64(eight.as_ptr().cast()) };
            // Each byte's low half-byte, then its high one, as FIPS 204
            // reads them.
            let halves = _mm_unpacklo_epi8(
                _mm_and_si128(b, low),
                _mm_and_si128(_mm_srli_epi64(b, 4), low),
            );
            for half in [halves, _mm_srli_si128(halves, 8)] {
                let z = _mm256_cvtepu8_epi32(half);
                let kept = _mm256_cmpgt_epi32(bound, z);
                // 2 − (z mod 5) for η = 2 (z mod 5 by subtracting 5 for z
                // above 4 and again above 9), 4 − z for η = 4.
                let c = if eta == 2 {
                    let fives = _mm256_add_epi32(
                        _mm256_and_si256(_mm256_cmpgt_epi32(z, four), five),
                        _mm256_and_si256(_mm256_cmpgt_epi32(z, nine), five),
                    );
                    _mm256_sub_epi32(eta_v, _mm256_sub_epi32(z, fives))
                } else {
                    _mm256_sub_epi32(eta_v, z)
                };
                let mask = _mm256_movemask_ps(_mm256_castsi256_ps(kept)) as usize & 0xff;
                // Rejection leaks only what was thrown away (see the top).
                public(&mask);
                // SAFETY: a valid, aligned reference to a local. Read
                // through memory, so the value marked public is the one
                // used.
                let mask = unsafe { std::ptr::read_volatile(&mask) };
                // SAFETY: eight bytes of the table.
                let order =
                    _mm256_cvtepu8_epi32(unsafe { _mm_loadl_epi64(KEPT[mask].as_ptr().cast()) });
                // SAFETY: n < N, so f[n..n + 8] lies in `ROOM`.
                unsafe {
                    _mm256_storeu_si256(
                        f.as_mut_ptr().add(n).cast(),
                        _mm256_permutevar8x32_epi32(c, order),
                    )
                };
                n = (n + mask.count_ones() as usize).min(N);
                if n >= N {
                    break;
                }
            }
        }
        n
    }
}

/// y, `l` polynomials, from ρ″ and κ (ExpandMask, FIPS 204, algorithm
/// 34): each coefficient is γ₁ minus a number of 18 or 20 bits of
/// SHAKE256(ρ″ ‖ κ + r). Four at a time where the processor runs Keccak
/// on four states at once.
fn expand_mask(p: &Params, rho2: &[u8; 64], kappa: u16, y: &mut [Poly]) {
    let len = p.z_len();
    let mut bytes = [[0u8; MASK_BLOCKS * SHAKE256_RATE]; 4];
    let n = |r: usize| kappa.wrapping_add(r as u16).to_le_bytes();
    let mut r = 0;
    if super::has_wide() {
        while r < p.l {
            // The last one again in the lanes left over.
            let tails = [0, 1, 2, 3].map(|i| n((r + i).min(p.l - 1)));
            let mut xof = shake256x4(rho2, [&tails[0], &tails[1], &tails[2], &tails[3]]);
            let mut blocks = [[0u8; SHAKE256_RATE]; 4];
            for b in 0..MASK_BLOCKS {
                if b > 0 {
                    xof.next();
                }
                xof.read(&mut blocks);
                for (bytes, block) in bytes.iter_mut().zip(&blocks) {
                    bytes[b * SHAKE256_RATE..(b + 1) * SHAKE256_RATE].copy_from_slice(block);
                }
            }
            for block in &mut blocks {
                wipe(block);
            }
            for (i, bytes) in bytes.iter().enumerate().take(p.l - r) {
                mask(&bytes[..len], &mut y[r + i], p.gamma1_bits);
            }
            r += 4;
        }
    }
    for (r, y) in y.iter_mut().enumerate().take(p.l).skip(r) {
        shake256_reader(&[rho2, &n(r)]).squeeze(&mut bytes[0][..len]);
        mask(&bytes[0][..len], y, p.gamma1_bits);
    }
    for bytes in &mut bytes {
        wipe(bytes);
    }
}

/// One polynomial of y from its bytes: γ₁ minus each number.
#[inline(always)]
fn mask(bytes: &[u8], y: &mut Poly, gamma1_bits: u32) {
    if gamma1_bits == 17 {
        unpack::<18>(bytes, y);
    } else {
        unpack::<20>(bytes, y);
    }
    let gamma1 = 1 << gamma1_bits;
    for c in y.iter_mut() {
        *c = gamma1 - *c;
    }
}

/// What key generation works on, kept off the stack and wiped after:
/// as many polynomials as the parameter set has, no more to zero and
/// wipe (ML-DSA-44 uses 24 of the 42 the largest set would).
struct KeyWork {
    /// s1, then s2.
    s: Box<[Poly]>,
    /// ŝ1.
    s_hat: Box<[Poly]>,
    /// t, then t1 row by row.
    t: Box<[Poly]>,
    /// t0.
    t0: Box<[Poly]>,
    /// Room for four entries of Â.
    a: [Poly; 4],
}

impl KeyWork {
    fn new(p: &Params) -> Box<Self> {
        let polys = |n: usize| vec![ZERO; n].into_boxed_slice();
        Box::new(Self {
            s: polys(p.l + p.k),
            s_hat: polys(p.l),
            t: polys(p.k),
            t0: polys(p.k),
            a: [ZERO; 4],
        })
    }
}

impl Drop for KeyWork {
    fn drop(&mut self) {
        wipe(self.s.as_flattened_mut());
        wipe(self.s_hat.as_flattened_mut());
        wipe(self.t.as_flattened_mut());
        wipe(self.t0.as_flattened_mut());
    }
}

/// t = NTT⁻¹(Â∘ŝ1) + s2, then (t1, t0) = Power2Round(t) (FIPS 204,
/// algorithm 35), row by row: t1 into `work.t`, t0 into `work.t0`.
/// `work.s` holds s1 and s2. Â is sampled once, and kept in `matrix`, row
/// by row, when there is one.
fn public_part(p: &Params, rho: &[u8; 32], work: &mut KeyWork, mut matrix: Option<&mut Vec<Poly>>) {
    let KeyWork {
        s, s_hat, t, t0, a, ..
    } = work;
    let (s1, s2) = s.split_at(p.l);
    for (s_hat, s1) in s_hat.iter_mut().zip(s1) {
        *s_hat = *s1;
        ntt(s_hat);
    }
    for t in t[..p.k].iter_mut() {
        *t = ZERO;
    }
    expand_matrix(p, rho, a, |row, column, entry| {
        add_product(&mut t[row], entry, &s_hat[column]);
        // Entries come row by row, column by column.
        if let Some(matrix) = matrix.as_deref_mut() {
            debug_assert_eq!(matrix.len(), row * p.l + column);
            matrix.push(*entry);
        }
    });
    for ((t, t0), s2) in t.iter_mut().zip(t0.iter_mut()).zip(s2).take(p.k) {
        // Below 7q in absolute value before the reduction.
        for c in t.iter_mut() {
            *c = reduce32(*c);
        }
        inverse_ntt(t);
        for ((c, low), s) in t.iter_mut().zip(t0.iter_mut()).zip(s2) {
            let x = freeze(*c + s);
            let high = (x + (1 << (D - 1)) - 1) >> D;
            *low = x - (high << D);
            *c = high;
        }
    }
}

/// The public key, ρ then t1 at 10 bits a coefficient (pkEncode, FIPS
/// 204, algorithm 22), from t1 in `t`.
fn encode_public(p: &Params, rho: &[u8; 32], t: &[Poly]) -> Vec<u8> {
    let mut key = vec![0u8; p.public_key_len()];
    key[..32].copy_from_slice(rho);
    for (t1, out) in t.iter().zip(key[32..].chunks_exact_mut(320)) {
        pack::<10>(t1, out);
    }
    key
}

/// A key pair from a 32-byte seed ξ (ML-DSA.KeyGen_internal, FIPS 204,
/// algorithm 6): the public key and the private key in its expanded form
/// (pkEncode and skEncode).
pub(crate) fn generate(p: &Params, seed: &[u8; 32]) -> (Vec<u8>, SecretBytes) {
    let (public, head, work) = keygen(p, seed, None);
    let secret = encode_secret(p, &head, &work);
    (public, secret)
}

/// The first 128 bytes of the expanded private key: ρ, K and tr.
struct Head([u8; 128]);

impl Drop for Head {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// The public key, the private key's first part ([`Head`]) and what key
/// generation worked on (s1, s2, ŝ1 and t0), from a seed ξ; Â is kept in
/// `matrix`, if there is one. The rest of the expanded private key is
/// left to [`encode_secret`], which a key made to sign does not need.
fn keygen(
    p: &Params,
    seed: &[u8; 32],
    matrix: Option<&mut Vec<Poly>>,
) -> (Vec<u8>, Head, Box<KeyWork>) {
    // (ρ, ρ′, K) = H(ξ ‖ k ‖ l).
    let mut expanded: [u8; 128] = shake256(&[seed, &[p.k as u8, p.l as u8]]);
    let rho: [u8; 32] = expanded[..32].try_into().expect("32 bytes");
    // ρ is the public key's first part.
    public(&rho);
    let mut rho1: [u8; 64] = expanded[32..96].try_into().expect("64 bytes");
    let mut work = KeyWork::new(p);
    expand_s(p, &rho1, &mut work.s[..p.l + p.k]);
    wipe(&mut rho1);
    public_part(p, &rho, &mut work, matrix);
    // t1 is the public key's second part.
    public(&work.t[..p.k]);
    let key = encode_public(p, &rho, &work.t[..p.k]);
    let tr: [u8; 64] = shake256(&[&key]);
    let mut head = Head([0; 128]);
    head.0[..32].copy_from_slice(&rho);
    head.0[32..64].copy_from_slice(&expanded[96..]);
    head.0[64..].copy_from_slice(&tr);
    wipe(&mut expanded);
    (key, head, work)
}

/// The expanded private key (skEncode, FIPS 204, algorithm 24): `head`,
/// then s1, s2 and t0 from `work`.
fn encode_secret(p: &Params, head: &Head, work: &KeyWork) -> SecretBytes {
    let mut secret = vec![0u8; p.secret_key_len()];
    secret[..128].copy_from_slice(&head.0);
    let small = 32 * p.eta_bits();
    let mut at = 128;
    for s in &work.s[..p.l + p.k] {
        let mut shifted = *s;
        for c in shifted.iter_mut() {
            *c = p.eta - *c;
        }
        if p.eta == 2 {
            pack8::<3>(&shifted, &mut secret[at..at + small]);
        } else {
            pack::<4>(&shifted, &mut secret[at..at + small]);
        }
        wipe(&mut shifted);
        at += small;
    }
    for t0 in &work.t0[..p.k] {
        let mut shifted = *t0;
        for c in shifted.iter_mut() {
            *c = (1 << (D - 1)) - *c;
        }
        pack8::<13>(&shifted, &mut secret[at..at + 32 * D as usize]);
        wipe(&mut shifted);
        at += 32 * D as usize;
    }
    SecretBytes(secret)
}

/// A private key ready to sign: its parts in the NTT domain and the
/// matrix Â, computed once, so that a signature costs only its own work.
/// About 13, 23 and 31 KiB for the three parameter sets, matrix included.
pub(crate) struct SigningKey {
    params: &'static Params,
    /// K: secret.
    key: [u8; 32],
    tr: [u8; 64],
    public: Vec<u8>,
    /// ŝ1 (`l`), ŝ2 (`k`), t̂0 (`k`): secret.
    secret: Box<[Poly]>,
    /// Â, row by row: public, since ρ is.
    matrix: Box<[Poly]>,
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        wipe(&mut self.key);
        wipe(self.secret.as_flattened_mut());
    }
}

impl SigningKey {
    /// The key a 32-byte seed ξ gives (ML-DSA.KeyGen_internal).
    pub(crate) fn from_seed(params: &'static Params, seed: &[u8; 32]) -> Self {
        let mut matrix = Vec::with_capacity(params.k * params.l);
        let (public, head, work) = keygen(params, seed, Some(&mut matrix));
        Self::assemble(params, &head.0, public, &work, matrix.into_boxed_slice())
    }

    /// The key from its expanded form's first 128 bytes (ρ, K, tr), its
    /// public key, s2 and t0 in `work` with ŝ1 (which [`public_part`]
    /// left there), and Â.
    fn assemble(
        params: &'static Params,
        secret: &[u8],
        public: Vec<u8>,
        work: &KeyWork,
        matrix: Box<[Poly]>,
    ) -> Self {
        let p = params;
        // Pushed rather than written over zeros: no memset of 9 to 23 KiB.
        // (The capacity is exact: the vector never moves, leaving a copy.)
        let mut parts = Vec::with_capacity(p.l + 2 * p.k);
        parts.extend_from_slice(&work.s_hat[..p.l]);
        parts.extend_from_slice(&work.s[p.l..p.l + p.k]);
        parts.extend_from_slice(&work.t0[..p.k]);
        for hat in &mut parts[p.l..] {
            ntt(hat);
        }
        let parts = parts.into_boxed_slice();
        Self {
            params,
            key: secret[32..64].try_into().expect("32 bytes"),
            tr: secret[64..128].try_into().expect("64 bytes"),
            public,
            secret: parts,
            matrix,
        }
    }

    /// The key a private key in its expanded form (skEncode) holds, or
    /// `None` when it is not one: the wrong length, a coefficient of s1
    /// or s2 out of range, or a t0 or tr that is not the one s1, s2 and ρ
    /// give. The public key is computed from it.
    pub(crate) fn from_expanded(params: &'static Params, secret: &[u8]) -> Option<Self> {
        let p = params;
        if secret.len() != p.secret_key_len() {
            return None;
        }
        let rho: [u8; 32] = secret[..32].try_into().expect("32 bytes");
        let tr: [u8; 64] = secret[64..128].try_into().expect("64 bytes");
        let mut work = KeyWork::new(p);
        let small = 32 * p.eta_bits();
        let mut at = 128;
        // All ones where something is wrong; looked at once, at the end.
        let mut wrong = 0i32;
        for s in &mut work.s[..p.l + p.k] {
            if p.eta == 2 {
                unpack8::<3>(&secret[at..at + small], s);
            } else {
                unpack::<4>(&secret[at..at + small], s);
            }
            for c in s.iter_mut() {
                // η − c is written: from 0 to 2η.
                wrong |= (2 * p.eta - *c) >> 31;
                *c = p.eta - *c;
            }
            at += small;
        }
        let mut t0 = [ZERO; MAX_K];
        for t0 in &mut t0[..p.k] {
            unpack8::<13>(&secret[at..at + 32 * D as usize], t0);
            for c in t0.iter_mut() {
                *c = (1 << (D - 1)) - *c;
            }
            at += 32 * D as usize;
        }
        public(&rho);
        let mut matrix = Vec::with_capacity(p.k * p.l);
        public_part(p, &rho, &mut work, Some(&mut matrix));
        let matrix = matrix.into_boxed_slice();
        for (ours, theirs) in work.t0.iter().zip(&t0).take(p.k) {
            for (a, b) in ours.iter().zip(theirs) {
                wrong |= a ^ b;
            }
        }
        wipe(t0.as_flattened_mut());
        public(&work.t[..p.k]);
        let public_key = encode_public(p, &rho, &work.t[..p.k]);
        let ours: [u8; 64] = shake256(&[&public_key]);
        for (a, b) in ours.iter().zip(&tr) {
            wrong |= i32::from(a ^ b);
        }
        if decided(wrong != 0) {
            return None;
        }

        Some(Self::assemble(params, secret, public_key, &work, matrix))
    }

    /// Marks the secret parts undefined for memcheck: the constant-time
    /// tests in `src/pq/ct.rs`.
    #[cfg(test)]
    pub(crate) fn mark_secret_for_tests(&self) {
        super::ct::valgrind::secret(&self.key);
        super::ct::valgrind::secret(&*self.secret);
    }

    pub(crate) fn params(&self) -> &'static Params {
        self.params
    }

    /// The public key (pkEncode).
    pub(crate) fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// The signature of `message` with the context string `context`, with
    /// 32 random bytes `rnd` (ML-DSA.Sign, FIPS 204, algorithm 2): the pure
    /// form, which X.509 and TLS use with an empty context. `None` when
    /// the context is longer than 255 bytes. All zeros for `rnd` gives the
    /// deterministic variant.
    pub(crate) fn sign(&self, message: &[u8], context: &[u8], rnd: &[u8; 32]) -> Option<Vec<u8>> {
        let context_len = u8::try_from(context.len()).ok()?;
        Some(self.sign_internal(&[&[0, context_len], context, message], rnd))
    }

    /// The signature of M′, the parts of `message` one after the other
    /// (ML-DSA.Sign_internal, FIPS 204, algorithm 7).
    pub(crate) fn sign_internal(&self, message: &[&[u8]], rnd: &[u8; 32]) -> Vec<u8> {
        let mut parts = Vec::with_capacity(1 + message.len());
        parts.push(&self.tr[..]);
        parts.extend_from_slice(message);
        let mu: [u8; 64] = shake256(&parts);
        self.sign_mu(&mu, rnd)
    }

    /// The signature of the message whose μ is `mu` (ML-DSA.Sign_internal
    /// from its line 7 on).
    pub(crate) fn sign_mu(&self, mu: &[u8; 64], rnd: &[u8; 32]) -> Vec<u8> {
        let p = self.params;
        let (l, k) = (p.l, p.k);
        let narrow = p.gamma2 == (Q - 1) / 88;
        let (s1, rest) = self.secret.split_at(l);
        let (s2, t0) = rest.split_at(k);
        let w1_len = 32 * p.w1_bits() as usize;
        let gamma1 = 1 << p.gamma1_bits;

        // ρ″ = H(K ‖ rnd ‖ μ).
        let mut rho2: [u8; 64] = shake256(&[&self.key, rnd, mu]);
        let mut work = SignWork::new();
        let SignWork {
            y,
            y_hat,
            w,
            t,
            hints,
            w1,
        } = &mut *work;
        let (y, y_hat, w, hints) = (&mut y[..l], &mut y_hat[..l], &mut w[..k], &mut hints[..k]);
        let mut kappa: u16 = 0;
        let c_tilde = loop {
            expand_mask(p, &rho2, kappa, y);
            kappa = kappa.wrapping_add(l as u16);

            // w = NTT⁻¹(Â∘ŷ), from 0 to q − 1, and w1 its high bits.
            for (y_hat, y) in y_hat.iter_mut().zip(y.iter()) {
                *y_hat = *y;
                ntt(y_hat);
            }
            for w in w.iter_mut() {
                *w = ZERO;
            }
            // Â row by row; slices rather than `chunks_exact`, which would
            // divide by l (scripts/ct.sh looks for divisions).
            for (i, w) in w.iter_mut().enumerate() {
                for (entry, y_hat) in self.matrix[i * l..(i + 1) * l].iter().zip(y_hat.iter()) {
                    add_product(w, entry, y_hat);
                }
            }
            for (i, w) in w.iter_mut().enumerate() {
                // Below 4q in absolute value before the reduction.
                for c in w.iter_mut() {
                    *c = reduce32(*c);
                }
                inverse_ntt(w);
                let mut high = ZERO;
                for (c, h) in w.iter_mut().zip(high.iter_mut()) {
                    *c = freeze(*c);
                    *h = decompose(*c, narrow).0;
                }
                let out = &mut w1[i * w1_len..(i + 1) * w1_len];
                if narrow {
                    pack::<6>(&high, out);
                } else {
                    pack::<4>(&high, out);
                }
            }

            // c̃ = H(μ ‖ w1Encode(w1)), made public (see the top).
            let c_tilde: [u8; 64] = shake256(&[mu, &w1[..k * w1_len]]);
            public(&c_tilde);
            let mut c = challenge(p, &c_tilde[..p.c_tilde]);
            ntt(&mut c);

            // z = y + c·s1, into y.
            let mut wrong = 0i32;
            for (y, s1) in y.iter_mut().zip(s1) {
                product(t, &c, s1);
                for (z, cs1) in y.iter_mut().zip(t.iter()) {
                    *z += centered(*cs1);
                    wrong |= exceeds(*z, gamma1 - p.beta);
                }
            }
            // r = w − c·s2, into w, and its low bits.
            for (w, s2) in w.iter_mut().zip(s2) {
                product(t, &c, s2);
                for (r, cs2) in w.iter_mut().zip(t.iter()) {
                    *r = freeze(*r - centered(*cs2));
                    wrong |= exceeds(decompose(*r, narrow).1, p.gamma2 - p.beta);
                }
            }
            if decided(wrong != 0) {
                continue;
            }

            // The hints: where the high bits of r + c·t0 are not those of
            // r (MakeHint(−c·t0, r + c·t0), FIPS 204, algorithm 39).
            let mut count = 0i32;
            for ((w, t0), hints) in w.iter().zip(t0).zip(hints.iter_mut()) {
                product(t, &c, t0);
                for ((r, ct0), hint) in w.iter().zip(t.iter()).zip(hints.iter_mut()) {
                    let ct0 = centered(*ct0);
                    wrong |= exceeds(ct0, p.gamma2);
                    let moved = decompose(freeze(*r + ct0), narrow).0 ^ decompose(*r, narrow).0;
                    // 1 where `moved` is not zero.
                    let h = ((moved | moved.wrapping_neg()) >> 31) & 1;
                    *hint = h as u8;
                    count += h;
                }
            }
            wrong |= (p.omega as i32 - count) >> 31;
            if decided(wrong != 0) {
                continue;
            }
            break c_tilde;
        };
        wipe(&mut rho2);

        // The signature: c̃, z, then the hints (sigEncode, FIPS 204,
        // algorithm 26). Public from here.
        public(&*y);
        public(&*hints);
        let mut signature = vec![0u8; p.signature_len()];
        signature[..p.c_tilde].copy_from_slice(&c_tilde[..p.c_tilde]);
        let z_len = p.z_len();
        for (r, z) in y.iter_mut().enumerate() {
            let out = &mut signature[p.c_tilde + r * z_len..p.c_tilde + (r + 1) * z_len];
            for c in z.iter_mut() {
                *c = gamma1 - *c;
            }
            if p.gamma1_bits == 17 {
                pack::<18>(z, out);
            } else {
                pack::<20>(z, out);
            }
        }
        let y_bytes = &mut signature[p.c_tilde + l * z_len..];
        let mut index = 0;
        for (i, hints) in hints.iter().enumerate() {
            for (j, &hint) in hints.iter().enumerate() {
                if hint != 0 {
                    y_bytes[index] = j as u8;
                    index += 1;
                }
            }
            y_bytes[p.omega + i] = index as u8;
        }
        signature
    }
}

/// `out` = NTT⁻¹(`a`∘`b`): coefficients below q in absolute value.
#[inline(always)]
fn product(out: &mut Poly, a: &Poly, b: &Poly) {
    *out = ZERO;
    add_product(out, a, b);
    inverse_ntt(out);
}

/// What a signature works on, kept off the stack and wiped after: about
/// 23 KiB.
struct SignWork {
    /// y, then z.
    y: [Poly; MAX_L],
    /// ŷ.
    y_hat: [Poly; MAX_L],
    /// w, then w − c·s2.
    w: [Poly; MAX_K],
    /// A product of c and a part of the key.
    t: Poly,
    /// The hints, row by row: 1 or 0.
    hints: [[u8; N]; MAX_K],
    /// w1, written out.
    w1: [u8; MAX_K * 192],
}

impl SignWork {
    fn new() -> Box<Self> {
        Box::new(Self {
            y: [ZERO; MAX_L],
            y_hat: [ZERO; MAX_L],
            w: [ZERO; MAX_K],
            t: ZERO,
            hints: [[0; N]; MAX_K],
            w1: [0; MAX_K * 192],
        })
    }
}

impl Drop for SignWork {
    fn drop(&mut self) {
        wipe(self.y.as_flattened_mut());
        wipe(self.y_hat.as_flattened_mut());
        wipe(self.w.as_flattened_mut());
        wipe(&mut self.t);
        wipe(self.hints.as_flattened_mut());
        wipe(&mut self.w1);
    }
}

/// The parameter set of an ML-DSA private key in PKCS#8 form, and the key
/// (RFC 9881, section 6): the seed, the expanded key, or both, which must
/// then agree, and the public key if the PKCS#8 structure carries one,
/// which must be the key's. `None` when the structure is not an ML-DSA
/// key, for another key type to try; an error, saying what is wrong, when
/// it is one but cannot be used.
pub(crate) fn from_pkcs8(der: &[u8]) -> Option<Result<SigningKey, &'static str>> {
    use super::mldsa::{ML_DSA_44, ML_DSA_65, ML_DSA_87};
    // OneAsymmetricKey ::= SEQUENCE { version, AlgorithmIdentifier,
    // OCTET STRING privateKey, [0] attributes OPTIONAL, [1] publicKey
    // OPTIONAL }.
    let (body, rest) = tlv(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (version, body) = tlv(body, 0x02)?;
    let (algorithm, body) = tlv(body, 0x30)?;
    // id-ml-dsa-44, -65, -87: 2.16.840.1.101.3.4.3.17, .18, .19, with no
    // parameters.
    const ARC: [u8; 10] = [0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03];
    if algorithm.len() != 11 || algorithm[..10] != ARC {
        return None;
    }
    let params: &'static Params = match algorithm[10] {
        0x11 => &ML_DSA_44,
        0x12 => &ML_DSA_65,
        0x13 => &ML_DSA_87,
        _ => return None,
    };
    Some(parse_private(params, version, body))
}

fn parse_private(
    params: &'static Params,
    version: &[u8],
    body: &[u8],
) -> Result<SigningKey, &'static str> {
    const MALFORMED: &str = "not a well-formed ML-DSA private key (RFC 9881)";
    if version != [0] && version != [1] {
        return Err(MALFORMED);
    }
    let (private, mut rest) = tlv(body, 0x04).ok_or(MALFORMED)?;
    if let Some((_, after)) = tlv(rest, 0xa0) {
        rest = after;
    }
    let mut carried = None;
    if let Some((bits, after)) = tlv(rest, 0x81) {
        carried = Some(bits.strip_prefix(&[0]).ok_or(MALFORMED)?);
        rest = after;
    }
    if !rest.is_empty() {
        return Err(MALFORMED);
    }
    // seed [0] IMPLICIT OCTET STRING (32), expandedKey OCTET STRING, or
    // both SEQUENCE { seed OCTET STRING, expandedKey OCTET STRING }.
    let key = if let Some((seed, rest)) = tlv(private, 0x80) {
        let seed: &[u8; 32] = seed.try_into().map_err(|_| MALFORMED)?;
        if !rest.is_empty() {
            return Err(MALFORMED);
        }
        SigningKey::from_seed(params, seed)
    } else if let Some((expanded, rest)) = tlv(private, 0x04) {
        if !rest.is_empty() {
            return Err(MALFORMED);
        }
        SigningKey::from_expanded(params, expanded)
            .ok_or("an ML-DSA expanded private key that is not consistent")?
    } else {
        let (both, rest) = tlv(private, 0x30).ok_or(MALFORMED)?;
        let (seed, both) = tlv(both, 0x04).ok_or(MALFORMED)?;
        let (expanded, both) = tlv(both, 0x04).ok_or(MALFORMED)?;
        let seed: &[u8; 32] = seed.try_into().map_err(|_| MALFORMED)?;
        if !rest.is_empty() || !both.is_empty() || expanded.len() != params.secret_key_len() {
            return Err(MALFORMED);
        }
        let (_, ours) = generate(params, seed);
        let mut differ = 0u8;
        for (a, b) in ours.iter().zip(expanded) {
            differ |= a ^ b;
        }
        if decided(differ != 0) {
            return Err("an ML-DSA private key whose seed and expanded key disagree");
        }
        SigningKey::from_seed(params, seed)
    };
    if carried.is_some_and(|carried| carried != key.public_key()) {
        return Err("an ML-DSA private key that carries another public key");
    }
    Ok(key)
}

/// The contents of the DER element of tag `tag` at the start of `input`,
/// and what follows it; `None` if there is none, or its length is not in
/// the shortest form.
pub(super) fn tlv(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&first, input) = input.split_first()?;
    if first != tag {
        return None;
    }
    let (&len, input) = input.split_first()?;
    let (len, input) = match len {
        0..=0x7f => (usize::from(len), input),
        0x81 => {
            let (&n, input) = input.split_first()?;
            if n < 0x80 {
                return None;
            }
            (usize::from(n), input)
        }
        0x82 => {
            let n = input.get(..2)?;
            let n = usize::from(u16::from_be_bytes([n[0], n[1]]));
            if n < 0x100 {
                return None;
            }
            (n, &input[2..])
        }
        _ => return None,
    };
    (input.len() >= len).then(|| input.split_at(len))
}

#[cfg(test)]
mod tests {
    use super::super::mldsa::{verify, ML_DSA_44, ML_DSA_65, ML_DSA_87};
    use super::*;

    const SETS: [&Params; 3] = [&ML_DSA_44, &ML_DSA_65, &ML_DSA_87];

    #[test]
    fn the_private_key_sizes_are_those_of_fips_204() {
        assert_eq!(ML_DSA_44.secret_key_len(), 2560);
        assert_eq!(ML_DSA_65.secret_key_len(), 4032);
        assert_eq!(ML_DSA_87.secret_key_len(), 4896);
    }

    /// Signatures of every set verify, with both codes, and only for
    /// their message, context and key; hedged ones differ.
    #[test]
    fn signatures_verify() {
        for (i, &p) in SETS.iter().enumerate() {
            let key = SigningKey::from_seed(p, &[i as u8 + 1; 32]);
            for portable in [false, true] {
                let sign = |rnd: &[u8; 32]| {
                    let run = || key.sign(b"message", b"ctx", rnd).unwrap();
                    if portable {
                        crate::pq::portable(run)
                    } else {
                        run()
                    }
                };
                let sig = sign(&[7; 32]);
                assert_eq!(sig.len(), p.signature_len());
                assert!(verify(p, key.public_key(), b"message", b"ctx", &sig));
                assert!(!verify(p, key.public_key(), b"messagf", b"ctx", &sig));
                assert!(!verify(p, key.public_key(), b"message", b"", &sig));
                assert_ne!(sign(&[8; 32]), sig);
                assert_eq!(sign(&[7; 32]), sig);
            }
            assert!(key.sign(b"m", &[0; 256], &[0; 32]).is_none());
        }
    }

    /// Both codes give the same keys and signatures, to the byte.
    #[test]
    fn wide_matches_plain() {
        for (i, &p) in SETS.iter().enumerate() {
            let seed = [i as u8 + 40; 32];
            let (public, secret) = generate(p, &seed);
            let (public2, secret2) = crate::pq::portable(|| generate(p, &seed));
            assert_eq!(public, public2);
            assert_eq!(*secret, *secret2);
            let key = SigningKey::from_seed(p, &seed);
            for m in 0..8u8 {
                let a = key.sign(&[m], &[], &[m; 32]).unwrap();
                let b = crate::pq::portable(|| key.sign(&[m], &[], &[m; 32]).unwrap());
                assert_eq!(a, b);
            }
        }
    }

    /// The expanded key gives back the same key; a changed one is refused.
    #[test]
    fn expanded_keys_are_checked() {
        for (i, &p) in SETS.iter().enumerate() {
            let (public, secret) = generate(p, &[i as u8 + 9; 32]);
            let key = SigningKey::from_expanded(p, &secret).unwrap();
            assert_eq!(key.public_key(), public);
            // ρ, K, tr, s1, s2, t0.
            for at in [0, 40, 70, 130, p.secret_key_len() - 1] {
                let mut changed = secret.to_vec();
                changed[at] ^= 0x10;
                let accepted = SigningKey::from_expanded(p, &changed);
                // A changed K is not detectable: it is any 32 bytes.
                assert_eq!(accepted.is_some(), (32..64).contains(&at), "{at}");
            }
            assert!(SigningKey::from_expanded(p, &secret[1..]).is_none());
        }
    }

    /// Decompose as FIPS 204 writes it, with a division.
    fn decompose_by_division(gamma2: i32, r: i32) -> (i32, i32) {
        let mut r0 = r % (2 * gamma2);
        if r0 > gamma2 {
            r0 -= 2 * gamma2;
        }
        if r - r0 == Q - 1 {
            (0, r0 - 1)
        } else {
            ((r - r0) / (2 * gamma2), r0)
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "sixteen million coefficients")]
    fn decompose_matches_the_division_everywhere() {
        for r in 0..Q {
            assert_eq!(
                decompose(r, true),
                decompose_by_division((Q - 1) / 88, r),
                "{r}"
            );
            assert_eq!(
                decompose(r, false),
                decompose_by_division((Q - 1) / 32, r),
                "{r}"
            );
        }
    }

    #[test]
    fn small_helpers_hold() {
        for a in [-Q + 1, -Q / 2, -1, 0, 1, Q / 2, Q - 1, 2 * Q + 5] {
            assert_eq!(freeze(a), a.rem_euclid(Q), "{a}");
            let c = centered(a);
            assert!(c.abs() <= (Q - 1) / 2 && (c - a).rem_euclid(Q) == 0, "{a}");
        }
        for (x, bound, out) in [(5, 5, -1), (4, 5, 0), (-5, 5, -1), (-4, 5, 0)] {
            assert_eq!(exceeds(x, bound), out);
        }
        let f: Poly = std::array::from_fn(|i| (i * 37 % 8192) as i32);
        let mut bytes = [0u8; 32 * 13];
        pack8::<13>(&f, &mut bytes);
        let mut back = ZERO;
        unpack8::<13>(&bytes, &mut back);
        assert_eq!(f, back);
    }

    /// The PKCS#8 forms of RFC 9881 for one seed: seed alone, expanded key
    /// alone, both; with a public key that is not the key's, and with
    /// seed and expanded key that disagree, refused.
    #[test]
    fn pkcs8_forms() {
        let p = &ML_DSA_65;
        let seed = [3u8; 32];
        let (public, secret) = generate(p, &seed);
        let wrap = |private: Vec<u8>, extra: &[u8]| {
            let mut body = vec![0x02, 0x01, 0x00, 0x30, 0x0b];
            body.extend_from_slice(&[0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03]);
            body.push(0x12);
            body.extend(der(0x04, &private));
            body.extend_from_slice(extra);
            der(0x30, &body)
        };
        let seed_only = wrap(der(0x80, &seed), &[]);
        let expanded = wrap(der(0x04, &secret), &[]);
        let mut both = der(0x04, &seed);
        both.extend(der(0x04, &secret));
        let both = wrap(der(0x30, &both), &[]);
        for form in [&seed_only, &expanded, &both] {
            let key = from_pkcs8(form).unwrap().unwrap();
            assert_eq!(key.public_key(), public);
        }
        let mut bits = vec![0];
        bits.extend_from_slice(&public);
        assert!(from_pkcs8(&wrap(der(0x80, &seed), &der(0x81, &bits)))
            .unwrap()
            .is_ok());
        bits[5] ^= 1;
        assert!(from_pkcs8(&wrap(der(0x80, &seed), &der(0x81, &bits)))
            .unwrap()
            .is_err());
        let mut other = der(0x04, &[4u8; 32]);
        other.extend(der(0x04, &secret));
        assert!(from_pkcs8(&wrap(der(0x30, &other), &[])).unwrap().is_err());
        // Not ML-DSA: another algorithm's identifier.
        let mut ec = seed_only.clone();
        let at = ec.windows(2).position(|w| w == [0x03, 0x12]).unwrap();
        ec[at + 1] = 0x20;
        assert!(from_pkcs8(&ec).is_none());
        // Cut short anywhere: never a key.
        for len in 0..both.len() {
            assert!(!matches!(from_pkcs8(&both[..len]), Some(Ok(_))));
        }
    }

    fn der(tag: u8, contents: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match contents.len() {
            n @ 0..=0x7f => out.push(n as u8),
            n @ 0x80..=0xff => out.extend_from_slice(&[0x81, n as u8]),
            n => {
                out.push(0x82);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
        }
        out.extend_from_slice(contents);
        out
    }
}
