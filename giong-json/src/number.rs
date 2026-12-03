//! JSON numbers: integers as integers, everything else kept as written.

use std::fmt;

use crate::shortest;

/// A JSON number.
///
/// Integers that fit in `u64` or `i64` are stored as such. Any other number
/// read from text (a fraction, an exponent, `-0`, an integer too large for
/// 64 bits) is kept exactly as it was written, so writing the value back
/// gives the same characters and no precision is lost before the caller
/// decides how to read it: [`as_f64`](Number::as_f64) rounds it then, and
/// [`as_str`](Number::as_str) gives the text.
#[derive(Clone)]
pub struct Number(pub(crate) N);

#[derive(Clone)]
pub(crate) enum N {
    /// A non-negative integer.
    Pos(u64),
    /// A negative integer.
    Neg(i64),
    /// A finite float made in code.
    Float(f64),
    /// A number as written in the text, not an integer that fits 64 bits,
    /// up to `SHORT` bytes: kept inline, with no allocation.
    Short(u8, [u8; SHORT]),
    /// A longer one.
    Text(Box<str>),
}

/// The longest number text kept inline: enough for any f64 written in the
/// fewest digits (`-2.2250738585072014e-308` is 24 bytes, most are under
/// 20), and no larger than the other variants.
pub(crate) const SHORT: usize = 22;

impl N {
    /// The number text as written, for a number that is not an integer
    /// that fits 64 bits.
    pub(crate) fn text(s: &str) -> N {
        if s.len() <= SHORT {
            let mut b = [0u8; SHORT];
            b[..s.len()].copy_from_slice(s.as_bytes());
            N::Short(s.len() as u8, b)
        } else {
            N::Text(s.into())
        }
    }

    fn as_text(&self) -> Option<&str> {
        match self {
            // Only ASCII number text is stored.
            N::Short(len, b) => Some(std::str::from_utf8(&b[..*len as usize]).expect("ASCII")),
            N::Text(t) => Some(t),
            _ => None,
        }
    }
}

impl Number {
    /// A float as a number; `None` for NaN and the infinities, which JSON
    /// cannot write.
    pub fn from_f64(f: f64) -> Option<Number> {
        f.is_finite().then_some(Number(N::Float(f)))
    }

    /// The number if it is an integer from 0 to `u64::MAX`.
    pub fn as_u64(&self) -> Option<u64> {
        match self.0 {
            N::Pos(n) => Some(n),
            _ => None,
        }
    }

    /// The number if it is an integer from `i64::MIN` to `i64::MAX`.
    pub fn as_i64(&self) -> Option<i64> {
        match self.0 {
            N::Pos(n) => i64::try_from(n).ok(),
            N::Neg(n) => Some(n),
            _ => None,
        }
    }

    /// The number as the nearest `f64`. Text too large for `f64` gives an
    /// infinity.
    pub fn as_f64(&self) -> f64 {
        match &self.0 {
            N::Pos(n) => *n as f64,
            N::Neg(n) => *n as f64,
            N::Float(f) => *f,
            // Only valid JSON numbers are stored as text, and Rust parses
            // every one of them.
            text => text
                .as_text()
                .map_or(f64::NAN, |t| t.parse().unwrap_or(f64::NAN)),
        }
    }

    /// Whether it is an integer that fits in `u64`.
    pub fn is_u64(&self) -> bool {
        matches!(self.0, N::Pos(_))
    }

    /// Whether it is an integer that fits in `i64`.
    pub fn is_i64(&self) -> bool {
        self.as_i64().is_some()
    }

    /// Whether it is not an integer that fits 64 bits: a fraction, an
    /// exponent, `-0`, or a larger integer.
    pub fn is_f64(&self) -> bool {
        matches!(self.0, N::Float(_) | N::Short(..) | N::Text(_))
    }

    /// The text the number was read from, when it was kept as text (not an
    /// integer that fits 64 bits); `None` otherwise.
    pub fn as_str(&self) -> Option<&str> {
        self.0.as_text()
    }

    /// Writes the number as JSON.
    pub(crate) fn write(&self, out: &mut String) {
        match &self.0 {
            N::Pos(n) => write_u64(out, *n),
            N::Neg(n) => {
                out.push('-');
                write_u64(out, n.unsigned_abs());
            }
            N::Float(f) => write_f64(out, *f),
            text => out.push_str(text.as_text().expect("number text")),
        }
    }
}

/// Two numbers are equal when both are integers of the same value, or when
/// neither is an integer and they are the same `f64` (so `1.0` read from
/// text equals `1.0` made in code). An integer never equals a non-integer,
/// as in serde_json: `1` is not `1.0`.
impl PartialEq for Number {
    fn eq(&self, other: &Number) -> bool {
        match (&self.0, &other.0) {
            (N::Pos(a), N::Pos(b)) => a == b,
            (N::Neg(a), N::Neg(b)) => a == b,
            (N::Pos(_), N::Neg(_)) | (N::Neg(_), N::Pos(_)) => false,
            (N::Pos(_) | N::Neg(_), _) | (_, N::Pos(_) | N::Neg(_)) => false,
            (a, b) if a.as_text().is_some() && a.as_text() == b.as_text() => true,
            _ => self.as_f64() == other.as_f64(),
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::new();
        self.write(&mut s);
        f.write_str(&s)
    }
}

impl fmt::Debug for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Number({self})")
    }
}

macro_rules! from_unsigned {
    ($($t:ty)*) => {$(
        impl From<$t> for Number {
            fn from(n: $t) -> Number {
                Number(N::Pos(n as u64))
            }
        }
    )*};
}
from_unsigned!(u8 u16 u32 u64 usize);

macro_rules! from_signed {
    ($($t:ty)*) => {$(
        impl From<$t> for Number {
            fn from(n: $t) -> Number {
                if n >= 0 {
                    Number(N::Pos(n as u64))
                } else {
                    Number(N::Neg(n as i64))
                }
            }
        }
    )*};
}
from_signed!(i8 i16 i32 i64 isize);

pub(crate) const DIGITS: &[u8; 200] = b"0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// Writes `n` in decimal, two digits at a time.
pub(crate) fn write_u64(out: &mut String, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    while n >= 100 {
        let d = (n % 100) as usize * 2;
        n /= 100;
        at -= 2;
        buf[at..at + 2].copy_from_slice(&DIGITS[d..d + 2]);
    }
    if n >= 10 {
        let d = n as usize * 2;
        at -= 2;
        buf[at..at + 2].copy_from_slice(&DIGITS[d..d + 2]);
    } else {
        at -= 1;
        buf[at] = b'0' + n as u8;
    }
    // ASCII digits.
    out.push_str(std::str::from_utf8(&buf[at..]).expect("digits"));
}

/// Writes `n` in decimal into bytes: four digits per division, and 32-bit
/// arithmetic once the rest fits 32 bits.
#[cfg(feature = "serde")]
#[inline]
pub(crate) fn write_u64_bytes(out: &mut Vec<u8>, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    while n > u64::from(u32::MAX) {
        let rem = (n % 10_000) as usize;
        n /= 10_000;
        at -= 4;
        buf[at..at + 2].copy_from_slice(&DIGITS[rem / 100 * 2..rem / 100 * 2 + 2]);
        buf[at + 2..at + 4].copy_from_slice(&DIGITS[rem % 100 * 2..rem % 100 * 2 + 2]);
    }
    let mut n = n as u32;
    while n >= 10_000 {
        let rem = (n % 10_000) as usize;
        n /= 10_000;
        at -= 4;
        buf[at..at + 2].copy_from_slice(&DIGITS[rem / 100 * 2..rem / 100 * 2 + 2]);
        buf[at + 2..at + 4].copy_from_slice(&DIGITS[rem % 100 * 2..rem % 100 * 2 + 2]);
    }
    let mut n = n as usize;
    if n >= 100 {
        let d = n % 100 * 2;
        n /= 100;
        at -= 2;
        buf[at..at + 2].copy_from_slice(&DIGITS[d..d + 2]);
    }
    if n >= 10 {
        at -= 2;
        buf[at..at + 2].copy_from_slice(&DIGITS[n * 2..n * 2 + 2]);
    } else {
        at -= 1;
        buf[at] = b'0' + n as u8;
    }
    out.extend_from_slice(&buf[at..]);
}

/// Writes a finite float in the fewest digits that read back as the same
/// float, in decimal from 1e-5 up to 1e16 and with an exponent outside that
/// range (1e+16, 1.5e-7), as serde_json writes them; an integral value keeps a `.0`.
pub(crate) fn write_f64(out: &mut String, f: f64) {
    let mut buf = [0; shortest::MAX_LEN];
    let n = shortest::format64(f, &mut buf);
    // ASCII.
    out.push_str(std::str::from_utf8(&buf[..n]).expect("digits"));
}

/// [`write_f64`] into bytes.
#[cfg(feature = "serde")]
#[inline]
pub(crate) fn write_f64_bytes(out: &mut Vec<u8>, f: f64) {
    // Room at the end, written in place, then cut to length: fixed-size
    // stores, no copy.
    let start = out.len();
    out.resize(start + shortest::MAX_LEN, 0);
    let room: &mut [u8; shortest::MAX_LEN] = (&mut out[start..]).try_into().expect("room");
    let n = shortest::format64(f, room);
    out.truncate(start + n);
}

/// The same for an `f32`, in the fewest digits that read back as the same
/// `f32` (`0.1f32` is `0.1`).
#[cfg(feature = "serde")]
#[inline]
pub(crate) fn write_f32_bytes(out: &mut Vec<u8>, f: f32) {
    // Room at the end, written in place, then cut to length: fixed-size
    // stores, no copy.
    let start = out.len();
    out.resize(start + shortest::MAX_LEN, 0);
    let room: &mut [u8; shortest::MAX_LEN] = (&mut out[start..]).try_into().expect("room");
    let n = shortest::format32(f, room);
    out.truncate(start + n);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: &Number) -> String {
        let mut s = String::new();
        n.write(&mut s);
        s
    }

    #[test]
    fn integers_write_in_decimal() {
        for n in [0u64, 7, 10, 99, 100, 12345, u64::MAX] {
            assert_eq!(text(&Number::from(n)), n.to_string());
        }
        for n in [-1i64, -10, -987654321, i64::MIN] {
            assert_eq!(text(&Number::from(n)), n.to_string());
        }
    }

    #[test]
    fn floats_write_as_serde_json_writes_them() {
        for (f, want) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1.5e-7, "1.5e-7"),
            (1e16, "1e+16"),
            (1e300, "1e+300"),
            (123456.789, "123456.789"),
            (0.00001, "0.00001"),
        ] {
            assert_eq!(text(&Number::from_f64(f).unwrap()), want, "{f}");
        }
        assert!(Number::from_f64(f64::NAN).is_none());
        assert!(Number::from_f64(f64::INFINITY).is_none());
    }

    #[test]
    fn equality_keeps_integers_apart_from_floats() {
        assert_eq!(Number::from(3u8), Number::from(3i64));
        assert_ne!(Number::from(1), Number::from_f64(1.0).unwrap());
        assert_eq!(Number(N::text("1.0")), Number::from_f64(1.0).unwrap());
        assert_eq!(Number::from(-5).as_i64(), Some(-5));
        assert_eq!(Number::from(-5).as_u64(), None);
        assert_eq!(Number::from(u64::MAX).as_i64(), None);
    }
}
