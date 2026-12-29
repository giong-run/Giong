//! Known attacks on HTTP servers and clients, each against giong-http's own
//! code, each with a bound on what it may cost the side under attack: the
//! most heap the worker held while the attack ran, and the CPU time it
//! spent. `docs/ATTACKS.md` lists every attack class, where it was
//! published, and the test here (or elsewhere) that covers it.
//!
//! The attacker is a blocking client on the test's thread that writes
//! bytes by hand, so that it can break every rule; the server runs on a
//! giong worker of its own, attached to a [`Meter`].

#![cfg(target_os = "linux")]

#[path = "../support/attack.rs"]
mod attack;
#[path = "../support/quiet_panics.rs"]
mod quiet_panics;

mod files;
mod h1;
mod h2;
mod h2wire;
#[cfg(feature = "http3")]
mod h3;

use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_http::{Handler, Request, Response, Server};

use attack::{Counting, Meter};

#[global_allocator]
static ALLOC: Counting = Counting;

// ------------------------------------------------------------------ server

/// What the handlers saw.
#[derive(Default)]
pub struct Seen {
    /// Handlers started.
    pub started: AtomicUsize,
    /// Handlers running now.
    pub running: AtomicUsize,
    /// The most handlers that ran at once.
    pub most_running: AtomicUsize,
    /// Requests for `/smuggled`: a request an attacker hid inside another
    /// one. Never reached if the server frames requests as a proxy would.
    pub smuggled: AtomicUsize,
}

struct Running(Arc<Seen>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `/` answers `ok`; `/smuggled` is counted; `/bytes?n=N` answers N
/// bytes; `/secret?n=N` answers N bytes of [`SECRET`]; `/file?o=O&n=N`
/// answers N bytes of [`served_file`] from O, whether the file has them
/// or not, as a handler that trusts a `Range` header would; `/large`
/// answers with [`large_file`]; `/wait` waits for a minute (as a slow
/// backend would); `/echo` answers with the body.
#[derive(Clone, Default)]
pub struct App(pub Arc<Seen>);

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        let seen = &self.0;
        seen.started.fetch_add(1, Ordering::SeqCst);
        let now = seen.running.fetch_add(1, Ordering::SeqCst) + 1;
        seen.most_running.fetch_max(now, Ordering::SeqCst);
        let _running = Running(seen.clone());
        match req.path() {
            "/smuggled" => {
                seen.smuggled.fetch_add(1, Ordering::SeqCst);
                Response::text("smuggled")
            }
            "/bytes" => {
                let n = req
                    .query()
                    .and_then(|q| q.strip_prefix("n="))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0usize);
                Response::new(200).body(vec![b'x'; n])
            }
            "/secret" => Response::new(200).body(vec![SECRET; query_number(&req, "n") as usize]),
            "/file" => {
                let file = giong::fs::File::open(served_file()).await.unwrap();
                let (offset, len) = (query_number(&req, "o"), query_number(&req, "n"));
                Response::new(206).body(giong_http::Body::file_range(file, offset, len))
            }
            "/large" => {
                let file = giong::fs::File::open(large_file()).await.unwrap();
                Response::new(200).body(giong_http::Body::file_range(file, 0, LARGE_FILE_LEN))
            }
            "/wait" => {
                giong::time::sleep(Duration::from_secs(60)).await;
                Response::text("waited")
            }
            "/echo" => Response::new(200).body(req.body().to_vec()),
            _ => Response::text("ok"),
        }
    }
}

/// The number `name=` gives in the query, or 0.
fn query_number(req: &Request, name: &str) -> u64 {
    req.query()
        .unwrap_or("")
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// What `/secret` answers with: a byte no served file holds, so that a
/// response which carries one carries bytes of another response.
pub const SECRET: u8 = b'#';

/// The length of [`served_file`].
pub const FILE_LEN: usize = 100_000;

/// The byte at `at` in [`served_file`].
pub fn file_byte(at: usize) -> u8 {
    b'a' + (at % 26) as u8
}

/// A file of [`FILE_LEN`] bytes ([`file_byte`]) that `/file` serves,
/// written once per test process.
pub fn served_file() -> &'static PathBuf {
    static FILE: OnceLock<PathBuf> = OnceLock::new();
    FILE.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("giong-attacks-{}-file", std::process::id()));
        let bytes: Vec<u8> = (0..FILE_LEN).map(file_byte).collect();
        std::fs::write(&path, bytes).unwrap();
        path
    })
}

/// The length of [`large_file`]: more than the sockets of a connection
/// hold.
pub const LARGE_FILE_LEN: u64 = 32 << 20;

/// A file of [`LARGE_FILE_LEN`] zeros, all of it a hole, that `/large`
/// serves.
pub fn large_file() -> &'static PathBuf {
    static FILE: OnceLock<PathBuf> = OnceLock::new();
    FILE.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("giong-attacks-{}-large", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(LARGE_FILE_LEN).unwrap();
        path
    })
}

/// The size of a receive buffer of the server's worker (giong's default,
/// `Builder::recv_buffers`).
const RECV_BUFFER: u64 = 16 * 1024;

/// A measurement started with [`Target::measure`].
pub struct TargetMark {
    mark: attack::Mark,
    copied: u64,
}

/// A server on a worker of its own, whose heap and CPU time `meter` counts.
pub struct Target {
    pub addr: SocketAddr,
    pub seen: Arc<Seen>,
    pub meter: Arc<Meter>,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
}

impl Target {
    pub fn start(server: Server) -> Self {
        quiet_panics::quiet_expected_panics();
        let seen = Arc::new(Seen::default());
        let meter = Meter::new();
        let rt = giong::Builder::new()
            .workers(1)
            .shutdown_grace(Duration::from_secs(5))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        let app = App(seen.clone());
        let worker_meter = meter.clone();
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server, app, meter) = (
                    tx.clone(),
                    server.clone(),
                    app.clone(),
                    worker_meter.clone(),
                );
                async move {
                    let _attached = meter.attach();
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    tx.send(listener.local_addr().unwrap()).unwrap();
                    server.serve(listener, app).await;
                }
            })
            .unwrap();
        });
        Self {
            addr: rx.recv().unwrap(),
            seen,
            meter,
            handle,
            thread: Some(thread),
        }
    }

    pub fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
    }

    pub fn started(&self) -> usize {
        self.seen.started.load(Ordering::SeqCst)
    }

    pub fn smuggled(&self) -> usize {
        self.seen.smuggled.load(Ordering::SeqCst)
    }

    /// Starts a measurement on the server's worker ([`Meter::start`]), and
    /// notes what its driver has moved to the heap so far (see
    /// [`heap_within`](Self::heap_within)).
    pub fn measure(&self) -> TargetMark {
        let copied = self.worker_stats().recv_copied;
        TargetMark {
            mark: self.meter.start(),
            copied,
        }
    }

    /// Asserts that the server's worker held at most `bytes` above `mark`,
    /// besides what its driver queued for a reader that fell behind.
    ///
    /// On a ring without deferred task work (the `basic` tier, kernels
    /// before 6.1) the kernel fills the worker's receive pool while the
    /// worker is off the CPU, and once the pool runs low the driver moves
    /// what the reader has not taken yet to the heap: a slow runner did
    /// it for 5.5 MB of a SETTINGS flood. That backlog is the driver's,
    /// bounded per worker whatever the connections do (three pools' worth,
    /// `readers_that_stop_reading_hold_a_bounded_amount_of_memory` in
    /// tests/net.rs), so it is allowed here up to that bound, and `bytes`
    /// stays the bound on what the code under attack held.
    pub fn heap_within(&self, mark: &TargetMark, bytes: u64, what: &str) -> u64 {
        // Read before the query below, which allocates on the worker.
        let peak = self.meter.peak_since(&mark.mark);
        let stats = self.worker_stats();
        let copied = stats.recv_copied - mark.copied;
        let backlog = copied.min(3 * stats.recv_buffers as u64 * RECV_BUFFER);
        eprintln!(
            "attack cost: {what}: heap {peak} B (bound {bytes}, \
             plus {backlog} B queued by the driver)"
        );
        assert!(
            peak <= bytes + backlog,
            "{what}: the side under attack held {peak} bytes at most, more than the bound of \
             {bytes} plus the {backlog} bytes its driver queued"
        );
        peak
    }

    /// [`Meter::held_since`], from a [`measure`](Self::measure).
    pub fn held_since(&self, mark: &TargetMark) -> i64 {
        self.meter.held_since(&mark.mark)
    }

    /// [`Meter::cpu_within`], from a [`measure`](Self::measure).
    pub fn cpu_within(
        &self,
        mark: &TargetMark,
        optimised: Duration,
        what: &str,
    ) -> Option<Duration> {
        self.meter.cpu_within(&mark.mark, optimised, what)
    }

    /// Waits until the server's worker holds `bytes` more than at `mark` and
    /// has nothing to do any more. A worker in a loop never gets there.
    pub fn wait_until_idle_with(&self, mark: &TargetMark, bytes: u64, what: &str) {
        let start = Instant::now();
        let used_since = || self.meter.cpu_since(&mark.mark).unwrap_or_default();
        let mut before = used_since();
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let now = used_since();
            let used = now - before;
            before = now;
            let held = self.held_since(mark);
            if used < Duration::from_millis(10) && held >= bytes as i64 {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{what}: the side under attack holds {held} of {bytes} bytes and used {used:?} \
                 of CPU time in the last 100 ms"
            );
        }
    }

    /// Waits until the server's worker holds less than `bytes` more than at
    /// `mark`.
    pub fn wait_until_released(&self, mark: &TargetMark, bytes: u64, what: &str) {
        let start = Instant::now();
        while self.held_since(mark) >= bytes as i64 {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{what}: the side under attack still holds {} bytes",
                self.held_since(mark)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The server worker's counters.
    fn worker_stats(&self) -> giong::observe::WorkerStats {
        let (tx, rx) = mpsc::channel();
        drop(self.handle.spawn_on(0, move || async move {
            let _ = tx.send(giong::observe::worker_stats());
        }));
        rx.recv().unwrap()
    }

    /// Waits until no handler runs, for a minute at most.
    pub fn wait_idle(&self) {
        let until = Instant::now() + Duration::from_secs(60);
        while self.seen.running.load(Ordering::SeqCst) > 0 {
            assert!(Instant::now() < until, "handlers still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
