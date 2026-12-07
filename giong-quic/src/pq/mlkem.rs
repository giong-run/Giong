//! ML-KEM-768 and ML-KEM-1024 (FIPS 203), the post-quantum halves of
//! X25519MLKEM768 and SecP384r1MLKEM1024. The two differ only in their
//! rank `K` (three or four polynomials a vector) and in how many bits a
//! ciphertext keeps of each coefficient; the code is the same for both.
//!
//! Written for one use: a key pair made for a single TLS handshake and
//! dropped with it. Everything that touches a secret runs in constant time
//! all the same: no branch, table index or division depends on one.
//!
//! The arithmetic is that of the reference implementation: coefficients
//! are signed 16-bit numbers, products are reduced by Montgomery's method
//! (a multiplication's two halves, no division), and sums are left to
//! grow for a few steps before a Barrett reduction. Written this way the
//! compiler turns the loops into vector instructions, eight coefficients
//! at a time with what every x86-64 and AArch64 processor has.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

use super::sha3::{sha3_256, sha3_512, shake128, shake128x4, shake256, shake256x4, SHAKE128_RATE};
use super::wipe;

/// The coefficients of a polynomial.
const N: usize = 256;
/// The prime every coefficient is taken modulo.
const Q: i16 = 3329;
/// The bytes of an ML-KEM-768 encapsulation key: three polynomials at 12
/// bits a coefficient, then the seed of the matrix.
pub(crate) const ENCAPS_KEY: usize = encaps_key_bytes(3);
/// The bytes of an ML-KEM-768 ciphertext: three polynomials at 10 bits a
/// coefficient, then one at 4.
pub(crate) const CIPHERTEXT: usize = ciphertext_bytes(3);
/// The bytes of an ML-KEM-1024 encapsulation key: four polynomials at 12
/// bits a coefficient, then the seed of the matrix.
pub(crate) const ENCAPS_KEY_1024: usize = encaps_key_bytes(4);
/// The bytes of an ML-KEM-1024 ciphertext: four polynomials at 11 bits a
/// coefficient, then one at 5.
pub(crate) const CIPHERTEXT_1024: usize = ciphertext_bytes(4);

/// d_u of FIPS 203 (table 2): the bits a ciphertext keeps of each
/// coefficient of u, for rank `k` (3 or 4).
const fn bits_u(k: usize) -> u32 {
    if k == 4 {
        11
    } else {
        10
    }
}

/// d_v of FIPS 203: those of v.
const fn bits_v(k: usize) -> u32 {
    if k == 4 {
        5
    } else {
        4
    }
}

const fn encaps_key_bytes(k: usize) -> usize {
    384 * k + 32
}

const fn ciphertext_bytes(k: usize) -> usize {
    32 * (bits_u(k) as usize * k + bits_v(k) as usize)
}
/// The bytes of the secret both sides arrive at.
pub(crate) const SHARED: usize = 32;

/// A polynomial, in the normal or the NTT domain. Between steps every
/// coefficient is at most q in absolute value unless a comment says how
/// far it may have grown.
type Poly = [i16; N];
type Vector<const K: usize> = [Poly; K];

const ZERO: Poly = [0; N];

/// 2¹⁶ modulo q: Montgomery's R.
const R: u32 = (1 << 16) % Q as u32;
/// q⁻¹ modulo 2¹⁶, as a signed number.
const Q_INVERSE: i16 = -3327;
/// R² modulo q: a Montgomery product with it multiplies by R.
const R_SQUARED: i16 = (R * R % Q as u32) as i16;
/// R² / 128 modulo q: what ends an inverse NTT, where it also undoes the
/// 1/R a product of the NTT domain left.
const INVERSE_NTT_SCALE: i16 = 1441;

/// 17 to the power `e`, times R, modulo q, as the representative nearest
/// zero; 17 is the 256th root of unity FIPS 203 uses.
const fn root(e: u32) -> i16 {
    let q = Q as u32;
    let mut r = R;
    let mut i = 0;
    while i < e {
        r = r * 17 % q;
        i += 1;
    }
    if r > q / 2 {
        r as i16 - Q
    } else {
        r as i16
    }
}

/// The seven low bits of `i`, reversed.
const fn reversed7(i: usize) -> u32 {
    ((i as u8).reverse_bits() >> 1) as u32
}

/// 17^BitRev7(i): the roots of the NTT's layers (FIPS 203, appendix A),
/// in Montgomery form.
const ZETAS: [i16; 128] = {
    let mut z = [0; 128];
    let mut i = 0;
    while i < 128 {
        z[i] = root(reversed7(i));
        i += 1;
    }
    z
};

/// 17^(2·BitRev7(i) + 1): the roots the products of the NTT domain use, in
/// Montgomery form.
const GAMMAS: [i16; 128] = {
    let mut g = [0; 128];
    let mut i = 0;
    while i < 128 {
        g[i] = root(2 * reversed7(i) + 1);
        i += 1;
    }
    g
};

/// The high 16 bits of a product of two 16-bit numbers.
#[inline(always)]
fn high(a: i16, b: i16) -> i16 {
    ((i32::from(a) * i32::from(b)) >> 16) as i16
}

/// `a · b / R` modulo q, at most q in absolute value, for
/// `|a · b| ≤ 2¹⁵ · q`: true of any `b` when `|a| ≤ q`. (Montgomery
/// reduction on the two halves of the product: what is subtracted has the
/// same low half, so the difference of the high halves is exact.)
#[inline(always)]
fn montgomery(a: i16, b: i16) -> i16 {
    let m = a.wrapping_mul(b).wrapping_mul(Q_INVERSE);
    high(a, b).wrapping_sub(high(m, Q))
}

/// `a` modulo q in `[0, q]`, for any `a` (Barrett reduction: 20159 is
/// 2²⁶ / q rounded).
#[inline(always)]
fn reduce(a: i16) -> i16 {
    let quotient = high(a, 20159) >> 10;
    a.wrapping_sub(quotient.wrapping_mul(Q))
}

/// `a` modulo q in `[0, q)`, for any `a`: what is encoded and compressed.
#[inline(always)]
fn canonical(a: i16) -> u16 {
    let r = reduce(a) - Q;
    // Negative unless `reduce` gave q itself: add q back then.
    (r + ((r >> 15) & Q)) as u16
}

#[inline(always)]
fn reduce_all(f: &mut Poly) {
    for c in f.iter_mut() {
        *c = reduce(*c);
    }
}

/// ⌊2²⁴ / q⌋, to divide by q with a multiplication.
const BARRETT: u64 = 5039;
const BARRETT_SHIFT: u32 = 24;

/// Compress_d (FIPS 203, 4.7): `x` in `[0, q)` to `d` bits, the nearest
/// multiple of q / 2^d. Division by q is a multiplication, never the
/// processor's division, whose time depends on its operands.
#[inline(always)]
fn compress(x: u16, d: u32) -> u16 {
    let q = Q as u32;
    let dividend = u32::from(x) << d;
    let mut quotient = ((u64::from(dividend) * BARRETT) >> BARRETT_SHIFT) as u32;
    // The quotient is at most one too small. The remainder says by how
    // much to move it: one for that, and one more to round to nearest.
    let remainder = dividend - quotient * q;
    let half = q / 2;
    quotient += (half.wrapping_sub(remainder) >> 31) & 1;
    quotient += ((q + half).wrapping_sub(remainder) >> 31) & 1;
    (quotient & ((1 << d) - 1)) as u16
}

/// Decompress_d (FIPS 203, 4.8): `d` bits back to `[0, q)`.
#[inline(always)]
fn decompress(y: u16, d: u32) -> i16 {
    let dividend = u32::from(y) * Q as u32;
    let mut quotient = dividend >> d;
    // Round to nearest: the bit below the ones kept.
    quotient += (dividend >> (d - 1)) & 1;
    quotient as i16
}

/// One layer of the NTT on blocks of `2 · LEN` coefficients, each with the
/// next root. The length is a constant so that the compiler sees how often
/// the inner loop runs and that its two halves do not overlap.
#[inline(always)]
fn ntt_layer<const LEN: usize>(f: &mut Poly, k: &mut usize) {
    for block in f.chunks_exact_mut(2 * LEN) {
        let zeta = ZETAS[*k];
        *k += 1;
        let (low, high) = block.split_at_mut(LEN);
        for (a, b) in low.iter_mut().zip(high) {
            let t = montgomery(zeta, *b);
            *b = *a - t;
            *a += t;
        }
    }
}

/// NTT (FIPS 203, algorithm 9), in place. Coefficients below q in
/// absolute value on the way in; each of the seven layers lets them grow
/// by q, which a 16-bit number holds (8q is 26,632), and the end reduces
/// them.
fn ntt(f: &mut Poly) {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        unsafe { avx2::ntt(f) };
        return;
    }
    ntt_any(f);
}

wide! {
/// [`ntt`] in plain Rust.
fn ntt_any(f: &mut Poly) {
    let mut k = 1;
    ntt_layer::<128>(f, &mut k);
    ntt_layer::<64>(f, &mut k);
    ntt_layer::<32>(f, &mut k);
    ntt_layer::<16>(f, &mut k);
    ntt_layer::<8>(f, &mut k);
    ntt_layer::<4>(f, &mut k);
    ntt_layer::<2>(f, &mut k);
    reduce_all(f);
}
}

/// One layer of the inverse NTT, with the roots taken backwards.
#[inline(always)]
fn inverse_ntt_layer<const LEN: usize>(f: &mut Poly, k: &mut usize) {
    for block in f.chunks_exact_mut(2 * LEN) {
        let zeta = ZETAS[*k];
        *k -= 1;
        let (low, high) = block.split_at_mut(LEN);
        for (a, b) in low.iter_mut().zip(high) {
            let t = *a;
            *a = reduce(t + *b);
            *b = montgomery(zeta, *b - t);
        }
    }
}

/// NTT⁻¹ (FIPS 203, algorithm 10), in place, of a product of the NTT
/// domain: the 1/R the product carries is undone on the way. Any
/// coefficients on the way in (they are reduced first); below q in
/// absolute value on the way out.
fn inverse_ntt(f: &mut Poly) {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        unsafe { avx2::inverse_ntt(f) };
        return;
    }
    inverse_ntt_any(f);
}

wide! {
/// [`inverse_ntt`] in plain Rust.
fn inverse_ntt_any(f: &mut Poly) {
    reduce_all(f);
    let mut k = 127;
    inverse_ntt_layer::<2>(f, &mut k);
    inverse_ntt_layer::<4>(f, &mut k);
    inverse_ntt_layer::<8>(f, &mut k);
    inverse_ntt_layer::<16>(f, &mut k);
    inverse_ntt_layer::<32>(f, &mut k);
    inverse_ntt_layer::<64>(f, &mut k);
    inverse_ntt_layer::<128>(f, &mut k);
    for c in f.iter_mut() {
        *c = montgomery(INVERSE_NTT_SCALE, *c);
    }
}
}

wide! {
/// Adds the product of two polynomials of the NTT domain to `acc`
/// (MultiplyNTTs, FIPS 203, algorithm 11), divided by R. Both at most q
/// in absolute value; every call lets `acc` grow by 2q, so four calls (the
/// rank of ML-KEM-1024) on a polynomial that starts at zero stay within a
/// 16-bit number: 8q is 26,632.
fn add_product(acc: &mut Poly, a: &Poly, b: &Poly) {
    let pairs = acc
        .chunks_exact_mut(2)
        .zip(a.chunks_exact(2))
        .zip(b.chunks_exact(2));
    for (((acc, a), b), gamma) in pairs.zip(GAMMAS) {
        let high = montgomery(gamma, montgomery(a[1], b[1]));
        acc[0] += montgomery(a[0], b[0]) + high;
        acc[1] += montgomery(a[0], b[1]) + montgomery(a[1], b[0]);
    }
}
}

wide! {
fn add_to(acc: &mut Poly, b: &Poly) {
    for (a, b) in acc.iter_mut().zip(b) {
        *a += *b;
    }
}
}

/// Three bytes give two numbers.
const PER_BLOCK: usize = SHAKE128_RATE / 3 * 2;
/// Room for a whole block after the last coefficient but one: every number
/// is written where the next coefficient goes, and stays there only when
/// it is below q.
type Taken = [i16; N - 1 + PER_BLOCK];

/// Takes the coefficients a block of SHAKE128 output holds (SampleNTT,
/// FIPS 203, algorithm 7): every 12 bits that are a number below q, after
/// the `n` there are, which must be fewer than 256. Gives how many there
/// are now.
fn take(taken: &mut Taken, n: usize, block: &[u8; SHAKE128_RATE]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        return unsafe { avx2::take(taken, n, block) };
    }
    take_any(taken, n, block)
}

wide! {
/// [`take`] in plain Rust.
fn take_any(taken: &mut Taken, n: usize, block: &[u8; SHAKE128_RATE]) -> usize {
    let mut n = n;
    for (c, room) in block.chunks_exact(3).zip(0..) {
        // `n` was below 256, and it grew by two at most for each of the
        // three bytes before these.
        debug_assert!(n < N + 2 * room);
        let d1 = i16::from(c[0]) | (i16::from(c[1] & 0x0f) << 8);
        let d2 = i16::from(c[1] >> 4) | (i16::from(c[2]) << 4);
        taken[n] = d1;
        n += usize::from(d1 < Q);
        taken[n] = d2;
        n += usize::from(d2 < Q);
    }
    n
}
}

/// The NTTs and the sampling of the matrix with AVX2, sixteen
/// coefficients a register. The NTTs make the products, reductions and
/// sums of the plain code lane by lane, so they give exactly what it
/// gives; the sampling takes sixteen candidates from 24 bytes at a time,
/// those below q moved together by a shuffle looked up from which they
/// are. Tests below check both against the plain code.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_add_epi16, _mm256_and_si256, _mm256_blend_epi16,
        _mm256_blend_epi32, _mm256_castsi256_si128, _mm256_cmpgt_epi16, _mm256_extracti128_si256,
        _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_mulhi_epi16, _mm256_mullo_epi16,
        _mm256_packs_epi16, _mm256_permute2x128_si256, _mm256_permute4x64_epi64, _mm256_set1_epi16,
        _mm256_setr_epi8, _mm256_shuffle_epi8, _mm256_slli_epi64, _mm256_srai_epi16,
        _mm256_srli_epi16, _mm256_srli_epi64, _mm256_storeu_si256, _mm256_sub_epi16,
        _mm256_unpackhi_epi64, _mm256_unpacklo_epi64, _mm_loadu_si128, _mm_shuffle_epi8,
        _mm_storeu_si128,
    };

    use super::{Poly, Taken, INVERSE_NTT_SCALE, N, Q, Q_INVERSE, SHAKE128_RATE, ZETAS};

    /// The roots of one of the three narrowest layers (`len` 8, 4 or 2)
    /// for each group of 32 coefficients, in the order of the lanes that
    /// [`ntt`] and [`inverse_ntt`] give them, or each times q⁻¹ mod 2¹⁶
    /// where `qinv` is set.
    const fn narrow_zetas(len: usize, inverse: bool, qinv: bool) -> [[i16; 16]; 8] {
        // Which block of the group each lane belongs to.
        let lanes: [usize; 16] = match len {
            8 => [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1],
            4 => [0, 0, 0, 0, 2, 2, 2, 2, 1, 1, 1, 1, 3, 3, 3, 3],
            _ => [0, 0, 4, 4, 1, 1, 5, 5, 2, 2, 6, 6, 3, 3, 7, 7],
        };
        let per_group = 16 / len;
        let mut table = [[0; 16]; 8];
        let mut g = 0;
        while g < 8 {
            let mut i = 0;
            while i < 16 {
                let block = g * per_group + lanes[i];
                let zeta = if inverse {
                    ZETAS[N / len - 1 - block]
                } else {
                    ZETAS[N / (2 * len) + block]
                };
                table[g][i] = if qinv {
                    zeta.wrapping_mul(Q_INVERSE)
                } else {
                    zeta
                };
                i += 1;
            }
            g += 1;
        }
        table
    }

    /// The roots of layers 8, 4 and 2, then the same times q⁻¹.
    static FORWARD: [[[i16; 16]; 8]; 6] = [
        narrow_zetas(8, false, false),
        narrow_zetas(4, false, false),
        narrow_zetas(2, false, false),
        narrow_zetas(8, false, true),
        narrow_zetas(4, false, true),
        narrow_zetas(2, false, true),
    ];
    static INVERSE: [[[i16; 16]; 8]; 6] = [
        narrow_zetas(8, true, false),
        narrow_zetas(4, true, false),
        narrow_zetas(2, true, false),
        narrow_zetas(8, true, true),
        narrow_zetas(4, true, true),
        narrow_zetas(2, true, true),
    ];

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn load(at: *const i16) -> __m256i {
        _mm256_loadu_si256(at.cast())
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn put(at: *mut i16, v: __m256i) {
        _mm256_storeu_si256(at.cast(), v)
    }

    /// `montgomery(a, b)` in each lane, given `bq`, b·q⁻¹ mod 2¹⁶.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mul(a: __m256i, b: __m256i, bq: __m256i) -> __m256i {
        let m = _mm256_mullo_epi16(a, bq);
        _mm256_sub_epi16(
            _mm256_mulhi_epi16(a, b),
            _mm256_mulhi_epi16(m, _mm256_set1_epi16(Q)),
        )
    }

    /// `reduce(a)` in each lane.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn reduce(a: __m256i) -> __m256i {
        let quotient = _mm256_srai_epi16(_mm256_mulhi_epi16(a, _mm256_set1_epi16(20159)), 10);
        _mm256_sub_epi16(a, _mm256_mullo_epi16(quotient, _mm256_set1_epi16(Q)))
    }

    /// Broadcast root `k` and the same times q⁻¹.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn root(k: usize) -> (__m256i, __m256i) {
        (
            _mm256_set1_epi16(ZETAS[k]),
            _mm256_set1_epi16(ZETAS[k].wrapping_mul(Q_INVERSE)),
        )
    }

    /// A butterfly of the NTT: (a + b·ζ, a − b·ζ).
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn forward(a: __m256i, b: __m256i, (z, zq): (__m256i, __m256i)) -> (__m256i, __m256i) {
        let t = mul(b, z, zq);
        (_mm256_add_epi16(a, t), _mm256_sub_epi16(a, t))
    }

    /// A butterfly of the inverse: (reduce(a + b), (b − a)·ζ).
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn backward(a: __m256i, b: __m256i, (z, zq): (__m256i, __m256i)) -> (__m256i, __m256i) {
        (
            reduce(_mm256_add_epi16(a, b)),
            mul(_mm256_sub_epi16(b, a), z, zq),
        )
    }

    /// The low 128 bits of `x` and of `y`, then the high ones of each.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn halves(x: __m256i, y: __m256i) -> (__m256i, __m256i) {
        (
            _mm256_permute2x128_si256(x, y, 0x20),
            _mm256_permute2x128_si256(x, y, 0x31),
        )
    }

    /// The 64-bit words of `x` and `y` even, then odd.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn words(x: __m256i, y: __m256i) -> (__m256i, __m256i) {
        (_mm256_unpacklo_epi64(x, y), _mm256_unpackhi_epi64(x, y))
    }

    /// The 32-bit words of `x` and `y` even, then odd; its own inverse.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn pairs(x: __m256i, y: __m256i) -> (__m256i, __m256i) {
        (
            _mm256_blend_epi32(x, _mm256_slli_epi64(y, 32), 0xaa),
            _mm256_blend_epi32(_mm256_srli_epi64(x, 32), y, 0xaa),
        )
    }

    /// [`super::ntt`]. Layers 128 to 16 pair whole registers; layers 8 to
    /// 2 work on 32 coefficients in two registers, shuffled so that each
    /// pair of the layer lies in the same lane of the two.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    // `g` names the group's coefficients as well as its roots.
    #[allow(clippy::needless_range_loop)]
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ntt(f: &mut Poly) {
        let p = f.as_mut_ptr();
        let mut k = 1;
        let mut len = 128;
        while len >= 16 {
            for start in (0..N).step_by(2 * len) {
                let zeta = root(k);
                k += 1;
                for j in (start..start + len).step_by(16) {
                    let (a, b) = forward(load(p.add(j)), load(p.add(j + len)), zeta);
                    put(p.add(j), a);
                    put(p.add(j + len), b);
                }
            }
            len /= 2;
        }
        for g in 0..8 {
            let (x, y) = (load(p.add(32 * g)), load(p.add(32 * g + 16)));
            let zeta = |i: usize| {
                (
                    load(FORWARD[i][g].as_ptr()),
                    load(FORWARD[i + 3][g].as_ptr()),
                )
            };
            let (lo, hi) = halves(x, y);
            let (lo, hi) = forward(lo, hi, zeta(0));
            let (x, y) = halves(lo, hi);
            let (lo, hi) = words(x, y);
            let (lo, hi) = forward(lo, hi, zeta(1));
            let (x, y) = words(lo, hi);
            let (lo, hi) = pairs(x, y);
            let (lo, hi) = forward(lo, hi, zeta(2));
            let (x, y) = pairs(lo, hi);
            put(p.add(32 * g), reduce(x));
            put(p.add(32 * g + 16), reduce(y));
        }
    }

    /// [`super::inverse_ntt`]: the layers of [`ntt`] in reverse, then the
    /// scaling.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    // `g` names the group's coefficients as well as its roots.
    #[allow(clippy::needless_range_loop)]
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn inverse_ntt(f: &mut Poly) {
        let p = f.as_mut_ptr();
        for g in 0..8 {
            let (x, y) = (
                reduce(load(p.add(32 * g))),
                reduce(load(p.add(32 * g + 16))),
            );
            let zeta = |i: usize| {
                (
                    load(INVERSE[i][g].as_ptr()),
                    load(INVERSE[i + 3][g].as_ptr()),
                )
            };
            let (lo, hi) = pairs(x, y);
            let (lo, hi) = backward(lo, hi, zeta(2));
            let (x, y) = pairs(lo, hi);
            let (lo, hi) = words(x, y);
            let (lo, hi) = backward(lo, hi, zeta(1));
            let (x, y) = words(lo, hi);
            let (lo, hi) = halves(x, y);
            let (lo, hi) = backward(lo, hi, zeta(0));
            let (x, y) = halves(lo, hi);
            put(p.add(32 * g), x);
            put(p.add(32 * g + 16), y);
        }
        let mut len = 16;
        while len <= 128 {
            for block in 0..N / (2 * len) {
                let zeta = root(N / len - 1 - block);
                let start = block * 2 * len;
                for j in (start..start + len).step_by(16) {
                    let (a, b) = backward(load(p.add(j)), load(p.add(j + len)), zeta);
                    put(p.add(j), a);
                    put(p.add(j + len), b);
                }
            }
            len *= 2;
        }
        let scale = (
            _mm256_set1_epi16(INVERSE_NTT_SCALE),
            _mm256_set1_epi16(INVERSE_NTT_SCALE.wrapping_mul(Q_INVERSE)),
        );
        for j in (0..N).step_by(16) {
            put(p.add(j), mul(load(p.add(j)), scale.0, scale.1));
        }
    }

    /// For each set of eight candidates kept (bit i: the i-th is below q),
    /// the shuffle that moves their sixteen-bit lanes to the front.
    static GATHER: [[u8; 16]; 256] = {
        let mut table = [[0x80u8; 16]; 256];
        let mut kept = 0;
        while kept < 256 {
            let (mut i, mut to) = (0, 0);
            while i < 8 {
                if kept & (1 << i) != 0 {
                    table[kept][2 * to] = 2 * i as u8;
                    table[kept][2 * to + 1] = 2 * i as u8 + 1;
                    to += 1;
                }
                i += 1;
            }
            kept += 1;
        }
        table
    };

    /// Stores the candidates of `x` that `kept` names at `taken[n..]`, and
    /// gives how many there are now.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn store(taken: &mut Taken, n: usize, x: __m128i, kept: u32) -> usize {
        let shuffle = _mm_loadu_si128(GATHER[kept as usize].as_ptr().cast());
        // Eight lanes from `n` on: `Taken` has room for a whole block after
        // the last coefficient but one, as the plain code needs.
        assert!(n + 8 <= taken.len());
        _mm_storeu_si128(
            taken.as_mut_ptr().add(n).cast(),
            _mm_shuffle_epi8(x, shuffle),
        );
        n + kept.count_ones() as usize
    }

    /// [`super::take`].
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn take(
        taken: &mut Taken,
        mut n: usize,
        block: &[u8; SHAKE128_RATE],
    ) -> usize {
        // Each two candidates' three bytes, b0 b1 b2, into two sixteen-bit
        // lanes as b0 b1 and b1 b2, from a register whose low half holds
        // bytes 0 to 15 of the 24 and whose high half bytes 8 to 23.
        let spread = _mm256_setr_epi8(
            0, 1, 1, 2, 3, 4, 4, 5, 6, 7, 7, 8, 9, 10, 10, 11, 4, 5, 5, 6, 7, 8, 8, 9, 10, 11, 11,
            12, 13, 14, 14, 15,
        );
        let (low12, q) = (_mm256_set1_epi16(0x0fff), _mm256_set1_epi16(Q));
        for group in 0..SHAKE128_RATE / 24 {
            // The last 24 bytes are read as bytes 8 to 31 of the last 32.
            let v = if group < SHAKE128_RATE / 24 - 1 {
                let v = _mm256_loadu_si256(block.as_ptr().add(24 * group).cast());
                _mm256_permute4x64_epi64(v, 0b10_01_01_00)
            } else {
                let v = _mm256_loadu_si256(block.as_ptr().add(SHAKE128_RATE - 32).cast());
                _mm256_permute4x64_epi64(v, 0b11_10_10_01)
            };
            let v = _mm256_shuffle_epi8(v, spread);
            // Even lanes: the low twelve bits; odd lanes: the high twelve.
            let x = _mm256_blend_epi16(_mm256_and_si256(v, low12), _mm256_srli_epi16(v, 4), 0xaa);
            let below = _mm256_cmpgt_epi16(q, x);
            // A byte for each lane, each half's eight twice.
            let kept = _mm256_movemask_epi8(_mm256_packs_epi16(below, below)) as u32;
            n = store(taken, n, _mm256_castsi256_si128(x), kept & 0xff);
            n = store(
                taken,
                n,
                _mm256_extracti128_si256(x, 1),
                (kept >> 16) & 0xff,
            );
        }
        n
    }
}

/// A polynomial of the NTT domain from the output of SHAKE128 over the
/// seed and two indices. The seed is public, so how long this takes may
/// depend on what it reads.
fn sample_uniform(rho: &[u8; 32], j: u8, i: u8) -> Poly {
    let mut xof = shake128(&[rho, &[j, i]]);
    let mut taken = [0i16; N - 1 + PER_BLOCK];
    let mut n = 0;
    let mut block = [0u8; SHAKE128_RATE];
    while n < N {
        xof.squeeze(&mut block);
        n = take(&mut taken, n, &block);
    }
    let mut out = ZERO;
    out.copy_from_slice(&taken[..N]);
    out
}

/// The matrix Â of a seed: `a[i][j]` is its row `i`, column `j`.
fn matrix<const K: usize>(rho: &[u8; 32]) -> [Vector<K>; K] {
    let mut a = [[ZERO; K]; K];
    let mut entry = 0;
    if super::has_wide() {
        // Four entries at a time, on one permutation for the four.
        while entry + 4 <= K * K {
            let at = [0, 1, 2, 3].map(|k| [((entry + k) % K) as u8, ((entry + k) / K) as u8]);
            let mut xof = shake128x4(rho, [&at[0], &at[1], &at[2], &at[3]]);
            let mut taken = [[0i16; N - 1 + PER_BLOCK]; 4];
            let mut n = [0; 4];
            let mut blocks = [[0u8; SHAKE128_RATE]; 4];
            loop {
                xof.read(&mut blocks);
                for k in 0..4 {
                    if n[k] < N {
                        n[k] = take(&mut taken[k], n[k], &blocks[k]);
                    }
                }
                if n.iter().all(|&n| n >= N) {
                    break;
                }
                xof.next();
            }
            for (k, taken) in taken.iter().enumerate() {
                a[(entry + k) / K][(entry + k) % K].copy_from_slice(&taken[..N]);
            }
            entry += 4;
        }
    }
    for entry in entry..K * K {
        a[entry / K][entry % K] = sample_uniform(rho, (entry % K) as u8, (entry / K) as u8);
    }
    a
}

wide! {
/// SamplePolyCBD with η = 2 (FIPS 203, algorithm 8): each coefficient is
/// two bits added minus two bits added.
fn small(bytes: &[u8], out: &mut Poly) {
    for (pair, byte) in out.chunks_exact_mut(2).zip(bytes) {
        for (c, nibble) in pair.iter_mut().zip([byte & 0x0f, byte >> 4]) {
            let x = i16::from(nibble & 1) + i16::from((nibble >> 1) & 1);
            let y = i16::from((nibble >> 2) & 1) + i16::from(nibble >> 3);
            *c = x - y;
        }
    }
}
}

/// Polynomials with small coefficients, from SHAKE256 over a secret seed
/// and a counter (PRF, then SamplePolyCBD): the `n`th polynomial `out`
/// yields is that of counter `n`.
fn noise<'a>(seed: &[u8; 32], out: impl IntoIterator<Item = &'a mut Poly>) {
    let mut out = out.into_iter();
    let mut at = 0;
    if super::has_wide() {
        // Four at a time, on one permutation for the four; the last four
        // may run past the end, and those are dropped.
        loop {
            let four = [out.next(), out.next(), out.next(), out.next()];
            if four[0].is_none() {
                return;
            }
            let counters = [0, 1, 2, 3].map(|k| [(at + k) as u8]);
            let xof = shake256x4(
                seed,
                [&counters[0], &counters[1], &counters[2], &counters[3]],
            );
            let mut blocks = [[0u8; 128]; 4];
            xof.read(&mut blocks);
            for (out, block) in four.into_iter().zip(&blocks) {
                if let Some(out) = out {
                    small(block, out);
                }
            }
            for block in &mut blocks {
                wipe(block);
            }
            at += 4;
        }
    }
    for (at, out) in out.enumerate() {
        let mut bytes: [u8; 128] = shake256(&[seed, &[at as u8]]);
        small(&bytes, out);
        wipe(&mut bytes);
    }
}

wide! {
/// ByteEncode₁₂: 384 bytes for a polynomial.
fn encode12(f: &Poly, out: &mut [u8]) {
    for (pair, bytes) in f.chunks_exact(2).zip(out.chunks_exact_mut(3)) {
        let (a, b) = (canonical(pair[0]), canonical(pair[1]));
        bytes[0] = a as u8;
        bytes[1] = (a >> 8) as u8 | (b << 4) as u8;
        bytes[2] = (b >> 4) as u8;
    }
}
}

wide! {
/// ByteDecode₁₂, of a key the peer sent: `None` when a coefficient is not
/// below q (the modulus check of FIPS 203, section 7.2).
fn decode12(bytes: &[u8]) -> Option<Poly> {
    let mut f = ZERO;
    for (pair, bytes) in f.chunks_exact_mut(2).zip(bytes.chunks_exact(3)) {
        pair[0] = i16::from(bytes[0]) | (i16::from(bytes[1] & 0x0f) << 8);
        pair[1] = i16::from(bytes[1] >> 4) | (i16::from(bytes[2]) << 4);
        if pair[0] >= Q || pair[1] >= Q {
            return None;
        }
    }
    Some(f)
}
}

wide! {
/// Compress₁₀ then ByteEncode₁₀: 320 bytes for a polynomial.
fn compress10(f: &Poly, out: &mut [u8]) {
    for (four, bytes) in f.chunks_exact(4).zip(out.chunks_exact_mut(5)) {
        let c = [
            compress(canonical(four[0]), 10),
            compress(canonical(four[1]), 10),
            compress(canonical(four[2]), 10),
            compress(canonical(four[3]), 10),
        ];
        bytes[0] = c[0] as u8;
        bytes[1] = (c[0] >> 8) as u8 | (c[1] << 2) as u8;
        bytes[2] = (c[1] >> 6) as u8 | (c[2] << 4) as u8;
        bytes[3] = (c[2] >> 4) as u8 | (c[3] << 6) as u8;
        bytes[4] = (c[3] >> 2) as u8;
    }
}
}

wide! {
/// ByteDecode₁₀ then Decompress₁₀.
fn decompress10(bytes: &[u8]) -> Poly {
    let mut f = ZERO;
    for (four, b) in f.chunks_exact_mut(4).zip(bytes.chunks_exact(5)) {
        let b = [
            u16::from(b[0]),
            u16::from(b[1]),
            u16::from(b[2]),
            u16::from(b[3]),
            u16::from(b[4]),
        ];
        four[0] = decompress(b[0] | ((b[1] & 0x03) << 8), 10);
        four[1] = decompress((b[1] >> 2) | ((b[2] & 0x0f) << 6), 10);
        four[2] = decompress((b[2] >> 4) | ((b[3] & 0x3f) << 4), 10);
        four[3] = decompress((b[3] >> 6) | (b[4] << 2), 10);
    }
    f
}
}

wide! {
/// Compress₄ then ByteEncode₄: 128 bytes for a polynomial.
fn compress4(f: &Poly, out: &mut [u8]) {
    for (pair, byte) in f.chunks_exact(2).zip(out) {
        let (a, b) = (canonical(pair[0]), canonical(pair[1]));
        *byte = compress(a, 4) as u8 | (compress(b, 4) << 4) as u8;
    }
}
}

wide! {
/// ByteDecode₄ then Decompress₄.
fn decompress4(bytes: &[u8]) -> Poly {
    let mut f = ZERO;
    for (pair, byte) in f.chunks_exact_mut(2).zip(bytes) {
        pair[0] = decompress(u16::from(byte & 0x0f), 4);
        pair[1] = decompress(u16::from(byte >> 4), 4);
    }
    f
}
}

wide! {
/// Compress₁₁ then ByteEncode₁₁ (ML-KEM-1024): 352 bytes for a polynomial,
/// eight coefficients in eleven bytes.
fn compress11(f: &Poly, out: &mut [u8]) {
    for (eight, bytes) in f.chunks_exact(8).zip(out.chunks_exact_mut(11)) {
        let mut bits = 0u128;
        for (i, c) in eight.iter().enumerate() {
            bits |= u128::from(compress(canonical(*c), 11)) << (11 * i);
        }
        bytes.copy_from_slice(&bits.to_le_bytes()[..11]);
    }
}
}

wide! {
/// ByteDecode₁₁ then Decompress₁₁.
fn decompress11(bytes: &[u8]) -> Poly {
    let mut f = ZERO;
    for (eight, b) in f.chunks_exact_mut(8).zip(bytes.chunks_exact(11)) {
        let mut le = [0u8; 16];
        le[..11].copy_from_slice(b);
        let bits = u128::from_le_bytes(le);
        for (i, c) in eight.iter_mut().enumerate() {
            *c = decompress((bits >> (11 * i)) as u16 & 0x7ff, 11);
        }
    }
    f
}
}

wide! {
/// Compress₅ then ByteEncode₅ (ML-KEM-1024): 160 bytes for a polynomial,
/// eight coefficients in five bytes.
fn compress5(f: &Poly, out: &mut [u8]) {
    for (eight, bytes) in f.chunks_exact(8).zip(out.chunks_exact_mut(5)) {
        let mut bits = 0u64;
        for (i, c) in eight.iter().enumerate() {
            bits |= u64::from(compress(canonical(*c), 5)) << (5 * i);
        }
        bytes.copy_from_slice(&bits.to_le_bytes()[..5]);
    }
}
}

wide! {
/// ByteDecode₅ then Decompress₅.
fn decompress5(bytes: &[u8]) -> Poly {
    let mut f = ZERO;
    for (eight, b) in f.chunks_exact_mut(8).zip(bytes.chunks_exact(5)) {
        let mut le = [0u8; 8];
        le[..5].copy_from_slice(b);
        let bits = u64::from_le_bytes(le);
        for (i, c) in eight.iter_mut().enumerate() {
            *c = decompress((bits >> (5 * i)) as u16 & 0x1f, 5);
        }
    }
    f
}
}

/// u of a ciphertext for rank `K`: Compress then ByteEncode with d_u bits.
#[inline(always)]
fn compress_u<const K: usize>(f: &Poly, out: &mut [u8]) {
    if bits_u(K) == 11 {
        compress11(f, out)
    } else {
        compress10(f, out)
    }
}

#[inline(always)]
fn decompress_u<const K: usize>(bytes: &[u8]) -> Poly {
    if bits_u(K) == 11 {
        decompress11(bytes)
    } else {
        decompress10(bytes)
    }
}

/// v of a ciphertext for rank `K`, with d_v bits.
#[inline(always)]
fn compress_v<const K: usize>(f: &Poly, out: &mut [u8]) {
    if bits_v(K) == 5 {
        compress5(f, out)
    } else {
        compress4(f, out)
    }
}

#[inline(always)]
fn decompress_v<const K: usize>(bytes: &[u8]) -> Poly {
    if bits_v(K) == 5 {
        decompress5(bytes)
    } else {
        decompress4(bytes)
    }
}

wide! {
/// A 32-byte message as a polynomial: each bit is 0 or ⌈q/2⌋
/// (ByteDecode₁ then Decompress₁). The bit picks the value through a mask,
/// not a branch.
fn message_poly(m: &[u8; 32]) -> Poly {
    let mut f = ZERO;
    for (eight, byte) in f.chunks_exact_mut(8).zip(m) {
        for (bit, c) in eight.iter_mut().enumerate() {
            let mask = -i16::from((byte >> bit) & 1);
            *c = mask & ((Q + 1) / 2);
        }
    }
    f
}
}

wide! {
/// The message of a polynomial: one bit a coefficient, set when it is
/// nearer to q/2 than to 0 (Compress₁ then ByteEncode₁).
fn poly_message(f: &Poly) -> [u8; 32] {
    let mut m = [0u8; 32];
    for (eight, byte) in f.chunks_exact(8).zip(&mut m) {
        for (bit, c) in eight.iter().enumerate() {
            *byte |= (compress(canonical(*c), 1) as u8) << bit;
        }
    }
    m
}
}

fn wipe_vector<const K: usize>(v: &mut Vector<K>) {
    for p in v {
        wipe(p);
    }
}

/// K-PKE.Encrypt (FIPS 203, algorithm 14): the message `m` to the key
/// `(t, a)` with the randomness `r`.
fn encrypt<const K: usize, const CT: usize>(
    t: &Vector<K>,
    a: &[Vector<K>; K],
    m: &[u8; 32],
    r: &[u8; 32],
) -> [u8; CT] {
    const { assert!(CT == ciphertext_bytes(K)) };
    let ubytes = 32 * bits_u(K) as usize;
    let (mut y, mut e1, mut e2) = ([ZERO; K], [ZERO; K], ZERO);
    // The counters of FIPS 203: y, then e₁, then e₂.
    noise(
        r,
        y.iter_mut()
            .chain(e1.iter_mut())
            .chain(core::iter::once(&mut e2)),
    );
    for y in &mut y {
        ntt(y);
    }
    let mut c = [0u8; CT];
    // u = NTT⁻¹(Âᵀ ∘ ŷ) + e₁
    for i in 0..K {
        let mut u = ZERO;
        for j in 0..K {
            add_product(&mut u, &a[j][i], &y[j]);
        }
        inverse_ntt(&mut u);
        add_to(&mut u, &e1[i]);
        compress_u::<K>(&u, &mut c[ubytes * i..ubytes * (i + 1)]);
        wipe(&mut u);
    }
    // v = NTT⁻¹(t̂ᵀ ∘ ŷ) + e₂ + μ
    let mut v = ZERO;
    for i in 0..K {
        add_product(&mut v, &t[i], &y[i]);
    }
    inverse_ntt(&mut v);
    add_to(&mut v, &e2);
    let mut mu = message_poly(m);
    add_to(&mut v, &mu);
    compress_v::<K>(&v, &mut c[ubytes * K..]);
    wipe_vector(&mut e1);
    wipe(&mut e2);
    wipe(&mut mu);
    wipe(&mut v);
    wipe_vector(&mut y);
    c
}

/// A decapsulation key, with what a decapsulation needs of its
/// encapsulation key kept ready. Wiped when dropped.
pub(crate) struct Key<const K: usize, const EK: usize, const CT: usize> {
    /// ŝ: the secret.
    s: Vector<K>,
    /// t̂ and Â: the encapsulation key, as numbers.
    t: Vector<K>,
    a: [Vector<K>; K],
    /// The encapsulation key as the peer gets it, and its SHA3-256.
    encaps_key: [u8; EK],
    hash: [u8; 32],
    /// What a ciphertext that does not decrypt is answered from.
    z: [u8; 32],
}

/// An ML-KEM-768 decapsulation key.
pub(crate) type DecapsKey = Key<3, ENCAPS_KEY, CIPHERTEXT>;
/// An ML-KEM-1024 decapsulation key.
pub(crate) type DecapsKey1024 = Key<4, ENCAPS_KEY_1024, CIPHERTEXT_1024>;

impl<const K: usize, const EK: usize, const CT: usize> Key<K, EK, CT> {
    /// ML-KEM.KeyGen_internal (FIPS 203, algorithm 16), from 64 random
    /// bytes: `d` then `z`.
    pub(crate) fn generate(mut seed: [u8; 64]) -> Box<Self> {
        const { assert!(EK == encaps_key_bytes(K) && CT == ciphertext_bytes(K)) };
        let mut g = sha3_512(&[&seed[..32], &[K as u8]]);
        let rho: [u8; 32] = g[..32].try_into().expect("32 of 64 bytes");
        // ρ is the last 32 bytes of the encapsulation key, sent to the
        // peer: the matrix sampled from it may take its time.
        super::ct::public(&rho);
        let mut sigma: [u8; 32] = g[32..].try_into().expect("32 of 64 bytes");
        // On the heap from the start: 9 or 15 KiB, and a move would leave
        // a copy of the secret behind.
        let mut key = Box::new(Self {
            s: [ZERO; K],
            t: [ZERO; K],
            a: matrix(&rho),
            encaps_key: [0; EK],
            hash: [0; 32],
            z: seed[32..].try_into().expect("32 of 64 bytes"),
        });
        let mut e = [ZERO; K];
        // The counters of FIPS 203: s, then e.
        noise(&sigma, key.s.iter_mut().chain(e.iter_mut()));
        for s in &mut key.s {
            ntt(s);
        }
        // t̂ = Â ∘ ŝ + ê
        for i in 0..K {
            let mut t = ZERO;
            for j in 0..K {
                add_product(&mut t, &key.a[i][j], &key.s[j]);
            }
            ntt(&mut e[i]);
            for (t, e) in t.iter_mut().zip(&e[i]) {
                // The products carry 1/R: times R, then the noise.
                *t = canonical(montgomery(R_SQUARED, *t) + *e) as i16;
            }
            encode12(&t, &mut key.encaps_key[384 * i..384 * (i + 1)]);
            key.t[i] = t;
        }
        wipe_vector(&mut e);
        key.encaps_key[384 * K..].copy_from_slice(&rho);
        key.hash = sha3_256(&[&key.encaps_key]);
        wipe(&mut seed);
        wipe(&mut g);
        wipe(&mut sigma);
        key
    }

    /// The encapsulation key: what the peer is sent.
    pub(crate) fn encaps_key(&self) -> &[u8; EK] {
        &self.encaps_key
    }

    /// ML-KEM.Decaps_internal (FIPS 203, algorithm 18). A ciphertext that
    /// was not made for this key gives a secret all the same, one nobody
    /// else arrives at, in the same time.
    pub(crate) fn decapsulate(&self, c: &[u8; CT]) -> [u8; SHARED] {
        const { assert!(CT == ciphertext_bytes(K)) };
        let ubytes = 32 * bits_u(K) as usize;
        // K-PKE.Decrypt: w = v − NTT⁻¹(ŝᵀ ∘ NTT(u))
        let mut product = ZERO;
        for i in 0..K {
            let mut u = decompress_u::<K>(&c[ubytes * i..ubytes * (i + 1)]);
            ntt(&mut u);
            add_product(&mut product, &self.s[i], &u);
        }
        inverse_ntt(&mut product);
        let mut w = decompress_v::<K>(&c[ubytes * K..]);
        for (w, p) in w.iter_mut().zip(&product) {
            *w -= *p;
        }
        let mut m = poly_message(&w);
        wipe(&mut product);
        wipe(&mut w);

        let mut g = sha3_512(&[&m, &self.hash]);
        let mut r: [u8; 32] = g[32..].try_into().expect("32 of 64 bytes");
        let mut rejected: [u8; SHARED] = shake256(&[&self.z, c]);
        // Encrypt again: only the ciphertext made from this message, with
        // this randomness, is taken.
        let again: [u8; CT] = encrypt(&self.t, &self.a, &m, &r);
        let mut differ = 0u8;
        for (a, b) in again.iter().zip(c) {
            differ |= a ^ b;
        }
        // All ones when the two are equal, zero otherwise. The compiler
        // is kept from knowing what `differ` came from, so that it has no
        // reason to make the selection below a branch on a secret.
        let differ = core::hint::black_box(differ);
        let equal = ((u16::from(differ).wrapping_sub(1)) >> 8) as u8;
        let mut shared = [0u8; SHARED];
        for ((out, k), no) in shared.iter_mut().zip(&g[..32]).zip(&rejected) {
            *out = (k & equal) | (no & !equal);
        }
        wipe(&mut r);
        wipe(&mut m);
        wipe(&mut g);
        wipe(&mut rejected);
        shared
    }
}

/// The decapsulation key as FIPS 203 writes it (ŝ, the encapsulation key,
/// its hash, z), which the standard's test vectors use; a handshake never
/// stores or sends one. (The tests that use them are giong-tls'; the copy
/// of this file in giong-quic has them unused.)
#[cfg(any(test, fuzzing))]
#[allow(dead_code)]
impl<const K: usize, const EK: usize, const CT: usize> Key<K, EK, CT> {
    pub(crate) const BYTES: usize = 384 * K + EK + 64;

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![0; 384 * K];
        for (s, bytes) in self.s.iter().zip(out.chunks_exact_mut(384)) {
            encode12(s, bytes);
        }
        out.extend_from_slice(&self.encaps_key);
        out.extend_from_slice(&self.hash);
        out.extend_from_slice(&self.z);
        out
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Box<Self> {
        assert_eq!(bytes.len(), Self::BYTES);
        let (s, rest) = bytes.split_at(384 * K);
        let (encaps_key, rest) = rest.split_at(EK);
        let poly = |bytes: &[u8], i: usize| decode12(&bytes[384 * i..384 * (i + 1)]).unwrap();
        let rho: [u8; 32] = encaps_key[384 * K..].try_into().unwrap();
        Box::new(Self {
            s: std::array::from_fn(|i| poly(s, i)),
            t: std::array::from_fn(|i| poly(encaps_key, i)),
            a: matrix(&rho),
            encaps_key: encaps_key.try_into().unwrap(),
            hash: rest[..32].try_into().unwrap(),
            z: rest[32..].try_into().unwrap(),
        })
    }
}

/// For the constant-time check (`ct.rs`): the secret half of the key
/// marked secret, the rest (t̂, Â, the encapsulation key, its hash) public.
#[cfg(test)]
impl<const K: usize, const EK: usize, const CT: usize> Key<K, EK, CT> {
    pub(crate) fn mark_secret_for_tests(&mut self) {
        super::ct::valgrind::secret(&self.s);
        super::ct::valgrind::secret(&self.z);
    }
}

impl<const K: usize, const EK: usize, const CT: usize> Drop for Key<K, EK, CT> {
    fn drop(&mut self) {
        wipe_vector(&mut self.s);
        wipe(&mut self.z);
    }
}

/// ML-KEM.Encaps_internal (FIPS 203, algorithm 17) to the key a peer sent,
/// with 32 random bytes: the ciphertext to send back and the shared
/// secret. `None` when the key is not one: the wrong length, or a
/// coefficient that is not below q.
pub(crate) fn encapsulate(
    encaps_key: &[u8],
    m: [u8; 32],
) -> Option<([u8; CIPHERTEXT], [u8; SHARED])> {
    encapsulate_rank::<3, CIPHERTEXT>(encaps_key, m)
}

/// The same with ML-KEM-1024.
pub(crate) fn encapsulate1024(
    encaps_key: &[u8],
    m: [u8; 32],
) -> Option<([u8; CIPHERTEXT_1024], [u8; SHARED])> {
    encapsulate_rank::<4, CIPHERTEXT_1024>(encaps_key, m)
}

fn encapsulate_rank<const K: usize, const CT: usize>(
    encaps_key: &[u8],
    mut m: [u8; 32],
) -> Option<([u8; CT], [u8; SHARED])> {
    if encaps_key.len() != encaps_key_bytes(K) {
        return None;
    }
    let mut t = [ZERO; K];
    for (i, t) in t.iter_mut().enumerate() {
        *t = decode12(&encaps_key[384 * i..384 * (i + 1)])?;
    }
    let rho: [u8; 32] = encaps_key[384 * K..].try_into().expect("32 bytes left");
    let a = matrix(&rho);
    let hash = sha3_256(&[encaps_key]);
    let mut g = sha3_512(&[&m, &hash]);
    let mut r: [u8; 32] = g[32..].try_into().expect("32 of 64 bytes");
    let c = encrypt(&t, &a, &m, &r);
    let shared: [u8; SHARED] = g[..32].try_into().expect("32 of 64 bytes");
    wipe(&mut m);
    wipe(&mut g);
    wipe(&mut r);
    Some((c, shared))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every value of the field against the definitions of FIPS 203 with
    /// plain division.
    /// The AVX2 NTTs give what the plain ones give, bit for bit.
    #[test]
    fn wide_ntts_match_plain() {
        if !super::super::has_wide() {
            return;
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let rounds = if cfg!(miri) { 2 } else { 2000 };
        for _ in 0..rounds {
            // Below q in absolute value for the NTT, anything for the
            // inverse.
            let f: Poly = std::array::from_fn(|_| (next() % (2 * Q as u64 - 1)) as i16 - (Q - 1));
            let (mut a, mut b) = (f, f);
            ntt(&mut a);
            super::super::portable(|| ntt(&mut b));
            assert_eq!(a, b);
            let g: Poly = std::array::from_fn(|_| next() as i16);
            let (mut a, mut b) = (g, g);
            inverse_ntt(&mut a);
            super::super::portable(|| inverse_ntt(&mut b));
            assert_eq!(a, b);
        }
    }

    /// The AVX2 sampling keeps the numbers the plain one keeps, in the
    /// same places, and says the same count.
    #[test]
    fn wide_sampling_matches_plain() {
        if !super::super::has_wide() {
            return;
        }
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let rounds = if cfg!(miri) { 2 } else { 2000 };
        for round in 0..rounds {
            let mut block = [0u8; SHAKE128_RATE];
            for byte in block.iter_mut() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *byte = (seed >> 24) as u8;
            }
            // Some blocks with every candidate kept, some with none.
            if round % 50 == 1 {
                block = [0; SHAKE128_RATE];
            }
            if round % 50 == 2 {
                block = [0xff; SHAKE128_RATE];
            }
            for start in [0, 1, 100, 200, 250, 255] {
                let mut a = [0i16; N - 1 + PER_BLOCK];
                let mut b = a;
                let n = take(&mut a, start, &block);
                assert_eq!(n, super::super::portable(|| take(&mut b, start, &block)));
                assert_eq!(a[..n], b[..n]);
            }
        }
    }

    #[test]
    fn compression_is_the_rounding_of_the_standard() {
        let q = Q as u64;
        for d in [1u32, 4, 5, 10, 11] {
            for x in 0..Q as u16 {
                // ⌈(2^d / q) · x⌋ mod 2^d, halves rounding up.
                let exact = ((2 * (u64::from(x) << d) + q) / (2 * q)) % (1 << d);
                assert_eq!(u64::from(compress(x, d)), exact, "Compress_{d}({x})");
            }
            for y in 0..1u16 << d {
                // ⌈(q / 2^d) · y⌋
                let exact = (2 * q * u64::from(y) + (1 << d)) >> (d + 1);
                assert_eq!(decompress(y, d) as u64, exact, "Decompress_{d}({y})");
                assert_eq!(compress(decompress(y, d) as u16, d), y);
            }
        }
    }

    /// `a` modulo q, the slow way.
    fn modulo(a: i64) -> i64 {
        a.rem_euclid(i64::from(Q))
    }

    /// Every 16-bit number: `reduce` stays within `[0, q]` and `canonical`
    /// within `[0, q)`, both congruent to what they were given.
    #[test]
    fn reductions_of_every_number_are_right() {
        for a in i16::MIN..=i16::MAX {
            let r = reduce(a);
            assert!((0..=Q).contains(&r), "reduce({a}) = {r}");
            assert_eq!(modulo(r.into()), modulo(a.into()), "reduce({a})");
            let c = canonical(a);
            assert!(c < Q as u16, "canonical({a}) = {c}");
            assert_eq!(i64::from(c), modulo(a.into()), "canonical({a})");
        }
    }

    /// Montgomery products over the whole range they are used on: one
    /// factor at most q in absolute value, the other any 16-bit number.
    #[test]
    fn montgomery_products_are_products_divided_by_r() {
        // Every `a` when the test is cheap; under Miri a few.
        let step = if cfg!(miri) { 2731 } else { 1 };
        for a in (-Q..=Q).step_by(step) {
            for b in (i16::MIN..=i16::MAX).step_by(if cfg!(miri) { 4099 } else { 61 }) {
                let r = montgomery(a, b);
                assert!((-Q..=Q).contains(&r), "montgomery({a}, {b}) = {r}");
                // r · R = a · b modulo q
                let (a, b, r) = (i64::from(a), i64::from(b), i64::from(r));
                assert_eq!(modulo(r << 16), modulo(a * b), "montgomery({a}, {b})");
            }
        }
        for b in [i16::MIN, -Q, -1, 0, 1, Q, i16::MAX] {
            for a in [-Q, Q] {
                let r = i64::from(montgomery(a, b));
                assert!(r.abs() <= i64::from(Q));
                assert_eq!(modulo(r << 16), modulo(i64::from(a) * i64::from(b)));
            }
        }
        assert_eq!((i64::from(Q_INVERSE) * i64::from(Q)) & 0xffff, 1);
        assert_eq!(R_SQUARED, 1353);
        // INVERSE_NTT_SCALE · 128 = R² modulo q
        assert_eq!(modulo(i64::from(INVERSE_NTT_SCALE) * 128), 1353);
    }

    /// The tables against the values FIPS 203 prints (appendix A), once
    /// out of Montgomery form.
    #[test]
    fn the_roots_are_those_of_the_standard() {
        let plain = |table: &[i16]| -> Vec<u16> {
            table.iter().map(|z| canonical(montgomery(*z, 1))).collect()
        };
        let (zetas, gammas) = (plain(&ZETAS), plain(&GAMMAS));
        assert_eq!(zetas[..8], [1, 1729, 2580, 3289, 2642, 630, 1897, 848]);
        assert_eq!(zetas[64..68], [17, 2761, 583, 2649]);
        assert_eq!(
            zetas[120..],
            [1722, 1212, 1874, 1029, 2110, 2935, 885, 2154]
        );
        assert_eq!(gammas[..8], [17, 3312, 2761, 568, 583, 2746, 2649, 680]);
        for i in 0..64 {
            assert_eq!(gammas[2 * i], zetas[64 + i]);
            assert_eq!(gammas[2 * i + 1], Q as u16 - zetas[64 + i]);
        }
        // Each is the representative nearest zero.
        assert!(ZETAS.iter().chain(&GAMMAS).all(|z| z.abs() <= Q / 2));
    }

    fn pattern(seed: u16) -> Poly {
        let mut f = ZERO;
        for (i, c) in f.iter_mut().enumerate() {
            *c = ((i as u32 * 2971 + u32::from(seed) * 811 + 5) % Q as u32) as i16;
        }
        f
    }

    fn canonical_all(f: &Poly) -> Vec<u16> {
        f.iter().map(|c| canonical(*c)).collect()
    }

    /// The product in the NTT domain, brought back, is the product of the
    /// polynomials modulo X²⁵⁶ + 1, worked out the slow way; and so is the
    /// sum of four, the most `add_product` is asked for.
    #[test]
    fn products_of_the_ntt_domain_are_products_of_polynomials() {
        let q = Q as u64;
        let slow = |f: &Poly, g: &Poly| {
            let mut out = [0u64; N];
            for i in 0..N {
                for j in 0..N {
                    let p = u64::from(canonical(f[i])) * u64::from(canonical(g[j])) % q;
                    if i + j < N {
                        out[i + j] = (out[i + j] + p) % q;
                    } else {
                        out[i + j - N] = (out[i + j - N] + q - p) % q;
                    }
                }
            }
            out
        };
        let pairs = [
            (pattern(1), pattern(2)),
            (pattern(3), [Q - 1; N]),
            ([Q - 1; N], [Q - 1; N]),
            ([Q - 1; N], [Q - 1; N]),
        ];
        let mut sum = ZERO;
        let mut slow_sum = [0u64; N];
        for (f, g) in &pairs {
            let (mut a, mut b) = (*f, *g);
            ntt(&mut a);
            ntt(&mut b);
            let mut c = ZERO;
            add_product(&mut c, &a, &b);
            add_product(&mut sum, &a, &b);
            inverse_ntt(&mut c);
            let expected = slow(f, g);
            assert!(canonical_all(&c)
                .iter()
                .zip(expected)
                .all(|(c, s)| u64::from(*c) == s));
            for (sum, e) in slow_sum.iter_mut().zip(expected) {
                *sum = (*sum + e) % q;
            }
        }
        inverse_ntt(&mut sum);
        assert!(canonical_all(&sum)
            .iter()
            .zip(slow_sum)
            .all(|(c, s)| u64::from(*c) == s));
    }

    #[test]
    fn encodings_decode_to_what_was_encoded() {
        let f = pattern(3);
        let mut bytes = [0u8; 384];
        encode12(&f, &mut bytes);
        assert_eq!(decode12(&bytes), Some(f));
        // Any representative of a coefficient encodes as the one in [0, q).
        let mut loose = f;
        loose[0] -= Q;
        loose[1] += 2 * Q;
        let mut same = [0u8; 384];
        encode12(&loose, &mut same);
        assert_eq!(same, bytes);
        // A coefficient of q, or more, is refused.
        bytes[0] = 0x01;
        bytes[1] = (bytes[1] & 0xf0) | 0x0d; // 0xd01 = 3329
        assert_eq!(decode12(&bytes), None);
        bytes[1] |= 0x0f;
        bytes[0] = 0xff;
        assert_eq!(decode12(&bytes), None);

        let mut c10 = [0u8; 320];
        compress10(&f, &mut c10);
        let back = decompress10(&c10);
        let mut again = [0u8; 320];
        compress10(&back, &mut again);
        assert_eq!(c10, again);
        // Rounding to 10 bits moves a coefficient by at most ⌈q / 2¹¹⌉.
        for (a, b) in f.iter().zip(&back) {
            let d = canonical(a - b).min(canonical(b - a));
            assert!(d <= 2, "{a} came back as {b}");
        }
        let mut c4 = [0u8; 128];
        compress4(&f, &mut c4);
        let mut again = [0u8; 128];
        compress4(&decompress4(&c4), &mut again);
        assert_eq!(c4, again);

        let mut c11 = [0u8; 352];
        compress11(&f, &mut c11);
        let back = decompress11(&c11);
        let mut again = [0u8; 352];
        compress11(&back, &mut again);
        assert_eq!(c11, again);
        for (a, b) in f.iter().zip(&back) {
            let d = canonical(a - b).min(canonical(b - a));
            assert!(d <= 1, "{a} came back as {b}");
        }
        // Each coefficient lands in its own eleven bits, little end first.
        let mut one = ZERO;
        one[1] = decompress(0x7ff, 11);
        compress11(&one, &mut c11);
        assert_eq!(c11[..3], [0x00, 0xf8, 0x3f]);
        let mut c5 = [0u8; 160];
        compress5(&f, &mut c5);
        let mut again = [0u8; 160];
        compress5(&decompress5(&c5), &mut again);
        assert_eq!(c5, again);
        let mut one = ZERO;
        one[1] = decompress(0x1f, 5);
        compress5(&one, &mut c5);
        assert_eq!(c5[..2], [0xe0, 0x03]);

        let m: [u8; 32] = std::array::from_fn(|i| (i * 37 + 11) as u8);
        assert_eq!(poly_message(&message_poly(&m)), m);
    }

    fn seed64(n: u8) -> [u8; 64] {
        std::array::from_fn(|i| (i as u8).wrapping_mul(31).wrapping_add(n))
    }

    #[test]
    fn both_sides_arrive_at_the_same_secret() {
        for n in 0..if cfg!(miri) { 1 } else { 20 } {
            let key = DecapsKey::generate(seed64(n));
            let m = [n ^ 0x5a; 32];
            let (c, shared) = encapsulate(key.encaps_key(), m).unwrap();
            assert_eq!(key.decapsulate(&c), shared);
            // Another key, or another message, gives another secret.
            let other = DecapsKey::generate(seed64(n + 100));
            assert_ne!(other.decapsulate(&c), shared);
            let (c2, shared2) = encapsulate(key.encaps_key(), [n ^ 0xa5; 32]).unwrap();
            assert_ne!(c2, c);
            assert_ne!(shared2, shared);
        }
    }

    /// A changed ciphertext is answered with the secret derived from `z`
    /// and that ciphertext (implicit rejection), never with an error and
    /// never with the secret of the ciphertext it was made from.
    #[test]
    fn a_changed_ciphertext_gives_the_rejection_secret() {
        let seed = seed64(7);
        let key = DecapsKey::generate(seed);
        let (c, shared) = encapsulate(key.encaps_key(), [3; 32]).unwrap();
        for at in [0, 1, 319, 320, 959, 960, 1087] {
            let mut bad = c;
            bad[at] ^= 0x04;
            let got = key.decapsulate(&bad);
            assert_ne!(got, shared, "byte {at}");
            let expected: [u8; 32] = shake256(&[&seed[32..], &bad]);
            assert_eq!(got, expected, "byte {at}");
        }
    }

    /// The code for processors with AVX2 and the code for any processor
    /// make the same keys, ciphertexts and secrets, rejections included.
    /// (Where the processor has no AVX2 this compares one code with
    /// itself; the vectors in `pq_referee` judge it there.)
    #[test]
    fn both_codes_give_the_same_bytes() {
        for n in 0..if cfg!(miri) { 1 } else { 50 } {
            let run = || {
                let key = DecapsKey::generate(seed64(n));
                let (c, shared) = encapsulate(key.encaps_key(), [n ^ 0x3c; 32]).unwrap();
                let mut bad = c;
                bad[usize::from(n) * 21] ^= 0x10;
                let rejected = key.decapsulate(&bad);
                assert_eq!(key.decapsulate(&c), shared);
                (key.to_bytes(), c, shared, rejected)
            };
            assert!(run() == super::super::portable(run), "seed {n}");
        }
    }

    /// The matrix sampled four entries at a time is the matrix sampled an
    /// entry at a time, and so is the noise.
    #[test]
    fn samples_four_at_a_time_are_the_samples_one_at_a_time() {
        for n in 0..if cfg!(miri) { 1 } else { 40 } {
            let seed: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(13) ^ n);
            let a: [Vector<3>; 3] = matrix(&seed);
            let wider: [Vector<4>; 4] = matrix(&seed);
            assert!(wider == super::super::portable(|| matrix(&seed)));
            for (i, row) in wider.iter().enumerate() {
                for (j, entry) in row.iter().enumerate() {
                    assert!(entry == &sample_uniform(&seed, j as u8, i as u8));
                }
            }
            for (i, row) in a.iter().enumerate() {
                for (j, entry) in row.iter().enumerate() {
                    assert!(
                        entry == &sample_uniform(&seed, j as u8, i as u8),
                        "{n} {i} {j}"
                    );
                }
            }
            assert!(a == super::super::portable(|| matrix::<3>(&seed)));
            let sample = || {
                let mut out = [ZERO; 7];
                let [a, b, c, d, e, f, g] = &mut out;
                noise(&seed, [a, b, c, d, e, f, g]);
                out
            };
            let (wide, any) = (sample(), super::super::portable(sample));
            assert!(wide == any, "noise of {n}");
            for (counter, poly) in any.iter().enumerate() {
                let bytes: [u8; 128] = shake256(&[&seed, &[counter as u8]]);
                let mut expected = ZERO;
                small(&bytes, &mut expected);
                assert!(poly == &expected);
                assert!(poly.iter().all(|c| (-2..=2).contains(c)));
            }
        }
    }

    #[test]
    fn keys_that_are_not_keys_are_refused() {
        let key = DecapsKey::generate(seed64(1));
        let good = *key.encaps_key();
        assert!(encapsulate(&good, [0; 32]).is_some());
        assert!(encapsulate(&good[..ENCAPS_KEY - 1], [0; 32]).is_none());
        assert!(encapsulate(&[], [0; 32]).is_none());
        let mut long = good.to_vec();
        long.push(0);
        assert!(encapsulate(&long, [0; 32]).is_none());
        // A coefficient of 0xfff, in each of the three polynomials.
        for poly in 0..3 {
            let mut bad = good;
            bad[384 * poly] = 0xff;
            bad[384 * poly + 1] |= 0x0f;
            assert!(encapsulate(&bad, [0; 32]).is_none(), "polynomial {poly}");
        }
        // Any seed for the matrix is a key.
        let mut other = good;
        other[ENCAPS_KEY - 1] ^= 1;
        assert!(encapsulate(&other, [0; 32]).is_some());
    }

    #[test]
    fn both_sides_arrive_at_the_same_secret_with_ml_kem_1024() {
        assert_eq!((ENCAPS_KEY_1024, CIPHERTEXT_1024), (1568, 1568));
        assert_eq!((ENCAPS_KEY, CIPHERTEXT), (1184, 1088));
        for n in 0..if cfg!(miri) { 1 } else { 20 } {
            let seed = seed64(n);
            let key = DecapsKey1024::generate(seed);
            let (c, shared) = encapsulate1024(key.encaps_key(), [n ^ 0x5a; 32]).unwrap();
            assert_eq!(key.decapsulate(&c), shared);
            let other = DecapsKey1024::generate(seed64(n + 100));
            assert_ne!(other.decapsulate(&c), shared);
            // The same seed makes another key at another rank.
            assert_ne!(
                key.encaps_key()[..1184],
                DecapsKey::generate(seed).encaps_key()[..]
            );
            // Implicit rejection, in u and in v.
            for at in [0, 351, 1407, 1408, 1567] {
                let mut bad = c;
                bad[at] ^= 0x02;
                let expected: [u8; 32] = shake256(&[&seed[32..], &bad]);
                assert_eq!(key.decapsulate(&bad), expected, "byte {at}");
            }
            let run = || {
                let key = DecapsKey1024::generate(seed64(n));
                let (c, shared) = encapsulate1024(key.encaps_key(), [n; 32]).unwrap();
                assert_eq!(key.decapsulate(&c), shared);
                (key.to_bytes(), c, shared)
            };
            assert!(run() == super::super::portable(run), "seed {n}");
        }
        let key = DecapsKey1024::generate(seed64(1));
        let good = *key.encaps_key();
        assert!(encapsulate1024(&good[..1567], [0; 32]).is_none());
        assert!(encapsulate1024(&key.encaps_key()[..1184], [0; 32]).is_none());
        assert!(encapsulate(&good, [0; 32]).is_none());
        for poly in 0..4 {
            let mut bad = good;
            bad[384 * poly] = 0xff;
            bad[384 * poly + 1] |= 0x0f;
            assert!(
                encapsulate1024(&bad, [0; 32]).is_none(),
                "polynomial {poly}"
            );
        }
        let back = DecapsKey1024::from_bytes(&key.to_bytes());
        assert_eq!(back.encaps_key(), key.encaps_key());
    }
}
