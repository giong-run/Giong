//! P-384 with a secret: ECDSA signing and ECDH, in constant time.
//!
//! Nothing here branches on a secret or uses one to pick an address; the
//! check is `scripts/ct.sh`, which runs the tests in `ct.rs` under
//! Valgrind with the private key and the nonce marked secret. The points
//! are added with complete formulas (Renes, Costello and Batina, 2016,
//! algorithms 4 and 5 for a = -3) in projective coordinates (x = X/Z,
//! y = Y/Z), which give the right sum for every pair of points, the point
//! at infinity (0 : 1 : 0) and doublings included: no case to test for.
//! ECDH's doublings are Jacobian ones, which need no case either on this
//! curve ([`double_jacobian`]).
//! Scalars are recoded into signed digits of 5 bits (Booth), and tables
//! are read whole, every entry, keeping the one wanted by a mask.
//!
//! k G (signing, key generation) adds 77 points from a table of G made
//! once per process (16 multiples for each window of 5 bits, 120 KiB),
//! with no doubling; k Q (ECDH) doubles 385 times and adds 77 points from
//! a table of Q's first 16 multiples. Inversions modulo p and n are
//! Fermat's (a^(m-2)), whose exponent is public.

use super::super::{ct, wipe};
use super::*;

/// The secret scalar's digits: 77 windows of 5 bits cover 385 bits, and
/// the top one is never negative (bit 384 of a scalar below n is zero).
const WINDOWS: usize = 77;

/// A point in projective coordinates.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Projective {
    x: Limbs,
    y: Limbs,
    z: Limbs,
}

const IDENTITY: Projective = Projective {
    x: [0; 6],
    y: ONE,
    z: [0; 6],
};

/// All ones where a == b, else zero.
#[inline(always)]
fn eq_mask(a: u64, b: u64) -> u64 {
    let d = barrier(a ^ b);
    barrier(((d | d.wrapping_neg()) >> 63).wrapping_sub(1))
}

/// All ones where a is zero, else zero.
#[inline(always)]
fn zero_mask(a: &Limbs) -> u64 {
    eq_mask(a.iter().fold(0, |acc, x| acc | x), 0)
}

/// `a` where `mask` is all ones, `b` where it is zero.
#[inline(always)]
fn select(mask: u64, a: &Limbs, b: &Limbs) -> Limbs {
    let mut out = [0; 6];
    for i in 0..6 {
        out[i] = (a[i] & mask) | (b[i] & !mask);
    }
    out
}

/// B in Montgomery form.
fn b_mont() -> Limbs {
    static B_MONT: OnceLock<Limbs> = OnceLock::new();
    *B_MONT.get_or_init(|| to_mont(&B, &P))
}

/// p + q, any two points (algorithm 4).
// Inlined where it pays (release); a debug build would need megabytes
// of stack for the inlined copies.
#[cfg_attr(not(debug_assertions), inline(always))]
fn add_complete<F: Field>(p: &Projective, q: &Projective, b: &Limbs) -> Projective {
    let m = &P.m;
    let t0 = F::mul(&p.x, &q.x);
    let t1 = F::mul(&p.y, &q.y);
    let t2 = F::mul(&p.z, &q.z);
    let t3 = F::mul(&add(&p.x, &p.y, m), &add(&q.x, &q.y, m));
    let t3 = sub(&t3, &add(&t0, &t1, m), m);
    let t4 = F::mul(&add(&p.y, &p.z, m), &add(&q.y, &q.z, m));
    let t4 = sub(&t4, &add(&t1, &t2, m), m);
    let x3 = F::mul(&add(&p.x, &p.z, m), &add(&q.x, &q.z, m));
    let y3 = sub(&x3, &add(&t0, &t2, m), m);
    let z3 = F::mul(b, &t2);
    let x3 = sub(&y3, &z3, m);
    let z3 = add(&x3, &x3, m);
    let x3 = add(&x3, &z3, m);
    let z3 = sub(&t1, &x3, m);
    let x3 = add(&t1, &x3, m);
    let y3 = F::mul(b, &y3);
    let t1 = add(&t2, &t2, m);
    let t2 = add(&t1, &t2, m);
    let y3 = sub(&sub(&y3, &t2, m), &t0, m);
    let t1 = add(&y3, &y3, m);
    let y3 = add(&t1, &y3, m);
    let t1 = add(&t0, &t0, m);
    let t0 = sub(&add(&t1, &t0, m), &t2, m);
    let t1 = F::mul(&t4, &y3);
    let t2 = F::mul(&t0, &y3);
    let y3 = add(&F::mul(&x3, &z3), &t2, m);
    let x3 = sub(&F::mul(&t3, &x3), &t1, m);
    let z3 = add(&F::mul(&t4, &z3), &F::mul(&t3, &t0), m);
    Projective {
        x: x3,
        y: y3,
        z: z3,
    }
}

/// p + q for an affine q (algorithm 5): any p, but q is never infinity.
// Inlined where it pays (release); a debug build would need megabytes
// of stack for the inlined copies.
#[cfg_attr(not(debug_assertions), inline(always))]
fn add_mixed<F: Field>(p: &Projective, q: &Affine, b: &Limbs) -> Projective {
    let m = &P.m;
    let t0 = F::mul(&p.x, &q.x);
    let t1 = F::mul(&p.y, &q.y);
    let t3 = F::mul(&add(&q.x, &q.y, m), &add(&p.x, &p.y, m));
    let t3 = sub(&t3, &add(&t0, &t1, m), m);
    let t4 = add(&F::mul(&q.y, &p.z), &p.y, m);
    let y3 = add(&F::mul(&q.x, &p.z), &p.x, m);
    let z3 = F::mul(b, &p.z);
    let x3 = sub(&y3, &z3, m);
    let z3 = add(&x3, &x3, m);
    let x3 = add(&x3, &z3, m);
    let z3 = sub(&t1, &x3, m);
    let x3 = add(&t1, &x3, m);
    let y3 = F::mul(b, &y3);
    let t1 = add(&p.z, &p.z, m);
    let t2 = add(&t1, &p.z, m);
    let y3 = sub(&sub(&y3, &t2, m), &t0, m);
    let t1 = add(&y3, &y3, m);
    let y3 = add(&t1, &y3, m);
    let t1 = add(&t0, &t0, m);
    let t0 = sub(&add(&t1, &t0, m), &t2, m);
    let t1 = F::mul(&t4, &y3);
    let t2 = F::mul(&t0, &y3);
    let y3 = add(&F::mul(&x3, &z3), &t2, m);
    let x3 = sub(&F::mul(&t3, &x3), &t1, m);
    let z3 = add(&F::mul(&t4, &z3), &F::mul(&t3, &t0), m);
    Projective {
        x: x3,
        y: y3,
        z: z3,
    }
}

/// a^e with Montgomery products `mul` and 4-bit windows of the public
/// exponent `e`; `one` is 1 in the same form as `a`.
#[inline(always)]
fn pow_public(a: &Limbs, e: &Limbs, one: &Limbs, mul: impl Fn(&Limbs, &Limbs) -> Limbs) -> Limbs {
    let mut powers = [*one; 16];
    for i in 1..16 {
        powers[i] = mul(&powers[i - 1], a);
    }
    let mut r = *one;
    for i in (0..96).rev() {
        for _ in 0..4 {
            r = mul(&r, &r);
        }
        // The exponent is public: indexing by it reveals nothing.
        let nibble = (e[i / 16] >> (i % 16 * 4)) & 15;
        r = mul(&r, &powers[nibble as usize]);
    }
    r
}

/// z^-1 for z in Montgomery form (zero gives zero).
fn invert_ct<F: Field>(z: &Limbs) -> Limbs {
    let e = wrapping_sub(&P.m, &[2, 0, 0, 0, 0, 0]);
    pow_public(z, &e, &ONE, |a, b| F::mul(a, b))
}

/// k^-1 mod n for k in normal form (zero gives zero), in normal form.
fn scalar_invert(k: &Limbs) -> Limbs {
    let n = &N;
    let one = to_mont(&[1, 0, 0, 0, 0, 0], n);
    let e = wrapping_sub(&n.m, &[2, 0, 0, 0, 0, 0]);
    let r = pow_public(&to_mont(k, n), &e, &one, |a, b| mont_mul(a, b, n));
    mont_mul(&r, &[1, 0, 0, 0, 0, 0], n)
}

/// The signed 5-bit digits of k < 2^384, least significant first, as
/// (negative, magnitude 0..=16): sum of (-1)^neg_i d_i 2^(5i) = k.
fn booth(k: &Limbs) -> [(u64, u64); WINDOWS] {
    let bits = |at: usize| -> u64 {
        // Six bits from bit `at` - 1, a public position.
        let window = |pos: isize| -> u64 {
            if !(0..384).contains(&pos) {
                return 0;
            }
            let pos = pos as usize;
            (k[pos / 64] >> (pos % 64)) & 1
        };
        let mut v = 0;
        for j in 0..6 {
            v |= window(at as isize - 1 + j as isize) << j;
        }
        v
    };
    let mut out = [(0, 0); WINDOWS];
    for (i, digit) in out.iter_mut().enumerate() {
        let w = bits(5 * i);
        // BoringSSL's ec_GFp_nistp_recode_scalar_bits for w = 5.
        let s = barrier(!((w >> 5).wrapping_sub(1)));
        let d = (1 << 6) - w - 1;
        let d = (d & s) | (w & !s);
        let d = (d >> 1) + (d & 1);
        *digit = (s & 1, d);
    }
    out
}

/// Entry `index` (1..=16) of a table of 16, read whole; zeros for 0.
#[inline(always)]
fn lookup_affine(table: &[Affine; 16], index: u64) -> Affine {
    let mut out = Affine {
        x: [0; 6],
        y: [0; 6],
    };
    for (j, entry) in table.iter().enumerate() {
        let mask = eq_mask(j as u64 + 1, index);
        out.x = select(mask, &entry.x, &out.x);
        out.y = select(mask, &entry.y, &out.y);
    }
    out
}

#[inline(always)]
fn lookup_projective(table: &[Projective; 16], index: u64) -> Projective {
    let mut out = IDENTITY;
    for (j, entry) in table.iter().enumerate() {
        let mask = eq_mask(j as u64 + 1, index);
        out.x = select(mask, &entry.x, &out.x);
        out.y = select(mask, &entry.y, &out.y);
        out.z = select(mask, &entry.z, &out.z);
    }
    out
}

/// y or -y, by a mask.
#[inline(always)]
fn negate_if(mask: u64, y: &Limbs) -> Limbs {
    select(mask, &sub(&[0; 6], y, &P.m), y)
}

/// For each window i, the multiples 1..16 of 2^(5i) G, affine and in
/// Montgomery form: made once, from public values, with the verifier's
/// code.
fn g_windows() -> &'static [[Affine; 16]] {
    static TABLE: OnceLock<Vec<[Affine; 16]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut base = Jacobian {
            x: to_mont(&GX, &P),
            y: to_mont(&GY, &P),
            z: ONE,
        };
        let mut windows = Vec::with_capacity(WINDOWS);
        for _ in 0..WINDOWS {
            let mut multiples = [base; 16];
            for j in 1..16 {
                multiples[j] = add_jacobian::<Portable>(&multiples[j - 1], &base);
            }
            windows.push(to_affine::<Portable, 16>(&multiples).unwrap());
            for _ in 0..5 {
                base = double::<Portable>(&base);
            }
        }
        windows
    })
}

/// k G for k < 2^384 in normal form.
fn mul_base<F: Field>(k: &Limbs) -> Projective {
    let b = b_mont();
    let table = g_windows();
    let mut acc = IDENTITY;
    for (window, (negative, digit)) in table.iter().zip(booth(k)) {
        let mut q = lookup_affine(window, digit);
        q.y = negate_if(barrier(negative.wrapping_neg()), &q.y);
        let sum = add_mixed::<F>(&acc, &q, &b);
        // Digit 0 adds nothing: the sum with the zeros is thrown away.
        let keep = eq_mask(digit, 0);
        acc = Projective {
            x: select(keep, &acc.x, &sum.x),
            y: select(keep, &acc.y, &sum.y),
            z: select(keep, &acc.z, &sum.z),
        };
    }
    acc
}

/// 2p in Jacobian coordinates ("dbl-2001-b"), without a branch. It
/// needs no special case on this curve: Z = 0 stays 0 (infinity doubles
/// to infinity), and no point has order 2 (the group's order is prime).
#[cfg_attr(not(debug_assertions), inline(always))]
fn double_jacobian<F: Field>(p: &Jacobian) -> Jacobian {
    let m = &P.m;
    let delta = F::sqr(&p.z);
    let gamma = F::sqr(&p.y);
    let beta = F::mul(&p.x, &gamma);
    let t = F::mul(&sub(&p.x, &delta, m), &add(&p.x, &delta, m));
    let alpha = add(&add(&t, &t, m), &t, m);
    let beta2 = add(&beta, &beta, m);
    let beta4 = add(&beta2, &beta2, m);
    let beta8 = add(&beta4, &beta4, m);
    let x3 = sub(&F::sqr(&alpha), &beta8, m);
    let z3 = sub(&sub(&F::sqr(&add(&p.y, &p.z, m)), &gamma, m), &delta, m);
    let g2 = F::sqr(&gamma);
    let g4 = add(&g2, &g2, m);
    let g8 = add(&g4, &g4, m);
    let y3 = sub(&F::mul(&alpha, &sub(&beta4, &x3, m)), &add(&g8, &g8, m), m);
    Jacobian {
        x: x3,
        y: y3,
        z: z3,
    }
}

/// k q for k < 2^384 in normal form and q affine, in Montgomery form.
///
/// The doublings are Jacobian (8 products, against 11 for the complete
/// formula); each addition goes through projective coordinates and the
/// complete formula, so that no sum needs a case of its own:
/// (X, Y, Z) Jacobian is (X Z, Y, Z^3) projective, and (X, Y, Z)
/// projective is (X Z, Y Z^2, Z) Jacobian.
fn mul_point<F: Field>(k: &Limbs, q: &Affine) -> Projective {
    let b = b_mont();
    let q1 = Projective {
        x: q.x,
        y: q.y,
        z: ONE,
    };
    let mut table = [q1; 16];
    for j in 1..16 {
        table[j] = add_complete::<F>(&table[j - 1], &q1, &b);
    }
    let digits = booth(k);
    // Infinity, in Jacobian coordinates that double to themselves.
    let mut acc = Jacobian {
        x: ONE,
        y: ONE,
        z: [0; 6],
    };
    for (i, (negative, digit)) in digits.iter().enumerate().rev() {
        if i != WINDOWS - 1 {
            for _ in 0..5 {
                acc = double_jacobian::<F>(&acc);
            }
        }
        let mut t = lookup_projective(&table, *digit);
        t.y = negate_if(barrier(negative.wrapping_neg()), &t.y);
        let z2 = F::sqr(&acc.z);
        let projective = Projective {
            x: F::mul(&acc.x, &acc.z),
            y: acc.y,
            z: F::mul(&z2, &acc.z),
        };
        let sum = add_complete::<F>(&projective, &t, &b);
        let z2 = F::sqr(&sum.z);
        // Infinity comes back as (0, 0, 0): keep it as (1, 1, 0).
        let infinity = zero_mask(&sum.z);
        acc = Jacobian {
            x: select(infinity, &ONE, &F::mul(&sum.x, &sum.z)),
            y: select(infinity, &ONE, &F::mul(&sum.y, &z2)),
            z: sum.z,
        };
    }
    let z2 = F::sqr(&acc.z);
    Projective {
        x: F::mul(&acc.x, &acc.z),
        y: acc.y,
        z: F::mul(&z2, &acc.z),
    }
}

/// The affine x and y of p, in normal form; zeros for infinity.
fn to_normal<F: Field>(p: &Projective) -> (Limbs, Limbs) {
    let zi = invert_ct::<F>(&p.z);
    let one = [1, 0, 0, 0, 0, 0];
    (
        F::mul(&F::mul(&p.x, &zi), &one),
        F::mul(&F::mul(&p.y, &zi), &one),
    )
}

/// The big-endian bytes of a, 48 of them.
pub(crate) fn to_be(a: &Limbs) -> [u8; 48] {
    let mut out = [0; 48];
    for (i, limb) in a.iter().rev().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&limb.to_be_bytes());
    }
    out
}

/// A private key: d in 1..n-1, in normal form.
pub(crate) struct SecretKey {
    d: Limbs,
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        wipe(&mut self.d);
    }
}

impl SecretKey {
    /// The key whose 48 big-endian bytes are `bytes`, if d is in 1..n-1.
    pub(crate) fn from_bytes(bytes: &[u8; 48]) -> Option<SecretKey> {
        let d = from_be(bytes);
        // Whether the key is valid is public; its value is not.
        let below_n = {
            let (_, borrow) = sub_borrow(&d, &N.m);
            borrow
        };
        let valid = below_n & !zero_mask(&d) & 1;
        ct::public(&valid);
        (valid == 1).then_some(SecretKey { d })
    }

    /// The public key, 0x04 || x || y.
    pub(crate) fn public_key(&self) -> [u8; 97] {
        let p = dispatch(|f| match f {
            Code::Adx => mul_base::<AdxOr>(&self.d),
            Code::Portable => mul_base::<Portable>(&self.d),
        });
        let (x, y) = dispatch(|f| match f {
            Code::Adx => to_normal::<AdxOr>(&p),
            Code::Portable => to_normal::<Portable>(&p),
        });
        let mut out = [0; 97];
        out[0] = 4;
        out[1..49].copy_from_slice(&to_be(&x));
        out[49..].copy_from_slice(&to_be(&y));
        ct::public(&out);
        out
    }

    /// The x-coordinate of d Q for the peer's uncompressed point Q: the
    /// shared secret of ECDH (SEC 1, 3.3.1). `None` if Q is not a point on
    /// the curve.
    pub(crate) fn agree(&self, peer: &[u8]) -> Option<[u8; 48]> {
        let (x, y) = parse_point(peer)?;
        let q = Affine {
            x: to_mont(&x, &P),
            y: to_mont(&y, &P),
        };
        let (x, _) = dispatch(|f| match f {
            Code::Adx => to_normal::<AdxOr>(&mul_point::<AdxOr>(&self.d, &q)),
            Code::Portable => to_normal::<Portable>(&mul_point::<Portable>(&self.d, &q)),
        });
        // The order of the group is prime and d is not a multiple of it:
        // d Q is never infinity.
        Some(to_be(&x))
    }

    /// An ECDSA signature (r, s) of the message whose hash is `digest`,
    /// with a nonce drawn from the key, the digest and `entropy` (hedged:
    /// unpredictable with good entropy, and never repeated for two
    /// messages even with none). `None` in the 2^-380 case of r or s zero:
    /// call again with other entropy.
    pub(crate) fn sign(&self, digest: &[u8], entropy: &[u8; 32]) -> Option<(Limbs, Limbs)> {
        let n = &N;
        let k = self.nonce(digest, entropy);
        let r = dispatch(|f| match f {
            Code::Adx => to_normal::<AdxOr>(&mul_base::<AdxOr>(&k)).0,
            Code::Portable => to_normal::<Portable>(&mul_base::<Portable>(&k)).0,
        });
        // r is published; x is below p < 2n, so one subtraction reduces it.
        let r = reduce(r, 0, &n.m);
        ct::public(&r);
        let e = from_be(&digest[..digest.len().min(48)]);
        let e = reduce(e, 0, &n.m);
        let rd = mont_mul(&to_mont(&r, n), &self.d, n);
        let s = mont_mul(&to_mont(&scalar_invert(&k), n), &add(&e, &rd, &n.m), n);
        ct::public(&s);
        let mut k = k;
        wipe(&mut k);
        (!is_zero(&r) && !is_zero(&s)).then_some((r, s))
    }

    /// k = H(d || digest || entropy) mod n with SHA-512: 512 bits reduced
    /// modulo a 384-bit n leave a bias of 2^-128 (FIPS 186-5, A.3.1, takes
    /// 64 extra bits for the same). Zero is avoided by adding one to a
    /// value reduced modulo n - 1.
    fn nonce(&self, digest: &[u8], entropy: &[u8; 32]) -> Limbs {
        let mut context = ring::digest::Context::new(&ring::digest::SHA512);
        context.update(b"giong-tls ECDSA P-384 nonce\0");
        let mut d = to_be(&self.d);
        context.update(&d);
        wipe(&mut d);
        context.update(digest);
        context.update(entropy);
        let hash = context.finish();
        let mut wide = [0u8; 64];
        wide.copy_from_slice(hash.as_ref());
        let hi = from_be(&wide[..16]);
        let lo = from_be(&wide[16..]);
        wipe(&mut wide);
        let n = &N;
        // hi 2^384 + lo mod n: hi R mod n is a Montgomery product by R^2.
        let k = add(&mont_mul(&hi, &n.r2, n), &reduce(lo, 0, &n.m), &n.m);
        // 0 is a 2^-384 chance; 1 in its place changes nothing measurable.
        let zero = zero_mask(&k);
        select(zero, &[1, 0, 0, 0, 0, 0], &k)
    }
}

/// id-ecPublicKey (1.2.840.10045.2.1), the contents of its DER OID.
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// secp384r1 (1.3.132.0.34).
const SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];

const MALFORMED: &str = "not a well-formed P-384 private key (RFC 5915, RFC 5958)";

/// A P-384 private key in PKCS#8 (RFC 5958, an ECPrivateKey of RFC 5915
/// inside): `None` if the encoding names another algorithm or curve, for
/// the next reader to try; otherwise the key, or why it was refused. A
/// public key carried in it must be the private key's.
pub(crate) fn from_pkcs8(der: &[u8]) -> Option<Result<SecretKey, &'static str>> {
    use super::super::mldsa_sign::tlv;
    let (body, rest) = tlv(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (version, body) = tlv(body, 0x02)?;
    let (algorithm, body) = tlv(body, 0x30)?;
    let (oid, params) = tlv(algorithm, 0x06)?;
    let (curve, rest) = tlv(params, 0x06)?;
    if oid != EC_PUBLIC_KEY || curve != SECP384R1 || !rest.is_empty() {
        return None;
    }
    Some((|| {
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
        let key = ec_private_key(private, false)?.ok_or(MALFORMED)?;
        check_carried(&key, carried)?;
        Ok(key)
    })())
}

/// A P-384 private key as SEC 1's ECPrivateKey alone (PEM "EC PRIVATE
/// KEY"): `None` unless its parameters name secp384r1.
pub(crate) fn from_sec1(der: &[u8]) -> Option<Result<SecretKey, &'static str>> {
    ec_private_key(der, true).transpose()
}

/// ECPrivateKey ::= SEQUENCE { version INTEGER (1), privateKey OCTET
/// STRING, [0] parameters OPTIONAL, [1] publicKey BIT STRING OPTIONAL }.
/// With `named`, `Ok(None)` unless the parameters are there and name
/// secp384r1; without, parameters that are there must name it.
fn ec_private_key(der: &[u8], named: bool) -> Result<Option<SecretKey>, &'static str> {
    use super::super::mldsa_sign::tlv;
    let parsed = (|| {
        let (body, rest) = tlv(der, 0x30)?;
        let (version, body) = tlv(body, 0x02)?;
        let (d, mut body) = tlv(body, 0x04)?;
        let mut curve = None;
        if let Some((params, after)) = tlv(body, 0xa0) {
            let (oid, rest) = tlv(params, 0x06)?;
            if !rest.is_empty() {
                return None;
            }
            curve = Some(oid);
            body = after;
        }
        let mut carried = None;
        if let Some((public, after)) = tlv(body, 0xa1) {
            let (bits, rest) = tlv(public, 0x03)?;
            if !rest.is_empty() {
                return None;
            }
            carried = Some(bits.strip_prefix(&[0])?);
            body = after;
        }
        let whole = rest.is_empty() && body.is_empty() && version == [1];
        Some((whole, d, curve, carried))
    })();
    match parsed {
        Some((_, _, curve, _)) if named && curve != Some(SECP384R1) => Ok(None),
        None if named => Ok(None),
        None => Err(MALFORMED),
        Some((whole, d, curve, carried)) => {
            if !whole || curve.is_some_and(|c| c != SECP384R1) {
                return Err(MALFORMED);
            }
            // RFC 5915: the octet string is ceiling(log2(n) / 8) = 48
            // bytes, leading zeros kept.
            let mut bytes: [u8; 48] = d.try_into().map_err(|_| MALFORMED)?;
            let key = SecretKey::from_bytes(&bytes);
            wipe(&mut bytes);
            let key = key.ok_or("a P-384 private key that is zero or not below the order")?;
            check_carried(&key, carried)?;
            Ok(Some(key))
        }
    }
}

/// A public key carried with a private key must be the private key's.
fn check_carried(key: &SecretKey, carried: Option<&[u8]>) -> Result<(), &'static str> {
    match carried {
        Some(public) if public != key.public_key() => {
            Err("a P-384 private key whose public key is not its own")
        }
        _ => Ok(()),
    }
}

/// a - b and the borrow out (1 if a < b).
fn sub_borrow(a: &Limbs, b: &Limbs) -> (Limbs, u64) {
    let mut out = [0; 6];
    let mut br = 0;
    for i in 0..6 {
        (out[i], br) = sbb(a[i], b[i], br);
    }
    (out, br)
}

/// A DER Ecdsa-Sig-Value of (r, s).
pub(crate) fn encode_signature(r: &Limbs, s: &Limbs) -> Vec<u8> {
    fn integer(out: &mut Vec<u8>, v: &Limbs) {
        let bytes = to_be(v);
        let start = bytes.iter().position(|b| *b != 0).unwrap_or(47);
        let body = &bytes[start..];
        out.push(2);
        if body[0] & 0x80 != 0 {
            out.push(body.len() as u8 + 1);
            out.push(0);
        } else {
            out.push(body.len() as u8);
        }
        out.extend_from_slice(body);
    }
    let mut body = Vec::with_capacity(104);
    integer(&mut body, r);
    integer(&mut body, s);
    let mut out = Vec::with_capacity(body.len() + 3);
    out.push(0x30);
    if body.len() >= 0x80 {
        out.push(0x81);
    }
    out.push(body.len() as u8);
    out.extend_from_slice(&body);
    out
}

/// Which code runs: chosen once per call by the processor, which is
/// public.
#[derive(Clone, Copy)]
enum Code {
    Adx,
    Portable,
}

fn dispatch<R>(f: impl FnOnce(Code) -> R) -> R {
    if has_adx() {
        f(Code::Adx)
    } else {
        f(Code::Portable)
    }
}

/// `Adx` on x86-64, `Portable` elsewhere (where `has_adx` is false and
/// this is never run).
#[cfg(target_arch = "x86_64")]
type AdxOr = Adx;
#[cfg(not(target_arch = "x86_64"))]
type AdxOr = Portable;

#[cfg(test)]
mod tests {
    use super::*;

    fn affine_of(p: &Projective) -> Option<(Limbs, Limbs)> {
        (!is_zero(&p.z)).then(|| to_normal::<Portable>(p))
    }

    fn jacobian_affine(p: &Jacobian) -> Option<(Limbs, Limbs)> {
        if p.is_infinity() {
            return None;
        }
        let [a] = to_affine::<Portable, 1>(&[*p]).unwrap();
        let one = [1, 0, 0, 0, 0, 0];
        Some((mont_mul(&a.x, &one, &P), mont_mul(&a.y, &one, &P)))
    }

    fn g() -> Jacobian {
        Jacobian {
            x: to_mont(&GX, &P),
            y: to_mont(&GY, &P),
            z: ONE,
        }
    }

    /// k G with the verifier's code, by doubling and adding.
    fn reference(k: &Limbs) -> Jacobian {
        let mut acc = INFINITY;
        for i in (0..384).rev() {
            acc = double::<Portable>(&acc);
            if (k[i / 64] >> (i % 64)) & 1 == 1 {
                acc = add_jacobian::<Portable>(&acc, &g());
            }
        }
        acc
    }

    fn scalars() -> Vec<Limbs> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let nm1 = wrapping_sub(&N.m, &[1, 0, 0, 0, 0, 0]);
        let mut out = vec![
            [1, 0, 0, 0, 0, 0],
            [2, 0, 0, 0, 0, 0],
            [16, 0, 0, 0, 0, 0],
            [17, 0, 0, 0, 0, 0],
            [31, 0, 0, 0, 0, 0],
            [32, 0, 0, 0, 0, 0],
            nm1,
            wrapping_sub(&N.m, &[16, 0, 0, 0, 0, 0]),
            [u64::MAX, u64::MAX, u64::MAX, 0, 0, 0],
        ];
        for _ in 0..40 {
            let v = [next(), next(), next(), next(), next(), next()];
            out.push(reduce(v, 0, &N.m));
        }
        out
    }

    #[test]
    fn booth_digits_add_up_to_the_scalar() {
        for k in scalars() {
            // Horner from the top in i128 limbs would overflow; sum with
            // the vartime point code instead: compare the integers.
            let digits = booth(&k);
            let mut acc = [0u64; 7];
            for (negative, digit) in digits.iter().rev() {
                // acc = acc * 32 +- digit
                let mut c = 0;
                for limb in &mut acc {
                    let next = *limb >> 59;
                    *limb = (*limb << 5) | c;
                    c = next;
                }
                assert!(*digit <= 16);
                let (v, mut c) = if *negative == 1 {
                    sbb(acc[0], *digit, 0)
                } else {
                    adc(acc[0], *digit, 0)
                };
                acc[0] = v;
                for limb in &mut acc[1..] {
                    (*limb, c) = if *negative == 1 {
                        sbb(*limb, 0, c)
                    } else {
                        adc(*limb, 0, c)
                    };
                }
            }
            assert_eq!(&acc[..6], &k[..]);
            assert_eq!(acc[6], 0);
        }
    }

    #[test]
    fn the_complete_formulas_match_the_jacobian_ones() {
        let b = b_mont();
        let g1 = g();
        let mut p = g1;
        let mut q = double::<Portable>(&g1);
        let proj = |j: &Jacobian| -> Projective {
            match jacobian_affine(j) {
                None => IDENTITY,
                Some((x, y)) => Projective {
                    x: to_mont(&x, &P),
                    y: to_mont(&y, &P),
                    z: ONE,
                },
            }
        };
        for _ in 0..20 {
            let (pp, qq) = (proj(&p), proj(&q));
            // Scale by a factor so that Z is not 1.
            let f = to_mont(&[7, 1, 0, 0, 0, 0], &P);
            let pp = Projective {
                x: Portable::mul(&pp.x, &f),
                y: Portable::mul(&pp.y, &f),
                z: Portable::mul(&pp.z, &f),
            };
            let want = jacobian_affine(&add_jacobian::<Portable>(&p, &q));
            assert_eq!(affine_of(&add_complete::<Portable>(&pp, &qq, &b)), want);
            let qa = Affine { x: qq.x, y: qq.y };
            assert_eq!(affine_of(&add_mixed::<Portable>(&pp, &qa, &b)), want);
            let want2 = jacobian_affine(&double::<Portable>(&p));
            // The cases without a test: p + p, p + (-p), p + O, O + O, 2 O.
            assert_eq!(affine_of(&add_complete::<Portable>(&pp, &pp, &b)), want2);
            let neg = Projective {
                x: pp.x,
                y: sub(&[0; 6], &pp.y, &P.m),
                z: pp.z,
            };
            assert_eq!(affine_of(&add_complete::<Portable>(&pp, &neg, &b)), None);
            let pa = Affine {
                x: to_mont(&jacobian_affine(&p).unwrap().0, &P),
                y: to_mont(&jacobian_affine(&p).unwrap().1, &P),
            };
            assert_eq!(affine_of(&add_mixed::<Portable>(&pp, &pa, &b)), want2);
            let nega = Affine {
                x: pa.x,
                y: sub(&[0; 6], &pa.y, &P.m),
            };
            assert_eq!(affine_of(&add_mixed::<Portable>(&pp, &nega, &b)), None);
            assert_eq!(
                affine_of(&add_complete::<Portable>(&pp, &IDENTITY, &b)),
                jacobian_affine(&p)
            );
            assert_eq!(
                affine_of(&add_mixed::<Portable>(&IDENTITY, &pa, &b)),
                jacobian_affine(&p)
            );
            assert_eq!(
                affine_of(&add_complete::<Portable>(&IDENTITY, &IDENTITY, &b)),
                None
            );
            let next = add_jacobian::<Portable>(&p, &q);
            p = q;
            q = next;
        }
    }

    #[test]
    fn scalar_multiples_match_the_reference() {
        let g_affine = Affine {
            x: to_mont(&GX, &P),
            y: to_mont(&GY, &P),
        };
        for k in scalars() {
            let want = jacobian_affine(&reference(&k));
            assert_eq!(affine_of(&mul_base::<Portable>(&k)), want, "{k:x?}");
            assert_eq!(affine_of(&mul_point::<Portable>(&k, &g_affine)), want);
            #[cfg(target_arch = "x86_64")]
            if has_adx() {
                assert_eq!(affine_of(&mul_base::<Adx>(&k)), want);
                assert_eq!(affine_of(&mul_point::<Adx>(&k, &g_affine)), want);
            }
        }
        // n G is infinity.
        assert_eq!(affine_of(&mul_base::<Portable>(&N.m)), None);
    }

    #[test]
    fn inverses_invert() {
        for k in scalars() {
            let inv = scalar_invert(&k);
            assert_eq!(inv, inv_vartime(&k, &N.m));
            let km = to_mont(&reduce(k, 0, &P.m), &P);
            if !is_zero(&km) {
                assert_eq!(Portable::mul(&invert_ct::<Portable>(&km), &km), ONE);
            }
        }
    }

    #[test]
    fn signatures_verify_and_ecdh_agrees() {
        let mut state = 7u64;
        let mut bytes = || {
            let mut out = [0u8; 48];
            for b in &mut out {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *b = (state >> 33) as u8;
            }
            out
        };
        for round in 0..8u8 {
            let a = SecretKey::from_bytes(&bytes()).unwrap();
            let b = SecretKey::from_bytes(&bytes()).unwrap();
            let (pa, pb) = (a.public_key(), b.public_key());
            assert!(parse_point(&pa).is_some());
            let shared = a.agree(&pb).unwrap();
            assert_eq!(shared, b.agree(&pa).unwrap());
            assert_eq!(shared, crate::pq::portable(|| a.agree(&pb).unwrap()));

            let message = [round; 100];
            let digest = ring::digest::digest(&ring::digest::SHA384, &message);
            let (r, s) = a.sign(digest.as_ref(), &[round; 32]).unwrap();
            let der = encode_signature(&r, &s);
            assert_eq!(parse_signature(&der), Some((r, s)));
            assert!(verify(&pa, digest.as_ref(), &der));
            assert!(!verify(&pb, digest.as_ref(), &der));
            // ring agrees.
            assert!(ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P384_SHA384_ASN1,
                &pa[..]
            )
            .verify(&message, &der)
            .is_ok());
            // Another entropy, another nonce; the same, the same signature.
            assert_ne!(a.sign(digest.as_ref(), &[round ^ 1; 32]).unwrap(), (r, s));
            assert_eq!(a.sign(digest.as_ref(), &[round; 32]).unwrap(), (r, s));
            assert_eq!(
                crate::pq::portable(|| a.sign(digest.as_ref(), &[round; 32]).unwrap()),
                (r, s)
            );
        }
        // Keys out of range, and points off the curve.
        assert!(SecretKey::from_bytes(&[0; 48]).is_none());
        assert!(SecretKey::from_bytes(&to_be(&N.m)).is_none());
        assert!(SecretKey::from_bytes(&[0xff; 48]).is_none());
        let a = SecretKey::from_bytes(&bytes()).unwrap();
        let mut off = a.public_key();
        off[96] ^= 1;
        assert!(a.agree(&off).is_none());
    }

    /// ring's ECDH agrees with ours, both ways.
    #[test]
    fn ring_agrees_on_ecdh() {
        use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, ECDH_P384};
        let rng = ring::rand::SystemRandom::new();
        let mut seed = [3u8; 48];
        for round in 0..8u8 {
            seed[0] = round + 1;
            let ours = SecretKey::from_bytes(&seed).unwrap();
            let theirs = EphemeralPrivateKey::generate(&ECDH_P384, &rng).unwrap();
            let their_public = theirs.compute_public_key().unwrap();
            let shared = ours.agree(their_public.as_ref()).unwrap();
            let ring_shared = agree_ephemeral(
                theirs,
                &UnparsedPublicKey::new(&ECDH_P384, &ours.public_key()[..]),
                |s| s.to_vec(),
            )
            .unwrap();
            assert_eq!(&shared[..], &ring_shared[..]);
        }
    }
}
