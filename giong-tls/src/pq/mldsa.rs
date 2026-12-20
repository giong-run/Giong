//! ML-DSA signature verification (FIPS 204), for the three parameter sets
//! ML-DSA-44, ML-DSA-65 and ML-DSA-87: what a certificate signed with a
//! post-quantum key needs, since *ring* has none. Key generation and
//! signing are in [`mldsa_sign`](super::mldsa_sign), which builds on what
//! is here.
//!
//! Verification reads nothing secret: the public key, the message and the
//! signature are all public, so this code may branch on them and take as
//! long as they make it take.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

use super::sha3::{shake128, shake128x4, shake256, shake256_reader, SHAKE128_RATE};

/// The coefficients of a polynomial.
pub(super) const N: usize = 256;
/// The modulus: 2²³ − 2¹³ + 1.
pub(super) const Q: i32 = 8_380_417;
/// q⁻¹ mod 2³², for Montgomery reduction.
const QINV: i32 = 58_728_449;
/// The bits dropped from t (`t1` is t without its `D` low bits).
pub(super) const D: u32 = 13;

pub(super) type Poly = [i32; N];
pub(super) const ZERO: Poly = [0; N];

/// The most rows (k) and columns (l) of the three parameter sets.
pub(super) const MAX_K: usize = 8;
pub(super) const MAX_L: usize = 7;

/// One parameter set (FIPS 204, table 1).
#[derive(Debug)]
pub(crate) struct Params {
    /// Rows of the matrix A.
    pub(super) k: usize,
    /// Columns of the matrix A.
    pub(super) l: usize,
    /// η: the range of the coefficients of the secret vectors s1 and s2.
    pub(super) eta: i32,
    /// Nonzero coefficients of the challenge.
    pub(super) tau: usize,
    /// Bytes of the commitment hash c̃ (λ/4).
    pub(super) c_tilde: usize,
    /// γ₁ = 2^`gamma1_bits`: the range of z.
    pub(super) gamma1_bits: u32,
    /// γ₂: the low-order rounding range.
    pub(super) gamma2: i32,
    /// β = τ·η.
    pub(super) beta: i32,
    /// The most hints a signature may hold.
    pub(super) omega: usize,
}

impl Params {
    /// The bytes of a public key: ρ, then t1 at 10 bits a coefficient.
    pub(crate) const fn public_key_len(&self) -> usize {
        32 + 320 * self.k
    }

    /// The bytes of a signature: c̃, z, then the hints.
    pub(crate) const fn signature_len(&self) -> usize {
        self.c_tilde + self.l * self.z_len() + self.omega + self.k
    }

    /// The bytes of a private key in its expanded form (skEncode, FIPS
    /// 204, algorithm 24): ρ, K, tr, then s1 and s2 at
    /// [`eta_bits`](Self::eta_bits) a coefficient and t0 at 13.
    pub(crate) const fn secret_key_len(&self) -> usize {
        128 + 32 * ((self.k + self.l) * self.eta_bits() + D as usize * self.k)
    }

    /// The bits of a coefficient of s1 or s2 in a private key: η − s is
    /// from 0 to 2η.
    pub(super) const fn eta_bits(&self) -> usize {
        if self.eta == 2 {
            3
        } else {
            4
        }
    }

    /// The bytes of one polynomial of z.
    pub(super) const fn z_len(&self) -> usize {
        32 * (self.gamma1_bits as usize + 1)
    }

    /// The bits of a coefficient of w1: its values are below (q − 1)/2γ₂.
    pub(super) const fn w1_bits(&self) -> u32 {
        if self.gamma2 == (Q - 1) / 88 {
            6
        } else {
            4
        }
    }
}

pub(crate) static ML_DSA_44: Params = Params {
    k: 4,
    l: 4,
    eta: 2,
    tau: 39,
    c_tilde: 32,
    gamma1_bits: 17,
    gamma2: (Q - 1) / 88,
    beta: 78,
    omega: 80,
};

pub(crate) static ML_DSA_65: Params = Params {
    k: 6,
    l: 5,
    eta: 4,
    tau: 49,
    c_tilde: 48,
    gamma1_bits: 19,
    gamma2: (Q - 1) / 32,
    beta: 196,
    omega: 55,
};

pub(crate) static ML_DSA_87: Params = Params {
    k: 8,
    l: 7,
    eta: 2,
    tau: 60,
    c_tilde: 64,
    gamma1_bits: 19,
    gamma2: (Q - 1) / 32,
    beta: 120,
    omega: 75,
};

/// `base` to the power `exp`, mod q.
const fn power(base: i64, mut exp: u32) -> i64 {
    let mut result = 1;
    let mut b = base;
    while exp > 0 {
        if exp & 1 == 1 {
            result = result * b % Q as i64;
        }
        b = b * b % Q as i64;
        exp >>= 1;
    }
    result
}

/// The powers of ζ = 1753, a 512th root of unity mod q, in the order the
/// NTT takes them (bit-reversed exponents), times 2³² mod q (Montgomery
/// form), between −q/2 and q/2. The first is never used.
const ZETAS: [i32; N] = {
    let mut zetas = [0; N];
    let mut k = 1;
    while k < N {
        let z = power(1753, (k as u8).reverse_bits() as u32);
        let mut m = ((z << 32) % Q as i64) as i32;
        if m > Q / 2 {
            m -= Q;
        }
        zetas[k] = m;
        k += 1;
    }
    zetas
};

/// a·2⁻³² mod q, for |a| < q·2³¹; the answer is below q in absolute value.
#[inline(always)]
fn montgomery(a: i64) -> i32 {
    let t = (a as i32).wrapping_mul(QINV);
    ((a - i64::from(t) * i64::from(Q)) >> 32) as i32
}

/// A number congruent to `a` mod q, at most 6,283,008 in absolute value,
/// for `a` below 2³¹ − 2²² in absolute value.
#[inline(always)]
pub(super) fn reduce32(a: i32) -> i32 {
    let t = (a + (1 << 22)) >> 23;
    a - t * Q
}

#[inline(always)]
fn ntt_layer<const LEN: usize>(f: &mut Poly, k: &mut usize) {
    for block in f.chunks_exact_mut(2 * LEN) {
        let zeta = i64::from(ZETAS[*k]);
        *k += 1;
        let (low, high) = block.split_at_mut(LEN);
        for (a, b) in low.iter_mut().zip(high) {
            let t = montgomery(zeta * i64::from(*b));
            *b = *a - t;
            *a += t;
        }
    }
}

/// NTT (FIPS 204, algorithm 41), in place. Coefficients below q in
/// absolute value on the way in; each of the eight layers lets them grow
/// by q at most, so they stay below 9q.
pub(super) fn ntt(f: &mut Poly) {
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
    ntt_layer::<1>(f, &mut k);
}
}

#[inline(always)]
fn inverse_ntt_layer<const LEN: usize>(f: &mut Poly, k: &mut usize) {
    for block in f.chunks_exact_mut(2 * LEN) {
        *k -= 1;
        let zeta = -i64::from(ZETAS[*k]);
        let (low, high) = block.split_at_mut(LEN);
        for (a, b) in low.iter_mut().zip(high) {
            let t = *a;
            *a = t + *b;
            *b = montgomery(zeta * i64::from(t - *b));
        }
    }
}

/// NTT⁻¹ (FIPS 204, algorithm 42), in place, and times 2³² mod q, which
/// undoes the 2⁻³² of a Montgomery product taken before it. Coefficients
/// below q in absolute value on the way in (the sums grow to 256q, which
/// an `i32` holds) and below q on the way out.
pub(super) fn inverse_ntt(f: &mut Poly) {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        unsafe { avx2::inverse_ntt(f) };
        return;
    }
    inverse_ntt_any(f);
}

/// 2⁶⁴/256 mod q: the 1/256 of the inverse NTT, and 2³² twice, since the
/// Montgomery product takes one away.
const INVERSE_SCALE: i32 = 41_978;

wide! {
/// [`inverse_ntt`] in plain Rust.
fn inverse_ntt_any(f: &mut Poly) {
    let mut k = N;
    inverse_ntt_layer::<1>(f, &mut k);
    inverse_ntt_layer::<2>(f, &mut k);
    inverse_ntt_layer::<4>(f, &mut k);
    inverse_ntt_layer::<8>(f, &mut k);
    inverse_ntt_layer::<16>(f, &mut k);
    inverse_ntt_layer::<32>(f, &mut k);
    inverse_ntt_layer::<64>(f, &mut k);
    inverse_ntt_layer::<128>(f, &mut k);
    for a in f.iter_mut() {
        *a = montgomery(i64::from(INVERSE_SCALE) * i64::from(*a));
    }
}
}

/// `acc` plus the product of `a` and `b`, coefficient by coefficient, in
/// the NTT domain, times 2⁻³².
pub(super) fn add_product(acc: &mut Poly, a: &Poly, b: &Poly) {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        unsafe { avx2::add_product(acc, a, b) };
        return;
    }
    for ((acc, a), b) in acc.iter_mut().zip(a).zip(b) {
        *acc += montgomery(i64::from(*a) * i64::from(*b));
    }
}

/// `w` minus the product of `c` and `t`, coefficient by coefficient, in
/// the NTT domain, times 2⁻³², then reduced: `w` below 8q in absolute
/// value before, at most 6,283,008 after.
fn sub_product(w: &mut Poly, c: &Poly, t: &Poly) {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        unsafe { avx2::sub_product(w, c, t) };
        return;
    }
    for ((w, c), t) in w.iter_mut().zip(c).zip(t) {
        *w = reduce32(*w - montgomery(i64::from(*c) * i64::from(*t)));
    }
}

/// The numbers of `BITS` bits each that `bytes` holds, the first in its
/// low bits (SimpleBitUnpack, FIPS 204, algorithm 18): `bytes` is
/// 32·`BITS` long. Four numbers take `BITS`/2 bytes (`BITS` is even in
/// every use), read as one little-endian word.
#[inline(always)]
pub(super) fn unpack<const BITS: usize>(bytes: &[u8], out: &mut Poly) {
    debug_assert_eq!(bytes.len(), 32 * BITS);
    let mask = (1u32 << BITS) - 1;
    for (four, out) in bytes.chunks_exact(BITS / 2).zip(out.chunks_exact_mut(4)) {
        let mut word = [0u8; 16];
        word[..BITS / 2].copy_from_slice(four);
        let word = u128::from_le_bytes(word);
        for (i, c) in out.iter_mut().enumerate() {
            *c = ((word >> (BITS * i)) as u32 & mask) as i32;
        }
    }
}

/// The coefficients, `BITS` bits each and not negative, the first in the
/// low bits (SimpleBitPack, FIPS 204, algorithm 16): `out` is 32·`BITS`
/// long. The reverse of [`unpack`].
#[inline(always)]
pub(super) fn pack<const BITS: usize>(f: &Poly, out: &mut [u8]) {
    debug_assert_eq!(out.len(), 32 * BITS);
    for (four, out) in f.chunks_exact(4).zip(out.chunks_exact_mut(BITS / 2)) {
        let mut word = 0u128;
        for (i, c) in four.iter().enumerate() {
            word |= u128::from(*c as u32) << (BITS * i);
        }
        out.copy_from_slice(&word.to_le_bytes()[..BITS / 2]);
    }
}

/// Takes the coefficients a block of SHAKE128 output holds (RejNTTPoly,
/// FIPS 204, algorithm 30): every three bytes, with the top bit cleared,
/// that are a number below q, after the `n` there are. Gives how many
/// there are now.
fn take(f: &mut Poly, n: usize, block: &[u8; SHAKE128_RATE]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if super::has_wide() {
        // SAFETY: the processor has AVX2: `has_wide` asked it.
        return unsafe { avx2::take(f, n, block) };
    }
    take_from(f, n, block)
}

/// [`take`] in plain Rust, from any number of whole candidates.
#[inline(always)]
fn take_from(f: &mut Poly, mut n: usize, bytes: &[u8]) -> usize {
    for c in bytes.chunks_exact(3) {
        if n == N {
            break;
        }
        let x = i32::from(c[0]) | (i32::from(c[1]) << 8) | (i32::from(c[2] & 0x7f) << 16);
        if x < Q {
            f[n] = x;
            n += 1;
        }
    }
    n
}

/// Adds Â∘ẑ to `w`, row by row: the matrix is sampled as it is used and
/// never held whole. `a` is room for four entries.
fn add_matrix_times(p: &Params, rho: &[u8; 32], z: &[Poly], w: &mut [Poly], a: &mut [Poly; 4]) {
    expand_matrix(p, rho, a, |row, column, entry| {
        add_product(&mut w[row], entry, &z[column]);
    });
}

/// Samples Â from ρ (ExpandA, FIPS 204, algorithm 32), one entry at a
/// time, or four at a time where the processor runs Keccak on four states
/// at once, and hands `each` every entry with its row and column, row by
/// row. `a` is room for four entries.
pub(super) fn expand_matrix(
    p: &Params,
    rho: &[u8; 32],
    a: &mut [Poly; 4],
    mut each: impl FnMut(usize, usize, &Poly),
) {
    let entries = p.k * p.l;
    // Entry `e` is in row e / l and column e % l, counted out here rather
    // than divided: scripts/ct.sh looks for division instructions in what
    // key generation and signing compile to, this function included.
    let mut places = [(0u8, 0u8); MAX_K * MAX_L];
    let (mut row, mut column) = (0, 0);
    for place in places.iter_mut().take(entries) {
        *place = (row, column);
        column += 1;
        if usize::from(column) == p.l {
            (row, column) = (row + 1, 0);
        }
    }
    // It is sampled from ρ, its column, then its row.
    let at = |e: usize| [places[e].1, places[e].0];
    let mut entry = 0;
    if super::has_wide() {
        // The last few entries too, with the last one again in the lanes
        // left over: four states take less time than two alone.
        while entry < entries {
            let tails = [0, 1, 2, 3].map(|k| at((entry + k).min(entries - 1)));
            let mut xof = shake128x4(rho, [&tails[0], &tails[1], &tails[2], &tails[3]]);
            let mut n = [0; 4];
            let mut blocks = [[0u8; SHAKE128_RATE]; 4];
            loop {
                xof.read(&mut blocks);
                for k in 0..4 {
                    n[k] = take(&mut a[k], n[k], &blocks[k]);
                }
                if n.iter().all(|&n| n == N) {
                    break;
                }
                xof.next();
            }
            for (k, a) in a.iter().enumerate().take(entries - entry) {
                let (row, column) = places[entry + k];
                each(usize::from(row), usize::from(column), a);
            }
            entry += 4;
        }
    }
    for (e, &(row, column)) in places.iter().enumerate().take(entries).skip(entry) {
        let mut xof = shake128(&[rho, &at(e)]);
        let mut n = 0;
        let mut block = [0u8; SHAKE128_RATE];
        while n < N {
            xof.squeeze(&mut block);
            n = take(&mut a[0], n, &block);
        }
        each(usize::from(row), usize::from(column), &a[0]);
    }
}

/// The challenge c of the commitment hash c̃ (SampleInBall, FIPS 204,
/// algorithm 29): τ coefficients ±1, the others 0.
pub(super) fn challenge(p: &Params, c_tilde: &[u8]) -> Poly {
    let mut xof = shake256_reader(&[c_tilde]);
    let mut signs = [0u8; 8];
    xof.squeeze(&mut signs);
    let mut signs = u64::from_le_bytes(signs);
    let mut c = ZERO;
    for i in N - p.tau..N {
        let j = loop {
            let mut byte = [0u8];
            xof.squeeze(&mut byte);
            if usize::from(byte[0]) <= i {
                break usize::from(byte[0]);
            }
        };
        c[i] = c[j];
        c[j] = 1 - 2 * (signs & 1) as i32;
        signs >>= 1;
    }
    c
}

/// Where each row's hints are in the hint bytes `y` of a signature
/// (HintBitUnpack, FIPS 204, algorithm 21): row `i` has a hint at each
/// coefficient `y[bounds[i]..bounds[i + 1]]` names. None when the hints
/// are not in the one form a signer writes them in (too many, not
/// increasing within a row, or nonzero bytes after the last), so that a
/// signature has a single encoding.
fn hint_bounds(p: &Params, y: &[u8]) -> Option<[usize; MAX_K + 1]> {
    debug_assert_eq!(y.len(), p.omega + p.k);
    let mut bounds = [0; MAX_K + 1];
    let mut index = 0;
    for i in 0..p.k {
        let end = usize::from(y[p.omega + i]);
        if end < index || end > p.omega {
            return None;
        }
        if y[index..end].windows(2).any(|pair| pair[0] >= pair[1]) {
            return None;
        }
        index = end;
        bounds[i + 1] = end;
    }
    if y[index..p.omega].iter().any(|&b| b != 0) {
        return None;
    }
    Some(bounds)
}

wide! {
/// w1 from w′, coefficients from 0 to q − 1, in place: the high bits of
/// each, moved by one where a hint says so (UseHint and Decompose, FIPS
/// 204, algorithms 40 and 36). r = r1·2γ₂ + r0 with −γ₂ < r0 ≤ γ₂, and
/// the one r1 that would be (q − 1)/2γ₂ is taken as 0 with r0 one less;
/// r1 comes from multiplications and shifts rather than a division (as
/// in the reference implementation), which the test below checks against
/// the division for every r.
fn use_hints(w: &mut Poly, hinted: &[bool; N], narrow: bool) {
    let gamma2 = if narrow { (Q - 1) / 88 } else { (Q - 1) / 32 };
    for (r, &hint) in w.iter_mut().zip(hinted) {
        let mut r1 = (*r + 127) >> 7;
        if narrow {
            r1 = (r1 * 11_275 + (1 << 23)) >> 24;
            r1 ^= ((43 - r1) >> 31) & r1;
        } else {
            r1 = ((r1 * 1025 + (1 << 21)) >> 22) & 15;
        }
        let mut r0 = *r - r1 * 2 * gamma2;
        r0 -= (((Q - 1) / 2 - r0) >> 31) & Q;
        let m = if narrow { 44 } else { 16 };
        *r = match (hint, r0 > 0) {
            (false, _) => r1,
            (true, true) => if r1 == m - 1 { 0 } else { r1 + 1 },
            (true, false) => if r1 == 0 { m - 1 } else { r1 - 1 },
        };
    }
}
}

/// UseHint as FIPS 204 writes it, with a division: what `use_hints` must
/// agree with.
#[cfg(test)]
fn use_hint_by_division(gamma2: i32, r: i32, hint: bool) -> i32 {
    let m = (Q - 1) / (2 * gamma2);
    let mut r0 = r % (2 * gamma2);
    if r0 > gamma2 {
        r0 -= 2 * gamma2;
    }
    let (r1, r0) = if r - r0 == Q - 1 {
        (0, r0 - 1)
    } else {
        ((r - r0) / (2 * gamma2), r0)
    };
    match (hint, r0 > 0) {
        (false, _) => r1,
        (true, true) => (r1 + 1) % m,
        (true, false) => (r1 + m - 1) % m,
    }
}

wide! {
/// One polynomial of the response z from its `bytes` in a signature, γ₁
/// = 2^`gamma1_bits`: each coefficient is γ₁ minus the number written.
/// Whether every coefficient is below γ₁ − β in absolute value, as it
/// must be.
fn response(bytes: &[u8], z: &mut Poly, gamma1_bits: u32, beta: i32) -> bool {
    if gamma1_bits == 17 {
        unpack::<18>(bytes, z);
    } else {
        unpack::<20>(bytes, z);
    }
    let gamma1 = 1 << gamma1_bits;
    let mut large = false;
    for c in z.iter_mut() {
        *c = gamma1 - *c;
        large |= c.abs() >= gamma1 - beta;
    }
    !large
}
}

wide! {
/// One row of t1 from its 320 bytes in a public key, times 2ᵈ: below
/// 2²³, so below q.
fn public_row(bytes: &[u8], t: &mut Poly) {
    unpack::<10>(bytes, t);
    for x in t.iter_mut() {
        *x <<= D;
    }
}
}

wide! {
/// One row of w1, written out to `out`, from w′ below q in absolute
/// value and the hints of the row.
fn high_bits(w: &mut Poly, hinted: &[bool; N], narrow: bool, out: &mut [u8]) {
    for c in w.iter_mut() {
        *c += (*c >> 31) & Q;
    }
    use_hints(w, hinted, narrow);
    if narrow {
        pack::<6>(w, out);
    } else {
        pack::<4>(w, out);
    }
}
}

/// What a verification works on: about 19 KiB, kept off the stack.
struct Work {
    /// ẑ, the response in the NTT domain.
    z: [Poly; MAX_L],
    /// Â∘ẑ − ĉ∘t̂1·2ᵈ, row by row, then w1.
    w: [Poly; MAX_K],
    /// Room for four entries of Â.
    a: [Poly; 4],
}

/// Whether `signature` is a signature of `message` with the context
/// string `context` under `public_key` (ML-DSA.Verify, FIPS 204,
/// algorithm 3): the pure form, which X.509 (RFC 9881) and TLS use with
/// an empty context.
pub(crate) fn verify(
    p: &Params,
    public_key: &[u8],
    message: &[u8],
    context: &[u8],
    signature: &[u8],
) -> bool {
    let Ok(context_len) = u8::try_from(context.len()) else {
        return false;
    };
    verify_internal(
        p,
        public_key,
        &[&[0, context_len], context, message],
        signature,
    )
}

/// Whether `signature` is a signature of M′, the parts of `message` one
/// after the other, under `public_key` (ML-DSA.Verify_internal, FIPS 204,
/// algorithm 8).
pub(crate) fn verify_internal(
    p: &Params,
    public_key: &[u8],
    message: &[&[u8]],
    signature: &[u8],
) -> bool {
    if public_key.len() != p.public_key_len() {
        return false;
    }
    // μ = H(tr ‖ M′), with tr = H(pk).
    let tr: [u8; 64] = shake256(&[public_key]);
    let mut parts = Vec::with_capacity(1 + message.len());
    parts.push(&tr[..]);
    parts.extend_from_slice(message);
    let mu: [u8; 64] = shake256(&parts);
    verify_mu(p, public_key, &mu, signature)
}

/// Whether `signature` is a signature of the message whose μ is `mu`
/// under `public_key` (ML-DSA.Verify_internal from its line 6 on).
pub(crate) fn verify_mu(p: &Params, public_key: &[u8], mu: &[u8; 64], signature: &[u8]) -> bool {
    if public_key.len() != p.public_key_len() || signature.len() != p.signature_len() {
        return false;
    }
    let (rho, t1) = public_key.split_at(32);
    let rho: &[u8; 32] = rho.try_into().expect("32 bytes");
    let (c_tilde, rest) = signature.split_at(p.c_tilde);
    let (z_bytes, y) = rest.split_at(p.l * p.z_len());
    let Some(bounds) = hint_bounds(p, y) else {
        return false;
    };

    let mut work = Box::new(Work {
        z: [ZERO; MAX_L],
        w: [ZERO; MAX_K],
        a: [ZERO; 4],
    });
    let Work { z, w, a } = &mut *work;
    let (z, w) = (&mut z[..p.l], &mut w[..p.k]);

    // z: each coefficient is γ₁ minus what is written, and must be below
    // γ₁ − β in absolute value.
    for (z, bytes) in z.iter_mut().zip(z_bytes.chunks_exact(p.z_len())) {
        if !response(bytes, z, p.gamma1_bits, p.beta) {
            return false;
        }
        ntt(z);
    }

    add_matrix_times(p, rho, z, w, a);

    let mut c = challenge(p, c_tilde);
    ntt(&mut c);

    // w′ = NTT⁻¹(Â∘ẑ − ĉ∘NTT(t1·2ᵈ)), then w1 from its high bits and the
    // hints, written out row by row.
    let w1_len = 32 * p.w1_bits() as usize;
    let mut w1 = [0u8; MAX_K * 192];
    for (i, (w, t1)) in w.iter_mut().zip(t1.chunks_exact(320)).enumerate() {
        let t = &mut a[0];
        public_row(t1, t);
        ntt(t);
        // w below 8q in absolute value before the reduction.
        sub_product(w, &c, t);
        inverse_ntt(w);
        let mut hinted = [false; N];
        for &at in &y[bounds[i]..bounds[i + 1]] {
            hinted[usize::from(at)] = true;
        }
        high_bits(
            w,
            &hinted,
            p.gamma2 == (Q - 1) / 88,
            &mut w1[i * w1_len..(i + 1) * w1_len],
        );
    }

    // c̃ must be the hash of μ and w1; a SHAKE256 output is the first
    // bytes of any longer one.
    let again: [u8; 64] = shake256(&[mu, &w1[..p.k * w1_len]]);
    again[..p.c_tilde] == *c_tilde
}

/// The NTTs, the products and the sampling of the matrix with AVX2, eight
/// coefficients a register: what the code above does, to the bit, in a
/// tenth of the instructions or less. A Montgomery product here takes the
/// even and the odd lanes through `vpmuldq` apart and joins them; it is
/// [`montgomery`] lane by lane, so the NTTs give exactly what the plain
/// ones give, which the tests below check.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi32, _mm256_and_si256, _mm256_blend_epi32, _mm256_castsi256_ps,
        _mm256_cmpgt_epi32, _mm256_loadu_si256, _mm256_movemask_ps, _mm256_mul_epi32,
        _mm256_mullo_epi32, _mm256_permute2x128_si256, _mm256_permute4x64_epi64, _mm256_set1_epi32,
        _mm256_setr_epi8, _mm256_slli_epi64, _mm256_srai_epi32, _mm256_srli_epi64,
        _mm256_storeu_si256, _mm256_sub_epi32, _mm256_sub_epi64, _mm256_unpackhi_epi64,
        _mm256_unpacklo_epi64,
    };

    use super::{take_from, Poly, INVERSE_SCALE, N, Q, QINV, SHAKE128_RATE, ZETAS};

    /// The zetas of one of the three narrowest layers (`len` 4, 2 or 1)
    /// for each group of sixteen coefficients, in the order of the lanes
    /// that [`ntt`] and [`inverse_ntt`] give them (negated for the
    /// inverse), or each times q⁻¹ mod 2³² where `qinv` is set.
    const fn narrow_zetas(len: usize, inverse: bool, qinv: bool) -> [[i32; 8]; 16] {
        // Which block of the group each lane's pair belongs to.
        let lanes: [usize; 8] = match len {
            4 => [0, 0, 0, 0, 1, 1, 1, 1],
            2 => [0, 0, 2, 2, 1, 1, 3, 3],
            _ => [0, 4, 1, 5, 2, 6, 3, 7],
        };
        let per_group = 8 / len;
        let mut table = [[0; 8]; 16];
        let mut g = 0;
        while g < 16 {
            let mut i = 0;
            while i < 8 {
                let block = g * per_group + lanes[i];
                let zeta = if inverse {
                    -ZETAS[N / len - 1 - block]
                } else {
                    ZETAS[N / (2 * len) + block]
                };
                table[g][i] = if qinv { zeta.wrapping_mul(QINV) } else { zeta };
                i += 1;
            }
            g += 1;
        }
        table
    }

    /// The zetas of layers 4, 2 and 1, then the same times q⁻¹.
    static FORWARD: [[[i32; 8]; 16]; 6] = [
        narrow_zetas(4, false, false),
        narrow_zetas(2, false, false),
        narrow_zetas(1, false, false),
        narrow_zetas(4, false, true),
        narrow_zetas(2, false, true),
        narrow_zetas(1, false, true),
    ];
    static INVERSE: [[[i32; 8]; 16]; 6] = [
        narrow_zetas(4, true, false),
        narrow_zetas(2, true, false),
        narrow_zetas(1, true, false),
        narrow_zetas(4, true, true),
        narrow_zetas(2, true, true),
        narrow_zetas(1, true, true),
    ];

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn load(at: *const i32) -> __m256i {
        _mm256_loadu_si256(at.cast())
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn store(at: *mut i32, v: __m256i) {
        _mm256_storeu_si256(at.cast(), v)
    }

    /// `montgomery(a·b)` in each lane, given `bq`, b·q⁻¹ mod 2³².
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mul(a: __m256i, b: __m256i, bq: __m256i) -> __m256i {
        let q = _mm256_set1_epi32(Q);
        // vpmuldq multiplies the even lanes: the odd ones are moved down.
        let (a1, b1, bq1) = (
            _mm256_srli_epi64(a, 32),
            _mm256_srli_epi64(b, 32),
            _mm256_srli_epi64(bq, 32),
        );
        // t = a·b·q⁻¹ mod 2³² in the low half; a·b − t·q has nothing in
        // its low half, and its high half is the answer.
        let t0 = _mm256_mul_epi32(a, bq);
        let t1 = _mm256_mul_epi32(a1, bq1);
        let r0 = _mm256_sub_epi64(_mm256_mul_epi32(a, b), _mm256_mul_epi32(t0, q));
        let r1 = _mm256_sub_epi64(_mm256_mul_epi32(a1, b1), _mm256_mul_epi32(t1, q));
        _mm256_blend_epi32(_mm256_srli_epi64(r0, 32), r1, 0xaa)
    }

    /// `montgomery(a·b)` in each lane.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mul_any(a: __m256i, b: __m256i) -> __m256i {
        mul(a, b, _mm256_mullo_epi32(b, _mm256_set1_epi32(QINV)))
    }

    /// `montgomery(a·zeta)` in each lane.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mul_by(a: __m256i, zeta: i32) -> __m256i {
        mul(
            a,
            _mm256_set1_epi32(zeta),
            _mm256_set1_epi32(zeta.wrapping_mul(QINV)),
        )
    }

    /// A butterfly of the NTT: (a + b·ζ, a − b·ζ).
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn forward(a: __m256i, b: __m256i, z: __m256i, zq: __m256i) -> (__m256i, __m256i) {
        let t = mul(b, z, zq);
        (_mm256_add_epi32(a, t), _mm256_sub_epi32(a, t))
    }

    /// A butterfly of the inverse: (a + b, (a − b)·ζ).
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn backward(a: __m256i, b: __m256i, z: __m256i, zq: __m256i) -> (__m256i, __m256i) {
        (_mm256_add_epi32(a, b), mul(_mm256_sub_epi32(a, b), z, zq))
    }

    /// [`super::ntt`]. Layers 128 to 16 pair whole registers; layers 8 to
    /// 1 work on sixteen coefficients in two registers, shuffled so that
    /// each pair of the layer lies in the same lane of the two.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ntt(f: &mut Poly) {
        let p = f.as_mut_ptr();
        let mut k = 1;
        // The blocks of a layer are counted, not found by stepping through
        // the polynomial until its end: for that loop Rust 1.80 and 1.85
        // worked out N / (2 * len) with a division instruction, and
        // scripts/ct.sh allows none in this module, public operands or not.
        let (mut len, mut blocks) = (128, 1);
        while len >= 16 {
            for block in 0..blocks {
                let start = block * 2 * len;
                let (z, zq) = (
                    _mm256_set1_epi32(ZETAS[k]),
                    _mm256_set1_epi32(ZETAS[k].wrapping_mul(QINV)),
                );
                k += 1;
                for j in (start..start + len).step_by(8) {
                    let (a, b) = forward(load(p.add(j)), load(p.add(j + len)), z, zq);
                    store(p.add(j), a);
                    store(p.add(j + len), b);
                }
            }
            len /= 2;
            blocks *= 2;
        }
        for g in 0..16 {
            let (x, y) = (load(p.add(16 * g)), load(p.add(16 * g + 8)));
            let zeta = |i: usize| load(FORWARD[i][g].as_ptr());
            // Layer 8: lane by lane.
            let t = mul_by(y, ZETAS[16 + g]);
            let (x, y) = (_mm256_add_epi32(x, t), _mm256_sub_epi32(x, t));
            // Layer 4: the low halves of x and y against their high ones.
            let (lo, hi) = (
                _mm256_permute2x128_si256(x, y, 0x20),
                _mm256_permute2x128_si256(x, y, 0x31),
            );
            let (lo, hi) = forward(lo, hi, zeta(0), zeta(3));
            let (x, y) = (
                _mm256_permute2x128_si256(lo, hi, 0x20),
                _mm256_permute2x128_si256(lo, hi, 0x31),
            );
            // Layer 2: pairs of lanes.
            let (lo, hi) = (_mm256_unpacklo_epi64(x, y), _mm256_unpackhi_epi64(x, y));
            let (lo, hi) = forward(lo, hi, zeta(1), zeta(4));
            let (x, y) = (_mm256_unpacklo_epi64(lo, hi), _mm256_unpackhi_epi64(lo, hi));
            // Layer 1: even lanes against odd ones.
            let (lo, hi) = (
                _mm256_blend_epi32(x, _mm256_slli_epi64(y, 32), 0xaa),
                _mm256_blend_epi32(_mm256_srli_epi64(x, 32), y, 0xaa),
            );
            let (lo, hi) = forward(lo, hi, zeta(2), zeta(5));
            store(
                p.add(16 * g),
                _mm256_blend_epi32(lo, _mm256_slli_epi64(hi, 32), 0xaa),
            );
            store(
                p.add(16 * g + 8),
                _mm256_blend_epi32(_mm256_srli_epi64(lo, 32), hi, 0xaa),
            );
        }
    }

    /// [`super::inverse_ntt`]: the layers of [`ntt`] in reverse, then the
    /// scaling.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn inverse_ntt(f: &mut Poly) {
        let p = f.as_mut_ptr();
        for g in 0..16 {
            let (x, y) = (load(p.add(16 * g)), load(p.add(16 * g + 8)));
            let zeta = |i: usize| load(INVERSE[i][g].as_ptr());
            let (lo, hi) = (
                _mm256_blend_epi32(x, _mm256_slli_epi64(y, 32), 0xaa),
                _mm256_blend_epi32(_mm256_srli_epi64(x, 32), y, 0xaa),
            );
            let (lo, hi) = backward(lo, hi, zeta(2), zeta(5));
            let (x, y) = (
                _mm256_blend_epi32(lo, _mm256_slli_epi64(hi, 32), 0xaa),
                _mm256_blend_epi32(_mm256_srli_epi64(lo, 32), hi, 0xaa),
            );
            let (lo, hi) = (_mm256_unpacklo_epi64(x, y), _mm256_unpackhi_epi64(x, y));
            let (lo, hi) = backward(lo, hi, zeta(1), zeta(4));
            let (x, y) = (_mm256_unpacklo_epi64(lo, hi), _mm256_unpackhi_epi64(lo, hi));
            let (lo, hi) = (
                _mm256_permute2x128_si256(x, y, 0x20),
                _mm256_permute2x128_si256(x, y, 0x31),
            );
            let (lo, hi) = backward(lo, hi, zeta(0), zeta(3));
            let (x, y) = (
                _mm256_permute2x128_si256(lo, hi, 0x20),
                _mm256_permute2x128_si256(lo, hi, 0x31),
            );
            let zeta = -ZETAS[31 - g];
            store(p.add(16 * g), _mm256_add_epi32(x, y));
            store(p.add(16 * g + 8), mul_by(_mm256_sub_epi32(x, y), zeta));
        }
        // As in `ntt`, the blocks are counted: N / len was a division
        // instruction with Rust 1.80 and 1.85.
        let (mut len, mut blocks) = (16, N / 32);
        while len <= 128 {
            for block in 0..blocks {
                let zeta = -ZETAS[2 * blocks - 1 - block];
                let (z, zq) = (
                    _mm256_set1_epi32(zeta),
                    _mm256_set1_epi32(zeta.wrapping_mul(QINV)),
                );
                let start = block * 2 * len;
                for j in (start..start + len).step_by(8) {
                    let (a, b) = backward(load(p.add(j)), load(p.add(j + len)), z, zq);
                    store(p.add(j), a);
                    store(p.add(j + len), b);
                }
            }
            len *= 2;
            blocks /= 2;
        }
        for j in (0..N).step_by(8) {
            store(p.add(j), mul_by(load(p.add(j)), INVERSE_SCALE));
        }
    }

    /// [`super::add_product`].
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn add_product(acc: &mut Poly, a: &Poly, b: &Poly) {
        let (acc, a, b) = (acc.as_mut_ptr(), a.as_ptr(), b.as_ptr());
        for j in (0..N).step_by(8) {
            let product = mul_any(load(a.add(j)), load(b.add(j)));
            store(acc.add(j), _mm256_add_epi32(load(acc.add(j)), product));
        }
    }

    /// [`super::sub_product`].
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn sub_product(w: &mut Poly, c: &Poly, t: &Poly) {
        let (w, c, t) = (w.as_mut_ptr(), c.as_ptr(), t.as_ptr());
        let q = _mm256_set1_epi32(Q);
        for j in (0..N).step_by(8) {
            let a = _mm256_sub_epi32(load(w.add(j)), mul_any(load(c.add(j)), load(t.add(j))));
            // reduce32: a − ⌊(a + 2²²)/2²³⌋·q.
            let r = _mm256_srai_epi32(_mm256_add_epi32(a, _mm256_set1_epi32(1 << 22)), 23);
            store(w.add(j), _mm256_sub_epi32(a, _mm256_mullo_epi32(r, q)));
        }
    }

    /// [`super::take`]: eight candidates from 24 bytes at a time. Nearly
    /// every candidate is below q (all but one in a thousand), so eight
    /// that all are are stored at once, and any eight that hold one that
    /// is not, or that would overrun the polynomial, are left to the plain
    /// code.
    ///
    /// # Safety
    ///
    /// The processor must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn take(f: &mut Poly, mut n: usize, block: &[u8; SHAKE128_RATE]) -> usize {
        // Each candidate's three bytes into a 32-bit lane, from a register
        // whose low half holds bytes 0 to 15 of the 24 and whose high half
        // bytes 8 to 23.
        let spread = _mm256_setr_epi8(
            0, 1, 2, -1, 3, 4, 5, -1, 6, 7, 8, -1, 9, 10, 11, -1, 4, 5, 6, -1, 7, 8, 9, -1, 10, 11,
            12, -1, 13, 14, 15, -1,
        );
        let (mask, q) = (_mm256_set1_epi32(0x7f_ffff), _mm256_set1_epi32(Q));
        let mut group = 0;
        while group < SHAKE128_RATE / 24 && n + 8 <= N {
            // The last 24 bytes are read as bytes 8 to 31 of the last 32.
            let v = if group < SHAKE128_RATE / 24 - 1 {
                let v = _mm256_loadu_si256(block.as_ptr().add(24 * group).cast());
                _mm256_permute4x64_epi64(v, 0b10_01_01_00)
            } else {
                let v = _mm256_loadu_si256(block.as_ptr().add(SHAKE128_RATE - 32).cast());
                _mm256_permute4x64_epi64(v, 0b11_10_10_01)
            };
            let x = _mm256_and_si256(std::arch::x86_64::_mm256_shuffle_epi8(v, spread), mask);
            let below = _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpgt_epi32(q, x)));
            if below == 0xff {
                store(f.as_mut_ptr().add(n), x);
                n += 8;
            } else {
                n = take_from(f, n, &block[24 * group..24 * group + 24]);
            }
            group += 1;
        }
        take_from(f, n, &block[24 * group..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sizes_are_those_of_fips_204() {
        assert_eq!(ML_DSA_44.public_key_len(), 1312);
        assert_eq!(ML_DSA_44.signature_len(), 2420);
        assert_eq!(ML_DSA_65.public_key_len(), 1952);
        assert_eq!(ML_DSA_65.signature_len(), 3309);
        assert_eq!(ML_DSA_87.public_key_len(), 2592);
        assert_eq!(ML_DSA_87.signature_len(), 4627);
    }

    /// The first entries of the table in FIPS 204, appendix B, there
    /// without the Montgomery factor.
    #[test]
    fn the_zetas_are_those_of_fips_204() {
        let plain = |m: i32| {
            // m·2⁻³² mod q, from 0 to q − 1.
            let x = montgomery(i64::from(m));
            x.rem_euclid(Q)
        };
        assert_eq!(plain(ZETAS[1]), 4_808_194);
        assert_eq!(plain(ZETAS[2]), 3_765_607);
        assert_eq!(plain(ZETAS[3]), 3_761_513);
        assert_eq!(plain(ZETAS[4]), 5_178_923);
        assert_eq!(plain(ZETAS[5]), 5_496_691);
    }

    #[test]
    fn the_inverse_undoes_the_ntt() {
        let mut f = ZERO;
        for (i, c) in f.iter_mut().enumerate() {
            *c = (i as i32 * 7919) % Q - Q / 2;
        }
        let before = f;
        ntt(&mut f);
        for c in f.iter_mut() {
            // The inverse multiplies by 2³²: take it out first.
            *c = reduce32(montgomery(i64::from(*c)));
        }
        inverse_ntt(&mut f);
        for (a, b) in f.iter().zip(before) {
            assert_eq!((a - b).rem_euclid(Q), 0);
        }
    }

    /// The AVX2 code gives what the plain code gives, bit for bit, on
    /// inputs of every size each function allows.
    #[test]
    fn wide_matches_plain() {
        if !super::super::has_wide() {
            return;
        }
        use super::super::portable as plain;
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 11) % (2 * bound as u64 - 1)) as i32 - (bound - 1)
        };
        let rounds = if cfg!(miri) { 2 } else { 300 };
        for _ in 0..rounds {
            let f: Poly = std::array::from_fn(|_| next(Q));
            let (mut a, mut b) = (f, f);
            ntt(&mut a);
            plain(|| ntt(&mut b));
            assert_eq!(a, b);
            let (mut a, mut b) = (f, f);
            inverse_ntt(&mut a);
            plain(|| inverse_ntt(&mut b));
            assert_eq!(a, b);
            let x: Poly = std::array::from_fn(|_| next(9 * Q));
            let (mut a, mut b) = (f, f);
            add_product(&mut a, &f, &x);
            plain(|| add_product(&mut b, &f, &x));
            assert_eq!(a, b);
            let w: Poly = std::array::from_fn(|_| next(7 * Q));
            let (mut a, mut b) = (w, w);
            sub_product(&mut a, &f, &x);
            plain(|| sub_product(&mut b, &f, &x));
            assert_eq!(a, b);
            // Blocks with candidates at or above q here and there.
            let mut block = [0u8; SHAKE128_RATE];
            for (i, byte) in block.iter_mut().enumerate() {
                *byte = next(256).unsigned_abs() as u8;
                if i % 3 == 2 && next(20) == 0 {
                    *byte |= 0x7f;
                }
            }
            for start in [0, 100, 200, 240, 249, 250, 255, 256] {
                let (mut a, mut b) = (ZERO, ZERO);
                let n = take(&mut a, start, &block);
                assert_eq!(n, plain(|| take(&mut b, start, &block)));
                assert_eq!(a, b);
            }
        }
    }

    /// RUSTSEC-2026-0682 (fips204, December 2026): its inverse NTT took
    /// values it had not reduced, and the sums, which double in each of
    /// the eight layers, went past what their type holds. Here every
    /// caller reduces first: verification through `sub_product`, key
    /// generation and signing through `reduce32` (both at most 6,283,008)
    /// or with a single Montgomery product (below q), so that a sum is at
    /// most 256·(q − 1) = 2,145,386,496, below 2³¹. This holds the
    /// inverse NTT to that edge: the inputs that make a sum as large as
    /// it can be (one sign everywhere, and signs that change with each
    /// block of every butterfly length, starting with either), at q − 1
    /// and at the bound of `reduce32`, against the definition worked out
    /// in 64 bits; the plain code and the AVX2 code must agree bit for
    /// bit. `sub_product` likewise, at the top of what it allows.
    #[test]
    fn the_inverse_ntt_holds_the_largest_sums_rustsec_2026_0682() {
        use super::super::portable as plain;
        assert!(256 * i64::from(Q - 1) <= i64::from(i32::MAX));
        // ζ^k for k below 512: ζ is a 512th root of unity.
        let roots: Vec<i64> = (0..512).map(|k| power(1753, k)).collect();
        // NTT⁻¹ by its definition (FIPS 204, section 2.5): the ith input
        // is the polynomial's value at ζ^(2·brv(i) + 1). Times 2³², as
        // `inverse_ntt` leaves it.
        let scale = power(256, Q as u32 - 2) * ((1i64 << 32) % i64::from(Q)) % i64::from(Q);
        let by_definition = |f: &Poly| -> Poly {
            std::array::from_fn(|j| {
                let mut sum = 0i64;
                for (i, c) in f.iter().enumerate() {
                    let e = 2 * (i as u8).reverse_bits() as usize + 1;
                    let root = roots[(512 - e * j % 512) % 512];
                    sum = (sum + i64::from(*c).rem_euclid(i64::from(Q)) * root) % i64::from(Q);
                }
                (sum * scale % i64::from(Q)) as i32
            })
        };
        let blocks: &[usize] = if cfg!(miri) {
            &[1, 256]
        } else {
            &[1, 2, 4, 8, 16, 32, 64, 128, 256]
        };
        let mut largest = 0;
        for size in [Q - 1, 6_283_008] {
            for &block in blocks {
                for first in [size, -size] {
                    // A block of 256 is one sign everywhere.
                    let f: Poly =
                        std::array::from_fn(|i| if (i / block) % 2 == 0 { first } else { -first });
                    let mut a = f;
                    plain(|| inverse_ntt(&mut a));
                    let want = by_definition(&f);
                    for (j, (got, want)) in a.iter().zip(&want).enumerate() {
                        assert!(got.abs() < Q, "{got} at {j}");
                        assert_eq!(
                            got.rem_euclid(Q),
                            *want,
                            "coefficient {j}, ±{size} in blocks of {block}"
                        );
                    }
                    if super::super::has_wide() {
                        let mut b = f;
                        inverse_ntt(&mut b);
                        assert_eq!(a, b, "±{size} in blocks of {block}");
                    }
                    // The sum the first coefficient holds before the
                    // last multiplication.
                    largest = largest.max(f.iter().map(|c| i64::from(*c)).sum::<i64>().abs());
                }
            }
        }
        assert_eq!(largest, 256 * i64::from(Q - 1));

        // `sub_product`: w below 8q, the factors below 9q, every sign.
        let two32 = 1i64 << 32;
        for w0 in [8 * Q - 1, -(8 * Q - 1)] {
            for c0 in [9 * Q - 1, -(9 * Q - 1)] {
                for t0 in [9 * Q - 1, -(9 * Q - 1)] {
                    let (c, t): (Poly, Poly) = ([c0; N], [t0; N]);
                    let mut a: Poly = [w0; N];
                    plain(|| sub_product(&mut a, &c, &t));
                    for got in a {
                        assert!(got.abs() <= 6_283_008, "{got}");
                        // got·2³² = w·2³² − c·t (mod q).
                        let want = i64::from(w0) * two32 - i64::from(c0) * i64::from(t0);
                        assert_eq!(
                            (i64::from(got) * two32 - want).rem_euclid(i64::from(Q)),
                            0,
                            "w {w0}, c {c0}, t {t0}"
                        );
                    }
                    if super::super::has_wide() {
                        let mut b: Poly = [w0; N];
                        sub_product(&mut b, &c, &t);
                        assert_eq!(a, b, "w {w0}, c {c0}, t {t0}");
                    }
                    // What verification does next.
                    let mut b = a;
                    plain(|| inverse_ntt(&mut a));
                    inverse_ntt(&mut b);
                    assert_eq!(a, b);
                    assert!(a.iter().all(|x| x.abs() < Q));
                }
            }
        }
    }

    /// The shifts and multiplications of `use_hints` give what the
    /// division of FIPS 204 gives, for every coefficient, both γ₂ and
    /// both hints.
    #[test]
    #[cfg_attr(miri, ignore = "sixteen million coefficients")]
    fn the_hints_match_the_division_everywhere() {
        for narrow in [false, true] {
            let gamma2 = if narrow { (Q - 1) / 88 } else { (Q - 1) / 32 };
            for hint in [false, true] {
                let mut w = ZERO;
                for start in (0..Q).step_by(N) {
                    for (i, c) in w.iter_mut().enumerate() {
                        *c = (start + i as i32).min(Q - 1);
                    }
                    let before = w;
                    use_hints(&mut w, &[hint; N], narrow);
                    for (r, r1) in before.iter().zip(&w) {
                        assert_eq!(*r1, use_hint_by_division(gamma2, *r, hint), "r = {r}");
                    }
                }
            }
        }
    }

    #[test]
    fn packing_round_trips() {
        let mut f = ZERO;
        for (i, c) in f.iter_mut().enumerate() {
            *c = (i as i32 * 37) & 0x3ff;
        }
        let mut bytes = [0u8; 320];
        pack::<10>(&f, &mut bytes);
        let mut g = ZERO;
        unpack::<10>(&bytes, &mut g);
        assert_eq!(f, g);
        // The widths of z and w1 as well.
        for (i, c) in f.iter_mut().enumerate() {
            *c = (i as i32 * 4_099) & 0xf_ffff;
        }
        let mut bytes = [0u8; 640];
        pack::<20>(&f, &mut bytes);
        unpack::<20>(&bytes, &mut g);
        assert_eq!(f, g);
        let mut bytes = [0u8; 576];
        f.iter_mut().for_each(|c| *c &= 0x3_ffff);
        pack::<18>(&f, &mut bytes);
        unpack::<18>(&bytes, &mut g);
        assert_eq!(f, g);
        let mut bytes = [0u8; 192];
        f.iter_mut().for_each(|c| *c &= 0x3f);
        pack::<6>(&f, &mut bytes);
        unpack::<6>(&bytes, &mut g);
        assert_eq!(f, g);
        let mut bytes = [0u8; 128];
        f.iter_mut().for_each(|c| *c &= 0xf);
        pack::<4>(&f, &mut bytes);
        unpack::<4>(&bytes, &mut g);
        assert_eq!(f, g);
    }

    #[test]
    fn hints_have_one_encoding() {
        let p = &ML_DSA_44;
        let mut y = vec![0u8; p.omega + p.k];
        // Row 0: coefficients 3 and 9; rows 1-3: none.
        y[0] = 3;
        y[1] = 9;
        y[p.omega..].copy_from_slice(&[2, 2, 2, 2]);
        assert_eq!(hint_bounds(p, &y).unwrap()[..5], [0, 2, 2, 2, 2]);
        // Not increasing.
        let mut bad = y.clone();
        bad[1] = 3;
        assert!(hint_bounds(p, &bad).is_none());
        // A byte after the last hint.
        let mut bad = y.clone();
        bad[2] = 1;
        assert!(hint_bounds(p, &bad).is_none());
        // A row ending before the one above it.
        let mut bad = y.clone();
        bad[p.omega + 1] = 1;
        assert!(hint_bounds(p, &bad).is_none());
        // More than ω.
        let mut bad = y;
        bad[p.omega + 3] = (p.omega + 1) as u8;
        assert!(hint_bounds(p, &bad).is_none());
    }
}
