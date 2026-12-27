//! HPACK, the header compression of HTTP/2 (RFC 7541).
//!
//! [`Decoder`] reads the header blocks a peer sends, [`Encoder`] writes
//! ours. Each keeps the dynamic table of its direction. Both are strict:
//! anything RFC 7541 does not allow is a [`Error`], which HTTP/2 turns into
//! a connection error of type `COMPRESSION_ERROR`.

pub(crate) mod huffman;
mod huffman_codes;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;

/// The static table (RFC 7541, Appendix A): index 1 is the first entry.
#[rustfmt::skip]
const STATIC: [(&str, &str); 61] = [
    (":authority", ""), (":method", "GET"), (":method", "POST"), (":path", "/"),
    (":path", "/index.html"), (":scheme", "http"), (":scheme", "https"),
    (":status", "200"), (":status", "204"), (":status", "206"), (":status", "304"),
    (":status", "400"), (":status", "404"), (":status", "500"), ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"), ("accept-language", ""), ("accept-ranges", ""),
    ("accept", ""), ("access-control-allow-origin", ""), ("age", ""), ("allow", ""),
    ("authorization", ""), ("cache-control", ""), ("content-disposition", ""),
    ("content-encoding", ""), ("content-language", ""), ("content-length", ""),
    ("content-location", ""), ("content-range", ""), ("content-type", ""), ("cookie", ""),
    ("date", ""), ("etag", ""), ("expect", ""), ("expires", ""), ("from", ""), ("host", ""),
    ("if-match", ""), ("if-modified-since", ""), ("if-none-match", ""), ("if-range", ""),
    ("if-unmodified-since", ""), ("last-modified", ""), ("link", ""), ("location", ""),
    ("max-forwards", ""), ("proxy-authenticate", ""), ("proxy-authorization", ""),
    ("range", ""), ("referer", ""), ("refresh", ""), ("retry-after", ""), ("server", ""),
    ("set-cookie", ""), ("strict-transport-security", ""), ("transfer-encoding", ""),
    ("user-agent", ""), ("vary", ""), ("via", ""), ("www-authenticate", ""),
];

/// The entries of [`STATIC`] named `name`, as a range of positions (entries
/// with the same name are next to each other). One `match` on the name: a
/// scan of the table compared up to 61 names for every field encoded.
fn static_names(name: &[u8]) -> Option<(usize, usize)> {
    Some(match name {
        b":authority" => (0, 1),
        b":method" => (1, 3),
        b":path" => (3, 5),
        b":scheme" => (5, 7),
        b":status" => (7, 14),
        b"accept-charset" => (14, 15),
        b"accept-encoding" => (15, 16),
        b"accept-language" => (16, 17),
        b"accept-ranges" => (17, 18),
        b"accept" => (18, 19),
        b"access-control-allow-origin" => (19, 20),
        b"age" => (20, 21),
        b"allow" => (21, 22),
        b"authorization" => (22, 23),
        b"cache-control" => (23, 24),
        b"content-disposition" => (24, 25),
        b"content-encoding" => (25, 26),
        b"content-language" => (26, 27),
        b"content-length" => (27, 28),
        b"content-location" => (28, 29),
        b"content-range" => (29, 30),
        b"content-type" => (30, 31),
        b"cookie" => (31, 32),
        b"date" => (32, 33),
        b"etag" => (33, 34),
        b"expect" => (34, 35),
        b"expires" => (35, 36),
        b"from" => (36, 37),
        b"host" => (37, 38),
        b"if-match" => (38, 39),
        b"if-modified-since" => (39, 40),
        b"if-none-match" => (40, 41),
        b"if-range" => (41, 42),
        b"if-unmodified-since" => (42, 43),
        b"last-modified" => (43, 44),
        b"link" => (44, 45),
        b"location" => (45, 46),
        b"max-forwards" => (46, 47),
        b"proxy-authenticate" => (47, 48),
        b"proxy-authorization" => (48, 49),
        b"range" => (49, 50),
        b"referer" => (50, 51),
        b"refresh" => (51, 52),
        b"retry-after" => (52, 53),
        b"server" => (53, 54),
        b"set-cookie" => (54, 55),
        b"strict-transport-security" => (55, 56),
        b"transfer-encoding" => (56, 57),
        b"user-agent" => (57, 58),
        b"vary" => (58, 59),
        b"via" => (59, 60),
        b"www-authenticate" => (60, 61),
        _ => return None,
    })
}

/// A name of the static table and where its entries are, found when the
/// program is compiled (a name not in the table does not compile).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Known {
    name: &'static [u8],
    statics: (usize, usize),
}

impl Known {
    // The request's pseudo-headers: only the client (the `client` feature)
    // writes them, and the tests check every name either way.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) const AUTHORITY: Self = Self::new(b":authority");
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) const METHOD: Self = Self::new(b":method");
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) const PATH: Self = Self::new(b":path");
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) const SCHEME: Self = Self::new(b":scheme");
    pub(crate) const STATUS: Self = Self::new(b":status");
    pub(crate) const CONTENT_LENGTH: Self = Self::new(b"content-length");
    pub(crate) const DATE: Self = Self::new(b"date");

    const fn new(name: &'static [u8]) -> Self {
        let mut i = 0;
        while i < STATIC.len() && !const_eq(STATIC[i].0.as_bytes(), name) {
            i += 1;
        }
        assert!(i < STATIC.len(), "not a name of the static table");
        let mut end = i;
        while end < STATIC.len() && const_eq(STATIC[end].0.as_bytes(), name) {
            end += 1;
        }
        Self {
            name,
            statics: (i, end),
        }
    }
}

const fn const_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The default size of a dynamic table, and the largest one we keep in
/// either direction.
pub(crate) const TABLE_SIZE: usize = 4096;

/// Overhead counted for every table entry (RFC 7541, section 4.1).
const ENTRY_OVERHEAD: usize = 32;

/// A header block that breaks RFC 7541.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Error(pub(crate) &'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// One entry: name and value in one allocation.
struct Entry {
    bytes: Box<[u8]>,
    name_len: u32,
    /// The [`tag`] of the name, or [`NO_TAG`].
    tag: u32,
}

impl Entry {
    fn name(&self) -> &[u8] {
        &self.bytes[..self.name_len as usize]
    }

    fn value(&self) -> &[u8] {
        &self.bytes[self.name_len as usize..]
    }

    /// If this is an entry of `name`, whose [`tag`] is `tag`.
    fn is_of(&self, tag: u32, name: &[u8]) -> bool {
        self.tag == tag && (tag < OTHER || self.name() == name)
    }

    fn size(&self) -> usize {
        self.bytes.len() + ENTRY_OVERHEAD
    }
}

/// Tags of names outside the static table begin here.
const OTHER: u32 = 1 << 31;

/// The tag of an entry of a [`Decoder`], which looks for no name.
const NO_TAG: u32 = u32::MAX;

/// Tells names apart without reading them: names of the static table have one
/// each, their first position there (`statics`, of [`static_names`]). Others
/// that share one have the same length and the same last byte.
fn tag(name: &[u8], statics: Option<(usize, usize)>) -> u32 {
    match statics {
        Some((first, _)) => first as u32,
        None => OTHER | (name.len() as u32) << 8 | u32::from(*name.last().unwrap_or(&0)),
    }
}

/// The number at the start of `from`, which is moved past it.
fn load_u16(from: &mut &[u8]) -> usize {
    let (n, rest) = from.split_at(2);
    *from = rest;
    usize::from(u16::from_le_bytes([n[0], n[1]]))
}

/// A dynamic table: newest entry first.
struct Table {
    entries: VecDeque<Entry>,
    size: usize,
    max: usize,
}

impl Table {
    fn new(max: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            size: 0,
            max,
        }
    }

    /// Entry `index` of the dynamic table, 0 being the newest.
    fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    fn evict_to(&mut self, max: usize) {
        while self.size > max {
            let Some(old) = self.entries.pop_back() else {
                break;
            };
            self.size -= old.size();
        }
        if self.entries.is_empty() {
            // An empty table gives its memory back.
            self.entries = VecDeque::new();
        }
    }

    /// Writes the table to `out`, for [`load`](Self::load). Tables hold at
    /// most [`TABLE_SIZE`], so every number of them fits 16 bits.
    fn save(&self, out: &mut Vec<u8>) {
        let mut put = |n: usize| out.extend_from_slice(&(n as u16).to_le_bytes());
        put(self.max);
        put(self.entries.len());
        for entry in &self.entries {
            put(entry.name_len as usize);
            put(entry.bytes.len());
        }
        for entry in &self.entries {
            out.extend_from_slice(&entry.bytes);
        }
    }

    /// The table [`save`](Self::save) wrote at the start of `from`, which is
    /// moved past it. Its entries have no tags.
    fn load(from: &mut &[u8]) -> Self {
        let mut table = Self::new(load_u16(from));
        let count = load_u16(from);
        let (mut lengths, mut bytes) = from.split_at(count * 4);
        table.entries.reserve_exact(count);
        while !lengths.is_empty() {
            let name_len = load_u16(&mut lengths);
            let (entry, rest) = bytes.split_at(load_u16(&mut lengths));
            bytes = rest;
            let entry = Entry {
                bytes: entry.into(),
                name_len: name_len as u32,
                tag: NO_TAG,
            };
            table.size += entry.size();
            table.entries.push_back(entry);
        }
        *from = bytes;
        table
    }

    fn set_max(&mut self, max: usize) {
        self.max = max;
        self.evict_to(max);
    }

    fn insert(&mut self, tag: u32, name: &[u8], value: &[u8]) {
        let size = name.len() + value.len() + ENTRY_OVERHEAD;
        if size > self.max {
            // Too large for the table: it empties it (section 4.4).
            self.evict_to(0);
            return;
        }
        self.evict_to(self.max - size);
        let mut bytes = Vec::with_capacity(name.len() + value.len());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(value);
        self.entries.push_front(Entry {
            bytes: bytes.into_boxed_slice(),
            name_len: name.len() as u32,
            tag,
        });
        self.size += size;
    }

    /// Bytes this table holds on the heap.
    fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.entries.iter().map(|e| e.bytes.len()).sum::<usize>()
    }

    /// The size kept matches the entries, within the limit.
    #[cfg(any(test, fuzzing))]
    fn check(&self) {
        assert_eq!(
            self.size,
            self.entries.iter().map(Entry::size).sum::<usize>()
        );
        assert!(self.size <= self.max, "{} > {}", self.size, self.max);
    }
}

/// A field from a table: `(name, value)`.
fn lookup(table: &Table, index: usize) -> Result<(&[u8], &[u8]), Error> {
    match index {
        0 => Err(Error("index 0 in a header block")),
        1..=61 => {
            let (name, value) = STATIC[index - 1];
            Ok((name.as_bytes(), value.as_bytes()))
        }
        _ => table
            .get(index - 62)
            .map(|e| (e.name(), e.value()))
            .ok_or(Error("index past the end of the dynamic table")),
    }
}

/// Continuation octets an integer may have after its prefix. Four carry 28
/// bits, more than any index, string length or table size a header block
/// can hold; section 5.1 has a decoder refuse integers past its limits.
/// The h2 crate and loona-hpack stop at four too, so an integer padded with
/// more (`0x1f 0x82 0x80 0x80 0x80 0x00` is 17) is refused here as there.
const INT_OCTETS: u32 = 4;

/// Reads an integer with an `n`-bit prefix (section 5.1) at `*pos`.
fn read_int(block: &[u8], pos: &mut usize, n: u8) -> Result<usize, Error> {
    let mask = ((1u16 << n) - 1) as u8;
    let first = *block
        .get(*pos)
        .ok_or(Error("header block ends in an integer"))?
        & mask;
    *pos += 1;
    if first < mask {
        return Ok(first as usize);
    }
    let mut value = usize::from(mask);
    for octet in 0..INT_OCTETS {
        let b = *block
            .get(*pos)
            .ok_or(Error("header block ends in an integer"))?;
        *pos += 1;
        value += usize::from(b & 0x7f) << (7 * octet);
        if b & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(Error("integer too large in a header block"))
}

/// Writes `value` with an `n`-bit prefix; `first` holds the bits above it.
#[inline]
fn write_int(out: &mut Vec<u8>, first: u8, n: u8, value: usize) {
    let mask = (1u16 << n) as usize - 1;
    if value < mask {
        out.push(first | value as u8);
    } else {
        write_long_int(out, first | mask as u8, value - mask);
    }
}

/// The part of [`write_int`] that takes more than one byte: indexes past
/// the prefix and long strings, the rare case.
#[inline(never)]
fn write_long_int(out: &mut Vec<u8>, first: u8, rest: usize) {
    out.push(first);
    let mut rest = rest;
    while rest >= 0x80 {
        out.push((rest as u8 & 0x7f) | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
}

/// Writes a string literal, Huffman coded when that is shorter.
fn write_string(out: &mut Vec<u8>, s: &[u8]) {
    let coded = huffman::encoded_len(s);
    if coded < s.len() {
        write_int(out, 0x80, 7, coded);
        huffman::encode_into(s, coded, out);
    } else {
        write_int(out, 0, 7, s.len());
        out.extend_from_slice(s);
    }
}

/// Scratch space for Huffman-decoded strings, shared by the connections of a
/// worker so that an idle connection keeps none.
struct Scratch {
    name: Vec<u8>,
    value: Vec<u8>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = const {
        RefCell::new(Scratch { name: Vec::new(), value: Vec::new() })
    };
}

/// Largest scratch buffer kept between header blocks.
const SCRATCH_KEEP: usize = 16 * 1024;

/// Which of the two scratch buffers a string goes to.
#[derive(Clone, Copy)]
enum Slot {
    Name,
    Value,
}

/// Where a string read from a block is: still in the block, or decoded
/// into its scratch buffer.
#[derive(Clone, Copy)]
enum Str {
    Block(usize, usize),
    Scratch,
}

/// Reads a string literal at `*pos`.
fn read_string(
    block: &[u8],
    pos: &mut usize,
    scratch: &mut Scratch,
    slot: Slot,
) -> Result<Str, Error> {
    let huffman = block
        .get(*pos)
        .ok_or(Error("header block ends in a string"))?
        & 0x80
        != 0;
    let len = read_int(block, pos, 7)?;
    let end = pos
        .checked_add(len)
        .filter(|&end| end <= block.len())
        .ok_or(Error("string longer than the header block"))?;
    let raw = &block[*pos..end];
    let start = *pos;
    *pos = end;
    if !huffman {
        return Ok(Str::Block(start, end));
    }
    let buf = match slot {
        Slot::Name => &mut scratch.name,
        Slot::Value => &mut scratch.value,
    };
    buf.clear();
    huffman::decode(raw, buf).map_err(|()| Error("invalid Huffman code in a string"))?;
    Ok(Str::Scratch)
}

/// Decodes the header blocks a peer sends.
pub(crate) struct Decoder {
    table: Table,
    /// The largest table the peer may ask for: what our
    /// `SETTINGS_HEADER_TABLE_SIZE` says.
    limit: usize,
}

impl Decoder {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            table: Table::new(limit),
            limit,
        }
    }

    /// Writes the decoder to `out`, for a connection that parks.
    pub(crate) fn save(&self, out: &mut Vec<u8>) {
        self.table.save(out);
    }

    /// The decoder [`save`](Self::save) wrote at the start of `from`, which
    /// is moved past it, with the limit it was made with.
    pub(crate) fn load(from: &mut &[u8], limit: usize) -> Self {
        Self {
            table: Table::load(from),
            limit,
        }
    }

    /// Decodes one complete header block, calling `field` for each header
    /// field in order. The dynamic table is updated as the block says, so
    /// a block whose fields the caller ignores must still be decoded.
    pub(crate) fn decode(
        &mut self,
        block: &[u8],
        mut field: impl FnMut(&[u8], &[u8]),
    ) -> Result<(), Error> {
        SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            let scratch = &mut *scratch;
            let result = self.decode_with(block, scratch, &mut field);
            for buf in [&mut scratch.name, &mut scratch.value] {
                if buf.capacity() > SCRATCH_KEEP {
                    *buf = Vec::new();
                }
            }
            result
        })
    }

    fn decode_with(
        &mut self,
        block: &[u8],
        scratch: &mut Scratch,
        field: &mut impl FnMut(&[u8], &[u8]),
    ) -> Result<(), Error> {
        let mut pos = 0;
        let mut fields = false;
        while pos < block.len() {
            let b = block[pos];
            if b & 0x80 != 0 {
                // Indexed field (section 6.1).
                let index = read_int(block, &mut pos, 7)?;
                let (name, value) = lookup(&self.table, index)?;
                field(name, value);
                fields = true;
            } else if b & 0xe0 == 0x20 {
                // Dynamic table size update (section 6.3): only before the
                // first field of a block.
                if fields {
                    return Err(Error("table size update after a header field"));
                }
                let size = read_int(block, &mut pos, 5)?;
                if size > self.limit {
                    return Err(Error("table size update above the agreed limit"));
                }
                self.table.set_max(size);
            } else {
                // Literal field: with incremental indexing (01), without
                // indexing (0000) or never indexed (0001).
                let (prefix, index_it) = if b & 0xc0 == 0x40 {
                    (6, true)
                } else {
                    (4, false)
                };
                let index = read_int(block, &mut pos, prefix)?;
                let name = if index == 0 {
                    Some(read_string(block, &mut pos, scratch, Slot::Name)?)
                } else {
                    // Checked now, read below.
                    lookup(&self.table, index)?;
                    None
                };
                let value = read_string(block, &mut pos, scratch, Slot::Value)?;
                let value_bytes: &[u8] = match value {
                    Str::Block(start, end) => &block[start..end],
                    Str::Scratch => &scratch.value,
                };
                let name_bytes: &[u8] = match name {
                    Some(Str::Block(start, end)) => &block[start..end],
                    Some(Str::Scratch) => &scratch.name,
                    None => lookup(&self.table, index)?.0,
                };
                field(name_bytes, value_bytes);
                fields = true;
                if index_it {
                    // The name may be in the table that inserting changes:
                    // copy it out first.
                    let mut owned = std::mem::take(&mut scratch.name);
                    match name {
                        Some(Str::Scratch) => {}
                        Some(Str::Block(start, end)) => {
                            owned.clear();
                            owned.extend_from_slice(&block[start..end]);
                        }
                        None => {
                            owned.clear();
                            owned.extend_from_slice(lookup(&self.table, index)?.0);
                        }
                    }
                    let value_bytes: &[u8] = match value {
                        Str::Block(start, end) => &block[start..end],
                        Str::Scratch => &scratch.value,
                    };
                    self.table.insert(NO_TAG, &owned, value_bytes);
                    scratch.name = owned;
                }
            }
        }
        Ok(())
    }

    /// Bytes the dynamic table holds on the heap.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.table.heap_bytes()
    }
}

/// How a field may be stored in the peer's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Index {
    /// Add it to the dynamic table, for the next blocks to refer to.
    Yes,
    /// Leave the table alone: values that change with every message.
    No,
    /// Leave it out of every table, intermediaries included: secrets.
    Never,
}

/// Tables with at most this many entries are looked through: that costs less
/// than a hash.
const FEW: usize = 8;

/// Places of a [`Places`], as many as [`TABLE_SIZE`] has room for entries.
const PLACES: usize = TABLE_SIZE / ENTRY_OVERHEAD;

/// Finds a field in a table of more than [`FEW`] entries. Each second has a
/// new `date`, so the table of a connection that lives for a minute is full,
/// and a look at each entry made every field dearer with the connection's age.
///
/// An entry has the place of the one before it plus one, in a ring. Fields
/// with the same hash are a chain from the newest to the oldest. Nothing is
/// done when an entry leaves the table: what still leads to its place is
/// noticed by the age of the entry that has the place now.
struct Places {
    newest: u8,
    /// By hash: the place of the newest entry with it.
    heads: [u8; PLACES],
    /// By place: the place of the next older entry with the same hash.
    older: [u8; PLACES],
}

impl Places {
    fn new(entries: &VecDeque<Entry>) -> Box<Self> {
        let mut places = Box::new(Self {
            newest: 0,
            heads: [0; PLACES],
            older: [0; PLACES],
        });
        for entry in entries.iter().rev() {
            places.push(entry.tag, entry.value());
        }
        places
    }

    /// The name of `tag` with `value` is the newest entry of the table now.
    fn push(&mut self, tag: u32, value: &[u8]) {
        self.newest = (self.newest + 1) % PLACES as u8;
        let head = &mut self.heads[Self::hash(tag, value)];
        self.older[usize::from(self.newest)] = std::mem::replace(head, self.newest);
    }

    /// The index in `entries` of `name` with `value`.
    fn find(
        &self,
        entries: &VecDeque<Entry>,
        tag: u32,
        name: &[u8],
        value: &[u8],
    ) -> Option<usize> {
        let mut place = self.heads[Self::hash(tag, value)];
        let mut from = 0;
        loop {
            #[cfg(test)]
            tests::LOOKED_AT.set(tests::LOOKED_AT.get() + 1);
            let age = usize::from(self.newest.wrapping_sub(place)) % PLACES;
            // An age that does not grow: the place has a newer entry now.
            let entry = entries.get(age).filter(|_| age >= from)?;
            if entry.is_of(tag, name) && entry.value() == value {
                return Some(age);
            }
            place = self.older[usize::from(place)];
            from = age + 1;
        }
    }

    /// Below [`PLACES`]. Of a long value it reads the first 64 bytes and the
    /// last eight: what has the same hash is compared, and whoever makes many
    /// collide has each of them looked at, as without hashes.
    fn hash(tag: u32, value: &[u8]) -> usize {
        fn add(hash: u64, word: u64) -> u64 {
            (hash.rotate_left(5) ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        }
        let mut hash = add(0, u64::from(tag) << 32 | value.len() as u64);
        if let Some(last) = value.last_chunk() {
            for word in value[..value.len().min(64)].chunks_exact(8) {
                hash = add(hash, u64::from_le_bytes(word.try_into().expect("eight")));
            }
            hash = add(hash, u64::from_le_bytes(*last));
        } else {
            let word = value.iter().fold(0, |word, &b| word << 8 | u64::from(b));
            hash = add(hash, word);
        }
        // The bits that every bit of the last word has a part in.
        (hash >> (u64::BITS - PLACES.ilog2())) as usize % PLACES
    }
}

/// Encodes the header blocks we send.
pub(crate) struct Encoder {
    table: Table,
    /// Kept from the first field that makes the table hold more than [`FEW`].
    places: Option<Box<Places>>,
    /// Size updates to announce at the start of the next block: the
    /// smallest size the table went through, then its current size.
    pending: Option<(u16, u16)>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Self {
            table: Table::new(TABLE_SIZE),
            places: None,
            pending: None,
        }
    }

    /// As [`Decoder::save`].
    pub(crate) fn save(&self, out: &mut Vec<u8>) {
        // Sizes of a table, at most `TABLE_SIZE`; no table has gone through
        // `u16::MAX`, for none pending.
        let (smallest, current) = self.pending.unwrap_or((u16::MAX, u16::MAX));
        for n in [smallest, current] {
            out.extend_from_slice(&n.to_le_bytes());
        }
        self.table.save(out);
    }

    /// As [`Decoder::load`].
    pub(crate) fn load(from: &mut &[u8]) -> Self {
        let (smallest, current) = (load_u16(from) as u16, load_u16(from) as u16);
        let mut table = Table::load(from);
        for entry in &mut table.entries {
            entry.tag = tag(entry.name(), static_names(entry.name()));
        }
        Self {
            pending: (smallest != u16::MAX).then_some((smallest, current)),
            table,
            places: None,
        }
    }

    /// The peer's `SETTINGS_HEADER_TABLE_SIZE` changed to `limit`.
    pub(crate) fn set_limit(&mut self, limit: usize) {
        let max = limit.min(TABLE_SIZE);
        if max == self.table.max {
            return;
        }
        // At most `TABLE_SIZE`.
        let now = max as u16;
        let smallest = self.pending.map_or(now, |(smallest, _)| smallest.min(now));
        self.pending = Some((smallest, now));
        self.table.set_max(max);
        self.places = None;
    }

    /// Starts a header block: announces table size changes first.
    pub(crate) fn begin(&mut self, out: &mut Vec<u8>) {
        if let Some((smallest, current)) = self.pending.take() {
            if smallest < current {
                write_int(out, 0x20, 5, smallest.into());
            }
            write_int(out, 0x20, 5, current.into());
        }
    }

    /// Encodes `:status`.
    pub(crate) fn status(&mut self, status: u16, out: &mut Vec<u8>) {
        let index = match status {
            200 => 8,
            204 => 9,
            206 => 10,
            304 => 11,
            400 => 12,
            404 => 13,
            500 => 14,
            _ => {
                let mut digits = [0u8; 3];
                digits[0] = b'0' + (status / 100 % 10) as u8;
                digits[1] = b'0' + (status / 10 % 10) as u8;
                digits[2] = b'0' + (status % 10) as u8;
                self.known(Known::STATUS, &digits, Index::Yes, out);
                return;
            }
        };
        write_int(out, 0x80, 7, index);
    }

    /// Encodes one field. `name` must be lowercase.
    pub(crate) fn field(&mut self, name: &[u8], value: &[u8], index: Index, out: &mut Vec<u8>) {
        self.encode(name, static_names(name), value, index, out);
    }

    /// Encodes one field whose name is in the static table, found when
    /// the program was compiled: [`Encoder::field`] without looking the name
    /// up, for the fields every request or response has.
    pub(crate) fn known(&mut self, name: Known, value: &[u8], index: Index, out: &mut Vec<u8>) {
        self.encode(name.name, Some(name.statics), value, index, out);
    }

    fn encode(
        &mut self,
        name: &[u8],
        statics: Option<(usize, usize)>,
        value: &[u8],
        index: Index,
        out: &mut Vec<u8>,
    ) {
        let mut name_index = 0;
        let tag = tag(name, statics);
        if let Some((first, end)) = statics {
            if index != Index::Never {
                for (i, &(_, v)) in STATIC[first..end].iter().enumerate() {
                    if v.as_bytes() == value {
                        write_int(out, 0x80, 7, first + i + 1);
                        return;
                    }
                }
            }
            name_index = first + 1;
        }
        if index != Index::Never {
            if let Some(i) = self.find(tag, name, value) {
                write_int(out, 0x80, 7, 62 + i);
                return;
            }
            if name_index == 0 {
                let mut entries = self.table.entries.iter();
                if let Some(i) = entries.position(|e| e.is_of(tag, name)) {
                    name_index = 62 + i;
                }
            }
        }
        let size = name.len() + value.len() + ENTRY_OVERHEAD;
        let index = if index == Index::Yes && size > self.table.max {
            Index::No
        } else {
            index
        };
        match index {
            Index::Yes => write_int(out, 0x40, 6, name_index),
            Index::No => write_int(out, 0x00, 4, name_index),
            Index::Never => write_int(out, 0x10, 4, name_index),
        }
        if name_index == 0 {
            write_string(out, name);
        }
        write_string(out, value);
        if index == Index::Yes {
            self.table.insert(tag, name, value);
            if let Some(places) = &mut self.places {
                places.push(tag, value);
            } else if self.table.entries.len() > FEW {
                self.places = Some(Places::new(&self.table.entries));
            }
        }
    }

    /// The index in the dynamic table of `name` with `value`.
    fn find(&self, tag: u32, name: &[u8], value: &[u8]) -> Option<usize> {
        let entries = &self.table.entries;
        if let Some(places) = &self.places {
            return places.find(entries, tag, name, value);
        }
        // Not `position`: that is a call of its own here, and costs more.
        for (i, entry) in entries.iter().enumerate() {
            #[cfg(test)]
            tests::LOOKED_AT.set(tests::LOOKED_AT.get() + 1);
            if entry.is_of(tag, name) && entry.value() == value {
                return Some(i);
            }
        }
        None
    }

    /// Bytes the dynamic table holds on the heap.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.table.heap_bytes() + self.places.as_ref().map_or(0, |p| size_of_val(&**p))
    }

    /// The table is as it must be, and each of its fields is found.
    #[cfg(any(test, fuzzing))]
    fn check(&self) {
        self.table.check();
        for entry in &self.table.entries {
            let (name, value) = (entry.name(), entry.value());
            assert_eq!(entry.tag, tag(name, static_names(name)));
            let mut entries = self.table.entries.iter();
            let first = entries.position(|e| e.name() == name && e.value() == value);
            assert_eq!(self.find(entry.tag, name, value), first);
        }
    }
}

#[cfg(test)]
mod tests;

/// What HPACK must guarantee for any input, for the fuzz targets and the
/// randomised tests. `input`: a byte that picks the decoder's table size,
/// then header blocks, each after a byte giving its length. The decoder
/// keeps its table from block to block, as on a connection.
///
/// Every block either fails or decodes to fields that our encoder turns
/// into a block decoding back to the same fields; the tables never grow
/// past their limits. Returns `true` if a block decoded.
#[cfg(any(test, fuzzing))]
pub(crate) fn check(input: &[u8]) -> bool {
    let Some((&first, mut rest)) = input.split_first() else {
        return false;
    };
    let limit = [0, 1, 64, 256, TABLE_SIZE][first as usize % 5];
    let mut decoder = Decoder::new(limit);
    let mut encoder = Encoder::new();
    let mut again = Decoder::new(TABLE_SIZE);
    let mut decoded = false;
    while let Some((&len, tail)) = rest.split_first() {
        let (block, tail) = tail.split_at((len as usize).min(tail.len()));
        rest = tail;
        let mut fields = Vec::new();
        let result = decoder.decode(block, |n, v| fields.push((n.to_vec(), v.to_vec())));
        decoder.table.check();
        assert!(decoder.table.max <= limit);
        if result.is_err() {
            break;
        }
        decoded = true;
        if len % 7 == 0 {
            // The peer shrinks or grows our table now and then.
            encoder.set_limit([0, 100, TABLE_SIZE][len as usize % 3]);
        }
        let mut out = Vec::new();
        encoder.begin(&mut out);
        for (i, (n, v)) in fields.iter().enumerate() {
            let index = [Index::Yes, Index::No, Index::Never][(i + len as usize) % 3];
            encoder.field(n, v, index, &mut out);
        }
        encoder.check();
        let mut back = Vec::new();
        again
            .decode(&out, |n, v| back.push((n.to_vec(), v.to_vec())))
            .expect("a block of ours decodes");
        again.table.check();
        assert_eq!(back, fields);
    }
    decoded
}

/// Huffman coding: anything encodes and decodes back; any input decodes
/// or fails, and what decodes encodes back to the same input (the padding
/// allowed is unique). Returns `true` if `input` decoded.
#[cfg(any(test, fuzzing))]
pub(crate) fn check_huffman(input: &[u8]) -> bool {
    let mut coded = Vec::new();
    huffman::encode(input, &mut coded);
    assert_eq!(coded.len(), huffman::encoded_len(input));
    let mut back = Vec::new();
    huffman::decode(&coded, &mut back).expect("our own coding decodes");
    assert_eq!(back, input);

    let mut decoded = Vec::new();
    if huffman::decode(input, &mut decoded).is_err() {
        return false;
    }
    let mut again = Vec::new();
    huffman::encode(&decoded, &mut again);
    assert_eq!(again, input);
    true
}
