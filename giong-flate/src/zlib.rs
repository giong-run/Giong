//! zlib (RFC 1950): deflate data between a 2-byte header and an Adler-32
//! trailer.

use crate::checksum::Adler32;
use crate::deflate::Deflate;
use crate::error::{Error, ErrorKind};
use crate::inflate::{inflate_into, Inflate, Step};

/// Compresses `data` as a zlib stream at `level` (0 to 9).
///
/// ```
/// let z = giong_flate::zlib::compress(b"hello", 6);
/// assert_eq!(giong_flate::zlib::decompress(&z, 100).unwrap(), b"hello");
/// ```
pub fn compress(data: &[u8], level: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    let mut e = Encoder::new(level);
    e.compress(data, true, &mut out);
    out
}

/// Decompresses a zlib stream that holds at most `limit` bytes. The data
/// must end where the stream does.
pub fn decompress(data: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let Some(head) = data.get(..2) else {
        return Err(Error::new(
            ErrorKind::Truncated,
            "the zlib data ends early",
            data.len(),
        ));
    };
    if !is_header(head) {
        let what = if head[1] & 0x20 != 0 {
            "the zlib stream needs a preset dictionary"
        } else {
            "the zlib header is not valid"
        };
        return Err(Error::new(ErrorKind::Header, what, 2));
    }
    // The deflate data straight into the output, then the trailer.
    let mut d = Inflate::new();
    let mut out = Vec::new();
    let read =
        2 + inflate_into(&mut d, &data[2..], &mut out, limit, 0).map_err(|e| e.shifted(2))?;
    let Some(trailer) = data.get(read..read + 4) else {
        return Err(Error::new(
            ErrorKind::Truncated,
            "the zlib data ends early",
            data.len(),
        ));
    };
    let mut adler = Adler32::new();
    adler.update(&out);
    if u32::from_be_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) != adler.value() {
        return Err(Error::new(
            ErrorKind::Checksum,
            "the zlib Adler-32 does not match the data",
            read + 4,
        ));
    }
    if read + 4 != data.len() {
        return Err(Error::new(
            ErrorKind::TrailingData,
            "bytes follow the end of the zlib stream",
            read + 4,
        ));
    }
    Ok(out)
}

/// Whether `b` starts with a zlib header (RFC 1950 section 2.2): deflate
/// with a window of at most 32 KiB, a valid check, no preset dictionary.
pub fn is_header(b: &[u8]) -> bool {
    let [cmf, flg, ..] = *b else {
        return false;
    };
    cmf & 0x0f == 8
        && cmf >> 4 <= 7
        && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0
        && flg & 0x20 == 0
}

/// A zlib encoder that takes its input in pieces.
#[derive(Debug)]
pub struct Encoder {
    deflate: Deflate,
    adler: Adler32,
    started: bool,
}

impl Encoder {
    /// An encoder at `level` (0 to 9).
    pub fn new(level: u8) -> Self {
        Self {
            deflate: Deflate::new(level),
            adler: Adler32::new(),
            started: false,
        }
    }

    /// Back to the start of a new stream, keeping the memory.
    pub fn reset(&mut self) {
        self.deflate.reset();
        self.adler = Adler32::new();
        self.started = false;
    }

    /// Compresses `input`, appending what is ready to `out`; with `last`,
    /// the stream ends (with its trailer).
    pub fn compress(&mut self, input: &[u8], last: bool, out: &mut Vec<u8>) {
        if !self.started {
            // A 32 KiB window, deflate; FLEVEL as zlib sets it.
            let flevel: u16 = match self.deflate.level() {
                0 | 1 => 0,
                2..=5 => 1,
                6 => 2,
                _ => 3,
            };
            let mut h: u16 = 0x78 << 8 | flevel << 6;
            h += 31 - h % 31;
            out.extend_from_slice(&h.to_be_bytes());
            self.started = true;
        }
        self.adler.update(input);
        self.deflate.compress(input, last, out);
        if last {
            out.extend_from_slice(&self.adler.value().to_be_bytes());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Header,
    Data,
    Trailer,
    Done,
}

/// A zlib decoder that takes its input and gives its output in pieces.
#[derive(Debug)]
pub struct Decoder {
    phase: Phase,
    inflate: Inflate,
    held: Vec<u8>,
    adler: Adler32,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// A decoder at the start of a stream.
    pub fn new() -> Self {
        Self {
            phase: Phase::Header,
            inflate: Inflate::new(),
            held: Vec::new(),
            adler: Adler32::new(),
        }
    }

    /// Back to the start, keeping the memory.
    pub fn reset(&mut self) {
        self.phase = Phase::Header;
        self.inflate.reset();
        self.held.clear();
        self.adler = Adler32::new();
    }

    /// Whether the stream ended, its trailer checked.
    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// Decodes from `input` into `output` until the input is used up, the
    /// output is full or the stream ends. Input that is not consumed must
    /// be passed again, followed by more.
    pub fn decompress(&mut self, input: &[u8], output: &mut [u8]) -> Result<Step, Error> {
        let mut ip = 0;
        let mut op = 0;
        loop {
            match self.phase {
                Phase::Header | Phase::Trailer => {
                    let need = if self.phase == Phase::Header { 2 } else { 4 };
                    let take = (need - self.held.len()).min(input.len() - ip);
                    self.held.extend_from_slice(&input[ip..ip + take]);
                    ip += take;
                    if self.held.len() < need {
                        break;
                    }
                    if self.phase == Phase::Header {
                        if !is_header(&self.held) {
                            let what = if self.held[1] & 0x20 != 0 {
                                "the zlib stream needs a preset dictionary"
                            } else {
                                "the zlib header is not valid"
                            };
                            return Err(Error::new(ErrorKind::Header, what, ip));
                        }
                        self.phase = Phase::Data;
                    } else {
                        let want = u32::from_be_bytes([
                            self.held[0],
                            self.held[1],
                            self.held[2],
                            self.held[3],
                        ]);
                        if want != self.adler.value() {
                            return Err(Error::new(
                                ErrorKind::Checksum,
                                "the zlib Adler-32 does not match the data",
                                ip,
                            ));
                        }
                        self.phase = Phase::Done;
                    }
                    self.held.clear();
                }
                Phase::Data => {
                    let step = self
                        .inflate
                        .decompress(&input[ip..], &mut output[op..])
                        .map_err(|e| e.shifted(ip))?;
                    self.adler.update(&output[op..op + step.written]);
                    ip += step.read;
                    op += step.written;
                    if self.inflate.is_done() {
                        self.phase = Phase::Trailer;
                    } else {
                        break;
                    }
                }
                Phase::Done => break,
            }
        }
        Ok(Step {
            read: ip,
            written: op,
        })
    }
}
