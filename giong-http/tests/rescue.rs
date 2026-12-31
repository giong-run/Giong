//! `Server::rescue_after`: a worker with nothing to do answers the requests
//! that wait on the connections of a worker held up in one task. A real
//! server with several workers on a real port, driven by blocking clients
//! that speak raw HTTP; a handler that blocks its thread holds a worker up.
#![cfg(target_os = "linux")]

use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::DriverKind;
use giong_http::{Handler, Request, Response, Server};

#[path = "support/slow_reader.rs"]
mod slow_reader;

/// Whether io_uring works here, and if it does, whether `rescue_after`
/// does anything with it: not on a kernel whose io_uring can lose a wait on
/// a descriptor two threads read from (Linux 6.0, and 6.1 before 6.1.7).
fn io_uring_rescues() -> std::io::Result<bool> {
    giong::Builder::new()
        .driver(DriverKind::IoUring)
        .block_on(async { giong::net::readable_when_shared() })
}

/// The drivers to test: epoll always, io_uring where it works and rescues
/// (`a_kernel_that_loses_shared_waits_serves_without_rescue` is for where
/// it does not). Where CI says it must work
/// (`GIONG_TEST_EXPECT_DRIVER=io_uring`), not working fails.
fn drivers() -> Vec<DriverKind> {
    let mut kinds = vec![DriverKind::Epoll];
    match io_uring_rescues() {
        Ok(true) => kinds.push(DriverKind::IoUring),
        Ok(false) => {}
        Err(e) => assert_ne!(
            std::env::var("GIONG_TEST_EXPECT_DRIVER").as_deref(),
            Ok("io_uring"),
            "io_uring must work here, but: {e}"
        ),
    }
    kinds
}

/// How long a connection is watched for an answer that must not come while
/// its worker is held up: many times what another worker takes to answer
/// when it does (two looks of `rescuing`).
const QUIET: Duration = Duration::from_millis(400);

/// What a connection that has parked may close ahead of its idle timeout:
/// its deadline is kept, and compared, in whole milliseconds (`Parking`).
const PARKED_CLOCK: Duration = Duration::from_millis(2);

/// What `/large` answers with.
const LARGE: usize = 6 << 20;

/// `/who`: the worker that answers. `/task`: the same, and where the task
/// that answers was spawned. `/block/<ms>`: the worker, after blocking its
/// thread for that long. `/large`: the worker, then `LARGE` bytes. `/stream`
/// reads its body as it arrives. `/grant`: the worker, and the capability
/// grant the handler runs under. Anything else with a body: the worker and
/// the body.
#[derive(Clone)]
struct App;

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        let worker = giong::worker_id();
        if let Some(stream) = req.body_stream() {
            let mut body = format!("{worker} ").into_bytes();
            body.extend_from_slice(&stream.read_to_end(1 << 20).await.unwrap());
            return Response::text(body);
        }
        if req.path() == "/task" {
            // The task the worker is polling is the one that runs this.
            let at = giong::handle().pulse(worker).polling.unwrap();
            return Response::text(format!("{worker} {at}"));
        }
        if req.path() == "/large" {
            let mut body = format!("{worker} ").into_bytes();
            body.resize(body.len() + LARGE, b'x');
            return Response::text(body);
        }
        #[cfg(feature = "unstable-grants")]
        if req.path() == "/grant" {
            // The innermost, where there is one: `live` has all others too.
            let grant = giong::companion::active().then(giong::grant::live);
            let grant = grant.and_then(|mut around| around.pop());
            let label = grant.as_ref().map_or("none", |g| g.label());
            return Response::text(format!("{worker} {label}"));
        }
        if let Some(ms) = req.path().strip_prefix("/block/") {
            std::thread::sleep(Duration::from_millis(ms.parse().unwrap()));
            return Response::text(format!("{worker}"));
        }
        if req.body().is_empty() {
            return Response::text(format!("{worker}"));
        }
        let mut body = format!("{worker} ").into_bytes();
        body.extend_from_slice(req.body());
        Response::text(body)
    }

    fn stream_body(&self, req: &Request) -> Option<u64> {
        (req.path() == "/stream").then_some(1 << 20)
    }
}

struct TestServer {
    addr: SocketAddr,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
    kind: DriverKind,
    server: Server,
    /// See [`TestServer::accepted_at`].
    accepted_at: std::sync::OnceLock<String>,
}

impl TestServer {
    /// A server with `workers` workers, each serving the same port.
    fn start(kind: DriverKind, workers: usize, server: Server) -> Self {
        Self::start_by(kind, workers, server, |server, listener| async move {
            server.serve(listener, App).await;
        })
    }

    /// The same, where `serve` serves on each worker.
    fn start_by<S, F>(kind: DriverKind, workers: usize, server: Server, serve: S) -> Self
    where
        S: Fn(Server, TcpListener) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + 'static,
    {
        // A port that every worker binds. A socket that does not listen
        // holds it until they have: a port that was only free a moment ago
        // may be another process's by then, or another test's (#959). The
        // workers' listeners set `SO_REUSEADDR` too, and may bind beside
        // it; the kernel gives the port to nobody else.
        use socket2::{Domain, Socket, Type};
        let port = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        port.set_reuse_address(true).unwrap();
        port.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .unwrap();
        let addr = port.local_addr().unwrap().as_socket().unwrap();
        let rt = giong::Builder::new()
            .driver(kind)
            .workers(workers)
            .shutdown_grace(Duration::from_secs(20))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = std::sync::mpsc::channel();
        let serving = server.clone();
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server, serve) = (tx.clone(), serving.clone(), serve.clone());
                async move {
                    let listener = TcpListener::bind(addr).unwrap();
                    tx.send(()).unwrap();
                    serve(server, listener).await;
                }
            })
            .unwrap();
        });
        for _ in 0..workers {
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        drop(port);
        Self {
            addr,
            handle,
            thread: Some(thread),
            kind,
            server,
            accepted_at: std::sync::OnceLock::new(),
        }
    }

    fn client(&self) -> Client {
        let stream = TcpStream::connect(self.addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Client {
            stream,
            buf: Vec::new(),
        }
    }

    /// Where this server spawns the task of a connection it accepts, as
    /// `/task` gives it: what a server like this one with a single worker
    /// says, where no other worker is there to answer.
    fn accepted_at(&self) -> &str {
        self.accepted_at.get_or_init(|| {
            let alone = TestServer::start(self.kind, 1, self.server.clone());
            alone.client().task().1
        })
    }

    /// A connection that has had a request, and its worker: the one whose
    /// answer came from the connection's own task.
    ///
    /// Not the worker of any answer: another worker answers for one that
    /// stays in a task poll for a whole look, and a machine that leaves a
    /// worker without a processor for that long in the first poll of the
    /// connection's task has the other one answer the connection's first
    /// request. A test that took the worker of that answer for the
    /// connection's then held the wrong one up, and waited in vain for the
    /// connection to be "answered by its own worker again" (#1011).
    ///
    /// A connection first answered by another worker is not asked again
    /// (once it has parked, its task is spawned elsewhere): the next one
    /// is taken.
    fn owned(&self) -> (Client, usize) {
        for _ in 0..100 {
            let mut client = self.client();
            let (worker, at) = client.task();
            if at == self.accepted_at() {
                return (client, worker);
            }
        }
        panic!("100 connections, each first answered by another worker than its own");
    }

    /// `n` connections of one worker, and that worker.
    fn of_one_worker(&self, n: usize) -> (Vec<Client>, usize) {
        let mut by_worker: Vec<Vec<Client>> = Vec::new();
        for _ in 0..100 * n {
            let (client, worker) = self.owned();
            if by_worker.len() <= worker {
                by_worker.resize_with(worker + 1, Vec::new);
            }
            by_worker[worker].push(client);
            if by_worker[worker].len() == n {
                return (by_worker.swap_remove(worker), worker);
            }
        }
        panic!("no worker accepted {n} of {} connections", 100 * n);
    }

    /// The tasks alive on each worker.
    fn tasks(&self) -> Vec<usize> {
        self.on_every_worker(|| giong::observe::snapshot().tasks)
    }

    /// What `count` gives on each worker, run there as a task.
    fn on_every_worker(&self, count: impl Fn() -> usize + Clone + Send + 'static) -> Vec<usize> {
        let (tx, rx) = std::sync::mpsc::channel();
        let workers = self.handle.workers();
        for worker in 0..workers {
            let (tx, count) = (tx.clone(), count.clone());
            drop(self.handle.spawn_on(worker, move || async move {
                let _ = tx.send((worker, count()));
            }));
        }
        let mut counts = vec![0; workers];
        for _ in 0..workers {
            let (worker, count) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            counts[worker] = count;
        }
        counts
    }

    /// The connections each worker has a task for: the tasks alive on it
    /// that the accept loop spawned.
    fn connection_tasks(&self) -> Vec<usize> {
        let at = self.accepted_at().to_owned();
        self.on_every_worker(move || {
            let by_location = giong::observe::snapshot().tasks_by_location;
            let here = by_location.iter().filter(|(l, _)| l.to_string() == at);
            here.map(|(_, tasks)| tasks).sum()
        })
    }

    /// A connection that has sent nothing yet, and the worker that
    /// accepted it: the one with a connection's task more than before.
    /// Only an accept loop spawns those, and only this call connects, so
    /// one more on a worker is this connection, whatever else starts or
    /// ends meanwhile.
    ///
    /// Not by all the tasks alive on a worker: one that was alive before
    /// and ended meanwhile (the task that answered for a worker held up,
    /// which stops at its next look) left the worker that accepted with as
    /// many as it had, and the wait ran out (#1034). Nor by the tasks a
    /// worker has spawned: the other worker spawns one when it starts
    /// answering for this one.
    ///
    /// For a server whose connections stay as they are meanwhile: one of
    /// the accepting worker's that ended or parked between the two counts
    /// would hide the new one, and the wait would run out.
    fn fresh(&self) -> (Client, usize) {
        let before = self.connection_tasks();
        let client = self.client();
        let start = Instant::now();
        loop {
            let now = self.connection_tasks();
            if let Some(worker) = (0..now.len()).find(|&w| now[w] > before[w]) {
                return (client, worker);
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no worker accepted the connection: connection tasks {before:?}, then {now:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Two connections of one worker, and that worker.
    fn two_of_one_worker(&self) -> (Client, Client, usize) {
        let (mut two, worker) = self.of_one_worker(2);
        let second = two.pop().unwrap();
        (two.pop().unwrap(), second, worker)
    }

    /// The tasks alive on every worker, and the operations their drivers
    /// track.
    fn load(&self) -> (usize, usize) {
        let (tx, rx) = std::sync::mpsc::channel();
        let workers = self.handle.workers();
        for worker in 0..workers {
            let tx = tx.clone();
            drop(self.handle.spawn_on(worker, move || async move {
                let tasks = giong::observe::snapshot().tasks;
                let _ = tx.send((tasks, giong::observe::worker_stats().tracked_ops));
            }));
        }
        (0..workers)
            .map(|_| rx.recv_timeout(Duration::from_secs(10)).unwrap())
            .fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1))
    }

    /// Waits until the workers are back at `load`: every connection of the
    /// test is closed, and nothing of them is left on any worker.
    fn settles_at(&self, load: (usize, usize)) {
        let start = Instant::now();
        loop {
            let now = self.load();
            if now == load {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "(tasks, operations) are {now:?}, and were {load:?} before the test"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() && !std::thread::panicking() {
                panic!("the server panicked");
            }
        }
    }
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    /// The worker that answered, which every body of `handler` starts with.
    fn worker(&self) -> usize {
        assert_eq!(self.status, 200, "{}", self.head);
        let text = String::from_utf8_lossy(&self.body);
        text.split(' ').next().unwrap().parse().unwrap()
    }
}

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
}

/// A read that goes on when a signal interrupts it: a thread that has run
/// an io_uring runtime (`drivers`) is notified when the kernel is done
/// with the ring, and a read with a timeout ends with `EINTR` then.
fn read(stream: &mut TcpStream, chunk: &mut [u8], what: &str) -> usize {
    loop {
        match stream.read(chunk) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            got => return got.unwrap_or_else(|e| panic!("no {what}: {e}")),
        }
    }
}

impl Client {
    fn send(&mut self, raw: &str) {
        self.stream.write_all(raw.as_bytes()).unwrap();
    }

    fn send_bytes(&mut self, raw: &[u8]) {
        self.stream.write_all(raw).unwrap();
    }

    /// Reads until `n` bytes of answer are in, and takes them.
    fn take(&mut self, n: usize) -> Vec<u8> {
        let mut chunk = [0u8; 4096];
        while self.buf.len() < n {
            let got = read(&mut self.stream, &mut chunk, "answer");
            assert_ne!(got, 0, "the connection closed before an answer");
            self.buf.extend_from_slice(&chunk[..got]);
        }
        self.buf.drain(..n).collect()
    }

    fn get(&mut self, path: &str) {
        self.send(&format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n"));
    }

    /// The next response: its head, then `Content-Length` bytes.
    fn reply(&mut self) -> Reply {
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(at) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let n = read(&mut self.stream, &mut chunk, "response");
            assert_ne!(n, 0, "the connection closed before a response");
            self.buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8(self.buf[..head_end].to_vec()).unwrap();
        let status = head[9..12].parse().unwrap();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap_or(0);
        while self.buf.len() < head_end + length {
            let n = read(&mut self.stream, &mut chunk, "body");
            assert_ne!(n, 0, "the connection closed inside a body");
            self.buf.extend_from_slice(&chunk[..n]);
        }
        let body = self.buf[head_end..head_end + length].to_vec();
        self.buf.drain(..head_end + length);
        Reply { status, head, body }
    }

    fn who(&mut self) -> usize {
        self.get("/who");
        self.reply().worker()
    }

    /// The worker that answers, and where the task that answers was
    /// spawned.
    fn task(&mut self) -> (usize, String) {
        self.get("/task");
        let reply = self.reply();
        let worker = reply.worker();
        let text = String::from_utf8(reply.body).unwrap();
        let (_, at) = text.split_once(' ').unwrap();
        (worker, at.to_owned())
    }

    /// Whether nothing arrives for `quiet`. What does arrive is kept for
    /// the next read.
    fn waits(&mut self, quiet: Duration) -> bool {
        let until = Instant::now() + quiet;
        let mut chunk = [0u8; 4096];
        let arrived = loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break false;
            }
            self.stream.set_read_timeout(Some(left)).unwrap();
            match self.stream.read(&mut chunk) {
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    break true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let timed_out = matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    );
                    assert!(timed_out, "{e}");
                    break false;
                }
            }
        };
        self.stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        !arrived
    }

    /// The server closed the connection, with nothing more sent.
    fn expect_closed(&mut self) {
        assert!(self.buf.is_empty(), "unread: {:?}", self.buf);
        let mut byte = [0u8; 1];
        assert_eq!(read(&mut self.stream, &mut byte, "end"), 0);
    }
}

/// A worker being held up: a task of its own blocks its thread until the
/// test lets it go. Not a request, which another worker could take before
/// this one does if the machine left this one waiting for a processor at
/// the wrong moment; and not for a set time, which a slow machine would
/// make too short.
struct Hold {
    release: std::sync::mpsc::Sender<()>,
    over: std::sync::mpsc::Receiver<()>,
}

impl Hold {
    /// Lets the worker go, and waits until it is free again.
    fn end(self) {
        let _ = self.release.send(());
        self.over.recv_timeout(Duration::from_secs(20)).unwrap();
    }
}

impl TestServer {
    /// Holds `worker` up, until [`Hold::end`] (or until the `Hold` is
    /// dropped by a test that failed).
    fn hold_up(&self, worker: usize) -> Hold {
        let (began, begun) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (ended, over) = std::sync::mpsc::channel();
        drop(self.handle.spawn_on(worker, move || async move {
            began.send(()).unwrap();
            // Longer than a client waits for an answer.
            let _ = released.recv_timeout(Duration::from_secs(60));
            let _ = ended.send(());
        }));
        begun.recv_timeout(Duration::from_secs(10)).unwrap();
        Hold { release, over }
    }
}

impl TestServer {
    /// Waits until `conn`, a connection of `home`, is answered by it again:
    /// once a worker is free, another one that was answering for it stops
    /// at its next look.
    fn own_again(&self, conn: &mut Client, home: usize) {
        let start = Instant::now();
        loop {
            let worker = conn.who();
            if worker == home {
                return;
            }
            if start.elapsed() >= Duration::from_secs(10) {
                // Another worker answers only while `home` stays in one task
                // poll for a whole look (`crate::rescue`'s watcher): say
                // which, in a line the kernels runner keeps (#1011).
                let pulses = |at: &str| {
                    (0..self.handle.workers())
                        .map(|w| format!("{at} {:?}", self.handle.pulse(w)))
                        .collect::<Vec<_>>()
                        .join("; ")
                };
                let first = pulses("now");
                std::thread::sleep(Duration::from_millis(100));
                let line = format!(
                    "GIONG-DIAG own_again: worker {worker} answered for worker {home} for {:?}; {first}; {}",
                    start.elapsed(),
                    pulses("100 ms later"),
                );
                // Past the test harness's capture, straight to the console,
                // on a line of its own.
                let _ = std::io::stderr().write_all(format!("\n{line}\n").as_bytes());
                panic!("still answered by another worker: {line}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// `rescue_after` in these tests: long against a worker that the machine
/// leaves waiting for a processor for a moment, which must not be taken
/// for one that is held up.
fn rescuing() -> Server {
    Server::new().rescue_after(Duration::from_millis(20))
}

/// The point of it: a request on another connection of a worker that is
/// held up is answered at once, by another worker, and the connection is
/// its own worker's again afterwards.
#[test]
fn a_request_behind_a_held_up_worker_is_answered_by_another_worker() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let (_spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        // Answered at all while its worker is held up is answered by
        // another.
        for _ in 0..3 {
            assert_ne!(other.who(), home, "{kind:?}");
        }
        // The connection is its own worker's again once that is free.
        hold.end();
        server.own_again(&mut other, home);
    }
}

/// A client that takes a little all the time gets its answer whole, from
/// its connection's own worker and from another one.
#[test]
fn a_client_that_takes_a_little_all_the_time_is_not_cut_off() {
    let timeout = Duration::from_millis(1500);
    std::thread::scope(|s| {
        for kind in drivers() {
            for elsewhere in [false, true] {
                s.spawn(move || {
                    let server = TestServer::start(kind, 2, rescuing().write_timeout(timeout));
                    let mut hold = None;
                    slow_reader::gets_it_whole(timeout, LARGE, || {
                        // The worker of the try before, if there was one.
                        if let Some(hold) = hold.take() {
                            Hold::end(hold);
                        }
                        let (_spare, mut c, home) = server.two_of_one_worker();
                        if elsewhere {
                            hold = Some(server.hold_up(home));
                        }
                        c.get("/large");
                        c.stream
                    });
                });
            }
        }
    });
}

/// Without `rescue_after`, the same request waits for its worker: what the
/// test above measures is the rescue.
#[test]
fn without_it_the_request_waits_for_its_worker() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, Server::new());
        let (_spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        other.get("/who");
        assert!(other.waits(QUIET), "{kind:?}: answered meanwhile");
        hold.end();
        assert_eq!(other.reply().worker(), home, "{kind:?}");
    }
}

/// With io_uring on a kernel that can lose a wait on a socket two threads
/// read from, `rescue_after` changes nothing: the request waits for its
/// worker, which answers it, and nothing of it is left behind.
#[test]
fn a_kernel_that_loses_shared_waits_serves_without_rescue() {
    if !matches!(io_uring_rescues(), Ok(false)) {
        return;
    }
    let kind = DriverKind::IoUring;
    let server = TestServer::start(kind, 2, rescuing());
    let before = server.load();
    let (spare, mut other, home) = server.two_of_one_worker();
    let hold = server.hold_up(home);
    other.get("/who");
    assert!(other.waits(QUIET), "answered meanwhile");
    hold.end();
    assert_eq!(other.reply().worker(), home);
    drop((spare, other));
    server.settles_at(before);
}

/// Requests sent together are answered in their order, whoever answers:
/// some before the worker is held up, some by another worker meanwhile,
/// some by the connection's own worker afterwards.
#[test]
fn responses_keep_the_order_of_their_requests() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let (_spare, mut other, home) = server.two_of_one_worker();
        let post = |n: usize| {
            let body = format!("request-{n}");
            format!(
                "POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let mut sent = 0;
        let mut read = 0;
        let check = |other: &mut Client, read: &mut usize, upto: usize| {
            let mut rescued = 0;
            while *read < upto {
                let reply = other.reply();
                let text = String::from_utf8(reply.body.clone()).unwrap();
                let (worker, body) = text.split_once(' ').unwrap();
                assert_eq!(body, format!("request-{read}"), "{kind:?}");
                rescued += usize::from(worker.parse::<usize>().unwrap() != home);
                *read += 1;
            }
            rescued
        };
        for _ in 0..3 {
            for _ in 0..5 {
                let batch: String = (sent..sent + 7).map(post).collect();
                sent += 7;
                other.send(&batch);
            }
            check(&mut other, &mut read, sent);
            let hold = server.hold_up(home);
            let mut rescued = 0;
            for _ in 0..20 {
                let batch: String = (sent..sent + 7).map(post).collect();
                sent += 7;
                other.send(&batch);
                rescued += check(&mut other, &mut read, sent);
            }
            assert_eq!(rescued, 140, "{kind:?}: answered by the worker held up");
            hold.end();
        }
    }
}

/// What another worker does not answer goes back to the connection's own
/// worker whole: a request that arrives in pieces is answered once, by its
/// worker, and the connection goes on.
#[test]
fn a_request_in_pieces_waits_for_its_own_worker() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let (mut spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        // Another worker is answering for this one from here on: it looks
        // at each piece as it arrives.
        assert_ne!(spare.who(), home, "{kind:?}");
        other.send("POST /echo HTTP/1.1\r\nHost: t\r\nConte");
        std::thread::sleep(QUIET);
        other.send("nt-Length: 10\r\n\r\n01234");
        std::thread::sleep(QUIET);
        other.send("56789");
        assert!(other.waits(QUIET), "{kind:?}: answered meanwhile");
        hold.end();
        let reply = other.reply();
        assert_eq!(
            reply.body,
            format!("{home} 0123456789").as_bytes(),
            "{kind:?}"
        );
        server.own_again(&mut other, home);
    }
}

/// A response that ends its connection (`Connection: close`) ends it when
/// another worker sent it too.
#[test]
fn a_connection_closed_by_another_workers_answer_is_closed() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let (_spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        other.send("GET /who HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
        let reply = other.reply();
        assert_ne!(reply.worker(), home, "{kind:?}");
        assert!(reply
            .head
            .to_ascii_lowercase()
            .contains("connection: close"));
        other.expect_closed();
        hold.end();
    }
}

/// A client that goes away while its worker is held up costs nothing: the
/// server goes on, and stops cleanly.
#[test]
fn a_client_that_leaves_meanwhile_is_let_go() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let (mut spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        assert_ne!(other.who(), home, "{kind:?}");
        other.get("/who");
        drop(other);
        hold.end();
        server.own_again(&mut spare, home);
    }
}

/// What another worker leaves to the connection's own: a body the handler
/// reads as a stream, `Expect: 100-continue`, a request that asks for an
/// upgrade, and a request to refuse. Each is answered once, correctly, by
/// its own worker, when that worker is free again.
#[test]
fn what_another_worker_leaves_alone_is_answered_by_its_own_worker() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let before = server.load();
        let (mut conns, home) = server.of_one_worker(4);
        let hold = server.hold_up(home);
        let [streamed, expects, upgrade, bad] = &mut conns[..] else {
            unreachable!()
        };
        streamed.send("POST /stream HTTP/1.1\r\nHost: t\r\nContent-Length: 6\r\n\r\nstream");
        expects.send(
            "POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n",
        );
        upgrade
            .send("GET /who HTTP/1.1\r\nHost: t\r\nConnection: upgrade\r\nUpgrade: other\r\n\r\n");
        bad.send("GET /who HTTP/1.1\r\nHost: t\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n");

        std::thread::sleep(QUIET);
        for conn in [&mut *streamed, &mut *expects, &mut *upgrade, &mut *bad] {
            assert!(conn.waits(QUIET / 4), "{kind:?}: answered meanwhile");
        }
        hold.end();
        let go_on = String::from_utf8(expects.take(25)).unwrap();
        assert_eq!(go_on, "HTTP/1.1 100 Continue\r\n\r\n", "{kind:?}");
        expects.send("body");
        assert_eq!(
            expects.reply().body,
            format!("{home} body").as_bytes(),
            "{kind:?}"
        );
        assert_eq!(
            streamed.reply().body,
            format!("{home} stream").as_bytes(),
            "{kind:?}"
        );
        assert_eq!(upgrade.reply().worker(), home, "{kind:?}");
        let refused = bad.reply();
        assert_eq!(refused.status, 400, "{kind:?}: {}", refused.head);
        bad.expect_closed();
        // The connections go on as before.
        for conn in [streamed, expects, upgrade] {
            server.own_again(conn, home);
        }
        drop(conns);
        server.settles_at(before);
    }
}

/// HTTP/2 with prior knowledge on a connection of the worker held up: the
/// preface goes back to that worker, which serves HTTP/2 on the connection
/// as on any other. The other worker serves HTTP/2 on its own connections
/// meanwhile.
#[test]
fn http2_stays_with_the_connections_own_worker() {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
    // The server's own SETTINGS frame: nine bytes of frame header, of type
    // 4 on stream 0.
    fn settings(conn: &mut Client, kind: DriverKind, home: usize) {
        let header = conn.take(9);
        assert_eq!(
            (header[3], &header[5..9]),
            (4, &[0u8; 4][..]),
            "{kind:?}: worker {home}'s connection"
        );
    }
    for kind in drivers() {
        // `fresh` tells a connection's worker by its count of tasks, which
        // a connection that parks would lower: none parks here.
        let server = TestServer::start(kind, 2, rescuing().park_idle_after(Duration::ZERO));
        let before = server.load();
        // Connections that have sent nothing yet, each with the worker that
        // accepted it, until both workers have some. The kernel picks the
        // worker's socket by a hash of the client's address and port, so 16
        // connections can all be one worker's: 1 time in 32,768, as in the
        // run that failed (#1008).
        let mut fresh: Vec<(Client, usize)> = Vec::new();
        while fresh.len() < 16 || !(0..2).all(|w| fresh.iter().any(|&(_, home)| home == w)) {
            assert!(
                fresh.len() < 64,
                "{kind:?}: one worker accepted 64 connections"
            );
            fresh.push(server.fresh());
        }
        let hold = server.hold_up(0);
        let start = Instant::now();
        for (conn, _) in &mut fresh {
            conn.send_bytes(PREFACE);
        }
        // The other worker answers its own while worker 0 is held up: read
        // with the client's 20 s timeout, not a window of our own.
        for (conn, home) in &mut fresh {
            if *home != 0 {
                settings(conn, kind, *home);
            }
        }
        // The held-up worker's connections wait for it.
        std::thread::sleep(QUIET.saturating_sub(start.elapsed()));
        for (conn, home) in &mut fresh {
            if *home == 0 {
                assert!(
                    conn.waits(Duration::from_millis(10)),
                    "{kind:?}: the held-up worker's connection was answered"
                );
            }
        }
        hold.end();
        for (conn, home) in &mut fresh {
            if *home == 0 {
                settings(conn, kind, 0);
            }
        }
        drop(fresh);
        server.settles_at(before);
    }
}

/// With `rescue_after`, the accept loop parks HTTP/1.1 connections only: an
/// HTTP/2 one keeps its task while it is idle, and is served after it.
#[test]
fn an_idle_http2_connection_is_served_past_the_park_time() {
    for kind in drivers() {
        let park = Duration::from_millis(20);
        let server = TestServer::start(kind, 1, rescuing().park_idle_after(park));
        let mut conn = server.fresh().0;
        // The preface, an empty SETTINGS and the acknowledgement of the
        // server's.
        conn.send_bytes(
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0\0\0\0\x04\x01\0\0\0\0",
        );
        for round in 0..3u8 {
            std::thread::sleep(park * 4);
            conn.send_bytes(&[0, 0, 8, 6, 0, 0, 0, 0, 0, round, 1, 2, 3, 4, 5, 6, 7]);
            loop {
                let head = conn.take(9);
                let len = usize::from(head[1]) << 8 | usize::from(head[2]);
                let payload = conn.take(len);
                if head[3] == 6 {
                    assert_eq!(payload, [round, 1, 2, 3, 4, 5, 6, 7], "{kind:?}");
                    break;
                }
            }
        }
    }
}

/// The HTTP/2 preface opens a connection or is no preface: after a first
/// request that another worker answered, the connection's own worker
/// reads it as the HTTP/1.1 request it is not, as it would after a request
/// of its own.
#[test]
fn a_preface_after_a_request_answered_elsewhere_is_not_one() {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
    for kind in drivers() {
        let server = TestServer::start(kind, 2, rescuing());
        let (mut fresh, home) = server.fresh();
        let hold = server.hold_up(home);
        assert_ne!(fresh.who(), home, "{kind:?}");
        hold.end();
        fresh.send_bytes(PREFACE);
        let reply = fresh.reply();
        assert!(
            (400..600).contains(&reply.status),
            "{kind:?}: {}",
            reply.head
        );
        // The same after a request of the worker's own.
        let (mut used, _) = server.owned();
        used.send_bytes(PREFACE);
        assert_eq!(used.reply().status, reply.status, "{kind:?}");
    }
}

/// While no request arrives, no worker wakes up for this: the watchers
/// sleep on the workers' sockets, without a timer.
#[test]
fn nothing_wakes_while_nothing_arrives() {
    for kind in drivers() {
        let server = TestServer::start(kind, 3, rescuing());
        let mut conns: Vec<Client> = (0..12).map(|_| server.client()).collect();
        for conn in &mut conns {
            conn.who();
        }
        // Long enough for the connections to give their tasks up
        // (`park_idle_after`, a second) and for the memory of those to go
        // back, a second later: each of that wakes a worker once.
        std::thread::sleep(Duration::from_secs(3));
        let parks = |server: &TestServer| -> u64 {
            (0..3).map(|worker| server.handle.pulse(worker).parks).sum()
        };
        let before = parks(&server);
        std::thread::sleep(Duration::from_secs(2));
        let woke = parks(&server) - before;
        // A look every 20 ms would be 300 of them.
        assert!(woke < 30, "{kind:?}: the workers woke {woke} times in 2 s");
        for conn in &mut conns {
            conn.who();
        }
    }
}

/// Many clients, each sending numbered requests a few at a time, while
/// workers are held up for a moment again and again: every response is the
/// one its request asked for, in order, and some were another worker's.
#[test]
fn every_response_answers_its_request_under_load() {
    const CLIENTS: usize = 16;
    for kind in drivers() {
        let server = TestServer::start(kind, 3, rescuing());
        let before = server.load();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clients: Vec<_> = (0..CLIENTS)
            .map(|id| {
                let (mut client, home) = server.owned();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let (mut sent, mut rescued) = (0usize, 0usize);
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let batch = 1 + (sent + id) % 4;
                        let mut raw = String::new();
                        for n in sent..sent + batch {
                            let body = format!("{id}-{n}-{}", "x".repeat(n % 300));
                            raw += &format!(
                                "POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                        }
                        client.send(&raw);
                        for n in sent..sent + batch {
                            let reply = client.reply();
                            let text = String::from_utf8(reply.body).unwrap();
                            let (worker, body) = text.split_once(' ').unwrap();
                            let want = format!("{id}-{n}-{}", "x".repeat(n % 300));
                            assert_eq!(body, want, "client {id}");
                            rescued += usize::from(worker.parse::<usize>().unwrap() != home);
                        }
                        sent += batch;
                    }
                    (sent, rescued)
                })
            })
            .collect();
        // Hold a worker up for 30 ms at a time, through connections of
        // their own.
        let mut blockers: Vec<Client> = (0..6).map(|_| server.client()).collect();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            for blocker in &mut blockers {
                blocker.get("/block/30");
                blocker.reply();
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let (mut sent, mut rescued) = (0, 0);
        for client in clients {
            let (s, r) = client.join().unwrap();
            sent += s;
            rescued += r;
        }
        assert!(sent > 1000, "{kind:?}: only {sent} requests");
        assert_ne!(rescued, 0, "{kind:?}: none of {sent} was another worker's");
        drop(blockers);
        server.settles_at(before);
    }
}

/// A connection whose requests other workers answered has not been idle:
/// its own worker, held up past the idle timeout from the last request it
/// answered itself, keeps the connection when it is free again.
#[test]
fn a_connection_answered_elsewhere_is_not_idle() {
    for kind in drivers() {
        let idle = Duration::from_millis(1500);
        let server = TestServer::start(kind, 2, rescuing().idle_timeout(idle));
        let (_spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        // A request every fifth of the idle timeout, for twice as long.
        let start = Instant::now();
        while start.elapsed() < idle * 2 {
            assert_ne!(other.who(), home, "{kind:?}");
            std::thread::sleep(idle / 5);
        }
        hold.end();
        std::thread::sleep(idle / 5);
        server.own_again(&mut other, home);
    }
}

/// The idle timeout counts from the last request answered, whichever
/// worker answered it: not from the last one the connection's own worker
/// answered (the connection would close early), and not from the moment
/// that worker noticed (it would stay open for up to twice as long).
#[test]
fn the_idle_timeout_counts_from_an_answer_elsewhere() {
    for kind in drivers() {
        let idle = Duration::from_secs(3);
        let server = TestServer::start(kind, 2, rescuing().idle_timeout(idle));
        let (_spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        std::thread::sleep(idle / 2);
        let asked = Instant::now();
        assert_ne!(other.who(), home, "{kind:?}");
        let answered = Instant::now();
        hold.end();
        other.expect_closed();
        let closed = Instant::now();
        assert!(
            closed + PARKED_CLOCK >= asked + idle,
            "{kind:?}: closed {:?} after a request, with an idle timeout of {idle:?}",
            closed - asked
        );
        // Counted from the worker's look at its own deadline, half the
        // idle timeout after the answer, it would be one and a half.
        assert!(
            closed <= answered + idle * 13 / 10,
            "{kind:?}: closed {:?} after its last answer, with an idle timeout of {idle:?}",
            closed - answered
        );
    }
}

/// A connection another worker is answering on stays that worker's when
/// its own worker's idle deadline for it passes meanwhile: the request
/// behind the one being answered waits its turn, and the responses come in
/// the order of the requests.
#[test]
fn a_connection_being_answered_elsewhere_stays_there_past_its_idle_deadline() {
    for kind in drivers() {
        let idle = Duration::from_secs(1);
        let server = TestServer::start(kind, 2, rescuing().idle_timeout(idle));
        let (_spare, mut other, home) = server.two_of_one_worker();
        let hold = server.hold_up(home);
        // Taken by the other worker, which is then busy with it for longer
        // than the idle timeout.
        let asked = Instant::now();
        other.get("/block/2500");
        std::thread::sleep(Duration::from_millis(300));
        hold.end();
        // Past the deadline of the connection's own worker, which is free.
        std::thread::sleep(idle * 3 / 2);
        other.get("/who");
        let first = other.reply();
        assert_ne!(first.worker(), home, "{kind:?}");
        assert!(
            asked.elapsed() >= Duration::from_millis(2500),
            "{kind:?}: answered after {:?}",
            asked.elapsed()
        );
        assert_eq!(other.reply().status, 200, "{kind:?}");
    }
}

/// A connection whose first request another worker answered has had its
/// first request: `first_request_timeout` no longer closes it.
#[test]
fn a_first_request_answered_elsewhere_is_a_first_request() {
    for kind in drivers() {
        let first = Duration::from_millis(1500);
        let server = TestServer::start(kind, 2, rescuing().first_request_timeout(first));
        let (mut fresh, home) = server.fresh();
        let connected = Instant::now();
        let hold = server.hold_up(home);
        assert_ne!(fresh.who(), home, "{kind:?}");
        hold.end();
        let past = connected + first + Duration::from_millis(300);
        std::thread::sleep(past.saturating_duration_since(Instant::now()));
        server.own_again(&mut fresh, home);
    }
}

/// After a first request that another worker answered, the next request
/// is not the first: it has the request timeout from its first bytes, not
/// what is left of `first_request_timeout`. Sent in two pieces across the
/// first-request deadline, it is answered, as after a first request of
/// the worker's own.
#[test]
fn a_request_after_a_first_answered_elsewhere_has_the_request_timeout() {
    for kind in drivers() {
        for elsewhere in [true, false] {
            let first = Duration::from_millis(1500);
            let server = TestServer::start(kind, 2, rescuing().first_request_timeout(first));
            let (mut fresh, home) = server.fresh();
            let connected = Instant::now();
            if elsewhere {
                let hold = server.hold_up(home);
                assert_ne!(fresh.who(), home, "{kind:?}");
                hold.end();
            } else {
                server.own_again(&mut fresh, home);
            }
            let at = connected + first - Duration::from_millis(300);
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            fresh.send_bytes(b"GET /who HTTP/1.1\r\nHo");
            std::thread::sleep(Duration::from_millis(700));
            fresh.send_bytes(b"st: t\r\n\r\n");
            let reply = fresh.reply();
            assert_eq!(
                reply.status, 200,
                "{kind:?}, first request answered elsewhere: {elsewhere}: {}",
                reply.head
            );
        }
    }
}

/// A connection that only another worker has answered is idle like any
/// that has had a request, once its own worker knows: at
/// `max_connections` it is the one closed to make room for a new client.
#[test]
fn a_connection_only_answered_elsewhere_makes_room_at_the_limit() {
    for kind in drivers() {
        let first = Duration::from_millis(500);
        let server = TestServer::start(
            kind,
            2,
            rescuing().max_connections(1).first_request_timeout(first),
        );
        let (mut only, home) = server.fresh();
        let connected = Instant::now();
        let hold = server.hold_up(home);
        assert_ne!(only.who(), home, "{kind:?}");
        hold.end();
        // Its worker has looked at its first-request deadline.
        let past = connected + first + Duration::from_millis(300);
        std::thread::sleep(past.saturating_duration_since(Instant::now()));
        // New clients, until one is this worker's, which is at its limit. As
        // many as that takes: the kernel spreads them over the two workers
        // by a hash, and every so often a fixed number of them all go to the
        // other one (#1119). A worker asks for room once, so one that asked
        // in vain still fails here, however many come after it.
        let start = Instant::now();
        let mut new = Vec::new();
        while only.waits(Duration::from_millis(50)) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{kind:?}: still open, with {} new clients",
                new.len()
            );
            new.push(server.client());
        }
        assert!(!new.is_empty(), "{kind:?}: closed before anyone came");
        only.expect_closed();
    }
}

/// [`rescuing`], with connections that give their tasks up after a tenth
/// of a second without a request (`park_idle_after`).
fn parking() -> Server {
    rescuing().park_idle_after(Duration::from_millis(100))
}

impl TestServer {
    /// Waits until `worker` has `tasks` tasks.
    fn has_tasks(&self, worker: usize, tasks: usize) {
        let start = Instant::now();
        loop {
            let now = self.tasks()[worker];
            if now == tasks {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "worker {worker} has {now} tasks, not {tasks}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Two connections of one worker that it answered once and then
    /// parked, that worker, and the tasks it has with both parked: as many
    /// as before they connected.
    fn two_parked(&self) -> (Client, Client, usize, usize) {
        let before = self.tasks();
        let (spare, other, home) = self.two_of_one_worker();
        self.has_tasks(home, before[home]);
        (spare, other, home, before[home])
    }
}

/// With `rescue_after` too, a connection without a request for a while
/// gives its task up, and gets one when its next request comes: answered
/// by its own worker, as often as it likes. Closed, it leaves nothing.
#[test]
fn an_idle_connection_gives_its_task_up_until_its_next_request() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, parking());
        let load = server.load();
        let (mut spare, mut other, home, parked) = server.two_parked();
        for _ in 0..3 {
            server.own_again(&mut other, home);
            server.has_tasks(home, parked);
        }
        server.own_again(&mut spare, home);
        drop((spare, other));
        server.settles_at(load);
    }
}

/// A parked connection is still one another worker answers on while its
/// own is held up, and its own worker's again afterwards, where it parks
/// again.
#[test]
fn a_parked_connection_is_answered_by_another_worker_while_its_own_is_held_up() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, parking());
        let load = server.load();
        let (mut spare, mut other, home, parked) = server.two_parked();
        let hold = server.hold_up(home);
        for _ in 0..3 {
            assert_ne!(other.who(), home, "{kind:?}");
            std::thread::sleep(Duration::from_millis(150));
        }
        assert_ne!(spare.who(), home, "{kind:?}");
        hold.end();
        server.own_again(&mut other, home);
        server.own_again(&mut spare, home);
        server.has_tasks(home, parked);
        drop((spare, other));
        server.settles_at(load);
    }
}

/// The idle timeout of a parked connection counts from the last request
/// answered on it, whichever worker answered it, as it does for one that
/// has its task (`the_idle_timeout_counts_from_an_answer_elsewhere`).
#[test]
fn a_parked_connection_is_idle_from_an_answer_elsewhere() {
    for kind in drivers() {
        let idle = Duration::from_secs(3);
        let server = TestServer::start(kind, 2, parking().idle_timeout(idle));
        let (_spare, mut other, home, _) = server.two_parked();
        let hold = server.hold_up(home);
        std::thread::sleep(idle / 2);
        let asked = Instant::now();
        assert_ne!(other.who(), home, "{kind:?}");
        let answered = Instant::now();
        // Its own worker learns of the answer half an idle timeout later.
        std::thread::sleep(idle / 2);
        hold.end();
        other.expect_closed();
        let closed = Instant::now();
        assert!(
            closed + PARKED_CLOCK >= asked + idle,
            "{kind:?}: closed {:?} after a request, with an idle timeout of {idle:?}",
            closed - asked
        );
        // Counted from when its worker learnt of the answer, or from the
        // deadline it parked with, it would be one and a half.
        assert!(
            closed <= answered + idle * 13 / 10,
            "{kind:?}: closed {:?} after its last answer, with an idle timeout of {idle:?}",
            closed - answered
        );
    }
}

/// A parked connection that nobody asks anything is closed at its idle
/// timeout, counted from its last answer.
#[test]
fn a_parked_connection_is_closed_at_its_idle_timeout() {
    for kind in drivers() {
        let idle = Duration::from_millis(1500);
        let server = TestServer::start(kind, 2, parking().idle_timeout(idle));
        let load = server.load();
        let (mut spare, mut other, _, _) = server.two_parked();
        let parked = Instant::now();
        other.expect_closed();
        spare.expect_closed();
        let open = parked.elapsed();
        assert!(
            open >= idle - Duration::from_millis(500) && open <= idle * 3,
            "{kind:?}: closed {open:?} after it parked, with an idle timeout of {idle:?}"
        );
        server.settles_at(load);
    }
}

/// A parked connection another worker is answering on when its idle
/// deadline passes is not closed under that worker: the answer comes, and
/// so does the one to the request behind it.
#[test]
fn a_parked_connection_being_answered_elsewhere_outlasts_its_idle_deadline() {
    for kind in drivers() {
        let idle = Duration::from_millis(1500);
        let server = TestServer::start(kind, 2, parking().idle_timeout(idle));
        let (_spare, mut other, home, _) = server.two_parked();
        let hold = server.hold_up(home);
        // Taken by the other worker, which is busy with it until long
        // after the deadline the connection parked with.
        let asked = Instant::now();
        other.get("/block/3500");
        // Its own worker is free again only after that deadline.
        std::thread::sleep(idle * 3 / 2);
        hold.end();
        std::thread::sleep(Duration::from_millis(300));
        other.get("/who");
        let first = other.reply();
        assert_ne!(first.worker(), home, "{kind:?}");
        assert!(
            asked.elapsed() >= Duration::from_millis(3500),
            "{kind:?}: answered after {:?}",
            asked.elapsed()
        );
        assert_eq!(other.reply().status, 200, "{kind:?}");
        server.own_again(&mut other, home);
    }
}

/// What another worker read on a parked connection and left to its own (a
/// request that is not all there) is read first by that worker when it is
/// free: the request is answered once, by it.
#[test]
fn a_request_in_pieces_on_a_parked_connection_waits_for_its_own_worker() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, parking());
        let (mut spare, mut other, home, parked) = server.two_parked();
        let hold = server.hold_up(home);
        assert_ne!(spare.who(), home, "{kind:?}");
        other.send("POST /echo HTTP/1.1\r\nHost: t\r\nConte");
        std::thread::sleep(QUIET);
        other.send("nt-Length: 10\r\n\r\n01234");
        std::thread::sleep(QUIET);
        other.send("56789");
        assert!(other.waits(QUIET), "{kind:?}: answered meanwhile");
        hold.end();
        let reply = other.reply();
        assert_eq!(
            reply.body,
            format!("{home} 0123456789").as_bytes(),
            "{kind:?}"
        );
        server.own_again(&mut other, home);
        server.own_again(&mut spare, home);
        server.has_tasks(home, parked);
    }
}

/// A client that leaves a parked connection while its worker is held up
/// leaves nothing on any worker.
#[test]
fn a_client_that_leaves_a_parked_connection_meanwhile_is_let_go() {
    for kind in drivers() {
        let server = TestServer::start(kind, 2, parking());
        let load = server.load();
        let (mut spare, mut other, home, _) = server.two_parked();
        let hold = server.hold_up(home);
        assert_ne!(other.who(), home, "{kind:?}");
        other.get("/who");
        drop(other);
        std::thread::sleep(QUIET);
        hold.end();
        server.own_again(&mut spare, home);
        drop(spare);
        server.settles_at(load);
    }
}

/// The other worker answers with its own copy of the handler, and so under
/// the capability grants its own `serve` runs under: not those of the worker
/// held up, and not none.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_rescued_request_runs_under_the_grant_of_the_worker_that_answers() {
    use giong::grant::Grant;

    let of = |worker: usize| format!("the grant of worker {worker}");
    for kind in drivers() {
        let server = TestServer::start_by(kind, 2, rescuing(), move |server, listener| {
            let grant = Grant::builder(of(giong::worker_id())).build().unwrap();
            grant.scope(|| async move { server.serve(listener, App).await })
        });
        let answer = |conn: &mut Client| {
            conn.get("/grant");
            let reply = conn.reply();
            let worker = reply.worker();
            let expected = format!("{worker} {}", of(worker));
            assert_eq!(String::from_utf8(reply.body).unwrap(), expected, "{kind:?}");
            worker
        };
        let (mut conn, home) = server.owned();
        answer(&mut conn);
        let held = server.hold_up(home);
        assert_ne!(answer(&mut conn), home, "{kind:?}: nobody rescued it");
        held.end();
        server.own_again(&mut conn, home);
        answer(&mut conn);
    }
}
