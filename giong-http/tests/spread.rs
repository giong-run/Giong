//! `Server::spread_connections`: a worker with more to do than the others
//! closes connections, so that their clients open new ones, which other
//! workers may accept. A real server with two or three workers on a real
//! port, driven by blocking clients that speak raw HTTP/1.1 and HTTP/2.
#![cfg(target_os = "linux")]

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::DriverKind;
use giong_http::{Handler, Request, Response, Server};

use pauses::Pauses;

#[path = "support/pauses.rs"]
mod pauses;

/// Far longer than anything waited for here takes: only a server that never
/// does it reaches this.
const NEVER: Duration = Duration::from_secs(60);

/// The drivers to test: epoll always, io_uring where it works. Where CI
/// says it must work (`GIONG_TEST_EXPECT_DRIVER=io_uring`), not working
/// fails.
fn drivers() -> Vec<DriverKind> {
    let mut kinds = vec![DriverKind::Epoll];
    let ring = giong::Builder::new().driver(DriverKind::IoUring);
    match ring.block_on(async {}) {
        Ok(()) => kinds.push(DriverKind::IoUring),
        Err(e) => assert_ne!(
            std::env::var("GIONG_TEST_EXPECT_DRIVER").as_deref(),
            Ok("io_uring"),
            "io_uring must work here, but: {e}"
        ),
    }
    kinds
}

fn compute(long: Duration) {
    let from = Instant::now();
    while from.elapsed() < long {
        std::hint::spin_loop();
    }
}

/// `/wait/<ms>` answers after a timer, `/spin/<ms>` after keeping its
/// worker busy, a request with a body once it has read that as it arrived,
/// anything else at once; each with the worker that answers.
#[derive(Clone)]
struct App;

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        let ms = |ms: &str| Duration::from_millis(ms.parse().unwrap());
        if let Some(body) = req.body_stream() {
            body.read_to_end(100).await.unwrap();
        } else if let Some(long) = req.path().strip_prefix("/wait/") {
            giong::time::sleep(ms(long)).await;
        } else if let Some(long) = req.path().strip_prefix("/spin/") {
            compute(ms(long));
        }
        Response::text(format!("{}", giong::worker_id()))
    }

    fn stream_body(&self, _: &Request) -> Option<u64> {
        Some(100)
    }
}

/// What a worker says of its part in spreading connections.
#[derive(Clone, Copy, Debug, Default)]
struct Part {
    waiting: u64,
    ready: u64,
    full: bool,
    closed: u64,
}

struct TestServer {
    addr: SocketAddr,
    handle: giong::Handle,
    workers: usize,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    /// A server with two workers that spread their connections.
    fn spreading(kind: DriverKind) -> Self {
        Self::start(kind, 2, Server::new().spread_connections(true))
    }

    /// A server with `workers` workers, each serving the same port.
    fn start(kind: DriverKind, workers: usize, server: Server) -> Self {
        Self::start_with(kind, workers, server, Duration::ZERO)
    }

    /// The same; a shutdown waits up to `grace` for the connections.
    fn start_with(kind: DriverKind, workers: usize, server: Server, grace: Duration) -> Self {
        // Held until every worker has bound it (see tests/rescue.rs).
        use socket2::{Domain, Socket, Type};
        let port = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        port.set_reuse_address(true).unwrap();
        port.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .unwrap();
        let addr = port.local_addr().unwrap().as_socket().unwrap();
        let rt = giong::Builder::new()
            .driver(kind)
            .workers(workers)
            .shutdown_grace(grace)
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server) = (tx.clone(), server.clone());
                async move {
                    let listener = TcpListener::bind(addr).unwrap();
                    tx.send(()).unwrap();
                    server.serve(listener, App).await;
                }
            })
            .unwrap();
        });
        for _ in 0..workers {
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        Self {
            addr,
            handle,
            workers,
            thread: Some(thread),
        }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
    }

    /// `n` connections made by `open`, which tells the worker of each, all
    /// of them on `worker`.
    fn on_worker<C>(&self, worker: usize, n: usize, open: impl Fn(&Self) -> (C, usize)) -> Vec<C> {
        let mut kept = Vec::new();
        for _ in 0..100 * n {
            let (client, at) = open(self);
            if at == worker {
                kept.push(client);
                if kept.len() == n {
                    return kept;
                }
            }
        }
        panic!("worker {worker} accepted fewer than {n} of {}", 100 * n);
    }

    /// Gives `worker` more to compute than it has time for, for `long`.
    fn compute_on(&self, worker: usize, long: Duration) {
        let until = Instant::now() + long;
        for _ in 0..30 {
            drop(self.handle.spawn_on(worker, move || async move {
                while Instant::now() < until {
                    compute(Duration::from_micros(500));
                    giong::yield_now().await;
                }
            }));
        }
    }

    /// What `ask` returns on each worker.
    fn of_workers<T: Send + 'static>(
        &self,
        ask: impl Fn() -> T + Clone + Send + 'static,
    ) -> Vec<T> {
        let asked: Vec<_> = (0..self.workers)
            .map(|worker| {
                let (tx, rx) = mpsc::channel();
                let ask = ask.clone();
                drop(self.handle.spawn_on(worker, move || async move {
                    let _ = tx.send(ask());
                }));
                rx
            })
            .collect();
        asked
            .into_iter()
            .map(|rx| rx.recv_timeout(Duration::from_secs(20)).unwrap())
            .collect()
    }

    /// What each worker says of its part (`giong-http connection
    /// spreading`), `None` without one.
    fn parts(&self) -> Vec<Option<Part>> {
        self.of_workers(|| {
            let sources = giong::observe::snapshot().sources;
            let part = sources
                .iter()
                .find(|s| s.kind == "giong-http connection spreading")?;
            let stat = |name| part.stats.iter().find(|(n, _)| *n == name).unwrap().1;
            Some(Part {
                waiting: stat("waiting"),
                ready: stat("ready"),
                full: stat("full") == 1,
                closed: stat("connections_closed"),
            })
        })
    }

    fn closed(&self) -> usize {
        let closed: u64 = self.parts().iter().flatten().map(|p| p.closed).sum();
        closed as usize
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        let ended = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            ended.unwrap();
        }
    }
}

/// Sends one HTTP/1.1 request, and reads its answer.
fn ask(stream: &mut TcpStream, path: &str) -> (usize, bool) {
    send(stream, path);
    read_answer(stream)
}

fn send(stream: &mut TcpStream, path: &str) {
    write!(stream, "GET {path} HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
}

/// The worker that answered, and whether the answer says that the
/// connection closes.
fn read_answer(stream: &mut TcpStream) -> (usize, bool) {
    let mut got = Vec::new();
    let mut byte = [0; 1];
    while !got.ends_with(b"\r\n\r\n") {
        // (`read_exact`, unlike `read`, goes on after a signal.)
        if let Err(e) = stream.read_exact(&mut byte) {
            panic!("{e} in an answer: {}", String::from_utf8_lossy(&got));
        }
        got.push(byte[0]);
    }
    let head = String::from_utf8(got).unwrap().to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    assert!(head.contains("content-length: 1\r\n"), "{head}");
    stream.read_exact(&mut byte).unwrap();
    (
        usize::from(byte[0] - b'0'),
        head.contains("connection: close\r\n"),
    )
}

/// Nothing follows an answer that says the connection closes.
fn expect_end(mut stream: TcpStream) {
    assert_eq!(stream.read_to_end(&mut Vec::new()).unwrap(), 0);
}

fn open(server: &TestServer) -> (TcpStream, usize) {
    let mut stream = server.connect();
    let (worker, closes) = ask(&mut stream, "/");
    assert!(!closes);
    (stream, worker)
}

/// How many connections ended up on each worker, and how many times one was
/// closed.
type Result = ([usize; 3], usize);

/// Every connection asks for `path` again and again for `long`, and is
/// opened again when the server closes it.
fn drive(server: &TestServer, clients: Vec<TcpStream>, path: &str, long: Duration) -> Result {
    drive_while(server, clients, path, |from, _| from.elapsed() < long)
}

/// The same until `enough` connections are on worker 1.
fn drive_until(server: &TestServer, clients: Vec<TcpStream>, path: &str, enough: usize) -> Result {
    drive_while(server, clients, path, |from, on_1| {
        on_1 < enough && from.elapsed() < NEVER
    })
}

fn drive_while(
    server: &TestServer,
    clients: Vec<TcpStream>,
    path: &str,
    goes_on: impl Fn(Instant, usize) -> bool,
) -> Result {
    let stop = AtomicBool::new(false);
    // The connections that worker 1 answered last.
    let on_1 = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let clients: Vec<_> = clients
            .into_iter()
            .map(|mut stream| {
                let (stop, on_1) = (&stop, &on_1);
                scope.spawn(move || {
                    let mut closed = 0;
                    let mut was_on_1 = false;
                    loop {
                        let (worker, closes) = ask(&mut stream, path);
                        closed += usize::from(closes);
                        match (was_on_1, worker == 1) {
                            (false, true) => drop(on_1.fetch_add(1, SeqCst)),
                            (true, false) => drop(on_1.fetch_sub(1, SeqCst)),
                            _ => {}
                        }
                        was_on_1 = worker == 1;
                        if stop.load(SeqCst) {
                            return (worker, closed);
                        }
                        if closes {
                            expect_end(stream);
                            stream = server.connect();
                        }
                    }
                })
            })
            .collect();
        let from = Instant::now();
        while goes_on(from, on_1.load(SeqCst)) {
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, SeqCst);
        let mut at = [0; 3];
        let mut closed = 0;
        for client in clients {
            let (worker, times) = client.join().unwrap();
            at[worker] += 1;
            closed += times;
        }
        (at, closed)
    })
}

/// All the load is on one worker, in handlers that wait: some of its
/// connections go to the other one.
#[test]
fn a_worker_whose_handlers_wait_gives_connections_away() {
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let clients = server.on_worker(0, 40, open);
        let (at, closed) = drive_until(&server, clients, "/wait/20", 10);
        assert!(at[1] >= 8, "{kind:?}: {at:?} after {closed} closed");
        assert_eq!(server.closed(), closed, "{kind:?}");
        // No handler is counted that has ended.
        let parts = server.parts();
        assert!(parts.iter().all(|p| p.unwrap().waiting == 0), "{parts:?}");
    }
}

/// The same with handlers that keep the worker busy: what waits is then in
/// its queue, not in handlers. With 30 ms each, one turn of the worker takes
/// more than a second.
#[test]
fn a_worker_that_is_busy_gives_connections_away() {
    for kind in drivers() {
        for (path, enough) in [("/spin/2", 10), ("/spin/30", 4)] {
            let server = TestServer::spreading(kind);
            let clients = server.on_worker(0, 40, open);
            // What the other worker had to do before no longer counts.
            let other = server.on_worker(1, 2, open);
            let before = Duration::from_millis(300);
            server.compute_on(1, before);
            drive(&server, other, "/", before);
            let (at, closed) = drive_until(&server, clients, path, enough);
            assert!(
                at[1] + 2 >= enough,
                "{kind:?}, {path}: {at:?} after {closed} closed"
            );
        }
    }
}

/// Off, which is the default: every connection stays where it is.
#[test]
fn connections_stay_unless_asked_for() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, Server::new());
        let clients = server.on_worker(0, 40, open);
        let result = drive(&server, clients, "/wait/20", Duration::from_secs(1));
        assert_eq!(result, ([40, 0, 0], 0), "{kind:?}");
        assert!(server.parts().iter().all(Option::is_none));
    }
}

/// Drives `clients` for `long` and asserts that all stay where they are,
/// unless the machine kept the workers from running for half a window: then
/// what they saw of each other was a moment, not an average.
fn expect_all_stay(
    pauses: &Pauses,
    server: &TestServer,
    clients: Vec<TcpStream>,
    long: Duration,
    at: [usize; 3],
) {
    // SAFETY: gettid has no preconditions.
    for thread in server.of_workers(|| unsafe { libc::gettid() }) {
        pauses.include(thread);
    }
    let from = Instant::now();
    let result = drive(server, clients, "/wait/20", long);
    if result != (at, 0) {
        // (The witness looks every 20 ms.)
        std::thread::sleep(Duration::from_millis(40));
        let late = pauses.longest_since(from);
        assert!(
            late >= Duration::from_millis(50),
            "{result:?} instead of {at:?}, the machine was late for {late:?}"
        );
    }
}

/// Workers with the same load, and one with a few requests more than the
/// other, keep their connections.
#[test]
fn an_even_load_moves_nothing() {
    let pauses = Pauses::watch(Duration::from_millis(5));
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let mut clients = server.on_worker(0, 20, open);
        clients.extend(server.on_worker(1, 16, open));
        let long = Duration::from_secs(2);
        expect_all_stay(&pauses, &server, clients, long, [20, 16, 0]);
        // (A new server: the first may still close connections.)
        let server = TestServer::spreading(kind);
        let few = server.on_worker(0, 4, open);
        expect_all_stay(&pauses, &server, few, long / 2, [4, 0, 0]);
    }
}

/// Whether worker 0 has been a full one for half a second.
struct LongFull<'a> {
    server: &'a TestServer,
    from: Instant,
    /// When it was asked last, and when it first was full.
    asked: Cell<Instant>,
    since: Cell<Option<Instant>>,
}

impl<'a> LongFull<'a> {
    fn new(server: &'a TestServer) -> Self {
        Self {
            server,
            from: Instant::now(),
            asked: Cell::new(Instant::now()),
            since: Cell::new(None),
        }
    }

    /// Also true once it took so long that it never will be.
    fn seen(&self) -> bool {
        if let Some(since) = self.since.get() {
            return since.elapsed() >= Duration::from_millis(500);
        }
        // Not all the time: that would keep the workers busy.
        if self.asked.get().elapsed() >= Duration::from_millis(10) {
            self.asked.set(Instant::now());
            if self.server.parts()[0].unwrap().full {
                self.since.set(Some(Instant::now()));
            }
        }
        self.from.elapsed() > NEVER
    }
}

/// Requests that wait long make their worker full, but closing the
/// connections of others would not help it: those stay, over HTTP/1.1 and
/// HTTP/2.
///
/// The others are four, fewer than make a worker full by the tasks that are
/// ready to run on it (more than four): however little the machine lets it
/// run, only the long requests can.
#[test]
fn long_polls_do_not_drive_short_requests_away() {
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let mut polls = server.on_worker(0, 20, open);
        for poll in &mut polls {
            send(poll, "/wait/90000");
        }
        let clients = server.on_worker(0, 4, open);
        let long = LongFull::new(&server);
        let result = drive_while(&server, clients, "/", |_, _| !long.seen());
        assert!(long.since.get().is_some(), "{kind:?}: never full");
        assert_eq!(result, ([4, 0, 0], 0), "{kind:?}");

        let client = server.on_worker(0, 1, Http2::open).remove(0);
        let long = LongFull::new(&server);
        let result = client.drive(&server, "/", 4, |_| !long.seen());
        assert!(long.since.get().is_some(), "{kind:?}: never full");
        assert_eq!(result, (0, 0), "{kind:?}, HTTP/2");
    }
}

/// The other worker has no requests, and no time either: it computes all
/// the time, since a moment ago. Until then it answered one client, and what
/// it says of itself since its last answer is that it has next to nothing to
/// do.
#[test]
fn nothing_goes_to_a_worker_without_time() {
    for kind in drivers() {
        for path in ["/wait/20", "/spin/1"] {
            let server = TestServer::spreading(kind);
            let clients = server.on_worker(1, 40, open);
            let mut other = server.on_worker(0, 1, open).remove(0);
            let sent = Instant::now();
            // (Its first average is there after a tenth of a second.)
            while server.parts()[0].unwrap().ready == 0 {
                assert!(sent.elapsed() < NEVER, "{kind:?}: no average");
                assert_eq!(ask(&mut other, "/"), (0, false));
            }
            server.compute_on(0, NEVER);
            while server.handle.pulse(0).runnable < 30 {
                assert!(sent.elapsed() < NEVER, "{kind:?}: does not compute");
                std::thread::sleep(Duration::from_millis(1));
            }
            let result = drive(&server, clients, path, Duration::from_secs(2));
            assert_eq!(result, ([0, 40, 0], 0), "{kind:?}, {path}");
        }
    }
}

/// One of three workers takes no connections: it is held up in a task, or
/// has as many as it may. It would still get a third of the new ones, which
/// then wait. So nothing is closed, although the other worker has time.
#[test]
fn nothing_is_closed_while_a_worker_takes_no_connections() {
    let on = || Server::new().spread_connections(true);
    for kind in drivers() {
        let server = TestServer::start(kind, 3, on());
        let clients = server.on_worker(0, 40, open);
        let mut held_up = server.on_worker(2, 1, open).remove(0);
        send(&mut held_up, "/spin/2500");
        // (No other task there computes for 5 ms.)
        let sent = Instant::now();
        let mut seen = server.handle.pulse(2);
        loop {
            std::thread::sleep(Duration::from_millis(5));
            let now = server.handle.pulse(2);
            if now.polling.is_some() && now.polls == seen.polls {
                break;
            }
            assert!(sent.elapsed() < NEVER, "{kind:?}: not held up");
            seen = now;
        }
        let result = drive(&server, clients, "/wait/20", Duration::from_secs(1));
        assert_eq!(result, ([40, 0, 0], 0), "{kind:?}, held up");

        let server = TestServer::start(kind, 3, on().max_connections(40));
        let clients = server.on_worker(0, 30, open);
        let full = server.on_worker(2, 40, open);
        let result = drive(&server, clients, "/wait/20", Duration::from_secs(1));
        assert_eq!(result, ([30, 0, 0], 0), "{kind:?}, at its limit");
        drop(full);
    }
}

/// A request whose body is read as it arrives counts as one that waits.
#[test]
fn an_upload_counts_as_a_request_that_waits() {
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let mut client = server.on_worker(0, 1, open).remove(0);
        let waiting = || server.parts()[0].unwrap().waiting;
        let head = "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n\r\n";
        write!(client, "{head}a").unwrap();
        let sent = Instant::now();
        while waiting() != 1 {
            assert!(sent.elapsed() < NEVER, "{kind:?}: not counted");
        }
        write!(client, "b").unwrap();
        assert_eq!(read_answer(&mut client), (0, false), "{kind:?}");
        assert_eq!(waiting(), 0, "{kind:?}");
    }
}

/// Requests sent without waiting for the answers before them: those that
/// came together are all answered before the connection closes.
#[test]
fn requests_that_came_together_are_answered_before_the_close() {
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let clients = server.on_worker(0, 40, open);
        let until = Instant::now() + NEVER;
        let closed = &AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for mut stream in clients {
                let server = &server;
                scope.spawn(move || {
                    let one = "GET /wait/20 HTTP/1.1\r\nHost: t\r\n\r\n";
                    while closed.load(SeqCst) < 8 && Instant::now() < until {
                        stream.write_all(one.repeat(5).as_bytes()).unwrap();
                        for i in 1..=5 {
                            if !read_answer(&mut stream).1 {
                                continue;
                            }
                            // (io_uring puts what comes into buffers it was
                            // given: the five can be split over two.)
                            assert!(i == 5 || kind == DriverKind::IoUring, "{i} of 5");
                            expect_end(stream);
                            stream = server.connect();
                            closed.fetch_add(1, SeqCst);
                            break;
                        }
                    }
                });
            }
        });
        assert!(closed.load(SeqCst) >= 8, "{kind:?}");
    }
}

/// A request that a client sends behind the one being answered may go
/// unanswered, but does not cost it the answer: the connection ends after
/// that, without a reset.
#[test]
fn a_request_sent_behind_does_not_reset_the_connection() {
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let clients = server.on_worker(0, 40, open);
        let until = Instant::now() + NEVER;
        let closed = &AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for mut stream in clients {
                let server = &server;
                scope.spawn(move || {
                    let mut open = 0;
                    while closed.load(SeqCst) < 8 && Instant::now() < until {
                        while open < 2 {
                            send(&mut stream, "/wait/20");
                            std::thread::sleep(Duration::from_millis(5));
                            open += 1;
                        }
                        open -= 1;
                        if read_answer(&mut stream).1 {
                            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
                            // (A reset comes right behind the end, if at all.)
                            std::thread::sleep(Duration::from_millis(20));
                            assert!(stream.take_error().unwrap().is_none());
                            stream = server.connect();
                            closed.fetch_add(1, SeqCst);
                            open = 0;
                        }
                    }
                });
            }
        });
        assert!(closed.load(SeqCst) >= 8, "{kind:?}");
    }
}

/// A connection that closes because the server shuts down does not wait for
/// its client's end, with this option as without it.
#[test]
fn a_shutdown_takes_no_longer() {
    for kind in drivers() {
        // (Again if the machine was slow.)
        let quick = (0..5).any(|_| {
            let spreading = Server::new().spread_connections(true);
            let server = TestServer::start_with(kind, 2, spreading, NEVER);
            let mut clients = server.on_worker(0, 4, open);
            for client in &mut clients {
                send(client, "/wait/100");
            }
            let sent = Instant::now();
            while server.parts()[0].unwrap().waiting < 4 {
                if sent.elapsed() > Duration::from_secs(1) {
                    return false;
                }
            }
            let from = Instant::now();
            drop(server);
            let long = from.elapsed();
            for client in &mut clients {
                assert!(read_answer(client).1);
            }
            long < Duration::from_millis(900)
        });
        assert!(quick, "{kind:?}");
    }
}

/// The largest stream id there is: a `GOAWAY` with it refuses no request.
const EVERY_STREAM: u32 = (1 << 31) - 1;

/// A blocking HTTP/2 client: requests without a body, answers of one byte.
struct Http2 {
    stream: TcpStream,
    /// `:method GET`, or `HEAD`, as sent (RFC 7541).
    method: &'static [u8],
    /// The id of the stream opened last.
    last: u32,
    /// Requests not answered yet.
    open: usize,
    /// Keeps the connection for a while after it was asked to leave.
    stays: bool,
}

const GET: &[u8] = b"\x82";
const HEAD: &[u8] = b"\x02\x04HEAD";

/// What an HTTP/2 connection received.
#[derive(Debug)]
enum Got {
    /// The worker that answered a request, if it was a `GET`.
    Answer(Option<usize>),
    /// The last stream id of a `GOAWAY` without an error.
    GoAway(u32),
    /// The answer to a PING.
    Pong,
    Closed,
}

impl Http2 {
    fn connect(server: &TestServer, method: &'static [u8]) -> Self {
        let mut stream = server.connect();
        stream
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .unwrap();
        let mut client = Self {
            stream,
            method,
            last: 0,
            open: 0,
            stays: false,
        };
        // All the room there can be for answers on the connection: the 65,535
        // bytes it has at first are 65,535 answers.
        let room = (1u32 << 31) - 1 - 65_535;
        client.frame(8, 0, 0, &room.to_be_bytes());
        client
    }

    fn frame(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut frame = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        frame.extend([kind, flags]);
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        self.stream.write_all(&frame).unwrap();
    }

    /// Opens a stream with a request for `path`; its id.
    fn send(&mut self, path: &str) -> u32 {
        self.last = if self.last == 0 { 1 } else { self.last + 2 };
        let mut block = self.method.to_vec();
        // `:scheme http`, `:authority t`, `:path`.
        block.extend([0x86, 0x01, 1, b't', 0x04, path.len() as u8]);
        block.extend(path.bytes());
        // END_STREAM | END_HEADERS
        self.frame(1, 5, self.last, &block);
        self.open += 1;
        self.last
    }

    /// The next thing received that a client acts on.
    fn next(&mut self) -> Got {
        loop {
            let mut head = [0; 9];
            if self.stream.read_exact(&mut head).is_err() {
                return Got::Closed;
            }
            let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
            let mut payload = vec![0; len];
            self.stream.read_exact(&mut payload).unwrap();
            let number = |at: usize| u32::from_be_bytes(payload[at..at + 4].try_into().unwrap());
            match (head[3], head[4]) {
                (0, _) if len == 1 => {
                    self.open -= 1;
                    return Got::Answer(Some(usize::from(payload[0] - b'0')));
                }
                // HEADERS with END_STREAM.
                (1, flags) if flags & 1 != 0 => {
                    self.open -= 1;
                    return Got::Answer(None);
                }
                (3, _) => panic!("a stream was reset: {}", number(0)),
                (4, 0) => self.frame(4, 1, 0, b""),
                (6, 1) => return Got::Pong,
                (7, _) => {
                    assert_eq!(number(4), 0, "GOAWAY with an error");
                    let last = number(0);
                    // Told only after the end of the last answer, a client
                    // may have sent the next request here meanwhile.
                    assert!(last != EVERY_STREAM || self.open > 0, "asked too late");
                    return Got::GoAway(last);
                }
                _ => {}
            }
        }
    }

    fn open(server: &TestServer) -> (Self, usize) {
        let mut client = Self::connect(server, GET);
        client.send("/");
        match client.next() {
            Got::Answer(Some(worker)) => (client, worker),
            got => panic!("{got:?} instead of an answer"),
        }
    }

    /// Ends as a client does that was sent the `GOAWAY` which refuses
    /// nothing: every request on its way is answered, and so is one that it
    /// sends a while later if it `stays`.
    fn leave(mut self) {
        while self.open > 0 {
            let got = self.next();
            assert!(matches!(got, Got::Answer(_)), "{got:?}");
        }
        if !self.stays {
            return;
        }
        std::thread::sleep(Duration::from_millis(1500));
        let last = self.send("/wait/20");
        let got = self.next();
        assert!(matches!(got, Got::Answer(_)), "{got:?}");
        // Then the server closes the connection.
        assert!(matches!(self.next(), Got::GoAway(id) if id == last));
        assert!(matches!(self.next(), Got::Closed));
    }

    /// Reads all that the server has for this client: how many times it was
    /// asked to leave.
    fn finish(mut self) -> usize {
        let mut asked = 0;
        let mut sent = false;
        loop {
            // With no request open, no answer can bring one more.
            if self.open == 0 && !sent {
                self.frame(6, 0, 0, b"finished");
                sent = true;
            }
            match self.next() {
                Got::Answer(_) => {}
                Got::GoAway(EVERY_STREAM) => asked += 1,
                Got::Pong => return asked,
                got => panic!("{got:?}"),
            }
        }
    }

    /// Keeps `streams` requests for `path` open for as long as `goes_on`,
    /// which is told how many times the client was asked to leave; each time
    /// it goes on on a new connection. The worker that answered last, and how
    /// many times it was asked.
    fn drive(
        mut self,
        server: &TestServer,
        path: &str,
        streams: usize,
        goes_on: impl Fn(usize) -> bool,
    ) -> (usize, usize) {
        let mut asked = 0;
        let mut at = 0;
        let mut left = Vec::new();
        loop {
            while self.open < streams {
                self.send(path);
            }
            match self.next() {
                Got::Answer(worker) => at = worker.unwrap_or(at),
                Got::GoAway(id) => {
                    assert_eq!(id, EVERY_STREAM);
                    let next = Self::connect(server, self.method);
                    let last = std::mem::replace(&mut self, next);
                    left.push(std::thread::spawn(move || last.leave()));
                    asked += 1;
                    continue;
                }
                got => panic!("{got:?}"),
            }
            if !goes_on(asked) {
                // (First: meanwhile it would be idle for too long.)
                asked += self.finish();
                for last in left {
                    last.join().unwrap();
                }
                return (at, asked);
            }
        }
    }
}

/// Over HTTP/2 the client is asked to open another connection, before it
/// has the end of the answer after which it is, and no request is lost for
/// it: neither those that are open nor one sent later. A connection that
/// the client keeps ends like any other that is idle: closed earlier, it
/// could cost a client on a slow link the end of its answer.
#[test]
fn an_http2_client_is_asked_to_leave_and_loses_nothing() {
    for kind in drivers() {
        let cases = [
            (GET, "/wait/20", 10, 6),
            (HEAD, "/wait/20", 1, 30),
            (GET, "/spin/2", 1, 20),
        ];
        for (method, path, streams, connections) in cases {
            let server = Server::new()
                .spread_connections(true)
                .idle_timeout(Duration::from_secs(3));
            let server = TestServer::start(kind, 2, server);
            let clients = server.on_worker(0, connections, |server| {
                let (mut client, worker) = Http2::open(server);
                client.method = method;
                client.stays = streams > 1;
                (client, worker)
            });
            // Two seconds, and until one was asked.
            let (from, any) = (Instant::now(), AtomicBool::new(false));
            let goes_on = |asked: usize| {
                any.fetch_or(asked != 0, SeqCst);
                let long = from.elapsed();
                long < Duration::from_secs(2) || !any.load(SeqCst) && long < NEVER
            };
            let asked: usize = std::thread::scope(|scope| {
                let (server, goes_on) = (&server, &goes_on);
                let clients: Vec<_> = clients
                    .into_iter()
                    .map(|c| scope.spawn(move || c.drive(server, path, streams, goes_on)))
                    .collect();
                clients.into_iter().map(|c| c.join().unwrap().1).sum()
            });
            assert!(asked >= 1, "{kind:?}");
            assert_eq!(server.closed(), asked, "{kind:?}");
        }
    }
}

/// One connection that carries all the load stays where it is: anywhere
/// else it would be the same.
#[test]
fn one_http2_connection_is_not_sent_around() {
    for kind in drivers() {
        let server = TestServer::spreading(kind);
        let client = server.on_worker(0, 1, Http2::open).remove(0);
        let from = Instant::now();
        let second = |_| from.elapsed() < Duration::from_secs(1);
        let result = client.drive(&server, "/wait/20", 60, second);
        assert_eq!(result, (0, 0), "{kind:?}");
    }
}
