//! QPACK, the field compression of HTTP/3 (RFC 9204).
//!
//! [`decode`] reads the field sections a peer sends with the static table
//! alone, and [`encoder_stream`] / [`decoder_stream`] check that the
//! peer's two QPACK streams say only what such a peer may be told: that is
//! everything when we announce `SETTINGS_QPACK_MAX_TABLE_CAPACITY` = 0,
//! which RFC 9204 allows in full (no stream ever waits for another, and
//! the QPACK streams carry nothing).
//!
//! When the peer is allowed a dynamic table, [`Table`] keeps it: it applies
//! the peer's encoder stream, reads the prefix of a field section (how
//! many insertions it needs) and decodes it, and writes what our decoder
//! stream says. Waiting for insertions is the connection's business
//! (`qpack_conn`). [`Encoder`] writes our field sections with static
//! references and literals.

use std::cell::RefCell;
use std::collections::VecDeque;

use super::frame::{Code, Error};
use crate::h2::hpack::huffman;
use crate::h2::hpack::Index;

/// The static table (RFC 9204, Appendix A): index 0 is the first entry.
#[rustfmt::skip]
pub(crate) const STATIC: [(&str, &str); 99] = [
    (":authority", ""), (":path", "/"), ("age", "0"), ("content-disposition", ""),
    ("content-length", "0"), ("cookie", ""), ("date", ""), ("etag", ""),
    ("if-modified-since", ""), ("if-none-match", ""), ("last-modified", ""), ("link", ""),
    ("location", ""), ("referer", ""), ("set-cookie", ""),
    (":method", "CONNECT"), (":method", "DELETE"), (":method", "GET"), (":method", "HEAD"),
    (":method", "OPTIONS"), (":method", "POST"), (":method", "PUT"),
    (":scheme", "http"), (":scheme", "https"),
    (":status", "103"), (":status", "200"), (":status", "304"), (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"), ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"), ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"), ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"), ("cache-control", "no-cache"),
    ("cache-control", "no-store"), ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"), ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"), ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"), ("content-type", "image/jpeg"),
    ("content-type", "image/png"), ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"), ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    ("strict-transport-security", "max-age=31536000; includesubdomains"),
    ("strict-transport-security", "max-age=31536000; includesubdomains; preload"),
    ("vary", "accept-encoding"), ("vary", "origin"),
    ("x-content-type-options", "nosniff"), ("x-xss-protection", "1; mode=block"),
    (":status", "100"), (":status", "204"), (":status", "206"), (":status", "302"),
    (":status", "400"), (":status", "403"), (":status", "421"), (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"), ("access-control-request-method", "post"),
    ("alt-svc", "clear"), ("authorization", ""),
    ("content-security-policy", "script-src 'none'; object-src 'none'; base-uri 'none'"),
    ("early-data", "1"), ("expect-ct", ""), ("forwarded", ""), ("if-range", ""),
    ("origin", ""), ("purpose", "prefetch"), ("server", ""),
    ("timing-allow-origin", "*"), ("upgrade-insecure-requests", "1"), ("user-agent", ""),
    ("x-forwarded-for", ""), ("x-frame-options", "deny"), ("x-frame-options", "sameorigin"),
];

const fn failed(what: &'static str) -> Error {
    Error::new(Code::QpackDecompressionFailed, what)
}

/// Reads an integer with an `n`-bit prefix (RFC 9204, section 4.1.1) at
/// `*pos`: `Ok(None)` if `buf` ends before the integer does. Values above
/// 2^32 - 1 are refused: no length or index of ours comes near.
fn read_int(buf: &[u8], pos: &mut usize, n: u8, err: Error) -> Result<Option<u64>, Error> {
    let mask = ((1u16 << n) - 1) as u8;
    let Some(&first) = buf.get(*pos) else {
        return Ok(None);
    };
    *pos += 1;
    let first = first & mask;
    if first < mask {
        return Ok(Some(u64::from(first)));
    }
    let mut value = u64::from(mask);
    let mut shift = 0;
    loop {
        let Some(&b) = buf.get(*pos) else {
            return Ok(None);
        };
        *pos += 1;
        value += u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 28 {
            return Err(err);
        }
    }
    if value > u64::from(u32::MAX) {
        return Err(err);
    }
    Ok(Some(value))
}

/// Writes `value` with an `n`-bit prefix; `first` holds the bits above it.
fn write_int(out: &mut Vec<u8>, first: u8, n: u8, value: usize) {
    let mask = (1u16 << n) as usize - 1;
    if value < mask {
        out.push(first | value as u8);
        return;
    }
    out.push(first | mask as u8);
    let mut rest = value - mask;
    while rest >= 0x80 {
        out.push((rest as u8 & 0x7f) | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
}

/// Scratch space for Huffman-decoded strings, shared by the connections of
/// a worker so that an idle connection keeps none.
struct Scratch {
    name: Vec<u8>,
    value: Vec<u8>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = const {
        RefCell::new(Scratch { name: Vec::new(), value: Vec::new() })
    };
}

/// Largest scratch buffer kept between field sections.
const SCRATCH_KEEP: usize = 16 * 1024;

/// Reads a string literal whose length has an `n`-bit prefix and whose
/// Huffman flag is the bit above it: the bytes in `block`, or `None` after
/// decoding them into `scratch`.
fn read_string<'a>(
    block: &'a [u8],
    pos: &mut usize,
    n: u8,
    scratch: &mut Vec<u8>,
) -> Result<Option<&'a [u8]>, Error> {
    let ends = failed("field section ends in a string");
    let huffman = *block.get(*pos).ok_or(ends)? & (1 << n) != 0;
    let len = read_int(block, pos, n, failed("string length too large"))?.ok_or(ends)?;
    let end = pos
        .checked_add(len as usize)
        .filter(|&end| end <= block.len())
        .ok_or(failed("string longer than the field section"))?;
    let raw = &block[*pos..end];
    *pos = end;
    if !huffman {
        return Ok(Some(raw));
    }
    scratch.clear();
    huffman::decode(raw, scratch).map_err(|()| failed("invalid Huffman code in a string"))?;
    Ok(None)
}

fn static_entry(index: u64) -> Result<(&'static [u8], &'static [u8]), Error> {
    let (name, value) = STATIC
        .get(index as usize)
        .ok_or(failed("index past the end of the static table"))?;
    Ok((name.as_bytes(), value.as_bytes()))
}

/// Decodes one complete encoded field section (the payload of a HEADERS
/// frame), calling `field` for each field line in order.
///
/// We allow the peer no dynamic table, so a section that refers to one
/// (a Required Insert Count above zero, a dynamic or post-base index) is a
/// connection error of type `QPACK_DECOMPRESSION_FAILED`, as is anything
/// else RFC 9204 does not allow.
pub(crate) fn decode(block: &[u8], mut field: impl FnMut(&[u8], &[u8])) -> Result<(), Error> {
    SCRATCH.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        let scratch = &mut *scratch;
        let result = decode_with(block, scratch, &mut field);
        for buf in [&mut scratch.name, &mut scratch.value] {
            if buf.capacity() > SCRATCH_KEEP {
                *buf = Vec::new();
            }
        }
        result
    })
}

fn decode_with(
    block: &[u8],
    scratch: &mut Scratch,
    field: &mut impl FnMut(&[u8], &[u8]),
) -> Result<(), Error> {
    let no_table = failed("reference to a dynamic table that was never allowed");
    let ends = failed("field section ends inside its prefix");
    let large = failed("integer too large in a field section");
    let mut pos = 0;
    // Section 4.5.1: Required Insert Count, then sign and Delta Base.
    let required = read_int(block, &mut pos, 8, large)?.ok_or(ends)?;
    if required != 0 {
        return Err(no_table);
    }
    let negative = *block.get(pos).ok_or(ends)? & 0x80 != 0;
    let _delta = read_int(block, &mut pos, 7, large)?.ok_or(ends)?;
    // Base = Required Insert Count + Delta Base, or with the sign bit
    // Required Insert Count - Delta Base - 1, which is below zero here.
    if negative {
        return Err(failed("Base below zero"));
    }
    lines(block, pos, None, scratch, field)
}

/// What a field section's prefix says about the dynamic table (RFC 9204,
/// section 4.5.1), and where its field lines start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Prefix {
    /// How many insertions the section needs to have been received: the
    /// section waits for them (its stream is blocked) until they are.
    pub(crate) required: u64,
    base: u64,
    lines: usize,
}

/// Decodes the field lines of a section from `pos` on. With `dynamic`
/// (the table, the Required Insert Count and the Base), references into
/// the dynamic table are resolved; without, they are errors.
fn lines(
    block: &[u8],
    mut pos: usize,
    dynamic: Option<(&Table, Prefix)>,
    scratch: &mut Scratch,
    field: &mut impl FnMut(&[u8], &[u8]),
) -> Result<(), Error> {
    let large = failed("integer too large in a field section");
    let ends = failed("field section ends inside a field line");
    // The largest absolute index referenced, plus one.
    let mut needed = 0;
    // The dynamic entry at absolute index `abs`, which must be below the
    // Required Insert Count (section 2.2.3) and still in the table.
    let mut entry = |abs: Option<u64>| -> Result<(&[u8], &[u8]), Error> {
        let Some((table, prefix)) = dynamic else {
            return Err(failed(
                "reference to a dynamic table that was never allowed",
            ));
        };
        let abs = abs
            .filter(|&abs| abs < prefix.required)
            .ok_or(failed("reference past the Required Insert Count"))?;
        needed = needed.max(abs + 1);
        table
            .get(abs)
            .ok_or(failed("reference to an evicted dynamic table entry"))
    };
    let base = dynamic.map_or(0, |(_, p)| p.base);
    while pos < block.len() {
        let b = block[pos];
        if b & 0x80 != 0 {
            // Indexed field line (4.5.2): 1 T index(6).
            let index = read_int(block, &mut pos, 6, large)?.ok_or(ends)?;
            let (name, value) = if b & 0x40 != 0 {
                static_entry(index)?
            } else {
                entry(base.checked_sub(index + 1))?
            };
            field(name, value);
        } else if b & 0x40 != 0 {
            // Literal field line with name reference (4.5.4): 01 N T
            // index(4), then the value.
            let index = read_int(block, &mut pos, 4, large)?.ok_or(ends)?;
            let (name, _) = if b & 0x10 != 0 {
                static_entry(index)?
            } else {
                entry(base.checked_sub(index + 1))?
            };
            let value = read_string(block, &mut pos, 7, &mut scratch.value)?;
            field(name, value.unwrap_or(&scratch.value));
        } else if b & 0x20 != 0 {
            // Literal field line with literal name (4.5.6): 001 N H
            // length(3), the name, then the value.
            let name = read_string(block, &mut pos, 3, &mut scratch.name)?;
            let value = read_string(block, &mut pos, 7, &mut scratch.value)?;
            field(
                name.unwrap_or(&scratch.name),
                value.unwrap_or(&scratch.value),
            );
        } else if b & 0x10 != 0 {
            // Indexed field line with post-base index (4.5.3): 0001
            // index(4).
            let index = read_int(block, &mut pos, 4, large)?.ok_or(ends)?;
            let (name, value) = entry(base.checked_add(index))?;
            field(name, value);
        } else {
            // Literal field line with post-base name reference (4.5.5):
            // 0000 N index(3), then the value.
            let index = read_int(block, &mut pos, 3, large)?.ok_or(ends)?;
            let (name, _) = entry(base.checked_add(index))?;
            let value = read_string(block, &mut pos, 7, &mut scratch.value)?;
            field(name, value.unwrap_or(&scratch.value));
        }
    }
    if let Some((_, prefix)) = dynamic {
        // A section must not claim to need more of the table than it
        // uses (section 4.5.1.1).
        if prefix.required != needed {
            return Err(failed("Required Insert Count above what the section uses"));
        }
    }
    Ok(())
}

/// The static entries named `name`: their indices, lowest first. One
/// `match` on the name: a binary search of the names compared about a dozen
/// of them, byte by byte, for every field encoded.
pub(crate) fn static_named(name: &[u8]) -> &'static [u8] {
    match name {
        b":authority" => &[0],
        b":path" => &[1],
        b"age" => &[2],
        b"content-disposition" => &[3],
        b"content-length" => &[4],
        b"cookie" => &[5],
        b"date" => &[6],
        b"etag" => &[7],
        b"if-modified-since" => &[8],
        b"if-none-match" => &[9],
        b"last-modified" => &[10],
        b"link" => &[11],
        b"location" => &[12],
        b"referer" => &[13],
        b"set-cookie" => &[14],
        b":method" => &[15, 16, 17, 18, 19, 20, 21],
        b":scheme" => &[22, 23],
        b":status" => &[24, 25, 26, 27, 28, 63, 64, 65, 66, 67, 68, 69, 70, 71],
        b"accept" => &[29, 30],
        b"accept-encoding" => &[31],
        b"accept-ranges" => &[32],
        b"access-control-allow-headers" => &[33, 34, 75],
        b"access-control-allow-origin" => &[35],
        b"cache-control" => &[36, 37, 38, 39, 40, 41],
        b"content-encoding" => &[42, 43],
        b"content-type" => &[44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54],
        b"range" => &[55],
        b"strict-transport-security" => &[56, 57, 58],
        b"vary" => &[59, 60],
        b"x-content-type-options" => &[61],
        b"x-xss-protection" => &[62],
        b"accept-language" => &[72],
        b"access-control-allow-credentials" => &[73, 74],
        b"access-control-allow-methods" => &[76, 77, 78],
        b"access-control-expose-headers" => &[79],
        b"access-control-request-headers" => &[80],
        b"access-control-request-method" => &[81, 82],
        b"alt-svc" => &[83],
        b"authorization" => &[84],
        b"content-security-policy" => &[85],
        b"early-data" => &[86],
        b"expect-ct" => &[87],
        b"forwarded" => &[88],
        b"if-range" => &[89],
        b"origin" => &[90],
        b"purpose" => &[91],
        b"server" => &[92],
        b"timing-allow-origin" => &[93],
        b"upgrade-insecure-requests" => &[94],
        b"user-agent" => &[95],
        b"x-forwarded-for" => &[96],
        b"x-frame-options" => &[97, 98],
        _ => &[],
    }
}

/// Writes a string literal with an `n`-bit length prefix, Huffman coded
/// when that is shorter. `first` holds the bits above the Huffman flag.
fn write_string(out: &mut Vec<u8>, first: u8, n: u8, s: &[u8]) {
    let coded = huffman::encoded_len(s);
    if coded < s.len() {
        write_int(out, first | (1 << n), n, coded);
        huffman::encode_into(s, coded, out);
    } else {
        write_int(out, first, n, s.len());
        out.extend_from_slice(s);
    }
}

/// Encodes the field sections we send: static references and literals
/// only, so it has no state and a section never depends on another.
pub(crate) struct Encoder;

impl Encoder {
    /// Starts a field section: Required Insert Count 0, Base 0.
    pub(crate) fn begin(out: &mut Vec<u8>) {
        out.extend_from_slice(&[0, 0]);
    }

    /// Encodes `:status`.
    pub(crate) fn status(status: u16, out: &mut Vec<u8>) {
        let digits = [
            b'0' + (status / 100 % 10) as u8,
            b'0' + (status / 10 % 10) as u8,
            b'0' + (status % 10) as u8,
        ];
        Self::field(b":status", &digits, Index::No, out);
    }

    /// Encodes one field line. `name` must be lowercase. `Index::Never`
    /// marks a literal that intermediaries must not put in any table
    /// (section 7.1.3); the other two are the same here.
    pub(crate) fn field(name: &[u8], value: &[u8], index: Index, out: &mut Vec<u8>) {
        let named = static_named(name);
        let never = index == Index::Never;
        if !never {
            if let Some(&i) = named
                .iter()
                .find(|&&i| STATIC[i as usize].1.as_bytes() == value)
            {
                // Indexed field line, static: 1 1 index(6).
                write_int(out, 0xc0, 6, usize::from(i));
                return;
            }
        }
        let n = if never { 0x20 } else { 0 };
        match named.first() {
            // Literal with static name reference: 01 N 1 index(4).
            Some(&i) => write_int(out, 0x50 | n, 4, usize::from(i)),
            // Literal with literal name: 001 N H length(3).
            None => write_string(out, 0x20 | (n >> 1), 3, name),
        }
        write_string(out, 0, 7, value);
    }
}

/// Streams that may wait for insertions at once when the peer is allowed
/// a dynamic table (`SETTINGS_QPACK_BLOCKED_STREAMS`). Each holds no more
/// than one field section while it waits, which the request's own limits
/// already bound.
pub(crate) const BLOCKED_STREAMS: u64 = 16;

/// Bytes an entry counts for in a dynamic table besides its name and value
/// (RFC 9204, section 3.2.1).
const ENTRY_OVERHEAD: u64 = 32;

/// One entry of a dynamic table: its name and value in one allocation.
struct Entry {
    field: Box<[u8]>,
    name_len: usize,
}

impl Entry {
    fn size(&self) -> u64 {
        self.field.len() as u64 + ENTRY_OVERHEAD
    }
}

/// The dynamic table our decoder keeps of what the peer's encoder inserts
/// (RFC 9204, section 3.2), once we allow it one
/// (`SETTINGS_QPACK_MAX_TABLE_CAPACITY` above zero).
///
/// It holds at most the capacity we announced, counted the way RFC 9204
/// counts (name, value and 32 bytes an entry): the peer decides what goes
/// in, never how much memory it takes. Everything here works on bytes in
/// memory, like the rest of this module; waiting for insertions and
/// writing to our decoder stream are the connection's business.
pub(crate) struct Table {
    /// The capacity we announced: the encoder may set any up to it.
    max_capacity: u64,
    /// The capacity the encoder set (section 4.3.1): zero until it does.
    capacity: u64,
    /// What the entries count for.
    size: u64,
    /// Oldest first: the front has absolute index `inserted - len`.
    entries: VecDeque<Entry>,
    /// Insertions received since the connection began.
    inserted: u64,
    /// Insertions the encoder has been told about (Insert Count Increment
    /// and Section Acknowledgment, section 4.4).
    acked: u64,
}

impl Table {
    /// A table for a peer we allow `max_capacity` bytes, above zero.
    pub(crate) fn new(max_capacity: u64) -> Self {
        Self {
            max_capacity,
            capacity: 0,
            size: 0,
            entries: VecDeque::new(),
            inserted: 0,
            acked: 0,
        }
    }

    /// Insertions received so far.
    pub(crate) fn inserted(&self) -> u64 {
        self.inserted
    }

    /// The bytes the entries count for, never above the capacity we
    /// announced.
    #[cfg(test)]
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// The entry at absolute index `abs`, if it is in the table.
    fn get(&self, abs: u64) -> Option<(&[u8], &[u8])> {
        let first = self.inserted - self.entries.len() as u64;
        let entry = self.entries.get(abs.checked_sub(first)? as usize)?;
        Some(entry.field.split_at(entry.name_len))
    }

    /// The entry `relative` places before the newest one, as the encoder
    /// stream names entries (section 3.2.5).
    fn relative(&self, relative: u64) -> Result<(&[u8], &[u8]), Error> {
        self.inserted
            .checked_sub(relative + 1)
            .and_then(|abs| self.get(abs))
            .ok_or(stream_error("a reference to an entry not in the table"))
    }

    fn evict_to(&mut self, room: u64) {
        while self.size > room {
            let entry = self.entries.pop_front().expect("size counts the entries");
            self.size -= entry.size();
        }
    }

    fn insert(&mut self, name: &[u8], value: &[u8]) -> Result<(), Error> {
        let mut field = Vec::with_capacity(name.len() + value.len());
        field.extend_from_slice(name);
        field.extend_from_slice(value);
        let entry = Entry {
            field: field.into_boxed_slice(),
            name_len: name.len(),
        };
        let size = entry.size();
        if size > self.capacity {
            return Err(stream_error("an entry larger than the table"));
        }
        // Section 3.2.2: older entries make room. The encoder knows which
        // of them streams still refer to; evicting one of those is its
        // error, which shows as a reference to an evicted entry.
        self.evict_to(self.capacity - size);
        self.size += size;
        self.entries.push_back(entry);
        self.inserted += 1;
        Ok(())
    }

    /// Reads what the peer's encoder stream says (RFC 9204, section 4.3),
    /// from after the stream type on, and applies it. Returns how many
    /// bytes of `buf` were read: whole instructions only, so the caller
    /// keeps the rest and calls again with more. A string longer than
    /// the table could hold is refused when its length is read, so the
    /// caller never holds more than about twice the capacity we allow.
    pub(crate) fn encoder_stream(&mut self, buf: &[u8]) -> Result<usize, Error> {
        let large = stream_error("integer too large on the encoder stream");
        let limit = self.max_capacity;
        let mut done = 0;
        while let Some(&b) = buf.get(done) {
            let mut pos = done;
            if b & 0x80 != 0 {
                // Insert with name reference: 1 T index(6), value.
                let Some(index) = read_int(buf, &mut pos, 6, large)? else {
                    break;
                };
                let Some(value) = string_at(buf, &mut pos, 7, limit)? else {
                    break;
                };
                // The instruction is all here: only now is anything copied
                // or decoded (see `string_at`).
                let value = value.take(buf)?;
                let name = if b & 0x40 != 0 {
                    static_entry(index)
                        .map_err(|_| stream_error("index past the end of the static table"))?
                        .0
                        .to_vec()
                } else {
                    self.relative(index)?.0.to_vec()
                };
                self.insert(&name, &value)?;
            } else if b & 0x40 != 0 {
                // Insert with literal name: 01 H length(5), name, value.
                let Some(name) = string_at(buf, &mut pos, 5, limit)? else {
                    break;
                };
                let Some(value) = string_at(buf, &mut pos, 7, limit)? else {
                    break;
                };
                let (name, value) = (name.take(buf)?, value.take(buf)?);
                self.insert(&name, &value)?;
            } else if b & 0x20 != 0 {
                // Set Dynamic Table Capacity: 001 capacity(5).
                let Some(capacity) = read_int(buf, &mut pos, 5, large)? else {
                    break;
                };
                if capacity > self.max_capacity {
                    return Err(stream_error("a capacity above the one we allow"));
                }
                self.capacity = capacity;
                self.evict_to(capacity);
            } else {
                // Duplicate: 000 index(5).
                let Some(index) = read_int(buf, &mut pos, 5, large)? else {
                    break;
                };
                let (name, value) = self.relative(index)?;
                let (name, value) = (name.to_vec(), value.to_vec());
                self.insert(&name, &value)?;
            }
            done = pos;
        }
        Ok(done)
    }

    /// Reads the prefix of a field section (section 4.5.1): how many
    /// insertions it needs, and its Base.
    pub(crate) fn prefix(&self, block: &[u8]) -> Result<Prefix, Error> {
        let ends = failed("field section ends inside its prefix");
        let large = failed("integer too large in a field section");
        let bad = failed("invalid Required Insert Count");
        let mut pos = 0;
        let encoded = read_int(block, &mut pos, 8, large)?.ok_or(ends)?;
        let negative = *block.get(pos).ok_or(ends)? & 0x80 != 0;
        let delta = read_int(block, &mut pos, 7, large)?.ok_or(ends)?;
        // Section 4.5.1.1: the count is sent modulo twice the most
        // entries the table can hold.
        let required = if encoded == 0 {
            0
        } else {
            let max_entries = self.max_capacity / ENTRY_OVERHEAD;
            let full = 2 * max_entries;
            if encoded > full {
                return Err(bad);
            }
            let max_value = self.inserted + max_entries;
            let max_wrapped = max_value / full * full;
            let mut required = max_wrapped + encoded - 1;
            if required > max_value {
                if required <= full {
                    return Err(bad);
                }
                required -= full;
            }
            if required == 0 {
                return Err(bad);
            }
            required
        };
        let base = if negative {
            required
                .checked_sub(delta + 1)
                .ok_or(failed("Base below zero"))?
        } else {
            required + delta
        };
        Ok(Prefix {
            required,
            base,
            lines: pos,
        })
    }

    /// Decodes the field lines of a section whose prefix said `prefix`,
    /// once the table holds the insertions it needs.
    pub(crate) fn decode(
        &self,
        block: &[u8],
        prefix: Prefix,
        mut field: impl FnMut(&[u8], &[u8]),
    ) -> Result<(), Error> {
        debug_assert!(prefix.required <= self.inserted);
        SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            let scratch = &mut *scratch;
            let result = lines(
                block,
                prefix.lines,
                Some((self, prefix)),
                scratch,
                &mut field,
            );
            for buf in [&mut scratch.name, &mut scratch.value] {
                if buf.capacity() > SCRATCH_KEEP {
                    *buf = Vec::new();
                }
            }
            result
        })
    }

    /// The Insert Count Increment to send (section 4.4.3) for the
    /// insertions the encoder was not told about yet, if any.
    pub(crate) fn increment(&mut self, out: &mut Vec<u8>) {
        let n = self.inserted - self.acked;
        if n > 0 {
            // Insert Count Increment: 00 increment(6).
            write_int(out, 0x00, 6, n as usize);
            self.acked = self.inserted;
        }
    }

    /// Writes a Section Acknowledgment for the field section of `stream`
    /// that needed `required` insertions (section 4.4.1). Sections that
    /// needed none are not acknowledged.
    pub(crate) fn acknowledge(&mut self, stream: u64, required: u64, out: &mut Vec<u8>) {
        if required > 0 {
            // Section Acknowledgment: 1 stream id(7).
            write_int(out, 0x80, 7, stream as usize);
            self.acked = self.acked.max(required);
        }
    }
}

/// Writes a Stream Cancellation (RFC 9204, section 4.4.2): the decoder
/// gave up on `stream`, whose sections the encoder may stop counting.
pub(crate) fn cancel_stream(stream: u64, out: &mut Vec<u8>) {
    write_int(out, 0x40, 6, stream as usize);
}

fn stream_error(what: &'static str) -> Error {
    Error::new(Code::QpackEncoderStreamError, what)
}

/// Where a string of the encoder stream lies in `buf`, from `pos` on.
struct Str {
    huffman: bool,
    start: usize,
    end: usize,
}

impl Str {
    /// The string's bytes, Huffman-decoded if they are coded.
    fn take(&self, buf: &[u8]) -> Result<Vec<u8>, Error> {
        let raw = &buf[self.start..self.end];
        if !self.huffman {
            return Ok(raw.to_vec());
        }
        let mut out = Vec::with_capacity(raw.len() + raw.len() / 2);
        huffman::decode(raw, &mut out)
            .map_err(|()| stream_error("invalid Huffman code on the encoder stream"))?;
        Ok(out)
    }
}

/// Finds a string of the encoder stream whose length has an `n`-bit
/// prefix and whose Huffman flag is the bit above it, without copying or
/// decoding it: `Ok(None)` if `buf` ends before it does. A length above
/// `limit` is an error at once.
///
/// The caller takes the strings only once the whole instruction is in
/// `buf`. An instruction that arrives in pieces is read again from its
/// start each time more of it arrives; had its first string been decoded
/// each time, a peer that sent a long first string and then the rest a
/// byte at a time would have had it decoded once for every byte (with a
/// 64 KiB table, 15 s of the worker's time for 98 KB sent).
fn string_at(buf: &[u8], pos: &mut usize, n: u8, limit: u64) -> Result<Option<Str>, Error> {
    let Some(&first) = buf.get(*pos) else {
        return Ok(None);
    };
    let huffman = first & (1 << n) != 0;
    let large = stream_error("string length too large on the encoder stream");
    let Some(len) = read_int(buf, pos, n, large)? else {
        return Ok(None);
    };
    if len > limit {
        return Err(stream_error("a string longer than the table could hold"));
    }
    let start = *pos;
    let end = start + len as usize;
    if end > buf.len() {
        return Ok(None);
    }
    *pos = end;
    Ok(Some(Str {
        huffman,
        start,
        end,
    }))
}

/// Checks what the peer's encoder stream says (RFC 9204, section 4.3),
/// from after the stream type on. Returns how many bytes of `buf` were
/// read: whole instructions only, so the caller keeps the rest and calls
/// again with more.
///
/// The peer's encoder was told it has no dynamic table to fill
/// (`SETTINGS_QPACK_MAX_TABLE_CAPACITY` = 0): setting the capacity to zero
/// is the only thing it may say. Anything else is a connection error of
/// type `QPACK_ENCODER_STREAM_ERROR`.
pub(crate) fn encoder_stream(buf: &[u8]) -> Result<usize, Error> {
    let bad = |what| Error::new(Code::QpackEncoderStreamError, what);
    let mut done = 0;
    while let Some(&b) = buf.get(done) {
        // Set Dynamic Table Capacity: 001 capacity(5).
        if b & 0xe0 != 0x20 {
            return Err(bad("an insertion into a dynamic table of capacity zero"));
        }
        let mut pos = done;
        match read_int(buf, &mut pos, 5, bad("capacity too large"))? {
            Some(0) => done = pos,
            Some(_) => return Err(bad("a capacity above the one we allow, which is zero")),
            None => break,
        }
    }
    Ok(done)
}

/// Checks what the peer's decoder stream says (RFC 9204, section 4.4),
/// like [`encoder_stream`].
///
/// Our encoder never inserts into a dynamic table: the peer's decoder may
/// say that it gave up on a stream (Stream Cancellation), and nothing
/// else. Acknowledging a section that used no dynamic entry, or inserts
/// that were never made, is a connection error of type
/// `QPACK_DECODER_STREAM_ERROR`.
pub(crate) fn decoder_stream(buf: &[u8]) -> Result<usize, Error> {
    let bad = |what| Error::new(Code::QpackDecoderStreamError, what);
    let mut done = 0;
    while let Some(&b) = buf.get(done) {
        if b & 0x80 != 0 {
            return Err(bad("acknowledgment of a section without dynamic entries"));
        }
        if b & 0x40 == 0 {
            return Err(bad("insert count increment without any insertion"));
        }
        // Stream Cancellation: 01 stream id(6).
        let mut pos = done;
        match read_int(buf, &mut pos, 6, bad("stream id too large"))? {
            Some(_) => done = pos,
            None => break,
        }
    }
    Ok(done)
}

/// What QPACK must guarantee for any input, for the fuzz target and the
/// randomised tests: `block` either fails or decodes to fields that our
/// encoder turns into a section decoding back to the same fields; and the
/// two stream checkers never read past what they report. Returns `true`
/// if `block` decoded.
#[cfg(any(test, fuzzing))]
pub(crate) fn check(block: &[u8]) -> bool {
    for stream in [encoder_stream, decoder_stream] {
        if let Ok(used) = stream(block) {
            assert!(used <= block.len());
            // What was read is whole instructions: reading it alone gives
            // the same answer.
            assert_eq!(stream(&block[..used]), Ok(used));
        }
    }
    let mut fields = Vec::new();
    if decode(block, |n, v| fields.push((n.to_vec(), v.to_vec()))).is_err() {
        return false;
    }
    let mut out = Vec::new();
    Encoder::begin(&mut out);
    for (i, (n, v)) in fields.iter().enumerate() {
        let index = [Index::Yes, Index::No, Index::Never][(i + block.len()) % 3];
        Encoder::field(n, v, index, &mut out);
    }
    let mut back = Vec::new();
    decode(&out, |n, v| back.push((n.to_vec(), v.to_vec()))).expect("a section of ours decodes");
    assert_eq!(back, fields);
    true
}

/// What the dynamic table must guarantee for any input, for the fuzz
/// target and the randomised tests. `input`: a byte choosing the capacity
/// we allow (32 bytes to 8 KiB), two bytes giving the length of the
/// encoder stream that follows, then field sections, each after a byte
/// giving its length.
///
/// The encoder stream read in pieces does what it does read whole (same
/// error or none, same insertions, same size), the table never counts
/// above the capacity, and a section either fails, waits for insertions
/// or decodes to fields that our encoder turns into a section decoding
/// back to the same fields. Returns `true` if a section decoded with the
/// table's help.
#[cfg(any(test, fuzzing))]
pub(crate) fn check_table(input: &[u8]) -> bool {
    let Some((&cap, rest)) = input.split_first() else {
        return false;
    };
    let max = 32 * (u64::from(cap) + 1) * 2;
    let Some((len, rest)) = rest.split_first_chunk::<2>() else {
        return false;
    };
    let len = usize::from(u16::from_be_bytes(*len)).min(rest.len());
    let (stream, mut sections) = rest.split_at(len);

    let mut whole = Table::new(max);
    let whole_result = whole.encoder_stream(stream);
    assert!(whole.size <= max);
    // In pieces, as a QUIC stream may deliver it: what was read is kept,
    // the rest comes again with more.
    let mut pieces = Table::new(max);
    let mut held = Vec::new();
    let mut seed = u32::from(cap) | 1;
    let mut fed = 0;
    let mut pieces_result = Ok(0);
    while fed < stream.len() {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let n = (1 + (seed >> 16) as usize % 7).min(stream.len() - fed);
        held.extend_from_slice(&stream[fed..fed + n]);
        fed += n;
        match pieces.encoder_stream(&held) {
            Ok(used) => {
                assert!(used <= held.len());
                held.drain(..used);
            }
            Err(e) => {
                pieces_result = Err(e);
                break;
            }
        }
        assert!(pieces.size <= max);
    }
    match (&whole_result, &pieces_result) {
        (Ok(used), Ok(_)) => {
            assert_eq!(held.len(), stream.len() - used, "pieces kept another rest");
        }
        (Err(a), Err(b)) => assert_eq!(a.code, b.code),
        // An error found whole lies in an instruction that pieces may not
        // have completed yet only if it is the last one; then the
        // pieces read everything before it.
        (Err(_), Ok(_)) => assert!(!held.is_empty()),
        (Ok(_), Err(e)) => panic!("an error read in pieces only: {e}"),
    }
    if whole_result.is_ok() {
        assert_eq!(whole.inserted, pieces.inserted);
        assert_eq!(whole.size, pieces.size);
    }

    let mut used_table = false;
    while let Some((&n, rest)) = sections.split_first() {
        let n = usize::from(n).min(rest.len());
        let (block, rest) = rest.split_at(n);
        sections = rest;
        let Ok(prefix) = whole.prefix(block) else {
            continue;
        };
        if prefix.required > whole.inserted {
            continue;
        }
        let mut fields = Vec::new();
        if whole
            .decode(block, prefix, |n, v| fields.push((n.to_vec(), v.to_vec())))
            .is_err()
        {
            continue;
        }
        used_table |= prefix.required > 0;
        let mut out = Vec::new();
        Encoder::begin(&mut out);
        for (n, v) in &fields {
            Encoder::field(n, v, Index::Yes, &mut out);
        }
        let mut back = Vec::new();
        decode(&out, |n, v| back.push((n.to_vec(), v.to_vec())))
            .expect("a section of ours decodes");
        assert_eq!(back, fields);
    }
    used_table
}
