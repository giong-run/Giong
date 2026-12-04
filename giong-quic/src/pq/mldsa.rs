//! ML-DSA signature verification (FIPS 204), for the three parameter sets
//! ML-DSA-44, ML-DSA-65 and ML-DSA-87: what a certificate signed with a
//! post-quantum key needs, since *ring* has none. Signing is not here.
//!
//! Verification reads nothing secret: the public key, the message and the
//! signature are all public, so this code may branch on them and take as
//! long as they make it take.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

use super::sha3::{shake128, shake128x4, shake256, shake256_reader, SHAKE128_RATE};

/// The coefficients of a polynomial.
const N: usize = 256;
/// The modulus: 2²³ − 2¹³ + 1.
const Q: i32 = 8_380_417;
/// q⁻¹ mod 2³², for Montgomery reduction.
const QINV: i32 = 58_728_449;
/// The bits dropped from t (`t1` is t without its `D` low bits).
const D: u32 = 13;

type Poly = [i32; N];
const ZERO: Poly = [0; N];

/// The most rows (k) and columns (l) of the three parameter sets.
const MAX_K: usize = 8;
const MAX_L: usize = 7;

/// One parameter set (FIPS 204, table 1).
#[derive(Debug)]
pub(crate) struct Params {
    /// Rows of the matrix A.
    k: usize,
    /// Columns of the matrix A.
    l: usize,
    /// Nonzero coefficients of the challenge.
    tau: usize,
    /// Bytes of the commitment hash c̃ (λ/4).
    c_tilde: usize,
    /// γ₁ = 2^`gamma1_bits`: the range of z.
    gamma1_bits: u32,
    /// γ₂: the low-order rounding range.
    gamma2: i32,
    /// β = τ·η.
    beta: i32,
    /// The most hints a signature may hold.
    omega: usize,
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

    /// The bytes of one polynomial of z.
    const fn z_len(&self) -> usize {
        32 * (self.gamma1_bits as usize + 1)
    }

    /// The bits of a coefficient of w1: its values are below (q − 1)/2γ₂.
    const fn w1_bits(&self) -> u32 {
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
fn reduce32(a: i32) -> i32 {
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

wide! {
/// NTT (FIPS 204, algorithm 41), in place. Coefficients below q in
/// absolute value on the way in; each of the eight layers lets them grow
/// by q at most, so they stay below 9q.
fn ntt(f: &mut Poly) {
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

wide! {
/// NTT⁻¹ (FIPS 204, algorithm 42), in place, and times 2³² mod q, which
/// undoes the 2⁻³² of a Montgomery product taken before it. Coefficients
/// below q in absolute value on the way in (the sums grow to 256q, which
/// an `i32` holds) and below q on the way out.
fn inverse_ntt(f: &mut Poly) {
    let mut k = N;
    inverse_ntt_layer::<1>(f, &mut k);
    inverse_ntt_layer::<2>(f, &mut k);
    inverse_ntt_layer::<4>(f, &mut k);
    inverse_ntt_layer::<8>(f, &mut k);
    inverse_ntt_layer::<16>(f, &mut k);
    inverse_ntt_layer::<32>(f, &mut k);
    inverse_ntt_layer::<64>(f, &mut k);
    inverse_ntt_layer::<128>(f, &mut k);
    // 2⁶⁴/256 mod q: the 1/256 of the inverse, and 2³² twice, since
    // the Montgomery product takes one away.
    const F: i64 = 41_978;
    for a in f.iter_mut() {
        *a = montgomery(F * i64::from(*a));
    }
}
}

wide! {
/// `acc` plus the product of `a` and `b`, coefficient by coefficient, in
/// the NTT domain, times 2⁻³².
fn add_product(acc: &mut Poly, a: &Poly, b: &Poly) {
    for ((acc, a), b) in acc.iter_mut().zip(a).zip(b) {
        *acc += montgomery(i64::from(*a) * i64::from(*b));
    }
}
}

/// The numbers of `bits` bits each that `bytes` holds, the first in its
/// low bits (SimpleBitUnpack, FIPS 204, algorithm 18): `bytes` is
/// 32·`bits` long.
fn unpack(bytes: &[u8], bits: u32, out: &mut Poly) {
    debug_assert_eq!(bytes.len(), 32 * bits as usize);
    let mask = (1u64 << bits) - 1;
    let mut acc = 0u64;
    let mut have = 0;
    let mut bytes = bytes.iter();
    for c in out.iter_mut() {
        while have < bits {
            acc |= u64::from(*bytes.next().expect("32·bits bytes")) << have;
            have += 8;
        }
        *c = (acc & mask) as i32;
        acc >>= bits;
        have -= bits;
    }
}

/// The coefficients, `bits` bits each, the first in the low bits
/// (SimpleBitPack, FIPS 204, algorithm 16): `out` is 32·`bits` long.
fn pack(f: &Poly, bits: u32, out: &mut [u8]) {
    debug_assert_eq!(out.len(), 32 * bits as usize);
    let mut acc = 0u64;
    let mut have = 0;
    let mut out = out.iter_mut();
    for c in f {
        acc |= (*c as u64) << have;
        have += bits;
        while have >= 8 {
            *out.next().expect("32·bits bytes") = acc as u8;
            acc >>= 8;
            have -= 8;
        }
    }
}

/// Takes the coefficients a block of SHAKE128 output holds (RejNTTPoly,
/// FIPS 204, algorithm 30): every three bytes, with the top bit cleared,
/// that are a number below q, after the `n` there are. Gives how many
/// there are now.
fn take(f: &mut Poly, mut n: usize, block: &[u8; SHAKE128_RATE]) -> usize {
    for c in block.chunks_exact(3) {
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

/// Adds Â∘ẑ to `w`, row by row, with Â sampled from ρ (ExpandA, FIPS 204,
/// algorithm 32) one entry at a time, or four at a time where the
/// processor runs Keccak on four states at once: the matrix is never held
/// whole. `a` is room for four entries.
fn add_matrix_times(p: &Params, rho: &[u8; 32], z: &[Poly], w: &mut [Poly], a: &mut [Poly; 4]) {
    let entries = p.k * p.l;
    // Entry `e` is row e / l, column e % l, and is sampled from ρ, the
    // column, then the row.
    let at = |e: usize| [(e % p.l) as u8, (e / p.l) as u8];
    let mut entry = 0;
    if super::has_wide() {
        while entry + 4 <= entries {
            let tails = [0, 1, 2, 3].map(|k| at(entry + k));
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
            for (k, a) in a.iter().enumerate() {
                let e = entry + k;
                add_product(&mut w[e / p.l], a, &z[e % p.l]);
            }
            entry += 4;
        }
    }
    for e in entry..entries {
        let mut xof = shake128(&[rho, &at(e)]);
        let mut n = 0;
        let mut block = [0u8; SHAKE128_RATE];
        while n < N {
            xof.squeeze(&mut block);
            n = take(&mut a[0], n, &block);
        }
        add_product(&mut w[e / p.l], &a[0], &z[e % p.l]);
    }
}

/// The challenge c of the commitment hash c̃ (SampleInBall, FIPS 204,
/// algorithm 29): τ coefficients ±1, the others 0.
fn challenge(p: &Params, c_tilde: &[u8]) -> Poly {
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
    let gamma1 = 1 << p.gamma1_bits;
    for (z, bytes) in z.iter_mut().zip(z_bytes.chunks_exact(p.z_len())) {
        unpack(bytes, p.gamma1_bits + 1, z);
        for c in z.iter_mut() {
            *c = gamma1 - *c;
            if c.abs() >= gamma1 - p.beta {
                return false;
            }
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
        unpack(t1, 10, t);
        for x in t.iter_mut() {
            // Below 2²³, so below q.
            *x <<= D;
        }
        ntt(t);
        for ((w, t), c) in w.iter_mut().zip(t.iter()).zip(&c) {
            // Below 8q in absolute value before the reduction.
            *w = reduce32(*w - montgomery(i64::from(*c) * i64::from(*t)));
        }
        inverse_ntt(w);
        let mut hinted = [false; N];
        for &at in &y[bounds[i]..bounds[i + 1]] {
            hinted[usize::from(at)] = true;
        }
        for c in w.iter_mut() {
            *c += (*c >> 31) & Q;
        }
        use_hints(w, &hinted, p.gamma2 == (Q - 1) / 88);
        pack(w, p.w1_bits(), &mut w1[i * w1_len..(i + 1) * w1_len]);
    }

    // c̃ must be the hash of μ and w1; a SHAKE256 output is the first
    // bytes of any longer one.
    let again: [u8; 64] = shake256(&[mu, &w1[..p.k * w1_len]]);
    again[..p.c_tilde] == *c_tilde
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
        pack(&f, 10, &mut bytes);
        let mut g = ZERO;
        unpack(&bytes, 10, &mut g);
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
