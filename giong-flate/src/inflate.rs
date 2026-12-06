//! Raw deflate decoding (RFC 1951), in steps: the input and the output
//! come in pieces of any size, and the decoder keeps the last 32 KiB it
//! wrote, which later matches may copy from.
//!
//! The design follows libdeflate's: Huffman codes are decoded through
//! tables indexed by the next bits of input (a first table for the short
//! codes and small second tables for the long ones), each entry saying
//! how many bits to drop, extra bits included, so that one shift and one
//! subtraction consume a symbol. A fast loop runs while at least 16 bytes
//! of input and 290 bytes of room are left: it refills a 64-bit bit
//! buffer with one unaligned read and no branch, looks up the next entry
//! before it copies a match, and takes up to three literals per refill.
//! Near the ends of the input or the output a careful loop takes over,
//! which can stop and resume anywhere.
//!
//! When the whole output goes into one growing buffer ([`inflate`], and
//! zlib's and gzip's whole-buffer functions), the decoder writes straight
//! into it: matches copy from the bytes already written, and the 32 KiB
//! window is not kept.

use std::sync::OnceLock;

use crate::error::{Error, ErrorKind};

/// Bits of the first lookup table for literals and lengths, and for
/// distances: codes up to this long take one lookup, longer ones two.
const LIT_BITS: u32 = 11;
const DIST_BITS: u32 = 8;
/// The code-length code has codes of up to 7 bits: one table.
const CL_BITS: u32 = 7;

/// The most entries a table can need, second tables included (zlib's
/// `enough` for 288 symbols, 11 bits, codes up to 15 bits; and for 32
/// symbols, 8 bits).
const LIT_ENOUGH: usize = 2342;
const DIST_ENOUGH: usize = 402;
const CL_ENOUGH: usize = 1 << CL_BITS;

/// The window: how far back a match may reach.
pub(crate) const WINDOW: usize = 32 * 1024;

/// The longest match.
const MAX_MATCH: usize = 258;

/// The fast loop's needs: input for two 8-byte refills, and room for the
/// longest match plus the overshoot of a copy 16 bytes at a time (and
/// three literals before it).
const FAST_IN: usize = 16;
const FAST_OUT: usize = MAX_MATCH + 32;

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
//   bits 0..8    bits of input to drop for it: the code (after the first
//                table, for an entry of a second table) and its extra
//                bits; for a pointer to a second table, the first
//                table's bits
//   bits 8..12   the code's own length, where the extra bits start; for
//                a pointer, the index bits of the second table
//   bit 12       a pointer to a second table
//   bit 13       the end of the block
//   bit 15       exceptional: a pointer, the end of a block, or no code
//                (an entry with only this bit set drops nothing)
//   bits 16..31  the base length or distance, the code-length symbol, or
//                where the second table starts
//
// A literal entry (bit 31) is laid out differently:
//   bits 0..8    bits to drop: its code's length
//   bits 8..16   the literal
//
// Literals are the sign bit, so the test is one instruction; dropping a
// symbol is `bits >>= entry` (a shift takes the low 6 bits) and
// `nbits -= entry`, whose low byte stays right whatever the high bits do.
const LITERAL: u32 = 1 << 31;
const EXCEPTIONAL: u32 = 1 << 15;
const POINTER: u32 = 1 << 12;
const END: u32 = 1 << 13;
const INVALID: u32 = EXCEPTIONAL;

#[inline(always)]
const fn literal(code_len: u32, byte: u32) -> u32 {
    LITERAL | byte << 8 | code_len
}

#[inline(always)]
const fn base(code_len: u32, extra: u32, value: u32) -> u32 {
    value << 16 | code_len << 8 | (code_len + extra)
}

#[inline(always)]
const fn end(code_len: u32) -> u32 {
    EXCEPTIONAL | END | code_len
}

#[inline(always)]
const fn pointer(bits: u32, sub_bits: u32, start: u32) -> u32 {
    EXCEPTIONAL | POINTER | start << 16 | sub_bits << 8 | bits
}

#[inline(always)]
fn is_literal(e: u32) -> bool {
    (e as i32) < 0
}

/// The value field: a base, a symbol or where a second table starts.
#[inline(always)]
fn value(e: u32) -> usize {
    ((e >> 16) & 0x7fff) as usize
}

/// The bits an entry drops.
#[inline(always)]
fn drops(e: u32) -> u32 {
    e & 0xff
}

/// The code's own length (or a pointer's second-table bits).
#[inline(always)]
fn code_len(e: u32) -> u32 {
    (e >> 8) & 0xf
}

/// The extra bits of a length or distance entry, from the bit buffer as
/// it was before the entry was dropped.
#[inline(always)]
fn extra(saved: u64, e: u32) -> usize {
    ((saved & !u64::MAX.wrapping_shl(drops(e))) >> code_len(e)) as usize
}

/// Which code a table is for: they differ in what an incomplete code may
/// be and in what their symbols mean.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tree {
    CodeLengths,
    Literals,
    Distances,
}

impl Tree {
    /// The entry of `sym` for a code `len` bits long.
    fn entry(self, sym: usize, len: u32) -> u32 {
        match self {
            Tree::CodeLengths => base(len, 0, sym as u32),
            Tree::Literals => match sym {
                0..=255 => literal(len, sym as u32),
                256 => end(len),
                257..=285 => base(len, LEN_EXTRA[sym - 257].into(), LEN_BASE[sym - 257].into()),
                _ => INVALID,
            },
            Tree::Distances => match sym {
                0..=29 => base(len, DIST_EXTRA[sym].into(), DIST_BASE[sym].into()),
                _ => INVALID,
            },
        }
    }
}

fn reverse(code: u32, len: u32) -> u32 {
    code.reverse_bits() >> (32 - len)
}

/// Builds the lookup table of the canonical Huffman code with these
/// lengths (RFC 1951 section 3.2.2) into `table`, whose first `1 << bits`
/// entries are the first table and the rest room for second tables.
fn build(lens: &[u8], bits: u32, tree: Tree, table: &mut [u32]) -> Result<(), &'static str> {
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
    let used: usize = count.iter().map(|&c| usize::from(c)).sum();
    if left > 0 {
        // An incomplete code: only a distance or literal code with a
        // single code of one bit may be (zlib's rule); the code-length
        // code never.
        let single = used == 1 && count[1] == 1;
        if tree == Tree::CodeLengths || !(single || used == 0) {
            return Err("a Huffman code leaves codes unused");
        }
    }
    let size = 1usize << bits;
    // Symbols in canonical order (by length, then by symbol), sorted by
    // counting.
    let mut offs = [0u16; 16];
    for len in 1..16 {
        offs[len] = offs[len - 1] + count[len - 1];
    }
    let mut sorted = [0u16; 288];
    for (sym, &l) in lens.iter().enumerate() {
        if l != 0 {
            sorted[usize::from(offs[usize::from(l)])] = sym as u16;
            offs[usize::from(l)] += 1;
        }
    }
    let sorted = &sorted[..used];
    // Each symbol's code and length, in that order: the codes count up,
    // and shift left as the length grows.
    let mut lens_sorted = [0u8; 288];
    {
        let mut k = 0;
        for len in 1..16u8 {
            for _ in 0..count[usize::from(len)] {
                lens_sorted[k] = len;
                k += 1;
            }
        }
    }
    // The first table, short codes first: the entries for codes up to
    // `len` bits long fill its first `1 << len` entries, which are then
    // doubled for the next length (a code of `len` bits repeats every
    // `1 << len` entries). Entries no code reaches stay invalid.
    table[..2].fill(INVALID);
    let mut filled = 1u32;
    let mut code = 0u32;
    let mut prev_len = 0u32;
    let mut i = 0;
    while i < used {
        let len = u32::from(lens_sorted[i]);
        if len > bits {
            break;
        }
        code <<= len - prev_len;
        prev_len = len;
        while filled < len {
            table.copy_within(..1 << filled, 1 << filled);
            filled += 1;
        }
        table[reverse(code, len) as usize] = tree.entry(usize::from(sorted[i]), len);
        code += 1;
        i += 1;
    }
    while filled < bits {
        table.copy_within(..1 << filled, 1 << filled);
        filled += 1;
    }
    let mut next_free = size;
    while i < used {
        let len = u32::from(lens_sorted[i]);
        code <<= len - prev_len;
        prev_len = len;
        // Long codes sharing their first `bits` bits go in one second
        // table, as wide as the longest of them needs.
        let prefix = code >> (len - bits);
        let mut j = i;
        let mut max = len;
        {
            let (mut c, mut pl) = (code, len);
            while j < used {
                let l = u32::from(lens_sorted[j]);
                c <<= l - pl;
                pl = l;
                if c >> (l - bits) != prefix {
                    break;
                }
                max = max.max(l);
                c += 1;
                j += 1;
            }
        }
        let sub = max - bits;
        let start = next_free;
        if start + (1 << sub) > table.len() {
            return Err("a Huffman code needs more table than any valid code");
        }
        next_free += 1 << sub;
        table[start..next_free].fill(INVALID);
        table[reverse(prefix, bits) as usize] = pointer(bits, sub, start as u32);
        while i < j {
            let len = u32::from(lens_sorted[i]);
            code <<= len - prev_len;
            prev_len = len;
            let rest = len - bits;
            let e = tree.entry(usize::from(sorted[i]), rest);
            let mut at = reverse(code & ((1 << rest) - 1), rest) as usize;
            while at < 1 << sub {
                table[start + at] = e;
                at += 1 << rest;
            }
            code += 1;
            i += 1;
        }
    }
    Ok(())
}

struct Fixed {
    lit: Box<[u32; LIT_ENOUGH]>,
    dist: Box<[u32; DIST_ENOUGH]>,
}

fn fixed() -> &'static Fixed {
    static FIXED: OnceLock<Fixed> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut lens = [0u8; 288];
        lens[..144].fill(8);
        lens[144..256].fill(9);
        lens[256..280].fill(7);
        lens[280..].fill(8);
        let mut lit = Box::new([INVALID; LIT_ENOUGH]);
        build(&lens, LIT_BITS, Tree::Literals, &mut lit[..]).expect("the fixed code is complete");
        let mut dist = Box::new([INVALID; DIST_ENOUGH]);
        build(&[5; 32], DIST_BITS, Tree::Distances, &mut dist[..])
            .expect("the fixed code is complete");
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
    /// Empty until the first output of a call is kept.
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

/// Why the fast loop stopped.
enum Exit {
    /// Too little input or room left.
    Room,
    /// The block ended.
    End,
    /// A match that starts before the output: `(length, distance)`.
    Window(usize, usize),
    /// Damaged data.
    Bad(&'static str),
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
            window: Box::default(),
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
        if out.is_empty() {
            return;
        }
        if self.window.is_empty() {
            // Allocated on first use: whole-buffer decoding never needs it.
            self.window = vec![0; WINDOW].into_boxed_slice();
        }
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
                    self.cl.resize(CL_ENOUGH, INVALID);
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
                    self.lit.resize(LIT_ENOUGH, INVALID);
                    self.dist.resize(DIST_ENOUGH, INVALID);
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
                    let (lit, dist): (&[u32; LIT_ENOUGH], &[u32; DIST_ENOUGH]) = if self.fixed {
                        let f = fixed();
                        (&f.lit, &f.dist)
                    } else {
                        (
                            own_lit[..].try_into().expect("built to its size"),
                            own_dist[..].try_into().expect("built to its size"),
                        )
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
            let Some((_, sym)) = self.symbol(cl, CL_BITS, input, ip)? else {
                return Ok(false);
            };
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

    /// The history before `out` that matches may reach: the window.
    #[inline(always)]
    fn window_have(&self) -> usize {
        self.total.min(WINDOW as u64) as usize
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
        lit: &[u32; LIT_ENOUGH],
        dist: &[u32; DIST_ENOUGH],
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<bool, Error> {
        loop {
            if *ip + FAST_IN <= input.len() && *op + FAST_OUT <= out.len() {
                self.fast(lit, dist, input, ip, out, op)?;
                if self.mode != Mode::Codes {
                    return Ok(false);
                }
            }
            match self.careful(lit, dist, input, ip, out, op)? {
                None if self.mode == Mode::Codes => {}
                None => return Ok(false),
                Some(_) => return Ok(true),
            }
        }
    }

    /// The fast loop: no checks for input or room inside a symbol, one
    /// refill without a branch for up to three literals or one length.
    /// Runs while `FAST_IN` bytes of input and `FAST_OUT` of room are
    /// left.
    #[inline(never)]
    fn fast(
        &mut self,
        lit: &[u32; LIT_ENOUGH],
        dist: &[u32; DIST_ENOUGH],
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        const LMASK: u64 = (1 << LIT_BITS) - 1;
        const DMASK: u64 = (1 << DIST_BITS) - 1;
        let mut bits = self.bits;
        // Only the low byte counts (see the entry layout).
        let mut nbits = self.nbits;
        let mut i = *ip;
        let mut o = *op;
        // The loop runs while `i <= in_last` and `o <= out_last`; the
        // caller checked that it may start.
        let in_last = input.len() - FAST_IN;
        let out_last = out.len() - FAST_OUT;

        // Refills the buffer to 56 to 63 bits. Bits above the count are
        // the next input bits or zero, so the overlapping read is safe;
        // `i` moves past the whole bytes taken in.
        macro_rules! refill {
            () => {
                let word = u64::from_le_bytes(input[i..i + 8].try_into().expect("8 bytes"));
                bits |= word.wrapping_shl(nbits);
                i += 7 - ((nbits as usize >> 3) & 7);
                nbits |= 56;
            };
        }
        macro_rules! drop_bits {
            ($e:expr) => {
                bits = bits.wrapping_shr($e);
                nbits = nbits.wrapping_sub($e);
            };
        }

        // The entry for the next symbol is always looked up ahead.
        refill!();
        let mut e = lit[(bits & LMASK) as usize];
        let exit = loop {
            if i > in_last || o > out_last {
                break Exit::Room;
            }
            refill!();
            let mut saved = bits;
            drop_bits!(e);
            if is_literal(e) {
                // Up to two more literals fit in the bits left: a code in
                // the first table takes at most 11.
                out[o] = (e >> 8) as u8;
                o += 1;
                e = lit[(bits & LMASK) as usize];
                if is_literal(e) {
                    drop_bits!(e);
                    out[o] = (e >> 8) as u8;
                    o += 1;
                    e = lit[(bits & LMASK) as usize];
                    if is_literal(e) {
                        drop_bits!(e);
                        out[o] = (e >> 8) as u8;
                        o += 1;
                        e = lit[(bits & LMASK) as usize];
                    }
                }
                continue;
            }
            if e & EXCEPTIONAL != 0 {
                if e & POINTER != 0 {
                    // A long code: its second table, by the next bits.
                    let sub = code_len(e);
                    e = lit[value(e) + (bits & ((1 << sub) - 1)) as usize];
                    saved = bits;
                    drop_bits!(e);
                    if is_literal(e) {
                        out[o] = (e >> 8) as u8;
                        o += 1;
                        e = lit[(bits & LMASK) as usize];
                        continue;
                    }
                }
                if e & EXCEPTIONAL != 0 {
                    if e & END != 0 {
                        break Exit::End;
                    }
                    break Exit::Bad("a literal or length code is not in its table");
                }
            }
            // A length, then its distance. The length took at most 20
            // bits of the 56 the refill gave, a distance in the first
            // table takes at most 21, and 11 are left for the next
            // lookup; a distance in a second table (up to 28 bits) needs
            // a refill first.
            let length = value(e) + extra(saved, e);
            let mut d = dist[(bits & DMASK) as usize];
            if d & EXCEPTIONAL != 0 {
                if d & POINTER == 0 {
                    break Exit::Bad("a distance code is not in its table");
                }
                refill!();
                let sub = code_len(d);
                drop_bits!(d);
                d = dist[value(d) + (bits & ((1 << sub) - 1)) as usize];
                if d & EXCEPTIONAL != 0 {
                    break Exit::Bad("a distance code is not in its table");
                }
            }
            saved = bits;
            drop_bits!(d);
            let distance = value(d) + extra(saved, d);
            e = lit[(bits & LMASK) as usize];
            if distance > o {
                // From the window, or too far: outside the loop.
                break Exit::Window(length, distance);
            }
            fast_copy(out, o, distance, length);
            o += length;
        };
        // The refills leave the next input bits above the count;
        // everything else (a stored block's bytes copied straight from the
        // input, the careful loop's one-byte pulls) expects zeros there.
        let nbits = nbits & 0xff;
        self.bits = bits & ((1u64 << nbits) - 1);
        self.nbits = nbits;
        *ip = i;
        *op = o;
        match exit {
            Exit::Room => Ok(()),
            Exit::End => {
                self.end_block();
                Ok(())
            }
            Exit::Window(length, distance) => {
                if distance > o + self.window_have() {
                    return Err(Error::new(
                        ErrorKind::Damaged,
                        "a match reaches back before the start of the data",
                        i,
                    ));
                }
                // The copy the careful way, then back to the codes.
                self.copy_len = length;
                self.copy_dist = distance;
                self.mode = Mode::Copy;
                Ok(())
            }
            Exit::Bad(what) => Err(Error::new(ErrorKind::Damaged, what, i)),
        }
    }

    /// The careful loop, for the last bytes of input or room: each symbol
    /// is decoded whole or not at all. `Some` says what ran out.
    fn careful(
        &mut self,
        lit: &[u32; LIT_ENOUGH],
        dist: &[u32; DIST_ENOUGH],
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
            let Some((e, v)) = self.symbol(lit, LIT_BITS, input, ip)? else {
                restore(self, ip);
                return Ok(Some(Short::Input));
            };
            if is_literal(e) {
                if *op == out.len() {
                    restore(self, ip);
                    return Ok(Some(Short::Output));
                }
                out[*op] = v as u8;
                *op += 1;
                continue;
            }
            if e & END != 0 {
                self.end_block();
                return Ok(None);
            }
            let length = v;
            let Some((_, distance)) = self.symbol(dist, DIST_BITS, input, ip)? else {
                restore(self, ip);
                return Ok(Some(Short::Input));
            };
            if distance > *op + self.window_have() {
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

    /// Decodes one symbol with its extra bits, pulling input as it needs:
    /// `None` if the input runs out first. Gives the entry and its value:
    /// the literal's byte, the length, distance or code-length symbol.
    /// Bits that no code starts with are an error.
    fn symbol(
        &mut self,
        table: &[u32],
        bits: u32,
        input: &[u8],
        ip: &mut usize,
    ) -> Result<Option<(u32, usize)>, Error> {
        loop {
            let b = self.bits;
            let p = table[(b & ((1 << bits) - 1)) as usize];
            // The entry, the bits before it, and the bits that choose it.
            let (e, prefix, chosen_by) = if !is_literal(p) && p & POINTER != 0 {
                let sub = code_len(p);
                let e = table[value(p) + ((b >> bits) & ((1 << sub) - 1)) as usize];
                (e, bits, bits + sub)
            } else {
                (p, 0, bits)
            };
            if e != INVALID {
                let total = prefix + drops(e);
                if total <= self.nbits {
                    let saved = b >> prefix;
                    self.bits >>= total;
                    self.nbits -= total;
                    let v = if is_literal(e) {
                        ((e >> 8) & 0xff) as usize
                    } else if e & END != 0 {
                        0
                    } else {
                        value(e) + extra(saved, e)
                    };
                    return Ok(Some((e, v)));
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

/// Copies a match that lies within `out`, with room for 32 bytes past
/// it. The first 32 bytes are copied whatever the length (most matches
/// are shorter), 16 or 8 bytes at a time when the distance allows; when
/// it is shorter, the pattern is written out once and then copied from a
/// multiple of its length at least 8 back.
#[inline(always)]
fn fast_copy(out: &mut [u8], at: usize, dist: usize, len: usize) {
    let from = at - dist;
    if dist >= 16 {
        // One bounds check for the first 32 bytes: within `r`, the source
        // starts at 0 and the destination at `dist`.
        let r = &mut out[from..][..dist + 32];
        let w: [u8; 16] = r[..16].try_into().expect("16 bytes");
        r[dist..dist + 16].copy_from_slice(&w);
        let w: [u8; 16] = r[16..32].try_into().expect("16 bytes");
        r[dist + 16..dist + 32].copy_from_slice(&w);
        if len > 32 {
            copy_rest(out, from, at, len, 16);
        }
    } else if dist >= 8 {
        let r = &mut out[from..][..dist + 32];
        for k in 0..4 {
            let w: [u8; 8] = r[k * 8..k * 8 + 8].try_into().expect("8 bytes");
            r[dist + k * 8..dist + k * 8 + 8].copy_from_slice(&w);
        }
        if len > 32 {
            copy_rest(out, from, at, len, 8);
        }
    } else if dist == 1 {
        let w = [out[from]; 32];
        out[at..at + 32].copy_from_slice(&w);
        if len > 32 {
            let mut k = 32;
            while k < len {
                out[at + k..at + k + 16].copy_from_slice(&w[..16]);
                k += 16;
            }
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

/// The rest of a long match past its first 32 bytes, `step` (8 or 16,
/// at most the distance) bytes at a time.
#[inline(never)]
fn copy_rest(out: &mut [u8], from: usize, at: usize, len: usize, step: usize) {
    let dist = at - from;
    let mut k = 32;
    if dist >= 32 {
        // 32 bytes a round, each round's source written before it.
        while k < len {
            let r = &mut out[from + k..][..dist + 32];
            let w: [u8; 16] = r[..16].try_into().expect("16 bytes");
            r[dist..dist + 16].copy_from_slice(&w);
            let w: [u8; 16] = r[16..32].try_into().expect("16 bytes");
            r[dist + 16..dist + 32].copy_from_slice(&w);
            k += 32;
        }
        return;
    }
    while k < len {
        if step == 16 {
            let w: [u8; 16] = out[from + k..from + k + 16].try_into().expect("16 bytes");
            out[at + k..at + k + 16].copy_from_slice(&w);
        } else {
            let w: [u8; 8] = out[from + k..from + k + 8].try_into().expect("8 bytes");
            out[at + k..at + k + 8].copy_from_slice(&w);
        }
        k += step;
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
    let read = inflate_into(&mut d, input, &mut out, limit, 0)?;
    if read != input.len() {
        return Err(Error::new(
            ErrorKind::TrailingData,
            "bytes follow the end of the deflate data",
            read,
        ));
    }
    Ok(out)
}

/// Decodes a whole stream from the start of `input` (the decoder starts
/// over), appending to `out` at most `limit` bytes: the bytes of input it
/// took. `hint` is the size the caller expects, or 0.
///
/// The output goes straight into `out`, which grows as it needs: matches
/// copy from what is already there and the window is not kept, so the
/// decoder is only good for [`Inflate::reset`] afterwards.
pub(crate) fn inflate_into(
    d: &mut Inflate,
    input: &[u8],
    out: &mut Vec<u8>,
    limit: usize,
    hint: usize,
) -> Result<usize, Error> {
    d.reset();
    let start = out.len();
    // One byte past the limit: filling it means too much.
    let cap = limit.saturating_add(1);
    let first = if hint > 0 {
        // Room for the fast loop to the end. The hint comes with the data
        // (gzip's trailer), so it is held to what the input could inflate
        // to: deflate expands at most 1032 times.
        hint.min(input.len().saturating_mul(1032))
            .saturating_add(FAST_OUT)
    } else {
        input.len().saturating_mul(4).max(4096)
    }
    .min(cap);
    if out.capacity() == 0 {
        // A fresh buffer comes zeroed from the allocator (large ones as
        // fresh pages), without writing the zeros.
        *out = vec![0; first];
    } else {
        out.resize(start + first, 0);
    }
    let mut ip = 0;
    let mut op = 0;
    loop {
        d.run(input, &mut ip, &mut out[start..], &mut op)?;
        if d.is_done() {
            break;
        }
        let len = out.len() - start;
        if op < len {
            return Err(Error::new(
                ErrorKind::Truncated,
                "the deflate data ends early",
                ip - (d.nbits / 8) as usize,
            ));
        }
        if len >= cap {
            return Err(Error::new(
                ErrorKind::TooLarge,
                "the data inflates past the limit",
                ip - (d.nbits / 8) as usize,
            ));
        }
        // Twice the room, or more when the input read so far says the
        // rest inflates further: each growth copies and zeroes.
        let guess =
            (op as u128 * input.len() as u128 / ip.max(1) as u128).min(usize::MAX as u128) as usize;
        let next = len.saturating_mul(2).max(guess.saturating_add(guess / 8));
        out.resize(start + next.min(cap), 0);
    }
    // Whole bytes still in the bit buffer are not the stream's.
    let back = (d.nbits / 8) as usize;
    ip -= back;
    d.nbits %= 8;
    d.bits &= (1u64 << d.nbits) - 1;
    if op > limit {
        return Err(Error::new(
            ErrorKind::TooLarge,
            "the data inflates past the limit",
            ip,
        ));
    }
    out.truncate(start + op);
    d.total = op as u64;
    Ok(ip)
}
