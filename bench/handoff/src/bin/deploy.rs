//! A rolling deploy under load. The supervisor binds the listening socket
//! once and starts each generation of the service with it (systemd's socket
//! activation protocol), so no connection attempt is ever refused; every
//! `--interval` seconds it starts the next generation, waits until it is
//! ready, and sends the old one SIGTERM. Meanwhile `--clients` keep-alive
//! clients (HTTP/1.1, TLS unless `--plain`) send `--rate` requests per
//! second in total.
//!
//! It counts what a client notices: requests that failed, connections it
//! had to open again (a new TCP and TLS handshake each), and latency, over
//! the whole run and in the second after each SIGTERM. Run it once with the
//! hand-over (`--handoff`) and once without (the old process then closes
//! its connections as at any graceful shutdown: listener-only hand-over).
//!
//! Output: one JSON object on stdout; per-generation server stats on stderr.

use std::io::{BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use giong::net::TcpStream;
use giong_tls::TlsConnector;

struct Args {
    clients: usize,
    rate: f64,
    deploys: usize,
    interval: f64,
    warmup: f64,
    tls: bool,
    handoff: bool,
    workers: usize,
    client_workers: usize,
    park_ms: u64,
    server: PathBuf,
}

fn args() -> Args {
    let mut a = Args {
        clients: 200,
        rate: 2000.0,
        deploys: 5,
        interval: 5.0,
        warmup: 3.0,
        tls: true,
        handoff: false,
        workers: 2,
        client_workers: 2,
        park_ms: 1000,
        server: std::env::current_exe().unwrap().with_file_name("server"),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().expect("a value");
        match k.as_str() {
            "--clients" => a.clients = v().parse().unwrap(),
            "--rate" => a.rate = v().parse().unwrap(),
            "--deploys" => a.deploys = v().parse().unwrap(),
            "--interval" => a.interval = v().parse().unwrap(),
            "--warmup" => a.warmup = v().parse().unwrap(),
            "--workers" => a.workers = v().parse().unwrap(),
            "--client-workers" => a.client_workers = v().parse().unwrap(),
            "--server" => a.server = v().into(),
            "--park-ms" => a.park_ms = v().parse().unwrap(),
            "--plain" => a.tls = false,
            "--handoff" => a.handoff = true,
            _ => panic!("unknown argument {k}"),
        }
    }
    a
}

#[derive(Default)]
struct Counts {
    ok: AtomicU64,
    failed: AtomicU64,
    connects: AtomicU64,
}

/// Responses by the pid of the generation that answered.
static BY_PID: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());

/// Latencies in microseconds, with the time they ended at (ms from start).
type Samples = Mutex<Vec<(u32, u32)>>;

fn spawn_generation(a: &Args, listen_fd: i32, dir: &std::path::Path) -> Child {
    let mut cmd = Command::new("sh");
    // LISTEN_PID must be the server's own pid: `exec` keeps the shell's.
    cmd.arg("-c")
        .arg("LISTEN_PID=$$ exec \"$0\"")
        .arg(&a.server)
        .env("LISTEN_FDS", "1")
        .env("WORKERS", a.workers.to_string())
        .env("PARK_MS", a.park_ms.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if a.tls {
        cmd.env("CERT", dir.join("cert.pem"))
            .env("KEY", dir.join("key.pem"));
    }
    if a.handoff {
        cmd.env("HANDOFF_PATH", dir.join("handoff.sock"));
    }
    // SAFETY: dup2 is async-signal-safe; the descriptor stays open in the
    // parent for the next generations.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(listen_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().expect("start a generation")
}

fn inode(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.ino())
}

async fn one_client(
    addr: std::net::SocketAddr,
    connector: Option<TlsConnector>,
    period: Duration,
    counts: Arc<Counts>,
    samples: Arc<Samples>,
    stop: Arc<AtomicBool>,
    t0: Instant,
) {
    enum Conn {
        Tls(giong_tls::TlsStream),
        Tcp(TcpStream),
    }
    let request = b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n".to_vec();
    // The first request within 100 ms, then one per period.
    let mut next = Instant::now()
        + Duration::from_millis(100).mul_f64(rand_frac(
            addr.port() as u64 ^ t0.elapsed().as_nanos() as u64,
        ));
    'outer: while !stop.load(Ordering::Relaxed) {
        let tcp = match TcpStream::connect(addr).await {
            Ok(t) => t,
            Err(_) => {
                giong::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let conn = match &connector {
            Some(c) => match c.connect("localhost", tcp).await {
                Ok(t) => Conn::Tls(t),
                Err(_) => {
                    counts.connects.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            },
            None => Conn::Tcp(tcp),
        };
        counts.connects.fetch_add(1, Ordering::Relaxed);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            if stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            let now = Instant::now();
            if next > now {
                giong::time::sleep(next - now).await;
            }
            next += period;
            let start = Instant::now();
            let sent = match &conn {
                Conn::Tls(t) => t.write_all(request.clone()).await.0,
                Conn::Tcp(t) => t.write_all(request.clone()).await.0,
            };
            if sent.is_err() {
                counts.failed.fetch_add(1, Ordering::Relaxed);
                continue 'outer;
            }
            // One response: head, then content-length bytes.
            let complete = loop {
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = std::str::from_utf8(&buf[..end]).unwrap_or("");
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        let closes = head.to_ascii_lowercase().contains("connection: close");
                        let body = std::str::from_utf8(&buf[end + 4..end + 4 + len]).unwrap_or("");
                        if let Some(pid) = body
                            .trim()
                            .strip_prefix("pid ")
                            .and_then(|p| p.parse::<u32>().ok())
                        {
                            let mut by = BY_PID.lock().unwrap();
                            match by.iter_mut().find(|(p, _)| *p == pid) {
                                Some((_, n)) => *n += 1,
                                None => by.push((pid, 1)),
                            }
                        }
                        buf.drain(..end + 4 + len);
                        break Some(closes);
                    }
                }
                let got = match &conn {
                    Conn::Tls(t) => t.recv().await.map(|r| r.to_vec()),
                    Conn::Tcp(t) => t.recv().await.map(|r| r.to_vec()),
                };
                match got {
                    Ok(b) if !b.is_empty() => buf.extend_from_slice(&b),
                    _ => break None,
                }
            };
            match complete {
                Some(closes) => {
                    counts.ok.fetch_add(1, Ordering::Relaxed);
                    let us = start.elapsed().as_micros().min(u32::MAX as u128) as u32;
                    let at = t0.elapsed().as_millis() as u32;
                    samples.lock().unwrap().push((at, us));
                    if closes {
                        continue 'outer;
                    }
                }
                None => {
                    counts.failed.fetch_add(1, Ordering::Relaxed);
                    continue 'outer;
                }
            }
        }
    }
}

fn rand_frac(seed: u64) -> f64 {
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) ^ 0xD1B54A32D192ED03;
    x ^= x >> 31;
    x = x.wrapping_mul(0xBF58476D1CE4E5B9);
    (x >> 11) as f64 / (1u64 << 53) as f64
}

fn percentile(v: &mut [u32], p: f64) -> u32 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn main() {
    let a = args();
    let dir = std::env::temp_dir().join(format!("giong-handoff-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), key.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key.key_pair.serialize_pem()).unwrap();
    let cert_pem = key.cert.pem();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // Kept away from 3, where each generation gets it (dup2 onto itself
    // would keep close-on-exec).
    // SAFETY: plain system call on a descriptor this process owns.
    let listen_fd = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 100) };
    assert!(listen_fd >= 100);

    // Server stderr lines, collected.
    let stats: Arc<Mutex<Vec<String>>> = Arc::default();
    let collect = |child: &mut Child| {
        let err = child.stderr.take().unwrap();
        let stats = stats.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                stats.lock().unwrap().push(line);
            }
        });
    };
    let sock = dir.join("handoff.sock");
    let mut current = spawn_generation(&a, listen_fd, &dir);
    collect(&mut current);
    // Ready: with a hand-over path, once it is bound; otherwise after a moment.
    let wait_ready = |before: Option<u64>| {
        let deadline = Instant::now() + Duration::from_secs(10);
        if a.handoff {
            while inode(&sock) == before && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    wait_ready(None);

    // The clients.
    let counts: Arc<Counts> = Arc::default();
    let samples: Arc<Samples> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let t0 = Instant::now();
    let per_client = Duration::from_secs_f64(a.clients as f64 / a.rate);
    let clients = {
        let (counts, samples, stop) = (counts.clone(), samples.clone(), stop.clone());
        let (n, workers, tls) = (a.clients, a.client_workers, a.tls);
        let cert_pem = cert_pem.clone();
        std::thread::spawn(move || {
            let rt = giong::Builder::new().workers(workers).build().unwrap();
            rt.run(move |w| {
                let (counts, samples, stop) = (counts.clone(), samples.clone(), stop.clone());
                let connector =
                    tls.then(|| TlsConnector::with_root_pem(cert_pem.as_bytes()).unwrap());
                async move {
                    let mine: Vec<_> = (0..n).filter(|i| i % workers == w).collect();
                    let mut tasks = Vec::new();
                    for _ in mine {
                        tasks.push(giong::spawn(one_client(
                            addr,
                            connector.clone(),
                            per_client,
                            counts.clone(),
                            samples.clone(),
                            stop.clone(),
                            t0,
                        )));
                    }
                    for t in tasks {
                        let _ = t.await;
                    }
                }
            })
            .unwrap();
        })
    };

    std::thread::sleep(Duration::from_secs_f64(a.warmup));
    let connects_warm = counts.connects.load(Ordering::Relaxed);
    let mut deploys = Vec::new();
    for _ in 0..a.deploys {
        let before = inode(&sock);
        let mut next = spawn_generation(&a, listen_fd, &dir);
        collect(&mut next);
        wait_ready(before);
        let c0 = counts.connects.load(Ordering::Relaxed);
        let f0 = counts.failed.load(Ordering::Relaxed);
        let at = t0.elapsed().as_millis() as u32;
        // SAFETY: plain system call.
        unsafe { libc::kill(current.id() as i32, libc::SIGTERM) };
        let term = Instant::now();
        let _ = current.wait();
        let exited_ms = term.elapsed().as_millis();
        current = next;
        std::thread::sleep(Duration::from_secs_f64(a.interval));
        deploys.push((
            at,
            exited_ms,
            counts.connects.load(Ordering::Relaxed) - c0,
            counts.failed.load(Ordering::Relaxed) - f0,
        ));
    }
    stop.store(true, Ordering::Relaxed);
    let _ = clients.join();
    // SAFETY: plain system call.
    unsafe { libc::kill(current.id() as i32, libc::SIGTERM) };
    let _ = current.wait();
    std::thread::sleep(Duration::from_millis(200));

    let samples = samples.lock().unwrap();
    let mut all: Vec<u32> = samples.iter().map(|s| s.1).collect();
    let mut near: Vec<u32> = samples
        .iter()
        .filter(|(t, _)| deploys.iter().any(|d| *t >= d.0 && *t < d.0 + 1000))
        .map(|s| s.1)
        .collect();
    let deploy_json: Vec<String> = deploys
        .iter()
        .map(|(at, exited, conns, failed)| {
            format!(
                "{{\"at_ms\":{at},\"old_exit_ms\":{exited},\"new_connections\":{conns},\"failed\":{failed}}}"
            )
        })
        .collect();
    println!(
        "{{\"mode\":\"{}\",\"tls\":{},\"clients\":{},\"rate\":{},\"deploys\":{},\"interval_s\":{},\"server_workers\":{},\
\"ok\":{},\"failed\":{},\"connections_total\":{},\"connections_after_warmup\":{},\
\"p50_us\":{},\"p99_us\":{},\"p999_us\":{},\"p99_us_1s_after_sigterm\":{},\"max_us_1s_after_sigterm\":{},\"per_deploy\":[{}],\"answers_by_generation\":[{}]}}",
        if a.handoff { "handoff" } else { "listener-only" },
        a.tls,
        a.clients,
        a.rate,
        a.deploys,
        a.interval,
        a.workers,
        counts.ok.load(Ordering::Relaxed),
        counts.failed.load(Ordering::Relaxed),
        counts.connects.load(Ordering::Relaxed),
        counts.connects.load(Ordering::Relaxed) - connects_warm,
        percentile(&mut all, 0.5),
        percentile(&mut all, 0.99),
        percentile(&mut all, 0.999),
        percentile(&mut near, 0.99),
        near.iter().max().copied().unwrap_or(0),
        deploy_json.join(","),
        BY_PID.lock().unwrap().iter().map(|(_, n)| n.to_string()).collect::<Vec<_>>().join(",")
    );
    for line in stats.lock().unwrap().iter() {
        eprintln!("{line}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
