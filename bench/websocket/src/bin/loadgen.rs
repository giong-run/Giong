//! The load generator: the same raw-frame client for every server, on a
//! multi-thread Tokio runtime (THREADS, default 3).
//!
//!   loadgen echo ADDR CONNS SIZE SECS [PIPELINE]
//!       CONNS connections to /echo, each with PIPELINE binary messages of
//!       SIZE bytes in flight (default 1). Prints messages/s and the
//!       round-trip p50/p99/p999 (µs, each message from its send to its
//!       echo).
//!   loadgen broadcast ADDR SUBS SIZE SECS [WINDOW]
//!       SUBS connections to /sub and one to /pub; the publisher keeps up
//!       to WINDOW messages (default 1) not yet delivered to every
//!       subscriber. Prints deliveries/s and, with WINDOW 1, the time from
//!       a publish to its last delivery (p50/p99/p999, µs).
//!   loadgen chat ADDR USERS RATE SIZE SECS
//!       USERS connections to /chat, together sending RATE messages a
//!       second of SIZE bytes (at least 16: the first 8 hold the send
//!       time, the next 8 the time the server handled it, if it says);
//!       the server sends each to every user. Prints sent/s,
//!       deliveries/s, the share of offered deliveries that arrived and
//!       the time from a send to each delivery (p50/p99/p999 µs), split
//!       at the server's handler when the server stamped the messages.
//!   loadgen idle ADDR CONNS SECS
//!       CONNS connections to /echo that send nothing, held SECS seconds;
//!       prints "ready" once all are open, for the caller to measure.
//!
//! Frames are masked with a fixed key (servers unmask every key the same
//! way) and built once per run.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;

const KEY: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0x82];
    let n = payload.len();
    if n < 126 {
        f.push(0x80 | n as u8);
    } else if n < 65536 {
        f.push(0x80 | 126);
        f.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        f.push(0x80 | 127);
        f.extend_from_slice(&(n as u64).to_be_bytes());
    }
    f.extend_from_slice(&KEY);
    f.extend(payload.iter().enumerate().map(|(i, b)| b ^ KEY[i % 4]));
    f
}

/// A connection after the handshake, with a read buffer.
struct Conn {
    s: TcpStream,
    buf: Vec<u8>,
    start: usize,
    end: usize,
}

impl Conn {
    async fn open(addr: &str, path: &str) -> std::io::Result<Conn> {
        let mut s = TcpStream::connect(addr).await?;
        s.set_nodelay(true)?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await?;
        let mut c = Conn {
            s,
            buf: vec![0; 1 << 17],
            start: 0,
            end: 0,
        };
        loop {
            let n = c.s.read(&mut c.buf[c.end..]).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            c.end += n;
            if let Some(p) = c.buf[..c.end].windows(4).position(|w| w == b"\r\n\r\n") {
                if !c.buf.starts_with(b"HTTP/1.1 101") {
                    let head = String::from_utf8_lossy(&c.buf[..p]).into_owned();
                    return Err(std::io::Error::other(head));
                }
                c.start = p + 4;
                return Ok(c);
            }
        }
    }

    /// Reads one whole server frame and returns its payload length.
    async fn next(&mut self) -> std::io::Result<usize> {
        loop {
            let have = &self.buf[self.start..self.end];
            if have.len() >= 2 {
                let (len, head) = match have[1] & 0x7f {
                    126 if have.len() >= 4 => (u16::from_be_bytes([have[2], have[3]]) as usize, 4),
                    127 if have.len() >= 10 => (
                        u64::from_be_bytes(have[2..10].try_into().unwrap()) as usize,
                        10,
                    ),
                    126 | 127 => (usize::MAX, 0),
                    n => (n as usize, 2),
                };
                if len != usize::MAX && have.len() >= head + len {
                    self.start += head + len;
                    return Ok(len);
                }
                if len != usize::MAX && head + len > self.buf.len() {
                    self.buf.resize(head + len, 0);
                }
            }
            if self.start > 0 {
                self.buf.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                self.start = 0;
            }
            let n = self.s.read(&mut self.buf[self.end..]).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            self.end += n;
        }
    }
}

fn percentiles(mut v: Vec<u32>) -> String {
    if v.is_empty() {
        return "p50 - p99 - p999 -".into();
    }
    v.sort_unstable();
    let at = |q: f64| v[((v.len() as f64 * q) as usize).min(v.len() - 1)];
    format!("p50 {} p99 {} p999 {}", at(0.5), at(0.99), at(0.999))
}

async fn echo(addr: String, conns: usize, size: usize, secs: u64, pipeline: usize) {
    let msg = Arc::new(frame(&vec![b'x'; size]));
    let stop = Arc::new(AtomicBool::new(false));
    let mut opened = Vec::new();
    for _ in 0..conns {
        opened.push(Conn::open(&addr, "/echo").await.expect("connect"));
    }
    // Warm-up: one round each.
    for c in &mut opened {
        c.s.write_all(&msg).await.unwrap();
        c.next().await.unwrap();
    }
    let start = Instant::now();
    let tasks: Vec<_> = opened
        .into_iter()
        .map(|mut c| {
            let (msg, stop) = (msg.clone(), stop.clone());
            tokio::spawn(async move {
                let mut lat = Vec::new();
                let mut count = 0u64;
                let batch: Vec<u8> = msg.repeat(pipeline);
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    c.s.write_all(&batch).await.unwrap();
                    for _ in 0..pipeline {
                        c.next().await.unwrap();
                    }
                    count += pipeline as u64;
                    if pipeline == 1 {
                        lat.push(t.elapsed().as_micros() as u32);
                    }
                }
                (count, lat)
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    stop.store(true, Ordering::Relaxed);
    let (mut total, mut lat) = (0, Vec::new());
    for t in tasks {
        let (n, l) = t.await.unwrap();
        total += n;
        lat.extend(l);
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "echo conns {conns} size {size} pipeline {pipeline} msgs/s {:.0} {}",
        total as f64 / elapsed,
        percentiles(lat)
    );
}

async fn broadcast(addr: String, subs: usize, size: usize, secs: u64, window: u64) {
    let delivered = Arc::new(AtomicU64::new(0));
    let notify = Arc::new(Notify::new());
    let mut conns = Vec::new();
    for _ in 0..subs {
        conns.push(Conn::open(&addr, "/sub").await.expect("connect"));
    }
    let mut publisher = Conn::open(&addr, "/pub").await.expect("connect");
    tokio::time::sleep(Duration::from_millis(500)).await;
    for mut c in conns {
        let (delivered, notify) = (delivered.clone(), notify.clone());
        tokio::spawn(async move {
            while c.next().await.is_ok() {
                delivered.fetch_add(1, Ordering::Relaxed);
                notify.notify_one();
            }
        });
    }
    let msg = frame(&vec![b'x'; size]);
    let subs = subs as u64;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let start = Instant::now();
    let mut sent = 0u64;
    let mut lat = Vec::new();
    let mut sent_at = std::collections::VecDeque::new();
    let mut done = 0u64;
    while Instant::now() < deadline {
        while sent - done < window {
            publisher.s.write_all(&msg).await.unwrap();
            sent_at.push_back(Instant::now());
            sent += 1;
        }
        notify.notified().await;
        let now_done = delivered.load(Ordering::Relaxed) / subs;
        while done < now_done {
            let t = sent_at.pop_front().unwrap();
            if window == 1 {
                lat.push(t.elapsed().as_micros() as u32);
            }
            done += 1;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "broadcast subs {subs} size {size} window {window} msgs/s {:.0} deliveries/s {:.0} {}",
        done as f64 / elapsed,
        (done * subs) as f64 / elapsed,
        percentiles(lat)
    );
}

async fn idle(addr: String, conns: usize, secs: u64) {
    let mut held = Vec::with_capacity(conns);
    for i in 0..conns {
        match Conn::open(&addr, "/echo").await {
            Ok(c) => held.push(c),
            Err(e) => panic!("connection {i}: {e}"),
        }
    }
    println!("ready {}", held.len());
    tokio::time::sleep(Duration::from_secs(secs)).await;
    // Still open: every connection answers.
    let ping = frame(b"p");
    let mut ok = 0;
    for c in &mut held {
        if c.s.write_all(&ping).await.is_ok() && c.next().await.is_ok() {
            ok += 1;
        }
    }
    println!("idle conns {conns} alive {ok}");
}

/// A chat room: USERS connections to /chat, each sending RATE/USERS
/// messages a second (SIZE bytes, the first 8 the send time); the server
/// sends every message to every user in the room. Prints messages sent/s,
/// deliveries/s, the share of expected deliveries that arrived, and the
/// time from a send to each delivery (p50/p99/p999, µs, 1 in 8 sampled).
async fn chat(addr: String, users: usize, rate: u64, size: usize, secs: u64) {
    use tokio::io::AsyncRead;
    // The send time, and the time the server handled the message if it
    // wrote one into bytes 8..16 (0 if not).
    async fn next_ts<R: AsyncRead + Unpin>(
        r: &mut R,
        buf: &mut Vec<u8>,
        start: &mut usize,
        end: &mut usize,
    ) -> std::io::Result<(u64, u64)> {
        loop {
            let have = &buf[*start..*end];
            if have.len() >= 2 {
                let (len, head) = match have[1] & 0x7f {
                    126 if have.len() >= 4 => (u16::from_be_bytes([have[2], have[3]]) as usize, 4),
                    126 | 127 => (usize::MAX, 0),
                    n => (n as usize, 2),
                };
                if len != usize::MAX && have.len() >= head + len {
                    let p = *start + head;
                    let ts = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
                    let at = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
                    *start += head + len;
                    return Ok((ts, at));
                }
            }
            if *start > 0 {
                buf.copy_within(*start..*end, 0);
                *end -= *start;
                *start = 0;
            }
            let n = r.read(&mut buf[*end..]).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            *end += n;
        }
    }
    // Room for the two times.
    let size = size.max(16);
    // Wall-clock nanoseconds: the server can read the send time too.
    let clock = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    };
    let stop = Arc::new(AtomicBool::new(false));
    let delivered = Arc::new(AtomicU64::new(0));
    let sent = Arc::new(AtomicU64::new(0));
    let mut conns = Vec::new();
    for _ in 0..users {
        conns.push(Conn::open(&addr, "/chat").await.expect("connect"));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let gap = Duration::from_secs_f64(users as f64 / rate as f64);
    let mut readers = Vec::new();
    let measuring = Arc::new(AtomicBool::new(false));
    for (i, c) in conns.into_iter().enumerate() {
        let (mut r, mut w) = c.s.into_split();
        let (mut buf, mut st, mut en) = (c.buf, c.start, c.end);
        let (stop2, sent2, delivered2, measuring2) = (
            stop.clone(),
            sent.clone(),
            delivered.clone(),
            measuring.clone(),
        );
        tokio::spawn(async move {
            // Spread the users' sends over one gap.
            tokio::time::sleep(gap.mul_f64(i as f64 / users as f64)).await;
            let mut tick = tokio::time::interval(gap);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut payload = vec![b'x'; size];
            // Bytes 8..16 stay 0 unless the server writes the time it
            // handled the message there (the SPLIT servers).
            payload[8..16].fill(0);
            while !stop2.load(Ordering::Relaxed) {
                tick.tick().await;
                let ts = clock();
                payload[..8].copy_from_slice(&ts.to_le_bytes());
                if w.write_all(&frame(&payload)).await.is_err() {
                    break;
                }
                if measuring2.load(Ordering::Relaxed) {
                    sent2.fetch_add(1, Ordering::Relaxed);
                }
            }
            drop(w);
        });
        let (stop3, measuring3) = (stop.clone(), measuring.clone());
        readers.push(tokio::spawn(async move {
            let mut lat = Vec::new();
            let mut split = Vec::new();
            let mut k = 0u64;
            while !stop3.load(Ordering::Relaxed) {
                let Ok((ts, at)) = next_ts(&mut r, &mut buf, &mut st, &mut en).await else {
                    break;
                };
                if measuring3.load(Ordering::Relaxed) {
                    delivered2.fetch_add(1, Ordering::Relaxed);
                    k += 1;
                    if k % 8 == 0 {
                        let now = clock();
                        lat.push((now.saturating_sub(ts) / 1000) as u32);
                        if at != 0 {
                            split.push((
                                (at.saturating_sub(ts) / 1000) as u32,
                                (now.saturating_sub(at) / 1000) as u32,
                            ));
                        }
                    }
                }
            }
            (lat, split)
        }));
    }
    // Warm-up, then measure SECS.
    tokio::time::sleep(Duration::from_secs(2)).await;
    measuring.store(true, Ordering::Relaxed);
    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    measuring.store(false, Ordering::Relaxed);
    let elapsed = start.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let (s, d) = (
        sent.load(Ordering::Relaxed),
        delivered.load(Ordering::Relaxed),
    );
    let (mut lat, mut split) = (Vec::new(), Vec::new());
    for r in readers {
        if let Ok(Ok((l, sp))) = tokio::time::timeout(Duration::from_millis(300), r).await {
            lat.extend(l);
            split.extend(sp);
        }
    }
    println!(
        "chat users {users} rate {rate} size {size} sent/s {:.0} deliveries/s {:.0} arrived {:.3} {}",
        s as f64 / elapsed,
        d as f64 / elapsed,
        d as f64 / (s as f64 * users as f64).max(1.0),
        percentiles(lat)
    );
    if !split.is_empty() {
        let (inb, out): (Vec<u32>, Vec<u32>) = split.into_iter().unzip();
        println!("  to the server's handler {}", percentiles(inb));
        println!("  from the handler on     {}", percentiles(out));
    }
    std::process::exit(0);
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let n = |i: usize, d: u64| a.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let threads = std::env::var("THREADS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(3);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .unwrap();
    let addr = a[2].clone();
    match a[1].as_str() {
        "echo" => rt.block_on(echo(
            addr,
            n(3, 1) as usize,
            n(4, 20) as usize,
            n(5, 10),
            n(6, 1) as usize,
        )),
        "broadcast" => rt.block_on(broadcast(
            addr,
            n(3, 1000) as usize,
            n(4, 20) as usize,
            n(5, 10),
            n(6, 1),
        )),
        "chat" => rt.block_on(chat(
            addr,
            n(3, 1000) as usize,
            n(4, 1000),
            n(5, 64) as usize,
            n(6, 10),
        )),
        "idle" => rt.block_on(idle(addr, n(3, 10000) as usize, n(4, 5))),
        m => panic!("unknown mode {m}"),
    }
}
