//! Ranges of a file past its end, over HTTP/1.1 and HTTP/2: the over-read
//! of HTTP.sys's IIS2Bleed (CVE-2026-145705, December 2026). There, a
//! multi-range request whose first range starts at the end of a cached file
//! left a stale range count, and the extra part was sent from past the end
//! of the file's buffer: memory of the worker process, keys included,
//! went out in a `206` response.
//!
//! giong-http parses no `Range` header; a handler that does gives
//! [`Body::file_range`](giong_http::Body::file_range) an offset and a
//! length, which may run past the end of the file (a range a handler did
//! not check, a file cut short while it is served). Whatever they are, the
//! client gets the bytes the file has from that offset and nothing else:
//! the connection (HTTP/1.1) or the stream (HTTP/2) then ends without the
//! rest, so the client can tell. Before each range, the same connection
//! carries a large response of [`SECRET`] bytes, so that a buffer reused
//! from it and sent past what a read filled would show. HTTP/3 has the
//! same test in `h3.rs`, HTTPS in `tests/tls.rs`.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use giong_http::Server;

use crate::h2wire::*;
use crate::{file_byte, served_file, Target, FILE_LEN, SECRET};

/// Offsets and lengths that run past the end of the file: across its end,
/// from exactly its end (IIS2Bleed's first range), from beyond it, one
/// byte too long from the start, and an end past `u64::MAX`.
pub const RANGES: &[(u64, u64)] = &[
    (FILE_LEN as u64 - 1_000, 200_000),
    (FILE_LEN as u64, 4_096),
    (FILE_LEN as u64 + 5_000, 100),
    (0, FILE_LEN as u64 + 1),
    (u64::MAX - 10, 100),
];

/// What the file holds from `offset`: all a response may carry.
pub fn file_from(offset: u64) -> Vec<u8> {
    let start = usize::try_from(offset).unwrap_or(FILE_LEN).min(FILE_LEN);
    (start..FILE_LEN).map(file_byte).collect()
}

/// Asserts that `body`, sent for the range at `offset`, is a start of what
/// the file holds there, and holds no byte of another response.
pub fn only_the_file(body: &[u8], offset: u64, what: &str) {
    assert!(
        !body.contains(&SECRET),
        "{what}: {} bytes of another response went out with the file",
        body.iter().filter(|&&b| b == SECRET).count()
    );
    let file = file_from(offset);
    assert!(
        body.len() <= file.len(),
        "{what}: {} bytes sent, the file has {} from offset {offset}",
        body.len(),
        file.len()
    );
    assert!(
        body == &file[..body.len()],
        "{what}: bytes other than the file's were sent"
    );
}

/// Everything the server sends until it closes the connection, for 20 s
/// at most.
fn read_to_close(stream: &mut TcpStream) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut got = Vec::new();
    let mut chunk = [0; 16 * 1024];
    while Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => return got,
            Ok(n) => got.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(_) => return got,
        }
    }
    panic!("the connection is still open after a range past the end of the file");
}

/// HTTP/1.1: a large response of [`SECRET`], then the range, on one
/// connection. The client gets the head (with the length asked for), what
/// the file has, and the end of the connection.
#[test]
fn file_ranges_past_the_end_send_only_the_file_over_http1_iis2bleed() {
    served_file();
    let target = Target::start(Server::new());
    for &(offset, len) in RANGES {
        let what = format!("HTTP/1.1, {len} bytes from {offset}");
        let mut s = target.connect();
        s.write_all(
            format!(
                "GET /secret?n=300000 HTTP/1.1\r\nHost: x\r\n\r\n\
                 GET /file?o={offset}&n={len} HTTP/1.1\r\nHost: x\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
        let got = read_to_close(&mut s);
        let secret_head = got
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("{what}: no response"))
            + 4;
        let rest = &got[secret_head + 300_000..];
        assert!(
            rest.starts_with(b"HTTP/1.1 206 "),
            "{what}: {}",
            String::from_utf8_lossy(&rest[..rest.len().min(200)])
        );
        let head_end = rest.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&rest[..head_end]).to_ascii_lowercase();
        assert!(
            head.contains(&format!("content-length: {len}\r\n")),
            "{what}: {head}"
        );
        only_the_file(&rest[head_end..], offset, &what);
    }
    assert_eq!(target.smuggled(), 0);
}

/// HTTP/2: the same on streams of one connection, each range after a
/// large response of [`SECRET`] on the stream before it. The stream of the
/// range is reset without END_STREAM; the connection serves on.
#[test]
fn file_ranges_past_the_end_send_only_the_file_over_http2_iis2bleed() {
    served_file();
    let target = Target::start(Server::new());
    // Windows wide enough that nothing waits for the client.
    let mut c = Conn::open(target.connect(), &[(INITIAL_WINDOW_SIZE, 1 << 24)]);
    c.ack();
    let mut out = Vec::new();
    window_update(&mut out, 0, 1 << 30);
    c.send(&out);
    for &(offset, len) in RANGES {
        let what = format!("HTTP/2, {len} bytes from {offset}");
        let (secret, file) = (c.new_stream(), c.new_stream());
        let mut out = Vec::new();
        headers(&mut out, secret, &request("GET", "/secret?n=300000"), true);
        headers(
            &mut out,
            file,
            &request("GET", &format!("/file?o={offset}&n={len}")),
            true,
        );
        c.send(&out);
        let ended = |f: &Frame| {
            f.stream == file
                && (f.kind == RST_STREAM || f.flags & END_STREAM != 0 && f.kind == DATA)
        };
        let frames = c.frames_until(|frames| frames.iter().any(ended));
        let body: Vec<u8> = frames
            .iter()
            .filter(|f| f.kind == DATA && f.stream == file)
            .flat_map(|f| f.payload.iter().copied())
            .collect();
        only_the_file(&body, offset, &what);
        assert!(
            frames
                .iter()
                .any(|f| f.kind == RST_STREAM && f.stream == file),
            "{what}: the stream was not reset: {frames:?}"
        );
        assert!(
            !frames
                .iter()
                .any(|f| f.stream == file && f.kind == DATA && f.flags & END_STREAM != 0),
            "{what}: a body cut short ended as if it were whole"
        );
        // Give back what the connection's window lent, for the next round.
        let mut out = Vec::new();
        let taken: usize = frames
            .iter()
            .filter(|f| f.kind == DATA)
            .map(|f| f.payload.len())
            .sum();
        window_update(&mut out, 0, taken as u32);
        c.send(&out);
    }
    // The connection still serves.
    let id = c.new_stream();
    let mut out = Vec::new();
    headers(&mut out, id, &request("GET", "/"), true);
    c.send(&out);
    let frames =
        c.frames_until(|frames| frames.iter().any(|f| f.stream == id && f.kind == HEADERS));
    assert!(
        frames.iter().any(|f| f.stream == id && f.kind == HEADERS),
        "the connection stopped serving: {frames:?}"
    );
}
