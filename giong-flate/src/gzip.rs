//! gzip (RFC 1952): deflate data between a header and a CRC-32 and
//! length trailer. A gzip file may hold several members one after the
//! other; decoding gives their data joined.

use crate::checksum::Crc32;
use crate::deflate::Deflate;
use crate::error::{Error, ErrorKind};
use crate::inflate::{inflate_into, Inflate, Step};

/// The longest file name, comment or extra field read in a header.
const MAX_FIELD: usize = 64 * 1024;

/// Compresses `data` as one gzip member at `level` (0 to 9).
///
/// ```
/// let gz = giong_flate::gzip::compress(b"hello", 6);
/// assert_eq!(giong_flate::gzip::decompress(&gz, 100).unwrap(), b"hello");
/// ```
pub fn compress(data: &[u8], level: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    let mut e = Encoder::new(level);
    e.compress(data, true, &mut out);
    out
}

/// Decompresses gzip data (every member) that holds at most `limit`
/// bytes. The data must end where the last member does.
pub fn decompress(data: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let mut d = Inflate::new();
    let mut out = Vec::new();
    let mut read = 0;
    loop {
        let Some(head) = header(&data[read..]).map_err(|e| e.shifted(read))? else {
            return Err(Error::new(
                ErrorKind::Truncated,
                "the gzip data ends inside a member",
                data.len(),
            ));
        };
        read += head;
        // The deflate data straight into the output. The last member's
        // size ends the data: the size to expect when there is one member.
        let start = out.len();
        let hint = match data.len().checked_sub(4).filter(|_| start == 0) {
            Some(at) => u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]),
            None => 0,
        } as usize;
        read += inflate_into(
            &mut d,
            &data[read..],
            &mut out,
            limit - start,
            hint.min(limit),
        )
        .map_err(|e| e.shifted(read))?;
        let Some(t) = data.get(read..read + 8) else {
            return Err(Error::new(
                ErrorKind::Truncated,
                "the gzip data ends inside a member",
                data.len(),
            ));
        };
        let crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
        let size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
        read += 8;
        let mut c = Crc32::new();
        c.update(&out[start..]);
        if crc != c.value() {
            return Err(Error::new(
                ErrorKind::Checksum,
                "the gzip CRC-32 does not match the data",
                read,
            ));
        }
        if size != (out.len() - start) as u32 {
            return Err(Error::new(
                ErrorKind::Checksum,
                "the gzip length does not match the data",
                read,
            ));
        }
        if read == data.len() {
            return Ok(out);
        }
    }
}

/// A gzip encoder that takes its input in pieces.
#[derive(Debug)]
pub struct Encoder {
    deflate: Deflate,
    crc: Crc32,
    size: u32,
    started: bool,
}

impl Encoder {
    /// An encoder at `level` (0 to 9).
    pub fn new(level: u8) -> Self {
        Self {
            deflate: Deflate::new(level),
            crc: Crc32::new(),
            size: 0,
            started: false,
        }
    }

    /// Back to the start of a new member, keeping the memory.
    pub fn reset(&mut self) {
        self.deflate.reset();
        self.crc = Crc32::new();
        self.size = 0;
        self.started = false;
    }

    /// Compresses `input`, appending what is ready to `out`; with `last`,
    /// the member ends (with its trailer).
    pub fn compress(&mut self, input: &[u8], last: bool, out: &mut Vec<u8>) {
        if !self.started {
            // Magic, deflate, no flags, no time, extra flags (2: smallest,
            // 4: fastest), OS 255 (unknown).
            let xfl = match self.deflate.level() {
                1 => 4,
                9 => 2,
                _ => 0,
            };
            out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255]);
            self.started = true;
        }
        self.crc.update(input);
        self.size = self.size.wrapping_add(input.len() as u32);
        self.deflate.compress(input, last, out);
        if last {
            out.extend_from_slice(&self.crc.value().to_le_bytes());
            out.extend_from_slice(&self.size.to_le_bytes());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Header,
    Data,
    Trailer,
}

/// A gzip decoder that takes its input and gives its output in pieces,
/// member after member.
///
/// ```
/// let gz = giong_flate::gzip::compress(b"pieces", 6);
/// let mut d = giong_flate::gzip::Decoder::new();
/// let mut out = [0u8; 16];
/// let mut n = 0;
/// for piece in gz.chunks(3) {
///     let mut piece = piece;
///     while !piece.is_empty() {
///         let step = d.decompress(piece, &mut out[n..]).unwrap();
///         piece = &piece[step.read..];
///         n += step.written;
///     }
/// }
/// d.finish().unwrap();
/// assert_eq!(&out[..n], b"pieces");
/// ```
#[derive(Debug)]
pub struct Decoder {
    phase: Phase,
    inflate: Inflate,
    /// The header or trailer read so far.
    held: Vec<u8>,
    crc: Crc32,
    size: u32,
    members: u64,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// A decoder at the start of the data.
    pub fn new() -> Self {
        Self {
            phase: Phase::Header,
            inflate: Inflate::new(),
            held: Vec::new(),
            crc: Crc32::new(),
            size: 0,
            members: 0,
        }
    }

    /// Back to the start, keeping the memory.
    pub fn reset(&mut self) {
        self.phase = Phase::Header;
        self.inflate.reset();
        self.held.clear();
        self.crc = Crc32::new();
        self.size = 0;
        self.members = 0;
    }

    /// Members decoded whole so far.
    pub fn members(&self) -> u64 {
        self.members
    }

    /// Decodes from `input` into `output` until the input is used up or
    /// the output is full. Input that is not consumed must be passed
    /// again, followed by more.
    pub fn decompress(&mut self, input: &[u8], output: &mut [u8]) -> Result<Step, Error> {
        let mut ip = 0;
        let mut op = 0;
        loop {
            match self.phase {
                Phase::Header => {
                    if ip == input.len() {
                        break;
                    }
                    // Take bytes into `held` until the header is whole.
                    let before = self.held.len();
                    let take = (input.len() - ip).min(MAX_FIELD * 3 + 16 - before);
                    self.held.extend_from_slice(&input[ip..ip + take]);
                    match header(&self.held).map_err(|e| e.shifted(ip))? {
                        None => {
                            ip += take;
                            if self.held.len() >= MAX_FIELD * 3 + 16 {
                                return Err(Error::new(
                                    ErrorKind::Header,
                                    "a gzip header is too long",
                                    ip,
                                ));
                            }
                        }
                        Some(len) => {
                            ip += len - before;
                            self.held.clear();
                            self.inflate.reset();
                            self.crc = Crc32::new();
                            self.size = 0;
                            self.phase = Phase::Data;
                        }
                    }
                }
                Phase::Data => {
                    let step = self
                        .inflate
                        .decompress(&input[ip..], &mut output[op..])
                        .map_err(|e| e.shifted(ip))?;
                    let written = &output[op..op + step.written];
                    self.crc.update(written);
                    self.size = self.size.wrapping_add(written.len() as u32);
                    ip += step.read;
                    op += step.written;
                    if self.inflate.is_done() {
                        self.phase = Phase::Trailer;
                    } else {
                        break;
                    }
                }
                Phase::Trailer => {
                    let take = (8 - self.held.len()).min(input.len() - ip);
                    self.held.extend_from_slice(&input[ip..ip + take]);
                    ip += take;
                    if self.held.len() < 8 {
                        break;
                    }
                    let h = &self.held;
                    let crc = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
                    let size = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
                    if crc != self.crc.value() {
                        return Err(Error::new(
                            ErrorKind::Checksum,
                            "the gzip CRC-32 does not match the data",
                            ip,
                        ));
                    }
                    if size != self.size {
                        return Err(Error::new(
                            ErrorKind::Checksum,
                            "the gzip length does not match the data",
                            ip,
                        ));
                    }
                    self.held.clear();
                    self.members += 1;
                    self.phase = Phase::Header;
                }
            }
        }
        Ok(Step {
            read: ip,
            written: op,
        })
    }

    /// Checks that the data ended after a whole member (at least one).
    pub fn finish(&self) -> Result<(), Error> {
        if self.phase == Phase::Header && self.held.is_empty() && self.members > 0 {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::Truncated,
                "the gzip data ends inside a member",
                0,
            ))
        }
    }
}

/// The length of the gzip member header at the start of `b` (RFC 1952
/// section 2.3), or `None` if it needs more bytes.
fn header(b: &[u8]) -> Result<Option<usize>, Error> {
    let bad = |what: &'static str| Err(Error::new(ErrorKind::Header, what, 0));
    if !b.is_empty() && b[0] != 0x1f || b.len() >= 2 && b[1] != 0x8b {
        return bad("the gzip magic bytes are missing: the data is not gzip");
    }
    if b.len() < 10 {
        return Ok(None);
    }
    if b[2] != 8 {
        return bad("the gzip header names a method other than deflate");
    }
    let flags = b[3];
    if flags & 0xe0 != 0 {
        return bad("the gzip header has reserved flags set");
    }
    let mut at = 10;
    if flags & 0x04 != 0 {
        // FEXTRA
        let Some(len) = b.get(at..at + 2) else {
            return Ok(None);
        };
        at += 2 + usize::from(u16::from_le_bytes([len[0], len[1]]));
    }
    for flag in [0x08, 0x10] {
        // FNAME, FCOMMENT: zero-terminated.
        if flags & flag != 0 {
            match b.get(at..).and_then(|r| r.iter().position(|&c| c == 0)) {
                Some(end) => at += end + 1,
                None if b.len().saturating_sub(at) > MAX_FIELD => {
                    return bad("the gzip header has a name or comment longer than 64 KiB")
                }
                None => return Ok(None),
            }
        }
    }
    if flags & 0x02 != 0 {
        // FHCRC: the low 16 bits of the CRC-32 of the header before it.
        let Some(h) = b.get(at..at + 2) else {
            return Ok(None);
        };
        let want = u16::from_le_bytes([h[0], h[1]]);
        if want != crate::checksum::crc32(&b[..at]) as u16 {
            return bad("the gzip header's CRC-16 does not match it");
        }
        at += 2;
    }
    Ok((b.len() >= at).then_some(at))
}
