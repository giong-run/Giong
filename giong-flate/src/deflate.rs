//! Raw deflate compression (RFC 1951).
//!
//! Matches are found with hash chains over a 32 KiB window, as in zlib:
//! greedy parsing for levels 1 to 3, lazy parsing (a match is kept only
//! if the next position does not start a longer one) for 4 to 9, with
//! longer chains and longer "good enough" matches as the level goes up.
//! Each block is written with its own Huffman codes, the fixed codes or
//! stored, whichever is smallest.

use crate::inflate::{CL_ORDER, DIST_BASE, DIST_EXTRA, LEN_BASE, LEN_EXTRA, WINDOW};

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
/// Bytes past a position that must be in the buffer before it is
/// encoded, unless the input has ended: a whole match and the next hash.
const LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
const HASH_BITS: u32 = 15;
/// No position (the chains store position + 1).
const NIL: u32 = 0;
/// The input buffer's size: the window, and three windows of new input
/// between two slides.
const BUF: usize = 4 * WINDOW + LOOKAHEAD;
/// Symbols per block at most.
const BLOCK_SYMBOLS: usize = 1 << 14;

/// What a level does.
#[derive(Clone, Copy)]
struct Params {
    /// A match this long makes the next search shorter (by 4x).
    good: usize,
    /// Lazy parsing: look for a longer match only after one shorter than
    /// this. Greedy parsing: insert the positions inside matches up to
    /// this long.
    lazy: usize,
    /// A match this long ends the search.
    nice: usize,
    /// Candidates looked at, at most.
    chain: usize,
    greedy: bool,
    /// Level 1: no chains, a table of two recent positions per hash of
    /// four bytes; matches of four bytes and more.
    buckets: bool,
}

const LEVELS: [Params; 10] = [
    Params {
        good: 0,
        lazy: 0,
        nice: 0,
        chain: 0,
        greedy: true,
        buckets: false,
    },
    Params {
        good: 4,
        lazy: 4,
        nice: 8,
        chain: 4,
        greedy: true,
        buckets: true,
    },
    Params {
        good: 4,
        lazy: 5,
        nice: 16,
        chain: 8,
        greedy: true,
        buckets: false,
    },
    Params {
        good: 4,
        lazy: 258,
        nice: 64,
        chain: 32,
        greedy: true,
        buckets: false,
    },
    Params {
        good: 4,
        lazy: 16,
        nice: 258,
        chain: 24,
        greedy: false,
        buckets: false,
    },
    Params {
        good: 8,
        lazy: 16,
        nice: 32,
        chain: 32,
        greedy: false,
        buckets: false,
    },
    Params {
        good: 8,
        lazy: 32,
        nice: 258,
        chain: 128,
        greedy: false,
        buckets: false,
    },
    Params {
        good: 8,
        lazy: 32,
        nice: 258,
        chain: 256,
        greedy: false,
        buckets: false,
    },
    Params {
        good: 32,
        lazy: 128,
        nice: 258,
        chain: 256,
        greedy: false,
        buckets: false,
    },
    Params {
        good: 32,
        lazy: 128,
        nice: 258,
        chain: 512,
        greedy: false,
        buckets: false,
    },
];

/// The length symbol (0 for 257) of each match length minus 3.
const LEN_SYM: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut sym = 0;
    while sym < 29 {
        let base = LEN_BASE[sym] as usize - 3;
        let n = 1 << LEN_EXTRA[sym];
        let mut i = 0;
        while i < n && base + i < 256 {
            t[base + i] = sym as u8;
            i += 1;
        }
        sym += 1;
    }
    // 258 has its own symbol (285), not 284 with all extra bits set.
    t[255] = 28;
    t
};

/// The distance symbol of `dist - 1`.
#[inline(always)]
fn dist_sym(d: usize) -> usize {
    if d < 256 {
        DIST_SYM_LO[d] as usize
    } else {
        DIST_SYM_HI[d >> 7] as usize
    }
}

const DIST_SYM_LO: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut sym = 0;
    while sym < 30 {
        let base = DIST_BASE[sym] as usize - 1;
        let n = 1usize << DIST_EXTRA[sym];
        let mut i = 0;
        while i < n && base + i < 256 {
            t[base + i] = sym as u8;
            i += 1;
        }
        sym += 1;
    }
    t
};

const DIST_SYM_HI: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut sym = 0;
    while sym < 30 {
        let base = DIST_BASE[sym] as usize - 1;
        let n = 1usize << DIST_EXTRA[sym];
        if base >= 256 {
            let mut i = 0;
            while i < n {
                t[(base + i) >> 7] = sym as u8;
                i += 128;
            }
        }
        sym += 1;
    }
    t
};

/// A raw deflate compressor that takes its input in pieces.
///
/// ```
/// let mut c = giong_flate::Deflate::new(6);
/// let mut out = Vec::new();
/// c.compress(b"hello ", false, &mut out);
/// c.compress(b"hello hello", true, &mut out);
/// assert_eq!(giong_flate::inflate(&out, 100).unwrap(), b"hello hello hello");
/// ```
pub struct Deflate {
    level: u8,
    p: Params,
    /// The farthest back a match may reach: `WINDOW` unless the stream
    /// was made for a smaller window.
    window: usize,
    /// Input: up to `BUF` bytes; `pos` is the next to encode, the
    /// `WINDOW` bytes before it are history.
    buf: Vec<u8>,
    pos: usize,
    /// Where the current block's bytes start in `buf`, and how many its
    /// symbols cover so far.
    block_start: usize,
    block_bytes: usize,
    head: Box<[u32; 1 << HASH_BITS]>,
    prev: Box<[u32; WINDOW]>,
    /// Positions in `buf` up to here are in the hash chains.
    hashed: usize,
    /// The block's symbols so far: `syms[..nsyms]`.
    syms: Box<[u32; BLOCK_SYMBOLS]>,
    nsyms: usize,
    /// Where a block's codes are written before they go to the output.
    scratch: Box<[u8]>,
    lit_freq: [u32; 286],
    dist_freq: [u32; 30],
    /// Lazy parsing: the match found at `pos - 1`, and whether the byte
    /// at `pos - 1` waits to be written.
    prev_len: usize,
    prev_dist: usize,
    pending: bool,
    bits: u64,
    nbits: u32,
    done: bool,
}

impl std::fmt::Debug for Deflate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deflate")
            .field("level", &self.level)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl Deflate {
    /// A compressor at `level`: 0 stores, 1 is the fastest, 9 the
    /// smallest; above 9 is 9.
    pub fn new(level: u8) -> Self {
        let level = level.min(9);
        Self {
            level,
            p: LEVELS[usize::from(level)],
            window: WINDOW,
            buf: Vec::new(),
            pos: 0,
            block_start: 0,
            block_bytes: 0,
            head: vec![NIL; 1 << HASH_BITS]
                .into_boxed_slice()
                .try_into()
                .expect("the table's size"),
            prev: vec![NIL; WINDOW]
                .into_boxed_slice()
                .try_into()
                .expect("the window's size"),
            hashed: 0,
            syms: vec![0; BLOCK_SYMBOLS]
                .into_boxed_slice()
                .try_into()
                .expect("the block's size"),
            nsyms: 0,
            scratch: vec![0; BLOCK_SYMBOLS * 6 + 16].into_boxed_slice(),
            lit_freq: [0; 286],
            dist_freq: [0; 30],
            prev_len: 0,
            prev_dist: 0,
            pending: false,
            bits: 0,
            nbits: 0,
            done: false,
        }
    }

    /// A compressor at `level` whose matches reach back at most
    /// `1 << window_bits` bytes, for a peer that keeps a smaller window
    /// (WebSocket's `server_max_window_bits`, zlib's `windowBits`).
    /// `window_bits` is clamped to 8..=15; 15 is the same as
    /// [`Deflate::new`].
    ///
    /// ```
    /// let mut c = giong_flate::Deflate::with_window(6, 9);
    /// let mut out = Vec::new();
    /// let data = b"abc".repeat(1000);
    /// c.compress(&data, true, &mut out);
    /// assert_eq!(giong_flate::inflate(&out, 3000).unwrap(), data);
    /// ```
    pub fn with_window(level: u8, window_bits: u8) -> Self {
        let mut d = Self::new(level);
        d.window = 1 << window_bits.clamp(8, 15);
        d
    }

    /// Back to the start of a new stream at the same level and window,
    /// keeping the memory.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.pos = 0;
        self.block_start = 0;
        self.block_bytes = 0;
        self.head.fill(NIL);
        self.hashed = 0;
        self.nsyms = 0;
        self.lit_freq = [0; 286];
        self.dist_freq = [0; 30];
        self.prev_len = 0;
        self.pending = false;
        self.bits = 0;
        self.nbits = 0;
        self.done = false;
    }

    /// The level.
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Compresses `input`, appending what is ready to `out`. With `last`,
    /// the stream ends: the rest is written and the compressor must be
    /// [`reset`](Self::reset) before another stream.
    pub fn compress(&mut self, mut input: &[u8], last: bool, out: &mut Vec<u8>) {
        assert!(
            !self.done,
            "Deflate::compress after the last piece: reset it first"
        );
        loop {
            if self.buf.len() >= BUF {
                self.slide(out);
            }
            let room = BUF - self.buf.len();
            let n = room.min(input.len());
            self.buf.extend_from_slice(&input[..n]);
            input = &input[n..];
            let end = last && input.is_empty();
            self.encode(end, out);
            if input.is_empty() {
                break;
            }
        }
        if last {
            self.finish(out);
        }
    }

    /// Encodes all the input given so far and ends it with an empty stored
    /// block (zlib's `Z_SYNC_FLUSH`): the output then ends on a byte
    /// boundary with `00 00 FF FF`, and a decoder given it produces every
    /// byte compressed so far. The stream goes on, and later input may
    /// still refer back to earlier input.
    ///
    /// permessage-deflate (WebSocket compression, RFC 7692) ends each
    /// message this way and leaves the last four bytes off.
    ///
    /// ```
    /// let mut c = giong_flate::Deflate::new(6);
    /// let mut out = Vec::new();
    /// c.compress(b"hello hello", false, &mut out);
    /// c.flush(&mut out);
    /// assert!(out.ends_with(&[0, 0, 0xff, 0xff]));
    /// let mut d = giong_flate::Inflate::new();
    /// let mut text = [0u8; 64];
    /// let step = d.decompress(&out, &mut text).unwrap();
    /// assert_eq!(&text[..step.written], b"hello hello");
    /// ```
    pub fn flush(&mut self, out: &mut Vec<u8>) {
        assert!(
            !self.done,
            "Deflate::flush after the last piece: reset it first"
        );
        loop {
            self.encode(true, out);
            if self.pending {
                // The lazy parser holds the symbol at `pos - 1` back.
                if self.prev_len >= MIN_MATCH {
                    let (plen, pdist) = (self.prev_len, self.prev_dist);
                    self.matched(plen, pdist, out);
                    let next = self.pos - 1 + plen;
                    self.insert_upto(next);
                    self.pos = next;
                } else {
                    let b = self.buf[self.pos - 1];
                    self.literal(b, out);
                }
                self.pending = false;
                self.prev_len = 0;
            }
            if self.pos >= self.buf.len() {
                break;
            }
        }
        self.flush_block(false, out);
        let end = self.buf.len();
        self.stored(end, end, false, out);
    }

    /// Drops the bytes before the window from the buffer, ending the
    /// block so that it can still be stored.
    fn slide(&mut self, out: &mut Vec<u8>) {
        self.flush_block(false, out);
        debug_assert!(self.pos >= WINDOW && self.block_start + 1 >= self.pos);
        // Whole windows, so that a position keeps its slot in `prev`.
        let shift = (self.pos - WINDOW) / WINDOW * WINDOW;
        self.buf.drain(..shift);
        self.pos -= shift;
        self.block_start -= shift;
        self.hashed = self.hashed.saturating_sub(shift);
        let s = shift as u32;
        for h in self.head.iter_mut() {
            *h = h.saturating_sub(s);
        }
        if !self.p.buckets {
            for h in self.prev.iter_mut() {
                *h = h.saturating_sub(s);
            }
        }
    }

    #[inline(always)]
    fn hash(&self, at: usize) -> usize {
        let b = &self.buf[at..at + 3];
        let v = u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16;
        (v.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
    }

    /// Adds `at` to its hash chain: the previous position with that hash.
    #[inline(always)]
    fn insert(&mut self, at: usize) -> u32 {
        let h = self.hash(at);
        let before = self.head[h];
        self.prev[at % WINDOW] = before;
        self.head[h] = at as u32 + 1;
        before
    }

    /// Hashes the positions up to `to` not hashed yet (those inside
    /// matches).
    fn insert_upto(&mut self, to: usize) {
        let last = self.buf.len().saturating_sub(MIN_MATCH - 1);
        let to = to.min(last);
        while self.hashed < to {
            self.insert(self.hashed);
            self.hashed += 1;
        }
    }

    /// The longest match for `at` (in the buffer up to `end`) longer than
    /// `better`, starting the search at candidate `first`.
    #[inline(always)]
    fn longest(&self, at: usize, end: usize, mut cand: u32, better: usize) -> (usize, usize) {
        let max = MAX_MATCH.min(end - at);
        let mut best = better;
        let mut best_dist = 0;
        if best >= max {
            return (0, 0);
        }
        let mut chain = if better >= self.p.good {
            self.p.chain >> 2
        } else {
            self.p.chain
        };
        let nice = self.p.nice.min(max);
        let low = at.saturating_sub(self.window);
        let buf = &self.buf[..end];
        while cand != NIL && chain > 0 {
            let c = cand as usize - 1;
            if c < low {
                break;
            }
            chain -= 1;
            if buf[c + best] == buf[at + best] && buf[c] == buf[at] {
                let len = match_len(buf, c, at, max);
                if len > best {
                    best = len;
                    best_dist = at - c;
                    if len >= nice {
                        break;
                    }
                }
            }
            cand = self.prev[c % WINDOW];
        }
        if best_dist == 0 {
            (0, 0)
        } else {
            (best, best_dist)
        }
    }

    #[inline(always)]
    fn literal(&mut self, b: u8, out: &mut Vec<u8>) {
        self.syms[self.nsyms] = u32::from(b);
        self.nsyms += 1;
        self.lit_freq[usize::from(b)] += 1;
        self.block_bytes += 1;
        if self.nsyms == BLOCK_SYMBOLS {
            self.flush_block(false, out);
        }
    }

    #[inline(always)]
    fn matched(&mut self, len: usize, dist: usize, out: &mut Vec<u8>) {
        self.syms[self.nsyms] = 1 << 31 | ((dist - 1) as u32) << 8 | (len - MIN_MATCH) as u32;
        self.nsyms += 1;
        self.lit_freq[257 + usize::from(LEN_SYM[len - MIN_MATCH])] += 1;
        self.dist_freq[dist_sym(dist - 1)] += 1;
        self.block_bytes += len;
        if self.nsyms == BLOCK_SYMBOLS {
            self.flush_block(false, out);
        }
    }

    /// Encodes positions while enough input follows them (all of it with
    /// `end`).
    fn encode(&mut self, end: bool, out: &mut Vec<u8>) {
        let len = self.buf.len();
        let stop = if end {
            len
        } else {
            len.saturating_sub(LOOKAHEAD)
        };
        if self.level == 0 {
            // Stored: the block ends when the buffer slides or the
            // stream ends.
            self.pos = self.pos.max(stop);
            self.hashed = self.pos;
            self.block_bytes = self.pos - self.block_start;
            return;
        }
        if self.p.buckets {
            self.encode_buckets(stop, len, out);
        } else if self.p.greedy {
            self.encode_greedy(stop, len, out);
        } else {
            self.encode_lazy(stop, len, out);
        }
    }

    fn encode_greedy(&mut self, stop: usize, len: usize, out: &mut Vec<u8>) {
        while self.pos < stop {
            let at = self.pos;
            if at + MIN_MATCH > len {
                self.literal(self.buf[at], out);
                self.pos += 1;
                continue;
            }
            self.insert_upto(at);
            let cand = self.insert(at);
            self.hashed = at + 1;
            let (mlen, dist) = self.longest(at, len, cand, MIN_MATCH - 1);
            if mlen >= MIN_MATCH {
                self.matched(mlen, dist, out);
                self.pos += mlen;
                if mlen <= self.p.lazy {
                    self.insert_upto(self.pos);
                } else {
                    // A long match: its positions are not worth hashing.
                    self.hashed = self.pos;
                }
            } else {
                self.literal(self.buf[at], out);
                self.pos += 1;
            }
        }
    }

    fn encode_buckets(&mut self, stop: usize, len: usize, out: &mut Vec<u8>) {
        let mut at = self.pos;
        let window = self.window;
        while at < stop {
            let from = at;
            let buf = &self.buf[..len];
            let head = &mut *self.head;
            let syms = &mut *self.syms;
            let lit_freq = &mut self.lit_freq;
            let dist_freq = &mut self.dist_freq;
            let mut n = self.nsyms;
            while n < BLOCK_SYMBOLS && at < stop {
                let Some(four) = buf.get(at..at + 4) else {
                    syms[n] = u32::from(buf[at]);
                    n += 1;
                    lit_freq[usize::from(buf[at])] += 1;
                    at += 1;
                    continue;
                };
                let cur = u32::from_le_bytes(four.try_into().expect("4 bytes"));
                let h = bucket(cur);
                let (c0, c1) = (head[h], head[h + 1]);
                head[h + 1] = c0;
                head[h] = at as u32 + 1;
                let max = MAX_MATCH.min(len - at);
                // Positions are stored plus one, 0 for none.
                let (mut best, mut dist) = (0, 0);
                let d0 = (at + 1).wrapping_sub(c0 as usize);
                if c0 != NIL && d0 <= window && load32(buf, at - d0) == cur {
                    best = 4 + match_len(buf, at - d0 + 4, at + 4, max - 4);
                    dist = d0;
                }
                let d1 = (at + 1).wrapping_sub(c1 as usize);
                if best < max && c1 != NIL && d1 <= window && load32(buf, at - d1) == cur {
                    let l = 4 + match_len(buf, at - d1 + 4, at + 4, max - 4);
                    if l > best {
                        best = l;
                        dist = d1;
                    }
                }
                if best >= 4 {
                    syms[n] = 1 << 31 | ((dist - 1) as u32) << 8 | (best - MIN_MATCH) as u32;
                    lit_freq[257 + usize::from(LEN_SYM[best - MIN_MATCH])] += 1;
                    dist_freq[dist_sym(dist - 1)] += 1;
                    at += best;
                } else {
                    syms[n] = cur & 0xff;
                    lit_freq[(cur & 0xff) as usize] += 1;
                    at += 1;
                }
                n += 1;
            }
            self.nsyms = n;
            self.block_bytes += at - from;
            if n == BLOCK_SYMBOLS {
                self.flush_block(false, out);
            }
        }
        self.pos = at;
        self.hashed = at;
    }

    fn encode_lazy(&mut self, stop: usize, len: usize, out: &mut Vec<u8>) {
        while self.pos < stop {
            let at = self.pos;
            let (mut mlen, mut dist) = (0, 0);
            if at + MIN_MATCH <= len {
                self.insert_upto(at);
                let cand = self.insert(at);
                self.hashed = at + 1;
                if self.prev_len < self.p.lazy {
                    let better = self.prev_len.max(MIN_MATCH - 1);
                    (mlen, dist) = self.longest(at, len, cand, better);
                    // A 3-byte match far back costs more than 3 literals.
                    if mlen == MIN_MATCH && dist > 4096 {
                        mlen = 0;
                    }
                }
            }
            if self.prev_len >= MIN_MATCH && mlen <= self.prev_len {
                // The match at `at - 1` stands.
                let (plen, pdist) = (self.prev_len, self.prev_dist);
                self.matched(plen, pdist, out);
                let next = at - 1 + plen;
                self.insert_upto(next);
                self.pos = next;
                self.prev_len = 0;
                self.pending = false;
                continue;
            }
            if self.pending {
                self.literal(self.buf[at - 1], out);
            }
            if mlen >= MIN_MATCH {
                self.prev_len = mlen;
                self.prev_dist = dist;
                self.pending = true;
            } else {
                self.prev_len = 0;
                self.pending = true;
            }
            self.pos += 1;
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        if self.pending {
            if self.prev_len >= MIN_MATCH {
                let (plen, pdist) = (self.prev_len, self.prev_dist);
                self.matched(plen, pdist, out);
            } else {
                let b = self.buf[self.pos - 1];
                self.literal(b, out);
            }
            self.pending = false;
            self.prev_len = 0;
        }
        self.flush_block(true, out);
        if self.nbits > 0 {
            self.put(0, (8 - self.nbits % 8) % 8, out);
            while self.nbits > 0 {
                out.push(self.bits as u8);
                self.bits >>= 8;
                self.nbits = self.nbits.saturating_sub(8);
            }
        }
        self.done = true;
    }

    #[inline(always)]
    fn put(&mut self, v: u32, n: u32, out: &mut Vec<u8>) {
        self.bits |= u64::from(v) << self.nbits;
        self.nbits += n;
        if self.nbits >= 32 {
            out.extend_from_slice(&(self.bits as u32).to_le_bytes());
            self.bits >>= 32;
            self.nbits -= 32;
        }
    }

    /// Writes the symbols since the last block, and with `last` the end
    /// of the stream, as the smallest of the three block types.
    fn flush_block(&mut self, last: bool, out: &mut Vec<u8>) {
        let end = self.block_start + self.block_bytes;
        let raw_len = self.block_bytes;
        if self.nsyms == 0 && raw_len == 0 && !last {
            return;
        }
        if self.level == 0 {
            self.stored(self.block_start, end, last, out);
            self.block_start = end;
            self.block_bytes = 0;
            return;
        }
        self.lit_freq[256] = 1;
        let mut lit_len = [0u8; 286];
        let mut dist_len = [0u8; 30];
        lengths(&self.lit_freq, 15, &mut lit_len);
        lengths(&self.dist_freq, 15, &mut dist_len);
        let header = DynamicHeader::new(&lit_len, &dist_len);
        debug_assert!(
            kraft_ok(&lit_len, 15) && kraft_ok(&dist_len, 15) && kraft_ok(&header.cl_len, 7)
        );

        let mut extra_bits = 0u64;
        for (i, &f) in self.lit_freq[257..].iter().enumerate() {
            extra_bits += u64::from(f) * u64::from(LEN_EXTRA[i]);
        }
        for (i, &f) in self.dist_freq.iter().enumerate() {
            extra_bits += u64::from(f) * u64::from(DIST_EXTRA[i]);
        }
        let cost = |lit: &[u8], dist: &[u8]| -> u64 {
            let l: u64 = self
                .lit_freq
                .iter()
                .zip(lit)
                .map(|(&f, &l)| u64::from(f) * u64::from(l))
                .sum();
            let d: u64 = self
                .dist_freq
                .iter()
                .zip(dist)
                .map(|(&f, &l)| u64::from(f) * u64::from(l))
                .sum();
            l + d + extra_bits
        };
        let fixed_lit = fixed_lit_lengths();
        let dynamic = 3 + header.bits + cost(&lit_len, &dist_len);
        let fixed = 3 + cost(&fixed_lit, &[5; 30]);
        // Stored: the header bits, padding to a byte, 4 bytes of length
        // per 65 535 bytes.
        let pieces = raw_len.div_ceil(65535).max(1) as u64;
        let stored = 3 + 7 + pieces * 32 + raw_len as u64 * 8 + (pieces - 1) * 10;
        if stored < dynamic.min(fixed) {
            self.stored(self.block_start, end, last, out);
        } else if fixed <= dynamic {
            self.put(u32::from(last) | 1 << 1, 3, out);
            let lit = codes(&fixed_lit);
            let dist = codes(&[5; 30]);
            self.symbols(&fixed_lit, &lit, &[5; 30], &dist, out);
        } else {
            self.put(u32::from(last) | 2 << 1, 3, out);
            header.write(self, out);
            let lit = codes(&lit_len);
            let dist = codes(&dist_len);
            self.symbols(&lit_len, &lit, &dist_len, &dist, out);
        }
        self.nsyms = 0;
        self.lit_freq = [0; 286];
        self.dist_freq = [0; 30];
        self.block_start = end;
        self.block_bytes = 0;
    }

    /// Writes the block's symbols with these codes, then its end. The
    /// bits go out eight bytes at a time into room made in `out` first.
    fn symbols(
        &mut self,
        lit_len: &[u8],
        lit: &[u16],
        dist_len: &[u8],
        dist: &[u16],
        out: &mut Vec<u8>,
    ) {
        // Each literal, and each match length with its extra bits, as
        // one code: the bits in the low half, how many in the high one.
        let mut lits = [0u32; 256];
        for (b, slot) in lits.iter_mut().enumerate() {
            *slot = u32::from(lit[b]) | u32::from(lit_len[b]) << 24;
        }
        let mut lens = [0u32; 256];
        for (len, slot) in lens.iter_mut().enumerate() {
            let ls = usize::from(LEN_SYM[len]);
            let lsym = 257 + ls;
            let lbits = (len + MIN_MATCH - usize::from(LEN_BASE[ls])) as u32;
            *slot = (u32::from(lit[lsym]) | lbits << lit_len[lsym])
                | (u32::from(lit_len[lsym]) + u32::from(LEN_EXTRA[ls])) << 24;
        }
        let mut dists = [(0u32, 0u32); 30];
        for (ds, slot) in dists.iter_mut().enumerate() {
            *slot = (u32::from(dist[ds]), u32::from(dist_len[ds]));
        }
        let syms = &self.syms[..self.nsyms];
        // At most 48 bits a symbol, and the end of the block, and the
        // eight bytes the last write may touch.
        let room = &mut self.scratch[..syms.len() * 6 + 16];
        let mut p = 0;
        let mut bits = self.bits;
        let mut nbits = self.nbits;
        // Writes the whole bytes of `bits` (all eight, but only the whole
        // ones count) and keeps the rest.
        macro_rules! drain {
            () => {
                room[p..p + 8].copy_from_slice(&bits.to_le_bytes());
                let whole = nbits & !7;
                p += (whole / 8) as usize;
                bits >>= whole;
                nbits -= whole;
            };
        }
        drain!();
        for &s in syms {
            if s & 1 << 31 == 0 {
                let c = lits[(s & 0xff) as usize];
                bits |= u64::from(c & 0xff_ffff) << nbits;
                nbits += c >> 24;
                // Up to three literals (15 bits each) between writes.
                if nbits < 34 {
                    continue;
                }
            } else {
                // A match takes up to 48 bits: no more than 15 before it.
                if nbits > 15 {
                    drain!();
                }
                let c = lens[(s & 0xff) as usize];
                bits |= u64::from(c & 0xff_ffff) << nbits;
                nbits += c >> 24;
                let d = ((s >> 8) & 0x7fff) as usize;
                let ds = dist_sym(d);
                let (code, clen) = dists[ds];
                let dbits = (d + 1 - usize::from(DIST_BASE[ds])) as u32;
                bits |= u64::from(code | dbits << clen) << nbits;
                nbits += clen + u32::from(DIST_EXTRA[ds]);
                debug_assert!(nbits < 64);
            }
            drain!();
        }
        bits |= u64::from(lit[256]) << nbits;
        nbits += u32::from(lit_len[256]);
        drain!();
        out.extend_from_slice(&room[..p]);
        self.bits = bits;
        self.nbits = nbits;
    }

    /// `buf[from..to]` as stored blocks.
    fn stored(&mut self, from: usize, to: usize, last: bool, out: &mut Vec<u8>) {
        let mut at = from;
        loop {
            let n = (to - at).min(65535);
            let final_piece = last && at + n == to;
            self.put(u32::from(final_piece), 3, out);
            // To a byte boundary, then out of the bit buffer.
            let pad = (8 - self.nbits % 8) % 8;
            self.put(0, pad, out);
            while self.nbits > 0 {
                out.push(self.bits as u8);
                self.bits >>= 8;
                self.nbits -= 8;
            }
            out.extend_from_slice(&(n as u16).to_le_bytes());
            out.extend_from_slice(&(!(n as u16)).to_le_bytes());
            out.extend_from_slice(&self.buf[at..at + n]);
            at += n;
            if at == to {
                break;
            }
        }
    }
}

/// Four bytes of `buf` from `at`, as a number.
#[inline(always)]
fn load32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().expect("4 bytes"))
}

/// Level 1's table: two slots for each of `1 << BUCKET_BITS` hashes, the
/// start of `head`. 12 bits keep it at 32 KiB, in the L1 cache: at 14 bits
/// the ratio is 1.7% better on Silesia, but data that matches rarely, such
/// as x-ray, compressed at half the speed.
const BUCKET_BITS: u32 = 12;

/// The first of the two slots in `head` for these four bytes.
#[inline(always)]
fn bucket(four: u32) -> usize {
    ((four.wrapping_mul(0x1e35_a7bd) >> (32 - BUCKET_BITS)) as usize) << 1
}

/// How many bytes `buf[a..]` and `buf[b..]` have in common, up to `max`.
#[inline(always)]
fn match_len(buf: &[u8], a: usize, b: usize, max: usize) -> usize {
    let mut n = 0;
    while n + 8 <= max {
        let x = u64::from_le_bytes(buf[a + n..a + n + 8].try_into().expect("8 bytes"));
        let y = u64::from_le_bytes(buf[b + n..b + n + 8].try_into().expect("8 bytes"));
        let diff = x ^ y;
        if diff != 0 {
            return n + (diff.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    while n < max && buf[a + n] == buf[b + n] {
        n += 1;
    }
    n
}

/// Whether these code lengths (of at most `max` bits) make a prefix code.
fn kraft_ok(l: &[u8], max: u32) -> bool {
    l.iter()
        .filter(|&&x| x > 0)
        .map(|&x| 1u64 << (max - u32::from(x)))
        .sum::<u64>()
        <= 1 << max
}

/// The fixed literal/length code: 288 symbols (the last two unused, but
/// they shape the canonical codes).
fn fixed_lit_lengths() -> [u8; 288] {
    let mut l = [0u8; 288];
    l[..144].fill(8);
    l[144..256].fill(9);
    l[256..280].fill(7);
    l[280..].fill(8);
    l
}

/// The canonical codes of these lengths, bit-reversed for writing.
fn codes(lens: &[u8]) -> Vec<u16> {
    let mut count = [0u16; 16];
    for &l in lens {
        count[usize::from(l)] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for len in 1..16 {
        code = (code + count[len - 1]) << 1;
        next[len] = code;
    }
    lens.iter()
        .map(|&l| {
            if l == 0 {
                return 0;
            }
            let c = next[usize::from(l)];
            next[usize::from(l)] += 1;
            c.reverse_bits() >> (16 - l)
        })
        .collect()
}

/// Huffman code lengths of at most `max` bits for these frequencies.
/// Unused symbols get 0; at least two symbols get a code, as zlib makes
/// sure (one-code trees trouble some decoders).
fn lengths(freq: &[u32], max: u32, out: &mut [u8]) {
    out.fill(0);
    let mut syms: Vec<(u32, usize)> = freq
        .iter()
        .enumerate()
        .filter(|(_, &f)| f > 0)
        .map(|(i, &f)| (f, i))
        .collect();
    let mut s = 0;
    while syms.len() < 2 {
        if freq[s] == 0 {
            syms.push((1, s));
        }
        s += 1;
    }
    syms.sort_unstable();
    let n = syms.len();
    // Moffat and Katajainen's in-place code lengths from sorted weights.
    let mut a: Vec<u32> = syms.iter().map(|&(f, _)| f).collect();
    minimum_redundancy(&mut a);
    // Limit to `max` bits, as miniz does: move the overflow down, then
    // take codes from the longest lengths until the code is complete.
    let mut count = [0u32; 33];
    for &l in &a {
        count[(l as usize).min(32)] += 1;
    }
    let max = max as usize;
    for i in max + 1..33 {
        count[max] += count[i];
        count[i] = 0;
    }
    let mut total: u64 = (1..=max).map(|i| u64::from(count[i]) << (max - i)).sum();
    while total > 1 << max {
        count[max] -= 1;
        for i in (1..max).rev() {
            if count[i] > 0 {
                count[i] -= 1;
                count[i + 1] += 2;
                break;
            }
        }
        total -= 1;
    }
    // The least frequent symbols get the longest codes.
    let mut k = 0;
    for len in (1..=max).rev() {
        for _ in 0..count[len] {
            out[syms[k].1] = len as u8;
            k += 1;
        }
    }
    debug_assert_eq!(k, n);
}

/// Code lengths for weights sorted in increasing order, in place
/// (Moffat and Katajainen, "In-Place Calculation of Minimum-Redundancy
/// Codes", 1995).
fn minimum_redundancy(a: &mut [u32]) {
    let n = a.len();
    if n == 1 {
        a[0] = 1;
        return;
    }
    // Phase 1: internal node weights, with parent pointers.
    a[0] += a[1];
    let (mut root, mut leaf) = (0usize, 2usize);
    for next in 1..n - 1 {
        if leaf >= n || a[root] < a[leaf] {
            a[next] = a[root];
            a[root] = next as u32;
            root += 1;
        } else {
            a[next] = a[leaf];
            leaf += 1;
        }
        if leaf >= n || (root < next && a[root] < a[leaf]) {
            a[next] += a[root];
            a[root] = next as u32;
            root += 1;
        } else {
            a[next] += a[leaf];
            leaf += 1;
        }
    }
    // Phase 2: depths of the internal nodes.
    a[n - 2] = 0;
    for next in (0..n - 2).rev() {
        a[next] = a[a[next] as usize] + 1;
    }
    // Phase 3: depths of the leaves.
    let (mut avail, mut used, mut depth) = (1i64, 0i64, 0u32);
    let mut root = n as i64 - 2;
    let mut next = n as i64 - 1;
    while avail > 0 {
        while root >= 0 && a[root as usize] == depth {
            used += 1;
            root -= 1;
        }
        while avail > used {
            a[next as usize] = depth;
            next -= 1;
            avail -= 1;
        }
        avail = 2 * used;
        depth += 1;
        used = 0;
    }
}

/// The header of a dynamic block: the code lengths, run-length coded
/// with the code-length code.
struct DynamicHeader {
    hlit: usize,
    hdist: usize,
    hclen: usize,
    cl_len: [u8; 19],
    cl_code: Vec<u16>,
    /// Code-length symbols with their extra bits.
    rle: Vec<(u8, u8)>,
    bits: u64,
}

impl DynamicHeader {
    fn new(lit: &[u8; 286], dist: &[u8; 30]) -> Self {
        let hlit = 257.max(lit.iter().rposition(|&l| l != 0).map_or(0, |i| i + 1));
        let hdist = 1.max(dist.iter().rposition(|&l| l != 0).map_or(0, |i| i + 1));
        let all: Vec<u8> = lit[..hlit].iter().chain(&dist[..hdist]).copied().collect();
        let mut rle = Vec::new();
        let mut i = 0;
        while i < all.len() {
            let l = all[i];
            let mut run = 1;
            while i + run < all.len() && all[i + run] == l {
                run += 1;
            }
            i += run;
            if l == 0 {
                while run >= 11 {
                    let n = run.min(138);
                    rle.push((18, (n - 11) as u8));
                    run -= n;
                }
                if run >= 3 {
                    rle.push((17, (run - 3) as u8));
                    run = 0;
                }
            } else {
                rle.push((l, 0));
                run -= 1;
                while run >= 3 {
                    let n = run.min(6);
                    rle.push((16, (n - 3) as u8));
                    run -= n;
                }
            }
            for _ in 0..run {
                rle.push((l, 0));
            }
        }
        let mut freq = [0u32; 19];
        for &(s, _) in &rle {
            freq[usize::from(s)] += 1;
        }
        let mut cl_len = [0u8; 19];
        lengths(&freq, 7, &mut cl_len);
        let hclen = 4.max(
            CL_ORDER
                .iter()
                .rposition(|&s| cl_len[s] != 0)
                .map_or(0, |i| i + 1),
        );
        let mut bits = 14 + 3 * hclen as u64;
        for &(s, _) in &rle {
            bits += u64::from(cl_len[usize::from(s)])
                + match s {
                    16 => 2,
                    17 => 3,
                    18 => 7,
                    _ => 0,
                };
        }
        let cl_code = codes(&cl_len);
        Self {
            hlit,
            hdist,
            hclen,
            cl_len,
            cl_code,
            rle,
            bits,
        }
    }

    fn write(&self, d: &mut Deflate, out: &mut Vec<u8>) {
        d.put((self.hlit - 257) as u32, 5, out);
        d.put((self.hdist - 1) as u32, 5, out);
        d.put((self.hclen - 4) as u32, 4, out);
        for &s in &CL_ORDER[..self.hclen] {
            d.put(u32::from(self.cl_len[s]), 3, out);
        }
        for &(s, extra) in &self.rle {
            let s = usize::from(s);
            d.put(u32::from(self.cl_code[s]), u32::from(self.cl_len[s]), out);
            match s {
                16 => d.put(u32::from(extra), 2, out),
                17 => d.put(u32::from(extra), 3, out),
                18 => d.put(u32::from(extra), 7, out),
                _ => {}
            }
        }
    }
}

/// Compresses `data` as one raw deflate stream at `level` (0 to 9).
///
/// ```
/// let packed = giong_flate::deflate(&[7u8; 1000], 1);
/// assert!(packed.len() < 20);
/// ```
pub fn deflate(data: &[u8], level: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    deflate_into(data, level, &mut out);
    out
}

/// Like [`deflate`], appending to `out`.
pub fn deflate_into(data: &[u8], level: u8, out: &mut Vec<u8>) {
    let mut c = Deflate::new(level);
    c.compress(data, true, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_and_distance_symbols_cover_their_ranges() {
        for len in 3..=258usize {
            let s = usize::from(LEN_SYM[len - 3]);
            let base = usize::from(LEN_BASE[s]);
            assert!(len >= base && len - base < 1 << LEN_EXTRA[s], "{len}");
        }
        assert_eq!(LEN_SYM[255], 28);
        for d in 1..=32768usize {
            let s = dist_sym(d - 1);
            let base = usize::from(DIST_BASE[s]);
            assert!(d >= base && d - base < 1 << DIST_EXTRA[s], "{d}");
        }
    }

    #[test]
    fn code_lengths_are_complete_and_limited() {
        // Fibonacci weights make the deepest unlimited tree.
        let mut freq = vec![0u32; 30];
        let (mut a, mut b) = (1u32, 1u32);
        for f in freq.iter_mut() {
            *f = a;
            (a, b) = (b, a.saturating_add(b));
        }
        for max in [7, 15] {
            let mut lens = vec![0u8; freq.len()];
            lengths(&freq, max, &mut lens);
            let kraft: f64 = lens
                .iter()
                .filter(|&&l| l > 0)
                .map(|&l| 0.5f64.powi(l.into()))
                .sum();
            assert!((kraft - 1.0).abs() < 1e-9, "{kraft}");
            assert!(lens.iter().all(|&l| (1..=max as u8).contains(&l)));
        }
        let mut one = [0u8; 4];
        lengths(&[0, 5, 0, 0], 15, &mut one);
        assert_eq!(one, [1, 1, 0, 0]);
    }
}
