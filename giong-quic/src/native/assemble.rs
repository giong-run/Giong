//! Reassembly of an ordered byte stream from pieces that arrive at any
//! offset, out of order and overlapping: CRYPTO data for the TLS handshake
//! (RFC 9000, 19.6) and STREAM data (RFC 9000, 2.2).
//!
//! Each byte is stored once: a piece is cut to the parts not received
//! before. Bytes are handed out in order once every byte before them
//! arrived. How far ahead of the reader a peer may send is the caller's
//! limit (flow control for streams, a fixed buffer for CRYPTO), checked
//! here so that a peer cannot make the buffer grow past it.
//!
//! This first version copies each piece out of the receive buffer; handing
//! the reader slices of the receive buffer itself (DESIGN.md, "Encryption
//! in place") comes with the connection's buffer ownership.

use std::collections::BTreeMap;

use super::ranges::RangeSet;

#[derive(Debug, Default)]
pub struct Assembler {
    /// Everything below has been handed to the reader.
    read: u64,
    /// Pieces not yet read, by offset; disjoint.
    pieces: BTreeMap<u64, Vec<u8>>,
    /// Every offset received, read or not.
    received: RangeSet,
    /// Bytes held in `pieces`.
    buffered: usize,
}

/// A piece reaching past the limit the caller set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exceeded;

impl Assembler {
    pub fn new() -> Assembler {
        Assembler::default()
    }

    /// Offset of the next byte the reader gets.
    pub fn read_offset(&self) -> u64 {
        self.read
    }

    /// The highest offset received plus one (0 if nothing came).
    pub fn received_end(&self) -> u64 {
        self.received
            .max()
            .map_or(self.read, |m| (m + 1).max(self.read))
    }

    /// Bytes buffered and not yet read.
    pub fn buffered(&self) -> usize {
        self.buffered
    }

    /// Adds `data` at `offset`. `limit`: the first offset the peer may not
    /// send (the read offset plus the room the caller grants). A piece
    /// ending past it is refused whole, and nothing is stored.
    pub fn insert(&mut self, offset: u64, data: &[u8], limit: u64) -> Result<(), Exceeded> {
        let end = offset.checked_add(data.len() as u64).ok_or(Exceeded)?;
        if end > limit {
            return Err(Exceeded);
        }
        let start = offset.max(self.read);
        if start >= end {
            return Ok(());
        }
        // The parts of start..end not received yet.
        let mut at = start;
        let mut gaps = Vec::new();
        for r in self.received.iter() {
            if r.end <= at {
                continue;
            }
            if r.start >= end {
                break;
            }
            if r.start > at {
                gaps.push(at..r.start);
            }
            at = r.end;
            if at >= end {
                break;
            }
        }
        if at < end {
            gaps.push(at..end);
        }
        for g in gaps {
            let piece = &data[(g.start - offset) as usize..(g.end - offset) as usize];
            self.buffered += piece.len();
            self.pieces.insert(g.start, piece.to_vec());
        }
        self.received.insert(start..end);
        Ok(())
    }

    /// Hands the bytes that are next in order to `f`, piece by piece, and
    /// returns how many.
    pub fn read(&mut self, mut f: impl FnMut(&[u8])) -> usize {
        let mut n = 0;
        while let Some(entry) = self.pieces.first_entry() {
            if *entry.key() != self.read {
                debug_assert!(*entry.key() > self.read);
                break;
            }
            let piece = entry.remove();
            f(&piece);
            self.read += piece.len() as u64;
            self.buffered -= piece.len();
            n += piece.len();
        }
        // Received ranges below the read offset are no longer needed.
        self.received.remove_below(self.read);
        n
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
        assert_eq!(a.insert(990, &[0; 11], 1000), Err(Exceeded));
        assert_eq!(a.buffered(), 0);
        a.insert(990, &[0; 10], 1000).unwrap();
        assert_eq!(a.insert(u64::MAX, &[1], u64::MAX), Err(Exceeded));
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
                if rnd() % 3 == 0 {
                    a.read(|p| out.extend_from_slice(p));
                }
            }
            a.read(|p| out.extend_from_slice(p));
            let expect = covered.iter().take_while(|c| **c).count();
            assert_eq!(out, &msg[..expect]);
        }
    }
}
