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

mod h1;
mod h2;
mod h2wire;
#[cfg(feature = "http3")]
mod h3;

use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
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
/// bytes; `/wait` waits for a minute (as a slow backend would); `/echo`
/// answers with the body.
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
            "/wait" => {
                giong::time::sleep(Duration::from_secs(60)).await;
                Response::text("waited")
            }
            "/echo" => Response::new(200).body(req.body().to_vec()),
            _ => Response::text("ok"),
        }
    }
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
