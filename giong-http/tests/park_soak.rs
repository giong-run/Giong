//! Soak of parked connections (`Server::park_idle_after`): keep-alive clients
//! that pause for random times across the park time and the idle timeout,
//! send requests in pieces around the park, close, and outnumber
//! `max_connections`, so that parked connections are revived, expire and are
//! evicted over and over. Checks every answer, that no client waits for an
//! answer or a close for more than 10 s, and, at the end, that the worker is
//! back to its tasks and descriptors of the start and that its memory did
//! not grow.
//!
//! It runs for `GIONG_SOAK_SECS` seconds (default 60), so it is not part of
//! the normal test run:
//!
//! ```text
//! GIONG_SOAK_SECS=7200 cargo test --release -p giong-http --test park_soak -- --ignored --nocapture
//! ```
//!
//! `GIONG_DRIVER=epoll` soaks the epoll driver.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_http::{Request, Response, Server};

/// Client threads, each with one connection at a time.
const CLIENTS: usize = 64;
/// Fewer than the clients, so that new connections evict idle ones.
const MAX_CONNECTIONS: usize = 48;
const PARK: Duration = Duration::from_millis(50);
const IDLE: Duration = Duration::from_millis(500);
/// The longest a client waits for an answer or a close.
const STALL: Duration = Duration::from_secs(10);

async fn echo(req: Request) -> Response {
    Response::text(format!("{} {}", req.path(), req.body().len()))
}

#[derive(Default)]
struct Counts {
    answers: AtomicU64,
    closed_idle: AtomicU64,
    closed_early: AtomicU64,
    connects: AtomicU64,
}

/// A small xorshift, so that each client has its own reproducible sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

enum Got {
    Answer(String),
    Closed,
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).expect("connect");
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(STALL)).unwrap();
    s
}

/// Reads one answer, or the end of the stream (or a reset) before it.
fn read_answer(s: &mut TcpStream) -> Got {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            assert!(head.starts_with("HTTP/1.1 200"), "status: {head}");
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().unwrap())
                })
                .expect("content-length");
            while buf.len() < end + 4 + len {
                match s.read(&mut chunk) {
                    Ok(0) => panic!("closed inside an answer"),
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) => panic!("reading an answer: {e}"),
                }
            }
            return Got::Answer(String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).to_string());
        }
        match s.read(&mut chunk) {
            Ok(0) => {
                assert!(buf.is_empty(), "closed after part of an answer");
                return Got::Closed;
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {
                assert!(buf.is_empty(), "reset after part of an answer");
                return Got::Closed;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                panic!("no answer and no close within {STALL:?}")
            }
            Err(e) => panic!("reading: {e}"),
        }
    }
}

fn client(id: u64, addr: SocketAddr, stop: &AtomicBool, counts: &Counts) {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (id + 1).wrapping_mul(0x2545_F491_4F6C_DD1D));
    let mut n = 0u64;
    'connections: while !stop.load(Ordering::Relaxed) {
        let mut s = connect(addr);
        counts.connects.fetch_add(1, Ordering::Relaxed);
        let mut paused = Duration::ZERO;
        while !stop.load(Ordering::Relaxed) {
            n += 1;
            let path = format!("/c{id}/{n}");
            let body = rng.below(64) as usize;
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: t\r\nContent-Length: {body}\r\n\r\n{}",
                "x".repeat(body)
            );
            // Now and then in two pieces, the second after the park time.
            let sent = if rng.below(8) == 0 {
                let cut = request.len() / 2;
                s.write_all(&request.as_bytes()[..cut]).and_then(|()| {
                    std::thread::sleep(Duration::from_millis(30 + rng.below(60)));
                    s.write_all(&request.as_bytes()[cut..])
                })
            } else {
                s.write_all(request.as_bytes())
            };
            let got = match sent {
                Ok(()) => read_answer(&mut s),
                Err(_) => Got::Closed,
            };
            match got {
                Got::Answer(text) => {
                    assert_eq!(text, format!("{path} {body}"));
                    counts.answers.fetch_add(1, Ordering::Relaxed);
                }
                Got::Closed => {
                    // The server closes a connection idle for its timeout, or
                    // one it evicts to make room; a request sent as that
                    // happens is not answered (as with any keep-alive
                    // server), and the client reconnects.
                    if paused >= IDLE - Duration::from_millis(20) {
                        counts.closed_idle.fetch_add(1, Ordering::Relaxed);
                    } else {
                        counts.closed_early.fetch_add(1, Ordering::Relaxed);
                    }
                    continue 'connections;
                }
            }
            match rng.below(20) {
                0 => continue 'connections,
                1..=9 => paused = Duration::from_millis(rng.below(40)),
                10..=17 => paused = Duration::from_millis(40 + rng.below(400)),
                _ => paused = Duration::from_millis(400 + rng.below(300)),
            }
            std::thread::sleep(paused);
        }
    }
}

fn worker_tasks(handle: &giong::Handle) -> usize {
    let (tx, rx) = mpsc::channel();
    drop(handle.spawn_on(0, move || async move {
        let _ = tx.send(giong::observe::snapshot().tasks);
    }));
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}

/// What the descriptors are, for a failure.
fn fd_list() -> String {
    let mut fds: Vec<String> = std::fs::read_dir("/proc/self/fd")
        .map(|d| {
            d.filter_map(|e| {
                let e = e.ok()?;
                let to = std::fs::read_link(e.path()).ok()?;
                Some(format!(
                    "{}={}",
                    e.file_name().to_string_lossy(),
                    to.display()
                ))
            })
            .collect()
        })
        .unwrap_or_default();
    fds.sort();
    fds.join(" ")
}

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

/// Waits for the clients' connections to be gone from the server, parked
/// ones included (they have no task): back to `tasks` tasks and `fds`
/// descriptors.
fn settle(handle: &giong::Handle, tasks: usize, fds: usize) {
    let start = Instant::now();
    loop {
        let (now, open) = (worker_tasks(handle), open_fds());
        if now == tasks && open == fds {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{now} tasks and {open} descriptors, not {tasks} and {fds}, 30 s after the \
             clients stopped: {}",
            fd_list()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "runs for GIONG_SOAK_SECS (default 60); run with --ignored"]
fn parked_connections_soak() {
    let secs: u64 = std::env::var("GIONG_SOAK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let rt = giong::Builder::new()
        .workers(1)
        .shutdown_grace(Duration::from_secs(5))
        .build()
        .unwrap();
    let handle = rt.handle();
    let (tx, rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        rt.run(move |_| {
            let tx = tx.clone();
            async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                Server::new()
                    .park_idle_after(PARK)
                    .idle_timeout(IDLE)
                    .max_connections(MAX_CONNECTIONS)
                    .serve(listener, echo)
                    .await;
            }
        })
        .unwrap();
    });
    let addr = rx.recv().unwrap();
    // A first connection, so that what the server opens once (the files it
    // reads free memory from) is open before the count.
    {
        let mut s = connect(addr);
        s.write_all(b"GET /warm HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        assert!(matches!(read_answer(&mut s), Got::Answer(_)));
        assert!(matches!(read_answer(&mut s), Got::Closed));
    }
    std::thread::sleep(Duration::from_secs(1));
    let base_tasks = worker_tasks(&handle);
    let base_fds = open_fds();
    println!("descriptors at the start: {}", fd_list());
    println!(
        "park soak: {secs} s, driver {}, {CLIENTS} clients, max_connections {MAX_CONNECTIONS}",
        std::env::var("GIONG_DRIVER").unwrap_or_else(|_| "default".into())
    );

    let counts = Arc::new(Counts::default());
    let start = Instant::now();
    let deadline = start + Duration::from_secs(secs);
    // Rounds of clients; between rounds every connection is gone, and the
    // worker's tasks, descriptors and memory are checked.
    let round = Duration::from_secs(secs.clamp(10, 300));
    let mut rss_after_first = None;
    let mut rounds: u64 = 0;
    while Instant::now() < deadline {
        rounds += 1;
        let stop = Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..CLIENTS as u64)
            .map(|id| {
                let (stop, counts) = (stop.clone(), counts.clone());
                std::thread::spawn(move || client(id + rounds * 1000, addr, &stop, &counts))
            })
            .collect();
        std::thread::sleep(round.min(deadline.saturating_duration_since(Instant::now())));
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().expect("a client failed");
        }
        settle(&handle, base_tasks, base_fds);
        let fds = open_fds();
        let rss = rss_kib();
        let first = *rss_after_first.get_or_insert(rss);
        println!(
            "round {rounds} at {:?}: answers {} closed at idle timeout {} closed earlier {} \
             connects {} tasks {base_tasks} fds {fds} rss {rss} KiB",
            start.elapsed(),
            counts.answers.load(Ordering::Relaxed),
            counts.closed_idle.load(Ordering::Relaxed),
            counts.closed_early.load(Ordering::Relaxed),
            counts.connects.load(Ordering::Relaxed),
        );
        // Memory may move with the allocator's caches, not grow with time.
        assert!(
            rss <= first + 8 * 1024,
            "resident memory grew from {first} to {rss} KiB"
        );
    }
    assert!(counts.answers.load(Ordering::Relaxed) > 0);
    handle.shutdown();
    server.join().unwrap();
}
