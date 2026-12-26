//! The HTTP workloads over loopback.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crate::win::{close_hard, pin, Cpu};

const LOAD_THREADS: usize = 2;

/// One workload: how many connections, and what each asks for.
struct Load {
    name: &'static str,
    conns: usize,
    method: &'static str,
    path: &'static str,
    body: usize,
    /// A new connection for each request.
    connect: bool,
    /// The load threads ask for an answer again and again instead of
    /// sleeping until it comes, so the server never pays for waking them.
    spin: bool,
}

const LOADS: &[Load] = &[
    Load {
        name: "json-1",
        conns: 1,
        method: "GET",
        path: "/json",
        body: 0,
        connect: false,
        spin: false,
    },
    Load {
        name: "json-16",
        conns: 16,
        method: "GET",
        path: "/json",
        body: 0,
        connect: false,
        spin: false,
    },
    Load {
        name: "json-256",
        conns: 256,
        method: "GET",
        path: "/json",
        body: 0,
        connect: false,
        spin: false,
    },
    Load {
        name: "json-256-spin",
        conns: 256,
        method: "GET",
        path: "/json",
        body: 0,
        connect: false,
        spin: true,
    },
    Load {
        name: "json-2000",
        conns: 2000,
        method: "GET",
        path: "/json",
        body: 0,
        connect: false,
        spin: false,
    },
    Load {
        name: "down-16k",
        conns: 16,
        method: "GET",
        path: "/bytes?n=16384",
        body: 0,
        connect: false,
        spin: false,
    },
    Load {
        name: "down-1m",
        conns: 8,
        method: "GET",
        path: "/bytes?n=1048576",
        body: 0,
        connect: false,
        spin: false,
    },
    Load {
        name: "up-16k",
        conns: 16,
        method: "POST",
        path: "/upload",
        body: 16384,
        connect: false,
        spin: false,
    },
    Load {
        name: "up-1m",
        conns: 8,
        method: "POST",
        path: "/upload",
        body: 1 << 20,
        connect: false,
        spin: false,
    },
    Load {
        name: "connect",
        conns: 16,
        method: "GET",
        path: "/json",
        body: 0,
        connect: true,
        spin: false,
    },
];

struct Server {
    name: String,
    port: u16,
    exe: String,
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(server: &Server, cores: usize, all: usize) -> Running {
    // A process inherits its parent's CPUs. giong starts a worker for each;
    // Tokio counts the machine's, so it is told.
    pin((1 << cores) - 1);
    let child = Command::new(&server.exe)
        .env("TOKIO_WORKER_THREADS", cores.to_string())
        .envs(
            server
                .name
                .split('+')
                .skip(1)
                .filter_map(|v| v.split_once(':')),
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {}: {e}", server.exe));
    pin(((1 << all) - 1) & !((1 << (all - LOAD_THREADS)) - 1));
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
    let until = Instant::now() + Duration::from_secs(20);
    while TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < until, "{} does not listen", server.name);
        std::thread::sleep(Duration::from_millis(20));
    }
    Running(child)
}

/// Reads once, also from a socket that does not block.
fn read(stream: &mut TcpStream, buf: &mut [u8]) -> usize {
    loop {
        match stream.read(buf) {
            Ok(n) => return n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::hint::spin_loop(),
            Err(e) => panic!("read: {e}"),
        }
    }
}

/// Reads one answer; the length of its body.
fn answer(stream: &mut TcpStream, buf: &mut [u8]) -> usize {
    let mut have = 0;
    loop {
        let n = read(stream, &mut buf[have..]);
        assert!(n > 0, "the server closed a connection");
        have += n;
        let Some(end) = buf[..have].windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = std::str::from_utf8(&buf[..end]).expect("head");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let len: usize = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .expect("content-length");
        let mut left = end + 4 + len - have;
        while left > 0 {
            let n = read(stream, buf);
            assert!(n > 0, "the server closed a connection");
            left -= n;
        }
        return len;
    }
}

fn connect(port: u16) -> TcpStream {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let stream = loop {
        match TcpStream::connect(addr) {
            Ok(stream) => break stream,
            // Every port this side may use is taken: closed connections give
            // theirs back in a moment. Or Windows is short of socket buffers
            // for one (WSAENOBUFS).
            Err(e) if [10048, 10055].contains(&e.raw_os_error().unwrap_or(0)) => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => panic!("connect: {e}"),
        }
    };
    stream.set_nodelay(true).expect("nodelay");
    stream
}

/// Requests per second, the server's CPU for each, and the median and 99th
/// percentile of a round trip in microseconds (one connection only).
fn run(load: &Load, port: u16, server: &Running, secs: f64) -> (f64, Cpu, u64, f64, f64) {
    let mut request = format!(
        "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        load.method, load.path, load.body
    )
    .into_bytes();
    request.resize(request.len() + load.body, b'x');
    let request = Arc::new(request);
    let threads = LOAD_THREADS.min(load.conns);
    let (stop, done) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
    );
    let ready = Arc::new(Barrier::new(threads + 1));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (request, stop, done, ready) =
                (request.clone(), stop.clone(), done.clone(), ready.clone());
            let (conns, fresh, spin) = (load.conns / threads, load.connect, load.spin);
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 256 * 1024];
                let mut times: Vec<u32> = Vec::new();
                let mut streams: Vec<TcpStream> = (0..conns).map(|_| connect(port)).collect();
                for s in &mut streams {
                    s.write_all(&request).expect("write");
                    answer(s, &mut buf);
                }
                for s in &streams {
                    s.set_nonblocking(spin).expect("nonblocking");
                }
                ready.wait();
                while !stop.load(Relaxed) {
                    let began = Instant::now();
                    if fresh {
                        streams = (0..conns).map(|_| connect(port)).collect();
                    }
                    for s in &mut streams {
                        s.write_all(&request).expect("write");
                    }
                    for s in &mut streams {
                        answer(s, &mut buf);
                    }
                    if fresh {
                        streams.iter().for_each(close_hard);
                        streams.clear();
                    }
                    done.fetch_add(conns as u64, Relaxed);
                    times.push(began.elapsed().as_nanos() as u32);
                }
                streams.iter().for_each(close_hard);
                times
            })
        })
        .collect();
    ready.wait();
    // Let the buffers grow and the caches fill before the measurement.
    std::thread::sleep(Duration::from_millis(300));
    let handle = server.0.as_raw_handle() as _;
    let (cpu, count, began) = (Cpu::of(handle), done.load(Relaxed), Instant::now());
    std::thread::sleep(Duration::from_secs_f64(secs));
    let (cpu, count, took) = (
        Cpu::of(handle).since(cpu),
        done.load(Relaxed) - count,
        began.elapsed(),
    );
    stop.store(true, Relaxed);
    let mut times: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("load thread"))
        .collect();
    times.sort_unstable();
    let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize] as f64 / 1000.0;
    (
        count as f64 / took.as_secs_f64(),
        cpu,
        count.max(1),
        at(0.5),
        at(0.99),
    )
}

pub fn main(args: &[String]) {
    let [out, rounds, secs, cores, servers @ ..] = args else {
        panic!("too few arguments")
    };
    let rounds: usize = rounds.parse().expect("rounds");
    let secs: f64 = secs.parse().expect("secs");
    let cores: usize = cores.parse().expect("cores");
    let all = std::thread::available_parallelism().expect("cpus").get();
    assert!(cores + LOAD_THREADS <= all, "{all} CPUs are too few");
    let only = std::env::var("LOADS").unwrap_or_default();
    let servers: Vec<Server> = servers
        .iter()
        .map(|s| {
            let mut it = s.splitn(3, '=');
            Server {
                name: it.next().unwrap().into(),
                port: it.next().expect("port").parse().expect("port"),
                exe: it.next().expect("exe").into(),
            }
        })
        .collect();
    let mut csv = OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
        .expect("csv");
    for round in 0..rounds {
        for load in LOADS
            .iter()
            .filter(|l| only.is_empty() || only.split(' ').any(|o| o == l.name))
        {
            // Each round starts with another server, so that no server always
            // follows the same one.
            for i in 0..servers.len() {
                let server = &servers[(i + round) % servers.len()];
                // bench/axum has no `/bytes`.
                if server.name == "axum" && load.path.starts_with("/bytes") {
                    continue;
                }
                let running = start(server, cores, all);
                let (rate, cpu, n, p50, p99) = run(load, server.port, &running, secs);
                let line = format!(
                    "http-{cores}c,{},{},{rate:.0},{:.0},{:.0},{:.0},{p50:.1},{p99:.1}",
                    load.name,
                    server.name,
                    cpu.cycles as f64 / n as f64,
                    cpu.kernel as f64 / n as f64,
                    cpu.user as f64 / n as f64,
                );
                writeln!(csv, "{line}").expect("csv");
            }
        }
        eprintln!("round {} done", round + 1);
    }
}
