//! End to end: a real server on a real socket, driven by a blocking client
//! that writes its frames by hand, so that it can also misbehave.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::time::sleep;

use super::frame::{self, Head, Reason, PREFACE};
use super::hpack::{Decoder, Encoder, Index, TABLE_SIZE};
use crate::{Body, Handler, Request, Response, Server};

// ------------------------------------------------------------------ server

#[derive(Default)]
struct State {
    /// Lets `/wait` handlers answer.
    released: AtomicBool,
    /// Handlers started.
    started: AtomicUsize,
    /// Handlers that have answered.
    answered: AtomicUsize,
    log: Mutex<Vec<String>>,
}

impl State {
    fn record(&self, what: impl Into<String>) {
        self.log.lock().unwrap().push(what.into());
    }

    fn logged(&self, what: &str) -> bool {
        self.log.lock().unwrap().iter().any(|l| l == what)
    }

    /// Waits up to a second for `what` to be logged.
    fn wait_for(&self, what: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            if self.logged(what) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }
}

/// How long a client waits for the server before the test fails: long,
/// because a panic's backtrace under ThreadSanitizer takes seconds.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Waits for `done`, for as long as a slow run (a sanitizer) may need.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + READ_TIMEOUT;
    while !done() {
        assert!(Instant::now() < until, "still waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Logs when a handler is dropped.
struct Guard(Arc<State>, String);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.record(format!("dropped {}", self.1));
    }
}

#[derive(Clone, Default)]
struct App(Arc<State>);

fn query_number(req: &Request, key: &str) -> usize {
    req.query()
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == key).then(|| v.parse().ok()).flatten()
            })
        })
        .unwrap_or(0)
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

/// The file the `/file` paths serve, written by the test that asks for
/// them.
fn file_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("giong-http-h2-{}", std::process::id()))
}

impl Handler for App {
    fn stream_body(&self, req: &Request) -> Option<u64> {
        if req.path() == "/panic-deciding" {
            panic!("stream_body panic (expected by this test)");
        }
        req.path().starts_with("/pipe").then_some(4 << 20)
    }

    async fn call(&self, req: Request) -> Response {
        let state = &self.0;
        state.started.fetch_add(1, Ordering::SeqCst);
        let resp = self.answer(req).await;
        state.answered.fetch_add(1, Ordering::SeqCst);
        resp
    }
}

impl App {
    async fn answer(&self, req: Request) -> Response {
        let state = &self.0;
        match req.path() {
            "/" => Response::text("hello"),
            "/echo" => Response::new(200).body(req.body().to_vec()),
            "/info" => {
                let cookie = req.header_str("cookie").unwrap_or("-");
                Response::text(format!(
                    "{} {} {:?} {} host={} cookie={} x-a={}",
                    req.method(),
                    req.path(),
                    req.query(),
                    req.version(),
                    req.header_str("host").unwrap_or("-"),
                    cookie,
                    req.header_str("x-a").unwrap_or("-"),
                ))
            }
            "/peer" => Response::text(format!("{:?}", req.peer_addr())),
            "/bytes" => Response::new(200).body(pattern(query_number(&req, "n"))),
            "/file" | "/file-range" | "/file-short" => {
                let file = giong::fs::File::open(file_path()).await.unwrap();
                let len = file.len().unwrap();
                let body = match req.path() {
                    "/file" => Body::file(file).unwrap(),
                    "/file-range" => Body::file_range(file, 100, 1000),
                    // 100 bytes more than the file has.
                    _ => Body::file_range(file, 0, len + 100),
                };
                Response::new(200).body(body)
            }
            "/wait" => {
                let _guard = Guard(state.clone(), req.query().unwrap_or("").to_string());
                while !state.released.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(2)).await;
                }
                Response::text("released")
            }
            "/spin" => {
                // Woken again each time it is polled.
                while !state.released.load(Ordering::SeqCst) {
                    giong::yield_now().await;
                }
                Response::text("spun")
            }
            "/sleep" => {
                sleep(Duration::from_millis(query_number(&req, "ms") as u64)).await;
                Response::text("slept")
            }
            "/refuse-for-memory" => {
                // As if the runtime's memory limit were nearly reached.
                crate::memlimit::FORCED.with(|f| f.set(Some(giong::observe::MemoryStage::Refuse)));
                Response::text("refusing")
            }
            "/hog" => {
                // 64 tasks that each compute 1 ms per turn for `ms`: ready
                // work waits about 64 ms for the worker.
                let until = std::time::Instant::now()
                    + Duration::from_millis(query_number(&req, "ms") as u64);
                for _ in 0..64 {
                    drop(giong::spawn(async move {
                        while std::time::Instant::now() < until
                            && !HOGGED_ENOUGH.load(Ordering::Relaxed)
                        {
                            let turn = std::time::Instant::now();
                            while turn.elapsed() < Duration::from_millis(1) {
                                std::hint::spin_loop();
                            }
                            giong::yield_now().await;
                        }
                    }));
                }
                Response::text("hogging")
            }
            "/sleep-bytes" => {
                sleep(Duration::from_millis(query_number(&req, "ms") as u64)).await;
                Response::new(200).body(pattern(query_number(&req, "n")))
            }
            "/panic" => {
                sleep(Duration::from_millis(query_number(&req, "ms") as u64)).await;
                panic!("handler panic (expected by this test)");
            }
            "/pipe" | "/pipe-slow" | "/pipe-late" => {
                if req.path() == "/pipe-late" {
                    // Work before the body is asked for (an authorization
                    // check, say).
                    sleep(Duration::from_millis(query_number(&req, "ms") as u64)).await;
                }
                let body = req.body_stream().expect("a streamed body");
                let mut total = 0;
                let mut first = true;
                loop {
                    match body.chunk().await {
                        Ok(Some(piece)) => total += piece.len(),
                        Ok(None) => break,
                        Err(e) => return Response::new(500).body(e.to_string()),
                    }
                    if first && req.path() == "/pipe-slow" {
                        first = false;
                        state.record("read one piece");
                        while !state.released.load(Ordering::SeqCst) {
                            sleep(Duration::from_millis(2)).await;
                        }
                    }
                }
                Response::text(format!("read {total}"))
            }
            "/quiet" => {
                // An event stream with nothing to say.
                let (tx, body) = Body::channel();
                let state = state.clone();
                drop(giong::spawn(async move {
                    state.record("quiet");
                    tx.closed().await;
                    state.record("hung up");
                }));
                Response::new(200).body(body)
            }
            "/stream" => {
                let (tx, body) = Body::channel();
                let pieces = query_number(&req, "n");
                drop(giong::spawn(async move {
                    for i in 0..pieces {
                        if tx.send(vec![b'a' + (i % 26) as u8; 1000]).await.is_err() {
                            return;
                        }
                    }
                }));
                Response::new(200).body(body)
            }
            "/big-headers" => {
                let mut resp = Response::new(200);
                for i in 0..40 {
                    resp = resp.header(&format!("x-big-{i}"), "v".repeat(1000));
                }
                resp.body("big")
            }
            _ => Response::new(404),
        }
    }
}

struct TestServer {
    addr: SocketAddr,
    state: Arc<State>,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start(server: Server) -> Self {
        crate::quiet_panics::quiet_expected_panics();
        let app = App::default();
        let state = app.0.clone();
        let rt = giong::Builder::new()
            .workers(1)
            .shutdown_grace(Duration::from_secs(20))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server, app) = (tx.clone(), server.clone(), app.clone());
                async move {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    tx.send(listener.local_addr().unwrap()).unwrap();
                    server.serve(listener, app).await;
                }
            })
            .unwrap();
        });
        Self {
            addr: rx.recv().unwrap(),
            state,
            handle,
            thread: Some(thread),
        }
    }

    /// A client that has exchanged SETTINGS with the server.
    fn client(&self) -> Client {
        self.client_with(&[])
    }

    fn client_with(&self, settings: &[(u16, u32)]) -> Client {
        let mut client = Client::connect(self.addr);
        client.handshake(settings);
        client
    }

    /// How many tasks the worker runs, counting the one that counts them.
    fn tasks(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        drop(self.handle.spawn_on(0, move || async move {
            let _ = tx.send(giong::observe::snapshot().tasks);
        }));
        rx.recv_timeout(READ_TIMEOUT).unwrap()
    }

    /// Waits until every connection has parked: the worker runs `base`
    /// tasks, as before there was one.
    fn all_parked(&self, base: usize) {
        wait_until("the connections to park", || self.tasks() == base);
    }

    fn stop(&mut self) {
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.state.released.store(true, Ordering::SeqCst);
        self.stop();
    }
}

// ------------------------------------------------------------------ client

#[derive(Debug)]
struct Frame {
    head: Head,
    payload: Vec<u8>,
}

#[derive(Debug, Default)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    done: bool,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

/// How a stream or the connection ended instead of answering.
#[derive(Debug, PartialEq)]
enum Ended {
    Reset(u32),
    GoAway(u32, String),
    Closed,
}

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
    encoder: Encoder,
    decoder: Decoder,
    next_id: u32,
    /// Answers being received, by stream.
    replies: HashMap<u32, Reply>,
    /// Streams reset by the server, and its GOAWAY.
    resets: HashMap<u32, u32>,
    goaway: Option<(u32, u32, String)>,
    /// A header block being received: its stream, END_STREAM, and bytes.
    block: Option<(u32, bool, Vec<u8>)>,
    /// What the server may still send us.
    conn_window: i64,
    /// Grant window back as DATA arrives.
    auto_window: bool,
    /// What we may still send: the server's settings and windows.
    peer_initial: i64,
    send_conn: i64,
    send_windows: HashMap<u32, i64>,
    max_concurrent: u32,
}

impl Client {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        Client {
            stream,
            buf: Vec::new(),
            encoder: Encoder::new(),
            decoder: Decoder::new(TABLE_SIZE),
            next_id: 1,
            replies: HashMap::new(),
            resets: HashMap::new(),
            goaway: None,
            block: None,
            conn_window: i64::from(frame::DEFAULT_WINDOW),
            auto_window: true,
            peer_initial: i64::from(frame::DEFAULT_WINDOW),
            send_conn: i64::from(frame::DEFAULT_WINDOW),
            send_windows: HashMap::new(),
            max_concurrent: u32::MAX,
        }
    }

    /// Sends the preface and our SETTINGS, and waits for the server's
    /// SETTINGS and its acknowledgement of ours.
    fn handshake(&mut self, settings: &[(u16, u32)]) {
        let mut out = PREFACE.to_vec();
        frame::write_settings(&mut out, settings);
        self.write(&out);
        let (mut theirs, mut acked) = (false, false);
        while !(theirs && acked) {
            let f = self.frame().expect("the server's SETTINGS");
            if f.head.kind == frame::SETTINGS {
                if f.head.has(frame::ACK) {
                    acked = true;
                } else {
                    theirs = true;
                }
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).unwrap();
    }

    /// Like `write`, but the server may have closed the connection.
    fn try_write(&mut self, bytes: &[u8]) -> bool {
        self.stream.write_all(bytes).is_ok()
    }

    fn send(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut out = Vec::new();
        frame::write_head(&mut out, payload.len(), kind, flags, stream);
        out.extend_from_slice(payload);
        self.write(&out);
    }

    fn encode(&mut self, fields: &[(&str, &str)]) -> Vec<u8> {
        let mut block = Vec::new();
        for &(name, value) in fields {
            self.encoder
                .field(name.as_bytes(), value.as_bytes(), Index::Yes, &mut block);
        }
        block
    }

    /// Opens a stream with a request head; returns its id.
    fn open(&mut self, method: &str, path: &str, extra: &[(&str, &str)], end_stream: bool) -> u32 {
        let id = self.next_id;
        self.next_id += 2;
        let mut fields = vec![
            (":method", method),
            (":scheme", "http"),
            (":path", path),
            (":authority", "example.com"),
        ];
        fields.extend_from_slice(extra);
        let block = self.encode(&fields);
        let mut out = Vec::new();
        frame::write_headers(&mut out, id, &block, end_stream, frame::DEFAULT_FRAME_SIZE);
        self.write(&out);
        self.send_windows.insert(id, self.peer_initial);
        id
    }

    fn get(&mut self, path: &str) -> u32 {
        self.open("GET", path, &[], true)
    }

    /// Sends a body in DATA frames as flow control allows, reading what
    /// comes meanwhile.
    fn send_body(&mut self, id: u32, mut body: &[u8], end: bool) {
        loop {
            let window = self.send_conn.min(self.send_windows[&id]).max(0) as usize;
            let n = body.len().min(window).min(frame::DEFAULT_FRAME_SIZE);
            if n == 0 && !body.is_empty() {
                // Wait for a WINDOW_UPDATE.
                let f = self.frame().expect("a WINDOW_UPDATE");
                assert!(!self.resets.contains_key(&id), "stream {id} reset: {f:?}");
                continue;
            }
            let last = n == body.len();
            let flags = if last && end { frame::END_STREAM } else { 0 };
            self.send(frame::DATA, flags, id, &body[..n]);
            self.send_conn -= n as i64;
            *self.send_windows.get_mut(&id).unwrap() -= n as i64;
            body = &body[n..];
            if last {
                return;
            }
        }
    }

    fn request(&mut self, method: &str, path: &str, extra: &[(&str, &str)], body: &[u8]) -> Reply {
        let id = self.open(method, path, extra, body.is_empty());
        if !body.is_empty() {
            self.send_body(id, body, true);
        }
        self.reply(id).unwrap()
    }

    /// Reads one frame and keeps track of what it means; `None` at the end
    /// of the connection.
    fn frame(&mut self) -> Option<Frame> {
        let f = self.read_frame()?;
        let (head, p) = (f.head, &f.payload[..]);
        match head.kind {
            frame::SETTINGS if !head.has(frame::ACK) => {
                for s in p.chunks_exact(6) {
                    let id = u16::from_be_bytes([s[0], s[1]]);
                    let value = frame::read_u32(&s[2..]);
                    match id {
                        frame::INITIAL_WINDOW_SIZE => {
                            let delta = i64::from(value) - self.peer_initial;
                            self.peer_initial = i64::from(value);
                            for w in self.send_windows.values_mut() {
                                *w += delta;
                            }
                        }
                        frame::MAX_CONCURRENT_STREAMS => self.max_concurrent = value,
                        _ => {}
                    }
                }
                let mut out = Vec::new();
                frame::write_settings_ack(&mut out);
                let _ = self.try_write(&out);
            }
            frame::WINDOW_UPDATE => {
                let inc = i64::from(frame::read_u32(p) & 0x7fff_ffff);
                if head.stream == 0 {
                    self.send_conn += inc;
                } else if let Some(w) = self.send_windows.get_mut(&head.stream) {
                    *w += inc;
                }
            }
            frame::HEADERS => {
                let fragment = frame::unpadded(&head, p).to_vec();
                let end = head.has(frame::END_STREAM);
                self.block = Some((head.stream, end, fragment));
                if head.has(frame::END_HEADERS) {
                    self.finish_block();
                }
            }
            frame::CONTINUATION => {
                let block = self.block.as_mut().expect("CONTINUATION after HEADERS");
                assert_eq!(block.0, head.stream);
                block.2.extend_from_slice(p);
                if head.has(frame::END_HEADERS) {
                    self.finish_block();
                }
            }
            frame::DATA => {
                let reply = self.replies.entry(head.stream).or_default();
                assert!(reply.status >= 200, "DATA before the response head");
                assert!(!reply.done, "DATA after END_STREAM");
                reply.body.extend_from_slice(frame::unpadded(&head, p));
                if head.has(frame::END_STREAM) {
                    reply.done = true;
                }
                self.conn_window -= p.len() as i64;
                assert!(
                    self.conn_window >= 0,
                    "the server overran the connection window"
                );
                if self.auto_window && !p.is_empty() {
                    let mut out = Vec::new();
                    frame::write_window_update(&mut out, 0, p.len() as u32);
                    if !head.has(frame::END_STREAM) {
                        frame::write_window_update(&mut out, head.stream, p.len() as u32);
                    }
                    self.conn_window += p.len() as i64;
                    let _ = self.try_write(&out);
                }
            }
            frame::RST_STREAM => {
                self.resets.insert(head.stream, frame::read_u32(p));
            }
            frame::GOAWAY => {
                let last = frame::read_u32(p) & 0x7fff_ffff;
                let code = frame::read_u32(&p[4..]);
                let debug = String::from_utf8_lossy(&p[8..]).into_owned();
                self.goaway = Some((last, code, debug));
            }
            frame::PING if !head.has(frame::ACK) => {
                let mut out = Vec::new();
                frame::write_ping(&mut out, true, p);
                let _ = self.try_write(&out);
            }
            _ => {}
        }
        Some(f)
    }

    fn finish_block(&mut self) {
        let (stream, end, block) = self.block.take().unwrap();
        let mut fields = Vec::new();
        self.decoder
            .decode(&block, |n, v| {
                fields.push((
                    String::from_utf8(n.to_vec()).unwrap(),
                    String::from_utf8_lossy(v).into_owned(),
                ))
            })
            .expect("the server's header block decodes");
        let reply = self.replies.entry(stream).or_default();
        let status: Option<u16> = fields
            .iter()
            .find(|(n, _)| n == ":status")
            .map(|(_, v)| v.parse().unwrap());
        match status {
            // A 1xx: interim.
            Some(status) if status < 200 => {
                reply.headers.push((":interim".into(), status.to_string()));
            }
            Some(status) => {
                reply.status = status;
                reply.headers.extend(fields);
            }
            None => panic!("a header block without :status"),
        }
        if end {
            reply.done = true;
        }
    }

    fn read_frame(&mut self) -> Option<Frame> {
        loop {
            if self.buf.len() >= frame::HEAD_LEN {
                let head = Head::parse(&self.buf);
                if self.buf.len() >= frame::HEAD_LEN + head.len {
                    let payload = self.buf[frame::HEAD_LEN..frame::HEAD_LEN + head.len].to_vec();
                    self.buf.drain(..frame::HEAD_LEN + head.len);
                    return Some(Frame { head, payload });
                }
            }
            let mut chunk = [0; 65536];
            match self.stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::ConnectionReset => return None,
                Err(e) => panic!("reading: {e}"),
            }
        }
    }

    /// Reads until the answer on stream `id` is complete.
    fn reply(&mut self, id: u32) -> Result<Reply, Ended> {
        loop {
            if self.replies.get(&id).is_some_and(|r| r.done) {
                return Ok(self.replies.remove(&id).unwrap());
            }
            if let Some(&code) = self.resets.get(&id) {
                return Err(Ended::Reset(code));
            }
            if let Some((last, code, debug)) = &self.goaway {
                if id > *last || *code != 0 {
                    return Err(Ended::GoAway(*code, debug.clone()));
                }
            }
            if self.frame().is_none() {
                return Err(Ended::Closed);
            }
        }
    }

    /// Reads until the server sends GOAWAY (or closes).
    fn goaway(&mut self) -> Ended {
        loop {
            if let Some((_, code, debug)) = &self.goaway {
                return Ended::GoAway(*code, debug.clone());
            }
            if self.frame().is_none() {
                return Ended::Closed;
            }
        }
    }

    /// Frames that arrive within `wait`.
    fn frames_within(&mut self, wait: Duration) -> Vec<Frame> {
        self.stream.set_read_timeout(Some(wait)).unwrap();
        let mut frames = Vec::new();
        loop {
            if self.buf.len() >= frame::HEAD_LEN {
                let head = Head::parse(&self.buf);
                if self.buf.len() >= frame::HEAD_LEN + head.len {
                    frames.push(self.frame().unwrap());
                    continue;
                }
            }
            let mut chunk = [0; 65536];
            match self.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                Err(e) if e.kind() == ErrorKind::ConnectionReset => break,
                Err(e) => panic!("reading: {e}"),
            }
        }
        self.stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        frames
    }

    /// Takes in frames until `done`, which says what it saw when it fails.
    fn frames_until(&mut self, mut done: impl FnMut(&Self) -> Result<(), String>) {
        let until = Instant::now() + READ_TIMEOUT;
        while let Err(seen) = done(self) {
            assert!(Instant::now() < until, "waited in vain: {seen}");
            self.frames_within(Duration::from_millis(20));
        }
    }

    /// Waits for stream `id` to have a window of at least `least` bytes.
    fn window_of(&mut self, id: u32, least: i64) {
        self.frames_until(|c| match c.send_windows[&id] {
            window if window >= least => Ok(()),
            window => Err(format!("a window of {window} bytes")),
        });
    }

    /// Waits until the server has taken back the window streams start with.
    fn tight(&mut self) {
        self.frames_until(|c| match c.peer_initial {
            0 => Ok(()),
            window => Err(format!("streams start with {window} bytes")),
        });
    }
}

fn reason(code: u32) -> &'static str {
    Reason::from_u32(code).map_or("unknown", Reason::name)
}

// ------------------------------------------------------------------- tests

#[test]
fn serves_requests_with_and_without_bodies() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();

    let reply = c.request("GET", "/", &[], b"");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello");
    assert_eq!(reply.header("content-length"), Some("5"));
    assert!(reply.header("date").is_some());

    // A body over several DATA frames, and one larger than a window.
    let id = c.open("POST", "/echo", &[], false);
    c.send_body(id, b"one ", false);
    c.send_body(id, b"two ", false);
    c.send_body(id, b"three", true);
    assert_eq!(c.reply(id).unwrap().text(), "one two three");
    let big = pattern(700_000);
    assert_eq!(c.request("PUT", "/echo", &[], &big).body, big);

    // HEAD: the head of the GET, and no DATA.
    let reply = c.request("HEAD", "/", &[], b"");
    assert_eq!(
        (reply.status, reply.header("content-length")),
        (200, Some("5"))
    );
    assert!(reply.body.is_empty());

    // What the handler sees: an HTTP/2 request, `host` from :authority,
    // the cookies joined again.
    let reply = c.request(
        "GET",
        "/info?q=1",
        &[("cookie", "a=1"), ("x-a", "b"), ("cookie", "c=2")],
        b"",
    );
    assert_eq!(
        reply.text(),
        "GET /info Some(\"q=1\") HTTP/2 host=example.com cookie=a=1; c=2 x-a=b"
    );
    assert_eq!(c.request("GET", "/nothing", &[], b"").status, 404);
}

#[test]
fn trailers_continue_streamed_answers_and_large_header_blocks() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();

    // A body followed by trailers.
    let id = c.open("POST", "/echo", &[("te", "trailers")], false);
    c.send_body(id, b"abc", false);
    let block = c.encode(&[("x-checksum", "1")]);
    c.send(
        frame::HEADERS,
        frame::END_HEADERS | frame::END_STREAM,
        id,
        &block,
    );
    assert_eq!(c.reply(id).unwrap().text(), "abc");

    // `expect: 100-continue` gets a 100 before the body is sent.
    let id = c.open(
        "POST",
        "/echo",
        &[("expect", "100-continue"), ("content-length", "3")],
        false,
    );
    loop {
        c.frame().unwrap();
        if c.replies.get(&id).is_some_and(|r| !r.headers.is_empty()) {
            break;
        }
    }
    assert_eq!(c.replies[&id].header(":interim"), Some("100"));
    c.send_body(id, b"xyz", true);
    assert_eq!(c.reply(id).unwrap().text(), "xyz");

    // A body produced piece by piece.
    let reply = c.request("GET", "/stream?n=50", &[], b"");
    assert_eq!(reply.body.len(), 50_000);
    assert!(reply.header("content-length").is_none());

    // A head larger than a frame goes out in CONTINUATION frames.
    let reply = c.request("GET", "/big-headers", &[], b"");
    assert_eq!(reply.header("x-big-39"), Some(&*"v".repeat(1000)));
    assert_eq!(reply.text(), "big");
}

#[test]
fn trailers_past_the_head_limit_matter_only_where_they_are_kept() {
    let server = TestServer::start(Server::new().max_head_size(1024));
    let mut c = server.client();
    let big = "v".repeat(2000);
    let with_trailers = |c: &mut Client, path: &str| {
        let id = c.open("POST", path, &[("te", "trailers")], false);
        c.send_body(id, b"abc", false);
        let block = c.encode(&[("x-big", big.as_str())]);
        c.send(
            frame::HEADERS,
            frame::END_HEADERS | frame::END_STREAM,
            id,
            &block,
        );
        c.reply(id)
    };
    // A body received whole drops its trailers, whatever their size.
    assert_eq!(with_trailers(&mut c, "/echo").unwrap().text(), "abc");
    // A body read as a stream keeps them for its handler, within the limit.
    assert_eq!(
        with_trailers(&mut c, "/pipe").unwrap_err(),
        Ended::Reset(Reason::Protocol as u32)
    );
    // The connection goes on.
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
}

/// The end of a body takes no window: it does not wait behind the data of
/// another stream for the connection's.
#[test]
fn a_body_ends_while_the_connection_window_is_used_up() {
    let server = TestServer::start(Server::new());
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 1 << 20)]);
    c.auto_window = false;
    let big = c.get("/bytes?n=100000");
    while c.conn_window > 0 {
        c.frame().expect("DATA");
    }
    let empty = c.get("/stream?n=0");
    let reply = c.reply(empty).unwrap();
    assert_eq!((reply.status, reply.body.len()), (200, 0));
    c.send(frame::WINDOW_UPDATE, 0, 0, &(1u32 << 20).to_be_bytes());
    c.conn_window += 1 << 20;
    assert_eq!(c.reply(big).unwrap().body, pattern(100_000));
}

/// A handler that is woken again each time it is polled (one that computes
/// in slices, with `yield_now` between them) holds up neither the frames
/// received nor the answers of the other streams.
#[test]
fn a_handler_that_never_rests_does_not_hold_up_the_others() {
    let mut server = TestServer::start(Server::new());
    let mut c = server.client();
    let spins = c.get("/spin");
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
    // Nor a shutdown: the client hears of it at once.
    server.handle.shutdown();
    while c.goaway.is_none() {
        c.frame().expect("a GOAWAY");
    }
    server.state.released.store(true, Ordering::SeqCst);
    assert_eq!(c.reply(spins).unwrap().text(), "spun");
    server.stop();
}

#[test]
fn responses_follow_the_clients_flow_control() {
    let server = TestServer::start(Server::new());
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 1000)]);
    c.auto_window = false;
    let id = c.get("/bytes?n=300000");
    let mut window = 1000i64;
    let mut received = 0;
    loop {
        let f = c.frame().unwrap();
        if f.head.kind == frame::DATA && f.head.stream == id {
            received += f.payload.len();
            window -= f.payload.len() as i64;
            assert!(window >= 0, "the server sent past the stream window");
            if f.head.has(frame::END_STREAM) {
                break;
            }
            if window == 0 {
                // Nothing more until the window opens.
                let more = c.frames_within(Duration::from_millis(50));
                assert!(more.iter().all(|f| f.head.kind != frame::DATA), "{more:?}");
                let mut out = Vec::new();
                frame::write_window_update(&mut out, id, 40_000);
                frame::write_window_update(&mut out, 0, 40_000);
                c.conn_window += 40_000;
                c.write(&out);
                window += 40_000;
            }
        }
    }
    assert_eq!(received, 300_000);
    assert_eq!(c.replies[&id].body, pattern(300_000));
}

#[test]
fn initial_window_size_moves_the_stream_windows_once_per_frame() {
    let server = TestServer::start(Server::new());
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    c.auto_window = false;
    let id = c.get("/bytes?n=5000");
    let sent = |frames: Vec<Frame>| -> usize {
        frames
            .iter()
            .filter(|f| f.head.kind == frame::DATA && f.head.stream == id)
            .map(|f| f.payload.len())
            .sum()
    };
    assert_eq!(sent(c.frames_within(Duration::from_millis(100))), 0);
    // Several values in one frame: the last one counts.
    let mut out = Vec::new();
    frame::write_settings(
        &mut out,
        &[
            (frame::INITIAL_WINDOW_SIZE, 100_000),
            (frame::INITIAL_WINDOW_SIZE, 0),
            (frame::INITIAL_WINDOW_SIZE, 1000),
        ],
    );
    c.write(&out);
    assert_eq!(sent(c.frames_within(Duration::from_millis(300))), 1000);
    // The rest, so that the stream ends.
    let mut out = Vec::new();
    frame::write_settings(&mut out, &[(frame::INITIAL_WINDOW_SIZE, 65_535)]);
    c.write(&out);
    assert_eq!(sent(c.frames_within(Duration::from_millis(300))), 4000);

    // A value that takes a window past 2^31-1 is an error even when a later
    // one in the same frame would bring it back.
    let mut d = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    let id = d.get("/sleep?ms=3000");
    let mut out = Vec::new();
    frame::write_window_update(&mut out, id, frame::MAX_WINDOW as u32);
    frame::write_settings(
        &mut out,
        &[
            (frame::INITIAL_WINDOW_SIZE, 10),
            (frame::INITIAL_WINDOW_SIZE, 0),
        ],
    );
    d.write(&out);
    match d.goaway() {
        Ended::GoAway(code, _) => assert_eq!(reason(code), "FLOW_CONTROL_ERROR"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn settings_frames_full_of_window_sizes_cost_one_pass_over_the_streams() {
    let server = TestServer::start(Server::new());
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    c.auto_window = false;
    // 100 streams wait on their windows, then come SETTINGS frames of the
    // largest size, each holding 2,730 window sizes. Applying each one to
    // every stream was 273,000 stream updates per frame.
    for _ in 0..100 {
        c.get("/bytes?n=5000");
    }
    c.frames_within(Duration::from_millis(100));
    let entries = vec![(frame::INITIAL_WINDOW_SIZE, 0); frame::DEFAULT_FRAME_SIZE / 6];
    let mut out = Vec::new();
    for _ in 0..600 {
        frame::write_settings(&mut out, &entries);
    }
    frame::write_ping(&mut out, false, b"measured");
    let before = super::server::WINDOW_MOVES.load(Ordering::SeqCst);
    c.write(&out);
    loop {
        let f = c.frame().expect("the connection stays open");
        if f.head.kind == frame::PING && f.head.has(frame::ACK) {
            break;
        }
    }
    // One move of each stream per frame: 60,000 (other tests running at the
    // same time add a few). It was 163,800,000, 8 s in a debug build.
    let moves = super::server::WINDOW_MOVES.load(Ordering::SeqCst) - before;
    assert!((60_000..1_000_000).contains(&moves), "{moves}");
    // Every stream gets the window to end.
    let mut out = Vec::new();
    frame::write_settings(&mut out, &[(frame::INITIAL_WINDOW_SIZE, 65_535)]);
    c.write(&out);
}

#[test]
fn bodies_held_by_a_connection_stay_within_a_budget() {
    // Bodies of up to 64 KiB: the budget is then 1 MiB. Every stream starts
    // with 256 KiB, which the connection's window bounds.
    let server = TestServer::start(Server::new().max_body_size(64 * 1024));
    let mut c = server.client();
    assert_eq!(c.peer_initial, 256 * 1024);
    let body = pattern(60_000);
    let mut ids = Vec::new();
    for _ in 0..100 {
        ids.push(c.open("POST", "/echo", &[("content-length", "60000")], false));
    }
    c.frames_within(Duration::from_millis(100));
    // No more than the budget. A hundred streams at full window would be
    // 25 MiB.
    let granted: i64 = ids.iter().map(|id| c.send_windows[id]).sum();
    assert!(
        c.send_conn.min(granted) <= 1 << 20,
        "{granted} bytes of window granted, {} on the connection",
        c.send_conn
    );
    // Sent in turn as the windows allow, every body gets through.
    for &id in &ids {
        c.send_body(id, &body, true);
    }
    for &id in &ids {
        assert_eq!(c.reply(id).unwrap().body, body);
    }
}

#[test]
fn streams_opened_before_our_settings_are_acknowledged_share_the_budget() {
    // A first flight of more bodies than the budget holds: none is refused,
    // and the client may not send more of them than the budget.
    let server = TestServer::start(Server::new());
    let mut c = Client::connect(server.addr);
    let mut out = PREFACE.to_vec();
    frame::write_settings(&mut out, &[]);
    c.write(&out);
    let ids: Vec<u32> = (0..30)
        .map(|_| c.open("POST", "/echo", &[("content-length", "60000")], false))
        .collect();
    c.frames_within(Duration::from_millis(200));
    assert!(c.resets.is_empty(), "{:?}", c.resets);
    assert!(c.send_conn <= 1 << 20, "{}", c.send_conn);
    let body = pattern(60_000);
    for &id in &ids {
        c.send_body(id, &body, true);
    }
    for &id in &ids {
        assert_eq!(c.reply(id).unwrap().body, body);
    }
    assert_eq!(c.request("POST", "/echo", &[], &body).body, body);
}

#[test]
fn responses_a_client_does_not_take_stay_within_a_budget() {
    let server = TestServer::start(Server::new());
    // The client takes nothing: each 1 MiB answer is held until it does.
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    c.auto_window = false;
    let ids: Vec<u32> = (0..20).map(|_| c.get("/bytes?n=1048576")).collect();
    let started = || server.state.started.load(Ordering::SeqCst);
    let answered = || server.state.answered.load(Ordering::SeqCst);
    // The first answer fills the budget: the other handlers wait.
    wait_until("the first handler", || started() == 1);
    c.frames_within(Duration::from_millis(200));
    assert_eq!(started(), 1);

    // Handlers that were already running when the budget filled up wait
    // too, instead of adding their answers.
    let mut d = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    d.auto_window = false;
    let waiting: Vec<u32> = (0..20)
        .map(|_| d.get("/sleep-bytes?ms=50&n=1048576"))
        .collect();
    // They all start (this connection holds nothing yet); the first to
    // wake from its sleep answers and fills the budget.
    wait_until("20 handlers and one answer", || {
        started() == 21 && answered() == 2
    });
    d.frames_within(Duration::from_millis(300));
    assert_eq!((started(), answered()), (21, 2));
    // Given up on: the handlers are dropped. (Between two of the resets,
    // a waiting handler may get to answer.)
    let mut out = Vec::new();
    for id in waiting {
        frame::write_rst(&mut out, id, Reason::Cancel);
    }
    d.write(&out);

    // As the client takes the answers, the others are made and sent in
    // turn, and every one arrives whole.
    c.auto_window = true;
    let mut out = Vec::new();
    frame::write_settings(&mut out, &[(frame::INITIAL_WINDOW_SIZE, 1 << 20)]);
    frame::write_window_update(&mut out, 0, 30 << 20);
    c.conn_window += 30 << 20;
    c.write(&out);
    for &id in &ids {
        let reply = c.reply(id).unwrap();
        assert_eq!(reply.body, pattern(1 << 20));
    }
}

#[test]
fn a_handler_panic_ends_its_stream_only() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let slow = c.get("/sleep?ms=300");
    let panics = c.get("/panic?ms=50");
    let deciding = c.open("POST", "/panic-deciding", &[("content-length", "5")], false);
    c.send_body(deciding, b"hello", true);
    let reply = c.reply(panics).unwrap();
    assert_eq!(reply.status, 500);
    assert_eq!(reply.header("content-length"), Some("0"));
    assert_eq!(c.reply(deciding).unwrap().status, 500);
    // The other stream, and the connection, go on.
    assert_eq!(c.reply(slow).unwrap().text(), "slept");
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
    assert!(c.goaway.is_none(), "{:?}", c.goaway);
}

#[test]
fn a_streamed_body_gets_window_only_as_the_handler_reads() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let id = c.open("POST", "/pipe-slow", &[], false);
    let body = pattern(2 << 20);
    // Send until the windows close.
    let mut sent = 0;
    loop {
        c.frames_within(Duration::from_millis(30));
        let window = c.send_conn.min(c.send_windows[&id]).max(0) as usize;
        if window == 0 {
            break;
        }
        let n = window.min(frame::DEFAULT_FRAME_SIZE);
        c.send(frame::DATA, 0, id, &body[sent..sent + n]);
        c.send_conn -= n as i64;
        *c.send_windows.get_mut(&id).unwrap() -= n as i64;
        sent += n;
    }
    assert!(server.state.wait_for("read one piece"));
    assert!(
        sent <= 300 * 1024,
        "{sent} bytes sent to a handler that reads none"
    );
    server.state.released.store(true, Ordering::SeqCst);
    c.send_body(id, &body[sent..], true);
    assert_eq!(c.reply(id).unwrap().text(), format!("read {}", body.len()));
}

#[test]
fn every_streamed_body_that_is_read_gets_window() {
    // Long-lived streams whose handlers read as the data arrives, as with
    // gRPC: every one gets its window back.
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let ids: Vec<u32> = (0..16)
        .map(|_| c.open("POST", "/pipe", &[], false))
        .collect();
    c.frames_within(Duration::from_millis(100));
    let body = pattern(100_000);
    for &id in ids.iter().rev() {
        c.send_body(id, &body, false);
    }
    c.frames_until(|c| {
        let granted: i64 = ids.iter().map(|id| c.send_windows[id].max(0)).sum();
        if granted >= 16 * 128 * 1024 {
            return Ok(());
        }
        Err(format!("{granted} bytes on the streams"))
    });
    // The client may still not send more than the budget holds.
    assert!(c.send_conn <= 1 << 20, "{} on the connection", c.send_conn);
    for &id in &ids {
        c.send_body(id, &body, true);
        assert_eq!(c.reply(id).unwrap().text(), "read 200000");
    }
}

#[test]
fn a_body_that_fits_the_first_window_needs_no_round_trip() {
    // The second request of a connection, when the client knows our
    // SETTINGS: its body goes out in full with its head.
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let body = pattern(250_000);
    for path in ["/echo", "/pipe"] {
        c.request("GET", "/", &[], b"");
        let id = c.open("POST", path, &[("content-length", "250000")], false);
        assert!(c.send_windows[&id] >= 250_000, "{}", c.send_windows[&id]);
        c.send_body(id, &body, true);
        assert_eq!(c.reply(id).unwrap().status, 200);
    }
}

#[test]
fn a_body_alone_on_its_connection_gets_a_wide_window() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    // Received in full: as long as it says it is, at once.
    let body = pattern(1 << 20);
    let id = c.open("POST", "/echo", &[("content-length", "1048576")], false);
    c.window_of(id, 900_000);
    c.send_body(id, &body, true);
    c.conn_window += 1 << 20;
    assert_eq!(c.reply(id).unwrap().body, body);
    // Read as a stream: once its handler has shown that it reads.
    let id = c.open("POST", "/pipe", &[], false);
    c.frames_within(Duration::from_millis(100));
    assert!(c.send_windows[&id] <= 256 * 1024);
    for _ in 0..4 {
        c.send_body(id, &body[..100_000], false);
    }
    c.window_of(id, 700_000);
    // Another body beside it: what it uses of that does not come back.
    let beside = c.open("POST", "/pipe", &[], false);
    c.send_body(id, &body[..900_000], false);
    c.frames_within(Duration::from_millis(100));
    assert!(c.send_windows[&id] <= 256 * 1024, "{}", c.send_windows[&id]);
    c.send_body(beside, b"x", true);
    c.send_body(id, b"", true);
    assert_eq!(c.reply(beside).unwrap().text(), "read 1");
    assert_eq!(c.reply(id).unwrap().text(), "read 1300000");
}

#[test]
fn bodies_side_by_side_make_the_connection_tight() {
    // A client that sends what the windows allow on a hundred streams, and
    // completes none of the bodies: the first one with a wide window, which
    // it leaves unused.
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let first = c.open("POST", "/echo", &[("content-length", "1048576")], false);
    c.window_of(first, 900_000);
    let ids: Vec<u32> = (1..100)
        .map(|_| c.open("POST", "/echo", &[("content-length", "200000")], false))
        .collect();
    let body = pattern(1 << 20);
    let mut sent: HashMap<u32, usize> = ids.iter().map(|&id| (id, 0)).collect();
    let until = Instant::now() + READ_TIMEOUT;
    while Instant::now() < until {
        let before: usize = sent.values().sum();
        for &id in &ids {
            let window = c.send_conn.min(c.send_windows[&id]).max(0) as usize;
            let n = window.min(199_999 - sent[&id]);
            if n > 0 {
                c.send_body(id, &body[..n], false);
                *sent.get_mut(&id).unwrap() += n;
            }
        }
        c.frames_within(Duration::from_millis(20));
        // A slow server may leave a round without a window before it has
        // even seen all the bodies.
        if sent.values().sum::<usize>() == before && c.peer_initial == 0 {
            break;
        }
    }
    assert_eq!(c.peer_initial, 0);
    let received: usize = sent.values().sum();
    let open: i64 = c.send_windows.values().map(|w| (*w).max(0)).sum();
    let held = received as i64 + open.min(c.send_conn);
    // The budget, as long as the connection's window was the bound; then the
    // first body, which always goes on. 6.4 MiB if the connection's window
    // had come back at once.
    let bound = (1 << 20) + (1 << 20);
    assert!(
        held <= bound,
        "{received} bytes held, {held} with the windows"
    );
    // The first body can go on, and once it is in the others follow in turn.
    c.send_body(first, &body, true);
    assert_eq!(c.reply(first).unwrap().status, 200);
    for &id in &ids {
        c.send_body(id, &body[..200_000 - sent[&id]], true);
        assert_eq!(c.reply(id).unwrap().status, 200, "{id}");
    }
    assert!(c.resets.is_empty(), "{:?}", c.resets);
}

#[test]
fn a_streamed_body_goes_on_beside_bodies_that_never_end() {
    // Bodies buffered whole take the budget and stay incomplete: the
    // connection is tight. A body its handler reads still gets a share.
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let body = pattern(256 * 1024);
    let stuck: Vec<u32> = (0..4)
        .map(|_| {
            let id = c.open("POST", "/echo", &[("content-length", "300000")], false);
            c.send_body(id, &body, false);
            id
        })
        .collect();
    c.tight();
    let ids: Vec<u32> = (0..8)
        .map(|_| c.open("POST", "/pipe", &[], false))
        .collect();
    for &id in &ids {
        c.send_body(id, &body[..100_000], true);
        assert_eq!(c.reply(id).unwrap().text(), "read 100000");
    }
    // An ordinary request too: one that ends makes room for its body.
    c.send_body(stuck[0], &body[..300_000 - body.len()], true);
    assert_eq!(c.reply(stuck[0]).unwrap().status, 200);
    assert_eq!(
        c.request("POST", "/echo", &[], &body[..100_000]).body,
        body[..100_000]
    );
}

#[test]
fn bodies_buffered_whole_stay_within_the_budget() {
    // Bodies the server buffers before their handlers run hold what they
    // received until the handler takes it, so they get no window beyond
    // the budget, unlike streamed bodies whose handlers read as they go.
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let ids: Vec<u32> = (0..16)
        .map(|_| c.open("POST", "/echo", &[], false))
        .collect();
    c.frames_within(Duration::from_millis(100));
    let body = pattern(100_000);
    let mut sent: HashMap<u32, usize> = ids.iter().map(|&id| (id, 0)).collect();
    // Each stream sends what its window allows, again and again, so that
    // any window given back is used too, until no window is left.
    for _ in 0..100 {
        let before: usize = sent.values().sum();
        for &id in ids.iter().rev() {
            let window = c.send_conn.min(c.send_windows[&id]).max(0) as usize;
            let n = window.min(body.len() - sent[&id]);
            if n > 0 {
                c.send_body(id, &body[sent[&id]..sent[&id] + n], false);
                *sent.get_mut(&id).unwrap() += n;
            }
        }
        c.frames_within(Duration::from_millis(20));
        if sent.values().sum::<usize>() == before {
            break;
        }
    }
    // Received and still open to send: the budget, and the oldest body, which
    // always goes on: here it stops after 100,000 bytes, with a window of
    // 256 KiB open. How much of that is used depends on when the client
    // learns that the first windows are gone.
    let received: usize = sent.values().sum();
    let open: i64 = ids.iter().map(|id| c.send_windows[id].max(0)).sum();
    let held = received as i64 + open.min(c.send_conn);
    let bound = (1 << 20) + 100_000 + 256 * 1024;
    assert!(held <= bound, "{held} bytes held or granted");
    // Sent in turn as the windows allow, every body gets through.
    for &id in &ids {
        c.send_body(id, &body[sent[&id]..], true);
        assert_eq!(c.reply(id).unwrap().body, body);
    }
}

#[test]
fn streams_beyond_the_limit_are_refused() {
    let server = TestServer::start(Server::new().max_concurrent_streams(2));
    let mut c = server.client();
    assert_eq!(c.max_concurrent, 2);
    let a = c.get("/wait?a");
    let b = c.get("/wait?b");
    let refused = c.get("/wait?c");
    assert_eq!(
        c.reply(refused).unwrap_err(),
        Ended::Reset(Reason::RefusedStream as u32)
    );
    server.state.released.store(true, Ordering::SeqCst);
    assert_eq!(c.reply(a).unwrap().text(), "released");
    assert_eq!(c.reply(b).unwrap().text(), "released");
}

#[test]
fn near_the_memory_limit_new_streams_are_refused() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let id = c.get("/refuse-for-memory");
    assert_eq!(c.reply(id).unwrap().text(), "refusing");
    for _ in 0..3 {
        let id = c.get("/");
        assert_eq!(
            c.reply(id).unwrap_err(),
            Ended::Reset(Reason::RefusedStream as u32)
        );
    }
}

/// Set by the one test that asks for `/hog`, once it has seen what it waits
/// for: the tasks that keep the worker busy end.
static HOGGED_ENOUGH: AtomicBool = AtomicBool::new(false);

#[test]
fn an_overloaded_worker_refuses_part_of_the_new_streams() {
    let server = TestServer::start(Server::new().max_queue_delay(Duration::from_millis(5)));
    let mut c = server.client();
    // The worker stays busy until this test has seen a refusal, not for a
    // fixed time: how soon the server refuses goes by how many turns the
    // worker has had, and on a crowded machine those come slowly (#929).
    // After 20 seconds the check below fails the test.
    let hog = c.get("/hog?ms=20000");
    assert_eq!(c.reply(hog).unwrap().text(), "hogging");
    let (mut served, mut refused) = (0, 0);
    let start = Instant::now();
    loop {
        let busy = start.elapsed();
        if (refused > 0 && busy >= Duration::from_millis(1400)) || busy >= Duration::from_secs(20) {
            break;
        }
        let id = c.get("/");
        match c.reply(id) {
            Ok(reply) => {
                assert_eq!(reply.text(), "hello");
                served += 1;
            }
            Err(ended) => {
                assert_eq!(ended, Ended::Reset(Reason::RefusedStream as u32));
                refused += 1;
            }
        }
    }
    HOGGED_ENOUGH.store(true, Ordering::Relaxed);
    assert!(refused > 0, "served {served}, refused none");
    // Refusals are not resets the client caused: the connection goes on,
    // and once the worker keeps up again, every stream is served.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let id = c.get("/");
        if c.reply(id).is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "streams never served again"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_first_flight_past_the_stream_limit_is_refused_not_cut_off() {
    // Until the client has our SETTINGS, it cannot know the limit: 1,000
    // streams in its first flight get 900 refusals and 100 answers.
    let server = TestServer::start(Server::new());
    let first_flight = |c: &mut Client, out: &mut Vec<u8>| -> Vec<u32> {
        (0..1000)
            .map(|_| {
                let id = c.next_id;
                c.next_id += 2;
                let block = c.encode(&[
                    (":method", "GET"),
                    (":scheme", "http"),
                    (":path", "/wait"),
                    (":authority", "x"),
                ]);
                frame::write_headers(out, id, &block, true, frame::DEFAULT_FRAME_SIZE);
                id
            })
            .collect()
    };
    let mut c = Client::connect(server.addr);
    let mut out = PREFACE.to_vec();
    frame::write_settings(&mut out, &[]);
    let ids = first_flight(&mut c, &mut out);
    c.write(&out);
    while c.resets.len() < 900 && c.goaway.is_none() {
        c.frame().expect("the connection stays open");
    }
    assert!(c.goaway.is_none(), "{:?}", c.goaway);
    let refused = Reason::RefusedStream as u32;
    assert!(c.resets.values().all(|&code| code == refused));
    server.state.released.store(true, Ordering::SeqCst);
    let answers = ids
        .iter()
        .filter(|&&id| c.reply(id).is_ok_and(|r| r.text() == "released"))
        .count();
    assert_eq!(answers, 100);
    assert!(c.goaway.is_none(), "{:?}", c.goaway);

    // Once our SETTINGS are acknowledged, opening past the limit breaks the
    // protocol, and many such streams end the connection.
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let mut out = Vec::new();
    first_flight(&mut c, &mut out);
    c.try_write(&out);
    match c.goaway() {
        Ended::GoAway(code, debug) => {
            assert_eq!(reason(code), "ENHANCE_YOUR_CALM");
            assert!(debug.starts_with("GIONG-E1116"), "{debug}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_reset_drops_the_handler_at_once() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let id = c.get("/wait?cancelled");
    let mut started = Instant::now();
    while server.state.started.load(Ordering::SeqCst) == 0 {
        assert!(started.elapsed() < Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(1));
    }
    started = Instant::now();
    c.send(
        frame::RST_STREAM,
        0,
        id,
        &(Reason::Cancel as u32).to_be_bytes(),
    );
    assert!(server.state.wait_for("dropped cancelled"));
    assert!(started.elapsed() < Duration::from_millis(500));
    // The connection goes on.
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
}

#[test]
fn rapid_resets_end_the_connection() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let mut out = Vec::new();
    for _ in 0..1000 {
        let id = c.next_id;
        c.next_id += 2;
        let block = c.encode(&[
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/wait"),
            (":authority", "x"),
        ]);
        frame::write_headers(&mut out, id, &block, true, frame::DEFAULT_FRAME_SIZE);
        frame::write_rst(&mut out, id, Reason::Cancel);
    }
    c.try_write(&out);
    match c.goaway() {
        Ended::GoAway(code, debug) => {
            assert_eq!(reason(code), "ENHANCE_YOUR_CALM");
            assert!(debug.starts_with("GIONG-E1116"), "{debug}");
        }
        other => panic!("{other:?}"),
    }
    // Far fewer handlers ran than streams were opened.
    assert!(server.state.started.load(Ordering::SeqCst) <= 300);
}

/// Opens `streams` streams and cancels each at once, in one write.
fn open_and_cancel(c: &mut Client, streams: usize) {
    let mut out = Vec::new();
    for _ in 0..streams {
        let id = c.next_id;
        c.next_id += 2;
        let block = c.encode(&[
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/wait"),
            (":authority", "x"),
        ]);
        frame::write_headers(&mut out, id, &block, true, frame::DEFAULT_FRAME_SIZE);
        frame::write_rst(&mut out, id, Reason::Cancel);
    }
    c.try_write(&out);
}

#[test]
fn a_listener_of_proxies_takes_the_resets_it_is_set_for() {
    // A proxy that ends every stream with a reset (Envoy to an external
    // processor): ten times what the default allows, and the connection
    // goes on.
    let server = TestServer::start(Server::new().max_stream_resets(100_000));
    let mut c = server.client();
    open_and_cancel(&mut c, 2000);
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
}

#[test]
fn the_reset_limit_set_is_the_one_kept() {
    // Two at once for a limit of one a second: the third ends it.
    let server = TestServer::start(Server::new().max_stream_resets(1));
    let mut c = server.client();
    open_and_cancel(&mut c, 3);
    match c.goaway() {
        Ended::GoAway(code, debug) => {
            assert_eq!(reason(code), "ENHANCE_YOUR_CALM");
            assert!(debug.starts_with("GIONG-E1116"), "{debug}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn floods_of_frames_that_do_no_work_end_the_connection() {
    let server = TestServer::start(Server::new());
    type Write = fn(&mut Vec<u8>);
    let floods: [(&str, Write); 4] = [
        ("PING", |out| frame::write_ping(out, false, &[0; 8])),
        ("SETTINGS", |out| frame::write_settings(out, &[])),
        ("WINDOW_UPDATE", |out| frame::write_window_update(out, 0, 1)),
        ("PRIORITY", |out| {
            frame::write_head(out, 5, frame::PRIORITY, 0, 1001);
            out.extend_from_slice(&[0, 0, 0, 3, 16]);
        }),
    ];
    for (name, write) in floods {
        let mut c = server.client();
        let mut out = Vec::new();
        for _ in 0..3000 {
            write(&mut out);
        }
        c.try_write(&out);
        match c.goaway() {
            Ended::GoAway(code, debug) => {
                assert_eq!(reason(code), "ENHANCE_YOUR_CALM", "{name}");
                assert!(debug.starts_with("GIONG-E1117"), "{name}: {debug}");
            }
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn window_updates_for_data_already_sent_are_not_a_flood() {
    let server = TestServer::start(Server::new());
    // Windows so wide that the server sends each answer at once. The client
    // gives window back in fifths of every DATA frame (Go's net/http does
    // it for every 4 KiB it reads), on the stream and on the connection,
    // and only when the answer is complete: each of its WINDOW_UPDATEs then
    // finds nothing left to send, and its stream closed. That is a client
    // reading a fast download, not a flood, however many frames it comes
    // to.
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 1 << 30)]);
    c.auto_window = false;
    let mut out = Vec::new();
    frame::write_window_update(&mut out, 0, 1 << 30);
    c.conn_window += 1 << 30;
    c.write(&out);
    let mut updates = 0;
    for _ in 0..10 {
        let id = c.get("/bytes?n=1048576");
        let mut out = Vec::new();
        loop {
            let f = c.frame().unwrap();
            assert_ne!(f.head.kind, frame::GOAWAY, "after {updates} WINDOW_UPDATEs");
            if f.head.kind != frame::DATA || f.payload.is_empty() {
                continue;
            }
            let n = f.payload.len() as u32;
            assert!(n >= 5, "{n}");
            for part in 0..5 {
                let piece = if part < 4 { n / 5 } else { n - 4 * (n / 5) };
                frame::write_window_update(&mut out, 0, piece);
                frame::write_window_update(&mut out, id, piece);
            }
            c.conn_window += i64::from(n);
            updates += 10;
            if f.head.has(frame::END_STREAM) {
                break;
            }
        }
        assert_eq!(c.reply(id).unwrap().body, pattern(1 << 20));
        c.write(&out);
    }
    // Several times the budget for frames that do no work.
    assert!(updates > 5000, "{updates}");
    assert_eq!(c.request("GET", "/", &[], b"").status, 200);

    // What comes on top of that is a flood, as before.
    let mut out = Vec::new();
    for _ in 0..3000 {
        frame::write_window_update(&mut out, 0, 1);
    }
    c.try_write(&out);
    match c.goaway() {
        Ended::GoAway(code, debug) => {
            assert_eq!(reason(code), "ENHANCE_YOUR_CALM");
            assert!(debug.starts_with("GIONG-E1117"), "{debug}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn continuation_floods_end_the_connection() {
    let server = TestServer::start(Server::new());

    // Empty CONTINUATION frames, without end.
    let mut c = server.client();
    let block = c.encode(&[(":method", "GET"), (":scheme", "http"), (":path", "/")]);
    let mut out = Vec::new();
    frame::write_head(&mut out, block.len(), frame::HEADERS, 0, 1);
    out.extend_from_slice(&block);
    for _ in 0..3000 {
        frame::write_head(&mut out, 0, frame::CONTINUATION, 0, 1);
    }
    c.try_write(&out);
    match c.goaway() {
        Ended::GoAway(_, debug) => assert!(debug.starts_with("GIONG-E1117"), "{debug}"),
        other => panic!("{other:?}"),
    }

    // CONTINUATION frames that never end the block.
    let mut c = server.client();
    let mut out = Vec::new();
    frame::write_head(&mut out, block.len(), frame::HEADERS, 0, 1);
    out.extend_from_slice(&block);
    for _ in 0..100 {
        frame::write_head(&mut out, 4096, frame::CONTINUATION, 0, 1);
        out.extend_from_slice(&[0x40; 4096]);
    }
    c.try_write(&out);
    match c.goaway() {
        Ended::GoAway(code, debug) => {
            assert_eq!(reason(code), "ENHANCE_YOUR_CALM");
            assert!(debug.starts_with("GIONG-E1118"), "{debug}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_header_list_that_decodes_too_large_gets_431() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let value = "a".repeat(4000);
    // Enters the dynamic table on the way.
    let reply = c.request("GET", "/", &[("x-bomb", &value)], b"");
    assert_eq!(reply.status, 200);
    // A few bytes on the wire for each copy, 4 KB once decoded.
    let copies: Vec<(&str, &str)> = (0..100).map(|_| ("x-bomb", &*value)).collect();
    let id = c.open("GET", "/", &copies, true);
    assert_eq!(c.reply(id).unwrap().status, 431);
    assert_eq!(c.request("GET", "/", &[], b"").status, 200);
}

#[test]
fn malformed_requests_are_reset_and_the_connection_goes_on() {
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    for extra in [
        &[("X-Upper", "1")][..],
        &[("connection", "keep-alive")],
        &[("te", "gzip")],
        &[(":protocol", "x")],
    ] {
        let id = c.open("GET", "/", extra, true);
        assert_eq!(
            c.reply(id).unwrap_err(),
            Ended::Reset(Reason::Protocol as u32),
            "{extra:?}"
        );
    }
    // A body longer than its content-length.
    let id = c.open("POST", "/echo", &[("content-length", "2")], false);
    c.send_body(id, b"abc", true);
    assert_eq!(
        c.reply(id).unwrap_err(),
        Ended::Reset(Reason::Protocol as u32)
    );
    assert_eq!(c.request("GET", "/", &[], b"").status, 200);
}

#[test]
fn after_the_client_closes_answers_its_window_holds_back_are_reset() {
    // A write timeout longer than the client's read timeout: only a reset
    // that does not wait for it gets through.
    let server = TestServer::start(Server::new().write_timeout(Duration::from_secs(600)));
    // Its window holds the answer back; then the client closes its side,
    // after which it can send no more window: the stream is reset at once
    // instead of after the write timeout, and the connection ends.
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    c.auto_window = false;
    let id = c.get("/bytes?n=5000");
    c.frames_within(Duration::from_millis(100));
    c.stream.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(
        c.reply(id).unwrap_err(),
        Ended::Reset(Reason::Cancel as u32)
    );
    while c.frame().is_some() {}

    // An answer the window lets through still arrives after a half-close.
    let mut c = server.client();
    let id = c.get("/bytes?n=5000");
    c.stream.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(c.reply(id).unwrap().body, pattern(5000));
}

/// A client that closes its side may still read; one that is gone does not,
/// and the producer of a quiet response hears of it.
#[test]
fn a_quiet_response_ends_when_its_client_is_gone() {
    let server = TestServer::start(Server::new().write_timeout(Duration::from_millis(100)));
    let mut gone = server.client();
    gone.get("/quiet");
    wait_until("the response", || server.state.logged("quiet"));
    // Read to the last byte, so that closing sends an end and no reset.
    while gone.replies.is_empty() {
        gone.frame().expect("the head");
    }
    let mut stays = server.client();
    let id = stays.open("GET", "/wait?stays", &[], true);
    stays.stream.shutdown(std::net::Shutdown::Write).unwrap();
    drop(gone);
    wait_until("the producer to hear of it", || {
        server.state.logged("hung up")
    });
    // The other one still gets its answer.
    server.state.released.store(true, Ordering::SeqCst);
    assert_eq!(stays.reply(id).unwrap().text(), "released");
}

#[test]
fn a_client_that_stops_reading_loses_its_stream() {
    let server = TestServer::start(Server::new().write_timeout(Duration::from_millis(200)));
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 0)]);
    let id = c.get("/bytes?n=1000");
    let start = Instant::now();
    assert_eq!(
        c.reply(id).unwrap_err(),
        Ended::Reset(Reason::Cancel as u32)
    );
    assert!(start.elapsed() >= Duration::from_millis(150));
}

/// A client whose windows are wider than any answer, so that its socket
/// alone holds one back, and which has asked for `len` bytes.
fn wide_open(server: &TestServer, len: usize) -> Client {
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 1 << 30)]);
    let mut wide = Vec::new();
    frame::write_window_update(&mut wide, 0, 1 << 30);
    c.stream.write_all(&wide).unwrap();
    c.get(&format!("/bytes?n={len}"));
    c
}

/// A client that takes nothing is let go, though its flow control would let
/// all of the answer go out.
#[test]
fn a_client_that_takes_nothing_loses_its_connection() {
    let timeout = Duration::from_secs(1);
    let server = TestServer::start(Server::new().write_timeout(timeout));
    let tasks = || {
        let (tx, rx) = mpsc::channel();
        drop(server.handle.spawn_on(0, move || async move {
            let _ = tx.send(giong::observe::snapshot().tasks);
        }));
        rx.recv_timeout(READ_TIMEOUT).unwrap()
    };
    let before = tasks();
    let start = Instant::now();
    let _c = wide_open(&server, 12 << 20);
    assert!(tasks() > before, "the connection has a task");
    wait_until("the connection to be dropped", || tasks() == before);
    let took = start.elapsed();
    assert!(took >= timeout && took < 30 * timeout, "{took:?}");
}

/// A client that takes a little all the time gets its answer whole.
#[cfg(target_os = "linux")]
#[test]
fn a_client_that_takes_a_little_all_the_time_keeps_its_connection() {
    const LEN: usize = 6 << 20;
    let timeout = Duration::from_millis(1500);
    let server = TestServer::start(Server::new().write_timeout(timeout));
    crate::slow_reader::gets_it_whole(timeout, LEN, || wide_open(&server, LEN).stream);
}

#[test]
fn idle_connections_get_a_goaway() {
    let server = TestServer::start(Server::new().idle_timeout(Duration::from_millis(100)));
    let mut c = server.client();
    assert_eq!(c.request("GET", "/", &[], b"").status, 200);
    assert_eq!(c.goaway(), Ended::GoAway(0, String::new()));
    assert!(c.read_frame().is_none());
}

#[test]
fn shutdown_lets_open_streams_finish() {
    let mut server = TestServer::start(Server::new());
    let mut c = server.client();
    let id = c.get("/sleep?ms=200");
    while server.state.started.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    server.handle.shutdown();
    assert_eq!(c.reply(id).unwrap().text(), "slept");
    // The GOAWAY usually comes first, but it may follow the answer: when the
    // worker runs again only as the handler's sleep ends (a slow runner), it
    // sees the shutdown and the handler's wake in the same turn, and the
    // connection answers first (RFC 9113 allows either order).
    assert_eq!(c.goaway(), Ended::GoAway(0, String::new()));
    let (last, _, _) = c.goaway.clone().unwrap();
    assert_eq!(last, id);
    assert!(c.read_frame().is_none());
    server.stop();
}

#[test]
fn http1_and_http2_share_a_port() {
    let server = TestServer::start(Server::new());
    let mut h1 = TcpStream::connect(server.addr).unwrap();
    h1.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    h1.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n") && answer.ends_with("hello"));
    let mut c = server.client();
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");

    // Turned off, the preface is just a malformed HTTP/1.1 request; the
    // same with only prior knowledge turned off.
    for server in [
        Server::new().http2(false),
        Server::new().http2_prior_knowledge(false),
    ] {
        let server = TestServer::start(server);
        let mut c = Client::connect(server.addr);
        c.write(PREFACE);
        let mut answer = String::new();
        c.stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 505 "), "{answer}");
    }
}

#[test]
fn file_bodies_are_read_in_pieces_and_a_short_file_resets_its_stream() {
    let data = pattern(1_000_003);
    std::fs::write(file_path(), &data).unwrap();
    let server = TestServer::start(Server::new());
    let mut c = server.client();
    let reply = c.request("GET", "/file", &[], b"");
    assert_eq!(reply.header("content-length"), Some("1000003"));
    assert!(reply.body == data);
    let reply = c.request("GET", "/file-range", &[], b"");
    assert_eq!(reply.header("content-length"), Some("1000"));
    assert!(reply.body == data[100..1100]);
    let reply = c.request("HEAD", "/file", &[], b"");
    assert_eq!(reply.header("content-length"), Some("1000003"));
    assert!(reply.body.is_empty());

    // The file ends before the length its head announced: what it had,
    // then a reset; the connection carries on.
    let id = c.get("/file-short");
    assert_eq!(
        c.reply(id).unwrap_err(),
        Ended::Reset(Reason::Internal as u32)
    );
    assert!(c.replies.get(&id).is_some_and(|r| r.body == data));
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
    let _ = std::fs::remove_file(file_path());
}

#[test]
fn bodies_received_in_full_share_the_workers_budget_with_other_connections() {
    let server = TestServer::start(Server::new().max_buffered_request_bytes(100 * 1024));
    // One connection holds 60,000 bytes of a 60,001-byte body.
    let mut a = server.client();
    let held = a.open("POST", "/echo", &[("content-length", "60001")], false);
    let body = pattern(60_001);
    a.send_body(held, &body[..60_000], false);
    a.frames_within(Duration::from_millis(100));

    // Another 60,000 do not fit next to it, on another connection: refused
    // before the body is sent. The client may retry it.
    let mut b = server.client();
    let until = Instant::now() + READ_TIMEOUT;
    loop {
        let id = b.open("POST", "/echo", &[("content-length", "60000")], false);
        let frames = b.frames_within(Duration::from_millis(50));
        if b.resets.get(&id) == Some(&(Reason::RefusedStream as u32)) {
            break;
        }
        // Not counted yet: give the stream up and try again.
        assert!(Instant::now() < until, "not refused: {frames:?}");
        b.send(
            frame::RST_STREAM,
            0,
            id,
            &(Reason::Cancel as u32).to_be_bytes(),
        );
    }
    // Requests without a body still get through, on both connections.
    assert_eq!(b.request("GET", "/", &[], &[]).text(), "hello");

    // A body without a length is refused once it would go past the budget.
    let open = b.open("POST", "/echo", &[], false);
    let mut sent = 0;
    while !b.resets.contains_key(&open) && sent < 60_000 {
        let window = b.send_conn.min(b.send_windows[&open]).max(0) as usize;
        if window == 0 {
            b.frames_within(Duration::from_millis(20));
            continue;
        }
        let n = window.min(4096);
        b.send(frame::DATA, 0, open, &pattern(n));
        b.send_conn -= n as i64;
        *b.send_windows.get_mut(&open).unwrap() -= n as i64;
        sent += n;
        b.frames_within(Duration::from_millis(5));
    }
    assert_eq!(
        b.reply(open).unwrap_err(),
        Ended::Reset(Reason::RefusedStream as u32)
    );
    assert!(sent < 60_000, "{sent} bytes taken");

    // The first body completes and goes back; then the refused one fits.
    a.send_body(held, &body[60_000..], true);
    assert_eq!(a.reply(held).unwrap().body, body);
    let again = pattern(60_000);
    assert_eq!(b.request("POST", "/echo", &[], &again).body, again);
}

#[test]
fn each_piece_of_a_streamed_body_has_the_request_timeout_but_the_whole_body_has_none() {
    const TIMEOUT: Duration = Duration::from_millis(300);
    let server = TestServer::start(Server::new().request_timeout(TIMEOUT));
    let mut c = server.client();
    let id = c.open("POST", "/pipe", &[], false);
    let body = pattern(100);
    // Twenty pieces 50 ms apart, to a handler that reads each at once: a
    // second in all, well past the timeout, but no gap near it.
    for piece in body.chunks(5) {
        std::thread::sleep(Duration::from_millis(50));
        c.send_body(id, piece, false);
    }
    c.send_body(id, &[], true);
    assert_eq!(c.reply(id).unwrap().text(), "read 100");

    // Half a body, then nothing: cut after the timeout.
    let started = Instant::now();
    let id = c.open("POST", "/pipe", &[], false);
    c.send_body(id, &body[..50], false);
    let reply = c.reply(id).unwrap();
    assert!(reply.text().starts_with("GIONG-E1112"), "{}", reply.text());
    assert!(started.elapsed() >= TIMEOUT, "{:?}", started.elapsed());
}

#[test]
fn a_trickling_streamed_body_is_cut_once_it_falls_below_the_minimum_rate() {
    let server = TestServer::start(Server::new().min_body_rate(1000, Duration::from_millis(200)));
    let mut c = server.client();
    let started = Instant::now();
    let id = c.open("POST", "/pipe", &[], false);
    // One byte every 100 ms (10 bytes a second), until the server answers;
    // without the rate, for 10 s.
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        c.send(frame::DATA, 0, id, b"x");
        c.frames_within(Duration::from_millis(1));
        if c.replies.get(&id).is_some_and(|r| r.done) {
            break;
        }
    }
    let reply = c.reply(id).expect("an answer");
    assert!(
        reply.text().starts_with("GIONG-E1112") && reply.text().contains("min_body_rate"),
        "{}",
        reply.text()
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // Only that stream: the connection still answers.
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
}

#[test]
fn a_body_waiting_for_100_continue_has_no_timeout_until_the_handler_asks() {
    // The client waits for `100 Continue`, which goes out when the handler
    // asks for the body: the time before that is the handler's, not the
    // client's, for the request timeout and for the minimum rate alike.
    let servers = [
        Server::new().request_timeout(Duration::from_millis(300)),
        Server::new().min_body_rate(1000, Duration::from_millis(200)),
    ];
    for server in servers {
        let server = TestServer::start(server);
        let mut c = server.client();
        let id = c.open(
            "POST",
            "/pipe-late?ms=700",
            &[("expect", "100-continue"), ("content-length", "3")],
            false,
        );
        loop {
            c.frame().unwrap();
            if c.replies.get(&id).is_some_and(|r| !r.headers.is_empty()) {
                break;
            }
        }
        assert_eq!(
            c.replies[&id].header(":interim"),
            Some("100"),
            "{}",
            c.replies[&id].text()
        );
        c.send_body(id, b"xyz", true);
        assert_eq!(c.reply(id).unwrap().text(), "read 3");
    }
}

#[test]
fn a_streamed_body_that_keeps_the_minimum_rate_is_not_cut() {
    let server = TestServer::start(Server::new().min_body_rate(1000, Duration::from_millis(200)));
    let mut c = server.client();
    let id = c.open("POST", "/pipe", &[], false);
    let body = pattern(2000);
    // 200 bytes every 50 ms: 4,000 bytes a second. The first piece goes
    // right after the head: before it, only the 200 ms grace stands between
    // a sleep the machine stretches and a cut (a macOS runner stretched one
    // past it, #532); after it, each 50 ms gap has at least 350 ms to spare.
    for (i, piece) in body.chunks(200).enumerate() {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
        c.send_body(id, piece, false);
    }
    c.send_body(id, &[], true);
    assert_eq!(c.reply(id).unwrap().text(), "read 2000");
}

/// A server whose connections park after 20 ms.
fn parking_server() -> Server {
    Server::new().park_idle_after(Duration::from_millis(20))
}

/// A client may wait before its first bytes for longer than a connection
/// stays unparked: what it then sends is still its connection's first.
#[test]
fn a_connection_that_parked_before_its_first_bytes_may_speak_http2() {
    let server = TestServer::start(parking_server());
    let base = server.tasks();
    let mut c = Client::connect(server.addr);
    // Accepted (an answer on a later connection says so), and then parked.
    drop(server.client());
    server.all_parked(base);
    c.handshake(&[]);
    assert_eq!(c.request("GET", "/", &[], b"").text(), "hello");
}

/// The header tables of both sides, the windows, the client's address and
/// settings, and the last stream are after a park as they were before it.
#[test]
fn a_parked_connection_goes_on_where_it_was() {
    let server = TestServer::start(parking_server());
    let base = server.tasks();
    let mut c = server.client_with(&[(frame::INITIAL_WINDOW_SIZE, 1 << 20)]);
    c.auto_window = false;
    let extra = [("x-a", "a value for the header table"), ("cookie", "k=v")];
    let info = c.request("GET", "/info", &extra, b"");
    assert!(info
        .text()
        .ends_with("cookie=k=v x-a=a value for the header table"));
    let first = c.request("GET", "/bytes?n=40000", &[], b"");
    assert_eq!(first.body, pattern(40_000));
    server.all_parked(base);

    let me = c.stream.local_addr().ok();
    assert_eq!(
        c.request("GET", "/peer", &[], b"").text(),
        format!("{me:?}")
    );
    server.all_parked(base);

    // The names and values it has seen are sent as indexes of its table.
    let id = c.open("GET", "/info", &extra, true);
    let again = c.reply(id).unwrap();
    assert_eq!(again.text(), info.text());
    server.all_parked(base);

    // The stream's window would let all of it go; the connection's has what
    // the answers before the park left of it (`frame` checks that no more
    // comes).
    let id = c.get("/bytes?n=60000");
    let left = c.conn_window as usize;
    assert!(left < 60_000);
    while c.replies.get(&id).map_or(0, |r| r.body.len()) < left {
        c.frame().unwrap();
    }
    assert!(c.frames_within(Duration::from_millis(50)).is_empty());
    let mut more = Vec::new();
    frame::write_window_update(&mut more, 0, 60_000);
    c.conn_window += 60_000;
    c.write(&more);
    assert_eq!(c.reply(id).unwrap().body, pattern(60_000));

    // A window update while it is parked counts.
    server.all_parked(base);
    c.conn_window += 100_000;
    more.clear();
    frame::write_window_update(&mut more, 0, 100_000);
    c.write(&more);
    server.all_parked(base);
    let id = c.get("/bytes?n=90000");
    assert_eq!(c.reply(id).unwrap().body, pattern(90_000));

    // And a stream below the last one is still an error.
    server.all_parked(base);
    c.next_id = 1;
    c.get("/");
    let Ended::GoAway(code, _) = c.goaway() else {
        panic!("no GOAWAY");
    };
    assert_ne!(code, 0);
}

/// What the client may send on the connection is granted back although it
/// parks between its uploads: each leaves part of the window to grant.
#[test]
fn uploads_between_parks_get_their_window_back() {
    let server = TestServer::start(parking_server());
    let base = server.tasks();
    let mut c = server.client();
    let body = pattern(200_000);
    for _ in 0..10 {
        assert_eq!(c.request("POST", "/echo", &[], &body).body, body);
        server.all_parked(base);
    }
}

/// Frames still on their way on a stream the server reset are ignored after
/// a park too, and those on a stream the client had ended are not.
#[test]
fn late_frames_after_a_park_are_told_apart() {
    let server = TestServer::start(parking_server());
    let base = server.tasks();
    let mut c = server.client();
    // Answered before its body came: reset by the server.
    let ours = c.open("POST", "/panic-deciding", &[], false);
    while !c.resets.contains_key(&ours) {
        c.frame().unwrap();
    }
    let theirs = c.get("/");
    c.reply(theirs).unwrap();
    c.resets.clear();
    server.all_parked(base);
    c.send(frame::DATA, 0, ours, b"late");
    c.send(frame::DATA, 0, theirs, b"too late");
    let id = c.get("/");
    assert_eq!(c.reply(id).unwrap().text(), "hello");
    assert!(!c.resets.contains_key(&ours));
    assert_eq!(c.resets[&theirs], Reason::StreamClosed as u32);
}

/// A PING is answered by a parked connection, which parks again and is no
/// less idle for it: its idle timeout counts from its last answer.
#[test]
fn a_parked_connection_answers_pings_and_ends_at_its_idle_timeout() {
    let idle = Duration::from_secs(1);
    let server = TestServer::start(parking_server().idle_timeout(idle));
    let base = server.tasks();
    // Until the machine is quick enough for a try to show it.
    for _ in 0..20 {
        let mut c = server.client();
        let start = Instant::now();
        assert_eq!(c.request("GET", "/", &[], b"").status, 200);
        let mut ping = Vec::new();
        frame::write_ping(&mut ping, false, b"12345678");
        let mut last_ping = start;
        let mut in_time = true;
        // Two PINGs: after them it parks once more, for most of the time
        // that is left.
        for _ in 0..2 {
            if !in_time {
                break;
            }
            server.all_parked(base);
            last_ping = Instant::now();
            in_time = c.try_write(&ping)
                && c.frame().is_some_and(|f| f.head.kind == frame::PING)
                && start.elapsed() < idle;
        }
        // (Not in time: the connection may have closed under the PING.)
        let end = c.goaway();
        assert!(start.elapsed() >= idle);
        in_time &= last_ping.elapsed() < idle;
        server.all_parked(base);
        if in_time {
            assert_eq!(end, Ended::GoAway(0, String::new()));
            assert!(c.read_frame().is_none());
            return;
        }
    }
    panic!("the idle timeout counts from the last PING, or the machine was too slow for every try");
}

/// A connection that parks again after a PING ends at its own idle timeout,
/// not with the one that parked meanwhile: its deadline is before the one
/// the parked connections' alarm was set for.
#[test]
fn a_parked_connection_that_pings_ends_before_one_that_came_later() {
    let idle = Duration::from_secs(1);
    let server = TestServer::start(parking_server().idle_timeout(idle));
    let base = server.tasks();
    let mut ping = Vec::new();
    frame::write_ping(&mut ping, false, b"12345678");
    // Until the machine is quick enough for a try to show it.
    for _ in 0..20 {
        let mut first = server.client();
        assert_eq!(first.request("GET", "/", &[], b"").status, 200);
        std::thread::sleep(idle / 2);
        let mut later = server.client();
        let start = Instant::now();
        assert_eq!(later.request("GET", "/", &[], b"").status, 200);
        server.all_parked(base);
        // (Not in time: the connection may have closed under the PING.)
        let ponged =
            first.try_write(&ping) && first.frame().is_some_and(|f| f.head.kind == frame::PING);
        first.goaway();
        let ended = start.elapsed();
        later.goaway();
        assert!(start.elapsed() >= idle);
        server.all_parked(base);
        if ponged && ended < idle {
            return;
        }
    }
    panic!("it waited for the later one's idle timeout, or the machine was too slow for every try");
}

#[test]
fn shutdown_tells_the_clients_of_parked_connections() {
    let mut server = TestServer::start(parking_server());
    let base = server.tasks();
    let mut clients: Vec<Client> = (0..3).map(|_| server.client()).collect();
    for c in &mut clients[1..] {
        assert_eq!(c.request("GET", "/", &[], b"").status, 200);
    }
    server.all_parked(base);
    server.stop();
    for (c, last) in clients.iter_mut().zip([0, 1, 1]) {
        assert_eq!(c.goaway(), Ended::GoAway(0, String::new()));
        assert_eq!(c.goaway.as_ref().unwrap().0, last);
        assert!(c.read_frame().is_none());
    }
}

/// At the connection limit the parked connection idle longest makes room,
/// and says so.
#[cfg(unix)]
#[test]
fn at_the_limit_a_parked_connection_makes_room_with_a_goaway() {
    let server = TestServer::start(parking_server().max_connections(2));
    let base = server.tasks();
    let mut first = server.client();
    assert_eq!(first.request("GET", "/", &[], b"").status, 200);
    let mut second = server.client();
    assert_eq!(second.request("GET", "/", &[], b"").status, 200);
    server.all_parked(base);
    let mut third = server.client();
    assert_eq!(third.request("GET", "/", &[], b"").status, 200);
    assert_eq!(first.goaway(), Ended::GoAway(0, String::new()));
    assert_eq!(second.request("GET", "/", &[], b"").status, 200);
}

/// Part of a frame is no state to park with: it waits for the rest.
#[test]
fn a_frame_in_two_pieces_with_a_park_time_between_is_read_whole() {
    let server = TestServer::start(parking_server());
    let base = server.tasks();
    let mut c = server.client();
    assert_eq!(c.request("GET", "/", &[], b"").status, 200);
    server.all_parked(base);
    let mut ping = Vec::new();
    frame::write_ping(&mut ping, false, b"12345678");
    for cut in [3, 9, 12] {
        c.write(&ping[..cut]);
        std::thread::sleep(Duration::from_millis(80));
        c.write(&ping[cut..]);
        assert_eq!(c.frame().unwrap().payload, b"12345678", "cut at {cut}");
        server.all_parked(base);
        // One that has not parked yet would do so sooner than one that came
        // back from it.
        let mut new = server.client();
        assert_eq!(new.request("GET", "/", &[], b"").status, 200);
        new.write(&ping[..cut]);
        std::thread::sleep(Duration::from_millis(80));
        new.write(&ping[cut..]);
        assert_eq!(new.frame().unwrap().payload, b"12345678", "cut at {cut}");
        drop(new);
        server.all_parked(base);
    }
}

/// A connection whose client comes back soon after it parked stays in its
/// task over the next pauses as long, and parks in a much longer one.
#[test]
fn a_connection_that_comes_back_soon_waits_longer_to_park() {
    let park = Duration::from_millis(50);
    let server = TestServer::start(Server::new().park_idle_after(park));
    let base = server.tasks();
    // Until the machine is quick enough for a try to show it.
    for _ in 0..100 {
        let mut c = server.client();
        let first = Instant::now();
        assert_eq!(c.request("GET", "/", &[], b"").status, 200);
        server.all_parked(base);
        // Parked for less than eight times `park`.
        assert_eq!(c.request("GET", "/", &[], b"").status, 200);
        let soon = first.elapsed() < park * 8;
        let second = Instant::now();
        std::thread::sleep(park * 3);
        let tasks = server.tasks();
        let looked = second.elapsed() < park * 9;
        server.all_parked(base);
        if soon && looked {
            assert_eq!(tasks, base + 1, "parked again at once");
            return;
        }
    }
    panic!("the machine was too slow for every try");
}
