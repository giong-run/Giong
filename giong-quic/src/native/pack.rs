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
    /// Tests: every field read is given a value of its own, far from what it
    /// starts as. This many were.
    #[cfg(test)]
    Fill(u64),
    /// Tests: the most bytes that the fields so far could have taken.
    #[cfg(test)]
    Most(usize),
}

#[cfg(test)]
impl Pack<'static> {
    pub fn fill(base: Instant) -> Pack<'static> {
        let bytes = Bytes::Fill(0);
        Pack { bytes, base }
    }

    /// The most bytes that `fields` can write.
    pub fn most(base: Instant, fields: impl FnOnce(&mut Self)) -> usize {
        let bytes = Bytes::Most(0);
        let mut p = Pack { bytes, base };
        fields(&mut p);
        match p.bytes {
            Bytes::Most(n) => n,
            _ => unreachable!(),
        }
    }
}

impl Pack<'_> {
    /// The most bytes a number takes ([`Pack::u64`]).
    pub const NUMBER: usize = 9;
    /// The most a connection ID takes.
    pub const CID: usize = 1 + cid::MAX;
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
        match self.bytes {
            Bytes::Save(_) => false,
            Bytes::Load(_) => true,
            #[cfg(test)]
            Bytes::Fill(_) => true,
            #[cfg(test)]
            Bytes::Most(_) => false,
        }
    }

    /// Seven bits a byte. How many more bytes there are is said by the
    /// zeros below the lowest one of the first byte, eight of them by all
    /// zeros there; the number's bits, lowest first, take the rest. So its
    /// length is known at once, and nothing goes byte by byte: a connection
    /// at rest is some two hundred numbers, most of them short.
    pub fn u64(&mut self, v: &mut u64) {
        match &mut self.bytes {
            Bytes::Save(out) => match *v {
                n @ ..=0x7f => out.push((n as u8) << 1 | 1),
                n => save_long(out, n),
            },
            Bytes::Load(from) => match from[0] {
                b if b & 1 != 0 => {
                    *v = u64::from(b >> 1);
                    *from = &from[1..];
                }
                b => *v = load_long(from, b.trailing_zeros() as usize + 1),
            },
            #[cfg(test)]
            Bytes::Fill(n) => {
                *n += 1;
                *v = u64::MAX - *n;
            }
            #[cfg(test)]
            Bytes::Most(n) => *n += Pack::NUMBER,
        }
    }

    /// A number that says how to read on: how many there are of what
    /// follows, or which of a few it is.
    pub fn count(&mut self, v: &mut usize) {
        #[cfg(test)]
        if let Bytes::Fill(_) = self.bytes {
            *v = 3;
            return;
        }
        self.usize(v);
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

    pub fn u16(&mut self, v: &mut u16) {
        let mut n = u64::from(*v);
        self.u64(&mut n);
        *v = n as u16;
    }

    pub fn u8(&mut self, v: &mut u8) {
        let mut n = u64::from(*v);
        self.u64(&mut n);
        *v = n as u8;
    }

    pub fn usize(&mut self, v: &mut usize) {
        let mut n = *v as u64;
        self.u64(&mut n);
        *v = n as usize;
    }

    /// Eight flags at most, in one byte.
    pub fn flags<const N: usize>(&mut self, vs: [&mut bool; N]) {
        const { assert!(N <= 7, "one byte of the short form") };
        #[cfg(test)]
        if let Bytes::Most(n) = &mut self.bytes {
            *n += 1;
            return;
        }
        let mut n = vs.iter().rev().fold(0, |n, v| n << 1 | u64::from(**v));
        self.u64(&mut n);
        #[cfg(test)]
        if let Bytes::Fill(_) = self.bytes {
            n = u64::MAX;
        }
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
            #[cfg(test)]
            Bytes::Fill(n) => v.fill_with(|| {
                *n += 1;
                *n as u8 | 1
            }),
            #[cfg(test)]
            Bytes::Most(n) => *n += v.len(),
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

    /// Of 584 years at most; no longer one is measured or computed.
    pub fn duration(&mut self, v: &mut Duration) {
        let mut n = u64::try_from(v.as_nanos()).unwrap_or(u64::MAX);
        self.u64(&mut n);
        *v = Duration::from_nanos(n);
    }

    pub fn instant(&mut self, v: &mut Instant) {
        #[cfg(test)]
        if let Bytes::Fill(n) = &mut self.bytes {
            *n += 1;
            *v = self.base + Duration::new(*n << 24, *n as u32);
            return;
        }
        #[cfg(test)]
        if let Bytes::Most(n) = &mut self.bytes {
            *n += 3 * Pack::NUMBER + 1;
            return;
        }
        // Compared first: on Windows a time up to a tick of the clock before
        // another one passes for zero after it.
        let mut before = *v < self.base;
        let mut d = match before {
            true => self.base.duration_since(*v),
            false => v.duration_since(self.base),
        };
        let mut n = match i64::try_from(d.as_nanos()) {
            Ok(n) if before => -n,
            Ok(n) => n,
            Err(_) => i64::MIN,
        };
        self.i64(&mut n);
        if n == i64::MIN {
            // Further away than that many nanoseconds, 292 years: an idle
            // timeout may be.
            let (mut secs, mut nanos) = (d.as_secs(), d.subsec_nanos());
            self.flags([&mut before]);
            self.u64(&mut secs);
            self.u32(&mut nanos);
            d = Duration::new(secs, nanos);
        } else {
            (before, d) = (n < 0, Duration::from_nanos(n.unsigned_abs()));
        }
        if self.is_loading() {
            *v = if before { self.base - d } else { self.base + d };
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
        #[cfg(test)]
        if let Bytes::Most(n) = &mut self.bytes {
            *n += Pack::CID;
            return;
        }
        let mut bytes = [0; cid::MAX];
        let mut len = v.len();
        bytes[..len].copy_from_slice(v);
        self.count(&mut len);
        self.raw(&mut bytes[..len]);
        *v = ConnectionId::new(&bytes[..len]).expect("as long as it was");
    }

    pub fn ranges(&mut self, v: &mut RangeSet) {
        #[cfg(test)]
        if let Bytes::Fill(n) = &mut self.bytes {
            for _ in 0..3 {
                *n += 1;
                v.insert(*n << 40..(*n << 40) + *n);
            }
            return;
        }
        let mut len = v.len();
        self.count(&mut len);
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

/// [`Pack::u64`], of more than one byte. Apart, so that the short ones need
/// no registers saved.
#[inline(never)]
fn save_long(out: &mut Vec<u8>, n: u64) {
    let len = (64 - n.leading_zeros()).div_ceil(7);
    if len > 8 {
        out.push(0);
        out.extend_from_slice(&n.to_le_bytes());
        return;
    }
    let end = out.len() + len as usize;
    out.extend_from_slice(&(n << len | 1 << (len - 1)).to_le_bytes());
    out.truncate(end);
}

/// [`Pack::u64`], of `len` bytes.
#[inline(never)]
fn load_long(from: &mut &[u8], len: usize) -> u64 {
    let mut word = [0; 8];
    if len > 8 {
        word.copy_from_slice(&from[1..9]);
        *from = &from[9..];
        return u64::from_le_bytes(word);
    }
    match from.first_chunk::<8>() {
        Some(w) => word = *w,
        // The last ones.
        None => word[..from.len()].copy_from_slice(from),
    }
    *from = &from[len..];
    // What is above the number's own bytes belongs to the next field.
    (u64::from_le_bytes(word) << (64 - 8 * len)) >> (64 - 8 * len) >> len
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `f` writes for `value` and then reads into `blank`, and how many
    /// bytes it took.
    fn through<T>(value: T, blank: T, f: impl Fn(&mut Pack<'_>, &mut T)) -> (T, usize) {
        through_at(Instant::now(), value, blank, f)
    }

    fn through_at<T>(
        base: Instant,
        mut value: T,
        mut blank: T,
        f: impl Fn(&mut Pack<'_>, &mut T),
    ) -> (T, usize) {
        let mut bytes = Vec::new();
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
            ((1 << 56) - 1, 8),
            (1 << 56, 9),
            (1 << 62, 9),
            (u64::MAX, 9),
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
        let century = hour * 24 * 36_525;
        let ns = Duration::from_nanos;
        let after = [
            Duration::ZERO,
            hour,
            ns(i64::MAX as u64),
            ns(1 << 63),
            century * 3,
            century * 1000 + ns(1),
        ];
        let before = [
            ns(1),
            ns(100),
            Duration::from_millis(1),
            ns(i64::MAX as u64),
            ns(1 << 63),
            century * 3,
        ];
        // The clock of Windows does not go back that many years.
        let before = before.iter().filter_map(|&d| now.checked_sub(d));
        let times: Vec<Instant> = after.iter().map(|&d| now + d).chain(before).collect();
        assert!(times.len() == 12 || cfg!(windows) && times.len() >= 9);
        for t in times {
            let far = now + hour * 2;
            assert_eq!(through_at(now, t, far, |p, v| p.instant(v)).0, t);
            let (some, none) = (Some(t), None);
            let pass = |t, blank| through_at(now, t, blank, |p, v| p.option_instant(v)).0;
            assert_eq!(pass(some, none), some);
            assert_eq!(pass(none, some), none);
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
