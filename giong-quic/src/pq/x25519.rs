//! X25519 (RFC 7748), the Diffie-Hellman function of the classical half
//! of X25519MLKEM768 and of the X25519 group, in place of *ring*'s.
//!
//! Field elements are four 64-bit words holding any value below 2^256
//! that is congruent to the element modulo p = 2^255 - 19; only
//! [`encode`] reduces fully. The field code comes in two kinds behind
//! [`Mul`]: [`Adx`], in assembly with `mulx`, `adcx` and `adox` (two carry
//! chains at once) on x86-64 processors that have AVX2, BMI2 and ADX, and
//! [`Portable`], in Rust on `u128`, everywhere else. Their words may
//! differ (each reduces lazily in its own way), their encoded results do
//! not, which the tests check.
//!
//! A shared secret is computed with the Montgomery ladder of RFC 7748,
//! section 5, in the form that picks its operands instead of swapping
//! them (as s2n-bignum does); for [`Adx`] the whole loop is one block of
//! assembly. A public key, which multiplies the base point, takes the
//! Edwards form of the same curve instead (edwards25519, RFC 7748 section
//! 4.1 maps one to the other): a table of the multiples j * 32^(2i) * B
//! (j in 1..=16, i in 0..26) turns the scalar's 52 signed digits of five
//! bits into 52 additions of a table entry and five doublings, about a
//! third of the ladder's work. Both end with one inversion, by
//! Bernstein and Yang's safegcd (libsecp256k1's constant-time form).
//!
//! Nothing here branches on a secret or uses one as an address: the
//! ladder picks with masks or `cmov`, the table row is read whole and the
//! wanted entry kept with masks (or AVX2 blends), the inversion runs a
//! fixed number of steps, and the assembly has no branch but its loop
//! counter. `ct.rs` checks the compiled code under Valgrind.
//!
//! giong-tls and giong-quic each keep an identical copy of this file.

use std::sync::OnceLock;

/// Calls `$f::<Adx>` where this processor runs it, else `$f::<Portable>`.
macro_rules! dispatch {
    ($f:ident($($arg:expr),*)) => {{
        #[cfg(target_arch = "x86_64")]
        {
            if has_adx() {
                $f::<Adx>($($arg),*)
            } else {
                $f::<Portable>($($arg),*)
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            $f::<Portable>($($arg),*)
        }
    }};
}

/// The bytes of a scalar, a public key and a shared secret.
pub(crate) const LEN: usize = 32;

/// An element of GF(2^255 - 19): little-endian words, any value below
/// 2^256 congruent to it.
type Fe = [u64; 4];

const ZERO: Fe = [0; 4];
const ONE: Fe = [1, 0, 0, 0];

/// A point as a fraction, (u : w) for u / w.
type Frac = (Fe, Fe);

/// The public key of `secret`: X25519(secret, 9).
pub(crate) fn public_key(secret: &[u8; LEN]) -> [u8; LEN] {
    let mut k = clamp(secret);
    let u = dispatch!(public_any(&k));
    super::wipe(&mut k);
    encode(&u)
}

fn public_any<M: Mul>(k: &[u8; LEN]) -> Fe {
    let (u, w) = base::<M>(k);
    let r = M::mul(&u, &invert(&w));
    wipe_fe(&mut [u, w]);
    r
}

/// The secret `secret` shares with the owner of the public key `peer`:
/// X25519(secret, peer). `None` when `peer` is not 32 bytes or the result
/// is all zeros, which is what a point of small order gives: RFC 7748,
/// section 6.1, lets a protocol refuse it, and TLS 1.3 (RFC 8446,
/// section 7.4.2) must.
pub(crate) fn agree(secret: &[u8; LEN], peer: &[u8]) -> Option<[u8; LEN]> {
    let peer: &[u8; LEN] = peer.try_into().ok()?;
    let mut k = clamp(secret);
    let u = decode(peer);
    let shared = dispatch!(agree_any(&k, &u));
    super::wipe(&mut k);
    nonzero(encode(&shared))
}

fn agree_any<M: Mul>(k: &[u8; LEN], u: &Fe) -> Fe {
    let (x, z) = ladder::<M>(k, u);
    let r = M::mul(&x, &invert(&z));
    wipe_fe(&mut [x, z]);
    r
}

/// [`public_key`] and [`agree`] of one secret together, as a server's
/// side of a key exchange needs them: the same results, with one
/// inversion where the two take one each (Montgomery's trick: 1 / a and
/// 1 / b from 1 / ab), about 1.5 µs of the 27. `None` as [`agree`] says.
pub(crate) fn public_key_and_agree(
    secret: &[u8; LEN],
    peer: &[u8],
) -> Option<([u8; LEN], [u8; LEN])> {
    let peer: &[u8; LEN] = peer.try_into().ok()?;
    let mut k = clamp(secret);
    let u = decode(peer);
    let (public, shared) = dispatch!(both_any(&k, &u));
    super::wipe(&mut k);
    // The ladder's z is zero only for a peer key of small order, whose
    // shared secret is zero and refused: the public key, which the zero
    // spoils, is then never used.
    let shared = nonzero(encode(&shared))?;
    Some((encode(&public), shared))
}

fn both_any<M: Mul>(k: &[u8; LEN], u: &Fe) -> (Fe, Fe) {
    let (pu, pw) = base::<M>(k);
    let (x, z) = ladder::<M>(k, u);
    let inv = invert(&M::mul(&pw, &z));
    let public = M::mul(&M::mul(&pu, &z), &inv);
    let shared = M::mul(&M::mul(&x, &pw), &inv);
    wipe_fe(&mut [pu, pw, x, z, inv]);
    (public, shared)
}

/// `out`, unless it is all zeros.
fn nonzero(mut out: [u8; LEN]) -> Option<[u8; LEN]> {
    // Whether the secret is zero is public: the handshake fails on it.
    let zero = out.iter().fold(0u8, |acc, &b| acc | b) == 0;
    super::ct::public(&zero);
    // SAFETY: a valid, aligned reference to a local. Read through memory,
    // so the value the check marked public is the one decided on.
    if unsafe { std::ptr::read_volatile(&zero) } {
        return None;
    }
    let found = out;
    super::wipe(&mut out);
    Some(found)
}

/// Whether this processor runs [`Adx`]: BMI2 for `mulx`, ADX for `adcx`
/// and `adox`. Not in a test or fuzz run that asked for the portable
/// code ([`super::portable`]), nor with `--cfg giong_pq_portable`.
#[cfg(target_arch = "x86_64")]
#[inline]
fn has_adx() -> bool {
    #[cfg(any(test, fuzzing))]
    if FORCE_ADX.with(std::cell::Cell::get) {
        return true;
    }
    super::has_wide() && (cfg!(giong_bench_adx) || std::is_x86_feature_detected!("adx"))
}

#[cfg(all(target_arch = "x86_64", any(test, fuzzing)))]
thread_local! {
    /// Set while a test runs [`Adx`] where the processor does not say it
    /// can: under Valgrind, which hides ADX from `cpuid` but runs it.
    static FORCE_ADX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with [`Adx`] whatever `cpuid` says: only under Valgrind,
/// which runs `adcx` and `adox` (and says it cannot), or where the
/// processor has them.
#[cfg(all(target_arch = "x86_64", any(test, fuzzing)))]
#[allow(dead_code)]
pub(crate) fn with_adx<R>(f: impl FnOnce() -> R) -> R {
    let before = FORCE_ADX.with(|c| c.replace(true));
    let result = f();
    FORCE_ADX.with(|c| c.set(before));
    result
}

/// RFC 7748, section 5: the three low bits cleared (a multiple of the
/// cofactor 8), bit 255 cleared and bit 254 set.
fn clamp(secret: &[u8; LEN]) -> [u8; LEN] {
    let mut k = *secret;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    k
}

/// A u-coordinate from its 32 bytes, the top bit ignored (RFC 7748,
/// section 5). Values from p to 2^255 - 1 are taken as they are; they
/// are congruent to the element they stand for.
fn decode(bytes: &[u8; LEN]) -> Fe {
    let mut fe = [0u64; 4];
    for (word, chunk) in fe.iter_mut().zip(bytes.chunks_exact(8)) {
        *word = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
    }
    fe[3] &= MASK_63;
    fe
}

/// The 32 bytes of `fe`, reduced below p.
fn encode(fe: &Fe) -> [u8; LEN] {
    let r = reduce(fe);
    let mut out = [0u8; LEN];
    for (chunk, word) in out.chunks_exact_mut(8).zip(r) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    out
}

const MASK_63: u64 = (1 << 63) - 1;

/// p = 2^255 - 19.
#[cfg(test)]
const P: Fe = [u64::MAX - 18, u64::MAX, u64::MAX, MASK_63];

/// `fe` reduced below p.
#[inline(always)]
fn reduce(fe: &Fe) -> Fe {
    // Bit 255 is worth 19: now below 2^255 + 19.
    let mut r = *fe;
    let top = r[3] >> 63;
    r[3] &= MASK_63;
    let (r, _) = add_word(&r, 19 * top);
    // Less than 2^255 + 19 < 2p: subtract p once if r + 19 reaches 2^255.
    let (mut t, _) = add_word(&r, 19);
    let over = t[3] >> 63;
    t[3] &= MASK_63;
    let keep = over.wrapping_neg();
    std::array::from_fn(|i| (t[i] & keep) | (r[i] & !keep))
}

/// `a + w` and the carry out of the top word.
#[inline(always)]
fn add_word(a: &Fe, w: u64) -> (Fe, u64) {
    let mut r = [0u64; 4];
    let mut carry = u128::from(w);
    for i in 0..4 {
        let v = u128::from(a[i]) + carry;
        r[i] = v as u64;
        carry = v >> 64;
    }
    (r, carry as u64)
}

/// `a + b`.
#[inline(always)]
fn add(a: &Fe, b: &Fe) -> Fe {
    let mut r = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let v = u128::from(a[i]) + u128::from(b[i]) + carry;
        r[i] = v as u64;
        carry = v >> 64;
    }
    // 2^256 is worth 38; a carry out of that leaves the low word below
    // 38, which the second 38 cannot carry out of.
    let (mut r, carry) = add_word(&r, 38 * carry as u64);
    r[0] = r[0].wrapping_add(38 * carry);
    r
}

/// `a - b`.
#[inline(always)]
fn sub(a: &Fe, b: &Fe) -> Fe {
    let mut r = [0u64; 4];
    let mut borrow = 0u64;
    for i in 0..4 {
        let v = u128::from(a[i]).wrapping_sub(u128::from(b[i]) + u128::from(borrow));
        r[i] = v as u64;
        borrow = (v >> 127) as u64;
    }
    // A borrow added 2^256, worth 38: take 38 off. If that borrows too,
    // the words are at least 2^256 - 38 and the second 38 cannot.
    let mut again = 0u64;
    let mut take = 38 * borrow;
    for word in &mut r {
        let v = u128::from(*word).wrapping_sub(u128::from(take) + u128::from(again));
        *word = v as u64;
        again = (v >> 127) as u64;
        take = 0;
    }
    r[0] = r[0].wrapping_sub(38 * again);
    r
}

#[inline(always)]
fn mul_a24(a: &Fe) -> Fe {
    let mut r = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let v = u128::from(a[i]) * 121_666 + carry;
        r[i] = v as u64;
        carry = v >> 64;
    }
    let (mut r, carry) = add_word(&r, 38 * carry as u64);
    r[0] = r[0].wrapping_add(38 * carry);
    r
}

/// Swaps `a` and `b` when `swap` is 1, leaves them when it is 0, the same
/// instructions either way.
#[inline(always)]
fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = swap.wrapping_neg();
    for i in 0..4 {
        let t = mask & (a[i] ^ b[i]);
        a[i] ^= t;
        b[i] ^= t;
    }
}

/// `a` replaced by `b` when `take` is 1, the same instructions either way.
#[inline(always)]
fn cmov(take: u64, a: &mut Fe, b: &Fe) {
    let mask = take.wrapping_neg();
    for i in 0..4 {
        a[i] ^= mask & (a[i] ^ b[i]);
    }
}

/// Multiplication and squaring in the field: the two kinds of code.
trait Mul {
    fn mul(a: &Fe, b: &Fe) -> Fe;
    fn sqr(a: &Fe) -> Fe;
    fn add(a: &Fe, b: &Fe) -> Fe;
    fn sub(a: &Fe, b: &Fe) -> Fe;
    /// `a * 121666`, (A + 2) / 4 for curve25519's A = 486662.
    fn a24(a: &Fe) -> Fe;
    /// `a` when `pick` is 1, `b` when it is 0, the same instructions
    /// either way.
    fn select(pick: u64, a: &Fe, b: &Fe) -> Fe;

    /// X25519(k, u) for a clamped `k`, as a fraction.
    #[inline(always)]
    fn ladder(k: &[u8; LEN], u: &Fe) -> Frac
    where
        Self: Sized,
    {
        ladder_any::<Self>(k, u)
    }

    /// X25519(k, 9) for a clamped `k`, as a fraction.
    #[inline(always)]
    fn base(k: &[u8; LEN]) -> Frac
    where
        Self: Sized,
    {
        base_any::<Self>(k)
    }
}

/// Rust on `u128`, for any processor.
struct Portable;

impl Mul for Portable {
    #[inline(always)]
    fn mul(a: &Fe, b: &Fe) -> Fe {
        let mut t = [0u64; 8];
        for i in 0..4 {
            let mut carry = 0u128;
            for j in 0..4 {
                let v = u128::from(a[i]) * u128::from(b[j]) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            t[i + 4] = carry as u64;
        }
        fold(&t)
    }

    #[inline(always)]
    fn sqr(a: &Fe) -> Fe {
        // The six products a_i * a_j (i < j) once, doubled, plus the
        // four squares.
        let mut t = [0u64; 8];
        for i in 0..3 {
            let mut carry = 0u128;
            for j in i + 1..4 {
                let v = u128::from(a[i]) * u128::from(a[j]) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            t[i + 4] = carry as u64;
        }
        t[7] = t[6] >> 63;
        for i in (2..7).rev() {
            t[i] = t[i] << 1 | t[i - 1] >> 63;
        }
        t[1] <<= 1;
        let mut carry = 0u128;
        for i in 0..4 {
            let v = u128::from(a[i]) * u128::from(a[i]) + u128::from(t[2 * i]) + carry;
            t[2 * i] = v as u64;
            let v = u128::from(t[2 * i + 1]) + (v >> 64);
            t[2 * i + 1] = v as u64;
            carry = v >> 64;
        }
        fold(&t)
    }

    #[inline(always)]
    fn add(a: &Fe, b: &Fe) -> Fe {
        add(a, b)
    }

    #[inline(always)]
    fn sub(a: &Fe, b: &Fe) -> Fe {
        sub(a, b)
    }

    #[inline(always)]
    fn a24(a: &Fe) -> Fe {
        mul_a24(a)
    }

    #[inline(always)]
    fn select(pick: u64, a: &Fe, b: &Fe) -> Fe {
        let mut r = *b;
        cmov(pick, &mut r, a);
        r
    }
}

/// A product of eight words brought below 2^255 + 2^11: the high half
/// is worth 38 times as much in the low half (2^256 = 38 modulo p), then
/// bit 255 and the word above it 19 times as much.
#[inline(always)]
fn fold(t: &[u64; 8]) -> Fe {
    let mut r = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let v = u128::from(t[i]) + u128::from(t[i + 4]) * 38 + carry;
        r[i] = v as u64;
        carry = v >> 64;
    }
    // carry < 39: (carry * 2 + bit 255) * 19 fits below 2^11.
    let top = (carry as u64) << 1 | r[3] >> 63;
    r[3] &= MASK_63;
    let (r, _) = add_word(&r, 19 * top);
    r
}

// The ladder for `Adx`, all in one block of assembly: the compiler, left
// to place the field operations, stored and reloaded their words in ways
// that cost a third of the time. Each macro below writes the text of one
// operation on field elements in the state buffer that `rdi` points to
// (offsets in bytes, see `ladder_adx`); all use rax, rcx, rdx, rsi and
// r8 to r15 freely.
//
// The results are only partly reduced, and each operation relies on the
// bounds of its inputs, as s2n-bignum's ladder does. Products and
// squares fold their high half times 38, then bit 255 and what is above
// it times 19, so they are below 2^255 + 2^11 ("small"). A sum or a
// difference folds the carry or borrow out of the top word once, worth
// 38: once is enough when the second operand is small (a sum of two
// below 2^256 that carries is then below 2^255 + 2^12; a difference that
// borrows is then at least 2^256 - 2^255 - 2^11, far from borrowing
// again). Every operand in the ladder that this applies to is a product,
// a square or `cmadd`'s result.

/// `[r] = [a] * [b]`, small.
#[cfg(target_arch = "x86_64")]
macro_rules! mul4 {
    ($r:literal, $a:literal, $b:literal) => {
        concat!(
            "xor ecx, ecx\n",
            "mov rdx, [rdi + ",
            $b,
            "]\n",
            "mulx r9, r8, [rdi + ",
            $a,
            "]\n",
            "mulx r10, rax, [rdi + ",
            $a,
            " + 8]\n",
            "add r9, rax\n",
            "mulx r11, rax, [rdi + ",
            $a,
            " + 16]\n",
            "adc r10, rax\n",
            "mulx r12, rax, [rdi + ",
            $a,
            " + 24]\n",
            "adc r11, rax\n",
            "adc r12, rcx\n",
            mul4_row!($a, $b, 8, r9, r10, r11, r12, r13),
            mul4_row!($a, $b, 16, r10, r11, r12, r13, r14),
            mul4_row!($a, $b, 24, r11, r12, r13, r14, r15),
            fold!(),
            store!($r),
        )
    };
}

/// One row of `mul4`: `[a] * [b + $i]` added at word $i / 8, the low
/// words through `adcx` (CF) and the high words through `adox` (OF).
#[cfg(target_arch = "x86_64")]
macro_rules! mul4_row {
    ($a:literal, $b:literal, $i:literal, $w0:ident, $w1:ident, $w2:ident, $w3:ident, $w4:ident) => {
        concat!(
            "xor ecx, ecx\n",
            "mov rdx, [rdi + ",
            $b,
            " + ",
            $i,
            "]\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            "]\n",
            "adcx ",
            stringify!($w0),
            ", rax\n",
            "adox ",
            stringify!($w1),
            ", rsi\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            " + 8]\n",
            "adcx ",
            stringify!($w1),
            ", rax\n",
            "adox ",
            stringify!($w2),
            ", rsi\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            " + 16]\n",
            "adcx ",
            stringify!($w2),
            ", rax\n",
            "adox ",
            stringify!($w3),
            ", rsi\n",
            "mulx ",
            stringify!($w4),
            ", rax, [rdi + ",
            $a,
            " + 24]\n",
            "adcx ",
            stringify!($w3),
            ", rax\n",
            "adox ",
            stringify!($w4),
            ", rcx\n",
            "adcx ",
            stringify!($w4),
            ", rcx\n",
        )
    };
}

/// r8..r15 (a product of eight words) to r8..r11, small: r12..r15 times
/// 38 into r8..r11 (the carry word lands in r12, below 39), then bit 255
/// and r12 times 19.
#[cfg(target_arch = "x86_64")]
macro_rules! fold {
    () => {
        concat!(
            "mov edx, 38\n",
            "xor ecx, ecx\n",
            "mulx rsi, rax, r12\n",
            "adcx r8, rax\n",
            "adox r9, rsi\n",
            "mulx rsi, rax, r13\n",
            "adcx r9, rax\n",
            "adox r10, rsi\n",
            "mulx rsi, rax, r14\n",
            "adcx r10, rax\n",
            "adox r11, rsi\n",
            "mulx r12, rax, r15\n",
            "adcx r11, rax\n",
            "adox r12, rcx\n",
            "adcx r12, rcx\n",
            top19!(r12),
        )
    };
}

/// r8..r11 plus $w * 2^256 (a small word) brought below 2^255 + 2^23:
/// bit 255 and the word above, times 19. Needs rcx = 0.
#[cfg(target_arch = "x86_64")]
macro_rules! top19 {
    ($w:ident) => {
        concat!(
            "shld ",
            stringify!($w),
            ", r11, 1\n",
            "btr r11, 63\n",
            "imul ",
            stringify!($w),
            ", ",
            stringify!($w),
            ", 19\n",
            "add r8, ",
            stringify!($w),
            "\n",
            "adc r9, rcx\n",
            "adc r10, rcx\n",
            "adc r11, rcx\n",
        )
    };
}

/// `[r] = r8..r11`.
#[cfg(target_arch = "x86_64")]
macro_rules! store {
    ($r:literal) => {
        concat!(
            "mov [rdi + ",
            $r,
            "], r8\n",
            "mov [rdi + ",
            $r,
            " + 8], r9\n",
            "mov [rdi + ",
            $r,
            " + 16], r10\n",
            "mov [rdi + ",
            $r,
            " + 24], r11\n",
        )
    };
}

/// `[r] = [a]^2`, small: the six products a_i * a_j (i < j) once,
/// doubled, plus the four squares, then `fold`.
#[cfg(target_arch = "x86_64")]
macro_rules! sqr4 {
    ($r:literal, $a:literal) => {
        concat!(
            "mov rdx, [rdi + ",
            $a,
            "]\n",
            "mulx r10, r9, [rdi + ",
            $a,
            " + 8]\n",
            "mulx r11, rax, [rdi + ",
            $a,
            " + 16]\n",
            "add r10, rax\n",
            "mulx r12, rax, [rdi + ",
            $a,
            " + 24]\n",
            "adc r11, rax\n",
            "adc r12, 0\n",
            "mov rdx, [rdi + ",
            $a,
            " + 8]\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            " + 16]\n",
            "mulx r13, r8, [rdi + ",
            $a,
            " + 24]\n",
            "add r11, rax\n",
            "adc r12, rsi\n",
            "adc r13, 0\n",
            "add r12, r8\n",
            "adc r13, 0\n",
            "mov rdx, [rdi + ",
            $a,
            " + 16]\n",
            "mulx r14, rax, [rdi + ",
            $a,
            " + 24]\n",
            "add r13, rax\n",
            "adc r14, 0\n",
            "xor r15d, r15d\n",
            "add r9, r9\n",
            "adc r10, r10\n",
            "adc r11, r11\n",
            "adc r12, r12\n",
            "adc r13, r13\n",
            "adc r14, r14\n",
            "adc r15, r15\n",
            "mov rdx, [rdi + ",
            $a,
            "]\n",
            "mulx rsi, r8, rdx\n",
            "add r9, rsi\n",
            "mov rdx, [rdi + ",
            $a,
            " + 8]\n",
            "mulx rsi, rax, rdx\n",
            "adc r10, rax\n",
            "adc r11, rsi\n",
            "mov rdx, [rdi + ",
            $a,
            " + 16]\n",
            "mulx rsi, rax, rdx\n",
            "adc r12, rax\n",
            "adc r13, rsi\n",
            "mov rdx, [rdi + ",
            $a,
            " + 24]\n",
            "mulx rsi, rax, rdx\n",
            "adc r14, rax\n",
            "adc r15, rsi\n",
            fold!(),
            store!($r),
        )
    };
}

/// `[r] = [a] + [b]`, below 2^256 (one fold: see above).
#[cfg(target_arch = "x86_64")]
macro_rules! add4 {
    ($r:literal, $a:literal, $b:literal) => {
        concat!(
            "mov r8, [rdi + ",
            $a,
            "]\n",
            "add r8, [rdi + ",
            $b,
            "]\n",
            "mov r9, [rdi + ",
            $a,
            " + 8]\n",
            "adc r9, [rdi + ",
            $b,
            " + 8]\n",
            "mov r10, [rdi + ",
            $a,
            " + 16]\n",
            "adc r10, [rdi + ",
            $b,
            " + 16]\n",
            "mov r11, [rdi + ",
            $a,
            " + 24]\n",
            "adc r11, [rdi + ",
            $b,
            " + 24]\n",
            "sbb rax, rax\n",
            "and eax, 38\n",
            "add r8, rax\n",
            "adc r9, 0\n",
            "adc r10, 0\n",
            "adc r11, 0\n",
            store!($r),
        )
    };
}

/// `[r] = [a] - [b]`, below 2^256 (one fold: see above).
#[cfg(target_arch = "x86_64")]
macro_rules! sub4 {
    ($r:literal, $a:literal, $b:literal) => {
        concat!(
            "mov r8, [rdi + ",
            $a,
            "]\n",
            "sub r8, [rdi + ",
            $b,
            "]\n",
            "mov r9, [rdi + ",
            $a,
            " + 8]\n",
            "sbb r9, [rdi + ",
            $b,
            " + 8]\n",
            "mov r10, [rdi + ",
            $a,
            " + 16]\n",
            "sbb r10, [rdi + ",
            $b,
            " + 16]\n",
            "mov r11, [rdi + ",
            $a,
            " + 24]\n",
            "sbb r11, [rdi + ",
            $b,
            " + 24]\n",
            "sbb rax, rax\n",
            "and eax, 38\n",
            "sub r8, rax\n",
            "sbb r9, 0\n",
            "sbb r10, 0\n",
            "sbb r11, 0\n",
            store!($r),
        )
    };
}

/// `[r] = 121666 * [a] + [b]`, small.
#[cfg(target_arch = "x86_64")]
macro_rules! cmadd4 {
    ($r:literal, $a:literal, $b:literal) => {
        concat!(
            "mov r8, [rdi + ",
            $b,
            "]\n",
            "mov r9, [rdi + ",
            $b,
            " + 8]\n",
            "mov r10, [rdi + ",
            $b,
            " + 16]\n",
            "mov r11, [rdi + ",
            $b,
            " + 24]\n",
            "xor ecx, ecx\n",
            "mov edx, 121666\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            "]\n",
            "adcx r8, rax\n",
            "adox r9, rsi\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            " + 8]\n",
            "adcx r9, rax\n",
            "adox r10, rsi\n",
            "mulx rsi, rax, [rdi + ",
            $a,
            " + 16]\n",
            "adcx r10, rax\n",
            "adox r11, rsi\n",
            "mulx r12, rax, [rdi + ",
            $a,
            " + 24]\n",
            "adcx r11, rax\n",
            "adox r12, rcx\n",
            "adcx r12, rcx\n",
            top19!(r12),
            store!($r),
        )
    };
}

/// `[r] = [a]` if the zero flag is clear, else `[b]`: `cmov`, which
/// takes the same time either way and loads both.
#[cfg(target_arch = "x86_64")]
macro_rules! mux4 {
    ($r:literal, $a:literal, $b:literal) => {
        concat!(
            "mov r8, [rdi + ",
            $b,
            "]\n",
            "mov r9, [rdi + ",
            $b,
            " + 8]\n",
            "mov r10, [rdi + ",
            $b,
            " + 16]\n",
            "mov r11, [rdi + ",
            $b,
            " + 24]\n",
            "cmovnz r8, [rdi + ",
            $a,
            "]\n",
            "cmovnz r9, [rdi + ",
            $a,
            " + 8]\n",
            "cmovnz r10, [rdi + ",
            $a,
            " + 16]\n",
            "cmovnz r11, [rdi + ",
            $a,
            " + 24]\n",
            store!($r),
        )
    };
}

/// x86-64 assembly with `mulx`, `adcx` and `adox`: run only where
/// [`has_adx`] says the processor has them.
#[cfg(target_arch = "x86_64")]
struct Adx;

#[cfg(target_arch = "x86_64")]
impl Mul for Adx {
    #[inline(always)]
    fn mul(a: &Fe, b: &Fe) -> Fe {
        // a, b, then the product: the layout `mul4` reads through rdi.
        let mut st = [0u64; 12];
        st[..4].copy_from_slice(a);
        st[4..8].copy_from_slice(b);
        // SAFETY: reads and writes only `st` (through rdi) and the
        // registers it names; no stack. `mulx`, `adcx` and `adox` exist
        // on this processor: `Adx` runs only where `has_adx` found them.
        unsafe {
            core::arch::asm!(
                mul4!(64, 0, 32),
                in("rdi") st.as_mut_ptr(),
                out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _,
                out("r8") _, out("r9") _, out("r10") _, out("r11") _,
                out("r12") _, out("r13") _, out("r14") _, out("r15") _,
                options(nostack),
            );
        }
        st[8..].try_into().expect("four words")
    }

    #[inline(always)]
    fn sqr(a: &Fe) -> Fe {
        let mut st = [0u64; 8];
        st[..4].copy_from_slice(a);
        // SAFETY: as in `mul`.
        unsafe {
            core::arch::asm!(
                sqr4!(32, 0),
                in("rdi") st.as_mut_ptr(),
                out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _,
                out("r8") _, out("r9") _, out("r10") _, out("r11") _,
                out("r12") _, out("r13") _, out("r14") _, out("r15") _,
                options(nostack),
            );
        }
        st[4..].try_into().expect("four words")
    }

    #[inline(always)]
    fn add(a: &Fe, b: &Fe) -> Fe {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        // SAFETY: reads the four words of `a` and of `b`, writes only the
        // registers it names. A carry out of the top word is worth 38; a
        // carry out of adding that leaves the low word below 38.
        unsafe {
            core::arch::asm!(
                "mov {r0}, [{a}]",
                "add {r0}, [{b}]",
                "mov {r1}, [{a} + 8]",
                "adc {r1}, [{b} + 8]",
                "mov {r2}, [{a} + 16]",
                "adc {r2}, [{b} + 16]",
                "mov {r3}, [{a} + 24]",
                "adc {r3}, [{b} + 24]",
                "sbb {t}, {t}",
                "and {t}, 38",
                "add {r0}, {t}",
                "adc {r1}, 0",
                "adc {r2}, 0",
                "adc {r3}, 0",
                "sbb {t}, {t}",
                "and {t}, 38",
                "add {r0}, {t}",
                a = in(reg) a.as_ptr(),
                b = in(reg) b.as_ptr(),
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                t = out(reg) _,
                options(pure, readonly, nostack),
            );
        }
        [r0, r1, r2, r3]
    }

    #[inline(always)]
    fn sub(a: &Fe, b: &Fe) -> Fe {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        // SAFETY: as in `add`. A borrow out of the top word took 2^256,
        // worth 38: 38 more comes off; if that borrows, the words are at
        // least 2^256 - 38 and a second 38 cannot.
        unsafe {
            core::arch::asm!(
                "mov {r0}, [{a}]",
                "sub {r0}, [{b}]",
                "mov {r1}, [{a} + 8]",
                "sbb {r1}, [{b} + 8]",
                "mov {r2}, [{a} + 16]",
                "sbb {r2}, [{b} + 16]",
                "mov {r3}, [{a} + 24]",
                "sbb {r3}, [{b} + 24]",
                "sbb {t}, {t}",
                "and {t}, 38",
                "sub {r0}, {t}",
                "sbb {r1}, 0",
                "sbb {r2}, 0",
                "sbb {r3}, 0",
                "sbb {t}, {t}",
                "and {t}, 38",
                "sub {r0}, {t}",
                a = in(reg) a.as_ptr(),
                b = in(reg) b.as_ptr(),
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                t = out(reg) _,
                options(pure, readonly, nostack),
            );
        }
        [r0, r1, r2, r3]
    }

    #[inline(always)]
    fn a24(a: &Fe) -> Fe {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        // SAFETY: as in `mul`, reading the four words of `a`. The fifth
        // word (below 121666) times 38 into the four, then a carry out of
        // that, worth 38, once more.
        unsafe {
            core::arch::asm!(
                "mov edx, 121666",
                "mulx {h0}, {r0}, [{a}]",
                "mulx {h1}, {r1}, [{a} + 8]",
                "add {r1}, {h0}",
                "mulx {h0}, {r2}, [{a} + 16]",
                "adc {r2}, {h1}",
                "mulx {h1}, {r3}, [{a} + 24]",
                "adc {r3}, {h0}",
                "adc {h1}, 0",
                "imul {h1}, {h1}, 38",
                "add {r0}, {h1}",
                "adc {r1}, 0",
                "adc {r2}, 0",
                "adc {r3}, 0",
                "sbb {h1}, {h1}",
                "and {h1}, 38",
                "add {r0}, {h1}",
                a = in(reg) a.as_ptr(),
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                h0 = out(reg) _,
                h1 = out(reg) _,
                out("rdx") _,
                options(pure, readonly, nostack),
            );
        }
        [r0, r1, r2, r3]
    }

    #[inline(always)]
    fn ladder(k: &[u8; LEN], u: &Fe) -> Frac {
        ladder_adx(k, u)
    }

    #[inline(always)]
    fn base(k: &[u8; LEN]) -> Frac {
        base_adx(k)
    }

    #[inline(always)]
    fn select(pick: u64, a: &Fe, b: &Fe) -> Fe {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        // SAFETY: reads the four words of `a` and of `b`. `cmov` takes
        // the same time whichever way it goes, and no branch is taken:
        // the compiler would otherwise be free to make the masks of
        // `cmov` (the function) into wide loads and stores that the
        // next assembly reads back word by word, slowly.
        unsafe {
            core::arch::asm!(
                "mov {r0}, [{b}]",
                "mov {r1}, [{b} + 8]",
                "mov {r2}, [{b} + 16]",
                "mov {r3}, [{b} + 24]",
                "test {pick}, {pick}",
                "cmovnz {r0}, [{a}]",
                "cmovnz {r1}, [{a} + 8]",
                "cmovnz {r2}, [{a} + 16]",
                "cmovnz {r3}, [{a} + 24]",
                a = in(reg) a.as_ptr(),
                b = in(reg) b.as_ptr(),
                pick = in(reg) pick,
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                options(pure, readonly, nostack),
            );
        }
        [r0, r1, r2, r3]
    }
}

/// `z` to the power p - 2, its inverse (zero for zero), by Bernstein and
/// Yang's constant-time GCD ("Fast constant-time gcd computation and
/// modular inversion", 2019) as libsecp256k1's `modinv64` runs it: ten
/// rounds of 59 division steps on the low 64 bits of f and g, each
/// round's 2x2 matrix then applied to the whole of f, g and of the
/// Bézout coefficients d, e, in signed limbs of 62 bits. 590 steps
/// suffice for any input below 2^256. About a third of the time of
/// raising to the power p - 2, which is 265 operations in a row.
fn invert(z: &Fe) -> Fe {
    let z = reduce(z);
    let mut f = P62;
    let mut g = to_62(&z);
    let mut d = [0i64; 5];
    let mut e = [1i64, 0, 0, 0, 0];
    let mut zeta = -1i64;
    for _ in 0..10 {
        let (next, t) = divsteps_59(zeta, f[0] as u64, g[0] as u64);
        zeta = next;
        update_de(&mut d, &mut e, &t);
        update_fg(&mut f, &mut g, &t);
    }
    // g is 0 and f is ±1 (the GCD of p and z, for z not 0): d is ±1/z.
    normalize(&mut d, f[4]);
    let r = from_62(&d);
    super::wipe(&mut d);
    super::wipe(&mut e);
    super::wipe(&mut f);
    super::wipe(&mut g);
    r
}

/// p in signed limbs of 62 bits.
const P62: [i64; 5] = [
    0x3fff_ffff_ffff_ffed,
    0x3fff_ffff_ffff_ffff,
    0x3fff_ffff_ffff_ffff,
    0x3fff_ffff_ffff_ffff,
    0x7f,
];
/// 1 / p modulo 2^62.
const P_INV62: u64 = 0x3943_5e50_d794_35e5;
const M62: u64 = u64::MAX >> 2;

/// A matrix of four entries, each in -2^62..=2^62, times 2^62 / 2^59.
#[cfg_attr(test, derive(Debug, PartialEq))]
struct Trans {
    u: i64,
    v: i64,
    q: i64,
    r: i64,
}

/// `a` (below 2^255) as five limbs of 62 bits.
fn to_62(a: &Fe) -> [i64; 5] {
    [
        (a[0] & M62) as i64,
        ((a[0] >> 62 | a[1] << 2) & M62) as i64,
        ((a[1] >> 60 | a[2] << 4) & M62) as i64,
        ((a[2] >> 58 | a[3] << 6) & M62) as i64,
        (a[3] >> 56) as i64,
    ]
}

/// The inverse of `to_62`, for limbs in 0..2^62 and a value below 2^256.
fn from_62(a: &[i64; 5]) -> Fe {
    let a = a.map(|limb| limb as u64);
    [
        a[0] | a[1] << 62,
        a[1] >> 2 | a[2] << 60,
        a[2] >> 4 | a[3] << 58,
        a[3] >> 6 | a[4] << 56,
    ]
}

/// 59 division steps on the low bits of f (odd) and g: the new zeta and
/// the matrix that takes (f, g) to (f', g') * 2^62.
///
/// The steps run in three blocks of 20, 20 and 19 on packed words, as
/// s2n-bignum's `word_divstep59` does: a word holds the low 20 bits of f
/// (or g) and, at bits 21 and 42, the two entries of its row of the
/// block's matrix times -2^20. A step then changes two words where the
/// plain form changes six (f, g and four entries), and halving g halves
/// its row with it. After a block, its matrix is read out of the words
/// and applied to f and g for the next block's low bits.
#[inline(always)]
fn divsteps_59(mut zeta: i64, f0: u64, g0: u64) -> (i64, Trans) {
    let (mut f, mut g) = (f0 as i64, g0 as i64);
    let m1 = block(&mut zeta, f, g, Steps::Twenty);
    (f, g) = apply(&m1, f, g);
    let m2 = block(&mut zeta, f, g, Steps::Twenty);
    (f, g) = apply(&m2, f, g);
    let m3 = block(&mut zeta, f, g, Steps::Nineteen);
    let m = product(&m3, &product(&m2, &m1));
    // Each block's matrix is negated, so their product is; and the 59
    // steps' matrix is times 2^59, the caller's times 2^62.
    (
        zeta,
        Trans {
            u: m[0].wrapping_mul(-8),
            v: m[1].wrapping_mul(-8),
            q: m[2].wrapping_mul(-8),
            r: m[3].wrapping_mul(-8),
        },
    )
}

/// How many steps a block makes.
#[derive(Clone, Copy, PartialEq)]
enum Steps {
    Twenty,
    Nineteen,
}

/// A block of division steps on the low 20 bits of f and g, packed: its
/// matrix (by rows), negated and times 2^20 (2^19 for nineteen steps).
#[inline(always)]
fn block(zeta: &mut i64, f: i64, g: i64, steps: Steps) -> [i64; 4] {
    // f's row starts as (-2^20, 0), g's as (0, -2^20).
    let pf = (f as u64 & 0xf_ffff) | 0xffff_fe00_0000_0000;
    let pg = (g as u64 & 0xf_ffff) | 0xc000_0000_0000_0000;
    #[cfg(target_arch = "x86_64")]
    let (pf, pg) = {
        // The assembly keeps d = -2 zeta - 1, which is odd.
        let mut d = -2 * *zeta - 1;
        // SAFETY: registers only; any x86-64 processor.
        let words = unsafe {
            match steps {
                Steps::Twenty => steps_20(&mut d, pf, pg),
                Steps::Nineteen => steps_19(&mut d, pf, pg),
            }
        };
        *zeta = (-d - 1) >> 1;
        words
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (pf, pg) = steps_packed(zeta, pf, pg, steps);
    // The rounded fields: for nineteen steps each holds twice the entry.
    let (left, right) = match steps {
        Steps::Twenty => (22, 42),
        Steps::Nineteen => (21, 43),
    };
    let low = |p: u64| (p.wrapping_add(1 << 20) << left) as i64 >> 43;
    let high = |p: u64| p.wrapping_add((1 << 41) + (1 << 20)) as i64 >> right;
    [low(pf), high(pf), low(pg), high(pg)]
}

/// The steps of [`block`] in Rust, with masks: what processors other than
/// x86-64 run, and what the tests check the assembly against.
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
#[inline(always)]
fn steps_packed(zeta: &mut i64, mut pf: u64, mut pg: u64, steps: Steps) -> (u64, u64) {
    let n = if steps == Steps::Twenty { 20 } else { 19 };
    // -1 when g is odd; the next one is read from bit 1 before g is
    // halved, off the path from one step to the next.
    let mut odd = (pg & 1).wrapping_neg();
    for _ in 0..n {
        // zeta < 0 (f and g may trade places), and g odd.
        let negative = (*zeta >> 63) as u64;
        let both = negative & odd;
        // -f, f or 0, to add to g: f is odd, so flipping every bit of it
        // but the lowest negates it.
        let x = (pf ^ (negative & !1)) & odd;
        pf ^= (pf ^ pg) & both;
        pg = pg.wrapping_add(x);
        *zeta = (*zeta ^ both as i64).wrapping_sub(1);
        odd = ((pg << 62) as i64 >> 63) as u64;
        pg = ((pg as i64) >> 1) as u64;
    }
    (pf, pg)
}

/// The low bits of (f, g) after a block of twenty steps with matrix `m`
/// (and their sign changed, as `m` is negated).
#[inline(always)]
fn apply(m: &[i64; 4], f: i64, g: i64) -> (i64, i64) {
    (
        m[0].wrapping_mul(f).wrapping_add(m[1].wrapping_mul(g)) >> 20,
        m[2].wrapping_mul(f).wrapping_add(m[3].wrapping_mul(g)) >> 20,
    )
}

/// `a * b` for 2x2 matrices, by rows.
#[inline(always)]
fn product(a: &[i64; 4], b: &[i64; 4]) -> [i64; 4] {
    [
        a[0].wrapping_mul(b[0])
            .wrapping_add(a[1].wrapping_mul(b[2])),
        a[0].wrapping_mul(b[1])
            .wrapping_add(a[1].wrapping_mul(b[3])),
        a[2].wrapping_mul(b[0])
            .wrapping_add(a[3].wrapping_mul(b[2])),
        a[2].wrapping_mul(b[1])
            .wrapping_add(a[3].wrapping_mul(b[3])),
    ]
}

/// The first step of a block in assembly (s2n-bignum's): rsi = d, r9 =
/// f's word, rcx = g's word; rax = -2, r10 = 0, r11 = 2. If d >= 0 and g
/// is odd, f takes g's place, d becomes -d and g becomes g - f (f ^ -2 is
/// -f, f being odd); else if g is odd g becomes g + f; d then gains 2.
/// Choices by `cmov` only.
#[cfg(target_arch = "x86_64")]
macro_rules! divstep_first {
    () => {
        concat!(
            "mov rdi, r9\n",
            "mov r8, rax\n",
            "test rsi, rsi\n",
            "cmovs r8, r10\n",
            "test rcx, 1\n",
            "cmove r8, r10\n",
            "cmove rdi, r10\n",
            "xor rdi, r8\n",
            "xor rsi, r8\n",
            "bt r8, 63\n",
            "cmovb r9, rcx\n",
        )
    };
}

/// The end of a step (d + 2, g + rdi, halved) and the start of the next,
/// which reads g's bit 1 before the halving so that the two overlap.
#[cfg(target_arch = "x86_64")]
macro_rules! divstep_next {
    () => {
        concat!(
            "mov r8, rax\n",
            "sub rsi, rax\n",
            "lea rcx, [rcx + rdi]\n",
            "cmovs r8, r10\n",
            "mov rdi, r9\n",
            "test rcx, r11\n",
            "cmove r8, r10\n",
            "cmove rdi, r10\n",
            "sar rcx, 1\n",
            "xor rdi, r8\n",
            "xor rsi, r8\n",
            "bt r8, 63\n",
            "cmovb r9, rcx\n",
        )
    };
}

/// The end of the last step.
#[cfg(target_arch = "x86_64")]
macro_rules! divstep_last {
    () => {
        concat!("sub rsi, rax\n", "lea rcx, [rcx + rdi]\n", "sar rcx, 1\n")
    };
}

/// Calls `asm!` for a block of division steps: `$body` between the
/// registers' setup and their outputs.
#[cfg(target_arch = "x86_64")]
macro_rules! divsteps_asm {
    ($d:ident, $pf:ident, $pg:ident, $($body:expr),* $(,)?) => {
        core::arch::asm!(
            "mov rax, -2",
            "xor r10d, r10d",
            "mov r11d, 2",
            $($body),*,
            inout("rsi") *$d,
            inout("r9") $pf,
            inout("rcx") $pg,
            out("rax") _, out("rdi") _, out("r8") _, out("r10") _, out("r11") _,
            options(pure, nomem, nostack),
        )
    };
}

/// Twenty steps of [`block`] (d = -2 zeta - 1).
///
/// # Safety
///
/// None needed beyond x86-64: registers only, no memory.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn steps_20(d: &mut i64, mut pf: u64, mut pg: u64) -> (u64, u64) {
    divsteps_asm!(
        d,
        pf,
        pg,
        divstep_first!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_last!(),
    );
    (pf, pg)
}

/// Nineteen steps of [`block`] (d = -2 zeta - 1).
///
/// # Safety
///
/// As [`steps_20`].
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn steps_19(d: &mut i64, mut pf: u64, mut pg: u64) -> (u64, u64) {
    divsteps_asm!(
        d,
        pf,
        pg,
        divstep_first!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_next!(),
        divstep_last!(),
    );
    (pf, pg)
}

/// The 59 steps one at a time, as libsecp256k1's `modinv64` writes them:
/// the tests check [`divsteps_59`] against it.
#[cfg(test)]
fn divsteps_59_plain(mut zeta: i64, f0: u64, g0: u64) -> (i64, Trans) {
    // Starts at the identity times 8, as the caller divides by 2^62.
    let (mut u, mut v, mut q, mut r) = (8u64, 0u64, 0u64, 8u64);
    let (mut f, mut g) = (f0, g0);
    for _ in 3..62 {
        let negative = (zeta >> 63) as u64;
        let odd = (g & 1).wrapping_neg();
        let x = (f ^ negative).wrapping_sub(negative);
        let y = (u ^ negative).wrapping_sub(negative);
        let z = (v ^ negative).wrapping_sub(negative);
        g = g.wrapping_add(x & odd);
        q = q.wrapping_add(y & odd);
        r = r.wrapping_add(z & odd);
        let both = negative & odd;
        zeta = (zeta ^ both as i64).wrapping_sub(1);
        f = f.wrapping_add(g & both);
        u = u.wrapping_add(q & both);
        v = v.wrapping_add(r & both);
        g >>= 1;
        u <<= 1;
        v <<= 1;
    }
    let t = |x: u64| x as i64;
    (
        zeta,
        Trans {
            u: t(u),
            v: t(v),
            q: t(q),
            r: t(r),
        },
    )
}

/// (d, e) = (t * (d, e) + p * (md, me)) / 2^62, with md and me chosen so
/// that the division is exact and the results stay in -2p..p.
#[inline(always)]
fn update_de(d: &mut [i64; 5], e: &mut [i64; 5], t: &Trans) {
    let Trans { u, v, q, r } = *t;
    let sd = d[4] >> 63;
    let se = e[4] >> 63;
    let mut md = (u & sd).wrapping_add(v & se);
    let mut me = (q & sd).wrapping_add(r & se);
    let mut cd = i128::from(u) * i128::from(d[0]) + i128::from(v) * i128::from(e[0]);
    let mut ce = i128::from(q) * i128::from(d[0]) + i128::from(r) * i128::from(e[0]);
    md = md.wrapping_sub((P_INV62.wrapping_mul(cd as u64).wrapping_add(md as u64) & M62) as i64);
    me = me.wrapping_sub((P_INV62.wrapping_mul(ce as u64).wrapping_add(me as u64) & M62) as i64);
    cd += i128::from(P62[0]) * i128::from(md);
    ce += i128::from(P62[0]) * i128::from(me);
    cd >>= 62;
    ce >>= 62;
    for i in 1..5 {
        cd += i128::from(u) * i128::from(d[i])
            + i128::from(v) * i128::from(e[i])
            + i128::from(P62[i]) * i128::from(md);
        ce += i128::from(q) * i128::from(d[i])
            + i128::from(r) * i128::from(e[i])
            + i128::from(P62[i]) * i128::from(me);
        d[i - 1] = (cd as u64 & M62) as i64;
        e[i - 1] = (ce as u64 & M62) as i64;
        cd >>= 62;
        ce >>= 62;
    }
    d[4] = cd as i64;
    e[4] = ce as i64;
}

/// (f, g) = t * (f, g) / 2^62, exact.
#[inline(always)]
fn update_fg(f: &mut [i64; 5], g: &mut [i64; 5], t: &Trans) {
    let Trans { u, v, q, r } = *t;
    let mut cf = i128::from(u) * i128::from(f[0]) + i128::from(v) * i128::from(g[0]);
    let mut cg = i128::from(q) * i128::from(f[0]) + i128::from(r) * i128::from(g[0]);
    cf >>= 62;
    cg >>= 62;
    for i in 1..5 {
        cf += i128::from(u) * i128::from(f[i]) + i128::from(v) * i128::from(g[i]);
        cg += i128::from(q) * i128::from(f[i]) + i128::from(r) * i128::from(g[i]);
        f[i - 1] = (cf as u64 & M62) as i64;
        g[i - 1] = (cg as u64 & M62) as i64;
        cf >>= 62;
        cg >>= 62;
    }
    f[4] = cf as i64;
    g[4] = cg as i64;
}

/// `r` (in -2p..p) brought into 0..p, negated first when `sign` (the top
/// limb of f) is negative.
#[inline(always)]
fn normalize(r: &mut [i64; 5], sign: i64) {
    let add = r[4] >> 63;
    for (limb, p) in r.iter_mut().zip(P62) {
        *limb += p & add;
    }
    let negate = sign >> 63;
    for limb in r.iter_mut() {
        *limb = (*limb ^ negate).wrapping_sub(negate);
    }
    carry_62(r);
    let add = r[4] >> 63;
    for (limb, p) in r.iter_mut().zip(P62) {
        *limb += p & add;
    }
    carry_62(r);
}

/// Each limb's bits above 62 (signed) into the next.
#[inline(always)]
fn carry_62(r: &mut [i64; 5]) {
    for i in 0..4 {
        r[i + 1] += r[i] >> 62;
        r[i] &= M62 as i64;
    }
}

/// X25519(k, u) for a clamped `k`, as a fraction.
#[inline(always)]
fn ladder<M: Mul>(k: &[u8; LEN], u: &Fe) -> Frac {
    M::ladder(k, u)
}

/// X25519(k, u) for a clamped `k`: the Montgomery ladder of RFC 7748,
/// section 5, as the fraction x / z.
///
/// The ladder keeps R0 and R1 (R1 - R0 = u) and, for each bit b of k,
/// replaces them with 2 * R_b and R0 + R1. The sum is the same whichever
/// b is, so it stays in the slot `m` and the doubled point in `n`; which
/// slot holds R0 then depends on the bit before, and a bit that differs
/// from it doubles `m` instead of `n`. Only the two inputs of the
/// doubling are chosen, with masks, so the additions and subtractions at
/// the start of each step wait on nothing but the step before (as in
/// s2n-bignum's ladder).
#[inline(never)]
fn ladder_any<M: Mul>(k: &[u8; LEN], u: &Fe) -> Frac {
    let x1 = *u;
    // R0 = (1 : 0), the point at infinity, in `n`; R1 = (u : 1) in `m`.
    let (mut xm, mut zm, mut xn, mut zn) = (x1, ONE, ONE, ZERO);
    let mut before = 0u64;
    for t in (0..255).rev() {
        let bit = u64::from(k[t / 8] >> (t % 8)) & 1;
        let pick_m = bit ^ before;
        before = bit;
        let sm = M::add(&xm, &zm);
        let dm = M::sub(&xm, &zm);
        let sn = M::add(&xn, &zn);
        let dn = M::sub(&xn, &zn);
        let s = M::select(pick_m, &sm, &sn);
        let d = M::select(pick_m, &dm, &dn);
        // R0 + R1 (u is their difference).
        let dmsn = M::mul(&dm, &sn);
        let dnsm = M::mul(&dn, &sm);
        xm = M::sqr(&M::add(&dmsn, &dnsm));
        zm = M::mul(&x1, &M::sqr(&M::sub(&dmsn, &dnsm)));
        // 2 * R_b: (s^2 * d^2 : p * (d^2 + 121666 * p)), p = s^2 - d^2.
        let ss = M::sqr(&s);
        let dd = M::sqr(&d);
        let p = M::sub(&ss, &dd);
        xn = M::mul(&ss, &dd);
        zn = M::mul(&p, &M::add(&dd, &M::a24(&p)));
    }
    // R0 is in `m` when the last bit was 1.
    let x = M::select(before, &xm, &xn);
    let z = M::select(before, &zm, &zn);
    wipe_fe(&mut [xm, zm, xn, zn]);
    (x, z)
}

/// The ladder of [`ladder`] in assembly, for `Adx`; the inversion at the
/// end is `invert::<Adx>`.
#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn ladder_adx(k: &[u8; LEN], u: &Fe) -> Frac {
    // The state, by byte offset: 0 x1, 32 xm, 64 zm, 96 xn, 128 zn,
    // 160 sm, 192 dm, 224 sn, 256 dn, 288 s, 320 d, 352 dm * sn,
    // 384 dn * sm, 416 s^2, 448 d^2, 480 and 512 their sum and
    // difference, 544 p, 576 e, 608 the scalar (32 bytes), 640 the bit
    // index t (254 down to 0), 648 the bit before.
    let mut st = [0u64; 82];
    st[..4].copy_from_slice(u);
    st[4..8].copy_from_slice(u);
    st[8] = 1;
    st[12] = 1;
    for (word, chunk) in st[76..80].iter_mut().zip(k.chunks_exact(8)) {
        *word = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
    }
    st[80] = 254;
    // SAFETY: reads and writes only `st` (82 words, through rdi) and the
    // registers it names; no stack. The processor has BMI2 and ADX: this
    // runs only for `Adx`, which runs only where `has_adx` found them.
    // The one branch is the loop's, on the public bit index; the bit of
    // the scalar chooses only through `cmov`.
    unsafe {
        core::arch::asm!(
            "2:",
            add4!(160, 32, 64),
            sub4!(192, 32, 64),
            add4!(224, 96, 128),
            sub4!(256, 96, 128),
            // pick = bit t of the scalar, xor the bit before.
            "mov rcx, [rdi + 640]",
            "mov rax, rcx",
            "shr rax, 3",
            "movzx eax, byte ptr [rdi + rax + 608]",
            "and ecx, 7",
            "shr eax, cl",
            "and eax, 1",
            "mov rdx, [rdi + 648]",
            "mov [rdi + 648], rax",
            "xor rax, rdx",
            mux4!(288, 160, 224),
            "test rax, rax",
            mux4!(320, 192, 256),
            mul4!(352, 192, 224),
            mul4!(384, 256, 160),
            sqr4!(416, 288),
            sqr4!(448, 320),
            add4!(480, 352, 384),
            sub4!(512, 352, 384),
            sub4!(544, 416, 448),
            sqr4!(32, 480),
            sqr4!(512, 512),
            cmadd4!(576, 544, 448),
            mul4!(64, 512, 0),
            mul4!(96, 416, 448),
            mul4!(128, 544, 576),
            "sub qword ptr [rdi + 640], 1",
            "jns 2b",
            in("rdi") st.as_mut_ptr(),
            out("rax") _,
            out("rcx") _,
            out("rdx") _,
            out("rsi") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r11") _,
            out("r12") _,
            out("r13") _,
            out("r14") _,
            out("r15") _,
            options(nostack),
        );
    }
    let fe = |i: usize| -> Fe { st[i..i + 4].try_into().expect("four words") };
    let before = st[81];
    let x = Adx::select(before, &fe(4), &fe(12));
    let z = Adx::select(before, &fe(8), &fe(16));
    super::wipe(&mut st);
    (x, z)
}

fn wipe_fe(fes: &mut [Fe]) {
    for fe in fes {
        super::wipe(fe);
    }
}

/// A point of edwards25519 in extended coordinates: x = X/Z, y = Y/Z,
/// x * y = T/Z.
#[derive(Clone, Copy)]
struct Ext {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

/// A point of edwards25519 as a table keeps it: y + x, y - x, 2 * d * x * y,
/// in that order (the assembly of `base_adx` reads them so).
#[derive(Clone, Copy)]
#[repr(C)]
struct Niels {
    ypx: Fe,
    ymx: Fe,
    xy2d: Fe,
}

const IDENTITY: Ext = Ext {
    x: ZERO,
    y: ONE,
    z: ONE,
    t: ZERO,
};

const NIELS_IDENTITY: Niels = Niels {
    ypx: ONE,
    ymx: ONE,
    xy2d: ZERO,
};

/// 2 * d, d = -121665 / 121666 (RFC 7748, section 4.1).
const D2: Fe = [
    0xebd6_9b94_26b2_f159,
    0x00e0_149a_8283_b156,
    0x198e_80f2_eef3_d130,
    0x2406_d9dc_56df_fce7,
];

/// The base point B of edwards25519 (RFC 7748, section 4.1), the image of
/// curve25519's u = 9.
const BASE_X: Fe = [
    0xc956_2d60_8f25_d51a,
    0x692c_c760_9525_a7b2,
    0xc0a4_e231_fdd6_dc5c,
    0x2169_36d3_cd6e_53fe,
];
const BASE_Y: Fe = [
    0x6666_6666_6666_6658,
    0x6666_6666_6666_6666,
    0x6666_6666_6666_6666,
    0x6666_6666_6666_6666,
];

/// `p + q` (add-2008-hwcd-3, for a = -1).
#[inline(always)]
fn add_niels<M: Mul>(p: &Ext, q: &Niels) -> Ext {
    let a = M::mul(&M::sub(&p.y, &p.x), &q.ymx);
    let b = M::mul(&M::add(&p.y, &p.x), &q.ypx);
    let c = M::mul(&p.t, &q.xy2d);
    let d = M::add(&p.z, &p.z);
    let (e, f, g, h) = (
        M::sub(&b, &a),
        M::sub(&d, &c),
        M::add(&d, &c),
        M::add(&b, &a),
    );
    Ext {
        x: M::mul(&e, &f),
        y: M::mul(&g, &h),
        z: M::mul(&f, &g),
        t: M::mul(&e, &h),
    }
}

/// `p + q` for two points in extended coordinates: building the table.
fn add_ext<M: Mul>(p: &Ext, q: &Ext) -> Ext {
    let a = M::mul(&M::sub(&p.y, &p.x), &M::sub(&q.y, &q.x));
    let b = M::mul(&M::add(&p.y, &p.x), &M::add(&q.y, &q.x));
    let c = M::mul(&M::mul(&p.t, &q.t), &D2);
    let zz = M::mul(&p.z, &q.z);
    let d = M::add(&zz, &zz);
    let (e, f, g, h) = (
        M::sub(&b, &a),
        M::sub(&d, &c),
        M::add(&d, &c),
        M::add(&b, &a),
    );
    Ext {
        x: M::mul(&e, &f),
        y: M::mul(&g, &h),
        z: M::mul(&f, &g),
        t: M::mul(&e, &h),
    }
}

/// `2 * p` (dbl-2008-hwcd, for a = -1).
#[inline(always)]
fn double<M: Mul>(p: &Ext) -> Ext {
    let a = M::sqr(&p.x);
    let b = M::sqr(&p.y);
    let zz = M::sqr(&p.z);
    let c = M::add(&zz, &zz);
    let e = M::sub(&M::sub(&M::sqr(&M::add(&p.x, &p.y)), &a), &b);
    let g = M::sub(&b, &a);
    let f = M::sub(&g, &c);
    let h = M::sub(&M::sub(&ZERO, &a), &b);
    Ext {
        x: M::mul(&e, &f),
        y: M::mul(&g, &h),
        z: M::mul(&f, &g),
        t: M::mul(&e, &h),
    }
}

/// The digits a scalar is split into: signed, of 5 bits (`digits`).
const DIGITS: usize = 52;
/// Multiples of a table row: digits run from -16 to 16.
const ENTRIES: usize = 16;
/// Rows: one per pair of digits.
const ROWS: usize = DIGITS / 2;

/// j * 1024^i * B for i in 0..26 and j in 1..=16, as `TABLE[i][j - 1]`.
type Table = [[Niels; ENTRIES]; ROWS];

/// The table (39 KiB), computed once per process with the code for any
/// processor (its entries are public): the first public key of a process
/// takes about 0.35 ms instead of 7.5 µs.
fn table() -> &'static Table {
    static TABLE: OnceLock<Box<Table>> = OnceLock::new();
    TABLE.get_or_init(build_table)
}

fn build_table() -> Box<Table> {
    type M = Portable;
    let base = Ext {
        x: BASE_X,
        y: BASE_Y,
        z: ONE,
        t: M::mul(&BASE_X, &BASE_Y),
    };
    let mut points = Vec::with_capacity(ROWS * ENTRIES);
    let mut row = base;
    for _ in 0..ROWS {
        let mut multiple = row;
        for _ in 0..ENTRIES {
            points.push(multiple);
            multiple = add_ext::<M>(&multiple, &row);
        }
        for _ in 0..10 {
            row = double::<M>(&row);
        }
    }
    // Affine coordinates for all of them with one inversion (Montgomery's
    // trick): prefix products of Z, one inverse, then back down.
    let mut prefix = Vec::with_capacity(points.len());
    let mut acc = ONE;
    for p in &points {
        prefix.push(acc);
        acc = M::mul(&acc, &p.z);
    }
    let mut inv = invert(&acc);
    let mut table = Box::new([[NIELS_IDENTITY; ENTRIES]; ROWS]);
    for (n, p) in points.iter().enumerate().rev() {
        let zinv = M::mul(&inv, &prefix[n]);
        inv = M::mul(&inv, &p.z);
        let x = M::mul(&p.x, &zinv);
        let y = M::mul(&p.y, &zinv);
        table[n / ENTRIES][n % ENTRIES] = Niels {
            ypx: reduce(&add(&y, &x)),
            ymx: reduce(&sub(&y, &x)),
            xy2d: reduce(&M::mul(&M::mul(&x, &y), &D2)),
        };
    }
    table
}

/// `TABLE[i][|b| - 1]`, negated when `b` is negative, the identity when
/// `b` is 0, for `b` in -16..=16: every entry of the row is read.
#[inline(always)]
fn select<M: Mul>(row: &[Niels; ENTRIES], b: i8) -> Niels {
    let negative = u64::from(b as u8 >> 7);
    let abs = (b as u8 ^ (negative as u8).wrapping_neg()).wrapping_add(negative as u8);
    let mut t = NIELS_IDENTITY;
    for (j, entry) in row.iter().enumerate() {
        let x = u64::from(abs ^ (j as u8 + 1));
        let equal = x.wrapping_sub(1) >> 63;
        cmov(equal, &mut t.ypx, &entry.ypx);
        cmov(equal, &mut t.ymx, &entry.ymx);
        cmov(equal, &mut t.xy2d, &entry.xy2d);
    }
    // -(x, y) = (-x, y): y + x and y - x trade places, 2dxy changes sign.
    let mut ypx = t.ypx;
    cswap(negative, &mut ypx, &mut t.ymx);
    t.ypx = ypx;
    let minus = M::sub(&ZERO, &t.xy2d);
    cmov(negative, &mut t.xy2d, &minus);
    t
}

/// `k` (below 2^255) as 52 signed digits of 5 bits, each in -16..=16:
/// k = sum of e[i] * 32^i.
#[inline(always)]
fn digits(k: &[u8; LEN]) -> [i8; DIGITS] {
    let mut words = [0u64; 4];
    for (word, chunk) in words.iter_mut().zip(k.chunks_exact(8)) {
        *word = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
    }
    let mut e = [0i8; DIGITS];
    for (i, digit) in e.iter_mut().enumerate().take(DIGITS - 1) {
        // Where the digit starts is public, not what it holds.
        let (w, shift) = (5 * i / 64, 5 * i % 64);
        let mut v = words[w] >> shift;
        if shift > 59 && w < 3 {
            v |= words[w + 1] << (64 - shift);
        }
        *digit = (v & 31) as i8;
    }
    super::wipe(&mut words);
    let mut carry = 0i8;
    for digit in e.iter_mut().take(DIGITS - 1) {
        *digit += carry;
        carry = (*digit + 16) >> 5;
        *digit -= carry << 5;
    }
    e[DIGITS - 1] = carry;
    e
}

/// X25519(k, 9) for a clamped `k`, through edwards25519: k * B as the sum
/// of 52 table entries and five doublings, then u = (1 + y) / (1 - y), as
/// the fraction (Z + Y) / (Z - Y).
#[inline(always)]
fn base<M: Mul>(k: &[u8; LEN]) -> Frac {
    M::base(k)
}

#[inline(never)]
fn base_any<M: Mul>(k: &[u8; LEN]) -> Frac {
    let table = table();
    let mut e = digits(k);
    // The odd digits, times 32, then the even ones: 32^(2i+1) = 32 *
    // 1024^i.
    let mut h = IDENTITY;
    for i in (1..DIGITS).step_by(2) {
        h = add_niels::<M>(&h, &select::<M>(&table[i / 2], e[i]));
    }
    for _ in 0..5 {
        h = double::<M>(&h);
    }
    for i in (0..DIGITS).step_by(2) {
        h = add_niels::<M>(&h, &select::<M>(&table[i / 2], e[i]));
    }
    super::wipe(&mut e);
    let u = (M::add(&h.z, &h.y), M::sub(&h.z, &h.y));
    wipe_fe(&mut [h.x, h.y, h.z, h.t]);
    u
}

/// `[128..224] = row[|b| - 1]` (y + x, y - x, 2dxy), negated when b < 0,
/// the identity when b = 0 (rsi the row, rax the digit b in -16..=16).
/// Every entry is read and the one wanted kept by blends on a mask of
/// lanes equal to |b|, in AVX2 registers: `cmov` on the general
/// registers would compete with the carry chains of the multiplications
/// for the same two execution ports.
#[cfg(target_arch = "x86_64")]
macro_rules! select_niels {
    () => {
        concat!(
            // rcx = -1 when b < 0; rax = |b|, in each lane of ymm7.
            "mov rcx, rax\n",
            "sar rcx, 63\n",
            "xor rax, rcx\n",
            "sub rax, rcx\n",
            "vmovq xmm7, rax\n",
            "vpbroadcastq ymm7, xmm7\n",
            // ymm5 = 1 in each lane; ymm6 = j, from 1; the identity's
            // y + x and y - x are 1, its 2dxy 0.
            "mov edx, 1\n",
            "vmovq xmm0, rdx\n",
            "vpbroadcastq ymm5, xmm0\n",
            "vmovdqa ymm6, ymm5\n",
            "vmovdqa ymm1, ymm0\n",
            "vpxor ymm2, ymm2, ymm2\n",
            select_entry!(0),
            select_entry!(96),
            select_entry!(192),
            select_entry!(288),
            select_entry!(384),
            select_entry!(480),
            select_entry!(576),
            select_entry!(672),
            select_entry!(768),
            select_entry!(864),
            select_entry!(960),
            select_entry!(1056),
            select_entry!(1152),
            select_entry!(1248),
            select_entry!(1344),
            select_entry!(1440),
            // Negated: y + x and y - x trade places.
            "vmovq xmm4, rcx\n",
            "vpbroadcastq ymm4, xmm4\n",
            "vpblendvb ymm3, ymm0, ymm1, ymm4\n",
            "vpblendvb ymm1, ymm1, ymm0, ymm4\n",
            "vmovdqu [rdi + 128], ymm3\n",
            "vmovdqu [rdi + 160], ymm1\n",
            "vmovdqu [rdi + 192], ymm2\n",
            "vzeroupper\n",
            // ... and 2dxy becomes p - 2dxy (the table's are below p).
            "mov r8, [rdi + 192]\n",
            "mov r9, [rdi + 200]\n",
            "mov r10, [rdi + 208]\n",
            "mov r11, [rdi + 216]\n",
            "mov r12, -19\n",
            "sub r12, r8\n",
            "mov r13, -1\n",
            "sbb r13, r9\n",
            "mov r14, -1\n",
            "sbb r14, r10\n",
            "mov r15, 0x7fffffffffffffff\n",
            "sbb r15, r11\n",
            "test rcx, rcx\n",
            "cmovnz r8, r12\n",
            "cmovnz r9, r13\n",
            "cmovnz r10, r14\n",
            "cmovnz r11, r15\n",
            store!(192),
        )
    };
}

/// The entry at byte `$at` of the row into ymm0..ymm2 if |b| (ymm7) is
/// j (ymm6); then j + 1.
#[cfg(target_arch = "x86_64")]
macro_rules! select_entry {
    ($at:literal) => {
        concat!(
            "vpcmpeqq ymm4, ymm6, ymm7\n",
            "vpblendvb ymm0, ymm0, [rsi + ",
            $at,
            "], ymm4\n",
            "vpblendvb ymm1, ymm1, [rsi + ",
            $at,
            " + 32], ymm4\n",
            "vpblendvb ymm2, ymm2, [rsi + ",
            $at,
            " + 64], ymm4\n",
            "vpaddq ymm6, ymm6, ymm5\n",
        )
    };
}

/// [`base`] for `Adx`: each table entry chosen and added in one block of
/// assembly.
#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn base_adx(k: &[u8; LEN]) -> Frac {
    // SAFETY: `Adx` runs only where `has_adx` found AVX2 too
    // (`has_wide`), which is all `base_avx2` is compiled for.
    unsafe { base_avx2(k) }
}

/// `base_adx`, compiled where the assembly may name AVX2's registers.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn base_avx2(k: &[u8; LEN]) -> Frac {
    let table = table();
    let mut e = digits(k);
    // The state, by byte offset: the point (X 0, Y 32, Z 64, T 96), the
    // chosen entry (y + x 128, y - x 160, 2dxy 192), then Y - X, Y + X,
    // A, B, C, D, E, F, G, H of `add_niels` from 224 on.
    let mut st = [0u64; 68];
    st[4] = 1;
    st[8] = 1;
    let add = |st: &mut [u64; 68], i: usize| {
        let row = table[i / 2].as_ptr();
        // SAFETY: reads the row (16 entries of 96 bytes, `Niels` being
        // `repr(C)`) through rsi, reads and writes only `st` (68 words,
        // through rdi) and the registers it names; no stack. `Adx` runs
        // only where `has_adx` found BMI2 and ADX. The digit chooses
        // through `cmov` alone.
        unsafe {
            core::arch::asm!(
                select_niels!(),
                sub4!(224, 32, 0),
                add4!(256, 32, 0),
                mul4!(288, 224, 160),
                mul4!(320, 256, 128),
                mul4!(352, 96, 192),
                add4!(384, 64, 64),
                sub4!(416, 320, 288),
                sub4!(448, 384, 352),
                add4!(480, 384, 352),
                add4!(512, 320, 288),
                mul4!(0, 416, 448),
                mul4!(32, 480, 512),
                mul4!(64, 448, 480),
                mul4!(96, 416, 512),
                in("rdi") st.as_mut_ptr(),
                inout("rsi") row => _,
                inout("rax") i64::from(e[i]) => _,
                out("rcx") _, out("rdx") _,
                out("r8") _, out("r9") _, out("r10") _, out("r11") _,
                out("r12") _, out("r13") _, out("r14") _, out("r15") _,
                out("ymm0") _, out("ymm1") _, out("ymm2") _, out("ymm3") _,
                out("ymm4") _, out("ymm5") _, out("ymm6") _, out("ymm7") _,
                options(nostack),
            );
        }
    };
    for i in (1..DIGITS).step_by(2) {
        add(&mut st, i);
    }
    let fe = |st: &[u64; 68], i: usize| -> Fe { st[i..i + 4].try_into().expect("four words") };
    let mut h = Ext {
        x: fe(&st, 0),
        y: fe(&st, 4),
        z: fe(&st, 8),
        t: fe(&st, 12),
    };
    for _ in 0..5 {
        h = double::<Adx>(&h);
    }
    for (i, word) in [h.x, h.y, h.z, h.t].iter().flatten().enumerate() {
        st[i] = *word;
    }
    for i in (0..DIGITS).step_by(2) {
        add(&mut st, i);
    }
    super::wipe(&mut e);
    let (y, z) = (fe(&st, 4), fe(&st, 8));
    let u = (Adx::add(&z, &y), Adx::sub(&z, &y));
    wipe_fe(&mut [h.x, h.y, h.z, h.t]);
    super::wipe(&mut st);
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> [u8; 32] {
        let v: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect();
        v.try_into().unwrap()
    }

    /// Both codes, where this processor runs both.
    fn each(mut f: impl FnMut()) {
        f();
        crate::pq::portable(f);
    }

    /// z * (1 / z) = 1 for the edges of what a field element can hold and
    /// for pseudo-random ones; 1 / 0 = 0.
    #[test]
    fn inverses() {
        assert_eq!(reduce(&invert(&ZERO)), ZERO);
        assert_eq!(reduce(&invert(&P)), ZERO);
        let mut edges: Vec<Fe> = vec![
            ONE,
            [2, 0, 0, 0],
            [u64::MAX; 4],
            [u64::MAX - 18, u64::MAX, u64::MAX, MASK_63],
            [u64::MAX - 17, u64::MAX, u64::MAX, MASK_63],
            [0, 0, 0, 1 << 63],
            [19, 0, 0, 0],
        ];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2000 {
            edges.push(std::array::from_fn(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            }));
        }
        for z in &edges {
            if reduce(z) == ZERO {
                continue;
            }
            assert_eq!(reduce(&Portable::mul(z, &invert(z))), ONE, "{z:x?}");
        }
    }

    /// The packed blocks (assembly on x86-64, masks elsewhere) make the
    /// same steps as the plain form, and so do the masks on x86-64.
    #[test]
    fn packed_division_steps_are_the_plain_ones() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for i in 0..200_000 {
            let (f, g) = (next() | 1, next());
            // zeta stays within -600..600 over 590 steps.
            let zeta = (next() % 1200) as i64 - 600;
            let g = if i % 7 == 0 { g & 0xffff } else { g };
            assert_eq!(
                divsteps_59(zeta, f, g),
                divsteps_59_plain(zeta, f, g),
                "{zeta} {f:x} {g:x}"
            );
            for steps in [Steps::Twenty, Steps::Nineteen] {
                let pf = (f & 0xf_ffff) | 0xffff_fe00_0000_0000;
                let pg = (g & 0xf_ffff) | 0xc000_0000_0000_0000;
                let mut z = zeta;
                let masks = steps_packed(&mut z, pf, pg, steps);
                let mut z2 = zeta;
                assert_eq!(block(&mut z2, f as i64, g as i64, steps), {
                    let (left, right) = if steps == Steps::Twenty {
                        (22, 42)
                    } else {
                        (21, 43)
                    };
                    let low = |p: u64| (p.wrapping_add(1 << 20) << left) as i64 >> 43;
                    let high = |p: u64| p.wrapping_add((1 << 41) + (1 << 20)) as i64 >> right;
                    [low(masks.0), high(masks.0), low(masks.1), high(masks.1)]
                });
                assert_eq!(z, z2);
            }
        }
    }

    #[test]
    fn rfc_7748_section_5_2_vectors() {
        each(|| {
            for (k, u, out) in [
                (
                    "a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4",
                    "e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c",
                    "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552",
                ),
                (
                    "4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d",
                    "e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493",
                    "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957",
                ),
            ] {
                assert_eq!(agree(&hex(k), &hex(u)), Some(hex(out)));
            }
        });
    }

    #[test]
    fn rfc_7748_section_5_2_iterated() {
        each(|| {
            let (mut k, mut u) = ([0u8; 32], [0u8; 32]);
            k[0] = 9;
            u[0] = 9;
            for i in 1..=1000 {
                let next = agree(&k, &u).unwrap();
                u = k;
                k = next;
                if i == 1 {
                    assert_eq!(
                        k,
                        hex("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079")
                    );
                }
            }
            assert_eq!(
                k,
                hex("684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51")
            );
        });
    }

    #[test]
    fn rfc_7748_section_6_1_diffie_hellman() {
        each(|| {
            let alice = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
            let bob = hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
            let alice_public = public_key(&alice);
            let bob_public = public_key(&bob);
            assert_eq!(
                alice_public,
                hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
            );
            assert_eq!(
                bob_public,
                hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
            );
            let shared = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
            assert_eq!(agree(&alice, &bob_public), Some(shared));
            assert_eq!(agree(&bob, &alice_public), Some(shared));
        });
    }
}
