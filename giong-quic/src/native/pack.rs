//! A connection at rest as a run of bytes: the numbers it is made of, each
//! as short as it goes. One function per structure lists its fields, for
//! writing and for reading alike, so that the two cannot disagree; it takes
//! the structure apart field by field, so that a field added later does not
//! compile until it is listed.

use std::time::{Duration, Instant};

use super::cid::{self, ConnectionId};
use super::ranges::RangeSet;

pub struct Pack<'a> {
    bytes: Bytes<'a>,
    /// What times are written against: they are near it, so short.
    base: Instant,
}

enum Bytes<'a> {
    Save(&'a mut Vec<u8>),
    /// What is left to read.
    Load(&'a [u8]),
}

impl<'a> Pack<'a> {
    /// Fields are written to the end of `out`.
    pub fn save(out: &'a mut Vec<u8>, base: Instant) -> Pack<'a> {
        Pack {
            bytes: Bytes::Save(out),
            base,
        }
    }

    /// Fields are set to what was written to `bytes`, in the same order.
    pub fn load(bytes: &'a [u8], base: Instant) -> Pack<'a> {
        Pack {
            bytes: Bytes::Load(bytes),
            base,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.bytes, Bytes::Load(_))
    }

    /// Seven bits a byte, lowest first.
    pub fn u64(&mut self, v: &mut u64) {
        match &mut self.bytes {
            Bytes::Save(out) => {
                let mut n = *v;
                while n >= 0x80 {
                    out.push(n as u8 | 0x80);
                    n >>= 7;
                }
                out.push(n as u8);
            }
            Bytes::Load(from) => {
                let (mut n, mut shift) = (0, 0);
                loop {
                    let b = from[0];
                    *from = &from[1..];
                    n |= u64::from(b & 0x7f) << shift;
                    if b < 0x80 {
                        break;
                    }
                    shift += 7;
                }
                *v = n;
            }
        }
    }

    pub fn u64s<const N: usize>(&mut self, vs: [&mut u64; N]) {
        for v in vs {
            self.u64(v);
        }
    }

    pub fn u32(&mut self, v: &mut u32) {
        let mut n = u64::from(*v);
        self.u64(&mut n);
        *v = n as u32;
    }

    pub fn usize(&mut self, v: &mut usize) {
        let mut n = *v as u64;
        self.u64(&mut n);
        *v = n as usize;
    }

    /// Eight flags at most, in one byte.
    pub fn flags<const N: usize>(&mut self, vs: [&mut bool; N]) {
        const { assert!(N <= 7, "one byte of the short form") };
        let mut n = vs.iter().rev().fold(0, |n, v| n << 1 | u64::from(**v));
        self.u64(&mut n);
        for (i, v) in vs.into_iter().enumerate() {
            *v = n >> i & 1 != 0;
        }
    }

    pub fn raw(&mut self, v: &mut [u8]) {
        match &mut self.bytes {
            Bytes::Save(out) => out.extend_from_slice(v),
            Bytes::Load(from) => {
                let (a, b) = from.split_at(v.len());
                v.copy_from_slice(a);
                *from = b;
            }
        }
    }

    pub fn i32(&mut self, v: &mut i32) {
        let mut n = i64::from(*v);
        self.i64(&mut n);
        *v = n as i32;
    }

    fn i64(&mut self, v: &mut i64) {
        // Small on either side of zero stays small.
        let mut n = (*v << 1 ^ *v >> 63) as u64;
        self.u64(&mut n);
        *v = (n >> 1) as i64 ^ -((n & 1) as i64);
    }

    pub fn f64(&mut self, v: &mut f64) {
        let mut bytes = v.to_le_bytes();
        self.raw(&mut bytes);
        *v = f64::from_le_bytes(bytes);
    }

    pub fn duration(&mut self, v: &mut Duration) {
        let mut n = v.as_nanos() as u64;
        self.u64(&mut n);
        *v = Duration::from_nanos(n);
    }

    pub fn instant(&mut self, v: &mut Instant) {
        let mut n = match v.checked_duration_since(self.base) {
            Some(after) => after.as_nanos() as i64,
            None => -(self.base.duration_since(*v).as_nanos() as i64),
        };
        self.i64(&mut n);
        if self.is_loading() {
            let d = Duration::from_nanos(n.unsigned_abs());
            *v = if n < 0 { self.base - d } else { self.base + d };
        }
    }

    /// Whether there is one, then it.
    pub fn option<T: Copy>(
        &mut self,
        v: &mut Option<T>,
        zero: T,
        f: impl FnOnce(&mut Self, &mut T),
    ) {
        let mut some = v.is_some();
        self.flags([&mut some]);
        *v = some.then(|| {
            let mut x = v.unwrap_or(zero);
            f(self, &mut x);
            x
        });
    }

    pub fn option_u64(&mut self, v: &mut Option<u64>) {
        self.option(v, 0, Self::u64);
    }

    pub fn option_instant(&mut self, v: &mut Option<Instant>) {
        let base = self.base;
        self.option(v, base, Self::instant);
    }

    pub fn cid(&mut self, v: &mut ConnectionId) {
        let mut bytes = [0; cid::MAX];
        let mut len = v.len();
        bytes[..len].copy_from_slice(v);
        self.usize(&mut len);
        self.raw(&mut bytes[..len]);
        *v = ConnectionId::new(&bytes[..len]).expect("as long as it was");
    }

    pub fn ranges(&mut self, v: &mut RangeSet) {
        let mut len = v.len();
        self.usize(&mut len);
        if self.is_loading() {
            let mut at = 0;
            for _ in 0..len {
                let (mut gap, mut run) = (0, 0);
                self.u64s([&mut gap, &mut run]);
                v.insert(at + gap..at + gap + run);
                at += gap + run;
            }
        } else {
            let mut at = 0;
            for r in v.iter() {
                self.u64s([&mut (r.start - at), &mut (r.end - r.start)]);
                at = r.end;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `f` writes for `value` and then reads into `blank`, and how many
    /// bytes it took.
    fn through<T>(mut value: T, mut blank: T, f: impl Fn(&mut Pack<'_>, &mut T)) -> (T, usize) {
        let (mut bytes, base) = (Vec::new(), Instant::now());
        f(&mut Pack::save(&mut bytes, base), &mut value);
        // Another field after it, which must be found.
        let mut mark = 0x55;
        Pack::save(&mut bytes, base).u64(&mut mark);
        let mut p = Pack::load(&bytes, base);
        f(&mut p, &mut blank);
        mark = 0;
        p.u64(&mut mark);
        assert_eq!(mark, 0x55, "read as many bytes as were written");
        (blank, bytes.len() - 1)
    }

    #[test]
    fn numbers_come_back_and_small_ones_are_short() {
        for (n, len) in [
            (0, 1),
            (127, 1),
            (128, 2),
            (16_383, 2),
            (16_384, 3),
            (1 << 62, 9),
            (u64::MAX, 10),
        ] {
            assert_eq!(through(n, 5, |p, v| p.u64(v)), (n, len));
        }
        assert_eq!(through(u32::MAX, 5, |p, v| p.u32(v)).0, u32::MAX);
        assert_eq!(through(usize::MAX, 5, |p, v| p.usize(v)).0, usize::MAX);
        for n in [0, 1, -1, 63, -64, i32::MAX, i32::MIN] {
            let (back, len) = through(n, 5, |p, v| p.i32(v));
            assert_eq!(back, n);
            assert!(len == 1 || !(-64..64).contains(&n));
        }
        for x in [0.0, -1.5, 1e300, f64::MIN_POSITIVE] {
            assert_eq!(through(x, 5.0, |p, v| p.f64(v)).0, x);
        }
        for d in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_nanos(u64::MAX),
        ] {
            assert_eq!(
                through(d, Duration::from_secs(5), |p, v| p.duration(v)).0,
                d
            );
        }
        for n in [None, Some(0), Some(u64::MAX)] {
            assert_eq!(through(n, Some(5), |p, v| p.option_u64(v)).0, n);
        }
    }

    #[test]
    fn flags_come_back() {
        for n in 0..1u32 << 7 {
            let value: [bool; 7] = std::array::from_fn(|i| n >> i & 1 != 0);
            let (back, len) = through(value, value.map(|v| !v), |p, v| p.flags(v.each_mut()));
            assert_eq!((back, len), (value, 1));
        }
    }

    #[test]
    fn times_on_either_side_of_the_base_come_back() {
        let now = Instant::now();
        let hour = Duration::from_secs(3600);
        for t in [
            now,
            now + hour,
            now - Duration::from_nanos(1),
            now - Duration::from_millis(1),
        ] {
            assert_eq!(through(t, now + hour * 2, |p, v| p.instant(v)).0, t);
            let (some, none) = (Some(t), None);
            assert_eq!(through(some, none, |p, v| p.option_instant(v)).0, some);
            assert_eq!(through(none, some, |p, v| p.option_instant(v)).0, none);
        }
    }

    #[test]
    fn ids_and_ranges_come_back() {
        for len in [0, 1, 8, cid::MAX] {
            let id = ConnectionId::new(&[7; cid::MAX][..len]).unwrap();
            let other = ConnectionId::new(&[1; 5]).unwrap();
            assert_eq!(through(id, other, |p, v| p.cid(v)), (id, len + 1));
        }
        let mut ranges = RangeSet::new();
        assert!(through(ranges.clone(), RangeSet::new(), |p, v| p.ranges(v))
            .0
            .is_empty());
        for r in [0..1, 5..9, 1 << 40..(1 << 40) + 3, u64::MAX - 1..u64::MAX] {
            ranges.insert(r);
            let (back, _) = through(ranges.clone(), RangeSet::new(), |p, v| p.ranges(v));
            assert_eq!(back, ranges);
        }
    }
}
