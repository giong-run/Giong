//! HTTP/2 written by hand (RFC 9113, RFC 7541), so that an attacker can
//! send what no real client would.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// How long a test waits for the answer it expects before it fails.
pub const WAIT: Duration = Duration::from_secs(30);

pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

pub const DATA: u8 = 0;
pub const HEADERS: u8 = 1;
pub const PRIORITY: u8 = 2;
pub const RST_STREAM: u8 = 3;
pub const SETTINGS: u8 = 4;
pub const PING: u8 = 6;
pub const GOAWAY: u8 = 7;
pub const WINDOW_UPDATE: u8 = 8;
pub const CONTINUATION: u8 = 9;

pub const END_STREAM: u8 = 0x1;
pub const ACK: u8 = 0x1;
pub const END_HEADERS: u8 = 0x4;

pub const INITIAL_WINDOW_SIZE: u16 = 4;

pub const FLOW_CONTROL_ERROR: u32 = 3;
pub const CANCEL: u32 = 8;
pub const COMPRESSION_ERROR: u32 = 9;
pub const ENHANCE_YOUR_CALM: u32 = 11;

pub fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    let len = payload.len() as u32;
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

pub fn settings(out: &mut Vec<u8>, pairs: &[(u16, u32)]) {
    let mut payload = Vec::new();
    for &(id, value) in pairs {
        payload.extend_from_slice(&id.to_be_bytes());
        payload.extend_from_slice(&value.to_be_bytes());
    }
    frame(out, SETTINGS, 0, 0, &payload);
}

pub fn settings_ack(out: &mut Vec<u8>) {
    frame(out, SETTINGS, ACK, 0, &[]);
}

pub fn window_update(out: &mut Vec<u8>, stream: u32, increment: u32) {
    frame(out, WINDOW_UPDATE, 0, stream, &increment.to_be_bytes());
}

pub fn rst(out: &mut Vec<u8>, stream: u32, code: u32) {
    frame(out, RST_STREAM, 0, stream, &code.to_be_bytes());
}

pub fn ping(out: &mut Vec<u8>) {
    frame(out, PING, 0, 0, &[0; 8]);
}

/// An HPACK integer with an `n`-bit prefix, the prefix's other bits set
/// from `first`.
pub fn integer(out: &mut Vec<u8>, first: u8, n: u32, mut value: usize) {
    let max = (1usize << n) - 1;
    if value < max {
        out.push(first | value as u8);
        return;
    }
    out.push(first | max as u8);
    value -= max;
    while value >= 128 {
        out.push((value % 128) as u8 | 0x80);
        value /= 128;
    }
    out.push(value as u8);
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    integer(out, 0, 7, s.len());
    out.extend_from_slice(s);
}

/// A literal field without indexing, with a new name.
pub fn literal(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.push(0);
    string(out, name);
    string(out, value);
}

/// A literal field with incremental indexing (it enters the dynamic
/// table), with a new name.
pub fn literal_indexed(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.push(0x40);
    string(out, name);
    string(out, value);
}

/// A field from the tables, by index: 62 is the newest dynamic entry.
pub fn indexed(out: &mut Vec<u8>, index: usize) {
    integer(out, 0x80, 7, index);
}

/// The header block of `GET path`.
pub fn request(method: &str, path: &str) -> Vec<u8> {
    let mut block = Vec::new();
    literal(&mut block, b":method", method.as_bytes());
    literal(&mut block, b":scheme", b"http");
    literal(&mut block, b":path", path.as_bytes());
    literal(&mut block, b":authority", b"localhost");
    block
}

pub fn headers(out: &mut Vec<u8>, stream: u32, block: &[u8], end_stream: bool) {
    let flags = END_HEADERS | if end_stream { END_STREAM } else { 0 };
    frame(out, HEADERS, flags, stream, block);
}

/// A frame read from the server.
#[derive(Debug)]
pub struct Frame {
    pub kind: u8,
    pub flags: u8,
    pub stream: u32,
    pub payload: Vec<u8>,
}

/// How the server ended a connection.
#[derive(Debug, PartialEq)]
pub enum End {
    GoAway(u32, String),
    /// Closed (or reset) without a GOAWAY.
    Closed,
    /// Still open after the time allowed.
    Open,
}

/// A connection, after the preface and an empty SETTINGS.
pub struct Conn {
    pub stream: TcpStream,
    buf: Vec<u8>,
    pub next_id: u32,
    /// Bytes read from the server so far.
    pub received: usize,
    /// SETTINGS acknowledgements seen by [`flood`](Self::flood) and
    /// [`end`](Self::end) so far.
    pub settings_acks: usize,
}

impl Conn {
    pub fn open(stream: TcpStream, settings_pairs: &[(u16, u32)]) -> Self {
        let mut out = PREFACE.to_vec();
        settings(&mut out, settings_pairs);
        let mut conn = Self {
            stream,
            buf: Vec::new(),
            next_id: 1,
            received: 0,
            settings_acks: 0,
        };
        conn.send(&out);
        conn
    }

    /// Acknowledges the server's SETTINGS, on its own, right after the
    /// preface: put at the start of a flood, the acknowledgement waits for
    /// the flood's first write.
    pub fn ack(&mut self) {
        let mut out = Vec::new();
        settings_ack(&mut out);
        self.send(&out);
    }

    /// Writes all of `bytes`; false when the server closed first.
    pub fn send(&mut self, bytes: &[u8]) -> bool {
        self.stream.write_all(bytes).is_ok()
    }

    /// Writes `bytes` while reading what the server sends, so that neither
    /// side blocks on a full socket; returns how the server ended the
    /// connection if it did.
    pub fn flood(&mut self, bytes: &[u8]) -> Option<End> {
        self.stream.set_nonblocking(true).unwrap();
        let mut written = 0;
        let mut end = None;
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut chunk = vec![0; 64 * 1024];
        while written < bytes.len() && Instant::now() < deadline {
            let mut progress = false;
            match self.stream.write(&bytes[written..]) {
                Ok(n) => {
                    written += n;
                    progress = n > 0;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    self.received += n;
                    progress = true;
                    if let Some(found) = self.scan_goaway() {
                        end = Some(found);
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            if !progress {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        self.stream.set_nonblocking(false).unwrap();
        end
    }

    /// The first GOAWAY in what was read, dropping whole frames before it.
    fn scan_goaway(&mut self) -> Option<End> {
        while self.buf.len() >= 9 {
            let len = u32::from_be_bytes([0, self.buf[0], self.buf[1], self.buf[2]]) as usize;
            if self.buf.len() < 9 + len {
                return None;
            }
            let kind = self.buf[3];
            if kind == SETTINGS && self.buf[4] & ACK != 0 {
                self.settings_acks += 1;
            }
            let payload = self.buf[9..9 + len].to_vec();
            self.buf.drain(..9 + len);
            if kind == GOAWAY && payload.len() >= 8 {
                let code = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                return Some(End::GoAway(
                    code,
                    String::from_utf8_lossy(&payload[8..]).into_owned(),
                ));
            }
        }
        None
    }

    /// The next frame, or `None` once the connection is closed.
    pub fn read_frame(&mut self) -> Option<Frame> {
        self.try_read_frame().ok().flatten()
    }

    /// [`read_frame`](Self::read_frame), telling a connection the server
    /// closed (`Ok(None)`, or a reset) from one it kept open past the
    /// stream's read timeout (`Err`, `WouldBlock` or `TimedOut`).
    pub fn try_read_frame(&mut self) -> std::io::Result<Option<Frame>> {
        loop {
            if self.buf.len() >= 9 {
                let len = u32::from_be_bytes([0, self.buf[0], self.buf[1], self.buf[2]]) as usize;
                if self.buf.len() >= 9 + len {
                    let frame = Frame {
                        kind: self.buf[3],
                        flags: self.buf[4],
                        stream: u32::from_be_bytes(self.buf[5..9].try_into().unwrap())
                            & 0x7fff_ffff,
                        payload: self.buf[9..9 + len].to_vec(),
                    };
                    self.buf.drain(..9 + len);
                    return Ok(Some(frame));
                }
            }
            let mut chunk = [0; 16 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err(e)
                }
                Err(_) => return Ok(None),
                Ok(n) => {
                    self.received += n;
                    self.buf.extend_from_slice(&chunk[..n]);
                }
            }
        }
    }

    /// Reads until the server sends GOAWAY or closes, for `within` at most.
    pub fn end(&mut self, within: Duration) -> End {
        self.end_unless(within, |_| false)
    }

    /// [`end`](Self::end), but `Open` as soon as `open` says that what the
    /// server sent so far shows the connection is fine.
    pub fn end_unless(&mut self, within: Duration, open: impl Fn(&Self) -> bool) -> End {
        self.stream.set_read_timeout(Some(within)).unwrap();
        if let Some(end) = self.scan_goaway() {
            return end;
        }
        let deadline = Instant::now() + within;
        loop {
            if open(self) || Instant::now() >= deadline {
                return End::Open;
            }
            let mut chunk = [0; 16 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) => return End::Closed,
                Ok(n) => {
                    self.received += n;
                    self.buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = self.scan_goaway() {
                        return end;
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return End::Open
                }
                Err(_) => return End::Closed,
            }
        }
    }

    /// The frames that arrive until `done` says they are what the test
    /// waits for, the connection ends, or [`WAIT`] passes. A slow build
    /// (ThreadSanitizer, a loaded runner) only takes longer; the test then
    /// checks what came.
    pub fn frames_until(&mut self, mut done: impl FnMut(&[Frame]) -> bool) -> Vec<Frame> {
        let deadline = Instant::now() + WAIT;
        let mut frames = Vec::new();
        while !done(&frames) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.stream.set_read_timeout(Some(left)).unwrap();
            match self.read_frame() {
                Some(frame) => frames.push(frame),
                None => break,
            }
        }
        frames
    }

    /// Goes on numbering streams after those of `ids`, which a test used
    /// for frames it built before the connection opened.
    pub fn continue_from(&mut self, ids: Ids) {
        self.next_id = ids.0 * 2 + 1;
    }

    pub fn new_stream(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 2;
        id
    }
}

/// Client stream ids (1, 3, 5...) for frames built before the connection
/// opens. The attacks build their floods first, then connect: building tens
/// of megabytes takes longer than the server's deadlines in a slow build
/// (ThreadSanitizer took over 60 s for the SETTINGS flood, and the server
/// closed the idle connection meanwhile), and those deadlines are not what
/// the attacks test.
#[derive(Default)]
pub struct Ids(u32);

impl Ids {
    pub fn next(&mut self) -> u32 {
        self.0 += 1;
        self.0 * 2 - 1
    }
}

/// Asserts the connection ended with a GOAWAY of `code` whose debug data
/// starts with `giong_code` (empty: any).
pub fn assert_goaway(end: &End, code: u32, giong_code: &str, what: &str) {
    match end {
        End::GoAway(got, debug) => {
            assert_eq!(*got, code, "{what}: GOAWAY code ({debug})");
            assert!(debug.starts_with(giong_code), "{what}: {debug}");
        }
        other => panic!("{what}: ended with {other:?}, not a GOAWAY"),
    }
}
