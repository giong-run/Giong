//! A set of disjoint `u64` ranges: the packet numbers a space has received
//! (what an ACK frame reports) and the stream offsets that have arrived
//! (what reassembly waits on).
//!
//! Kept as a sorted `Vec` of half-open ranges. Both uses add mostly at the
//! top (packets and stream data arrive mostly in order), which is a push or
//! an extension of the last range, with no search. A bound on the number of
//! ranges keeps a peer that sends every other packet number, or every other
//! byte, from growing the set without limit: past it, the lowest ranges are
//! forgotten (for ACKs: RFC 9000, 13.2.3 lets old ranges go once they were
//! acknowledged; for streams the caller refuses data that would need more).

use std::ops::Range;

/// Gives back the room of a burst that is over, of queues, lists and maps:
/// or a quiet connection would stay as large as its busiest moment. Not
/// while an eighth is in use, or where there is little to gain, so that
/// growing again costs less than what filled it did.
macro_rules! shed {
    ($($q:expr),+ $(,)?) => {$(
        let (len, room) = ($q.len(), $q.capacity());
        if room > 16 && len < room / 8 {
            $q.shrink_to(2 * len);
        }
    )+};
}
pub(crate) use shed;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RangeSet {
    /// Sorted, disjoint, not adjacent (touching ranges are merged).
    ranges: Vec<Range<u64>>,
}

impl RangeSet {
    pub const fn new() -> RangeSet {
        RangeSet { ranges: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Number of disjoint ranges.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn min(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.start)
    }

    /// The largest value in the set.
    pub fn max(&self) -> Option<u64> {
        self.ranges.last().map(|r| r.end - 1)
    }

    pub fn contains(&self, v: u64) -> bool {
        self.range_of(v).is_some()
    }

    /// The range that holds `v`.
    pub fn range_of(&self, v: u64) -> Option<Range<u64>> {
        let i = self.ranges.partition_point(|r| r.end <= v);
        self.ranges.get(i).filter(|r| r.start <= v).cloned()
    }

    /// Adds `r`; returns how many of its values were not in the set.
    pub fn insert(&mut self, r: Range<u64>) -> u64 {
        if r.start >= r.end {
            return 0;
        }
        // Fast path: at or after the top.
        if let Some(last) = self.ranges.last_mut() {
            if r.start > last.end {
                self.ranges.push(r.clone());
                return r.end - r.start;
            }
            if r.start >= last.start {
                let added = r.end.saturating_sub(last.end);
                last.end = last.end.max(r.end);
                return added;
            }
        } else {
            self.ranges.push(r.clone());
            return r.end - r.start;
        }
        // General case: the ranges touching or overlapping `r` are
        // [lo, hi); they merge into one.
        let lo = self.ranges.partition_point(|x| x.end < r.start);
        let hi = self.ranges.partition_point(|x| x.start <= r.end);
        if lo == hi {
            self.ranges.insert(lo, r.clone());
            return r.end - r.start;
        }
        let covered: u64 = self.ranges[lo..hi]
            .iter()
            .map(|x| x.end.min(r.end).saturating_sub(x.start.max(r.start)))
            .sum();
        let merged = self.ranges[lo].start.min(r.start)..self.ranges[hi - 1].end.max(r.end);
        self.ranges.splice(lo..hi, std::iter::once(merged));
        (r.end - r.start) - covered
    }

    /// Adds one value; returns whether it was new.
    pub fn insert_one(&mut self, v: u64) -> bool {
        self.insert(v..v.saturating_add(1)) == 1
    }

    /// Removes every value below `v`.
    pub fn remove_below(&mut self, v: u64) {
        let i = self.ranges.partition_point(|r| r.end <= v);
        self.ranges.drain(..i);
        if let Some(first) = self.ranges.first_mut() {
            first.start = first.start.max(v);
        }
        shed!(self.ranges);
    }

    /// Forgets the lowest ranges until at most `max` remain.
    pub fn keep_highest(&mut self, max: usize) {
        if self.ranges.len() > max {
            let cut = self.ranges.len() - max;
            self.ranges.drain(..cut);
        }
    }

    /// The end of the run starting at `from`: every value in `from..end` is
    /// in the set (`from` itself when it is not). For streams: how far data
    /// can be handed to the reader.
    pub fn contiguous_from(&self, from: u64) -> u64 {
        let i = self.ranges.partition_point(|r| r.end <= from);
        match self.ranges.get(i) {
            Some(r) if r.start <= from => r.end,
            _ => from,
        }
    }

    /// The ranges, lowest first.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Range<u64>> + '_ {
        self.ranges.iter().cloned()
    }

    /// The ranges that end after `v`, lowest first.
    pub fn iter_from(&self, v: u64) -> impl Iterator<Item = Range<u64>> + '_ {
        let i = self.ranges.partition_point(|r| r.end <= v);
        self.ranges[i..].iter().cloned()
    }

    /// The ranges as an ACK frame lists them: largest first, inclusive.
    pub fn ack_ranges(&self) -> impl Iterator<Item = std::ops::RangeInclusive<u64>> + '_ {
        self.ranges.iter().rev().map(|r| r.start..=r.end - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain model: every value, one by one.
    fn model(ops: &[Range<u64>]) -> std::collections::BTreeSet<u64> {
        ops.iter().flat_map(|r| r.clone()).collect()
    }

    #[test]
    fn in_order_arrivals_stay_one_range() {
        let mut s = RangeSet::new();
        for pn in 0..1000 {
            assert!(s.insert_one(pn));
        }
        assert_eq!(s.len(), 1);
        assert_eq!((s.min(), s.max()), (Some(0), Some(999)));
        assert!(!s.insert_one(500));
        assert_eq!(s.contiguous_from(0), 1000);
        assert!(s.ack_ranges().eq(std::iter::once(0..=999)));
    }

    #[test]
    fn gaps_merge_when_filled() {
        let mut s = RangeSet::new();
        assert_eq!(s.insert(10..20), 10);
        assert_eq!(s.insert(30..40), 10);
        assert_eq!(s.insert(0..5), 5);
        assert_eq!(s.len(), 3);
        assert_eq!(s.contiguous_from(0), 5);
        assert_eq!(s.contiguous_from(12), 20);
        assert_eq!(s.contiguous_from(25), 25);
        // Fills 5..10 and 20..30, overlapping the rest.
        assert_eq!(s.insert(3..35), 15);
        assert!(s.iter().eq(std::iter::once(0..40)));
        assert!(s.contains(39) && !s.contains(40));
    }

    #[test]
    fn old_ranges_are_dropped() {
        let mut s = RangeSet::new();
        for pn in (0..100).step_by(2) {
            s.insert_one(pn);
        }
        assert_eq!(s.len(), 50);
        s.keep_highest(8);
        assert_eq!(s.len(), 8);
        assert_eq!(s.min(), Some(84));
        s.remove_below(91);
        assert_eq!(s.iter().next(), Some(92..93));
        let mut t = RangeSet::new();
        t.insert(0..10);
        t.remove_below(4);
        assert!(t.iter().eq(std::iter::once(4..10)));
    }

    #[test]
    fn matches_a_plain_model() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..500 {
            let mut s = RangeSet::new();
            let mut ops = Vec::new();
            for _ in 0..30 {
                let a = rnd() % 200;
                let r = a..a + rnd() % 12;
                let before = model(&ops).len() as u64;
                ops.push(r.clone());
                let after = model(&ops).len() as u64;
                assert_eq!(s.insert(r), after - before);
            }
            let m = model(&ops);
            for v in 0..215 {
                assert_eq!(s.contains(v), m.contains(&v), "{v} in {s:?}");
            }
            let w: Vec<_> = s.iter().collect();
            for p in w.windows(2) {
                assert!(p[0].end < p[1].start, "{w:?}");
            }
        }
    }
}
