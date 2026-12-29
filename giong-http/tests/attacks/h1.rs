//! HTTP/1.1 attacks on `Server` (RFC 9112): request smuggling in every
//! published shape (CL.TE, TE.CL, TE.TE, the chunk-extension and trailer
//! variants of 2025-2026, 0.CL and early-response desync), slow clients
//! (Slowloris, slow bodies, partial requests on a kept-alive connection)
//! and floods of pipelined requests or header fields.
//!
//! A smuggling test hides `GET /smuggled` where a server that frames the
//! message differently from a proxy in front of it would read it as a
//! request of its own. The handler counts `/smuggled`; it must stay at 0.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use giong_http::Server;

use crate::attack::{Meter, KIB, MIB};
use crate::Target;
#[cfg(target_os = "linux")]
use crate::LARGE_FILE_LEN;

const MS: Duration = Duration::from_millis(1);

const SMUGGLED: &str = "GET /smuggled HTTP/1.1\r\nHost: x\r\n\r\n";

/// Everything the server sends until it closes or goes quiet for `quiet`.
fn read_all(stream: &mut TcpStream, quiet: Duration) -> (Vec<u8>, bool) {
    stream.set_read_timeout(Some(quiet)).unwrap();
    let mut got = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return (got, true),
            Ok(n) => got.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return (got, false)
            }
            Err(_) => return (got, true),
        }
    }
}

/// The status codes of the responses in `bytes`.
fn statuses(bytes: &[u8]) -> Vec<u16> {
    let text = String::from_utf8_lossy(bytes);
    text.match_indices("HTTP/1.1 ")
        .filter_map(|(i, _)| text.get(i + 9..i + 12)?.parse().ok())
        .collect()
}

/// Sends `message`; asserts the server refused it with `status`, closed
/// the connection and never ran the request hidden in it.
fn refused(target: &Target, message: &str, status: u16) {
    let mut s = target.connect();
    s.write_all(message.as_bytes()).unwrap();
    let (got, closed) = read_all(&mut s, Duration::from_secs(5));
    let got_statuses = statuses(&got);
    assert_eq!(
        got_statuses.first(),
        Some(&status),
        "{message:?}: {}",
        String::from_utf8_lossy(&got)
    );
    assert!(closed, "{message:?}: the connection stayed open");
    assert_eq!(target.smuggled(), 0, "{message:?}: a hidden request ran");
}

/// The classic shapes (CL.TE, TE.CL, TE.TE; Watchfire 2005, Kettle 2019)
/// and the obfuscations of `Transfer-Encoding` and `Content-Length`
/// collected since, as in CVE-2023-25690 (Apache), CVE-2023-46747 (F5),
/// CVE-2024-23452 (Apache bRPC), CVE-2025-32094 (Akamai, OPTIONS + obs-fold)
/// and CVE-2025-55315 (Kestrel). Each is refused with the connection
/// closed, so that no byte after it is read as a request.
#[test]
fn request_smuggling_heads() {
    let target = Target::start(Server::new());
    let body = format!("0\r\n\r\n{SMUGGLED}");
    let len = body.len();
    let cases: Vec<(String, u16)> = vec![
        // CL.TE and TE.CL.
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {len}\r\nTransfer-Encoding: chunked\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\n{body}"), 400),
        // TE.TE: two Transfer-Encoding fields, or codings a proxy may read
        // differently.
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: identity\r\n\r\n{body}"), 501),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: xchunked\r\n\r\n{body}"), 501),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked, identity\r\n\r\n{body}"), 501),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: \"chunked\"\r\n\r\n{body}"), 501),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\x0b\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding : chunked\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding\t: chunked\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\n Transfer-Encoding: chunked\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nX: y\r\n Transfer-Encoding: chunked\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding:\r\n chunked\r\n\r\n{body}"), 501),
        (format!("POST / HTTP/1.0\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding\0: chunked\r\n\r\n{body}"), 400),
        // Content-Length that two parsers read as two numbers.
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: {len}\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5, {len}\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: +{len}\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0x{len:x}\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {len}.0\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1e2\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 18446744073709551621\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length : {len}\r\n\r\n{body}"), 400),
        // Line endings a proxy may treat differently: a bare LF or CR
        // inside the head.
        (format!("POST / HTTP/1.1\r\nHost: x\nContent-Length: {len}\r\n\r\n{body}"), 400),
        (format!("POST / HTTP/1.1\r\nHost: x\r\nX: y\rContent-Length: {len}\r\n\r\n{body}"), 400),
        // Two Host fields, and an absolute target that names another host
        // (routing on one and serving the other).
        (format!("GET / HTTP/1.1\r\nHost: x\r\nHost: y\r\n\r\n{SMUGGLED}"), 400),
        (format!("GET http://y/ HTTP/1.1\r\nHost: x\r\n\r\n{SMUGGLED}"), 400),
        // A request line with extra spaces or a version a proxy may read
        // as HTTP/0.9.
        (format!("GET / HTTP/1.1 \r\nHost: x\r\n\r\n{SMUGGLED}"), 400),
        (format!("GET  / HTTP/1.1\r\nHost: x\r\n\r\n{SMUGGLED}"), 400),
        (format!("GET /\r\nHost: x\r\n\r\n{SMUGGLED}"), 400),
    ];
    for (message, status) in &cases {
        refused(&target, message, *status);
    }
}

/// The chunked body, where the smuggling of 2025 and 2026 moved: chunk
/// extensions holding a quoted line break ("funky chunks", actix-http's
/// RUSTSEC-2026-0553), bare LF in chunk lines and trailers (RUSTSEC-2026-0552,
/// CVE-2025-43859 in h11), framing fields in trailers (RUSTSEC-2026-0446),
/// chunk sizes that overflow or carry signs, spaces or a `0x` prefix, and
/// chunks longer than their size. Each body is refused and the connection
/// closed before the hidden request.
#[test]
fn request_smuggling_in_chunked_bodies() {
    let target = Target::start(Server::new());
    let head = "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    let bodies: &[(&str, u16)] = &[
        // Extensions: a quoted CRLF, a bare LF, a lone quote, controls.
        ("2;a=\"x\r\n\"\r\nxx\r\n0\r\n\r\n", 400),
        ("2;a=\"x\ny\"\r\nxx\r\n0\r\n\r\n", 400),
        ("2;a\nxx\r\n0\r\n\r\n", 400),
        ("2;a=b\rc\r\nxx\r\n0\r\n\r\n", 400),
        ("2;a=\0\r\nxx\r\n0\r\n\r\n", 400),
        // Line ends.
        ("2\nxx\r\n0\r\n\r\n", 400),
        ("2\r\nxx\n0\r\n\r\n", 400),
        ("2\r\nxx\r\n0\n\r\n", 400),
        ("2\r\nxx\r\n0\r\nX: y\n\r\n", 400),
        ("2\r\nxx\r\n0\r\n\n", 400),
        // Sizes.
        ("10000000000000002\r\nxx\r\n0\r\n\r\n", 400),
        ("ffffffffffffffff\r\nxx\r\n0\r\n\r\n", 413),
        ("0x2\r\nxx\r\n0\r\n\r\n", 400),
        ("+2\r\nxx\r\n0\r\n\r\n", 400),
        ("-2\r\nxx\r\n0\r\n\r\n", 400),
        (" 2\r\nxx\r\n0\r\n\r\n", 400),
        ("2 \r\nxx\r\n0\r\n\r\n", 400),
        ("\r\nxx\r\n0\r\n\r\n", 400),
        // A chunk longer than its size, or missing its CRLF.
        ("2\r\nxxx\r\n0\r\n\r\n", 400),
        ("2\r\nxx0\r\n\r\n", 400),
        // Trailer lines no header could be.
        ("0\r\nX y\r\n\r\n", 400),
        ("0\r\n y: folded\r\n\r\n", 400),
        ("0\r\nX: a\rb\r\n\r\n", 400),
    ];
    for (body, status) in bodies {
        refused(&target, &format!("{head}{body}{SMUGGLED}"), *status);
    }
    // Framing fields in trailers change nothing: the body ends where its
    // chunks say, and what follows is the next request, read as one.
    let mut s = target.connect();
    let message = format!(
        "{head}2\r\nxx\r\n0\r\nContent-Length: 100\r\nTransfer-Encoding: chunked\r\n\r\n\
         GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
    );
    s.write_all(message.as_bytes()).unwrap();
    let (got, _) = read_all(&mut s, Duration::from_secs(5));
    assert_eq!(
        statuses(&got),
        [200, 200],
        "{}",
        String::from_utf8_lossy(&got)
    );
    assert_eq!(target.smuggled(), 0);
}

/// A server that answers before it has read the body (a 413 for a body
/// too large, or an answer to `Expect: 100-continue` that refuses it)
/// must not read the body that follows as the next request: the 0.CL and
/// early-response desync of Kettle's "HTTP/1.1 must die" (2025).
#[test]
fn early_responses_do_not_read_the_body_as_a_request() {
    let target = Target::start(Server::new().max_body_size(1024));
    // A body over the limit, answered 413 before it is read.
    let body = format!("{SMUGGLED}{}", "x".repeat(4096));
    let message = format!(
        "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    refused(&target, &message, 413);
    // The same after `Expect: 100-continue`: the client sends the body
    // anyway, without waiting.
    let message = format!(
        "POST / HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    refused(&target, &message, 413);
    // A GET with a body: the body is the request's, not a request.
    let mut s = target.connect();
    let message = format!(
        "GET / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{SMUGGLED}\
         GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        SMUGGLED.len()
    );
    s.write_all(message.as_bytes()).unwrap();
    let (got, _) = read_all(&mut s, Duration::from_secs(5));
    assert_eq!(statuses(&got), [200, 200]);
    assert_eq!(target.smuggled(), 0);
}

/// Slowloris (2009, still the cheapest attack on a server): a head sent
/// a byte at a time, a body sent a byte at a time, and the same on a
/// kept-alive connection after a first request (actix-http's
/// RUSTSEC-2026-0554, where the header timeout started only once). Each
/// ends within the server's timeouts.
#[test]
fn slow_heads_and_bodies_slowloris() {
    let target = Target::start(
        Server::new()
            .request_timeout(Duration::from_millis(500))
            .min_body_rate(1024, Duration::from_millis(500)),
    );
    let drip = |s: &mut TcpStream, bytes: &[u8]| -> Duration {
        let start = Instant::now();
        for &b in bytes {
            if s.write_all(&[b]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            if start.elapsed() > Duration::from_secs(10) {
                break;
            }
        }
        let _ = read_all(s, Duration::from_secs(5));
        start.elapsed()
    };
    let long_head = format!(
        "GET / HTTP/1.1\r\nHost: x\r\nX-Long: {}\r\n\r\n",
        "a".repeat(400)
    );

    // A head, a byte at a time.
    let mut s = target.connect();
    let took = drip(&mut s, long_head.as_bytes());
    assert!(took < Duration::from_secs(4), "slow head held {took:?}");

    // A body, a byte at a time.
    let mut s = target.connect();
    s.write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 400\r\n\r\n")
        .unwrap();
    let took = drip(&mut s, &[b'b'; 400]);
    assert!(took < Duration::from_secs(4), "slow body held {took:?}");

    // A second head, slow, after a first request was served at once.
    let mut s = target.connect();
    s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut first = [0; 64];
    let _ = s.read(&mut first).unwrap();
    let took = drip(&mut s, long_head.as_bytes());
    assert!(
        took < Duration::from_secs(4),
        "slow second head held {took:?}"
    );
}

/// Pipelined requests from a client that never reads the answers: the
/// server stops reading once its answers are not taken, rather than
/// queueing them (as in the h2 PING case).
#[test]
fn pipelined_requests_from_a_client_that_does_not_read() {
    let target = Target::start(Server::new());
    let mut s = target.connect();
    let one = b"GET /bytes?n=1000 HTTP/1.1\r\nHost: x\r\n\r\n";
    let all: Vec<u8> = one
        .iter()
        .copied()
        .cycle()
        .take(one.len() * 500_000)
        .collect();
    let mark = target.measure();
    s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    let _ = s.write_all(&all);
    std::thread::sleep(Duration::from_millis(500));
    // About 1 KB of answer per 38-byte request: 500 MB if queued.
    target.heap_within(&mark, 2 * MIB, "unread pipelined requests");
    target.cpu_within(&mark, 2_000 * MS, "unread pipelined requests");
}

/// Clients that ask for a large file, or for a small one and then a large
/// answer from memory, close their sending side and read nothing. io_uring
/// reported the closed side at once, each time, room or not (up to Linux
/// 7.3.4): until December 2026 the server tried again without a pause, one
/// client took a whole CPU, and as each try counted as a sign of life,
/// `write_timeout` never ended it.
#[cfg(target_os = "linux")]
#[test]
fn files_for_clients_that_close_their_side_and_do_not_read() {
    let target = Target::start(Server::new().write_timeout(Duration::from_millis(500)));
    let large_file = "GET /large HTTP/1.1\r\nHost: x\r\n\r\n".to_owned();
    let after_a_file = format!(
        "GET /file?o=0&n=1000 HTTP/1.1\r\nHost: x\r\n\r\n\
         GET /bytes?n={LARGE_FILE_LEN} HTTP/1.1\r\nHost: x\r\n\r\n"
    );
    let client = |requests: &str| {
        let mut s = target.connect();
        s.write_all(requests.as_bytes()).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        s
    };
    for (what, requests, clients, heap) in [
        ("files not read after a half-close", large_file, 8, MIB),
        (
            "an answer behind a file, not read after a half-close",
            after_a_file,
            1,
            LARGE_FILE_LEN + MIB,
        ),
    ] {
        // What the server needs once, for the files and the driver.
        let _ = read_all(&mut client(&requests), 200 * MS);
        let mark = target.measure();
        let mut clients: Vec<_> = (0..clients).map(|_| client(&requests)).collect();
        std::thread::sleep(Duration::from_secs(2));
        target.heap_within(&mark, heap, what);
        // To fill the sockets takes most of it, on an emulated machine 100 ms.
        target.cpu_within(&mark, 400 * MS, what);
        for s in &mut clients {
            let (got, closed) = read_all(s, Duration::from_secs(5));
            assert!(closed, "{what}: open after the write timeout");
            let got = got.len() as u64;
            assert!(got < LARGE_FILE_LEN, "{what}: not given up, {got} B");
        }
    }
}

/// Clients that ask for a large answer from memory, close their sending side
/// and read nothing. With io_uring each such answer waited in a thread of the
/// kernel's until `write_timeout` (up to Linux 7.3.4, December 2026): they
/// count among the threads the process may have, and with a limit of 100 it
/// could start none of its own.
#[cfg(target_os = "linux")]
#[test]
fn answers_for_clients_that_close_their_side_and_do_not_read() {
    const CLIENTS: u64 = 12;
    const ANSWER: u64 = 6 * MIB;
    let what = "answers not read after a half-close";
    let target = Target::start(Server::new().write_timeout(Duration::from_secs(4)));
    let requests = format!("GET /bytes?n={ANSWER} HTTP/1.1\r\nHost: x\r\n\r\n");
    let mark = target.measure();
    let mut clients: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let mut s = target.connect();
            s.write_all(requests.as_bytes()).unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            s
        })
        .collect();
    // Until the sockets hold all they take.
    target.wait_until_idle_with(&mark, CLIENTS * ANSWER, what);
    let threads = Meter::kernel_threads();
    eprintln!("attack cost: {what}: {threads} kernel threads for {CLIENTS} clients");
    assert!(
        threads < CLIENTS as usize,
        "{what}: {threads} kernel threads"
    );
    target.heap_within(&mark, CLIENTS * ANSWER + MIB, what);
    let waiting = target.measure();
    target.wait_until_released(&mark, ANSWER, what);
    target.cpu_within(&waiting, 400 * MS, what);
    for s in &mut clients {
        let (got, closed) = read_all(s, Duration::from_secs(5));
        assert!(closed, "{what}: open after the write timeout");
        let got = got.len() as u64;
        assert!(got < ANSWER, "{what}: not given up, {got} B");
    }
}

/// Heads made of many fields, or one huge one: refused with 431 at
/// `max_head_size`, bounded in memory and linear in time.
#[test]
fn header_floods() {
    let target = Target::start(Server::new());
    // 1 MiB of small fields, past the 64 KiB limit.
    let mut s = target.connect();
    let mut head = String::from("GET / HTTP/1.1\r\nHost: x\r\n");
    while head.len() < 1 << 20 {
        head.push_str("a: b\r\n");
    }
    head.push_str("\r\n");
    let mark = target.measure();
    let _ = s.write_all(head.as_bytes());
    let (got, _) = read_all(&mut s, Duration::from_secs(5));
    assert_eq!(statuses(&got).first(), Some(&431));
    target.heap_within(&mark, 512 * KIB, "header flood");

    // 6,000 small fields within the limit: served, in linear time.
    let mut s = target.connect();
    let mut head = String::from("GET / HTTP/1.1\r\nHost: x\r\n");
    for i in 0..6_000 {
        head.push_str(&format!("a{}: b\r\n", i % 10));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mark = target.measure();
    s.write_all(head.as_bytes()).unwrap();
    let (got, _) = read_all(&mut s, Duration::from_secs(5));
    assert_eq!(statuses(&got).first(), Some(&200));
    target.heap_within(&mark, 512 * KIB, "many fields");
    target.cpu_within(&mark, 50 * MS, "many fields");
}
