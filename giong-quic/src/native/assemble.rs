//! Reassembly of an ordered byte stream from pieces that arrive at any
//! offset, out of order and overlapping: CRYPTO data for the TLS handshake
//! (RFC 9000, 19.6) and STREAM data (RFC 9000, 2.2).
//!
//! The bytes received above the read offset are kept as ranges, each one
//! contiguous run of bytes in a buffer of its own, by offset. Each byte is
//! stored once: a piece is cut to the parts not received before, and
//! pieces that touch a range join it. Bytes are handed out in order once
//! every byte before them arrived.
//!
//! What a peer can make this hold is bounded twice. The bytes never reach
//! past the limit the caller sets (flow control for streams, a fixed
//! buffer for CRYPTO), and only bytes received are stored, never the gaps
//! between them. And the ranges, the only bookkeeping that grows per
//! piece, are at most [`MAX_RANGES`], or one for each [`RANGE_BYTES`]
//! held if that is more: a peer that sends tiny pieces with gaps between
//! them and never the first byte (RUSTSEC-2026-0185, RUSTSEC-2026-0341 in
//! quinn-proto) is refused once it passes that, instead of pinning tens of
//! bytes of bookkeeping for every byte of
//! credit. Finding the ranges a piece touches is logarithmic in their
//! number; when ranges join, the bytes of all but the largest are copied
//! into it, so a byte is copied at most a logarithmic number of times
//! however the pieces are ordered.
//!
//! Each piece is copied out of the receive buffer, once; the reader gets
//! the range it was put into ([`Assembler::read_bytes`]).

use std::collections::{BTreeMap, VecDeque};

use super::pack::Pack;
use bytes::Bytes;

/// The disjoint ranges held above the read offset whatever is in them, as
/// many as quinn-proto takes in all.
pub const MAX_RANGES: usize = 1024;
/// Past [`MAX_RANGES`], a range more needs this many bytes held for each. A
/// range costs about a hundred bytes of bookkeeping, so it stays a fifth
/// of the data. Whole packets are above it, however many were lost: a slow
/// start that ran over a bottleneck with a long queue loses every other
/// packet of a round trip, 1,000 gaps and more from 100 Mbit/s up.
pub const RANGE_BYTES: usize = 512;

/// A range grows to this many bytes; what follows starts the next. So the
/// reader gets much data in pieces of this size, each gone once it is done
/// with it, and no buffer larger than this is copied to grow.
const RANGE_MAX: usize = 64 * 1024;

/// Fewer bytes than this are copied for the reader.
const COPY_BELOW: usize = 4096;

#[derive(Debug, Default)]
pub struct Assembler {
    /// Everything below has been handed to the reader.
    read: u64,
    /// The bytes received above `read`, as disjoint ranges. Two that touch
    /// hold more than [`RANGE_MAX`] together, or they are joined. This is
    /// the highest one, with its offset, empty if there is none: with
    /// nothing lost or reordered, and a reader that keeps up, it is the
    /// only one, and the map below stays empty, which saves its 456-byte
    /// node per stream.
    last: (u64, VecDeque<u8>),
    /// The other ranges, by offset.
    below: BTreeMap<u64, VecDeque<u8>>,
    /// Bytes received and not yet read.
    buffered: usize,
}

/// Why a piece was refused; nothing of it is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// It reaches past the limit the caller set.
    Exceeded,
    /// It would leave too many gaps waiting ([`MAX_RANGES`]).
    Fragmented,
}

/// A part of a range being built: bytes held already, or new ones.
enum Part<'a> {
    Held(VecDeque<u8>),
    New(&'a [u8]),
}

impl Part<'_> {
    fn len(&self) -> usize {
        match self {
            Part::Held(b) => b.len(),
            Part::New(b) => b.len(),
        }
    }

    fn append_to(&self, joined: &mut VecDeque<u8>) {
        let (a, b) = match self {
            Part::Held(b) => b.as_slices(),
            Part::New(b) => (*b, &[][..]),
        };
        joined.extend(a);
        joined.extend(b);
    }
}

/// The parts of one range, in order, put together.
fn one(mut parts: Vec<Part<'_>>) -> VecDeque<u8> {
    // The largest held range takes in the others, so that a byte is only
    // copied into a range at least twice the size of its own.
    let base = (0..parts.len())
        .filter(|&i| matches!(parts[i], Part::Held(_)))
        .max_by_key(|&i| parts[i].len());
    let (before, mut joined, after) = match base {
        Some(base) => {
            let after = parts.split_off(base + 1);
            let Some(Part::Held(held)) = parts.pop() else {
                unreachable!("the base is a held range")
            };
            (parts, held, after)
        }
        None => (Vec::new(), VecDeque::new(), parts),
    };
    joined.reserve(before.iter().chain(&after).map(Part::len).sum());
    for part in before.iter().rev() {
        // Put behind the others and turned round to the front, which copies
        // whole slices; byte by byte at the front took 26,000 instructions
        // for a packet that came late.
        part.append_to(&mut joined);
        joined.rotate_right(part.len());
    }
    for part in &after {
        part.append_to(&mut joined);
    }
    joined
}

impl Assembler {
    pub fn new() -> Assembler {
        Assembler::default()
    }

    /// The assembler of a connection at rest, with nothing buffered.
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Assembler {
            read,
            last: _,
            below: _,
            buffered: _,
        } = self;
        p.u64(read);
    }

    /// Offset of the next byte the reader gets.
    pub fn read_offset(&self) -> u64 {
        self.read
    }

    /// The highest offset received plus one (0 if nothing came).
    pub fn received_end(&self) -> u64 {
        match &self.last {
            (_, b) if b.is_empty() => self.read,
            (s, b) => s + b.len() as u64,
        }
    }

    /// Throws away what is held and counts everything below `to` as read.
    pub fn skip_to(&mut self, to: u64) {
        *self = Assembler {
            read: to.max(self.read),
            ..Assembler::default()
        };
    }

    /// Bytes buffered and not yet read.
    pub fn buffered(&self) -> usize {
        self.buffered
    }

    /// Adds `data` at `offset`. `limit`: the first offset the peer may not
    /// send (the read offset plus the room the caller grants). A piece
    /// ending past it is refused whole, and nothing is stored.
    pub fn insert(&mut self, offset: u64, data: &[u8], limit: u64) -> Result<(), Refused> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Refused::Exceeded)?;
        if end > limit {
            return Err(Refused::Exceeded);
        }
        let start = offset.max(self.read);
        if start >= end {
            return Ok(());
        }
        let new = |from: u64, to: u64| &data[(from - offset) as usize..(to - offset) as usize];
        // In order, the common case: the piece extends the last range, or
        // is the only one.
        let (at, last) = &mut self.last;
        if last.is_empty() {
            *at = start;
        }
        if *at + last.len() as u64 == start {
            let piece = new(start, end);
            if last.len() + piece.len() > RANGE_MAX && !last.is_empty() {
                // Full. More of the same is on its way.
                let next = (start, VecDeque::with_capacity(RANGE_MAX));
                let (at, full) = std::mem::replace(&mut self.last, next);
                self.below.insert(at, full);
            }
            self.last.1.extend(piece);
            self.buffered += piece.len();
            return Ok(());
        }
        // Anything else looks at every range alike.
        let last = std::mem::take(&mut self.last);
        self.below.insert(last.0, last.1);
        let added = self.join(start, end, new);
        self.last = self.below.pop_last().expect("a range was put in above");
        if self.below.is_empty() {
            // An emptied map keeps its node.
            self.below = BTreeMap::new();
        }
        self.buffered += added?;
        Ok(())
    }

    /// What a piece at `offset` brings that is next in order, read at once,
    /// if nothing is held that would have to go with it: then nothing is
    /// copied. `None`: the piece is for [`Assembler::insert`].
    pub fn pass<'a>(&mut self, offset: u64, data: &'a [u8]) -> Option<&'a [u8]> {
        let known = usize::try_from(self.read.checked_sub(offset)?).ok()?;
        if self.buffered > 0 || known >= data.len() {
            return None;
        }
        self.read = offset.checked_add(data.len() as u64)?;
        Some(&data[known..])
    }

    /// Where the highest range that was ever stored began: 0 as long as no
    /// piece but the first was copied in.
    #[cfg(test)]
    pub(crate) fn stored_at(&self) -> u64 {
        self.last.0
    }

    /// Stores what is new of `start..end` with every range in `below`, and
    /// returns how many bytes that is.
    fn join<'a>(
        &mut self,
        start: u64,
        end: u64,
        new: impl Fn(u64, u64) -> &'a [u8],
    ) -> Result<usize, Refused> {
        // The ranges touching or overlapping start..end: those starting at
        // or before `end`, back to the first that ends before `start`.
        let mut first = None;
        for (&s, b) in self.below.range(..=end).rev() {
            if s + (b.len() as u64) < start {
                break;
            }
            first = Some(s);
        }
        let Some(first) = first else {
            if self.below.len() >= MAX_RANGES.max(self.buffered / RANGE_BYTES) {
                return Err(Refused::Fragmented);
            }
            self.below
                .insert(start, new(start, end).iter().copied().collect());
            return Ok((end - start) as usize);
        };
        // The new range, in order: the ranges held, and between and around
        // them the parts of the piece not received before.
        let keys: Vec<u64> = self.below.range(first..=end).map(|(&s, _)| s).collect();
        let mut parts = Vec::with_capacity(2 * keys.len() + 1);
        let mut at = start;
        for s in keys {
            let held = self.below.remove(&s).expect("a key just listed");
            if s > at {
                parts.push(Part::New(new(at, s)));
            }
            at = at.max(s + held.len() as u64);
            parts.push(Part::Held(held));
        }
        if at < end {
            parts.push(Part::New(new(at, end)));
        }
        let added = parts
            .iter()
            .filter(|p| matches!(p, Part::New(_)))
            .map(Part::len)
            .sum::<usize>();
        // As many of them in one range as may go in one.
        let mut at = first.min(start);
        let mut run = Vec::with_capacity(parts.len());
        let mut len = 0;
        for part in parts {
            if len > 0 && len + part.len() > RANGE_MAX {
                self.below.insert(at, one(std::mem::take(&mut run)));
                at += len as u64;
                len = 0;
            }
            len += part.len();
            run.push(part);
        }
        self.below.insert(at, one(run));
        Ok(added)
    }

    /// Hands the bytes that are next in order to `f`, piece by piece, and
    /// returns how many.
    pub fn read(&mut self, mut f: impl FnMut(&[u8])) -> usize {
        let mut n = 0;
        while let Some(bytes) = self.next() {
            let (a, b) = bytes.as_slices();
            f(a);
            if !b.is_empty() {
                f(b);
            }
            n += bytes.len();
        }
        n
    }

    /// The next piece of the bytes that are next in order, a whole range.
    /// Many bytes are handed over in the buffer they were put together in;
    /// a few are copied into one of their size.
    pub fn read_bytes(&mut self) -> Option<Bytes> {
        let bytes = self.next()?;
        // A single piece is in a buffer of its size already.
        if bytes.len() < COPY_BELOW && bytes.capacity() > bytes.len() {
            let (a, b) = bytes.as_slices();
            if b.is_empty() {
                return Some(Bytes::copy_from_slice(a));
            }
        }
        Some(Bytes::from(Vec::from(bytes)))
    }

    /// Takes the range that is next in order.
    fn next(&mut self) -> Option<VecDeque<u8>> {
        let bytes = match self.below.first_entry() {
            Some(first) if *first.key() == self.read => first.remove(),
            None if self.last.0 == self.read && !self.last.1.is_empty() => {
                let bytes = std::mem::take(&mut self.last.1);
                self.read += bytes.len() as u64;
                self.buffered -= bytes.len();
                return Some(bytes);
            }
            _ => return None,
        };
        self.read += bytes.len() as u64;
        self.buffered -= bytes.len();
        if self.below.is_empty() {
            // An emptied map keeps its node.
            self.below = BTreeMap::new();
        }
        Some(bytes)
    }

    /// Reads everything next in order into one buffer.
    pub fn read_vec(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        self.read(|p| out.extend_from_slice(p));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piece_that_is_next_passes_when_nothing_is_held() {
        let mut a = Assembler::new();
        assert_eq!(a.pass(0, b"abc"), Some(&b"abc"[..]));
        assert_eq!(a.pass(1, b"bcde"), Some(&b"de"[..]), "only what is new");
        assert_eq!((a.read_offset(), a.received_end()), (5, 5));
        for (at, old) in [(0, &b"abcde"[..]), (2, b"c"), (5, b"")] {
            assert_eq!(a.pass(at, old), None);
        }
        assert_eq!(a.pass(6, b"g"), None, "a gap before it");
        a.insert(6, b"g", 100).unwrap();
        assert_eq!(a.pass(5, b"f"), None, "it goes with what is held");
        a.insert(5, b"f", 100).unwrap();
        assert_eq!(a.read_vec(), b"fg");
        assert_eq!(a.pass(7, b"h"), Some(&b"h"[..]));
    }

    #[test]
    fn pieces_in_any_order_come_out_in_order() {
        let mut a = Assembler::new();
        let msg: Vec<u8> = (0..100u8).collect();
        a.insert(50, &msg[50..70], 1000).unwrap();
        a.insert(10, &msg[10..30], 1000).unwrap();
        assert_eq!(a.read_vec(), b"");
        a.insert(0, &msg[0..12], 1000).unwrap();
        assert_eq!(a.read_vec(), &msg[0..30]);
        // Overlaps on both sides store only what is new.
        a.insert(25, &msg[25..60], 1000).unwrap();
        assert_eq!(a.buffered(), 40);
        a.insert(60, &msg[60..100], 1000).unwrap();
        assert_eq!(a.read_vec(), &msg[30..100]);
        assert_eq!(
            (a.read_offset(), a.received_end(), a.buffered()),
            (100, 100, 0)
        );
        // Old data again is ignored.
        a.insert(0, &msg[..50], 1000).unwrap();
        assert_eq!(a.buffered(), 0);
    }

    #[test]
    fn the_limit_bounds_the_buffer() {
        let mut a = Assembler::new();
        assert_eq!(a.insert(990, &[0; 11], 1000), Err(Refused::Exceeded));
        assert_eq!(a.buffered(), 0);
        a.insert(990, &[0; 10], 1000).unwrap();
        assert_eq!(a.insert(u64::MAX, &[1], u64::MAX), Err(Refused::Exceeded));
    }

    #[test]
    fn matches_a_plain_model() {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let msg: Vec<u8> = (0..4096u32).map(|i| (i * 7 + i / 255) as u8).collect();
        for _ in 0..200 {
            let mut a = Assembler::new();
            let mut out = Vec::new();
            let mut covered = vec![false; msg.len()];
            for _ in 0..200 {
                let s = (rnd() % msg.len() as u64) as usize;
                let e = (s + (rnd() % 300) as usize).min(msg.len());
                a.insert(s as u64, &msg[s..e], u64::MAX).unwrap();
                covered[s..e].iter_mut().for_each(|c| *c = true);
                let end = covered.iter().rposition(|c| *c).map_or(0, |i| i + 1);
                assert_eq!(a.received_end(), end as u64);
                let read = a.read_offset() as usize;
                let waiting = covered[read..].iter().filter(|c| **c).count();
                assert_eq!(a.buffered(), waiting);
                match rnd() % 6 {
                    0 => _ = a.read(|p| out.extend_from_slice(p)),
                    1 => out.extend(a.read_bytes().iter().flatten()),
                    _ => {}
                }
            }
            a.read(|p| out.extend_from_slice(p));
            let expect = covered.iter().take_while(|c| **c).count();
            assert_eq!(out, &msg[..expect]);
        }
    }

    /// As above, with more data than one range holds, in larger pieces.
    #[test]
    fn long_runs_are_kept_in_ranges_of_bounded_size() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let msg: Vec<u8> = (0..1u32 << 20).map(|i| (i * 7 + i / 255) as u8).collect();
        for in_order in [true, false] {
            let mut a = Assembler::new();
            let mut pieces: Vec<usize> = (0..msg.len()).step_by(1200).collect();
            if !in_order {
                for i in (1..pieces.len()).rev() {
                    pieces.swap(i, (rnd() % (i as u64 + 1)) as usize);
                }
            }
            for (k, &s) in pieces.iter().enumerate() {
                let e = (s + 1200 + (rnd() % 300) as usize).min(msg.len());
                a.insert(s as u64, &msg[s..e], u64::MAX).unwrap();
                if k % 64 == 0 {
                    let mut last: Option<(u64, usize)> = None;
                    let ends = [(a.last.0, a.last.1.len())];
                    let below = a.below.iter().map(|(&s, b)| (s, b.len()));
                    for (s, n) in below.chain(ends) {
                        assert!(n <= RANGE_MAX);
                        if let Some((before, m)) = last {
                            let end = before + m as u64;
                            assert!(end < s || (end == s && m + n > RANGE_MAX));
                        }
                        last = Some((s, n));
                    }
                }
            }
            assert_eq!(a.buffered(), msg.len());
            assert!(a.below.len() < 2 * msg.len() / RANGE_MAX + 1);
            let mut out = Vec::new();
            while let Some(b) = a.read_bytes() {
                assert!(b.len() <= RANGE_MAX);
                out.extend_from_slice(&b);
            }
            assert_eq!(out, msg);
        }
    }

    #[test]
    fn gaps_past_the_cap_are_refused() {
        let mut a = Assembler::new();
        for i in 0..MAX_RANGES as u64 {
            a.insert(1 + 2 * i, &[7], u64::MAX).unwrap();
        }
        let next = 1 + 2 * MAX_RANGES as u64;
        assert_eq!(a.insert(next, &[7], u64::MAX), Err(Refused::Fragmented));
        // Filling or extending a range is still taken.
        a.insert(next - 1, &[7], u64::MAX).unwrap();
        a.insert(2, &[7], u64::MAX).unwrap();
        a.insert(0, &[7], u64::MAX).unwrap();
        assert_eq!(a.read_vec(), [7; 4]);
        assert_eq!(a.read_offset(), 4);
    }

    /// Whole packets with one lost between each two: as many gaps as the
    /// window has room for, since the data outweighs the bookkeeping.
    #[test]
    fn whole_packets_may_leave_any_number_of_gaps() {
        let mut a = Assembler::new();
        let n = 4 * MAX_RANGES as u64;
        for i in 0..n {
            a.insert((2 * i + 1) * 1200, &[i as u8; 1200], u64::MAX)
                .unwrap();
        }
        for i in 0..n {
            a.insert(2 * i * 1200, &[i as u8; 1200], u64::MAX).unwrap();
        }
        assert_eq!(a.read_vec().len() as u64, 2 * n * 1200);
        // Once small pieces, each a gap, outnumber what is held, no more.
        for i in 0..MAX_RANGES as u64 {
            a.insert(2 * (n + 1) * 1200 + 2 * i, &[0], u64::MAX)
                .unwrap();
        }
        assert_eq!(
            a.insert(4 * n * 1200, &[0], u64::MAX),
            Err(Refused::Fragmented)
        );
    }

    #[test]
    fn gaps_take_no_room() {
        let mut a = Assembler::new();
        a.insert(1_000_000, &[1], u64::MAX).unwrap();
        let held = a.last.1.capacity();
        assert!(held < 64, "{held} bytes held for one");
        assert_eq!(a.received_end(), 1_000_001);
    }

    #[test]
    fn joining_copies_the_smaller_side() {
        // A large range, then single bytes added below it one by one: each
        // goes in front of the large one instead of copying it.
        let mut a = Assembler::new();
        let n = 200_000u64;
        a.insert(n, &vec![9; n as usize], u64::MAX).unwrap();
        for i in (0..n).rev() {
            a.insert(i, &[i as u8], u64::MAX).unwrap();
        }
        assert!(a.below.len() <= n as usize / RANGE_MAX + 1);
        let out = a.read_vec();
        assert_eq!(out.len(), 2 * n as usize);
        assert!(out[..n as usize]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == i as u8));
    }

    #[test]
    fn pieces_in_reverse_order_cost_no_scan() {
        // Each piece lands below every range so far.
        let mut a = Assembler::new();
        for i in (0..MAX_RANGES as u64).rev() {
            a.insert(1 + 2 * i, &[i as u8], u64::MAX).unwrap();
        }
        for i in 0..MAX_RANGES as u64 {
            a.insert(2 * i, &[0], u64::MAX).unwrap();
        }
        let out = a.read_vec();
        assert_eq!(out.len(), 2 * MAX_RANGES);
        assert!(out
            .iter()
            .skip(1)
            .step_by(2)
            .enumerate()
            .all(|(i, &b)| b == i as u8));
    }
}
