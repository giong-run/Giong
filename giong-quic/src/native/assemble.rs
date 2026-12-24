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
//! piece, are at most [`MAX_RANGES`]: a peer that sends tiny pieces with
//! gaps between them and never the first byte (RUSTSEC-2026-0185,
//! RUSTSEC-2026-0341 in quinn-proto) is refused once it passes that,
//! instead of pinning tens of bytes of bookkeeping for every byte of
//! credit. Finding the ranges a piece touches is logarithmic in their
//! number; when ranges join, the bytes of all but the largest are copied
//! into it, so a byte is copied at most a logarithmic number of times
//! however the pieces are ordered.
//!
//! This version copies each piece out of the receive buffer; handing the
//! reader slices of the receive buffer itself (DESIGN.md, "Encryption in
//! place") comes with the connection's buffer ownership.

use std::collections::{BTreeMap, VecDeque};

use super::pack::Pack;

/// The most disjoint ranges received above the read offset. A sender of
/// whole packets has at most one gap per packet lost or reordered while
/// the data is in flight, far below this for any window a stream gets;
/// quinn-proto settled on the same number.
pub const MAX_RANGES: usize = 1024;

#[derive(Debug, Default)]
pub struct Assembler {
    /// Everything below has been handed to the reader.
    read: u64,
    /// The bytes received above `read`, as ranges that are disjoint and do
    /// not touch (touching ranges are joined). This is the highest one,
    /// with its offset, empty if there is none: with nothing lost or
    /// reordered it is the only one, and the map below stays empty, which
    /// saves its 456-byte node per stream.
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
    /// It would leave more than [`MAX_RANGES`] gaps waiting.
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
            last.extend(new(start, end));
            self.buffered += (end - start) as usize;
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
            if self.below.len() >= MAX_RANGES {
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
        // The largest held range takes in the others, so that a byte is
        // only copied into a range at least twice the size of its own.
        let base = (0..parts.len())
            .filter(|&i| matches!(parts[i], Part::Held(_)))
            .max_by_key(|&i| parts[i].len())
            .expect("at least one range touches");
        let after = parts.split_off(base + 1);
        let Some(Part::Held(mut joined)) = parts.pop() else {
            unreachable!("the base is a held range")
        };
        joined.reserve(parts.iter().chain(&after).map(Part::len).sum());
        for part in parts.iter().rev() {
            match part {
                Part::Held(b) => b.iter().rev().for_each(|&x| joined.push_front(x)),
                Part::New(b) => b.iter().rev().for_each(|&x| joined.push_front(x)),
            }
        }
        for part in &after {
            match part {
                Part::Held(b) => joined.extend(b.iter()),
                Part::New(b) => joined.extend(b.iter()),
            }
        }
        self.below.insert(first.min(start), joined);
        Ok(added)
    }

    /// Hands the bytes that are next in order to `f`, piece by piece, and
    /// returns how many.
    pub fn read(&mut self, mut f: impl FnMut(&[u8])) -> usize {
        let bytes = match self.below.first_entry() {
            Some(first) if *first.key() == self.read => first.remove(),
            None if self.last.0 == self.read && !self.last.1.is_empty() => {
                std::mem::take(&mut self.last.1)
            }
            _ => return 0,
        };
        let (a, b) = bytes.as_slices();
        f(a);
        if !b.is_empty() {
            f(b);
        }
        self.read += bytes.len() as u64;
        self.buffered -= bytes.len();
        if self.below.is_empty() {
            // An emptied map keeps its node.
            self.below = BTreeMap::new();
        }
        bytes.len()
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
                if rnd() % 3 == 0 {
                    a.read(|p| out.extend_from_slice(p));
                }
            }
            a.read(|p| out.extend_from_slice(p));
            let expect = covered.iter().take_while(|c| **c).count();
            assert_eq!(out, &msg[..expect]);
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
        assert_eq!(a.below.len(), 0);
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
