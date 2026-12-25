//! The benchmark routes on giong, hand-rolled HTTP parser.
//!
//! Deliberately the same program as `bench/monoio` and `bench/tokio-raw`:
//! same parser, same buffers, no timeouts. `examples/http.rs` in the main
//! crate is the fuller server (timeouts, limits, graceful shutdown).
use std::hint::black_box;
use std::io::Write;

use giong::net::{TcpListener, TcpStream};

fn fib(n: u32) -> u64 { if n < 2 { n as u64 } else { fib(n - 1) + fib(n - 2) } }

/// The most a connection may hold of a request not complete yet: a 1 MiB
/// body (bench/lab) and its head.
const MAX_PENDING: usize = (1 << 20) + 64 * 1024;

fn find_head_end(b: &[u8]) -> Option<usize> { b.windows(4).position(|w| w == b"\r\n\r\n") }

fn content_length(head: &[u8]) -> usize {
    for line in head.split(|&c| c == b'\n') {
        if line.len() > 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            return line[15..].iter().filter(|c| c.is_ascii_digit())
                .fold(0usize, |a, &c| a * 10 + (c - b'0') as usize);
        }
    }
    0
}

fn path_of(head: &[u8]) -> &[u8] {
    let mut it = head.split(|&c| c == b' ');
    it.next();
    it.next().unwrap_or(b"/")
}

fn query_n(q: &[u8]) -> u32 {
    q.split(|&c| c == b'&').find(|kv| kv.starts_with(b"n="))
        .map(|kv| kv[2..].iter().take_while(|c| c.is_ascii_digit())
            .fold(0u32, |a, &c| a * 10 + (c - b'0') as u32))
        .unwrap_or(25)
}

/// `received` is the length of the request's body.
fn respond(path: &[u8], received: usize, out: &mut Vec<u8>, body: &mut Vec<u8>) {
    body.clear();
    let (route, query) = match path.iter().position(|&c| c == b'?') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (path, &b""[..]),
    };
    match route {
        b"/json" => body.extend_from_slice(br#"{"message":"Hello, World!"}"#),
        b"/users" => {
            body.push(b'[');
            for i in 0..100u32 {
                if i > 0 { body.push(b','); }
                let _ = write!(body, r#"{{"id":{i},"name":"User {i}","email":"user{i}@example.com","active":{},"score":{}}}"#,
                    i % 2 == 0, i as f64 * 1.5);
            }
            body.push(b']');
        }
        b"/compute" => { let _ = write!(body, r#"{{"result":{}}}"#, fib(black_box(query_n(query)))); }
        // The benchmark lab's payloads (bench/lab): an answer of `n` bytes,
        // and a request body of any size, counted.
        b"/bytes" => body.resize(query_n(query) as usize, b'x'),
        b"/upload" => { let _ = write!(body, r#"{{"received":{received}}}"#); }
        _ => {
            out.extend_from_slice(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return;
        }
    }
    let _ = write!(out, "HTTP/1.1 200 OK\r\nServer: native\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
    out.extend_from_slice(body);
}



/// Handles every complete request in `buf`; returns how many bytes were
/// consumed. `need` becomes the length of the incomplete request left, when
/// its head is in (so that a large body is not searched again for every
/// chunk that arrives), and 0 otherwise.
fn handle_requests(buf: &[u8], out: &mut Vec<u8>, body: &mut Vec<u8>, need: &mut usize) -> usize {
    let mut used = 0;
    *need = 0;
    while let Some(end) = find_head_end(&buf[used..]) {
        let head = &buf[used..used + end];
        let total = end + 4 + content_length(head);
        if buf.len() - used < total {
            *need = total;
            break;
        }
        respond(path_of(head), total - end - 4, out, body);
        used += total;
    }
    used
}

async fn serve(stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let mut pending: Vec<u8> = Vec::new();
    let mut need = 0;
    let mut out: Vec<u8> = Vec::with_capacity(8192);
    let mut body: Vec<u8> = Vec::with_capacity(16384);
    // The connection's last request was larger than a receive buffer of
    // the pool: the next one is received straight into `pending`, which
    // has kept the room, as `bench/tokio-raw` reads into the buffer its
    // connection has grown.
    let mut large = false;
    loop {
        if large {
            if pending.capacity() - pending.len() < 2048 {
                pending.reserve(8192);
            }
            let (res, buf) = stream.recv_into(std::mem::take(&mut pending)).await;
            pending = buf;
            match res {
                Ok(n) if n > 0 => {}
                _ => return,
            }
            if pending.len() >= need {
                let whole = pending.len();
                let used = handle_requests(&pending, &mut out, &mut body, &mut need);
                pending.drain(..used);
                // Small requests again: back to the pool's buffers.
                large = used == 0 || whole >= 16384;
            }
            if pending.len() > MAX_PENDING {
                return;
            }
            if !out.is_empty() {
                let (res, buf) = stream.write_all(out).await;
                out = buf;
                if res.is_err() {
                    return;
                }
                out.clear();
            }
            continue;
        }
        let chunk = match stream.recv().await {
            Ok(chunk) if !chunk.is_empty() => chunk,
            _ => return,
        };
        if pending.is_empty() {
            let used = handle_requests(&chunk, &mut out, &mut body, &mut need);
            pending.extend_from_slice(&chunk[used..]);
        } else {
            pending.extend_from_slice(&chunk);
            if pending.len() >= need {
                let used = handle_requests(&pending, &mut out, &mut body, &mut need);
                pending.drain(..used);
            }
        }
        drop(chunk);
        if pending.len() > MAX_PENDING {
            return;
        }
        // A large body still to come: receive it straight into `pending`
        // rather than copying it out of pool buffers (`recv_into`).
        while need > pending.len() + 16384 && need <= MAX_PENDING {
            large = true;
            pending.reserve(need - pending.len());
            let (res, buf) = stream.recv_into(std::mem::take(&mut pending)).await;
            pending = buf;
            match res {
                Ok(n) if n > 0 => {}
                _ => return,
            }
        }
        if need != 0 && pending.len() >= need {
            let used = handle_requests(&pending, &mut out, &mut body, &mut need);
            pending.drain(..used);
        }
        if !out.is_empty() {
            let (res, buf) = stream.write_all(out).await;
            out = buf;
            if res.is_err() {
                return;
            }
            out.clear();
        }
    }
}

fn main() {
    // One worker per CPU the process is allowed to run on (the default), each
    // with its own listener; the benchmark scripts choose the CPUs with taskset.
    // GIONG_SPIN_US=<microseconds> turns on busy-polling before sleeping.
    let mut builder = giong::Builder::new();
    // GIONG_WORKERS=N: N workers instead of one per CPU, where the CPUs cannot
    // be chosen from outside (bench/macos.py).
    if let Some(n) = std::env::var("GIONG_WORKERS").ok().and_then(|v| v.parse().ok()) {
        builder = builder.workers(n);
    }
    if let Some(us) = std::env::var("GIONG_SPIN_US").ok().and_then(|v| v.parse().ok()) {
        builder = builder.spin_before_park(std::time::Duration::from_micros(us));
    }
    // GIONG_SPIN_WHEN_BUSY_US=<microseconds>: the same, only after short sleeps.
    if let Some(us) = std::env::var("GIONG_SPIN_WHEN_BUSY_US").ok().and_then(|v| v.parse().ok()) {
        builder = builder.spin_when_busy(std::time::Duration::from_micros(us));
    }
    // GIONG_MAX_SEND_DELAY_US=<microseconds>: Builder::max_send_delay.
    if let Some(us) = std::env::var("GIONG_MAX_SEND_DELAY_US").ok().and_then(|v| v.parse().ok()) {
        builder = builder.max_send_delay(std::time::Duration::from_micros(us));
    }
    // GIONG_SHORT_POLLS_FIRST=1: Builder::short_polls_first.
    if std::env::var("GIONG_SHORT_POLLS_FIRST").is_ok_and(|v| v == "1") {
        builder = builder.short_polls_first(true);
    }
    // GIONG_RECV_BUFS=<count>,<size> overrides the receive buffer pool.
    if let Some((count, size)) = std::env::var("GIONG_RECV_BUFS").ok().and_then(|v| {
        let (count, size) = v.split_once(',')?;
        Some((count.parse().ok()?, size.parse().ok()?))
    }) {
        builder = builder.recv_buffers(count, size);
    }
    let runtime = builder.build().expect("giong runtime");
    runtime
        .run(|_worker| async {
            let listener = TcpListener::bind(bench_addr(3006)).expect("bind");
            loop {
                if let Ok(stream) = listener.accept().await {
                    giong::spawn(serve(stream));
                }
            }
        })
        .expect("giong runtime");
}

/// `BENCH_HOST` (default 127.0.0.1) lets bench/workers.sh drive the server
/// from another machine.
fn bench_addr(port: u16) -> String {
    let host = std::env::var("BENCH_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    format!("{host}:{port}")
}
