//! Raw deflate decoding (RFC 1951), in steps: the input and the output
//! come in pieces of any size, and the decoder keeps the last 32 KiB it
//! wrote, which later matches may copy from.
//!
//! The design follows zlib's and libdeflate's: Huffman codes are decoded
//! through tables indexed by the next bits of input (a first table for
//! the short codes and small second tables for the long ones), and a fast
//! loop runs while at least 8 bytes of input and 274 bytes of room are
//! left, refilling a 64-bit bit buffer with one unaligned read. Near the
//! ends of the input or the output a careful loop takes over, which can
//! stop and resume anywhere.

use std::sync::OnceLock;

use crate::error::{Error, ErrorKind};

/// Bits of the first lookup table for literals and lengths, and for
/// distances: codes up to this long take one lookup, longer ones two.
const LIT_BITS: u32 = 10;
const DIST_BITS: u32 = 8;
/// The code-length code has codes of up to 7 bits: one table.
const CL_BITS: u32 = 7;

/// The window: how far back a match may reach.
pub(crate) const WINDOW: usize = 32 * 1024;

/// The longest match.
const MAX_MATCH: usize = 258;

/// The fast loop's needs: input for one 8-byte refill, and room for the
/// longest match plus the overshoot of a copy 8 bytes at a time.
const FAST_IN: usize = 8;
const FAST_OUT: usize = MAX_MATCH + 16;

pub(crate) const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
pub(crate) const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
pub(crate) const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
pub(crate) const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// The order the code-length code's lengths come in.
pub(crate) const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

// A table entry, in a u32:
//   bits 0..4    bits of input this entry stands for (after the first
//                table, for an entry of a second table)
//   bits 4..8    extra bits after the code (length, distance), or the
//                index bits of the second table an entry points to
//   bits 8..11   what it is (below)
//   bits 16..32  the literal, the base length or distance, or where the
//                second table starts
const KIND_SHIFT: u32 = 8;
const LITERAL: u32 = 0;
const BASE: u32 = 1;
const END: u32 = 2;
const SUBTABLE: u32 = 3;
const INVALID: u32 = 4;

#[inline(always)]
fn entry(len: u32, extra: u32, kind: u32, value: u32) -> u32 {
    len | extra << 4 | kind << KIND_SHIFT | value << 16
}

#[inline(always)]
fn e_len(e: u32) -> u32 {
    e & 0xf
}

#[inline(always)]
fn e_extra(e: u32) -> u32 {
    (e >> 4) & 0xf
}

#[inline(always)]
fn e_kind(e: u32) -> u32 {
    (e >> KIND_SHIFT) & 0x7
}

#[inline(always)]
fn e_value(e: u32) -> u32 {
    e >> 16
}

const INVALID_ENTRY: u32 = INVALID << KIND_SHIFT;

/// Which code a table is for: they differ in what an incomplete code may
/// be and in what their symbols mean.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tree {
    CodeLengths,
    Literals,
    Distances,
}

impl Tree {
    fn symbol(self, sym: usize) -> (u32, u32, u32) {
        match self {
            Tree::CodeLengths => (LITERAL, 0, sym as u32),
            Tree::Literals => match sym {
                0..=255 => (LITERAL, 0, sym as u32),
                256 => (END, 0, 0),
                257..=285 => (
                    BASE,
                    LEN_EXTRA[sym - 257].into(),
                    LEN_BASE[sym - 257].into(),
                ),
                _ => (INVALID, 0, 0),
            },
            Tree::Distances => match sym {
                0..=29 => (BASE, DIST_EXTRA[sym].into(), DIST_BASE[sym].into()),
                _ => (INVALID, 0, 0),
            },
        }
    }
}

fn reverse(code: u32, len: u32) -> u32 {
    code.reverse_bits() >> (32 - len)
}

/// Builds the lookup table of the canonical Huffman code with these
/// lengths (RFC 1951 section 3.2.2) into `table`.
fn build(lens: &[u8], bits: u32, tree: Tree, table: &mut Vec<u32>) -> Result<(), &'static str> {
    let mut count = [0u16; 16];
    for &l in lens {
        count[usize::from(l)] += 1;
    }
    count[0] = 0;
    let mut left: i32 = 1;
    for &c in &count[1..] {
        left <<= 1;
        left -= i32::from(c);
        if left < 0 {
            return Err("a Huffman code has more codes than its lengths allow");
        }
    }
    let used: u32 = count.iter().map(|&c| u32::from(c)).sum();
    if left > 0 {
        // An incomplete code: only a distance or literal code with a
        // single code of one bit may be (zlib's rule); the code-length
        // code never.
        let single = used == 1 && count[1] == 1;
        if tree == Tree::CodeLengths || !(single || used == 0) {
            return Err("a Huffman code leaves codes unused");
        }
    }
    table.clear();
    table.resize(1 << bits, INVALID_ENTRY);
    // The first code of each length, then each symbol's code in order.
    let mut next = [0u32; 16];
    let mut code = 0u32;
    for len in 1..16 {
        code = (code + u32::from(count[len - 1])) << 1;
        next[len] = code;
    }
    // Symbols in canonical order: by length, then by symbol.
    let mut order: Vec<(u32, u32, usize)> = Vec::with_capacity(used as usize);
    for (sym, &l) in lens.iter().enumerate() {
        if l != 0 {
            let l = u32::from(l);
            order.push((l, next[l as usize], sym));
            next[l as usize] += 1;
        }
    }
    order.sort_unstable();
    let mut i = 0;
    while i < order.len() {
        let (len, code, sym) = order[i];
        let (kind, extra, value) = tree.symbol(sym);
        if len <= bits {
            let e = entry(len, extra, kind, value);
            let mut at = reverse(code, len) as usize;
            while at < table.len().min(1 << bits) {
                table[at] = e;
                at += 1 << len;
            }
            i += 1;
            continue;
        }
        // Long codes sharing their first `bits` bits go in one second
        // table, as wide as the longest of them needs.
        let prefix = code >> (len - bits);
        let mut j = i;
        let mut max = len;
        while j < order.len() && order[j].1 >> (order[j].0 - bits) == prefix {
            max = max.max(order[j].0);
            j += 1;
        }
        let sub = max - bits;
        let start = table.len();
        table.resize(start + (1 << sub), INVALID_ENTRY);
        table[reverse(prefix, bits) as usize] = entry(bits, sub, SUBTABLE, start as u32);
        for &(len, code, sym) in &order[i..j] {
            let (kind, extra, value) = tree.symbol(sym);
            let rest = len - bits;
            let e = entry(rest, extra, kind, value);
            let mut at = reverse(code & ((1 << rest) - 1), rest) as usize;
            while at < 1 << sub {
                table[start + at] = e;
                at += 1 << rest;
            }
        }
        i = j;
    }
    Ok(())
}

struct Fixed {
    lit: Vec<u32>,
    dist: Vec<u32>,
}

fn fixed() -> &'static Fixed {
    static FIXED: OnceLock<Fixed> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut lens = [0u8; 288];
        lens[..144].fill(8);
        lens[144..256].fill(9);
        lens[256..280].fill(7);
        lens[280..].fill(8);
        let mut lit = Vec::new();
        build(&lens, LIT_BITS, Tree::Literals, &mut lit).expect("the fixed code is complete");
        let mut dist = Vec::new();
        build(&[5; 32], DIST_BITS, Tree::Distances, &mut dist).expect("the fixed code is complete");
        Fixed { lit, dist }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The 3 bits that start a block.
    Header,
    /// A stored block's LEN and NLEN.
    StoredHeader,
    /// Bytes of a stored block still to copy.
    Stored(u32),
    /// HLIT, HDIST, HCLEN.
    Dynamic,
    /// The code-length code's lengths: `have` read so far.
    CodeLengthLengths,
    /// The literal and distance code lengths: `have` read so far.
    CodeLengths,
    /// Literals, lengths and distances.
    Codes,
    /// A match being copied: `copy_len` bytes from `copy_dist` back.
    Copy,
    /// The last block ended.
    Done,
}

/// How far a call went: the input it consumed and the output it wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Bytes of input consumed; pass the rest again on the next call.
    pub read: usize,
    /// Bytes written at the start of the output.
    pub written: usize,
}

/// A raw deflate decoder (RFC 1951) that takes its input and gives its
/// output in pieces of any size.
///
/// ```
/// let data = giong_flate::deflate(b"hello hello hello", 6);
/// let mut d = giong_flate::Inflate::new();
/// let mut out = [0u8; 64];
/// let step = d.decompress(&data, &mut out).unwrap();
/// assert!(d.is_done());
/// assert_eq!(&out[..step.written], b"hello hello hello");
/// ```
pub struct Inflate {
    mode: Mode,
    last_block: bool,
    bits: u64,
    nbits: u32,
    /// Bytes written before the current call.
    total: u64,
    window: Box<[u8]>,
    /// Where the next byte goes in `window`, a ring.
    wnext: usize,
    lit: Vec<u32>,
    dist: Vec<u32>,
    /// Whether the block uses the fixed code (`lit` and `dist` are then
    /// not used).
    fixed: bool,
    cl: Vec<u32>,
    hlit: usize,
    hdist: usize,
    hclen: usize,
    have: usize,
    lens: [u8; 320],
    copy_len: usize,
    copy_dist: usize,
}

impl Default for Inflate {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Inflate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inflate")
            .field("done", &self.is_done())
            .field("written", &self.total)
            .finish_non_exhaustive()
    }
}

/// What the careful loop ran out of.
enum Short {
    Input,
    Output,
}

impl Inflate {
    /// A decoder at the start of a stream.
    pub fn new() -> Self {
        Self {
            mode: Mode::Header,
            last_block: false,
            bits: 0,
            nbits: 0,
            total: 0,
            window: vec![0; WINDOW].into_boxed_slice(),
            wnext: 0,
            lit: Vec::new(),
            dist: Vec::new(),
            fixed: false,
            cl: Vec::new(),
            hlit: 0,
            hdist: 0,
            hclen: 0,
            have: 0,
            lens: [0; 320],
            copy_len: 0,
            copy_dist: 0,
        }
    }

    /// Back to the start of a new stream, keeping the memory.
    pub fn reset(&mut self) {
        self.mode = Mode::Header;
        self.last_block = false;
        self.bits = 0;
        self.nbits = 0;
        self.total = 0;
        self.wnext = 0;
        self.copy_len = 0;
    }

    /// Whether the stream's last block has ended. The bytes after it in
    /// the input (a gzip trailer, say) were not consumed.
    pub fn is_done(&self) -> bool {
        self.mode == Mode::Done
    }

    /// Bytes written since the start of the stream.
    pub fn total_out(&self) -> u64 {
        self.total
    }

    /// Decodes from `input` into `output` until the input is used up, the
    /// output is full or the stream ends ([`is_done`](Self::is_done)).
    /// Input that is not consumed must be passed again, followed by more.
    pub fn decompress(&mut self, input: &[u8], output: &mut [u8]) -> Result<Step, Error> {
        let mut ip = 0;
        let mut op = 0;
        let result = self.run(input, &mut ip, output, &mut op);
        // Give back whole bytes still in the bit buffer: they are the
        // caller's to pass again (and after the end, not deflate's).
        let back = (self.nbits / 8) as usize;
        debug_assert!(
            back <= ip,
            "bytes from an earlier call stay in the bit buffer"
        );
        ip -= back;
        self.nbits %= 8;
        self.bits &= (1u64 << self.nbits) - 1;
        self.keep(&output[..op]);
        self.total += op as u64;
        result.map(|()| Step {
            read: ip,
            written: op,
        })
    }

    /// Adds what was just written to the window.
    fn keep(&mut self, out: &[u8]) {
        let out = &out[out.len().saturating_sub(WINDOW)..];
        let first = out.len().min(WINDOW - self.wnext);
        self.window[self.wnext..self.wnext + first].copy_from_slice(&out[..first]);
        let rest = &out[first..];
        self.window[..rest.len()].copy_from_slice(rest);
        self.wnext = (self.wnext + out.len()) % WINDOW;
    }

    fn run(
        &mut self,
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        let damaged = |what: &'static str, at: usize| Err(Error::new(ErrorKind::Damaged, what, at));
        loop {
            match self.mode {
                Mode::Header => {
                    if !self.need(3, input, ip) {
                        return Ok(());
                    }
                    self.last_block = self.take(1) == 1;
                    match self.take(2) {
                        0 => {
                            let skip = self.nbits % 8;
                            self.take(skip);
                            self.mode = Mode::StoredHeader;
                        }
                        1 => {
                            self.fixed = true;
                            self.mode = Mode::Codes;
                        }
                        2 => self.mode = Mode::Dynamic,
                        _ => return damaged("a block has the reserved type 3", *ip),
                    }
                }
                Mode::StoredHeader => {
                    if !self.need(32, input, ip) {
                        return Ok(());
                    }
                    let len = self.take(16);
                    let nlen = self.take(16);
                    if len != !nlen & 0xffff {
                        return damaged(
                            "a stored block's length does not match its complement",
                            *ip,
                        );
                    }
                    self.mode = Mode::Stored(len);
                }
                Mode::Stored(mut left) => {
                    while left > 0 && self.nbits >= 8 && *op < out.len() {
                        out[*op] = self.take(8) as u8;
                        *op += 1;
                        left -= 1;
                    }
                    let n = (left as usize).min(input.len() - *ip).min(out.len() - *op);
                    out[*op..*op + n].copy_from_slice(&input[*ip..*ip + n]);
                    *op += n;
                    *ip += n;
                    left -= n as u32;
                    if left > 0 {
                        self.mode = Mode::Stored(left);
                        return Ok(());
                    }
                    self.end_block();
                }
                Mode::Dynamic => {
                    if !self.need(14, input, ip) {
                        return Ok(());
                    }
                    self.hlit = self.take(5) as usize + 257;
                    self.hdist = self.take(5) as usize + 1;
                    self.hclen = self.take(4) as usize + 4;
                    if self.hlit > 286 || self.hdist > 30 {
                        return damaged(
                            "a block declares more than 286 literal or 30 distance codes",
                            *ip,
                        );
                    }
                    self.have = 0;
                    self.lens[..19].fill(0);
                    self.mode = Mode::CodeLengthLengths;
                }
                Mode::CodeLengthLengths => {
                    while self.have < self.hclen {
                        if !self.need(3, input, ip) {
                            return Ok(());
                        }
                        self.lens[CL_ORDER[self.have]] = self.take(3) as u8;
                        self.have += 1;
                    }
                    let lens = self.lens;
                    if let Err(what) = build(&lens[..19], CL_BITS, Tree::CodeLengths, &mut self.cl)
                    {
                        return damaged(what, *ip);
                    }
                    self.have = 0;
                    self.mode = Mode::CodeLengths;
                }
                Mode::CodeLengths => {
                    let n = self.hlit + self.hdist;
                    let cl = std::mem::take(&mut self.cl);
                    let r = self.code_lengths(&cl, n, input, ip);
                    self.cl = cl;
                    if !r? {
                        return Ok(());
                    }
                    if self.lens[256] == 0 {
                        return damaged("a block has no end-of-block code", *ip);
                    }
                    let lens = self.lens;
                    if let Err(what) =
                        build(&lens[..self.hlit], LIT_BITS, Tree::Literals, &mut self.lit)
                    {
                        return damaged(what, *ip);
                    }
                    let dist = &lens[self.hlit..self.hlit + self.hdist];
                    if let Err(what) = build(dist, DIST_BITS, Tree::Distances, &mut self.dist) {
                        return damaged(what, *ip);
                    }
                    self.fixed = false;
                    self.mode = Mode::Codes;
                }
                Mode::Codes => {
                    // The tables leave self while the loops change it.
                    let own_lit = std::mem::take(&mut self.lit);
                    let own_dist = std::mem::take(&mut self.dist);
                    let (lit, dist): (&[u32], &[u32]) = if self.fixed {
                        let f = fixed();
                        (&f.lit, &f.dist)
                    } else {
                        (&own_lit, &own_dist)
                    };
                    let r = self.codes(lit, dist, input, ip, out, op);
                    self.lit = own_lit;
                    self.dist = own_dist;
                    if r? {
                        return Ok(());
                    }
                }
                Mode::Copy => {
                    self.copy(out, op);
                    if self.copy_len > 0 {
                        return Ok(());
                    }
                    self.mode = Mode::Codes;
                }
                Mode::Done => return Ok(()),
            }
        }
    }

    /// Reads code lengths until there are `n` (`true`) or the input runs
    /// out (`false`); each code with its extra bits is read whole or not
    /// at all.
    fn code_lengths(
        &mut self,
        cl: &[u32],
        n: usize,
        input: &[u8],
        ip: &mut usize,
    ) -> Result<bool, Error> {
        let damaged = |what: &'static str, at: usize| Err(Error::new(ErrorKind::Damaged, what, at));
        while self.have < n {
            let saved = (self.bits, self.nbits, *ip);
            let Some(e) = self.symbol(cl, CL_BITS, input, ip)? else {
                return Ok(false);
            };
            let sym = e_value(e);
            let (extra, add) = match sym {
                16 => (2, 3),
                17 => (3, 3),
                18 => (7, 11),
                _ => {
                    self.lens[self.have] = sym as u8;
                    self.have += 1;
                    continue;
                }
            };
            if !self.need(extra, input, ip) {
                (self.bits, self.nbits, *ip) = saved;
                return Ok(false);
            }
            let count = self.take(extra) as usize + add;
            let value = if sym == 16 {
                if self.have == 0 {
                    return damaged("a length repeats before any length was given", *ip);
                }
                self.lens[self.have - 1]
            } else {
                0
            };
            if self.have + count > n {
                return damaged("code lengths run past the number of codes", *ip);
            }
            self.lens[self.have..self.have + count].fill(value);
            self.have += count;
        }
        Ok(true)
    }

    fn end_block(&mut self) {
        self.mode = if self.last_block {
            Mode::Done
        } else {
            Mode::Header
        };
    }

    #[inline(always)]
    fn pull(&mut self, input: &[u8], ip: &mut usize) -> bool {
        match input.get(*ip) {
            Some(&b) => {
                self.bits |= u64::from(b) << self.nbits;
                self.nbits += 8;
                *ip += 1;
                true
            }
            None => false,
        }
    }

    /// At least `n` bits in the buffer, or `false` when the input runs
    /// out, with nothing taken from it: a field is read whole or not at
    /// all, so the bytes of one left unread are the caller's to pass
    /// again.
    #[inline(always)]
    fn need(&mut self, n: u32, input: &[u8], ip: &mut usize) -> bool {
        if self.nbits >= n {
            return true;
        }
        let saved = (self.bits, self.nbits, *ip);
        while self.nbits < n {
            if !self.pull(input, ip) {
                (self.bits, self.nbits, *ip) = saved;
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        let v = (self.bits & ((1u64 << n) - 1)) as u32;
        self.bits >>= n;
        self.nbits -= n;
        v
    }

    /// The history available: the window, then `out[..op]`.
    #[inline(always)]
    fn history(&self, op: usize) -> u64 {
        self.total.min(WINDOW as u64) + op as u64
    }

    /// Copies as much of the pending match as fits.
    fn copy(&mut self, out: &mut [u8], op: &mut usize) {
        let n = self.copy_len.min(out.len() - *op);
        copy_match(&self.window, self.wnext, out, *op, self.copy_dist, n);
        *op += n;
        self.copy_len -= n;
    }

    /// Literals and matches until the block ends (`false`) or the input
    /// or the room runs out (`true`).
    fn codes(
        &mut self,
        lit: &[u32],
        dist: &[u32],
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<bool, Error> {
        loop {
            self.fast(lit, dist, input, ip, out, op)?;
            if self.mode != Mode::Codes {
                return Ok(false);
            }
            match self.careful(lit, dist, input, ip, out, op)? {
                None if self.mode == Mode::Codes => {}
                None => return Ok(false),
                Some(_) => return Ok(true),
            }
        }
    }

    /// The fast loop: one refill of the bit buffer per symbol, no checks
    /// for input or room inside.
    #[inline(always)]
    fn fast(
        &mut self,
        lit: &[u32],
        dist: &[u32],
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        let mut bits = self.bits;
        let mut nbits = self.nbits;
        let mut i = *ip;
        let mut o = *op;
        let lmask = (1u64 << LIT_BITS) - 1;
        let dmask = (1u64 << DIST_BITS) - 1;
        let result = loop {
            if i + FAST_IN > input.len() || o + FAST_OUT > out.len() {
                break Ok(());
            }
            // Refill to at least 56 bits. Bits above `nbits` are the
            // next input bits or zero, so the overlapping read is safe.
            let word = u64::from_le_bytes(input[i..i + 8].try_into().expect("8 bytes"));
            bits |= word << nbits;
            let add = (63 - nbits) >> 3;
            i += add as usize;
            nbits += add * 8;

            let mut e = lit[(bits & lmask) as usize];
            if e_kind(e) == SUBTABLE {
                bits >>= LIT_BITS;
                nbits -= LIT_BITS;
                e = lit[e_value(e) as usize + (bits & ((1 << e_extra(e)) - 1)) as usize];
            }
            let len = e_len(e);
            bits >>= len;
            nbits -= len;
            match e_kind(e) {
                LITERAL => {
                    out[o] = e_value(e) as u8;
                    o += 1;
                    // Up to two more literals fit in the bits left.
                    for _ in 0..2 {
                        let e2 = lit[(bits & lmask) as usize];
                        if e_kind(e2) != LITERAL {
                            break;
                        }
                        let len = e_len(e2);
                        bits >>= len;
                        nbits -= len;
                        out[o] = e_value(e2) as u8;
                        o += 1;
                    }
                    continue;
                }
                BASE => {}
                END => {
                    self.end_block();
                    break Ok(());
                }
                _ => break Err("a literal or length code is not in its table"),
            }
            let extra = e_extra(e);
            let length = e_value(e) as usize + (bits & ((1 << extra) - 1)) as usize;
            bits >>= extra;
            nbits -= extra;

            let mut d = dist[(bits & dmask) as usize];
            if e_kind(d) == SUBTABLE {
                bits >>= DIST_BITS;
                nbits -= DIST_BITS;
                d = dist[e_value(d) as usize + (bits & ((1 << e_extra(d)) - 1)) as usize];
            }
            if e_kind(d) != BASE {
                break Err("a distance code is not in its table");
            }
            let len = e_len(d);
            bits >>= len;
            nbits -= len;
            let extra = e_extra(d);
            let distance = e_value(d) as usize + (bits & ((1 << extra) - 1)) as usize;
            bits >>= extra;
            nbits -= extra;
            if distance <= o {
                fast_copy(out, o, distance, length);
            } else {
                if distance as u64 > self.history(o) {
                    break Err("a match reaches back before the start of the data");
                }
                copy_match(&self.window, self.wnext, out, o, distance, length);
            }
            o += length;
        };
        // The refills leave the next input bits above `nbits`; everything
        // else (a stored block's bytes copied straight from the input, the
        // careful loop's one-byte pulls) expects zeros there.
        self.bits = bits & ((1u64 << nbits) - 1);
        self.nbits = nbits;
        *ip = i;
        *op = o;
        result.map_err(|what| Error::new(ErrorKind::Damaged, what, i))
    }

    /// The careful loop, for the last bytes of input or room: each symbol
    /// is decoded whole or not at all. `Some` says what ran out.
    fn careful(
        &mut self,
        lit: &[u32],
        dist: &[u32],
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<Option<Short>, Error> {
        loop {
            if *ip + FAST_IN <= input.len() && *op + FAST_OUT <= out.len() {
                return Ok(None);
            }
            let saved = (self.bits, self.nbits, *ip);
            let restore = |s: &mut Self, ip: &mut usize| {
                s.bits = saved.0;
                s.nbits = saved.1;
                *ip = saved.2;
            };
            let Some(e) = self.symbol(lit, LIT_BITS, input, ip)? else {
                restore(self, ip);
                return Ok(Some(Short::Input));
            };
            match e_kind(e) {
                LITERAL => {
                    if *op == out.len() {
                        restore(self, ip);
                        return Ok(Some(Short::Output));
                    }
                    out[*op] = e_value(e) as u8;
                    *op += 1;
                    continue;
                }
                END => {
                    self.end_block();
                    return Ok(None);
                }
                _ => {}
            }
            let extra = e_extra(e);
            if !self.need(extra, input, ip) {
                restore(self, ip);
                return Ok(Some(Short::Input));
            }
            let length = e_value(e) as usize + self.take(extra) as usize;
            let Some(d) = self.symbol(dist, DIST_BITS, input, ip)? else {
                restore(self, ip);
                return Ok(Some(Short::Input));
            };
            if e_kind(d) != BASE {
                return Err(Error::new(
                    ErrorKind::Damaged,
                    "a distance code is not in its table",
                    *ip,
                ));
            }
            let extra = e_extra(d);
            if !self.need(extra, input, ip) {
                restore(self, ip);
                return Ok(Some(Short::Input));
            }
            let distance = e_value(d) as usize + self.take(extra) as usize;
            if distance as u64 > self.history(*op) {
                return Err(Error::new(
                    ErrorKind::Damaged,
                    "a match reaches back before the start of the data",
                    *ip,
                ));
            }
            self.copy_len = length;
            self.copy_dist = distance;
            self.copy(out, op);
            if self.copy_len > 0 {
                self.mode = Mode::Copy;
                return Ok(Some(Short::Output));
            }
        }
    }

    /// Decodes one code, pulling input as it needs: `None` if the input
    /// runs out first. An entry that is not a literal, length or distance
    /// (or the end of a block) is an error.
    fn symbol(
        &mut self,
        table: &[u32],
        bits: u32,
        input: &[u8],
        ip: &mut usize,
    ) -> Result<Option<u32>, Error> {
        loop {
            let p = table[(self.bits & ((1 << bits) - 1)) as usize];
            // The entry, the bits it takes, and the bits that choose it.
            let (e, len, chosen_by) = if e_kind(p) == SUBTABLE {
                let sub = e_extra(p);
                let e =
                    table[e_value(p) as usize + ((self.bits >> bits) & ((1 << sub) - 1)) as usize];
                (e, bits + e_len(e), bits + sub)
            } else {
                (p, e_len(p), bits)
            };
            if e_kind(e) != INVALID {
                if len <= self.nbits {
                    self.take(len);
                    return Ok(Some(e));
                }
            } else if self.nbits >= chosen_by {
                return Err(Error::new(
                    ErrorKind::Damaged,
                    "a code is not in its table",
                    *ip,
                ));
            }
            if !self.pull(input, ip) {
                return Ok(None);
            }
        }
    }
}

/// Copies a match that lies within `out`, with room for 16 bytes past
/// it: 16 or 8 bytes at a time when the distance allows; when it is
/// shorter, the pattern is written out once and then copied from a
/// multiple of its length at least 8 back.
#[inline(always)]
fn fast_copy(out: &mut [u8], at: usize, dist: usize, len: usize) {
    let from = at - dist;
    if dist >= 16 {
        let mut k = 0;
        while k < len {
            let w: [u8; 16] = out[from + k..from + k + 16].try_into().expect("16 bytes");
            out[at + k..at + k + 16].copy_from_slice(&w);
            k += 16;
        }
    } else if dist >= 8 {
        let mut k = 0;
        while k < len {
            let w: [u8; 8] = out[from + k..from + k + 8].try_into().expect("8 bytes");
            out[at + k..at + k + 8].copy_from_slice(&w);
            k += 8;
        }
    } else if dist == 1 {
        let w = [out[from]; 16];
        let mut k = 0;
        while k < len {
            out[at + k..at + k + 16].copy_from_slice(&w);
            k += 16;
        }
    } else {
        for k in 0..8 {
            out[at + k] = out[from + k];
        }
        // dist * ceil(8 / dist): at least 8, at most dist + 8 back.
        let step = dist * 8usize.div_ceil(dist);
        let mut k = 8;
        while k < len {
            let w: [u8; 8] = out[at + k - step..at + k - step + 8]
                .try_into()
                .expect("8 bytes");
            out[at + k..at + k + 8].copy_from_slice(&w);
            k += 8;
        }
    }
}

/// Copies `len` bytes from `dist` back to `out[at..]`: from the window
/// (whose next write is at `wnext`) for what lies before `out`, then
/// within `out`, overlapping as deflate means it to.
#[inline(always)]
fn copy_match(window: &[u8], wnext: usize, out: &mut [u8], at: usize, dist: usize, len: usize) {
    let mut at = at;
    let mut len = len;
    if dist > at {
        let back = dist - at;
        let n = back.min(len);
        let start = (wnext + WINDOW - back) % WINDOW;
        let first = n.min(WINDOW - start);
        out[at..at + first].copy_from_slice(&window[start..start + first]);
        out[at + first..at + n].copy_from_slice(&window[..n - first]);
        at += n;
        len -= n;
        if len == 0 {
            return;
        }
    }
    let from = at - dist;
    if dist >= len {
        out.copy_within(from..from + len, at);
    } else if dist == 1 {
        let b = out[from];
        out[at..at + len].fill(b);
    } else {
        // Overlapping: the pattern of `dist` bytes repeats. Copy it in
        // growing pieces, each one copy of what is already written.
        let mut done = 0;
        let mut piece = dist;
        while done < len {
            let n = piece.min(len - done);
            out.copy_within(from..from + n, at + done);
            done += n;
            piece = done + dist;
        }
    }
}

/// Decompresses a whole raw deflate stream that holds at most `limit`
/// bytes. The stream must end where the input does.
///
/// ```
/// let data = giong_flate::deflate(b"a line\na line\n", 1);
/// assert_eq!(giong_flate::inflate(&data, 1024).unwrap(), b"a line\na line\n");
/// ```
pub fn inflate(input: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let mut d = Inflate::new();
    let mut out = Vec::new();
    let read = inflate_into(&mut d, input, &mut out, limit)?;
    if read != input.len() {
        return Err(Error::new(
            ErrorKind::TrailingData,
            "bytes follow the end of the deflate data",
            read,
        ));
    }
    Ok(out)
}

/// Decodes a whole stream from the start of `input`, appending to `out`
/// (at most `limit` bytes): the bytes of input it took.
pub(crate) fn inflate_into(
    d: &mut Inflate,
    input: &[u8],
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<usize, Error> {
    let start = out.len();
    let mut read = 0;
    loop {
        let have = out.len() - start;
        if have >= limit {
            // Full: anything more is too much.
            let mut probe = [0u8; 1];
            let step = d.decompress(&input[read..], &mut probe)?;
            read += step.read;
            if step.written > 0 {
                return Err(Error::new(
                    ErrorKind::TooLarge,
                    "the data inflates past the limit",
                    read,
                ));
            }
            if d.is_done() {
                return Ok(read);
            }
            if step.read == 0 {
                return Err(Error::new(
                    ErrorKind::Truncated,
                    "the deflate data ends early",
                    read,
                ));
            }
            continue;
        }
        let want = (input.len() - read)
            .saturating_mul(4)
            .clamp(4096, 1 << 20)
            .min(limit - have);
        let len = out.len();
        out.resize(len + want, 0);
        let step = d.decompress(&input[read..], &mut out[len..])?;
        out.truncate(len + step.written);
        read += step.read;
        if d.is_done() {
            return Ok(read);
        }
        if step.read == 0 && step.written == 0 {
            return Err(Error::new(
                ErrorKind::Truncated,
                "the deflate data ends early",
                read,
            ));
        }
    }
}
