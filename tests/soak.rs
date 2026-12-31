//! Soak test: hours of churn, then a check that nothing piled up.
//!
//! Every worker runs a TCP echo server and clients that connect to all of
//! them, plus UDP, file and cross-worker traffic, and a proxy that forwards
//! streams with `splice_to`. Even-numbered workers' listeners are balanced
//! (`TcpListener::bind_balanced`, with `Builder::balance_by_cpu_time`), so
//! connections are also handed from worker to worker, odd ones plain. Clients mix clean closes,
//! aborts with unread data, half-closes and receives cancelled by a timeout.
//! A thread outside the runtime samples the process's open descriptors and
//! resident memory once a second.
//!
//! At the end it checks that:
//! * the descriptor count did not grow during the run, and is back to where
//!   it started once the runtime is dropped;
//! * resident memory levelled off after the warm-up;
//! * every worker's driver is back to idle: no tracked operations, nothing in
//!   flight, every receive buffer returned, no stray timers or tasks.
//!
//! It runs for `GIONG_SOAK_SECS` seconds (default 60), so it is not part of
//! the default run:
//!
//! ```text
//! GIONG_SOAK_SECS=3600 cargo test --release --test soak -- --ignored --nocapture
//! ```
//!
//! With `GIONG_SOAK_GRANT=1` and the feature `grants` every worker, each
//! client and each connection served runs under a capability grant that
//! allows what the soak does, so that the grants are entered and left, and
//! their wakers made and dropped, as often as a connection is.
//!
//! Under `GIONG_SANDBOX=read-only` the file traffic reads instead of writing,
//! and checks that the sandbox refuses a create now and then.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::{Shutdown, SocketAddr};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use giong::net::{TcpListener, TcpStream, UdpSocket};
use giong::task::Scope;
use giong::time::{sleep, timeout};

mod common;

/// How a server end of the echo stopped (see [`ServerEnds`]).
#[derive(Clone, Copy)]
enum End {
    /// Still serving.
    Serving = 1,
    /// The client closed its side.
    Eof,
    /// A receive failed.
    RecvFailed,
    /// No request came before the soak's end.
    TimedOut,
    /// The client asked it to hang up.
    HungUp,
    /// The request made no sense.
    Bad,
    /// A write failed.
    WriteFailed,
}

/// What the server end did with each connection, by the client's port, so
/// that an unexpected reset or end of stream on the client side says
/// whether the server end ever accepted the connection and why it stopped
/// (#589: the server end returns quietly on any error, which the client only
/// sees as a reset). One word per port: when the server end accepted the
/// connection (milliseconds since the first connection, 32 bits), how it
/// stopped (4 bits), the error number (12 bits) and the replies sent (16).
struct ServerEnds {
    start: Instant,
    ports: Box<[AtomicU64]>,
}

impl ServerEnds {
    fn get() -> &'static ServerEnds {
        static ENDS: std::sync::OnceLock<ServerEnds> = std::sync::OnceLock::new();
        ENDS.get_or_init(|| ServerEnds {
            start: Instant::now(),
            ports: (0..=u16::MAX).map(|_| AtomicU64::new(0)).collect(),
        })
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64 & 0xffff_ffff
    }

    fn accepted(&self, port: u16) -> u64 {
        let at = self.now_ms();
        self.ports[usize::from(port)]
            .store(at << 32 | (End::Serving as u64) << 28, Ordering::Relaxed);
        at
    }

    fn record(
        &self,
        port: u16,
        accepted: u64,
        end: End,
        err: Option<&std::io::Error>,
        replies: u64,
    ) {
        let errno = err.and_then(|e| e.raw_os_error()).unwrap_or(0) as u64 & 0xfff;
        self.ports[usize::from(port)].store(
            accepted << 32 | (end as u64) << 28 | errno << 16 | replies.min(0xffff),
            Ordering::Relaxed,
        );
    }

    /// What the server end did with the connection the client on `port`
    /// made at `connected` (from [`now_ms`](Self::now_ms)), for the message
    /// of an unexpected error. Waits a moment first, so that a server end
    /// stopping at about the same time has recorded how.
    async fn report(&self, port: u16, connected: u64) -> String {
        sleep(Duration::from_millis(100)).await;
        let word = self.ports[usize::from(port)].load(Ordering::Relaxed);
        let accepted = word >> 32;
        let end = match (word >> 28) & 0xf {
            0 => return format!("no server end ever accepted a connection from port {port}"),
            1 => "is still serving",
            2 => "saw the end of the stream",
            3 => "stopped on a receive error",
            4 => "timed out",
            5 => "hung up as asked",
            6 => "got a bad request",
            _ => "stopped on a write error",
        };
        // Connected first on the client side, accepted after; a port is
        // seldom reused within a second.
        let which = if accepted + 1000 < connected {
            "an earlier connection's server end"
        } else {
            "its server end"
        };
        format!(
            "client port {port} connected at {connected} ms; {which}, accepted at {accepted} ms, \
             {end} (errno {}) after {} replies",
            (word >> 16) & 0xfff,
            word & 0xffff,
        )
    }
}

/// Client tasks per worker.
const CLIENTS: usize = 32;
/// The least time between two connects of one client on Windows (see
/// `client`): with 4 workers, about 85 connects a second.
#[cfg(windows)]
const WINDOWS_CONNECT_GAP: Duration = Duration::from_millis(1500);

/// Client tasks per worker: [`CLIENTS`], or `GIONG_SOAK_CLIENTS` for a
/// lighter run.
fn clients() -> usize {
    std::env::var("GIONG_SOAK_CLIENTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(CLIENTS)
}
const RECV_BUFFERS: usize = 512;

#[derive(Default)]
struct Counters {
    connections: AtomicU64,
    round_trips: AtomicU64,
    cancelled_recvs: AtomicU64,
    /// One-off reads cut by a scope's deadline (linked to the read on
    /// io_uring), whose late reply was then read whole and intact.
    deadline_cuts: AtomicU64,
    /// Round trips run inside a scope whose deadline they beat.
    deadline_trips: AtomicU64,
    /// Cut reads not checked: the worker stalled until the reply was due.
    deadline_unchecked: AtomicU64,
    datagrams: AtomicU64,
    files: AtomicU64,
    cross_worker: AtomicU64,
    /// Streams forwarded whole or to their limit by `splice_to`, and their
    /// bytes.
    splices: AtomicU64,
    spliced_bytes: AtomicU64,
    /// Splices dropped while they waited.
    splice_cuts: AtomicU64,
    /// The most pipe ends of 1 MiB open at once (Linux).
    large_pipe_ends: AtomicU64,
    /// Messages the server got in more than one receive.
    split: AtomicU64,
    /// Connects answered "connection refused" although every listener was
    /// up. Linux does this on its own, rarely: a client that aborts a
    /// connection the server already closed frees its port at once, and when
    /// the next connect from that port reaches the server before the abort
    /// does, the old connection's remains answer it with a reset. Plain
    /// `std::net` sockets get the same (the pull request that added this
    /// counter has the program). Counted and held to a small share, since a
    /// listener that went away would refuse thousands.
    connects_refused: AtomicU64,
    /// Connects that found no free local port (Windows, where the clients
    /// are paced so that this does not happen: must stay 0).
    ports_used_up: AtomicU64,
    /// Connects that failed with `WSAENOBUFS` (10055, Windows only): the
    /// loopback connect failure of #504 that is not running out of ports
    /// (see [`connect_life`]). Tried again after 20 ms; counted and held to
    /// a small share.
    connects_nobufs: AtomicU64,
    /// Errors that none of the scenarios should produce.
    unexpected: AtomicU64,
    /// The longest a worker's 1 ms sleep overran, in microseconds: how long
    /// a worker went without running its tasks (#483).
    worker_stall_us: AtomicU64,
    /// The same for a plain thread outside the runtime that sleeps 10 ms
    /// at a time: a stall seen here too is the machine's, not the workers'.
    plain_stall_us: AtomicU64,
    /// The longest file write and file close, in microseconds. On Windows
    /// both can hold the worker thread: closing is a `CloseHandle` on the
    /// worker, and a write that extends a file is done synchronously even
    /// on an overlapped handle.
    file_write_us: AtomicU64,
    file_close_us: AtomicU64,
}

impl Counters {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn unexpected(&self, what: &str, err: impl std::fmt::Display) {
        if self.unexpected.fetch_add(1, Ordering::Relaxed) < 20 {
            eprintln!(
                "soak: unexpected error in {what}: {err} ({})",
                self.longest()
            );
        }
    }

    fn record_max(counter: &AtomicU64, took: Duration) {
        counter.fetch_max(took.as_micros() as u64, Ordering::Relaxed);
    }

    /// The longest stalls and file calls so far, for the log.
    fn longest(&self) -> String {
        let ms = |c: &AtomicU64| c.load(Ordering::Relaxed) as f64 / 1000.0;
        format!(
            "longest so far: worker stall {:.1} ms, plain thread stall {:.1} ms, \
             file write {:.1} ms, file close {:.1} ms",
            ms(&self.worker_stall_us),
            ms(&self.plain_stall_us),
            ms(&self.file_write_us),
            ms(&self.file_close_us),
        )
    }
}

/// xorshift64: each task has its own, seeded from its identity.
struct Rng(Cell<u64>);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(Cell::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1))
    }

    fn below(&self, n: u64) -> u64 {
        let mut x = self.0.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0.set(x);
        x % n
    }
}

/// What a client asks the server to do with a message, in its first byte.
const ECHO: u8 = b'e';
/// Wait before echoing, long enough for the client's timeout to fire.
const STALL: u8 = b's';
/// Close the connection without reading the rest.
const HANG_UP: u8 = b'h';

/// A message is one of the requests above, its whole length (two bytes,
/// big-endian), a seed, then bytes that follow from the seed. TCP keeps no
/// message boundaries: a receive can end inside a message (on Linux 6.12 and
/// newer, wherever a shared receive buffer fills up) or hold more than one.
/// So the server reads messages by their length, and checks every byte.
const HEADER: usize = 4;

fn message(request: u8, len: usize, seed: u8) -> Vec<u8> {
    let mut msg: Vec<u8> = (0..len).map(|i| filler(seed, i)).collect();
    msg[0] = request;
    msg[1..3].copy_from_slice(&(len as u16).to_be_bytes());
    msg[3] = seed;
    msg
}

fn filler(seed: u8, at: usize) -> u8 {
    seed.wrapping_add((at % 251) as u8)
}

/// The length a message's header gives; `msg` holds at least the header.
fn message_len(msg: &[u8]) -> usize {
    u16::from_be_bytes([msg[1], msg[2]]).into()
}

/// Whether `msg` is a whole message with every byte where it belongs.
fn intact(msg: &[u8]) -> bool {
    msg.len() >= HEADER
        && message_len(msg) == msg.len()
        && (HEADER..msg.len()).all(|at| msg[at] == filler(msg[3], at))
}

async fn serve(stream: TcpStream, deadline: Instant, counters: Arc<Counters>) {
    let ends = ServerEnds::get();
    let port = stream.peer_addr().map_or(0, |a| a.port());
    let accepted = ends.accepted(port);
    let mut replies = 0;
    let end =
        |end, err: Option<&std::io::Error>, replies| ends.record(port, accepted, end, err, replies);
    let mut pending = Vec::new();
    loop {
        // Read until a whole message is in; a hang-up needs its first byte
        // only.
        let mut receives = 0;
        while pending.first() != Some(&HANG_UP)
            && (pending.len() < HEADER || pending.len() < message_len(&pending))
        {
            let left = deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(1);
            receives += 1;
            match timeout(left, stream.recv()).await {
                Ok(Ok(data)) if data.is_empty() => return end(End::Eof, None, replies),
                Ok(Ok(data)) => pending.extend_from_slice(&data),
                // Clients abort connections on purpose.
                Ok(Err(err)) => return end(End::RecvFailed, Some(&err), replies),
                Err(_) => return end(End::TimedOut, None, replies),
            }
        }
        match pending[0] {
            HANG_UP => return end(End::HungUp, None, replies),
            STALL => sleep(Duration::from_millis(20)).await,
            ECHO => {}
            other => {
                end(End::Bad, None, replies);
                counters.unexpected("server", format!("unknown request {other}"));
                return;
            }
        }
        if receives > 1 {
            Counters::bump(&counters.split);
        }
        let msg: Vec<u8> = pending.drain(..message_len(&pending)).collect();
        if !intact(&msg) {
            end(End::Bad, None, replies);
            counters.unexpected("server", "a message arrived with bytes out of place");
            return;
        }
        if let Err(err) = stream.write_all(msg).await.0 {
            return end(End::WriteFailed, Some(&err), replies);
        }
        replies += 1;
        end(End::Serving, None, replies);
    }
}

/// Receives exactly `len` bytes.
async fn recv_exact(stream: &TcpStream, len: usize) -> std::io::Result<Vec<u8>> {
    let mut got = Vec::with_capacity(len);
    while got.len() < len {
        let data = stream.recv().await?;
        if data.is_empty() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&data);
    }
    Ok(got)
}

/// Reads exactly `len` bytes with one-off reads (the operations a scope's
/// deadline is linked to on io_uring).
async fn read_exact(stream: &TcpStream, len: usize) -> std::io::Result<Vec<u8>> {
    let mut got = Vec::with_capacity(len);
    while got.len() < len {
        let (n, buf) = stream.read(vec![0u8; len - got.len()]).await;
        let n = n?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&buf[..n]);
    }
    Ok(got)
}

/// Waits for `fut`, but not forever: a server that never answers or never
/// closes is a bug the soak test must report, not hang on.
async fn within<T>(
    counters: &Counters,
    what: &str,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    match timeout(Duration::from_secs(10), fut).await {
        Ok(value) => Some(value),
        Err(err) => {
            counters.unexpected(what, err);
            None
        }
    }
}

async fn client(addr: SocketAddr, deadline: Instant, rng: Rng, counters: Arc<Counters>) {
    #[cfg(windows)]
    let mut next_connect = Instant::now();
    while Instant::now() < deadline {
        // Windows holds a closed connection's local port for TIME_WAIT and
        // has about 16,000 of them: at full speed the clients use them all
        // up, and connects that reuse a port then collide with connections
        // still in TIME_WAIT. Each client connects at most once every
        // WINDOWS_CONNECT_GAP, well under what the ports allow.
        #[cfg(windows)]
        {
            let now = Instant::now();
            if now < next_connect {
                sleep(next_connect - now).await;
            }
            next_connect = Instant::now() + WINDOWS_CONNECT_GAP;
        }
        let stream = match TcpStream::connect(addr).await {
            Ok(stream) => stream,
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                Counters::bump(&counters.connects_refused);
                continue;
            }
            Err(err) if cfg!(windows) && err.kind() == std::io::ErrorKind::AddrInUse => {
                Counters::bump(&counters.ports_used_up);
                sleep(Duration::from_millis(100)).await;
                continue;
            }
            Err(err) if cfg!(windows) && err.raw_os_error() == Some(WSAENOBUFS) => {
                Counters::bump(&counters.connects_nobufs);
                sleep(Duration::from_millis(20)).await;
                continue;
            }
            Err(err) => {
                counters.unexpected("connect", err);
                sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        Counters::bump(&counters.connections);
        let connected = ServerEnds::get().now_ms();
        // What the server end did, for the message of an unexpected error.
        let server_end = || async {
            let port = stream.local_addr().map_or(0, |a| a.port());
            ServerEnds::get().report(port, connected).await
        };
        let len = HEADER + rng.below(3000) as usize;
        let mut msg = message(ECHO, len, rng.below(256) as u8);
        match rng.below(5) {
            // Some round trips, then a clean close.
            0 | 1 => {
                for _ in 0..1 + rng.below(8) {
                    msg[0] = ECHO;
                    let (res, back) = stream.write_all(msg).await;
                    msg = back;
                    if let Err(err) = res {
                        counters.unexpected("write", format!("{err}; {}", server_end().await));
                        break;
                    }
                    match within(&counters, "echo", recv_exact(&stream, len)).await {
                        Some(Ok(reply)) if reply == msg => Counters::bump(&counters.round_trips),
                        Some(Ok(_)) => counters.unexpected("echo", "reply differs"),
                        Some(Err(err)) => {
                            counters.unexpected("echo", format!("{err}; {}", server_end().await));
                            break;
                        }
                        None => break,
                    }
                }
            }
            // Ask for a slow reply and give up waiting: a cancelled receive.
            2 => {
                msg[0] = STALL;
                let _ = stream.write_all(msg).await;
                if timeout(Duration::from_millis(1), stream.recv())
                    .await
                    .is_err()
                {
                    Counters::bump(&counters.cancelled_recvs);
                }
                // Dropped with the reply still on its way.
            }
            // Deadlines: round trips inside a scope that they beat, or a
            // slow reply whose read the scope's deadline cuts (in the
            // kernel, on io_uring), then read whole afterwards: nothing of
            // it went with the cut read.
            4 => {
                if rng.below(2) == 0 {
                    let rounds = 1 + rng.below(4);
                    // The round and the step an error came in.
                    let at = Cell::new((0, "write"));
                    let res = Scope::with_timeout(Duration::from_secs(10))
                        .run(async {
                            for round in 0..rounds {
                                msg[0] = ECHO;
                                at.set((round, "write"));
                                let (res, back) = stream.write_all(msg.clone()).await;
                                drop(back);
                                res?;
                                at.set((round, "read"));
                                let reply = read_exact(&stream, len).await?;
                                if reply != msg {
                                    return Err(std::io::Error::other("reply differs"));
                                }
                            }
                            Ok(())
                        })
                        .await;
                    match res {
                        Ok(()) => Counters::bump(&counters.deadline_trips),
                        Err(err) => {
                            let (round, step) = at.get();
                            counters.unexpected(
                                "deadline echo",
                                format!(
                                    "{err} in the {step} of round {} of {rounds}; {}",
                                    round + 1,
                                    server_end().await
                                ),
                            )
                        }
                    }
                } else {
                    msg[0] = STALL;
                    let asked = Instant::now();
                    let (res, back) = stream.write_all(msg).await;
                    msg = back;
                    if let Err(err) = res {
                        counters.unexpected("write", err);
                        continue;
                    }
                    let cut = Scope::with_timeout(Duration::from_millis(2))
                        .run(async { stream.read(vec![0u8; len]).await.0 })
                        .await;
                    if cut.is_ok() || asked.elapsed() >= Duration::from_millis(15) {
                        // The worker stalled for about as long as the server
                        // takes to reply: the read may have reached the
                        // kernel only once the reply was there, and taken
                        // it, as a dropped read does (see `giong::task`).
                        // Nothing to check.
                        Counters::bump(&counters.deadline_unchecked);
                        continue;
                    }
                    match within(&counters, "late reply", read_exact(&stream, len)).await {
                        Some(Ok(reply)) if reply[1..] == msg[1..] => {
                            Counters::bump(&counters.deadline_cuts)
                        }
                        Some(Ok(_)) => counters.unexpected("late reply", "reply differs"),
                        Some(Err(err)) => counters
                            .unexpected("late reply", format!("{err}; {}", server_end().await)),
                        None => {}
                    }
                }
            }
            // Half-close, or have the server hang up on unread data.
            _ => {
                if rng.below(2) == 0 {
                    msg[0] = ECHO;
                    let _ = stream.write_all(msg).await;
                    let _ = stream.shutdown(Shutdown::Write);
                    // Read the echo and then the end of the stream.
                    let _ = within(&counters, "half-close", async {
                        let _ = recv_exact(&stream, len).await;
                        let _ = stream.recv().await;
                    })
                    .await;
                } else {
                    msg[0] = HANG_UP;
                    let _ = stream.write_all(msg).await;
                    let _ = within(&counters, "hang-up", stream.recv()).await;
                }
            }
        }
    }
}

async fn udp(
    peers: Vec<SocketAddr>,
    socket: UdpSocket,
    deadline: Instant,
    counters: Arc<Counters>,
) {
    let rng = Rng::new(socket.local_addr().unwrap().port().into());
    let socket = Rc::new(socket);
    // Answer whatever arrives; stop shortly after the deadline.
    let echo = giong::spawn({
        let (socket, counters) = (socket.clone(), counters.clone());
        async move {
            while let Ok(Ok((dgram, from))) = timeout(
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(500),
                socket.recv_from(),
            )
            .await
            {
                if dgram.as_slice().first() == Some(&b'?') {
                    let mut reply = dgram.as_slice().to_vec();
                    drop(dgram);
                    reply[0] = b'!';
                    if let (Err(err), _) = socket.send_to(reply, from).await {
                        counters.unexpected("udp send", err);
                    }
                }
                Counters::bump(&counters.datagrams);
            }
        }
    });
    while Instant::now() < deadline {
        let to = peers[rng.below(peers.len() as u64) as usize];
        let len = 1 + rng.below(1200) as usize;
        let mut msg = vec![b'u'; len];
        msg[0] = b'?';
        if let (Err(err), _) = socket.send_to(msg, to).await {
            counters.unexpected("udp send", err);
        }
        sleep(Duration::from_micros(200)).await;
    }
    let _ = echo.await;
}

async fn files(dir: std::path::PathBuf, deadline: Instant, counters: Arc<Counters>) {
    let report = giong::sandbox::report();
    // What the sandbox got, once, so that a run's log shows its layers.
    if let (Some(r), 0) = (&report, giong::worker_id()) {
        eprintln!("soak: sandbox {:?}, files {:?}", r.mode, r.files);
        for l in &r.layers {
            eprintln!(
                "soak: sandbox layer {:?}: {:?} ({})",
                l.layer, l.state, l.detail
            );
        }
    }
    let read_only = report.is_some_and(|r| r.files < giong::sandbox::FileAccess::ReadWrite);
    if read_only {
        return files_read_only(dir, deadline, counters).await;
    }
    let rng = Rng::new(giong::worker_id() as u64 + 77);
    let mut n = 0u64;
    while Instant::now() < deadline {
        n += 1;
        let path = dir.join(format!("w{}-{n}", giong::worker_id()));
        let result = async {
            let file = giong::fs::File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .await?;
            let len = 1 + rng.below(64 * 1024) as usize;
            let started = Instant::now();
            let (res, _) = file.write_all_at(vec![7u8; len], 0).await;
            Counters::record_max(&counters.file_write_us, started.elapsed());
            res?;
            let (res, buf) = file.read_at(vec![0u8; len], 0).await;
            assert_eq!(res?, len);
            assert!(buf.iter().all(|&b| b == 7));
            assert_eq!(file.metadata().await?.len(), len as u64);
            let started = Instant::now();
            if rng.below(2) == 0 {
                file.close().await?;
            } else {
                drop(file);
            }
            Counters::record_max(&counters.file_close_us, started.elapsed());
            giong::fs::remove_file(&path).await
        }
        .await;
        match result {
            Ok(()) => Counters::bump(&counters.files),
            Err(err) => counters.unexpected("files", err),
        }
    }
}

/// The file workload under a sandbox that allows no writes
/// (`GIONG_SANDBOX=read-only`): reads of a file made before, and now and
/// then a create the sandbox has to refuse.
async fn files_read_only(dir: std::path::PathBuf, deadline: Instant, counters: Arc<Counters>) {
    const LEN: usize = 64 * 1024;
    let rng = Rng::new(giong::worker_id() as u64 + 77);
    let path = dir.join(format!("r{}", giong::worker_id()));
    // std's own write, which giong's sandbox does not see.
    std::fs::write(&path, vec![7u8; LEN]).unwrap();
    let mut n = 0u64;
    while Instant::now() < deadline {
        n += 1;
        let result = async {
            if n % 16 == 0 {
                let refused = dir.join(format!("w{}-{n}", giong::worker_id()));
                match giong::fs::File::create(&refused).await {
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
                    Err(e) => return Err(e),
                    Ok(_) => panic!("a read-only sandbox let a create through"),
                }
            }
            let file = giong::fs::File::open(&path).await?;
            let len = 1 + rng.below(LEN as u64) as usize;
            let (res, buf) = file.read_at(vec![0u8; len], 0).await;
            assert_eq!(res?, len);
            assert!(buf.iter().all(|&b| b == 7));
            assert_eq!(file.metadata().await?.len(), LEN as u64);
            let started = Instant::now();
            if rng.below(2) == 0 {
                file.close().await?;
            } else {
                drop(file);
            }
            Counters::record_max(&counters.file_close_us, started.elapsed());
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Counters::bump(&counters.files),
            Err(err) => counters.unexpected("files", err),
        }
    }
    let _ = std::fs::remove_file(&path);
}

/// Measures how long the worker goes without running its tasks: the
/// longest overrun of a 1 ms sleep.
async fn heartbeat(deadline: Instant, counters: Arc<Counters>) {
    while Instant::now() < deadline {
        let started = Instant::now();
        sleep(Duration::from_millis(1)).await;
        let late = started.elapsed().saturating_sub(Duration::from_millis(1));
        Counters::record_max(&counters.worker_stall_us, late);
    }
}

/// Bounces a message around the workers through `spawn_on` and channels.
async fn cross_worker(workers: usize, deadline: Instant, counters: Arc<Counters>) {
    let handle = giong::handle();
    while Instant::now() < deadline {
        let target = (giong::worker_id() + 1) % workers;
        let (tx, mut rx) = giong::sync::mpsc::unbounded::<usize>();
        let task = handle.spawn_on(target, move || async move {
            let _ = tx.send(giong::worker_id());
            giong::worker_id()
        });
        match timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(id)) if id == target => {}
            other => counters.unexpected("cross worker", format!("{other:?}")),
        }
        match timeout(Duration::from_secs(5), task).await {
            Ok(Ok(id)) if id == target => Counters::bump(&counters.cross_worker),
            other => counters.unexpected("spawn_on", format!("{other:?}")),
        }
        sleep(Duration::from_micros(100)).await;
    }
}

/// What a round of [`splice_proxy`] does.
#[derive(Clone, Copy, PartialEq)]
enum SpliceRound {
    /// The whole stream, to its end.
    Whole,
    /// A `recv` first, forwarded by hand, then a splice of the rest: the
    /// splice starts with the receive's queue.
    AfterRecv,
    /// A splice that stops at a limit inside the stream; the rest is read
    /// with `recv`.
    Limit,
    /// A splice dropped while it waits for a writer that paused: its pipe
    /// may hold bytes, and must then be closed instead of kept.
    Cut,
}

/// The byte at `at` of a spliced stream: different at every offset of a
/// pipe's or a buffer's length, so a piece out of place shows.
fn spliced_byte(seed: u8, at: usize) -> u8 {
    ((at as u32).wrapping_mul(2_654_435_761) >> 13) as u8 ^ seed
}

/// Forwards streams with `splice_to`, the way a proxy does: a writer, the
/// proxy's two connections and a reader, all on this worker. Sizes mix the
/// copy path (4 KiB or less), small pipes and the 1 MiB pipes; every byte
/// that arrives is checked, and pipes are counted by the sampler.
async fn splice_proxy(deadline: Instant, rng: Rng, counters: Arc<Counters>) {
    let sources = TcpListener::bind("127.0.0.1:0").expect("bind");
    let sinks = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addrs = (sources.local_addr().unwrap(), sinks.local_addr().unwrap());
    while Instant::now() < deadline {
        // Two connections a round: paced on Windows as the clients are.
        #[cfg(windows)]
        let next = Instant::now() + WINDOWS_CONNECT_GAP;
        let len = match rng.below(3) {
            0 => 1 + rng.below(4096),
            1 => 4097 + rng.below(60 * 1024),
            _ => 64 * 1024 + rng.below(2 * 1024 * 1024),
        } as usize;
        let round = match rng.below(4) {
            0 => SpliceRound::Whole,
            1 => SpliceRound::AfterRecv,
            2 => SpliceRound::Limit,
            _ => SpliceRound::Cut,
        };
        let limit = 1 + rng.below(len as u64);
        let seed = rng.below(256) as u8;
        splice_round(&sources, &sinks, addrs, len, round, limit, seed, &counters).await;
        #[cfg(windows)]
        sleep(next.saturating_duration_since(Instant::now())).await;
        #[cfg(not(windows))]
        sleep(Duration::from_micros(100)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn splice_round(
    sources: &TcpListener,
    sinks: &TcpListener,
    (source_addr, sink_addr): (SocketAddr, SocketAddr),
    len: usize,
    round: SpliceRound,
    limit: u64,
    seed: u8,
    counters: &Counters,
) {
    let data: Rc<Vec<u8>> = Rc::new((0..len).map(|at| spliced_byte(seed, at)).collect());
    let cut = round == SpliceRound::Cut;
    // The whole stream and a half-close; for a cut, half of it and a pause
    // longer than the cut's timeout.
    let writer = giong::spawn({
        let data = data.clone();
        async move {
            let stream = TcpStream::connect(source_addr).await?;
            if cut {
                stream.write_all(data[..len / 2].to_vec()).await.0?;
                sleep(Duration::from_millis(50)).await;
                return Ok(());
            }
            stream.write_all(data.to_vec()).await.0?;
            stream.shutdown(Shutdown::Write)
        }
    });
    let accepted = within(counters, "splice accept", sources.accept()).await;
    let Some(Ok(src)) = accepted else {
        if let Some(Err(err)) = accepted {
            counters.unexpected("splice accept", err);
        }
        return;
    };
    let dst = match TcpStream::connect(sink_addr).await {
        Ok(dst) => dst,
        Err(err) => return counters.unexpected("splice connect", err),
    };
    let sink = match within(counters, "splice sink accept", sinks.accept()).await {
        Some(Ok(sink)) => sink,
        Some(Err(err)) => return counters.unexpected("splice sink accept", err),
        None => return,
    };
    // What arrived, and the error that ended the stream if it did not end
    // cleanly.
    let reader = giong::spawn(async move {
        let mut got = Vec::new();
        loop {
            match sink.recv().await {
                Ok(data) if data.is_empty() => return (got, None),
                Ok(data) => got.extend_from_slice(&data),
                Err(err) => return (got, Some(err)),
            }
        }
    });

    let mut forwarded = 0;
    if round == SpliceRound::AfterRecv {
        let first = match within(counters, "recv before splice", src.recv()).await {
            Some(Ok(first)) => first.to_vec(),
            Some(Err(err)) => return counters.unexpected("recv before splice", err),
            None => return,
        };
        forwarded = first.len();
        if let (Err(err), _) = dst.write_all(first).await {
            return counters.unexpected("splice forward", err);
        }
    }
    let limit = if round == SpliceRound::Limit {
        limit
    } else {
        u64::MAX
    };
    if cut {
        match timeout(Duration::from_millis(10), src.splice_to(&dst, limit)).await {
            Err(_) => Counters::bump(&counters.splice_cuts),
            // The pause outlasted by a stall: the writer closed first.
            Ok(Ok(n)) => forwarded += n as usize,
            Ok(Err(err)) => counters.unexpected("cut splice", err),
        }
    } else {
        match within(counters, "splice", src.splice_to(&dst, limit)).await {
            Some(Ok(n)) => {
                let want = (len - forwarded).min(limit.min(usize::MAX as u64) as usize);
                if n as usize != want {
                    counters.unexpected("splice", format!("moved {n} bytes of {want}"));
                }
                forwarded += n as usize;
                Counters::bump(&counters.splices);
                counters.spliced_bytes.fetch_add(n, Ordering::Relaxed);
            }
            Some(Err(err)) => counters.unexpected("splice", err),
            None => {}
        }
        // What the limit left is still the source's, in order.
        if round == SpliceRound::Limit && forwarded < len {
            match within(
                counters,
                "recv after splice",
                recv_exact(&src, len - forwarded),
            )
            .await
            {
                Some(Ok(rest)) if rest[..] == data[forwarded..] => {}
                Some(Ok(_)) => counters.unexpected("recv after splice", "bytes out of place"),
                Some(Err(err)) => counters.unexpected("recv after splice", err),
                None => {}
            }
        }
    }
    drop((src, dst));
    match within(counters, "splice reader", reader).await {
        Some(Ok((got, err))) => {
            // A cut ends the stream wherever it fell: what arrived is a
            // prefix, never stale or misplaced bytes, and the end is clean.
            // On Windows the cut can leave a send of the copy loop in flight
            // on `dst`; the drop above closes `dst` once that send is done
            // (#587), where it once reset the connection (#584).
            if let Some(err) = err {
                counters.unexpected("splice reader", err);
            } else if !(cut || got.len() == forwarded) || got[..] != data[..got.len()] {
                counters.unexpected(
                    "splice reader",
                    format!(
                        "{} bytes arrived, {forwarded} forwarded, not in place",
                        got.len()
                    ),
                );
            }
        }
        Some(Err(err)) => counters.unexpected("splice reader", err),
        None => {}
    }
    match within(counters, "splice writer", writer).await {
        // A cut drops the source under the writer.
        Some(Ok(Ok(()))) => {}
        Some(Ok(Err(_))) if cut => {}
        Some(Ok(Err(err))) => counters.unexpected("splice writer", err),
        Some(Err(err)) => counters.unexpected("splice writer", err),
        None => {}
    }
}

/// Open pipe ends of 1 MiB or more: the pipes `splice_to` enlarged.
#[cfg(target_os = "linux")]
fn large_pipe_ends() -> u64 {
    let Ok(dir) = std::fs::read_dir("/proc/self/fd") else {
        return 0;
    };
    dir.flatten()
        .filter(|e| {
            std::fs::read_link(e.path()).is_ok_and(|l| l.to_string_lossy().starts_with("pipe:"))
        })
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        // SAFETY: F_GETPIPE_SZ only reads; a descriptor closed meanwhile
        // fails with EBADF, and one reused by something else with EINVAL.
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) } >= 1 << 20)
        .count() as u64
}

/// The most 1 MiB pipes `splice_to` keeps per process: a quarter of the
/// user's soft pipe budget (`fs.pipe-user-pages-soft`, in 4 KiB pages).
#[cfg(target_os = "linux")]
fn large_pipes_allowed() -> Option<u64> {
    let soft: u64 = std::fs::read_to_string("/proc/sys/fs/pipe-user-pages-soft")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(if soft == 0 { 256 } else { soft / 4 / 256 })
}

/// After the soak, a new runtime still gets a 1 MiB pipe: the count of
/// large pipes went back down as they closed, so the budget was not used
/// up by pipes that are gone.
#[cfg(target_os = "linux")]
fn large_pipes_are_granted_again() {
    let (l, addr) = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        (l, addr)
    };
    let (sink_l, sink_addr) = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        (l, addr)
    };
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.write_all(&vec![1u8; 256 * 1024]).unwrap();
        // The splice waits here with its pipe open.
        std::thread::sleep(Duration::from_millis(300));
    });
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut s = sink_l.accept().unwrap().0;
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        out.len()
    });
    let seen = Arc::new(AtomicU64::new(0));
    let (l, seen2) = (Mutex::new(Some(l)), seen.clone());
    giong::Builder::new()
        .workers(1)
        .build()
        .unwrap()
        .run(move |_| {
            let l = TcpListener::from_std(l.lock().unwrap().take().unwrap());
            let seen = seen2.clone();
            async move {
                let src = l.accept().await.unwrap();
                let dst = TcpStream::connect(sink_addr).await.unwrap();
                let splice = giong::spawn(async move { src.splice_to(&dst, u64::MAX).await });
                sleep(Duration::from_millis(150)).await;
                seen.store(large_pipe_ends(), Ordering::Relaxed);
                assert_eq!(splice.await.unwrap().unwrap(), 256 * 1024);
            }
        })
        .unwrap();
    writer.join().unwrap();
    assert_eq!(reader.join().unwrap(), 256 * 1024);
    assert!(
        seen.load(Ordering::Relaxed) >= 2,
        "a splice after the soak got no 1 MiB pipe: the large pipe budget was used up"
    );
}

#[cfg(unix)]
fn open_fds() -> usize {
    // macOS lists a process's own descriptors in /dev/fd.
    let dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    std::fs::read_dir(dir).unwrap().count()
}

/// The process's open handles: sockets, files, events, threads and the rest.
#[cfg(windows)]
fn open_fds() -> usize {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0u32;
    // SAFETY: the pseudo handle of this process, and a local to write to.
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    assert!(ok != 0, "GetProcessHandleCount failed");
    count as usize
}

#[cfg(target_os = "linux")]
fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// Resident memory from the kernel's task information (`proc_pidinfo`).
#[cfg(target_os = "macos")]
fn rss_kib() -> u64 {
    // SAFETY: all-zero is a valid `proc_taskinfo`, which the call fills in;
    // the size passed is its size.
    unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        );
        assert_eq!(n, size, "proc_pidinfo: {}", std::io::Error::last_os_error());
        info.pti_resident_size / 1024
    }
}

/// The process's working set, Windows' resident memory.
#[cfg(windows)]
fn rss_kib() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: all-zero is a valid value of this plain structure.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the pseudo handle of this process, and a structure of the size
    // given.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    assert!(ok != 0, "GetProcessMemoryInfo failed");
    counters.WorkingSetSize as u64 / 1024
}

/// One short life of a runtime, using what the soak uses: two workers
/// share a listening address and take connections that carry a message
/// each, a datagram goes round, a file is written, synced and removed.
fn runtime_life() {
    const CONNECTIONS: usize = 20;
    let (holder, port) = common::shared_port();
    let shared: SocketAddr = ([127, 0, 0, 1], port).into();
    let dir = std::env::temp_dir().join(format!("giong-soak-life-{}", std::process::id()));
    giong::Builder::new()
        .workers(2)
        .build()
        .unwrap()
        .run(move |worker| {
            let path = dir.with_extension(format!("{worker}.tmp"));
            async move {
                let listener = TcpListener::bind(shared).unwrap();
                // Let both listeners come up, so that the address is shared.
                sleep(Duration::from_millis(100)).await;
                let accept = giong::spawn(async move {
                    while let Ok(Ok(stream)) =
                        timeout(Duration::from_millis(500), listener.accept()).await
                    {
                        giong::spawn(async move {
                            while let Ok(data) = stream.recv().await {
                                if data.is_empty()
                                    || stream.write_all(data.to_vec()).await.0.is_err()
                                {
                                    return;
                                }
                            }
                        });
                    }
                });
                for _ in 0..CONNECTIONS {
                    let stream = connect_life(shared).await;
                    stream.write_all(vec![ECHO; 8]).await.0.unwrap();
                    let mut back = 0;
                    while back < 8 {
                        let data = stream.recv().await.unwrap();
                        assert!(!data.is_empty(), "the echo server hung up");
                        back += data.len();
                    }
                }
                accept.await.unwrap();

                let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
                udp.send_to(vec![1u8], udp.local_addr().unwrap())
                    .await
                    .0
                    .unwrap();
                drop(udp.recv_from().await.unwrap());

                let file = giong::fs::File::create(&path).await.unwrap();
                file.write_all_at(vec![0u8; 16], 0).await.0.unwrap();
                file.sync_all().await.unwrap();
                drop(file);
                giong::fs::remove_file(&path).await.unwrap();
            }
        })
        .unwrap();
    drop(holder);
}

/// Winsock's "no buffer space" (#504): see [`connect_life`].
const WSAENOBUFS: i32 = 10055;

/// Shows one Winsock error before a test takes its count of handles.
/// Windows reads the text of a system error from a message file, the `.mui`
/// of the DLL that owns the message, the first time one is shown, and keeps
/// that file open for the rest of the process. On windows-2022 and
/// windows-2025, the first Winsock error shown opened
/// `en-US\mswsock.dll.mui` and `en-US\KernelBase.dll.mui`. A connect
/// tried again after `WSAENOBUFS` prints its error, so a life that met one
/// ended a handle up ([#729](https://github.com/giong-run/Giong/issues/729)).
/// Shown here first, before the count, the files are open already when a
/// life shows one.
fn load_error_messages() {
    if cfg!(windows) {
        let _ = std::io::Error::from_raw_os_error(WSAENOBUFS).to_string();
    }
}

/// A connect of [`runtime_life`] to the workers' shared port. On Windows a
/// loopback connect fails now and then with `WSAENOBUFS` (10055), the
/// standard library's too: once in this test (#504), once in giong-cli's
/// loadgen tests, whose connects are the standard library's, both on
/// windows-2025. It is not running out of ports: 650,000 loopback connects
/// in 100 s on both runner images ran out of ports thousands of times, and
/// Windows said so with `WSAEADDRINUSE` (10048) every time, never 10055. So
/// a connect that gets 10055 is tried again for up to 200 ms, which the
/// accept loop's 500 ms wait covers; one that still fails says what the
/// machine had.
async fn connect_life(addr: SocketAddr) -> TcpStream {
    let mut tries = 0;
    loop {
        match TcpStream::connect(addr).await {
            Ok(stream) => return stream,
            Err(e) if cfg!(windows) && e.raw_os_error() == Some(WSAENOBUFS) && tries < 10 => {
                tries += 1;
                eprintln!("connect to {addr}: {e}; trying again ({tries})");
                sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!(
                "connect to {addr}, after {tries} tries again: {e}{}",
                ports_in_use(addr)
            ),
        }
    }
}

/// What the machine says about its TCP ports, for the message of a failed
/// connect to `addr` (#504): whether a blocking connect of the standard
/// library to the same address works now (if it does, the machine was not
/// short of anything the connect needs), its connections by state, and its
/// dynamic port range. Seen with `WSAENOBUFS` on Windows; not running out
/// of ports, which 40,000 connections in TIME_WAIT did not do.
#[cfg(windows)]
fn ports_in_use(addr: SocketAddr) -> String {
    use std::process::Command;
    let again = match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(_) => "works".to_string(),
        Err(e) => format!("fails too: {e}"),
    };
    let run = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_else(|e| format!("{program}: {e}"))
    };
    let mut states = BTreeMap::<String, usize>::new();
    for line in run("netstat", &["-an", "-p", "TCP"]).lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() == 4 && fields[0] == "TCP" {
            *states.entry(fields[3].to_string()).or_default() += 1;
        }
    }
    let range = run("netsh", &["int", "ipv4", "show", "dynamicport", "tcp"]);
    format!(
        "\nthe standard library's connect to {addr} right after: {again}\n\
         TCP connections by state: {states:?}\n{}",
        range.trim()
    )
}

#[cfg(unix)]
fn ports_in_use(_: SocketAddr) -> String {
    String::new()
}

/// What each open descriptor is, by number: where its link in `/proc` or
/// `/dev/fd` points. Only for the message of a failed check.
#[cfg(unix)]
fn open_handles() -> BTreeMap<usize, String> {
    let dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let fd = entry.file_name().to_str()?.parse().ok()?;
            let target = std::fs::read_link(entry.path()).ok()?;
            Some((fd, target.display().to_string()))
        })
        .collect()
}

/// What each open handle is, by value: its object type (`File` for a file
/// or socket, `Event`, `Thread`, `Key`, ...). Only for the message of a
/// failed check. Handle values are multiples of 4; the ones in use stay
/// well below the bound searched.
#[cfg(windows)]
fn open_handles() -> BTreeMap<usize, String> {
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryObject(
            handle: isize,
            class: u32,
            info: *mut u64,
            len: u32,
            returned: *mut u32,
        ) -> i32;
    }
    const OBJECT_TYPE_INFORMATION: u32 = 2;
    let mut buf = vec![0u64; 256];
    let mut handles = BTreeMap::new();
    for handle in (4..0x4_0000usize).step_by(4) {
        let mut returned = 0;
        // SAFETY: a buffer of the length given, which the call fills with an
        // OBJECT_TYPE_INFORMATION; asking for the type never blocks, unlike
        // asking for the name. A value that is no handle fails.
        let status = unsafe {
            NtQueryObject(
                handle as isize,
                OBJECT_TYPE_INFORMATION,
                buf.as_mut_ptr(),
                (buf.len() * 8) as u32,
                &mut returned,
            )
        };
        if status < 0 {
            continue;
        }
        // SAFETY: on success the buffer starts with the type's name, a
        // UNICODE_STRING whose characters the call wrote into the buffer.
        let name = unsafe {
            let name = &*(buf.as_ptr() as *const UnicodeString);
            let chars = std::slice::from_raw_parts(name.buffer, name.length as usize / 2);
            String::from_utf16_lossy(chars)
        };
        // A file handle says what it is: a disk file, a pipe or socket
        // (sockets are pipes to GetFileType), a character device.
        let name = if name == "File" {
            use windows_sys::Win32::Storage::FileSystem::GetFileType;
            // SAFETY: a handle the query above found open; asking for its
            // kind does not block.
            let kind = unsafe { GetFileType(handle as _) };
            let kind = match kind {
                1 => "disk",
                2 => "character device",
                3 => "pipe or socket",
                _ => "unknown",
            };
            format!("File ({kind})")
        } else if name == "Event" {
            format!("Event ({})", event_kind(handle))
        } else {
            name
        };
        handles.insert(handle, name);
    }
    handles
}

/// Whether the event behind `handle` resets itself when a wait ends
/// (`auto-reset`, a synchronization event) or stays set until it is reset
/// (`manual-reset`, a notification event). giong makes only manual-reset
/// events: the one each thread keeps for its file transfers.
#[cfg(windows)]
fn event_kind(handle: usize) -> &'static str {
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryEvent(
            handle: isize,
            class: u32,
            info: *mut [u32; 2],
            len: u32,
            returned: *mut u32,
        ) -> i32;
    }
    let mut info = [0u32; 2];
    let mut returned = 0;
    // SAFETY: EVENT_BASIC_INFORMATION (class 0) is two 32-bit fields, the
    // event's type and its state, written into a local of that size.
    let status = unsafe { NtQueryEvent(handle as isize, 0, &mut info, 8, &mut returned) };
    match (status >= 0, info[0]) {
        (true, 0) => "manual-reset",
        (true, 1) => "auto-reset",
        _ => "unknown kind",
    }
}

/// The descriptors or handles open now that were not in `before`, and on
/// Windows the threads alive now: a handle a thread holds for itself (an
/// event Winsock or giong keeps per thread) goes with its thread.
fn new_handles(before: &BTreeMap<usize, String>) -> String {
    let now = open_handles();
    let new: Vec<String> = now
        .iter()
        .filter(|(n, what)| before.get(n) != Some(what))
        .map(|(n, what)| format!("{n:#x} {what}"))
        .collect();
    #[cfg(unix)]
    let threads = String::new();
    #[cfg(windows)]
    let threads = format!("; threads alive: {}", live_threads().join(", "));
    format!("[{}]{threads}", new.join(", "))
}

/// The threads of this process, by id and name (unnamed: `-`).
#[cfg(windows)]
fn live_threads() -> Vec<String> {
    #[repr(C)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread: u32,
        owner: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> isize;
        fn Thread32First(snapshot: isize, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread: u32) -> isize;
        fn GetThreadDescription(thread: isize, description: *mut *mut u16) -> i32;
        fn LocalFree(memory: *mut u16) -> *mut u16;
        fn CloseHandle(handle: isize) -> i32;
    }
    const TH32CS_SNAPTHREAD: u32 = 4;
    const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x800;
    let pid = std::process::id();
    let mut threads = Vec::new();
    // SAFETY: plain calls with an entry of the size it says; the snapshot,
    // each thread handle and each description are freed once read.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == -1 {
            return threads;
        }
        let mut entry = std::mem::zeroed::<ThreadEntry>();
        entry.size = std::mem::size_of::<ThreadEntry>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.owner == pid {
                let mut name = String::from("-");
                let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, entry.thread);
                if thread != 0 {
                    let mut text = std::ptr::null_mut();
                    if GetThreadDescription(thread, &mut text) >= 0 && !text.is_null() {
                        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
                        let read = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                        if !read.is_empty() {
                            name = read;
                        }
                        LocalFree(text);
                    }
                    CloseHandle(thread);
                }
                threads.push(format!("{} {name}", entry.thread));
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    threads
}

/// The descriptor count once it is back to `before` or below, or after 15
/// seconds. On Linux and macOS it is back at once. Windows' handle count
/// also holds what threads that are still ending use, such as the blocking
/// pool's, which stop after 10 idle seconds: those come down, a leak stays.
fn settled_fds(before: usize) -> usize {
    let give_up = Instant::now() + Duration::from_secs(15);
    loop {
        let now = open_fds();
        if now <= before || Instant::now() > give_up {
            return now;
        }
        eprintln!("soak: {now} descriptors open, {before} before the soak; waiting");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Waits until the descriptor count has not gone down for 12 seconds (at
/// most a minute): the blocking threads stop after 10 idle seconds.
#[cfg(windows)]
fn quiet_fds() {
    let start = Instant::now();
    let (mut low, mut since) = (open_fds(), Instant::now());
    while since.elapsed() < Duration::from_secs(12) && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(200));
        let now = open_fds();
        if now < low {
            (low, since) = (now, Instant::now());
        }
    }
}

fn median(values: &mut [u64]) -> u64 {
    values.sort_unstable();
    values[values.len() / 2]
}

#[test]
#[ignore = "runs for GIONG_SOAK_SECS (default 60); run with --ignored"]
fn soak() {
    let secs: u64 = std::env::var("GIONG_SOAK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    // On Windows, a short soak first. Windows opens handles once per process
    // for some of what the soak does (Winsock's helpers, the thread that
    // hands round a shared address's connections), and they stay open: the
    // count before the soak is taken once they are
    // (`the_descriptor_count_is_flat_over_runtime_lives` checks that they
    // are opened once, not per runtime).
    #[cfg(windows)]
    run(workers, 5);
    // Once the warm-up's blocking threads have stopped, with the event each
    // keeps for its transfers: counted while they live, those would hide as
    // many handles left behind by the soak.
    #[cfg(windows)]
    quiet_fds();
    load_error_messages();
    let fds_before = open_fds();
    let handles_before = open_handles();
    #[cfg(windows)]
    eprintln!("soak: threads before: {}", live_threads().join(", "));
    #[cfg(windows)]
    let origins = origins::watch();
    let (counters, samples, idle) = run(workers, secs);

    let c = &counters;

    // 1. Every scenario behaved as designed.
    assert_eq!(c.unexpected.load(Ordering::Relaxed), 0, "unexpected errors");
    // Refused connects are the kernel's (see `Counters::connects_refused`):
    // one in 317 million was measured, so one in 50 million leaves room and
    // still fails when a listener stops answering.
    let (refused, connections) = (
        c.connects_refused.load(Ordering::Relaxed),
        c.connections.load(Ordering::Relaxed),
    );
    assert!(
        refused <= 1 + connections / 50_000_000,
        "{refused} of {connections} connects were refused while every listener was up"
    );
    assert_eq!(
        c.ports_used_up.load(Ordering::Relaxed),
        0,
        "connects found no free local port: the clients' pace is too fast"
    );
    // WSAENOBUFS on a loopback connect (#504) came once in a run of a few
    // hundred thousand connects; a hundred in a million would be something
    // else running short.
    let nobufs = c.connects_nobufs.load(Ordering::Relaxed);
    assert!(
        nobufs <= 1 + connections / 10_000,
        "{nobufs} of {connections} connects failed with WSAENOBUFS"
    );
    assert!(c.connections.load(Ordering::Relaxed) > 0);
    assert!(c.cancelled_recvs.load(Ordering::Relaxed) > 0);
    assert!(c.deadline_cuts.load(Ordering::Relaxed) > 0);
    assert!(c.deadline_trips.load(Ordering::Relaxed) > 0);
    assert!(c.splices.load(Ordering::Relaxed) > 0);
    assert!(c.splice_cuts.load(Ordering::Relaxed) > 0);
    // splice_to's large pipes stay within its share of the user's budget,
    // and the share is still there after the soak.
    #[cfg(target_os = "linux")]
    if let Some(allowed) = large_pipes_allowed() {
        let ends = c.large_pipe_ends.load(Ordering::Relaxed);
        assert!(
            ends <= 2 * allowed,
            "{ends} ends of 1 MiB pipes open at once, more than {allowed} pipes"
        );
        if allowed > 0 {
            large_pipes_are_granted_again();
        }
    }

    // 2. Every worker's driver went back to idle.
    for (worker, stats, quiet) in &idle {
        assert!(quiet, "worker {worker} did not go idle: {stats}");
    }

    // 3. Descriptors: nothing left once the runtime is gone, and no growth
    //    during the run beyond the connections that happen to be open.
    // The watcher stops first: its thread holds handles of its own.
    #[cfg(windows)]
    let traced = origins.map(origins::Watcher::finish);
    let fds_after = settled_fds(fds_before);
    #[allow(unused_mut)]
    let mut new = new_handles(&handles_before);
    // Winsock makes a few events for itself the first time some paths run
    // (one in the WSASocketW that sets up a protocol, one in a closesocket
    // that has to wait), on whichever thread gets there first, and keeps
    // them for the life of the process. Soaks of one to two and a half
    // hours each ended with one of them and nothing else, whatever their
    // length and connection count: made once, not per socket. Up to two
    // events whose traced open came from inside ws2_32 or mswsock are
    // allowed; an event giong made, one opened where the trace cannot
    // tell, or any other handle left behind still fails here.
    #[cfg(windows)]
    let system = match traced {
        Some(origins) => {
            let events: Vec<usize> = open_handles()
                .into_iter()
                .filter(|(n, what)| {
                    what.starts_with("Event") && handles_before.get(n) != Some(what)
                })
                .map(|(n, _)| n)
                .collect();
            let (report, winsock) = origins.report(&events);
            new += &report;
            winsock.min(2)
        }
        None => 0,
    };
    #[cfg(unix)]
    let system = 0;
    eprintln!("soak: {fds_after} descriptors open, {fds_before} before the soak; new since: {new}");
    assert!(
        fds_after <= fds_before + system,
        "descriptors leaked: {fds_after} open, {fds_before} before the soak; new since: {new}"
    );
    if samples.len() >= 8 {
        let half = samples.len() / 2;
        let first = samples[1..half].iter().map(|s| s.0).max().unwrap();
        let second = samples[half..samples.len() - 1]
            .iter()
            .map(|s| s.0)
            .max()
            .unwrap();
        // Each open connection holds two descriptors, client and server.
        let slack = (2 * workers * clients() + 16) as u64;
        assert!(
            second <= first + slack,
            "descriptor count grew: at most {first} in the first half, {second} in the second"
        );

        // 4. Memory levels off after the first quarter: compare the medians
        //    of the second and the last quarter.
        let quarter = samples.len() / 4;
        let mut q2: Vec<u64> = samples[quarter..2 * quarter].iter().map(|s| s.1).collect();
        let mut q4: Vec<u64> = samples[3 * quarter..].iter().map(|s| s.1).collect();
        let (q2, q4) = (median(&mut q2), median(&mut q4));
        assert!(
            q4 <= q2 + q2 / 10 + 8 * 1024,
            "resident memory kept growing: median {q2} KiB in the second quarter, {q4} KiB in the last"
        );
    }
}

/// What [`soak`] checks after a run: the counters, the descriptor count and
/// resident memory sampled once a second, and how each worker's driver
/// ended.
type Run = (Arc<Counters>, Vec<(u64, u64)>, Vec<(usize, String, bool)>);

/// `work` under a grant for what the soak does in `dir`, where
/// `GIONG_SOAK_GRANT` is set.
#[cfg(feature = "grants")]
#[derive(Clone)]
struct Granted(Option<giong::grant::Grant>);

#[cfg(feature = "grants")]
impl Granted {
    fn new(dir: &std::path::Path, addr: SocketAddr) -> Self {
        use giong::grant::{Access, Grant};
        Self(std::env::var_os("GIONG_SOAK_GRANT").map(|_| {
            let grant = Grant::builder("soak")
                .connect("127.0.0.1:*")
                .listen(&addr.to_string())
                .listen("127.0.0.1:0");
            // Windows has no rule for files.
            #[cfg(unix)]
            let grant = grant.files(dir, Access::ReadWrite);
            let _ = (dir, Access::ReadOnly);
            grant.build().unwrap()
        }))
    }

    /// Fails unless what no rule names is refused, where there is a grant.
    fn check(&self) {
        let other = TcpListener::bind("127.0.0.2:0");
        assert!(self.0.is_none() || other.is_err(), "not under the grant");
    }

    async fn run<F: std::future::Future>(self, work: impl FnOnce() -> F) -> F::Output {
        match self.0 {
            Some(grant) => grant.scope(work).await,
            None => work().await,
        }
    }
}

#[cfg(not(feature = "grants"))]
#[derive(Clone)]
struct Granted;

#[cfg(not(feature = "grants"))]
impl Granted {
    fn new(_: &std::path::Path, _: SocketAddr) -> Self {
        Self
    }

    fn check(&self) {}

    async fn run<F: std::future::Future>(self, work: impl FnOnce() -> F) -> F::Output {
        work().await
    }
}

/// The soak's traffic on `workers` workers for `secs` seconds.
fn run(workers: usize, secs: u64) -> Run {
    // A free port for every worker's listener (SO_REUSEPORT), and one UDP
    // socket per worker, bound up front so that every worker knows the others.
    let (port_holder, port) = common::shared_port();
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let udp_sockets: Vec<_> = (0..workers)
        .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
        .collect();
    let udp_peers: Vec<SocketAddr> = udp_sockets
        .iter()
        .map(|s| s.local_addr().unwrap())
        .collect();
    let udp_sockets = Arc::new(Mutex::new(
        udp_sockets.into_iter().map(Some).collect::<Vec<_>>(),
    ));
    let dir = std::env::temp_dir().join(format!("giong-soak-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // As a rule names it: without symbolic links on the way.
    #[cfg(unix)]
    let dir = dir.canonicalize().unwrap();
    let granted = Granted::new(&dir, addr);

    let counters = Arc::new(Counters::default());
    let samples = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (samples, stop, counters) = (samples.clone(), stop.clone(), counters.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let (fds, rss) = (open_fds() as u64, rss_kib());
                samples.lock().unwrap().push((fds, rss));
                #[cfg(target_os = "linux")]
                counters
                    .large_pipe_ends
                    .fetch_max(large_pipe_ends(), Ordering::Relaxed);
                let t = start.elapsed().as_secs();
                if t % 10 == 0 {
                    eprintln!(
                        "soak: {t:>5}s  fds {fds:>4}  rss {:>6} KiB  conns {:>9}  echoes {:>9}  \
                         cancelled {:>8}  split {:>8}  datagrams {:>9}  files {:>7}  hops {:>8}  splices {:>7}",
                        rss,
                        counters.connections.load(Ordering::Relaxed),
                        counters.round_trips.load(Ordering::Relaxed),
                        counters.cancelled_recvs.load(Ordering::Relaxed),
                        counters.split.load(Ordering::Relaxed),
                        counters.datagrams.load(Ordering::Relaxed),
                        counters.files.load(Ordering::Relaxed),
                        counters.cross_worker.load(Ordering::Relaxed),
                        counters.splices.load(Ordering::Relaxed),
                    );
                }
            }
        })
    };

    let watch = {
        let (stop, counters) = (stop.clone(), counters.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                std::thread::sleep(Duration::from_millis(10));
                let late = started.elapsed().saturating_sub(Duration::from_millis(10));
                Counters::record_max(&counters.plain_stall_us, late);
            }
        })
    };

    let deadline = Instant::now() + Duration::from_secs(secs);
    let idle = Arc::new(Mutex::new(Vec::new()));
    {
        let (counters, idle, dir) = (counters.clone(), idle.clone(), dir.clone());
        giong::Builder::new()
            .workers(workers)
            .recv_buffers(RECV_BUFFERS, 4096)
            // The balanced listeners also read the workers' CPU time.
            .balance_by_cpu_time(true)
            .build()
            .unwrap()
            .run(move |worker| {
                let (counters, idle, dir) = (counters.clone(), idle.clone(), dir.clone());
                let udp_socket = udp_sockets.lock().unwrap()[worker].take().unwrap();
                let udp_peers = udp_peers.clone();
                let granted = granted.clone();
                granted.clone().run(move || async move {
                    let listener = if worker % 2 == 0 {
                        TcpListener::bind_balanced(addr)
                    } else {
                        TcpListener::bind(addr)
                    }
                    .expect("bind");
                    let acceptor = giong::spawn({
                        let (counters, granted) = (counters.clone(), granted.clone());
                        async move {
                            loop {
                                // Clients on other workers may still be
                                // connecting right after the deadline.
                                let left = deadline.saturating_duration_since(Instant::now())
                                    + Duration::from_secs(2);
                                match timeout(left, listener.accept()).await {
                                    Ok(Ok(stream)) => {
                                        let counters = counters.clone();
                                        let served = move || serve(stream, deadline, counters);
                                        giong::spawn(granted.clone().run(served));
                                    }
                                    Ok(Err(err)) => counters.unexpected("accept", err),
                                    Err(_) => return,
                                }
                            }
                        }
                    });
                    granted.check();
                    // Let every worker's listener come up first.
                    sleep(Duration::from_millis(100)).await;

                    let mut tasks = Vec::new();
                    let clients = clients();
                    for i in 0..clients {
                        let rng = Rng::new((worker * clients + i) as u64 + 1);
                        let counters = counters.clone();
                        let client = move || client(addr, deadline, rng, counters);
                        tasks.push(giong::spawn(granted.clone().run(client)));
                    }
                    let udp_socket = UdpSocket::from_std(udp_socket);
                    tasks.push(giong::spawn(udp(
                        udp_peers,
                        udp_socket,
                        deadline,
                        counters.clone(),
                    )));
                    tasks.push(giong::spawn(files(dir, deadline, counters.clone())));
                    tasks.push(giong::spawn(heartbeat(deadline, counters.clone())));
                    tasks.push(giong::spawn(splice_proxy(
                        deadline,
                        Rng::new(1_000_000 + worker as u64),
                        counters.clone(),
                    )));
                    tasks.push(giong::spawn(cross_worker(
                        workers,
                        deadline,
                        counters.clone(),
                    )));
                    for task in tasks {
                        task.await.expect("task");
                    }
                    acceptor.await.expect("acceptor");

                    granted.check();

                    // Server tasks see their clients go away; give the last
                    // closes and cancellations a moment to complete.
                    let settle = Instant::now() + Duration::from_secs(5);
                    loop {
                        sleep(Duration::from_millis(20)).await;
                        let stats = giong::observe::worker_stats();
                        // The main future is not counted as a task; the one
                        // operation left in flight is the eventfd read that
                        // cross-thread wake-ups complete.
                        let quiet = stats.tasks == 0
                            && stats.tracked_ops == 0
                            && stats.inflight <= 1
                            && stats.free_recv_buffers == stats.recv_buffers;
                        if quiet || Instant::now() > settle {
                            idle.lock()
                                .unwrap()
                                .push((worker, format!("{stats:?}"), quiet));
                            break;
                        }
                    }
                })
            })
            .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    watch.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    drop(port_holder);

    let c = &counters;
    eprintln!(
        "soak: done after {secs}s on {workers} workers: {} connections, {} echoes, \
         {} cancelled receives, {} reads cut by a deadline ({} more not checked after a \
         stall), {} round trips under a deadline, {} messages received in pieces, {} datagrams, {} files, \
         {} cross-worker hops, {} splices ({} MiB, {} cut while waiting, at most {} \
         1 MiB pipe ends open), {} connects refused by the kernel, {} connects that \
         found no free local port, {} connects tried again after WSAENOBUFS",
        c.connections.load(Ordering::Relaxed),
        c.round_trips.load(Ordering::Relaxed),
        c.cancelled_recvs.load(Ordering::Relaxed),
        c.deadline_cuts.load(Ordering::Relaxed),
        c.deadline_unchecked.load(Ordering::Relaxed),
        c.deadline_trips.load(Ordering::Relaxed),
        c.split.load(Ordering::Relaxed),
        c.datagrams.load(Ordering::Relaxed),
        c.files.load(Ordering::Relaxed),
        c.cross_worker.load(Ordering::Relaxed),
        c.splices.load(Ordering::Relaxed),
        c.spliced_bytes.load(Ordering::Relaxed) >> 20,
        c.splice_cuts.load(Ordering::Relaxed),
        c.large_pipe_ends.load(Ordering::Relaxed),
        c.connects_refused.load(Ordering::Relaxed),
        c.ports_used_up.load(Ordering::Relaxed),
        c.connects_nobufs.load(Ordering::Relaxed),
    );
    eprintln!(
        "soak: {}",
        c.longest().replacen("longest so far", "longest", 1)
    );
    let samples = std::mem::take(&mut *samples.lock().unwrap());
    let idle = std::mem::take(&mut *idle.lock().unwrap());
    (counters, samples, idle)
}

/// New events Winsock may make for itself, at most, that the lives check
/// allows when tracing places their open inside ws2_32 or mswsock.
const WINSOCK_EVENTS: usize = 2;

/// Checks that after [`load_error_messages`], showing the Winsock errors a
/// connect can meet opens no message file, so a life that prints one leaves
/// the handle count where it was (#729). Called before handle tracing
/// starts: with tracing on, a handle closed by another thread between the
/// listing and the look at its path would raise an exception.
#[cfg(windows)]
fn assert_winsock_errors_open_no_file() {
    let before = message_files();
    // No buffer space, reset, refused, timed out, address in use.
    for code in [WSAENOBUFS, 10054, 10061, 10060, 10048] {
        let _ = std::io::Error::from_raw_os_error(code).to_string();
    }
    let after = message_files();
    assert!(
        after.is_subset(&before),
        "message files opened by an error shown after the warm-up: {:?}",
        after.difference(&before).collect::<Vec<_>>()
    );
}

/// The message files (`.mui`) this process holds open, by path.
#[cfg(windows)]
fn message_files() -> std::collections::BTreeSet<String> {
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    open_handles()
        .into_iter()
        .filter(|(_, what)| what == "File (disk)")
        .filter_map(|(handle, _)| {
            let mut path = [0u16; 1024];
            // SAFETY: a handle of this process (a disk file: a pipe could
            // block the call) and a buffer of `path.len()` units.
            let len = unsafe {
                GetFinalPathNameByHandleW(handle as _, path.as_mut_ptr(), path.len() as u32, 0)
            } as usize;
            let path = String::from_utf16_lossy(path.get(..len)?);
            path.to_ascii_lowercase().ends_with(".mui").then_some(path)
        })
        .collect()
}

/// What a runtime opens once per process (Winsock's helpers, the shared
/// address's thread) stays; what each runtime opens goes with it. Five
/// lives of a runtime: after the first, the count stays where the first
/// left it. The soak's final check relies on this.
///
/// On Windows, Winsock makes an event or two for itself the first time
/// some paths run (see the soak's final check), and that first time can
/// fall in any life: a later life once ended one handle up
/// ([#294](https://github.com/giong-run/Giong/issues/294)). So lives 2 to 5
/// run with handle tracing, the count is checked once tracing has stopped,
/// and up to two new events whose open the trace places inside ws2_32 or
/// mswsock are allowed, as in the soak. Anything else still fails, with
/// where each new event was opened.
#[test]
fn the_descriptor_count_is_flat_over_runtime_lives() {
    load_error_messages();
    #[cfg(windows)]
    assert_winsock_errors_open_no_file();
    let before = open_fds();
    runtime_life();
    let first = settled_fds(open_fds());
    #[allow(unused_mut)]
    let mut counts = vec![before, first];
    // Taken before tracing starts: with tracing on, looking at a value
    // that is no handle raises an exception.
    #[cfg(windows)]
    let handles_first = open_handles();
    #[cfg(windows)]
    let origins = origins::watch();
    #[cfg(windows)]
    let tracing = origins.is_some();
    #[cfg(unix)]
    let tracing = false;
    // The Winsock events a traced life may leave (see below). Waiting for
    // the count to come back below them would wait out the 15 seconds of
    // `settled_fds` after each life for nothing.
    let allowed = if tracing { WINSOCK_EVENTS } else { 0 };
    for _ in 0..4 {
        runtime_life();
        counts.push(settled_fds(first + allowed));
    }
    #[cfg(windows)]
    let traced = origins.map(origins::Watcher::finish);
    #[allow(unused_mut)]
    let mut new = String::new();
    // While tracing runs, the watcher's thread and its snapshots of the
    // handle table hold handles of their own, a varying number at any one
    // moment (a CI run counted 89, 90, 89, 90 over lives that left nothing
    // behind), so each life's count is only printed then, and the check
    // is on the count once the watcher has stopped.
    #[cfg(windows)]
    let (system, last) = match traced {
        Some(origins) => {
            // Settle before the report, which opens handles of its own
            // while it looks up where each event was made. The count may
            // stay up by the new events still open, at most the allowance;
            // whether they are Winsock's is the report's to say.
            let give_up = Instant::now() + Duration::from_secs(15);
            let (last, events) = loop {
                let events: Vec<usize> = open_handles()
                    .iter()
                    .filter(|(n, what)| {
                        what.starts_with("Event") && handles_first.get(n) != Some(what)
                    })
                    .map(|(n, _)| *n)
                    .collect();
                let now = open_fds();
                let settled = first + events.len().min(WINSOCK_EVENTS);
                if now <= settled || Instant::now() > give_up {
                    break (now, events);
                }
                eprintln!("soak: {now} descriptors open, {settled} once settled; waiting");
                std::thread::sleep(Duration::from_secs(1));
            };
            let (report, winsock) = origins.report(&events);
            let system = winsock.min(WINSOCK_EVENTS);
            let since = new_handles(&handles_first);
            new = format!("; after tracing: {last}; new since the first life: {since}{report}");
            (system, last)
        }
        None => (0, 0),
    };
    #[cfg(unix)]
    let (system, last) = (0, 0);
    eprintln!(
        "descriptors: {before} before, then after each life: {:?}{new}",
        &counts[1..]
    );
    if tracing {
        assert!(
            last <= first + system,
            "descriptors grew over runtime lives: {before} before, then {:?}{new}",
            &counts[1..]
        );
    } else {
        assert!(
            counts[2..].iter().all(|&n| n <= first),
            "descriptors grew over runtime lives: {before} before, then {:?}{new}",
            &counts[1..]
        );
    }
}

/// Where each event the soak sees appear was made: Windows' handle tracing
/// records a stack for every handle opened in the process, in a ring that
/// a long soak overwrites many times over, so a watcher thread looks for
/// new events every second and keeps the stack of each one's latest open
/// while it is still in the ring. A failed final check names the stack of
/// every event left over.
#[cfg(windows)]
mod origins {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    const PROCESS_HANDLE_TRACING: u32 = 32;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    /// One PROCESS_HANDLE_TRACING_ENTRY: the handle, the CLIENT_ID (process
    /// and thread), the kind of use (1: open), and 16 return addresses.
    const ENTRY: usize = 8 + 16 + 8 + 16 * 8;
    /// The PROCESS_HANDLE_TRACING_QUERY header before the entries.
    const HEADER: usize = 16;

    #[link(name = "ntdll")]
    extern "system" {
        fn NtSetInformationProcess(process: isize, class: u32, info: *const u32, len: u32) -> i32;
        fn NtQuerySystemInformation(
            class: u32,
            info: *mut u64,
            len: u32,
            returned: *mut u32,
        ) -> i32;
        fn NtQueryInformationProcess(
            process: isize,
            class: u32,
            info: *mut u64,
            len: u32,
            returned: *mut u32,
        ) -> i32;
    }

    #[link(name = "dbghelp")]
    extern "system" {
        fn SymInitializeW(process: isize, search: *const u16, invade: i32) -> i32;
        fn SymFromAddrW(process: isize, addr: u64, displacement: *mut u64, symbol: *mut u8) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(attributes: usize, manual: i32, initial: i32, name: usize) -> isize;
        fn CloseHandle(handle: isize) -> i32;
        fn GetModuleHandleExW(flags: u32, addr: usize, module: *mut isize) -> i32;
        fn GetModuleFileNameW(module: isize, name: *mut u16, len: u32) -> u32;
    }

    /// One open as the trace has it: the thread and the return addresses.
    #[derive(Clone)]
    pub(super) struct Open {
        thread: usize,
        thread_name: String,
        seen_after: Duration,
        stack: Vec<usize>,
    }

    pub(super) struct Watcher {
        stop: Arc<AtomicBool>,
        opens: Arc<Mutex<HashMap<usize, Open>>>,
        thread: Option<JoinHandle<()>>,
    }

    /// Turns tracing on and starts watching for events not in `before`.
    /// `None` if Windows refuses the tracing (the check then goes without).
    pub(super) fn watch() -> Option<Watcher> {
        // With tracing on, a use of a value that is no handle raises
        // STATUS_INVALID_HANDLE, so the watcher never touches handles: it
        // finds events in the system's handle list, by the type number an
        // event of its own has there.
        let event_type = event_type()?;
        let before: HashSet<usize> = own_handles(event_type).into_iter().collect();
        // PROCESS_HANDLE_TRACING_ENABLE_EX: no flags, the largest ring.
        let enable = [0u32, 0x2_0000];
        // SAFETY: this process's pseudo handle and a struct of the size given.
        let status =
            unsafe { NtSetInformationProcess(-1, PROCESS_HANDLE_TRACING, enable.as_ptr(), 8) };
        if status < 0 {
            eprintln!(
                "soak: handle tracing refused ({status:#x}); events left over are not traced"
            );
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let opens = Arc::new(Mutex::new(HashMap::new()));
        let thread = {
            let (stop, opens) = (stop.clone(), opens.clone());
            std::thread::Builder::new()
                .name("soak-origins".into())
                .spawn(move || {
                    let start = Instant::now();
                    let mut buf = vec![0u64; 1 << 19];
                    while !stop.load(Ordering::Relaxed) {
                        for handle in own_handles(event_type) {
                            if before.contains(&handle) {
                                continue;
                            }
                            if let Some(open) = latest_open(handle, &mut buf, start) {
                                opens.lock().unwrap().insert(handle, open);
                            }
                        }
                        std::thread::sleep(Duration::from_secs(1));
                    }
                })
                .unwrap()
        };
        Some(Watcher {
            stop,
            opens,
            thread: Some(thread),
        })
    }

    /// The process's handles in the system's handle list
    /// (SystemExtendedHandleInformation), with each one's type number.
    fn own_handle_types() -> Vec<(usize, u16)> {
        const ENTRY: usize = 40;
        let pid = std::process::id() as usize;
        let mut buf = vec![0u64; 1 << 18];
        loop {
            let mut returned = 0u32;
            // SAFETY: a buffer of the length given, which the call fills
            // with a count and SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX entries.
            let status = unsafe {
                NtQuerySystemInformation(
                    64,
                    buf.as_mut_ptr(),
                    (buf.len() * 8) as u32,
                    &mut returned,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH && buf.len() < 1 << 26 {
                let len = buf.len() * 2;
                buf.resize(len, 0);
                continue;
            }
            if status < 0 {
                return Vec::new();
            }
            // SAFETY: the buffer's own bytes.
            let bytes: &[u8] =
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), buf.len() * 8) };
            let word = |at: usize| usize::from_ne_bytes(bytes[at..at + 8].try_into().unwrap());
            let count = word(0).min((bytes.len() - 16) / ENTRY);
            return (0..count)
                .map(|i| 16 + i * ENTRY)
                .filter(|&at| word(at + 8) == pid)
                .map(|at| {
                    (
                        word(at + 16),
                        u16::from_ne_bytes([bytes[at + 30], bytes[at + 31]]),
                    )
                })
                .collect();
        }
    }

    /// The process's handles of type number `kind`.
    fn own_handles(kind: u16) -> Vec<usize> {
        own_handle_types()
            .into_iter()
            .filter(|&(_, t)| t == kind)
            .map(|(h, _)| h)
            .collect()
    }

    /// The type number of events, from one made for the purpose.
    fn event_type() -> Option<u16> {
        // SAFETY: makes an unnamed event and closes it once looked up.
        let event = unsafe { CreateEventW(0, 1, 0, 0) };
        let kind = own_handle_types()
            .into_iter()
            .find(|&(h, _)| h == event as usize)
            .map(|(_, t)| t);
        // SAFETY: the event made above.
        unsafe { CloseHandle(event) };
        if kind.is_none() {
            eprintln!(
                "soak: the system's handle list is not readable; events left over are not traced"
            );
        }
        kind
    }

    /// The latest open of `handle` still in the trace, or `None` if the ring
    /// no longer holds one.
    fn latest_open(handle: usize, buf: &mut Vec<u64>, start: Instant) -> Option<Open> {
        loop {
            buf[0] = handle as u64;
            buf[1] = 0;
            let mut returned = 0u32;
            // SAFETY: a PROCESS_HANDLE_TRACING_QUERY naming the handle, in a
            // buffer of the length given, which the call fills with entries.
            let status = unsafe {
                NtQueryInformationProcess(
                    -1,
                    PROCESS_HANDLE_TRACING,
                    buf.as_mut_ptr(),
                    (buf.len() * 8) as u32,
                    &mut returned,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH && buf.len() < 1 << 23 {
                let len = buf.len() * 2;
                buf.resize(len, 0);
                continue;
            }
            if status < 0 {
                return None;
            }
            let total = buf[1] as u32 as usize;
            let bytes: &[u8] =
                // SAFETY: the buffer's own bytes.
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), buf.len() * 8) };
            let word = |at: usize| usize::from_ne_bytes(bytes[at..at + 8].try_into().unwrap());
            // The newest entry comes first.
            return (0..total.min((bytes.len() - HEADER) / ENTRY))
                .map(|i| HEADER + i * ENTRY)
                .find(|&at| word(at) == handle && word(at + 24) as u32 == 1)
                .map(|at| {
                    let thread = word(at + 16);
                    Open {
                        thread,
                        thread_name: thread_name(thread),
                        seen_after: start.elapsed(),
                        stack: (0..16)
                            .map(|k| word(at + 32 + k * 8))
                            .filter(|&a| a != 0)
                            .collect(),
                    }
                });
        }
    }

    fn thread_name(id: usize) -> String {
        super::live_threads()
            .into_iter()
            .find_map(|t| {
                let (tid, name) = t.split_once(' ')?;
                (tid.parse::<usize>().ok()? == id).then(|| name.to_string())
            })
            .unwrap_or_else(|| "gone".into())
    }

    /// What the watcher saw, once it stopped.
    pub(super) struct Traced(HashMap<usize, Open>);

    impl Watcher {
        /// Stops watching, and turns tracing off: the handles can then be
        /// looked at one by one again.
        pub(super) fn finish(mut self) -> Traced {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
            // SAFETY: no struct: turns this process's tracing off.
            let status =
                unsafe { NtSetInformationProcess(-1, PROCESS_HANDLE_TRACING, std::ptr::null(), 0) };
            assert!(
                status >= 0,
                "handle tracing could not be turned off: {status:#x}"
            );
            Traced(std::mem::take(&mut *self.opens.lock().unwrap()))
        }
    }

    impl Traced {
        /// Where each of `handles` was opened.
        /// Where each of `handles` was opened, and how many of them Winsock
        /// made for itself.
        pub(super) fn report(&self, handles: &[usize]) -> (String, usize) {
            let opens = &self.0;
            let mut winsock = 0;
            // How many events the watcher traced, to tell a trace that works
            // from one that saw nothing.
            let mut out = format!("; {} new events traced", opens.len());
            // SAFETY: loads the symbols of this process's modules, once.
            unsafe { SymInitializeW(-1, std::ptr::null(), 1) };
            for handle in handles {
                match opens.get(handle) {
                    None => out += &format!("\n  {handle:#x}: no open seen in the trace"),
                    Some(open) => {
                        let by_winsock = made_by_winsock(&open.stack);
                        winsock += usize::from(by_winsock);
                        out += &format!(
                            "\n  {handle:#x}: opened on thread {} ({}), seen {:?} into the soak{}:",
                            open.thread,
                            open.thread_name,
                            open.seen_after,
                            if by_winsock { ", by Winsock" } else { "" }
                        );
                        for &addr in &open.stack {
                            out += &format!("\n    {}", symbol(addr));
                        }
                    }
                }
            }
            (out, winsock)
        }
    }

    /// Whether the code that asked for the handle is Winsock's: the first
    /// caller outside the kernel and the layers every open goes through
    /// (ntdll, kernelbase, kernel32) is ws2_32 or mswsock.
    fn made_by_winsock(stack: &[usize]) -> bool {
        stack
            .iter()
            .filter(|&&addr| addr < 0xffff_8000_0000_0000)
            .map(|&addr| module_of(addr).to_ascii_lowercase())
            .find(|m| !matches!(m.as_str(), "ntdll.dll" | "kernelbase.dll" | "kernel32.dll"))
            .is_some_and(|m| m == "ws2_32.dll" || m == "mswsock.dll")
    }

    /// The file name of the module `addr` is in (`?` if none).
    fn module_of(addr: usize) -> String {
        let mut module = 0isize;
        let mut name = [0u16; 260];
        // SAFETY: GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS (4) with
        // UNCHANGED_REFCOUNT (2) only looks the module up; the name goes
        // into a local of the length given.
        unsafe {
            if GetModuleHandleExW(6, addr, &mut module) == 0 {
                return "?".into();
            }
            let n = GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) as usize;
            let path = String::from_utf16_lossy(&name[..n]);
            path.rsplit('\\').next().unwrap_or("").to_string()
        }
    }

    /// `module!symbol+offset` for a return address, as far as known.
    fn symbol(addr: usize) -> String {
        let module_name = module_of(addr);
        let mut module = 0isize;
        // SAFETY: as in `module_of`: only looks the module up.
        unsafe { GetModuleHandleExW(6, addr, &mut module) };
        // SYMBOL_INFOW: 88 bytes of fields, then the name (MaxNameLen chars).
        let mut info = vec![0u64; (88 + 2 * 512) / 8 + 1];
        let mut displacement = 0u64;
        // SAFETY: SizeOfStruct (88) and MaxNameLen (512) set, room for both.
        let symbol = unsafe {
            let raw = info.as_mut_ptr().cast::<u8>();
            *(raw as *mut u32) = 88;
            *(raw.add(80) as *mut u32) = 512;
            if SymFromAddrW(-1, addr as u64, &mut displacement, raw) != 0 {
                let len = *(raw.add(76) as *const u32) as usize;
                let chars = std::slice::from_raw_parts(raw.add(84) as *const u16, len);
                format!("{}+{displacement:#x}", String::from_utf16_lossy(chars))
            } else {
                format!("{:#x}", addr - module as usize)
            }
        };
        format!("{module_name}!{symbol}")
    }
}
