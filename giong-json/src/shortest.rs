//! Shortest float printing: the fewest decimal digits that read back as the
//! same float, correctly rounded. The design is Schubfach (Raffaello
//! Giulietti, "The Schubfach way to render doubles", 2020) as Żmij (Victor
//! Zverovich, 2025) refines it: one multiplication by a 128-bit power of
//! ten gives both the shorter candidate and the digit after it, with no
//! loops; the digits are then made eight at a time in one `u64`. All of it
//! is integer arithmetic in safe Rust, with one table (`shortest_tables.rs`).
//!
//! The text is as serde_json writes it (serde_json prints with Żmij), and
//! checked against it byte for byte: every `f32` and a billion random
//! `f64`s (the ignored tests below), a fixed sample on every run. Decimal
//! from 1e-5 up to 1e16 (for an `f32`, 1e-6 up to 1e13) with a `.0` on
//! integral values, otherwise one digit, a point if more follow, and a
//! signed exponent (`1e+16`, `1.5e-7`).

use crate::number::DIGITS;
use crate::shortest_tables::POW10;

/// Room for any float's text (24 bytes at most) plus the fixed-size copies
/// that place it.
pub(crate) const MAX_LEN: usize = 40;

/// floor(log10(2^e)), or floor(log10(3/4 * 2^e)) when the lower neighbour is
/// closer (`regular` is false); for -1334 <= e <= 2620.
#[inline]
fn decimal_exponent(bin_exp: i32, regular: bool) -> i32 {
    (bin_exp * 315_653 - i32::from(!regular) * 131_072) >> 20
}

/// The shift that, after multiplying `bin_sig * 2^bin_exp` by 10^-k, puts
/// the binary point at the same bit for every exponent: the scaled value has
/// `extra` + 64 fraction bits. (k * 217707) >> 16 is floor(log2(10^k)),
/// checked for every k in the table by `scripts/shortest_tables.py`.
#[inline]
fn binary_shift(bin_exp: i32, k: i32, extra: i32) -> u32 {
    (bin_exp + ((k * 217_707) >> 16) + 1 + extra) as u32
}

/// The significand of 10^k, as (high, low).
#[inline]
fn pow10(k: i32) -> (u64, u64) {
    POW10[(k + 293) as usize]
}

#[inline]
fn mul_hi(x: u64, y: u64) -> u64 {
    ((u128::from(x) * u128::from(y)) >> 64) as u64
}

/// (x * y + c) >> 64.
#[inline]
fn mul_add_hi(x: u64, y: u64, c: u64) -> u64 {
    ((u128::from(x) * u128::from(y) + u128::from(c)) >> 64) as u64
}

/// The high 128 bits of the 192-bit product (hi:lo) * y, as (high, low).
#[inline]
fn mul192_hi128(hi: u64, lo: u64, y: u64) -> (u64, u64) {
    let p = u128::from(hi) * u128::from(y);
    let low = (p as u64).wrapping_add(mul_hi(lo, y));
    ((p >> 64) as u64 + u64::from(low < p as u64), low)
}

/// Fraction bits above the 64 below the binary point, for an f64.
/// Fraction bits above the 64 below the binary point, for an f64.
const EXTRA: i32 = 6;

/// The shortest decimal for `bin_sig * 2^bin_exp`, as `(integral, digit,
/// exp)` with the value `(integral * 10 + digit) * 10^exp`: `digit` is 0
/// when the shorter candidate wins, and `integral` may end in zeros.
///
/// Let c be the value scaled by 10^-(e+1), where 10^e <= 2^bin_exp (one
/// unit in the last place) < 10^(e+1). An ulp of c is then under 1, so at
/// most one integer lies within half an ulp of c on either side: if one
/// does, it is the shortest candidate. Otherwise the shortest decimals have
/// one digit more, the ulp is at least 0.1, and the nearest of them is the
/// integer part of c followed by the first fraction digit, rounded.
#[inline]
fn to_decimal64(bin_sig: u64, bin_exp: i32) -> (u64, u64, i32) {
    let e = decimal_exponent(bin_exp, true);
    let shift = binary_shift(bin_exp, -e - 1, EXTRA);
    // Round half to even: an interval's bounds are in it when bin_sig is even.
    let even = 1 - (bin_sig & 1);
    let (hi, lo) = pow10(-e - 1);
    let (ph, pl) = mul192_hi128(hi, lo, bin_sig << shift);
    let integral = ph >> EXTRA;
    let fraction = (ph << (64 - EXTRA)) | (pl >> EXTRA);
    let half_ulp = (hi >> (EXTRA as u32 + 1 - shift)) + even;
    let round_up = fraction.wrapping_add(half_ulp) < fraction;
    let round_down = half_ulp > fraction;
    // The digit after, rounded; +6 settles boundary cases (Żmij's search).
    let mut digit = mul_add_hi(fraction, 10, (1 << 63) + 6);
    if fraction == 1 << 62 {
        // Exactly 2.5: to even.
        digit = 2;
    }
    // Without branches: which candidate wins depends on the data.
    let shorter = u64::from(round_up | round_down);
    (
        integral + u64::from(round_up),
        digit & shorter.wrapping_sub(1),
        e,
    )
}

/// For each f32 exponent field (0 read as 1, as subnormals scale): the
/// high half of the power of ten, the shift and the decimal exponent that
/// [`to_decimal32`] needs, worked out at compile time from the same
/// formulas, so that the multiplication waits on one load instead of two
/// multiplications and a load.
#[cfg(any(feature = "serde", test))]
const F32_SCALES: [(u64, u32, i32); 256] = {
    let mut table = [(0, 0, 0); 256];
    let mut raw = 0;
    while raw < 256 {
        let bin_exp = if raw == 0 { 1 } else { raw as i32 } - 150;
        let e = (bin_exp * 315_653) >> 20;
        let k = -e - 1;
        let shift = (bin_exp + ((k * 217_707) >> 16) + 1 + 34) as u32;
        table[raw] = (POW10[(k + 293) as usize].0, shift, e);
        raw += 1;
    }
    table
};

/// [`to_decimal64`] for an f32 with exponent field `raw_exp`: the high
/// half of the power of ten is enough, so one 64-bit multiplication.
#[cfg(any(feature = "serde", test))]
#[inline(always)]
fn to_decimal32(bin_sig: u64, raw_exp: usize) -> (u64, u64, i32) {
    const EXTRA32: i32 = 34;
    let (hi, shift, e) = F32_SCALES[raw_exp];
    let even = 1 - (bin_sig & 1);
    let p = mul_hi(hi + 1, bin_sig << shift);
    let integral = p >> EXTRA32;
    let fraction = p & ((1 << EXTRA32) - 1);
    let half_ulp = (hi >> (65 - shift)) + even;
    let round_up = (fraction + half_ulp) >> EXTRA32 != 0;
    let round_down = half_ulp > fraction;
    let mut digit = (fraction * 10 + (1 << (EXTRA32 - 1))) >> EXTRA32;
    if fraction == 1 << (EXTRA32 - 2) {
        digit = 2;
    }
    let shorter = u64::from(round_up | round_down);
    (
        integral + u64::from(round_up),
        digit & shorter.wrapping_sub(1),
        e,
    )
}

/// [`to_decimal64`] for a power of two past the smallest exponent, whose
/// lower neighbour is half as far as its upper one: the interval is a
/// quarter ulp below and half an ulp above.
#[inline]
fn to_decimal_power_of_two(bin_sig: u64, bin_exp: i32) -> (u64, u64, i32) {
    let e = decimal_exponent(bin_exp, false);
    let shift = binary_shift(bin_exp, -e - 1, EXTRA);
    let (hi, lo) = pow10(-e - 1);
    let (ph, pl) = mul192_hi128(hi, lo, bin_sig << shift);
    let integral = ph >> EXTRA;
    let fraction = (ph << (64 - EXTRA)) | (pl >> EXTRA);
    let half_ulp = hi >> (EXTRA as u32 + 1 - shift);
    let round_up = half_ulp > u64::MAX - fraction;
    let round_down = (half_ulp >> 1) > fraction;
    let digit = mul_add_hi(fraction, 10, (1 << 63) - 1);
    // Not below the interval's lower bound.
    let lowest = mul_add_hi(fraction.wrapping_sub(half_ulp >> 1), 10, u64::MAX);
    let shorter = u64::from(round_up | round_down);
    (
        integral + u64::from(round_up),
        digit.max(lowest) & shorter.wrapping_sub(1),
        e,
    )
}

/// Eight decimal digits of `x` < 10^8, one per byte, the first in the
/// highest byte: three multiplications, no division.
#[inline(always)]
fn bcd8(x: u64) -> u64 {
    // 4 + 4 digits in 32-bit lanes, 2 + 2 + 2 + 2 in 16-bit lanes, then 1 per byte.
    let x = x + ((1 << 32) - 10_000) * ((x * ((1 << 40) / 10_000 + 1)) >> 40);
    let x = x + ((1 << 16) - 100) * (((x * ((1 << 19) / 100 + 1)) >> 19) & 0x7f_0000_007f);
    x + ((1 << 8) - 10) * (((x * ((1 << 10) / 10 + 1)) >> 10) & 0x000f_000f_000f_000f)
}

/// How many characters at the end are trailing zeros to drop: none when
/// `digit` is not 0, else it and the `zeros` before it. Branchless, as
/// which way it goes changes from number to number.
#[inline(always)]
fn drop_zeros(digit: u64, zeros: usize) -> usize {
    (1 + zeros) & usize::from(digit == 0).wrapping_neg()
}

/// '0' in every byte.
const ZEROS: u64 = 0x3030_3030_3030_3030;

/// The text of `(integral * 10 + digit)`, `digit` 0 standing for none:
/// the first 16 characters in a `u128` (first in the top byte, '0's after
/// the last), a 17th apart, the number of digits, and how many of them
/// are not trailing zeros. Wide: `integral` < 10^16, and >= 10^14 so that
/// it has at most one leading zero in 16 places. Narrow: 10^5 <= `integral` < 2^24.
#[inline(always)]
fn text(integral: u64, digit: u64, wide: bool) -> (u128, u8, usize, usize) {
    let last = b'0' + digit as u8;
    if wide {
        let high = bcd8(integral / 100_000_000);
        let low = bcd8(integral % 100_000_000);
        let skip = high >> 56 == 0;
        let zeros = ((u128::from(high) << 64 | u128::from(low)).trailing_zeros() / 8) as usize;
        let text = u128::from(high | ZEROS) << 64 | u128::from(low | ZEROS);
        let (text, tail) = if skip {
            (text << 8 | u128::from(last), b'0')
        } else {
            (text, last)
        };
        let n = 17 - usize::from(skip);
        let len = n - drop_zeros(digit, zeros);
        (text, tail, n, len)
    } else {
        // At most 9 characters, so shifts of one word: the 8 places of
        // `integral` (one or two leading zeros dropped) and `digit`.
        let b = bcd8(integral);
        let skip = b.leading_zeros() / 8;
        let zeros = (b.trailing_zeros() / 8) as usize;
        let high = b | ZEROS;
        let low = u64::from(last) << 56 | ZEROS >> 8;
        let by = 8 * skip;
        let high = high << by | (low >> 1) >> (63 - by);
        let low = low << by | (ZEROS >> 1) >> (63 - by);
        let n = 9 - skip as usize;
        let len = n - drop_zeros(digit, zeros);
        (u128::from(high) << 64 | u128::from(low), b'0', n, len)
    }
}

/// Writes `(integral * 10 + digit) * 10^exp` into `out` at `at`, returning
/// the end: in decimal when the point falls after at most `max` digits or
/// before at most `-min - 1` zeros, otherwise with an exponent. The text
/// is placed with whole 16-byte stores of registers: nothing written is
/// read back.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn write(
    integral: u64,
    digit: u64,
    exp: i32,
    wide: bool,
    max: i32,
    min: i32,
    out: &mut [u8; MAX_LEN],
    at: usize,
) -> usize {
    let (text, tail, n, len) = text(integral, digit, wide);
    // Where the decimal point falls, counted from the first digit.
    let point = exp + n as i32;
    let out = &mut out[at..];
    if point <= max && point >= len as i32 {
        // 1234e2 -> 123400.0
        let point = point as usize;
        out[..16].copy_from_slice(&text.to_be_bytes());
        out[16] = tail;
        out[point..point + 2].copy_from_slice(b".0");
        at + point + 2
    } else if 0 < point && point <= max {
        // 1234e-2 -> 12.34: the digits from the point on, one place right.
        let point = point as usize;
        out[..16].copy_from_slice(&text.to_be_bytes());
        out[point] = b'.';
        let by = 8 * (point as u32 - 1);
        let after = if wide {
            (text << by) << 8 | u128::from(tail) << by
        } else {
            // Up to 9 characters: the 9th is the top byte of the low word.
            let ninth = (text as u64) >> 56;
            let high = ((text >> 64) as u64) << by << 8 | ninth << by;
            u128::from(high) << 64 | u128::from(ZEROS)
        };
        out[point + 1..point + 17].copy_from_slice(&after.to_be_bytes());
        at + len + 1
    } else if min < point && point <= 0 {
        // 1234e-6 -> 0.001234
        let zeros = (-point) as usize;
        out[..8].copy_from_slice(b"0.000000");
        out[2 + zeros..18 + zeros].copy_from_slice(&text.to_be_bytes());
        out[18 + zeros] = tail;
        at + 2 + zeros + len
    } else {
        // 1234e30 -> 1.234e+33
        out[0] = (text >> 120) as u8;
        out[1] = b'.';
        out[2..18].copy_from_slice(&(text << 8 | u128::from(tail)).to_be_bytes());
        let mut i = len + usize::from(len > 1);
        let e = point - 1;
        out[i] = b'e';
        out[i + 1] = if e < 0 { b'-' } else { b'+' };
        i += 2;
        let mut e = e.unsigned_abs() as usize;
        if e >= 100 {
            out[i] = b'0' + (e / 100) as u8;
            e %= 100;
            i += 1;
            out[i..i + 2].copy_from_slice(&DIGITS[e * 2..e * 2 + 2]);
            i += 2;
        } else if e >= 10 {
            out[i..i + 2].copy_from_slice(&DIGITS[e * 2..e * 2 + 2]);
            i += 2;
        } else {
            out[i] = b'0' + e as u8;
            i += 1;
        }
        at + i
    }
}

/// Writes a finite `f` into `out`, returning the length.
#[inline]
pub(crate) fn format64(f: f64, out: &mut [u8; MAX_LEN]) -> usize {
    let bits = f.to_bits();
    let mantissa = bits & ((1 << 52) - 1);
    let raw_exp = ((bits >> 52) & 0x7ff) as i32;
    let at = usize::from(bits >> 63 != 0);
    out[0] = b'-';
    let (integral, digit, exp) = if raw_exp == 0 {
        if mantissa == 0 {
            out[at..at + 3].copy_from_slice(b"0.0");
            return at + 3;
        }
        // Subnormal: fewer digits; scale them up to 17.
        let (integral, digit, mut exp) = to_decimal64(mantissa, 1 - 1075);
        let mut digits = integral * 10 + digit;
        while digits < 10_000_000_000_000_000 {
            digits *= 10;
            exp -= 1;
        }
        (digits / 10, digits % 10, exp)
    } else if mantissa == 0 {
        to_decimal_power_of_two(1 << 52, raw_exp - 1075)
    } else {
        to_decimal64(mantissa | 1 << 52, raw_exp - 1075)
    };
    write(integral, digit, exp, true, 16, -5, out, at)
}

/// Writes a finite `f` into `out` in the fewest digits that read back as
/// the same `f32`, returning the length. serde_json writes an `f32` in
/// decimal over a narrower range than an `f64`: from 1e-6 up to 1e13.
#[cfg(any(feature = "serde", test))]
#[inline]
pub(crate) fn format32(f: f32, out: &mut [u8; MAX_LEN]) -> usize {
    let bits = f.to_bits();
    let mantissa = u64::from(bits & ((1 << 23) - 1));
    let raw_exp = ((bits >> 23) & 0xff) as i32;
    let at = usize::from(bits >> 31 != 0);
    out[0] = b'-';
    let (integral, digit, exp) = if raw_exp == 0 {
        if mantissa == 0 {
            out[at..at + 3].copy_from_slice(b"0.0");
            return at + 3;
        }
        // Subnormal: fewer digits; scale them up to 9.
        let (integral, digit, mut exp) = to_decimal32(mantissa, 0);
        let mut digits = integral * 10 + digit;
        while digits < 100_000_000 {
            digits *= 10;
            exp -= 1;
        }
        (digits / 10, digits % 10, exp)
    } else if mantissa == 0 {
        to_decimal_power_of_two(1 << 23, raw_exp - 150)
    } else {
        to_decimal32(mantissa | 1 << 23, raw_exp as usize)
    };
    write(integral, digit, exp, false, 13, -6, out, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// serde_json's text for `f` (it prints with the `zmij` crate). The
    /// standard library's shortest digits agree except on an exact tie at
    /// 17 digits, such as 2^-25 = 2.98023223876953125e-8, where Żmij rounds
    /// to even (…312) and the standard library rounds up (…313).
    fn reference<F: ::serde::Serialize>(f: F) -> String {
        serde_json::to_string(&f).unwrap()
    }

    fn ours64(f: f64) -> String {
        let mut buf = [0; MAX_LEN];
        let n = format64(f, &mut buf);
        String::from_utf8(buf[..n].to_vec()).unwrap()
    }

    fn ours32(f: f32) -> String {
        let mut buf = [0; MAX_LEN];
        let n = format32(f, &mut buf);
        String::from_utf8(buf[..n].to_vec()).unwrap()
    }

    fn check64(f: f64) {
        if f.is_finite() {
            assert_eq!(ours64(f), reference(f), "bits {:#x}", f.to_bits());
        }
    }

    fn check32(f: f32) {
        if f.is_finite() {
            assert_eq!(ours32(f), reference(f), "bits {:#x}", f.to_bits());
        }
    }

    #[test]
    fn edges_print_as_serde_json_prints_them() {
        for f in [
            0.0,
            -0.0,
            1.0,
            0.1,
            0.3,
            1e-5,
            9.999999999999999e-6,
            1e16,
            9_999_999_999_999_998.0,
            1e15,
            123456.789,
            1.5e-7,
            5e-324,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
            f64::EPSILON,
            2f64.powi(53),
            2f64.powi(-1022) * 3.0,
            -65.61361699999998,
            1e23,
            9007199254740993.0,
        ] {
            check64(f);
        }
        for f in [
            0.0f32,
            0.1,
            1e16,
            1.5e-7,
            f32::MAX,
            f32::MIN_POSITIVE,
            1e-45,
            16777216.0,
        ] {
            check32(f);
        }
        for e in 0..2047u64 {
            for m in [0, 1, 2, 3, (1 << 52) - 1, (1 << 51), 0x5555_5555_5555] {
                check64(f64::from_bits(e << 52 | m));
            }
        }
        for e in 0..255u32 {
            for m in 0..64 {
                check32(f32::from_bits(e << 23 | m));
                check32(f32::from_bits(e << 23 | ((1 << 23) - 1 - m)));
            }
        }
    }

    #[test]
    fn random_doubles_print_as_serde_json_prints_them() {
        // xorshift64*: a fixed sample over all bit patterns, every run.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let runs = if cfg!(miri) { 100 } else { 200_000 };
        for _ in 0..runs {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let bits = x.wrapping_mul(0x2545_f491_4f6c_dd1d);
            check64(f64::from_bits(bits));
            check32(f32::from_bits(bits as u32));
        }
    }

    /// A billion random f64s: `cargo test --release -p giong-json shortest
    /// -- --ignored`.
    #[test]
    #[ignore = "a billion floats; run by hand with --release"]
    fn a_billion_doubles_print_as_serde_json_prints_them() {
        std::thread::scope(|s| {
            for part in 0..16u64 {
                s.spawn(move || {
                    let mut x =
                        0x9e37_79b9_7f4a_7c15u64 ^ (part + 1).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                    for _ in 0..(1u64 << 30) / 16 {
                        x ^= x >> 12;
                        x ^= x << 25;
                        x ^= x >> 27;
                        check64(f64::from_bits(x.wrapping_mul(0x2545_f491_4f6c_dd1d)));
                    }
                });
            }
        });
    }

    /// Every f32: `cargo test --release -p giong-json shortest -- --ignored`
    /// (about a minute per core).
    #[test]
    #[ignore = "4 billion floats; run by hand with --release"]
    fn every_float_prints_as_serde_json_prints_it() {
        std::thread::scope(|s| {
            for part in 0..16u32 {
                s.spawn(move || {
                    let start = u64::from(part) << 28;
                    for bits in start..start + (1 << 28) {
                        check32(f32::from_bits(bits as u32));
                    }
                });
            }
        });
    }
}
