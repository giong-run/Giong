//! Raw deflate decoding (RFC 1951), in steps: the input and the output
//! come in pieces of any size, and the decoder keeps the last 32 KiB it
//! wrote, which later matches may copy from.
//!
//! The design follows libdeflate's: Huffman codes are decoded through
//! tables indexed by the next bits of input (a first table for the short
//! codes and small second tables for the long ones), each entry saying
//! how many bits to drop, extra bits included, so that one shift and one
//! subtraction consume a symbol. As in libdeflate 1.27, one entry of the
//! literal and length table can hold two literals, or a literal and a
//! short length, when their codes fit in its 12 bits together. A fast
//! loop runs while at least 32 bytes of input and 311 bytes of room are
//! left: it refills a 64-bit bit buffer with one unaligned read and no
//! branch, takes up to three entries of literals per refill, looks up the
//! next entry before it copies a match, and copies matches 8 or 16 bytes
//! at a time (a repeated pattern for distances under 8).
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
/// Twelve bits leave room in one entry for two short codes: two literals,
/// or a literal and a short length.
const LIT_BITS: u32 = 12;
const DIST_BITS: u32 = 8;
/// The code-length code has codes of up to 7 bits: one table.
const CL_BITS: u32 = 7;

/// The most entries a table can need, second tables included (zlib's
/// `enough` for 288 symbols, 12 bits, codes up to 15 bits; and for 32
/// symbols, 8 bits).
const LIT_ENOUGH: usize = 4382;
const DIST_ENOUGH: usize = 402;
const CL_ENOUGH: usize = 1 << CL_BITS;

/// The window: how far back a match may reach.
pub(crate) const WINDOW: usize = 32 * 1024;

/// The longest match.
const MAX_MATCH: usize = 258;

/// The fast loop's needs. Input: a refill reads 8 bytes and moves at most
/// 7 on, and an iteration refills at most twice before it checks again.
/// Room: four literals, then a literal and the longest match, and what a
/// match copy may write past its end.
const FAST_IN: usize = 16;
const COPY_OVERRUN: usize = 48;
const FAST_OUT: usize = 5 + MAX_MATCH + COPY_OVERRUN;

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

// A table entry, in a u32 (libdeflate's layout, from its 1.27):
//
// A length, a distance or a code-length symbol:
//   bits 0..5    bits of input to drop for it: the code (after the first
//                table, for an entry of a second table) and its extra bits
//   bits 8..12   the code's own length, where the extra bits start
//   bits 16..31  the base length or distance, or the code-length symbol
//
// One literal, or two whose codes fit in the first table's bits together
// (bit 31 set; tested first, since bit 15 is a literal's low bit):
//   bits 0..5    bits to drop: the code, or both codes
//   bit 12       two literals
//   bits 15..23  the literal, bits 23..31 the second one (or 0)
//
// A literal and then a length whose base is at most 115 (lengths of 3 to
// 130), both codes in the first table's bits: as a length, with
//   bit 13       a literal comes first
//   bits 16..23  the base length
//   bits 23..31  the literal
//
// The end of the block, a pointer to a second table, or no code at all
// (bit 15 set):
//   bits 0..5    bits to drop: the code, or for a pointer the first
//                table's bits; nothing for no code
//   bits 8..12   for a pointer, the index bits of the second table
//   bit 13       the end of the block
//   bit 14       a pointer, bits 16..31 where the second table starts
//
// Dropping a symbol is `bits >>= entry` (a shift takes the low 6 bits) and
// `nbits -= entry`, whose low byte stays right whatever the high bits do.
// Bit 12 is clear wherever bits 8..12 are read, so `& 0x1f` reads them.
const LITERAL: u32 = 1 << 31;
const EXCEPTIONAL: u32 = 1 << 15;
const POINTER: u32 = 1 << 14;
const END: u32 = 1 << 13;
const LIT_LENGTH: u32 = 1 << 13;
const DOUBLE: u32 = 1 << 12;
const INVALID: u32 = EXCEPTIONAL;
/// The room left for output below which a block's literal and length
/// table gets no two-symbol entries.
const PAIRS_MIN_ROOM: usize = 8192;
/// The largest base length a literal can share an entry with.
const SHORT_LENGTH: u32 = 115;

#[inline(always)]
const fn literal(code_len: u32, byte: u32) -> u32 {
    LITERAL | byte << 15 | code_len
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

/// The value field of a length, distance, code-length or pointer entry: a
/// base, a symbol or where a second table starts.
#[inline(always)]
fn value(e: u32) -> usize {
    (e >> 16) as usize
}

/// The bits an entry drops.
#[inline(always)]
fn drops(e: u32) -> u32 {
    e & 0x1f
}

/// The code's own length (or a pointer's second-table bits).
#[inline(always)]
fn code_len(e: u32) -> u32 {
    (e >> 8) & 0x1f
}

/// The (first) literal of a literal entry.
#[inline(always)]
fn first_literal(e: u32) -> u32 {
    (e >> 15) & 0xff
}

/// The extra bits of a length or distance entry, from the bit buffer as
/// it was before the entry was dropped.
#[inline(always)]
fn extra(saved: u64, e: u32) -> usize {
    (((saved as u32) & 1u32.wrapping_shl(e).wrapping_sub(1)) >> code_len(e)) as usize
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

/// The bytes with their bits reversed: x86 has no instruction for it.
const REVERSED: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = (i as u8).reverse_bits();
        i += 1;
    }
    t
};

/// A code of `len` bits (at most 16) with its bits reversed.
fn reverse(code: u32, len: u32) -> u32 {
    let r = u32::from(REVERSED[(code & 0xff) as usize]) << 8
        | u32::from(REVERSED[((code >> 8) & 0xff) as usize]);
    r >> (16 - len)
}

/// Builds the lookup table of the canonical Huffman code with these
/// lengths (RFC 1951 section 3.2.2) into `table`, whose first `1 << bits`
/// entries are the first table and the rest room for second tables.
///
/// `pairs` asks for two-symbol entries in a literal and length table.
fn build(
    lens: &[u8],
    bits: u32,
    tree: Tree,
    pairs: bool,
    table: &mut [u32],
) -> Result<(), &'static str> {
    // One copy for each code, which the compiler specializes.
    match (tree, pairs) {
        (Tree::Literals, true) => build_code(lens, bits, Tree::Literals, true, table),
        (Tree::Literals, false) => build_code(lens, bits, Tree::Literals, false, table),
        (Tree::Distances, _) => build_code(lens, bits, Tree::Distances, false, table),
        (Tree::CodeLengths, _) => build_code(lens, bits, Tree::CodeLengths, false, table),
    }
}

#[inline(always)]
fn build_code(
    lens: &[u8],
    bits: u32,
    tree: Tree,
    pairs: bool,
    table: &mut [u32],
) -> Result<(), &'static str> {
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
    //
    // Two-symbol entries are made the same way, libdeflate's: those whose
    // codes total `len` bits are written once the table is `1 << len`
    // entries long, at `second code << first length | first code`
    // (reversed codes), over the first symbol's entry; doubling repeats
    // them. Their codes are shorter, so all of them are known by then.
    let mut short = if tree == Tree::Literals && pairs {
        Some(ShortCodes::new())
    } else {
        None
    };
    table[..2].fill(INVALID);
    let mut code = 0u32;
    let mut prev_len = 0u32;
    let mut i = 0;
    for len in 1..=bits {
        if len > 1 {
            table.copy_within(..1 << (len - 1), 1 << (len - 1));
        }
        if let Some(short) = &mut short {
            short.start(len);
        }
        while i < used && u32::from(lens_sorted[i]) == len {
            code <<= len - prev_len;
            prev_len = len;
            let sym = usize::from(sorted[i]);
            let e = tree.entry(sym, len);
            let at = reverse(code, len);
            table[at as usize] = e;
            if let Some(short) = &mut short {
                if len < bits {
                    short.add(len, at, e);
                }
            }
            code += 1;
            i += 1;
        }
        if let Some(short) = &short {
            short.fill(table, len);
        }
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

/// The codes of a literal and length code short enough to be half of a
/// two-symbol entry, by length, in the order they come: literals, and
/// lengths whose base is at most 115. Each is its reversed code and its
/// single entry.
struct ShortCodes {
    lits: [(u16, u32); 256],
    n_lits: usize,
    lit_range: [(u16, u16); LIT_BITS as usize],
    lengths: [(u16, u32); 24],
    n_lengths: usize,
    length_range: [(u16, u16); LIT_BITS as usize],
}

impl ShortCodes {
    fn new() -> Self {
        ShortCodes {
            lits: [(0, 0); 256],
            n_lits: 0,
            lit_range: [(0, 0); LIT_BITS as usize],
            lengths: [(0, 0); 24],
            n_lengths: 0,
            length_range: [(0, 0); LIT_BITS as usize],
        }
    }

    /// Codes of `len` bits come next.
    fn start(&mut self, len: u32) {
        if let Some(r) = self.lit_range.get_mut(len as usize) {
            *r = (self.n_lits as u16, self.n_lits as u16);
            self.length_range[len as usize] = (self.n_lengths as u16, self.n_lengths as u16);
        }
    }

    fn add(&mut self, len: u32, at: u32, e: u32) {
        let len = len as usize;
        if is_literal(e) {
            self.lits[self.n_lits] = (at as u16, e);
            self.n_lits += 1;
            self.lit_range[len].1 = self.n_lits as u16;
        } else if e & EXCEPTIONAL == 0 && value(e) <= SHORT_LENGTH as usize {
            self.lengths[self.n_lengths] = (at as u16, e);
            self.n_lengths += 1;
            self.length_range[len].1 = self.n_lengths as u16;
        }
    }

    /// Writes every two-symbol entry whose codes total `total` bits into
    /// the first `1 << total` entries of `table`.
    fn fill(&self, table: &mut [u32], total: u32) {
        let table = &mut table[..1 << total];
        for l1 in 1..total {
            let l2 = (total - l1) as usize;
            let (a, b) = self.lit_range[l1 as usize];
            if a == b {
                continue;
            }
            let firsts = &self.lits[usize::from(a)..usize::from(b)];
            let (c, d) = self.lit_range[l2];
            for &(c2, e2) in &self.lits[usize::from(c)..usize::from(d)] {
                let base = DOUBLE | first_literal(e2) << 23 | total;
                let row = usize::from(c2) << l1;
                for &(c1, e1) in firsts {
                    table[row | usize::from(c1)] = (e1 & !0x1f) | base;
                }
            }
            // A length's extra bits follow its code, so they are found
            // `total` bits in, and dropped with both codes.
            let (c, d) = self.length_range[l2];
            for &(c2, e2) in &self.lengths[usize::from(c)..usize::from(d)] {
                let base = LIT_LENGTH
                    | (value(e2) as u32) << 16
                    | total << 8
                    | (total + drops(e2) - code_len(e2));
                let row = usize::from(c2) << l1;
                for &(c1, e1) in firsts {
                    table[row | usize::from(c1)] = base | first_literal(e1) << 23;
                }
            }
        }
    }
}

/// How many two-symbol entries a literal and length code with these
/// lengths has: a literal and then a literal or a short length, whose
/// codes fit in the first table together.
fn pair_entries(lens: &[u8]) -> usize {
    let mut lits = [0usize; LIT_BITS as usize];
    let mut lengths = [0usize; LIT_BITS as usize];
    for (sym, &l) in lens.iter().enumerate() {
        let l = usize::from(l);
        if l == 0 || l >= LIT_BITS as usize {
            continue;
        }
        if sym < 256 {
            lits[l] += 1;
        } else if sym > 256 && usize::from(LEN_BASE[sym - 257]) <= SHORT_LENGTH as usize {
            lengths[l] += 1;
        }
    }
    let mut n = 0;
    for l1 in 1..LIT_BITS as usize {
        for l2 in 1..=LIT_BITS as usize - l1 {
            n += lits[l1] * (lits[l2] + lengths[l2]);
        }
    }
    n
}

/// The lookup tables of a block's literal and length code and of its
/// distance code, side by side: one pointer reaches both.
struct Tables {
    lit: [u32; LIT_ENOUGH],
    dist: [u32; DIST_ENOUGH],
}

impl Tables {
    /// Zeros, which the allocator hands out without a copy through the
    /// stack: `build` writes every entry a lookup can reach before it is
    /// read.
    fn new() -> Box<Self> {
        Box::new(Tables {
            lit: [0; LIT_ENOUGH],
            dist: [0; DIST_ENOUGH],
        })
    }
}

fn fixed() -> &'static Tables {
    static FIXED: OnceLock<Box<Tables>> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut lens = [0u8; 288];
        lens[..144].fill(8);
        lens[144..256].fill(9);
        lens[256..280].fill(7);
        lens[280..].fill(8);
        let mut t = Tables::new();
        build(&lens, LIT_BITS, Tree::Literals, false, &mut t.lit)
            .expect("the fixed code is complete");
        build(&[5; 32], DIST_BITS, Tree::Distances, false, &mut t.dist)
            .expect("the fixed code is complete");
        t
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
    /// The current block's tables, allocated with its first dynamic
    /// block.
    tables: Option<Box<Tables>>,
    /// Whether the block uses the fixed code (`tables` is then not
    /// used).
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
            tables: None,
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
                    if let Err(what) =
                        build(&lens[..19], CL_BITS, Tree::CodeLengths, false, &mut self.cl)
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
                    // Two-symbol entries make the table slower to build:
                    // only a block with room to run the fast loop a while
                    // gains from them (libdeflate's rule, 8 KiB), and only
                    // if there are not too many of them for that room.
                    let room = out.len() - *op;
                    let pairs =
                        room >= PAIRS_MIN_ROOM && pair_entries(&lens[..self.hlit]) * 8 <= room;
                    let t = self.tables.get_or_insert_with(Tables::new);
                    if let Err(what) = build(
                        &lens[..self.hlit],
                        LIT_BITS,
                        Tree::Literals,
                        pairs,
                        &mut t.lit,
                    ) {
                        return damaged(what, *ip);
                    }
                    let dist = &lens[self.hlit..self.hlit + self.hdist];
                    if let Err(what) = build(dist, DIST_BITS, Tree::Distances, false, &mut t.dist) {
                        return damaged(what, *ip);
                    }
                    self.fixed = false;
                    self.mode = Mode::Codes;
                }
                Mode::Codes => {
                    // The tables leave self while the loops change it.
                    let own = self.tables.take();
                    let t = if self.fixed {
                        fixed()
                    } else {
                        own.as_deref().expect("built with the block's header")
                    };
                    let r = self.codes(t, input, ip, out, op);
                    self.tables = own;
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
            // A code (7 bits at most) and its extra bits (7) from the
            // buffer when they are surely there, else symbol by symbol.
            if self.nbits < 14 {
                self.top_up(input, ip);
            }
            let sym = if self.nbits >= 14 {
                let e = cl[(self.bits & ((1 << CL_BITS) - 1)) as usize];
                if e == INVALID {
                    return damaged("a code is not in its table", *ip);
                }
                self.take(drops(e));
                value(e)
            } else {
                let Some((_, sym)) = self.symbol(cl, CL_BITS, input, ip)? else {
                    return Ok(false);
                };
                sym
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

    /// Fills the bit buffer with as many whole bytes as fit, from one
    /// 8-byte read, when 8 bytes of input are left; bits above the count
    /// stay zero. Bytes taken in and not used are given back at the end
    /// of the call.
    #[inline(always)]
    fn top_up(&mut self, input: &[u8], ip: &mut usize) {
        if let Some(b) = input.get(*ip..*ip + 8) {
            let word = u64::from_le_bytes(b.try_into().expect("8 bytes"));
            let n = (63 - self.nbits) / 8;
            self.bits |= (word & ((1u64 << (8 * n)) - 1)) << self.nbits;
            self.nbits += 8 * n;
            *ip += n as usize;
        }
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
        self.top_up(input, ip);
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
        t: &Tables,
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<bool, Error> {
        loop {
            if *ip + FAST_IN <= input.len() && *op + FAST_OUT <= out.len() {
                self.fast(t, input, ip, out, op)?;
                if self.mode != Mode::Codes {
                    return Ok(false);
                }
            }
            match self.careful(t, input, ip, out, op)? {
                None if self.mode == Mode::Codes => {}
                None => return Ok(false),
                Some(_) => return Ok(true),
            }
        }
    }

    /// The fast loop, compiled twice on x86-64: with BMI2 where the
    /// processor has it (as libdeflate does), plain everywhere else.
    fn fast(
        &mut self,
        t: &Tables,
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
            && !plain_only()
        {
            // SAFETY: `fast_bmi2` is the safe `fast_loop` compiled with
            // BMI1 and BMI2, and the processor has both: checked just
            // above. Nothing else about it is unsafe.
            #[allow(unsafe_code)]
            return unsafe { self.fast_bmi2(t, input, ip, out, op) };
        }
        self.fast_plain(t, input, ip, out, op)
    }

    #[inline(never)]
    fn fast_plain(
        &mut self,
        t: &Tables,
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        self.fast_loop(t, input, ip, out, op)
    }

    /// The fast loop with BMI2's shifts and bit extraction (`shlx`, `shrx`,
    /// `bzhi`), which take the shift count in any register and leave the
    /// flags alone: fewer instructions per symbol, and fewer registers
    /// held for the count. About 4% faster on the Silesia corpus.
    ///
    /// # Safety
    ///
    /// The processor must have BMI1 and BMI2.
    #[cfg(target_arch = "x86_64")]
    #[allow(unsafe_code)]
    #[target_feature(enable = "bmi1,bmi2")]
    #[inline(never)]
    unsafe fn fast_bmi2(
        &mut self,
        t: &Tables,
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        self.fast_loop(t, input, ip, out, op)
    }

    /// The fast loop, libdeflate's: no checks for input or room inside an
    /// iteration, which refills the bit buffer without a branch, takes up
    /// to three entries of literals (each one or two) or a match, and
    /// looks the next entry up before it copies the match. Runs while
    /// `FAST_IN` bytes of input and `FAST_OUT` of room are left. Safe
    /// Rust; inlined into its two compiled copies.
    #[inline(always)]
    fn fast_loop(
        &mut self,
        t: &Tables,
        input: &[u8],
        ip: &mut usize,
        out: &mut [u8],
        op: &mut usize,
    ) -> Result<(), Error> {
        const LMASK: u64 = (1 << LIT_BITS) - 1;
        const DMASK: u64 = (1 << DIST_BITS) - 1;
        // The most bits a distance takes: from the first table, and in
        // all.
        const DIST_FAST_MAX: u32 = DIST_BITS + 13;
        const DIST_MAX: u32 = 15 + 13;
        let mut bits = self.bits;
        // Only the low byte counts (see the entry layout).
        let mut nbits = self.nbits;
        let i = *ip;
        let mut o = *op;
        // The caller checked that the loop may start.
        let (Some(in_last), Some(out_last)) = (
            input.len().checked_sub(FAST_IN),
            out.len().checked_sub(FAST_OUT),
        ) else {
            return Ok(());
        };
        if i > in_last {
            return Ok(());
        }
        // The input not yet taken into the bit buffer: a slice rather
        // than an index and a bound, fewer registers in the loop.
        let mut rest = &input[i..];

        // Refills the buffer to 56 to 63 bits from the next input bytes,
        // taking the whole bytes it filled from `rest`. Bits above the count are the next input bits, so all
        // 64 can be looked at.
        macro_rules! refill {
            () => {
                let word = u64::from_le_bytes(rest[..8].try_into().expect("8 bytes"));
                bits |= word.wrapping_shl(nbits);
                rest = &rest[7 - ((nbits as usize >> 3) & 7)..];
                nbits |= 56;
            };
        }
        macro_rules! drop_bits {
            ($e:expr) => {
                bits = bits.wrapping_shr($e);
                nbits = nbits.wrapping_sub($e);
            };
        }
        // Writes one or two literals at `w[$k..]`: two bytes, the second
        // kept only for two.
        macro_rules! put_literals {
            ($w:expr, $k:expr, $e:expr) => {
                $w[$k..$k + 2].copy_from_slice(&(($e >> 15) as u16).to_le_bytes());
                $k += 1 + (($e >> 12) & 1) as usize;
            };
        }

        // A symbol that is not a literal of the first table, its entry
        // `e` dropped: a long code, the end of the block, or a length and
        // its distance. `$after` says literals came first in this
        // iteration, taking up to 24 bits of the refill.
        macro_rules! not_literal {
            ($e:ident, $rest:ident, $saved:expr, $after:expr) => {
                if $e & EXCEPTIONAL != 0 {
                    if $e & END != 0 {
                        break Exit::End;
                    }
                    if $e & POINTER == 0 {
                        break Exit::Bad("a literal or length code is not in its table");
                    }
                    // A long code: its second table, by the next bits.
                    let sub = code_len($e);
                    $e = t.lit[value($e) + (bits & ((1 << sub) - 1)) as usize];
                    $saved = bits;
                    drop_bits!($e);
                    if is_literal($e) {
                        out[o] = first_literal($e) as u8;
                        o += 1;
                        $e = t.lit[(bits & LMASK) as usize];
                        continue;
                    }
                    if $e & EXCEPTIONAL != 0 {
                        if $e & END != 0 {
                        break Exit::End;
                        }
                        break Exit::Bad("a literal or length code is not in its table");
                    }
                }
                // A length, after a literal when bit 13 says so: the
                // literal is written either way and kept only then (a
                // match copy overwrites it otherwise), and the base is 7
                // bits wide then.
                let has_lit = ($e >> 13) & 1;
                // At most four literals came before it in this iteration,
                // and one with it. Saying so lets the compiler see that the
                // writes below stay within the room, without the length of
                // `out`.
                let at = o + has_lit as usize;
                if at > out_last + 5 {
                    break Exit::Bad("the fast loop ran past its room");
                }
                out[o] = ($e >> 23) as u8;
                o = at;
                let length =
                    (($e >> 16) & (has_lit.wrapping_sub(1) | 0x7f)) as usize + extra($saved, $e);
                // Its distance: a refill first when too few bits may be
                // left. With no literals before, the length took at most
                // 20 bits, and 21 for a distance from the first table and
                // 12 for the next lookup are left.
                let mut d = t.dist[(bits & DMASK) as usize];
                if d & EXCEPTIONAL != 0 {
                    if d & POINTER == 0 {
                        break Exit::Bad("a distance code is not in its table");
                    }
                    if (nbits as u8 as u32) < DIST_MAX + LIT_BITS {
                        refill!();
                    }
                    drop_bits!(DIST_BITS);
                    d = t.dist[value(d) + (bits & ((1 << code_len(d)) - 1)) as usize];
                    if d & EXCEPTIONAL != 0 {
                        break Exit::Bad("a distance code is not in its table");
                    }
                } else if $after && (nbits as u8 as u32) < DIST_FAST_MAX + LIT_BITS {
                    refill!();
                }
                $saved = bits;
                drop_bits!(d);
                let distance = value(d) + extra($saved, d);
                $e = t.lit[(bits & LMASK) as usize];
                if distance > o {
                    // From the window, or too far: outside the loop.
                    break Exit::Window(length, distance);
                }
                fast_copy(out, o, distance, length);
                o += length;
            };
        }

        // The entry for the next symbol is always looked up ahead. Each
        // iteration starts with a refill, after which 56 bits can be
        // taken: three entries of literals (12 bits each) and the next
        // lookup, or a length (20 with its extra bits), a distance from
        // the first table (21) and the next lookup (12).
        refill!();
        let mut e = t.lit[(bits & LMASK) as usize];
        let exit = loop {
            if rest.len() < FAST_IN || o > out_last {
                break Exit::Room;
            }
            refill!();
            let mut saved = bits;
            drop_bits!(e);
            if is_literal(e) {
                let w: &mut [u8; 6] = (&mut out[o..o + 6]).try_into().expect("6 bytes");
                let mut n = 0;
                put_literals!(w, n, e);
                e = t.lit[(bits & LMASK) as usize];
                saved = bits;
                drop_bits!(e);
                if is_literal(e) {
                    put_literals!(w, n, e);
                    e = t.lit[(bits & LMASK) as usize];
                    saved = bits;
                    drop_bits!(e);
                    if is_literal(e) {
                        put_literals!(w, n, e);
                        o += n;
                        e = t.lit[(bits & LMASK) as usize];
                        continue;
                    }
                }
                o += n;
                not_literal!(e, rest, saved, true);
            } else {
                not_literal!(e, rest, saved, false);
            }
        };
        // The refills leave the next input bits above the count;
        // everything else (a stored block's bytes copied straight from the
        // input, the careful loop's one-byte pulls) expects zeros there.
        let i = input.len() - rest.len();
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
        t: &Tables,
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
            let Some((kind, v)) = self.symbol(&t.lit, LIT_BITS, input, ip)? else {
                restore(self, ip);
                return Ok(Some(Short::Input));
            };
            match kind {
                Kind::Literal => {
                    if *op == out.len() {
                        restore(self, ip);
                        return Ok(Some(Short::Output));
                    }
                    out[*op] = v as u8;
                    *op += 1;
                    continue;
                }
                Kind::End => {
                    self.end_block();
                    return Ok(None);
                }
                Kind::Value => {}
            }
            let length = v;
            let Some((_, distance)) = self.symbol(&t.dist, DIST_BITS, input, ip)? else {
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
    /// `None` if the input runs out first. Gives what it is and its value:
    /// the literal's byte, the length, distance or code-length symbol. An
    /// entry of two symbols gives its first, a literal (its code's length
    /// is the block's, in `lens`). Bits that no code starts with are an
    /// error.
    fn symbol(
        &mut self,
        table: &[u32],
        bits: u32,
        input: &[u8],
        ip: &mut usize,
    ) -> Result<Option<(Kind, usize)>, Error> {
        if self.nbits < 28 {
            self.top_up(input, ip);
        }
        loop {
            let b = self.bits;
            let p = table[(b & ((1 << bits) - 1)) as usize];
            // The entry, the bits before it, and the bits that choose it.
            let (e, prefix, chosen_by) =
                if !is_literal(p) && p & EXCEPTIONAL != 0 && p & POINTER != 0 {
                    let sub = code_len(p);
                    let e = table[value(p) + ((b >> bits) & ((1 << sub) - 1)) as usize];
                    (e, bits, bits + sub)
                } else {
                    (p, 0, bits)
                };
            if e != INVALID {
                let (kind, len, v) = if is_literal(e) {
                    let lit = first_literal(e);
                    let len = if e & DOUBLE != 0 {
                        u32::from(self.lens[lit as usize])
                    } else {
                        drops(e)
                    };
                    (Kind::Literal, len, lit as usize)
                } else if e & EXCEPTIONAL != 0 {
                    (Kind::End, drops(e), 0)
                } else if e & LIT_LENGTH != 0 {
                    let lit = e >> 23;
                    (
                        Kind::Literal,
                        u32::from(self.lens[lit as usize]),
                        lit as usize,
                    )
                } else {
                    (Kind::Value, drops(e), 0)
                };
                let total = prefix + len;
                if total <= self.nbits {
                    let saved = b >> prefix;
                    self.bits >>= total;
                    self.nbits -= total;
                    let v = if kind == Kind::Value {
                        value(e) + extra(saved, e)
                    } else {
                        v
                    };
                    return Ok(Some((kind, v)));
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

/// What a decoded symbol is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Literal,
    End,
    /// A length, a distance or a code-length symbol.
    Value,
}

/// Copies a match that lies within `out`, with `COPY_OVERRUN` bytes of
/// room past it. Most matches are short, so the first 48 bytes are copied
/// whatever the length, 16 or 8 at a time when the distance allows, or as
/// the pattern of a shorter distance repeated in a 16-byte word and stored
/// at a stride of whole patterns; a longer match goes on out of line.
#[inline(always)]
fn fast_copy(out: &mut [u8], at: usize, dist: usize, len: usize) {
    // Within `r`, the source starts at 0 and the destination at `dist`.
    // The fast loop's room covers it, which the compiler can see.
    let r = &mut out[at - dist..at + 48];
    if dist >= 16 {
        copy16(r, 0, dist);
        copy16(r, 16, dist);
        copy16(r, 32, dist);
        if len > 48 {
            copy_long(out, at, dist, len, 48);
        }
    } else if dist >= 8 {
        for k in 0..6 {
            copy8(r, k * 8, dist);
        }
        if len > 48 {
            copy_long(out, at, dist, len, 48);
        }
    } else {
        let w = pattern(r, dist);
        let step = 16 - 16 % dist;
        r[dist..dist + 16].copy_from_slice(&w);
        r[dist + step..dist + step + 16].copy_from_slice(&w);
        if len > 2 * step {
            copy_long(out, at, dist, len, 2 * step);
        }
    }
}

/// The first `dist` bytes of `r` (under 16) repeated over 16 bytes; the
/// bytes past them are not written yet and are masked off.
#[inline(always)]
fn pattern(r: &[u8], dist: usize) -> [u8; 16] {
    if dist == 1 {
        return [r[0]; 16];
    }
    let x = u128::from_le_bytes(r[..16].try_into().expect("16 bytes"));
    let mut p = x & ((1u128 << (8 * dist)) - 1);
    let mut have = dist;
    while have < 16 {
        p |= p << (8 * have);
        have *= 2;
    }
    p.to_le_bytes()
}

/// The rest of a match from `done` bytes in, `COPY_OVERRUN` bytes of
/// room past it.
#[inline(never)]
fn copy_long(out: &mut [u8], at: usize, dist: usize, len: usize, done: usize) {
    let r = &mut out[at - dist..at + len + COPY_OVERRUN];
    let mut j = done;
    if dist >= 16 {
        while j < len {
            copy16(r, j, dist);
            copy16(r, j + 16, dist);
            j += 32;
        }
    } else if dist >= 8 {
        while j < len {
            copy8(r, j, dist);
            copy8(r, j + 8, dist);
            j += 16;
        }
    } else {
        // `done` is a whole number of patterns.
        let w = pattern(r, dist);
        let step = 16 - 16 % dist;
        while j < len {
            r[dist + j..dist + j + 16].copy_from_slice(&w);
            j += step;
        }
    }
}

#[inline(always)]
fn copy16(r: &mut [u8], from: usize, dist: usize) {
    let w: [u8; 16] = r[from..from + 16].try_into().expect("16 bytes");
    r[from + dist..from + dist + 16].copy_from_slice(&w);
}

#[inline(always)]
fn copy8(r: &mut [u8], from: usize, dist: usize) {
    let w: [u8; 8] = r[from..from + 8].try_into().expect("8 bytes");
    r[from + dist..from + dist + 8].copy_from_slice(&w);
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
        // Most data deflates to between a third and an eighth of its
        // size. A fresh buffer comes zeroed from the allocator, and large
        // ones as pages that cost nothing until written, so room to spare
        // here is cheaper than growing later.
        input.len().saturating_mul(8).max(4096)
    }
    .min(cap);
    let fresh = out.capacity() == 0;
    if fresh {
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
        // Room for what the input read so far says the whole inflates to,
        // and an eighth more. Each growth zeroes the new room, so room
        // never used costs time: doubling is kept for while less than half
        // the input has been read, and the guess is still rough.
        let guess =
            (op as u128 * input.len() as u128 / ip.max(1) as u128).min(usize::MAX as u128) as usize;
        let least = if ip < input.len() / 2 {
            len.saturating_mul(2)
        } else {
            len.saturating_add(len / 8)
        };
        let next = least.max(guess.saturating_add(guess / 8));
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
    if fresh && out.capacity() / 2 > out.len() {
        // Room to spare given back: shrinking a block in place does not
        // copy it.
        out.shrink_to_fit();
    }
    d.total = op as u64;
    Ok(ip)
}

/// Whether to keep to the plain fast loop: never, outside the tests.
#[cfg(all(target_arch = "x86_64", not(test)))]
#[inline(always)]
fn plain_only() -> bool {
    false
}

/// Whether this test thread asked for the plain fast loop, so that both
/// copies are tested on a processor with BMI2.
#[cfg(all(target_arch = "x86_64", test))]
fn plain_only() -> bool {
    tests::PLAIN.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(super) static PLAIN: Cell<bool> = const { Cell::new(false) };
    }

    /// Both copies of the fast loop decode the same streams to the same
    /// bytes: every level, text and binary, whole and in small pieces.
    #[test]
    fn both_fast_loops_decode_alike() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut text = Vec::new();
        while text.len() < 300_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let word =
                ["deflate ", "gzip ", "zlib ", "giong ", "{\"id\": ", "42, "][(seed % 6) as usize];
            text.extend_from_slice(word.as_bytes());
            text.push((seed >> 40) as u8);
        }
        for level in [0u8, 1, 2, 6, 9] {
            let packed = crate::deflate(&text, level);
            for plain in [false, true] {
                PLAIN.with(|p| p.set(plain));
                assert_eq!(
                    inflate(&packed, text.len()).unwrap(),
                    text,
                    "level {level} plain {plain}"
                );
                let mut d = Inflate::new();
                let mut out = vec![0u8; text.len()];
                let (mut ip, mut op) = (0, 0);
                while !d.is_done() {
                    let end = (ip + 1000).min(packed.len());
                    let s = d.decompress(&packed[ip..end], &mut out[op..]).unwrap();
                    ip += s.read;
                    op += s.written;
                }
                assert_eq!(out, text, "level {level} plain {plain}, in pieces");
            }
        }
        PLAIN.with(|p| p.set(false));
    }

    /// `fast_copy` against a byte-at-a-time copy, for every distance up
    /// to 70 and every length deflate allows, over random bytes: the
    /// match's bytes must come out right, and nothing before it may
    /// change (bytes past it are scratch the loop overwrites later).
    #[test]
    fn fast_copy_matches_a_byte_copy() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for dist in 1..=70usize {
            for len in 3..=MAX_MATCH {
                let at = 80;
                let size = at + len + COPY_OVERRUN.max(48);
                let start: Vec<u8> = (0..size).map(|_| next()).collect();
                let mut want = start.clone();
                for j in 0..len {
                    want[at + j] = want[at + j - dist];
                }
                let mut got = start.clone();
                fast_copy(&mut got, at, dist, len);
                assert_eq!(&got[..at + len], &want[..at + len], "dist {dist} len {len}");
            }
        }
    }
}
