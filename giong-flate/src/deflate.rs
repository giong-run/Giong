//! Raw deflate compression (RFC 1951).
//!
//! Level 1 keeps two recent positions for each hash of four bytes and
//! takes the longer match. Levels 2 to 9 find matches as libdeflate does:
//! hash chains over a 32 KiB window keyed by four bytes, and the latest
//! position for each three bytes for the short matches; greedy parsing
//! for levels 2 and 3, lazy parsing (a match is kept only if the next
//! position does not start a better one) for 4 to 7, and for 8 and 9 two
//! positions ahead. A block ends where its symbols stop looking like the
//! ones before, and the shortest match a block takes grows when it uses
//! few different bytes (both libdeflate's heuristics). Each block is
//! written with its own Huffman codes, the fixed codes or stored,
//! whichever is smallest.

use crate::inflate::{CL_ORDER, DIST_BASE, DIST_EXTRA, LEN_BASE, LEN_EXTRA, WINDOW};

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
/// Bytes past a position that must be in the buffer before it is
/// encoded, unless the input has ended: what a block's start looks at to
/// choose its shortest match, and what must follow a block's end. It is
/// more than a whole match two positions on (lazy parsing looks that far)
/// and four bytes to hash.
const LOOKAHEAD: usize = 5120;
/// Blocks are ended for a change in the data only once this long, and
/// with this much input after them.
const MIN_BLOCK: usize = 5000;
/// Symbols between two looks at whether the data changed.
const OBSERVATIONS_PER_CHECK: u32 = 512;
/// The chains' heads: one per hash of four bytes.
const HASH4_BITS: u32 = 16;
/// The latest position for each hash of three bytes.
const HASH3_BITS: u32 = 15;
const HASH_MUL: u32 = 0x1e35_a7bd;
/// The input buffer's size: the window, and three windows of new input
/// between two slides.
const BUF: usize = 4 * WINDOW + LOOKAHEAD;
/// Level 1's positions start here in a stream: above the window, so that
/// 0, the table's first content, is out of reach.
const FIRST_BASE: u32 = 1 << 16;
/// Past this, level 1's `base` starts again and its table is cleared:
/// once every 4 GiB of input.
const LAST_BASE: u32 = u32::MAX - 2 * BUF as u32;
/// Streams that end with fewer positions added than this, before any
/// slide, have their table slots cleared one by one; longer ones clear
/// the whole tables. Clearing a slot is a store to a line out of cache,
/// so filling the 192 KiB is faster past about 1.5 KiB of input (8 KiB
/// JSON at level 6: 54 µs one by one, 37 µs filled).
const CLEAR_ONE_BY_ONE: usize = 1 << 10;
/// Symbols per block at most.
const BLOCK_SYMBOLS: usize = 1 << 15;
/// Level 1's blocks: shorter, as it has no other way to follow changes in
/// the data.
const FAST_BLOCK_SYMBOLS: usize = 1 << 14;

/// How a level parses its input into matches and literals.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Parse {
    /// Level 0.
    Stored,
    /// Level 1: no chains, a table of two recent positions per hash of
    /// four bytes; matches of four bytes and more.
    Buckets,
    /// The longest match found at each position is taken.
    Greedy,
    /// A match is kept only if the next position does not start a better
    /// one.
    Lazy,
    /// As `Lazy`, and then the position after that.
    Lazy2,
}

/// What a level does.
#[derive(Clone, Copy)]
struct Params {
    parse: Parse,
    /// Candidates looked at, at most.
    depth: usize,
    /// A match this long ends the search.
    nice: usize,
    /// Greedy parsing: the positions inside a match are added to the
    /// tables only if it is at most this long.
    insert: usize,
}

const fn level(parse: Parse, depth: usize, nice: usize, insert: usize) -> Params {
    Params {
        parse,
        depth,
        nice,
        insert,
    }
}

/// Each level is smaller and faster than the one before this match finder
/// on the Silesia corpus as a whole and on small JSON bodies
/// (bench/results/flate). 2 keeps the positions inside long matches out of
/// the tables; 3 to 5 and 7 search further than libdeflate's same level,
/// for that; 6 is libdeflate's.
const LEVELS: [Params; 10] = [
    level(Parse::Stored, 0, 0, 0),
    level(Parse::Buckets, 0, 0, 0),
    level(Parse::Greedy, 6, 10, 16),
    level(Parse::Greedy, 32, 64, usize::MAX),
    level(Parse::Lazy, 16, 64, usize::MAX),
    level(Parse::Lazy, 24, 64, usize::MAX),
    level(Parse::Lazy, 35, 65, usize::MAX),
    level(Parse::Lazy, 128, MAX_MATCH, usize::MAX),
    level(Parse::Lazy2, 300, MAX_MATCH, usize::MAX),
    level(Parse::Lazy2, 600, MAX_MATCH, usize::MAX),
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
    /// Input: up to `BUF` bytes; `pos` is the next to encode, the
    /// `WINDOW` bytes before it are history.
    buf: Vec<u8>,
    pos: usize,
    /// Where the current block's bytes start in `buf`.
    block_start: usize,
    mf: Chains,
    blk: Block,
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

/// A zeroed array of `N` items, on the heap.
fn boxed<T: Copy + Default + std::fmt::Debug, const N: usize>() -> Box<[T; N]> {
    vec![T::default(); N]
        .into_boxed_slice()
        .try_into()
        .expect("the array's size")
}

/// The block being gathered: its symbols and how often each occurs.
struct Block {
    /// `syms[..n]`: a literal byte, or `1 << 31`, the distance minus one
    /// from bit 8 and the length minus 3 in the low byte.
    syms: Box<[u32; BLOCK_SYMBOLS]>,
    n: usize,
    lit_freq: [u32; 286],
    dist_freq: [u32; 30],
    /// The input bytes the symbols cover.
    bytes: usize,
    /// What the symbols looked like, as libdeflate sees it to end a block
    /// when the data changes: literals by two high bits and the low one,
    /// short and long matches. `seen` for those already compared,
    /// `fresh` for those since.
    seen: [u32; 10],
    fresh: [u32; 10],
    seen_n: u32,
    fresh_n: u32,
    /// Levels 2 to 9: the shortest match the block takes (0 until its
    /// first position is reached), and where the lazy levels choose it
    /// again.
    min_len: usize,
    recheck: usize,
}

impl Block {
    /// Whether the block must be written before up to three more symbols
    /// are added.
    #[inline(always)]
    fn full(&self) -> bool {
        self.n + 3 > BLOCK_SYMBOLS
    }

    #[inline(always)]
    fn literal(&mut self, b: u8) {
        self.syms[self.n] = u32::from(b);
        self.n += 1;
        self.lit_freq[usize::from(b)] += 1;
        self.bytes += 1;
        self.fresh[usize::from((b >> 5) & 6 | b & 1)] += 1;
        self.fresh_n += 1;
    }

    #[inline(always)]
    fn matched(&mut self, len: usize, dist: usize) {
        self.syms[self.n] = 1 << 31 | ((dist - 1) as u32) << 8 | (len - MIN_MATCH) as u32;
        self.n += 1;
        self.lit_freq[257 + usize::from(LEN_SYM[len - MIN_MATCH])] += 1;
        self.dist_freq[dist_sym(dist - 1)] += 1;
        self.bytes += len;
        self.fresh[8 + usize::from(len >= 9)] += 1;
        self.fresh_n += 1;
    }

    /// Whether the block, `len` bytes so far with `left` bytes of input
    /// after it (at least), should end here because the data changed:
    /// libdeflate's test, the sum of the differences between the
    /// symbols' shares before and since the last look, against a bar
    /// that is higher for short blocks.
    #[inline(always)]
    fn changed(&mut self, len: usize, left: usize) -> bool {
        if self.fresh_n < OBSERVATIONS_PER_CHECK || len < MIN_BLOCK || left < MIN_BLOCK {
            return false;
        }
        self.look(len)
    }

    #[inline(never)]
    fn look(&mut self, len: usize) -> bool {
        if self.seen_n > 0 {
            // Shares multiplied by both counts, in whole numbers. The
            // counts stay below 2^16 (a block has at most 2^14 symbols),
            // so the products fit.
            let mut delta = 0u64;
            for (&seen, &fresh) in self.seen.iter().zip(&self.fresh) {
                let expected = u64::from(seen) * u64::from(self.fresh_n);
                let actual = u64::from(fresh) * u64::from(self.seen_n);
                delta += expected.abs_diff(actual);
            }
            let items = u64::from(self.seen_n + self.fresh_n);
            let mut bar = u64::from(self.fresh_n) * 200 / 512 * u64::from(self.seen_n);
            // Short blocks cost a lot for their codes: only when clearly
            // better.
            if len < 10_000 && items < 8192 {
                bar += bar * (8192 - items) / 8192;
            }
            if delta + (len as u64 / 4096) * u64::from(self.seen_n) >= bar {
                return true;
            }
        }
        for (seen, fresh) in self.seen.iter_mut().zip(&mut self.fresh) {
            *seen += *fresh;
            *fresh = 0;
        }
        self.seen_n += self.fresh_n;
        self.fresh_n = 0;
        false
    }

    /// The shortest match worth taking, from how many different literals
    /// there are (`used`) and the search depth: libdeflate's table. With
    /// few literals, each is cheap and a short match costs more than
    /// them.
    fn min_len_for(used: usize, depth: usize) -> usize {
        const BY_USED: [u8; 80] = [
            9, 9, 9, 9, 9, 9, 8, 8, 7, 7, 6, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
            5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
            4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
        ];
        let Some(&m) = BY_USED.get(used) else {
            return MIN_MATCH;
        };
        let m = usize::from(m);
        // A shallow search finds long matches less often.
        match depth {
            0..=4 => m.min(4),
            5..=9 => m.min(5),
            10..=15 => m.min(7),
            _ => m,
        }
    }

    /// Chooses the shortest match at the block's first position, from the
    /// bytes that follow (`ahead`, up to 4 KiB, or the rest of the input).
    #[inline(never)]
    fn start(&mut self, ahead: &[u8], depth: usize) {
        self.min_len = if ahead.len() < 512 {
            // The fixed codes may well win: short matches are cheap.
            MIN_MATCH
        } else {
            let mut used = [false; 256];
            for &b in &ahead[..ahead.len().min(4096)] {
                used[usize::from(b)] = true;
            }
            Self::min_len_for(used.iter().filter(|&&u| u).count(), depth)
        };
        self.recheck = 10_000;
    }

    /// The lazy levels choose the shortest match again as the block goes
    /// on (10 000 bytes in, then about each time the block doubles), from
    /// the literals it has used, those used rarely aside.
    #[inline(never)]
    fn restart(&mut self, depth: usize) {
        let total: u32 = self.lit_freq[..256].iter().sum();
        let used = self.lit_freq[..256]
            .iter()
            .filter(|&&f| f > total >> 10)
            .count();
        self.min_len = Self::min_len_for(used, depth);
        self.recheck += self.bytes;
    }

    fn clear(&mut self) {
        self.n = 0;
        self.lit_freq = [0; 286];
        self.dist_freq = [0; 30];
        self.bytes = 0;
        self.seen = [0; 10];
        self.fresh = [0; 10];
        self.seen_n = 0;
        self.fresh_n = 0;
        self.min_len = 0;
    }
}

/// The match finder's tables, laid out as libdeflate's: a position is 16
/// bits, its index in the buffer less `zero`. Positions added are kept
/// from 32 768 up; once they reach 65 536 every entry is lowered by
/// 32 768 (at least to 0, out of reach) and `zero` moves up as much.
/// Zero-filled tables are empty.
struct Chains {
    /// The latest position for each hash of four bytes.
    head4: Box<[u16; 1 << HASH4_BITS]>,
    /// The latest position for each hash of three bytes.
    head3: Box<[u16; 1 << HASH3_BITS]>,
    /// For each position in the window, the one before it with its hash
    /// of four bytes. A slot is written when its position is added,
    /// before a chain can lead to it.
    prev: Box<[u16; WINDOW]>,
    /// The buffer index of position 0 (wrapping: it starts below 0).
    zero: usize,
    /// Positions in the buffer up to here are in the tables.
    hashed: usize,
    /// Whether the buffer slid since the tables were last empty.
    slid: bool,
    /// Level 1: two recent positions for each of `1 << BUCKET_BITS`
    /// hashes of four bytes, as `base` plus the index in the buffer.
    buckets: Box<[u32; 2 << BUCKET_BITS]>,
    /// The position of `buf[0]` in `buckets`: it grows as the window
    /// slides and when a stream starts, so that what the table holds from
    /// before is out of reach without clearing it.
    base: u32,
    /// The farthest back a match may reach: `WINDOW` unless the stream
    /// was made for a smaller window.
    window: usize,
    /// A match this long ends the search.
    nice: usize,
}

/// `zero` for a stream's start: its first position is 32 768.
const FIRST_ZERO: usize = 0usize.wrapping_sub(WINDOW);

impl Chains {
    /// Empties the tables for a new stream.
    fn reset(&mut self, buf: &[u8], parse: Parse) {
        if parse == Parse::Stored {
            // Nothing was added.
        } else if parse == Parse::Buckets {
            // Everything in the table is now before `buf[0]`: out of reach.
            self.advance(buf.len());
        } else if !self.slid && self.hashed <= CLEAR_ONE_BY_ONE {
            // A short stream: the slots it wrote, from the bytes it hashed.
            for four in buf[..(self.hashed + 3).min(buf.len())].windows(4) {
                let cur = u32::from_le_bytes([four[0], four[1], four[2], four[3]]);
                self.head3[hash3(cur)] = 0;
                self.head4[hash4(cur)] = 0;
            }
        } else {
            self.head3.fill(0);
            self.head4.fill(0);
        }
        self.zero = FIRST_ZERO;
        self.hashed = 0;
        self.slid = false;
    }

    /// The buffer dropped its first `shift` bytes.
    fn slide(&mut self, shift: usize) {
        self.zero = self.zero.wrapping_sub(shift);
        self.hashed = self.hashed.saturating_sub(shift);
        self.slid = true;
        self.advance(shift);
    }

    /// Moves level 1's `base` up by `n`, or once it nears the end of `u32`
    /// clears its table and starts it again.
    fn advance(&mut self, n: usize) {
        let next = u64::from(self.base) + n as u64;
        if next <= u64::from(LAST_BASE) {
            self.base = next as u32;
            return;
        }
        // A few matches into the window are lost once every 4 GiB.
        self.buckets.fill(0);
        self.base = FIRST_BASE;
    }

    /// Lowers every position by 32 768, at least to 0.
    #[cold]
    fn rebase(&mut self) {
        let lower = |t: &mut [u16]| {
            for x in t {
                *x = x.saturating_sub(WINDOW as u16);
            }
        };
        lower(&mut self.head4[..]);
        lower(&mut self.head3[..]);
        lower(&mut self.prev[..]);
        self.zero = self.zero.wrapping_add(WINDOW);
    }

    /// The position of buffer index `at`, lowering the tables first if it
    /// would not fit.
    #[inline(always)]
    fn position(&mut self, at: usize) -> u32 {
        let mut p = at.wrapping_sub(self.zero);
        if p >= 2 * WINDOW {
            self.rebase();
            p -= WINDOW;
        }
        debug_assert!((WINDOW..2 * WINDOW).contains(&p));
        p as u32
    }

    /// Adds position `p`, which has four bytes `cur` from it, to the
    /// tables, and returns what they held for its hashes: the latest
    /// position with the same three bytes' hash, and with the same four
    /// bytes' hash.
    #[inline(always)]
    fn insert(&mut self, p: u32, cur: u32) -> (u32, u32) {
        let c3 = std::mem::replace(&mut self.head3[hash3(cur)], p as u16);
        let c4 = std::mem::replace(&mut self.head4[hash4(cur)], p as u16);
        self.prev[p as usize % WINDOW] = c4;
        (u32::from(c3), u32::from(c4))
    }

    /// Adds the positions up to `to` not in the tables yet (those inside
    /// matches).
    #[inline(always)]
    fn insert_upto(&mut self, buf: &[u8], to: usize) {
        let to = to.min(buf.len().saturating_sub(3));
        while self.hashed < to {
            let from = self.hashed;
            let first = self.position(from);
            // Up to where the positions would need lowering again.
            let end = to.min(from + (2 * WINDOW - first as usize));
            for (i, four) in buf[from..end + 3].windows(4).enumerate() {
                let cur = u32::from_le_bytes([four[0], four[1], four[2], four[3]]);
                self.insert(first + i as u32, cur);
            }
            self.hashed = end;
        }
    }

    /// Adds `at` (the next position not in the tables, with at least four
    /// bytes after it) and finds the longest match for it, up to `max`
    /// bytes, longer than `best`: libdeflate's hash chain search. Returns
    /// the length and distance, or (0, 0).
    #[inline(never)]
    fn search(
        &mut self,
        buf: &[u8],
        at: usize,
        max: usize,
        best: usize,
        depth: usize,
    ) -> (usize, usize) {
        debug_assert!(at == self.hashed && max >= 4 && at + max <= buf.len());
        let buf = &buf[..at + max];
        let cur = load32(buf, at);
        let p = self.position(at);
        let (c3, cand) = self.insert(p, cur);
        self.hashed = at + 1;
        let nice = self.nice.min(max);
        if best >= nice {
            return (0, 0);
        }
        let prev = &*self.prev;
        let zero = self.zero;
        // Positions at or below this are out of reach (and 0, empty, is
        // always at or below it).
        let cutoff = p - self.window as u32;
        let mut best = best;
        let mut dist = 0;
        let mut depth = depth;
        let mut cand = cand;
        if best < 4 {
            if best < 3 && c3 > cutoff {
                let c = zero.wrapping_add(c3 as usize);
                if (load32(buf, c) ^ cur) & 0x00ff_ffff == 0 {
                    best = 3;
                    dist = (p - c3) as usize;
                }
            }
            // The first candidate whose four bytes match.
            loop {
                if cand <= cutoff || depth == 0 {
                    return if dist == 0 { (0, 0) } else { (best, dist) };
                }
                depth -= 1;
                let c = zero.wrapping_add(cand as usize);
                let d = p - cand;
                cand = u32::from(prev[cand as usize % WINDOW]);
                if load32(buf, c) == cur {
                    best = 4 + extend(buf, c + 4, at + 4, max - 4);
                    dist = d as usize;
                    if best >= nice {
                        return (best, dist);
                    }
                    break;
                }
            }
        }
        // A candidate can do better only if it matches at `best`: its
        // four bytes that end there are compared first. The candidates in
        // reach are in `win`, which starts with the farthest one (or the
        // buffer), at position `k`.
        let lo = at.saturating_sub(self.window);
        let win = &buf[lo..];
        let k = lo.wrapping_sub(zero) as u32;
        let here = at - lo;
        loop {
            let ends = &win[best - 3..];
            let tail = load32(ends, here);
            // The next candidate that matches at its start and at `best`.
            let i = loop {
                if cand <= cutoff || depth == 0 {
                    break None;
                }
                depth -= 1;
                let i = (cand - k) as usize;
                cand = u32::from(prev[cand as usize % WINDOW]);
                if load32(ends, i) == tail && load32(win, i) == cur {
                    break Some(i);
                }
            };
            let Some(i) = i else { break };
            let len = 4 + extend(win, i + 4, here + 4, max - 4);
            if len > best {
                best = len;
                dist = here - i;
                if best >= nice {
                    break;
                }
            }
        }
        if dist == 0 {
            (0, 0)
        } else {
            (best, dist)
        }
    }
}

impl Deflate {
    /// A compressor at `level`: 0 stores, 1 is the fastest, 9 the
    /// smallest; above 9 is 9.
    pub fn new(level: u8) -> Self {
        let level = level.min(9);
        let p = LEVELS[usize::from(level)];
        Self {
            level,
            p,
            buf: Vec::new(),
            pos: 0,
            block_start: 0,
            mf: Chains {
                head4: boxed(),
                head3: boxed(),
                prev: boxed(),
                zero: FIRST_ZERO,
                hashed: 0,
                slid: false,
                buckets: boxed(),
                base: FIRST_BASE,
                window: WINDOW,
                nice: p.nice,
            },
            blk: Block {
                syms: boxed(),
                n: 0,
                lit_freq: [0; 286],
                dist_freq: [0; 30],
                bytes: 0,
                seen: [0; 10],
                fresh: [0; 10],
                seen_n: 0,
                fresh_n: 0,
                min_len: 0,
                recheck: 0,
            },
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
        d.mf.window = 1 << window_bits.clamp(8, 15);
        d
    }

    /// Back to the start of a new stream at the same level and window,
    /// keeping the memory.
    pub fn reset(&mut self) {
        self.mf.reset(&self.buf, self.p.parse);
        self.buf.clear();
        self.pos = 0;
        self.block_start = 0;
        self.blk.clear();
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
        self.encode(true, out);
        self.flush_block(false, out);
        let end = self.buf.len();
        self.stored(end, end, false, out);
    }

    /// Drops the bytes before the window from the buffer, ending the
    /// block so that it can still be stored.
    fn slide(&mut self, out: &mut Vec<u8>) {
        self.flush_block(false, out);
        debug_assert!(self.pos >= WINDOW && self.block_start + 1 >= self.pos);
        let shift = self.pos - WINDOW;
        self.buf.drain(..shift);
        self.pos -= shift;
        self.block_start -= shift;
        self.mf.slide(shift);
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
        while self.pos < stop {
            let ended = match self.p.parse {
                Parse::Stored => {
                    // The block ends when the buffer slides or the stream
                    // ends.
                    self.pos = stop;
                    self.mf.hashed = stop;
                    self.blk.bytes = stop - self.block_start;
                    return;
                }
                Parse::Buckets => self.encode_buckets(stop),
                Parse::Greedy => self.encode_greedy(stop),
                Parse::Lazy => self.encode_lazy::<false>(stop),
                Parse::Lazy2 => self.encode_lazy::<true>(stop),
            };
            if ended || self.blk.full() {
                self.flush_block(false, out);
            }
        }
    }

    /// Greedy parsing until `stop`, a full block or a change in the data
    /// (then true: the block ends).
    fn encode_greedy(&mut self, stop: usize) -> bool {
        let depth = self.p.depth;
        let insert = self.p.insert;
        let buf = &self.buf[..];
        let len = buf.len();
        let mf = &mut self.mf;
        let blk = &mut self.blk;
        let mut at = self.pos;
        let mut ended = false;
        while at < stop && !blk.full() {
            if blk.changed(blk.bytes, len - at) {
                ended = true;
                break;
            }
            if len - at < 4 {
                blk.literal(buf[at]);
                at += 1;
                continue;
            }
            if blk.min_len == 0 {
                blk.start(&buf[at..len.min(at + 4096)], depth);
            }
            mf.insert_upto(buf, at);
            let (mlen, dist) = mf.search(buf, at, MAX_MATCH.min(len - at), blk.min_len - 1, depth);
            // A 3-byte match far back costs more than 3 literals.
            if mlen >= blk.min_len && (mlen > MIN_MATCH || dist <= 4096) {
                blk.matched(mlen, dist);
                at += mlen;
                if mlen <= insert {
                    mf.insert_upto(buf, at);
                } else {
                    // A long match: its positions are not worth the time.
                    mf.hashed = at;
                }
            } else {
                blk.literal(buf[at]);
                at += 1;
            }
        }
        self.pos = at;
        ended
    }

    /// Level 1's parsing until `stop` or a full block (then true).
    fn encode_buckets(&mut self, stop: usize) -> bool {
        let buf = &self.buf[..];
        let len = buf.len();
        let window = self.mf.window;
        let base = self.mf.base;
        let head = &mut *self.mf.buckets;
        let blk = &mut self.blk;
        let syms = &mut *blk.syms;
        let lit_freq = &mut blk.lit_freq;
        let dist_freq = &mut blk.dist_freq;
        let from = self.pos;
        let mut at = from;
        let mut n = blk.n;
        while n < FAST_BLOCK_SYMBOLS && at < stop {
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
            let abs = base + at as u32;
            head[h + 1] = c0;
            head[h] = abs;
            let max = MAX_MATCH.min(len - at);
            // As far back as the window, and no further than the stream's
            // start.
            let reach = window.min(at);
            let (mut best, mut dist) = (0, 0);
            let d0 = abs.wrapping_sub(c0) as usize;
            if d0 <= reach && load32(buf, at - d0) == cur {
                best = 4 + match_len(buf, at - d0 + 4, at + 4, max - 4);
                dist = d0;
            }
            let d1 = abs.wrapping_sub(c1) as usize;
            if best < max && d1 <= reach && load32(buf, at - d1) == cur {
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
        blk.n = n;
        blk.bytes += at - from;
        self.pos = at;
        self.mf.hashed = at;
        n == FAST_BLOCK_SYMBOLS
    }

    /// Lazy parsing, as libdeflate does it, until `stop`, a full block or
    /// a change in the data (then true: the block ends): a match found at
    /// a position is kept unless the next one (and with `TWO`, the one
    /// after that) starts a match that is longer, or as long and nearer,
    /// by enough.
    fn encode_lazy<const TWO: bool>(&mut self, stop: usize) -> bool {
        let depth = self.p.depth;
        let nice = self.p.nice;
        let buf = &self.buf[..];
        let len = buf.len();
        let mf = &mut self.mf;
        let blk = &mut self.blk;
        let mut at = self.pos;
        let mut ended = false;
        while at < stop && !blk.full() {
            if blk.changed(blk.bytes, len - at) {
                ended = true;
                break;
            }
            if len - at < 4 {
                blk.literal(buf[at]);
                at += 1;
                continue;
            }
            if blk.min_len == 0 {
                blk.start(&buf[at..len.min(at + 4096)], depth);
            } else if blk.bytes >= blk.recheck {
                blk.restart(depth);
            }
            mf.insert_upto(buf, at);
            let (mut mlen, mut dist) =
                mf.search(buf, at, MAX_MATCH.min(len - at), blk.min_len - 1, depth);
            if mlen < blk.min_len || (mlen == MIN_MATCH && dist > 8192) {
                blk.literal(buf[at]);
                at += 1;
                continue;
            }
            loop {
                // Literals go before the match: with no room for two more
                // and the match, the match stands.
                if mlen >= nice.min(len - at) || len - at < 5 || blk.full() {
                    break;
                }
                let (next, next_dist) = mf.search(
                    buf,
                    at + 1,
                    MAX_MATCH.min(len - at - 1),
                    mlen - 1,
                    depth >> 1,
                );
                if next >= mlen && better(next - mlen, dist, next_dist) > 2 {
                    blk.literal(buf[at]);
                    at += 1;
                    (mlen, dist) = (next, next_dist);
                    continue;
                }
                if TWO && len - at >= 6 {
                    let (next, next_dist) = mf.search(
                        buf,
                        at + 2,
                        MAX_MATCH.min(len - at - 2),
                        mlen - 1,
                        depth >> 2,
                    );
                    if next >= mlen && better(next - mlen, dist, next_dist) > 6 {
                        blk.literal(buf[at]);
                        blk.literal(buf[at + 1]);
                        at += 2;
                        (mlen, dist) = (next, next_dist);
                        continue;
                    }
                }
                break;
            }
            blk.matched(mlen, dist);
            at += mlen;
            mf.insert_upto(buf, at);
        }
        self.pos = at;
        ended
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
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
        let end = self.block_start + self.blk.bytes;
        let raw_len = self.blk.bytes;
        if self.blk.n == 0 && raw_len == 0 && !last {
            return;
        }
        if self.level == 0 {
            self.stored(self.block_start, end, last, out);
            self.block_start = end;
            self.blk.bytes = 0;
            return;
        }
        self.blk.lit_freq[256] = 1;
        let mut lit_len = [0u8; 286];
        let mut dist_len = [0u8; 30];
        lengths(&self.blk.lit_freq, 15, &mut lit_len);
        lengths(&self.blk.dist_freq, 15, &mut dist_len);
        let header = DynamicHeader::new(&lit_len, &dist_len);
        debug_assert!(
            kraft_ok(&lit_len, 15) && kraft_ok(&dist_len, 15) && kraft_ok(&header.cl_len, 7)
        );

        let mut extra_bits = 0u64;
        for (i, &f) in self.blk.lit_freq[257..].iter().enumerate() {
            extra_bits += u64::from(f) * u64::from(LEN_EXTRA[i]);
        }
        for (i, &f) in self.blk.dist_freq.iter().enumerate() {
            extra_bits += u64::from(f) * u64::from(DIST_EXTRA[i]);
        }
        let cost = |lit: &[u8], dist: &[u8]| -> u64 {
            let l: u64 = self
                .blk
                .lit_freq
                .iter()
                .zip(lit)
                .map(|(&f, &l)| u64::from(f) * u64::from(l))
                .sum();
            let d: u64 = self
                .blk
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
        self.blk.clear();
        self.block_start = end;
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
        let syms = &self.blk.syms[..self.blk.n];
        // At most 48 bits a symbol, and the end of the block, and the
        // eight bytes the last write may touch.
        let start = out.len();
        out.resize(start + syms.len() * 6 + 16, 0);
        let room = &mut out[start..];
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
        out.truncate(start + p);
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

/// How much better a match `longer` bytes longer at distance `next` is
/// than one at `dist`: four for each byte, less one for each doubling of
/// the distance (libdeflate's measure).
#[inline(always)]
fn better(longer: usize, dist: usize, next: usize) -> i32 {
    4 * longer as i32 + (dist.ilog2() as i32 - next.ilog2() as i32)
}

#[inline(always)]
fn hash4(four: u32) -> usize {
    (four.wrapping_mul(HASH_MUL) >> (32 - HASH4_BITS)) as usize
}

#[inline(always)]
fn hash3(four: u32) -> usize {
    ((four & 0x00ff_ffff).wrapping_mul(HASH_MUL) >> (32 - HASH3_BITS)) as usize
}

/// Level 1's table: two slots for each of `1 << BUCKET_BITS` hashes. 12 bits keep it at 32 KiB, in the L1 cache: at 14 bits
/// the ratio is 1.7% better on Silesia, but data that matches rarely, such
/// as x-ray, compressed at half the speed.
const BUCKET_BITS: u32 = 12;

/// The first of the two slots in `head` for these four bytes.
#[inline(always)]
fn bucket(four: u32) -> usize {
    ((four.wrapping_mul(0x1e35_a7bd) >> (32 - BUCKET_BITS)) as usize) << 1
}

/// `match_len` out of line, for the chain search: there it runs only
/// when a candidate may be longer, and kept apart it leaves the search's
/// loop the registers.
#[inline(never)]
fn extend(buf: &[u8], a: usize, b: usize, max: usize) -> usize {
    match_len(buf, a, b, max)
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
    #[cfg_attr(miri, ignore = "compresses 400 KB: minutes under Miri")]
    fn level_1_positions_start_again_near_the_end_of_u32() {
        let data: Vec<u8> = (0..400_000u32)
            .map(|i| (i % 251) as u8 ^ (i / 4093) as u8)
            .collect();
        let mut c = Deflate::new(1);
        c.mf.base = LAST_BASE - 1000;
        let mut out = Vec::new();
        c.compress(&data, true, &mut out);
        assert!(c.mf.base < LAST_BASE - 1000);
        assert_eq!(crate::inflate(&out, data.len()).unwrap(), data);
        c.mf.base = LAST_BASE - 10;
        c.reset();
        out.clear();
        c.compress(&data, true, &mut out);
        assert_eq!(out, deflate(&data, 1));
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
