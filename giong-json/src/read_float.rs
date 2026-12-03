//! Decimal to float, correctly rounded, for the serde reader: a decimal
//! significand of up to 19 digits and a power of ten, as the parser
//! gathers them in its one pass over a number. Two exact paths, then a
//! give-up that the caller answers with the standard library's reader:
//!
//! - Clinger's fast path: a significand up to 2^53 and a power of ten up to
//!   10^22 are both exact f64s, and one IEEE multiplication or division
//!   rounds correctly.
//! - Eisel-Lemire (Daniel Lemire, "Number parsing at a gigabyte per
//!   second", 2021, as Go's strconv does it): the significand times a
//!   128-bit power of ten from `shortest_tables.rs`, rounded, with the
//!   checks that give up when the truncated product cannot decide.
//!
//! Checked against the standard library on every run (a fixed sample) and
//! by the serde fuzz target.

use crate::shortest_tables::POW10;

/// 10^0 to 10^22, all exact.
const EXACT: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// `man * 10^exp10`, correctly rounded, or `None` where these paths cannot
/// tell (the caller then reads the text another way). Not for subnormal
/// results, which are given up.
#[inline]
pub(crate) fn decimal_to_f64(man: u64, exp10: i32) -> Option<f64> {
    if man == 0 {
        return Some(0.0);
    }
    if man <= 1 << 53 && (-22..=22).contains(&exp10) {
        let m = man as f64;
        return Some(if exp10 < 0 {
            m / EXACT[(-exp10) as usize]
        } else {
            m * EXACT[exp10 as usize]
        });
    }
    eisel_lemire(man, exp10)
}

#[inline]
fn mul(x: u64, y: u64) -> (u64, u64) {
    let p = u128::from(x) * u128::from(y);
    ((p >> 64) as u64, p as u64)
}

#[inline]
fn eisel_lemire(man: u64, exp10: i32) -> Option<f64> {
    if !(-293..=308).contains(&exp10) {
        return None;
    }
    let (sig_hi, sig_lo) = POW10[(exp10 + 293) as usize];
    // Normalize, and take floor(log2(10^exp10)) as the table does.
    let clz = man.leading_zeros();
    let man = man << clz;
    let mut exp2 = i64::from((exp10 * 217_707) >> 16) + 64 + 1023 - i64::from(clz);

    let (mut hi, mut lo) = mul(man, sig_hi);
    // The 128-bit product is short by up to man; widen it when that could
    // change the bits kept.
    if hi & 0x1ff == 0x1ff && lo.wrapping_add(man) < man {
        let (y_hi, y_lo) = mul(man, sig_lo);
        let merged_lo = lo.wrapping_add(y_hi);
        let merged_hi = hi + u64::from(merged_lo < lo);
        if merged_hi & 0x1ff == 0x1ff
            && merged_lo.wrapping_add(1) == 0
            && y_lo.wrapping_add(man) < man
        {
            return None;
        }
        hi = merged_hi;
        lo = merged_lo;
    }

    // 54 bits, then round to 53.
    let msb = hi >> 63;
    let mut mantissa = hi >> (msb + 9);
    exp2 -= (1 ^ msb) as i64;
    // Exactly halfway as far as these bits can tell.
    if lo == 0 && hi & 0x1ff == 0 && mantissa & 3 == 1 {
        return None;
    }
    mantissa += mantissa & 1;
    mantissa >>= 1;
    if mantissa >> 53 > 0 {
        mantissa >>= 1;
        exp2 += 1;
    }
    // Subnormal, infinite or NaN: not here.
    if !(1..0x7ff).contains(&exp2) {
        return None;
    }
    Some(f64::from_bits(
        (exp2 as u64) << 52 | mantissa & ((1 << 52) - 1),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str, man: u64, exp10: i32) {
        let want: f64 = text.parse().unwrap();
        if let Some(got) = decimal_to_f64(man, exp10) {
            assert_eq!(got.to_bits(), want.to_bits(), "{text}");
        }
    }

    #[test]
    fn decimals_read_as_the_standard_library_reads_them() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let runs = if cfg!(miri) { 100 } else { 300_000 };
        for _ in 0..runs {
            let digits = 1 + next() % 19;
            let man = next() % 10u64.pow(digits as u32);
            let exp10 = (next() % 700) as i32 - 350;
            check(&format!("{man}e{exp10}"), man, exp10);
        }
        // Halfway cases and edges.
        for (text, man, exp10) in [
            ("9007199254740993", 9_007_199_254_740_993, 0),
            ("9007199254740992", 9_007_199_254_740_992, 0),
            ("2.2250738585072014e-308", 22_250_738_585_072_014, -324),
            ("1.7976931348623157e308", 17_976_931_348_623_157, 292),
            ("1.7976931348623159e308", 17_976_931_348_623_159, 292),
            ("0.1", 1, -1),
            ("123456789012345678e-5", 123_456_789_012_345_678, -5),
        ] {
            check(text, man, exp10);
        }
    }
}
