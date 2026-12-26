//! End-to-end tests: a real server on a real socket, driven by a blocking
//! client that speaks raw HTTP.

use std::cell::RefCell;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::time::sleep;
use giong_http::{Handler, Request, Response, Server};

#[path = "support/pauses.rs"]
mod pauses;
#[path = "support/quiet_panics.rs"]
mod quiet_panics;
#[cfg(target_os = "linux")]
#[path = "support/slow_reader.rs"]
mod slow_reader;
use pauses::Pauses;
use quiet_panics::quiet_expected_panics;

// ------------------------------------------------------------------ harness

struct TestServer {
    addr: SocketAddr,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start<H>(server: Server, handler: H) -> Self
    where
        H: Handler + Clone + Send + Sync,
    {
        Self::start_on(giong::Builder::new(), server, handler)
    }

    /// [`start`](Self::start) on a runtime built by `builder`.
    fn start_on<H>(builder: giong::Builder, server: Server, handler: H) -> Self
    where
        H: Handler + Clone + Send + Sync,
    {
        quiet_expected_panics();
        let rt = builder
            .workers(1)
            .shutdown_grace(Duration::from_secs(20))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server, handler) = (tx.clone(), server.clone(), handler.clone());
                async move {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    tx.send(listener.local_addr().unwrap()).unwrap();
                    server.serve(listener, handler).await;
                }
            })
            .unwrap();
        });
        Self {
            addr: rx.recv().unwrap(),
            handle,
            thread: Some(thread),
        }
    }

    fn client(&self) -> Client {
        let stream = TcpStream::connect(self.addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client {
            stream,
            buf: Vec::new(),
        }
    }

    /// The tasks alive on the server's worker.
    fn tasks(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        drop(self.handle.spawn_on(0, move || async move {
            let _ = tx.send(giong::observe::snapshot().tasks);
        }));
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// The kernel's number for the server's worker thread, for
    /// [`Pauses::include`]. Linux only.
    #[cfg(target_os = "linux")]
    fn worker_thread(&self) -> i32 {
        let (tx, rx) = mpsc::channel();
        drop(self.handle.spawn_on(0, move || async move {
            // SAFETY: `gettid` takes no arguments and cannot fail.
            let _ = tx.send(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
        }));
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Waits until the worker runs `tasks` tasks (counting the one that
    /// counts them), as when every idle connection has parked.
    fn wait_for_tasks(&self, tasks: usize) {
        let start = Instant::now();
        loop {
            let now = self.tasks();
            if now == tasks {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{now} tasks, not {tasks}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Requests a shutdown and waits for the runtime to stop.
    fn stop(&mut self) -> Duration {
        let start = Instant::now();
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        start.elapsed()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (n, v) = line.split_once(':')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Client {
    fn send(&mut self, bytes: impl AsRef<[u8]>) {
        self.stream.write_all(bytes.as_ref()).unwrap();
    }

    /// Whether the server has sent something (or closed), without waiting.
    fn answered(&self) -> bool {
        self.stream.set_nonblocking(true).unwrap();
        let peeked = self.stream.peek(&mut [0u8; 1]);
        self.stream.set_nonblocking(false).unwrap();
        !matches!(peeked, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    }

    /// Reads more input; `false` at end of stream (or on a reset).
    fn fill(&mut self) -> bool {
        let mut chunk = [0u8; 16 * 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => false,
            Err(e) => panic!("read failed: {e}"),
        }
    }

    /// Reads one response. `head_only`: the response to a HEAD request.
    fn reply_to(&mut self, head_only: bool) -> Reply {
        let end = loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            assert!(self.fill(), "connection closed before a full response head");
        };
        let head = String::from_utf8(self.buf[..end].to_vec()).unwrap();
        let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
        let mut reply = Reply {
            status,
            head,
            body: Vec::new(),
        };
        let len: usize = match reply.header("content-length") {
            Some(v) if !head_only => v.parse().unwrap(),
            _ => 0,
        };
        while self.buf.len() < end + len {
            assert!(self.fill(), "connection closed in the middle of a body");
        }
        reply.body = self.buf[end..end + len].to_vec();
        self.buf.drain(..end + len);
        reply
    }

    fn reply(&mut self) -> Reply {
        self.reply_to(false)
    }

    /// Asserts that the server closes the connection without sending more.
    fn expect_closed(&mut self) {
        while self.fill() {}
        assert!(
            self.buf.is_empty(),
            "unexpected data before close: {:?}",
            String::from_utf8_lossy(&self.buf)
        );
    }
}

/// A body large enough to be sent without copying it after its head.
const BIG: &[u8] = &[b'z'; 100_000];

/// Echoes what it understood of the request.
async fn echo(req: Request) -> Response {
    if req.path() == "/empty" {
        return Response::new(204);
    }
    if req.path() == "/big" {
        return Response::new(200).body(BIG);
    }
    let text = format!(
        "{} {} q={:?} v={} ua={:?} body={}",
        req.method(),
        req.path(),
        req.query(),
        req.version().as_str().trim_start_matches("HTTP/"),
        req.header_str("user-agent"),
        String::from_utf8_lossy(req.body()),
    );
    Response::text(text).header("X-Body-Len", req.body().len().to_string())
}

fn default_server() -> TestServer {
    TestServer::start(Server::new(), echo)
}

// -------------------------------------------------------------------- tests

#[test]
fn answers_requests_on_a_kept_alive_connection() {
    let server = default_server();
    let mut c = server.client();
    c.send("GET /hello?x=1&y=2 HTTP/1.1\r\nHost: test\r\nUSER-AGENT: t/1\r\n\r\n");
    let r = c.reply();
    assert_eq!(r.status, 200);
    assert_eq!(
        r.text(),
        r#"GET /hello q=Some("x=1&y=2") v=1.1 ua=Some("t/1") body="#
    );
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.header("connection"), None);
    let date = r.header("date").expect("a Date header");
    assert!(date.ends_with(" GMT") && date.len() == 29, "{date}");

    // Same connection, absolute-form target, empty lines before the request.
    c.send("\r\n\r\nGET http://test/abs/path?q HTTP/1.1\r\nHost: test\r\n\r\n");
    let r = c.reply();
    assert_eq!(r.text(), r#"GET /abs/path q=Some("q") v=1.1 ua=None body="#);
}

#[test]
fn receives_bodies_with_a_length_and_chunked() {
    let server = default_server();
    let mut c = server.client();
    c.send("POST /a HTTP/1.1\r\nHost: t\r\nContent-Length: 11\r\n\r\nhello world");
    let r = c.reply();
    assert!(r.text().ends_with("body=hello world"), "{}", r.text());
    assert_eq!(r.header("x-body-len"), Some("11"));

    c.send(
        "POST /b HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n\
         5\r\nhello\r\n6;x=y\r\n world\r\n0\r\nTrailer: 1\r\n\r\n",
    );
    let r = c.reply();
    assert!(
        r.text().starts_with("POST /b ") && r.text().ends_with("body=hello world"),
        "{}",
        r.text()
    );

    // The connection is still in sync after the chunked body.
    c.send("GET /c HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().starts_with("GET /c "));
}

#[test]
fn a_request_may_arrive_one_byte_at_a_time() {
    let server = default_server();
    let mut c = server.client();
    let request = "POST /slow HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
    for byte in request.bytes() {
        c.send([byte]);
        std::thread::sleep(Duration::from_micros(300));
    }
    assert!(c.reply().text().ends_with("body=abcde"));
}

#[test]
fn pipelined_requests_are_answered_in_order() {
    let server = default_server();
    let mut c = server.client();
    let mut batch = String::new();
    for i in 0..200 {
        batch.push_str(&format!("GET /p/{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
    }
    c.send(batch);
    for i in 0..200 {
        let r = c.reply();
        assert!(
            r.text().starts_with(&format!("GET /p/{i} ")),
            "{}",
            r.text()
        );
    }
}

#[test]
fn large_bodies_survive_in_both_directions() {
    async fn reverse(req: Request) -> Response {
        let mut body = req.body().to_vec();
        body.reverse();
        Response::new(200).body(body)
    }
    let server = TestServer::start(Server::new().max_body_size(4 << 20), reverse);
    let mut c = server.client();
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    c.send(format!(
        "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n",
        body.len()
    ));
    c.send(&body);
    let r = c.reply();
    let mut expected = body;
    expected.reverse();
    assert!(r.body == expected);
}

#[test]
fn large_and_small_responses_mix_in_a_pipeline() {
    async fn sized(req: Request) -> Response {
        match req.path().strip_prefix("/owned/") {
            Some(len) => {
                let len: usize = len.parse().unwrap();
                Response::new(200).body((0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>())
            }
            None => echo(req).await,
        }
    }
    let server = TestServer::start(Server::new(), sized);
    let mut c = server.client();
    // Around the size where bodies stop being copied, static and owned, with
    // HEAD and small responses in between, all in one batch.
    let paths = [
        "/small",
        "/big",
        "/owned/32767",
        "/owned/32768",
        "/small",
        "/owned/300000",
        "/big",
    ];
    let mut batch = String::new();
    for path in paths {
        batch.push_str(&format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n"));
    }
    batch.push_str("HEAD /big HTTP/1.1\r\nHost: t\r\n\r\n");
    batch.push_str("GET /big HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
    c.send(batch);
    for path in paths {
        let r = c.reply();
        assert_eq!(r.status, 200, "{path}");
        match path {
            "/big" => assert!(r.body == BIG),
            "/small" => assert!(r.text().starts_with("GET /small "), "{}", r.text()),
            owned => {
                let len: usize = owned["/owned/".len()..].parse().unwrap();
                assert!(r.body.iter().copied().eq((0..len).map(|i| (i % 251) as u8)));
            }
        }
    }
    let head = c.reply_to(true);
    assert_eq!(head.header("content-length"), Some("100000"));
    let last = c.reply();
    assert_eq!(last.header("connection"), Some("close"));
    assert!(last.body == BIG);
    c.expect_closed();
}

/// A file under the temporary directory holding `data`, removed on drop.
struct TempFile(std::path::PathBuf);

impl TempFile {
    fn new(name: &str, data: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("giong-http-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn file_data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 253) as u8).collect()
}

/// Serves `/file` (all of it), `/range` (bytes 100..1100), `/small`
/// (a 10-byte file), `/short` (100 bytes more than the file has) and
/// anything else as `echo` does.
fn file_handler(
    path: std::path::PathBuf,
) -> impl Fn(Request) -> std::pin::Pin<Box<dyn Future<Output = Response>>> + Clone + Send + Sync {
    move |req: Request| {
        let path = path.clone();
        Box::pin(async move {
            let open = || giong::fs::File::open(&path);
            match req.path() {
                "/file" => {
                    Response::new(200).body(giong_http::Body::file(open().await.unwrap()).unwrap())
                }
                "/range" => Response::new(206).body(giong_http::Body::file_range(
                    open().await.unwrap(),
                    100,
                    1000,
                )),
                "/small" => Response::new(200).body(giong_http::Body::file_range(
                    open().await.unwrap(),
                    5,
                    10,
                )),
                "/short" => {
                    let file = open().await.unwrap();
                    let len = file.len().unwrap();
                    Response::new(200).body(giong_http::Body::file_range(file, 0, len + 100))
                }
                _ => echo(req).await,
            }
        })
    }
}

#[test]
fn file_bodies_are_sent_from_the_file() {
    let data = file_data(3_000_017);
    let tmp = TempFile::new("file-body", &data);
    let server = TestServer::start(Server::new(), file_handler(tmp.0.clone()));
    let mut c = server.client();
    // In one batch, between other responses, and after a HEAD.
    let mut batch = String::new();
    for path in ["/file", "/x", "/range", "/small"] {
        batch.push_str(&format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n"));
    }
    batch.push_str("HEAD /file HTTP/1.1\r\nHost: t\r\n\r\n");
    batch.push_str("GET /file HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
    c.send(batch);
    let r = c.reply();
    assert_eq!(r.header("content-length"), Some("3000017"));
    assert!(r.body == data);
    assert!(c.reply().text().starts_with("GET /x "));
    let r = c.reply();
    assert_eq!(r.status, 206);
    assert!(r.body == data[100..1100]);
    assert!(c.reply().body == data[5..15]);
    let head = c.reply_to(true);
    assert_eq!(head.header("content-length"), Some("3000017"));
    let last = c.reply();
    assert_eq!(last.header("connection"), Some("close"));
    assert!(last.body == data);
    c.expect_closed();
}

#[test]
fn a_file_shorter_than_announced_closes_the_connection() {
    let data = file_data(200_000);
    let tmp = TempFile::new("file-short", &data);
    let server = TestServer::start(Server::new(), file_handler(tmp.0.clone()));
    let mut c = server.client();
    c.send("GET /short HTTP/1.1\r\nHost: t\r\n\r\nGET /x HTTP/1.1\r\nHost: t\r\n\r\n");
    // The head promised 100 bytes more than the file had: the file, then
    // the end of the connection, and no answer to the second request.
    while !c.buf.windows(4).any(|w| w == b"\r\n\r\n") {
        assert!(c.fill());
    }
    while c.fill() {}
    let text = String::from_utf8_lossy(&c.buf).into_owned();
    assert!(text.contains("Content-Length: 200100\r\n"), "{text:.200}");
    let end = c.buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert!(c.buf[end..] == data[..], "the file and nothing else");
}

#[test]
fn keep_alive_follows_the_protocol_version_and_connection_header() {
    let server = default_server();

    // HTTP/1.1 with `Connection: close`.
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
    let r = c.reply();
    assert_eq!(r.header("connection"), Some("close"));
    c.expect_closed();

    // HTTP/1.0 closes by default and needs no Host.
    let mut c = server.client();
    c.send("GET / HTTP/1.0\r\n\r\n");
    let r = c.reply();
    assert!(r.head.starts_with("HTTP/1.0 200 OK\r\n"), "{}", r.head);
    assert!(r.text().contains("v=1.0"));
    c.expect_closed();

    // HTTP/1.0 with keep-alive stays open, and says so.
    let mut c = server.client();
    c.send("GET /1 HTTP/1.0\r\nConnection: keep-alive\r\n\r\n");
    assert_eq!(c.reply().header("connection"), Some("keep-alive"));
    c.send("GET /2 HTTP/1.0\r\nConnection: keep-alive\r\n\r\n");
    assert!(c.reply().text().starts_with("GET /2 "));
}

#[test]
fn a_successful_answer_to_connect_closes_the_connection() {
    // After a 2xx to CONNECT, the client and every proxy on the way treat
    // the connection as a tunnel (RFC 9110, section 9.3.6), but the server
    // has none to give: bytes that a proxy in front passes on blindly as
    // tunnel data must not be read as requests it never saw.
    let server = default_server();
    let mut c = server.client();
    c.send(
        "CONNECT db.internal:5432 HTTP/1.1\r\nHost: db.internal:5432\r\n\r\n\
         GET /admin HTTP/1.1\r\nHost: t\r\n\r\n",
    );
    let r = c.reply();
    assert_eq!(r.status, 200);
    assert_eq!(r.header("connection"), Some("close"));
    c.expect_closed();

    // A refusal leaves the connection as it was.
    let refuse = |req: Request| async move {
        if req.method() == "CONNECT" {
            Response::new(405)
        } else {
            Response::text("ok")
        }
    };
    let server = TestServer::start(Server::new(), refuse);
    let mut c = server.client();
    c.send(
        "CONNECT db.internal:5432 HTTP/1.1\r\nHost: db.internal:5432\r\n\r\n\
         GET / HTTP/1.1\r\nHost: t\r\n\r\n",
    );
    assert_eq!(c.reply().status, 405);
    assert_eq!(c.reply().text(), "ok");
}

#[test]
fn head_and_bodiless_statuses_send_no_body() {
    let server = default_server();
    let mut c = server.client();
    c.send("HEAD /h HTTP/1.1\r\nHost: t\r\n\r\n");
    let r = c.reply_to(true);
    assert_eq!(r.status, 200);
    let len: usize = r.header("content-length").unwrap().parse().unwrap();
    assert!(len > 0);

    c.send("GET /empty HTTP/1.1\r\nHost: t\r\n\r\n");
    let r = c.reply();
    assert_eq!(r.status, 204);
    assert_eq!(r.header("content-length"), None);

    // Nothing was left over from the HEAD response.
    c.send("GET /after HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().starts_with("GET /after "));
}

#[test]
fn malformed_requests_get_an_error_and_the_connection_is_closed() {
    let server = default_server();
    let cases: &[(&str, u16)] = &[
        ("GET / HTTP/1.1\r\n\r\n", 400),
        ("GET /\r\n\r\n", 400),
        ("GET / HTTP/2.0\r\nHost: t\r\n\r\n", 505),
        ("GET / HTTP/1.1\r\nHost: t\r\nName : v\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\nHost: t\r\n folded\r\n\r\n", 400),
        ("GET / HTTP/1.1\nHost: t\n\r\n\r\n", 400),
        (
            "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            400,
        ),
        (
            "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\nabcd",
            400,
        ),
        (
            "POST / HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: gzip\r\n\r\n",
            501,
        ),
        (
            "POST / HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            400,
        ),
        ("GET / HTTP/1.1\r\nHost: t\r\nExpect: magic\r\n\r\n", 417),
    ];
    for (request, status) in cases {
        let mut c = server.client();
        c.send(request);
        let r = c.reply();
        assert_eq!(r.status, *status, "{request:?}");
        assert_eq!(r.header("connection"), Some("close"), "{request:?}");
        c.expect_closed();
    }

    // A pipelined request after a bad one is never executed.
    let mut c = server.client();
    c.send("GET /ok HTTP/1.1\r\nHost: t\r\n\r\nBAD\r\n\r\nGET /never HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().status, 200);
    assert_eq!(c.reply().status, 400);
    c.expect_closed();
}

#[test]
fn size_limits_are_enforced_and_the_error_is_readable() {
    let server = TestServer::start(Server::new().max_head_size(512).max_body_size(1000), echo);

    let mut c = server.client();
    c.send(format!(
        "GET / HTTP/1.1\r\nHost: t\r\nX-Big: {}\r\n\r\n",
        "a".repeat(600)
    ));
    assert_eq!(c.reply().status, 431);
    c.expect_closed();

    // A head that never ends is cut off at the limit as well.
    let mut c = server.client();
    c.send(format!("GET /{}", "a".repeat(700)));
    assert_eq!(c.reply().status, 431);

    // Declared length over the limit: refused before the body is read, and
    // the client can still read the answer although it keeps sending.
    let mut c = server.client();
    c.send("POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 200000\r\n\r\n");
    let _ = c.stream.write_all(&vec![b'x'; 200_000]);
    assert_eq!(c.reply().status, 413);
    c.expect_closed();

    // Chunked bodies are counted as they arrive.
    let mut c = server.client();
    c.send("POST / HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n");
    c.send(format!("3e8\r\n{}\r\n", "x".repeat(1000)));
    c.send("1\r\nx\r\n0\r\n\r\n");
    assert_eq!(c.reply().status, 413);

    // Exactly at the limit is fine.
    let mut c = server.client();
    c.send(format!(
        "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 1000\r\n\r\n{}",
        "y".repeat(1000)
    ));
    let r = c.reply();
    assert_eq!((r.status, r.header("x-body-len")), (200, Some("1000")));
}

#[test]
fn slow_requests_time_out_and_idle_connections_are_closed() {
    let server = TestServer::start(
        Server::new()
            .request_timeout(Duration::from_millis(150))
            .idle_timeout(Duration::from_millis(300)),
        echo,
    );

    // Half a head, then silence. Each lower bound is timed from before the
    // connect: the server's clock for a connection starts once the
    // handshake is done, which can come before `connect` returns to this
    // thread, by a scheduler quantum or more on a busy Windows runner
    // (#737: an idle close measured under 300 ms from after the connect).
    let start = Instant::now();
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost:");
    let r = c.reply();
    assert_eq!(r.status, 408);
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(150), "408 after {took:?}");
    c.expect_closed();

    // Half a body, then silence.
    let mut c = server.client();
    c.send("POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 10\r\n\r\nabc");
    assert_eq!(c.reply().status, 408);

    // A slow drip does not reset the clock. The drip stops once the answer
    // is there: the server discards input for only so long after it, and a
    // line that arrives once it has closed makes its kernel answer with a
    // reset, which macOS lets destroy the answer before it is read (seen on
    // a slow runner, where 40 sleeps of 20 ms outlasted that time).
    let mut c = server.client();
    let start = Instant::now();
    c.send("GET / HTTP/1.1\r\n");
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(20));
        if c.answered() || c.stream.write_all(b"X-Drip: 1\r\n").is_err() {
            break;
        }
    }
    assert_eq!(c.reply().status, 408);
    assert!(start.elapsed() < Duration::from_secs(5));

    // An idle connection is closed silently.
    let start = Instant::now();
    let mut c = server.client();
    c.expect_closed();
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(300), "closed after {took:?}");
    assert!(took < Duration::from_secs(5), "closed after {took:?}");

    // A connection that is used stays open past the idle timeout in total.
    // The pauses are a sixth of the idle timeout: macOS lets a sleeping
    // thread wake late by up to the length of its sleep (a 150 ms sleep
    // took 300 to 310 ms on GitHub's macOS runners), so half the timeout
    // was not enough margin.
    let mut c = server.client();
    let start = Instant::now();
    let mut i = 0;
    while start.elapsed() < Duration::from_millis(600) {
        std::thread::sleep(Duration::from_millis(50));
        c.send(format!("GET /{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
        assert_eq!(c.reply().status, 200);
        i += 1;
    }
}

#[test]
fn blank_lines_do_not_keep_a_connection_idle_for_ever() {
    let server = TestServer::start(
        Server::new()
            .request_timeout(Duration::from_millis(300))
            .idle_timeout(Duration::from_secs(30)),
        echo,
    );

    // A CRLF every 50 ms never lets the idle timeout run out; only the
    // request timeout can end it.
    let mut c = server.client();
    let start = Instant::now();
    for _ in 0..200 {
        // Stop once the server has answered: a CRLF sent after it closed
        // brings a reset, and Windows drops received data that was not read
        // yet when one arrives (Linux still hands it out).
        if c.answered() || c.stream.write_all(b"\r\n").is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        if start.elapsed() > Duration::from_secs(2) {
            break;
        }
    }
    assert_eq!(c.reply().status, 408);
    assert!(start.elapsed() < Duration::from_secs(5));

    // A stray CRLF after a body, as some clients send, leaves the
    // connection idle and usable.
    let mut c = server.client();
    c.send("POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n\r\nhi\r\n");
    assert_eq!(c.reply().status, 200);
    std::thread::sleep(Duration::from_millis(600));
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().status, 200);
}

#[test]
fn expect_continue_is_answered_before_the_body() {
    let server = default_server();
    let mut c = server.client();
    c.send("POST /e HTTP/1.1\r\nHost: t\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n");
    while !c.buf.ends_with(b"\r\n\r\n") {
        assert!(c.fill());
    }
    assert_eq!(c.buf, b"HTTP/1.1 100 Continue\r\n\r\n");
    c.buf.clear();
    c.send("data");
    let r = c.reply();
    assert!(r.status == 200 && r.text().ends_with("body=data"));

    // If the body is already there, no interim response is sent.
    c.send("POST /e HTTP/1.1\r\nHost: t\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\nmore");
    let r = c.reply();
    assert!(r.status == 200 && r.text().ends_with("body=more"));
}

#[test]
fn a_waiting_handler_does_not_hold_back_earlier_responses() {
    async fn handler(req: Request) -> Response {
        if req.path() == "/slow" {
            sleep(Duration::from_millis(400)).await;
        }
        Response::text(req.path().to_string())
    }
    let server = TestServer::start(Server::new(), handler);
    let mut c = server.client();
    let start = Instant::now();
    c.send("GET /fast HTTP/1.1\r\nHost: t\r\n\r\nGET /slow HTTP/1.1\r\nHost: t\r\n\r\nGET /last HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().text(), "/fast");
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "the first response waited for the slow handler: {:?}",
        start.elapsed()
    );
    assert_eq!(c.reply().text(), "/slow");
    assert!(start.elapsed() >= Duration::from_millis(400));
    assert_eq!(c.reply().text(), "/last");
}

#[test]
fn a_panicking_handler_gets_500_and_only_its_connection_closes() {
    #[derive(Clone)]
    struct Panics;
    impl Handler for Panics {
        fn stream_body(&self, req: &Request) -> Option<u64> {
            if req.path() == "/panic-deciding" {
                panic!("stream_body panic (expected by this test)");
            }
            req.path().starts_with("/stream").then_some(1 << 20)
        }

        async fn call(&self, req: Request) -> Response {
            if req.path().contains("panic") {
                panic!("handler panic (expected by this test)");
            }
            Response::text("fine")
        }
    }
    let server = TestServer::start(Server::new(), Panics);
    let mut other = server.client();
    other.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(other.reply().text(), "fine");

    for request in [
        // A request behind it is not answered: the connection closes.
        "GET /panic HTTP/1.1\r\nHost: t\r\n\r\nGET / HTTP/1.1\r\nHost: t\r\n\r\n",
        "POST /stream-panic HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\nhello",
        "POST /panic-deciding HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\nhello",
    ] {
        let mut c = server.client();
        c.send(request);
        let reply = c.reply();
        assert_eq!(reply.status, 500, "{request}");
        assert_eq!(reply.header("connection"), Some("close"), "{request}");
        c.expect_closed();
    }

    other.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(other.reply().text(), "fine");
    assert_eq!(server.client().stream.peer_addr().unwrap(), server.addr);
}

thread_local! {
    static KEPT: RefCell<Vec<Request>> = const { RefCell::new(Vec::new()) };
}

#[test]
fn requests_kept_by_the_handler_stay_valid() {
    // The handler stores every request. The connection must then stop reusing
    // the buffer those requests point into.
    async fn hoard(req: Request) -> Response {
        KEPT.with(|kept| {
            let mut kept = kept.borrow_mut();
            kept.push(req);
            let seen: Vec<String> = kept
                .iter()
                .map(|r| format!("{}:{}", r.path(), String::from_utf8_lossy(r.body())))
                .collect();
            Response::text(seen.join(","))
        })
    }
    let server = TestServer::start(Server::new(), hoard);
    let mut c = server.client();
    let mut expected = Vec::new();
    for i in 0..30 {
        let body = format!("body-{i}-{}", "z".repeat(i * 7));
        c.send(format!(
            "POST /k{i} HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        expected.push(format!("/k{i}:{body}"));
        assert_eq!(c.reply().text(), expected.join(","));
    }
    // Pipelined as well: several requests share one buffer.
    let mut batch = String::new();
    for i in 30..40 {
        batch.push_str(&format!(
            "POST /k{i} HTTP/1.1\r\nHost: t\r\nContent-Length: 1\r\n\r\n{}",
            i % 10
        ));
    }
    c.send(batch);
    for i in 30..40 {
        expected.push(format!("/k{i}:{}", i % 10));
        assert_eq!(c.reply().text(), expected.join(","));
    }
}

#[test]
fn shutdown_finishes_requests_in_progress_and_closes_idle_connections() {
    async fn handler(req: Request) -> Response {
        if req.path() == "/slow" {
            sleep(Duration::from_millis(400)).await;
        }
        Response::text("done")
    }
    let mut server = TestServer::start(Server::new(), handler);
    let mut idle = server.client();
    idle.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(idle.reply().text(), "done");

    let mut busy = server.client();
    let sent = Instant::now();
    busy.send("GET /slow HTTP/1.1\r\nHost: t\r\n\r\n");
    std::thread::sleep(Duration::from_millis(100));
    // A loaded machine sleeps longer, and the request is that much nearer
    // its end when the server is told to stop.
    let waited = sent.elapsed();

    let stopped_after = server.stop();

    // The request in progress was answered, and told to go away.
    let r = busy.reply();
    assert_eq!((r.status, r.text()), (200, "done"));
    assert_eq!(r.header("connection"), Some("close"));
    busy.expect_closed();
    idle.expect_closed();
    // The runtime waited for the slow request, not for the 20 s grace period.
    assert!(
        waited + stopped_after >= Duration::from_millis(350),
        "{stopped_after:?} after {waited:?}"
    );
    assert!(stopped_after < Duration::from_secs(10), "{stopped_after:?}");
    assert!(TcpStream::connect(server.addr).is_err());
}

#[test]
fn many_connections_at_once() {
    let server = default_server();
    let addr = server.addr;
    let threads: Vec<_> = (0..16)
        .map(|t| {
            std::thread::spawn(move || {
                for round in 0..25 {
                    let stream = TcpStream::connect(addr).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut c = Client {
                        stream,
                        buf: Vec::new(),
                    };
                    for i in 0..10 {
                        c.send(format!("GET /{t}/{round}/{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
                        let r = c.reply();
                        assert!(r.text().starts_with(&format!("GET /{t}/{round}/{i} ")));
                    }
                    let _ = c.stream.flush();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

/// At the limit, an idle connection over a Unix socket makes room too.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_an_idle_unix_connection_makes_room() {
    use std::os::unix::net::UnixStream;

    let path = std::env::temp_dir().join(format!("giong-http-evict-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let (tx, rx) = mpsc::channel();
    let server_path = path.clone();
    let thread = std::thread::spawn(move || {
        rt.run(move |_| {
            let (tx, path) = (tx.clone(), server_path.clone());
            async move {
                let listener = giong::net::UnixListener::bind(path).unwrap();
                tx.send(()).unwrap();
                Server::new()
                    .max_connections(1)
                    .serve_unix(listener, echo)
                    .await;
            }
        })
        .unwrap();
    });
    rx.recv().unwrap();

    let ask = |stream: &mut UnixStream, what: &str| {
        stream
            .write_all(format!("GET /{what} HTTP/1.1\r\nHost: t\r\n\r\n").as_bytes())
            .unwrap();
        let mut got = [0u8; 4096];
        let n = stream.read(&mut got).unwrap();
        String::from_utf8_lossy(&got[..n]).into_owned()
    };
    let mut first = UnixStream::connect(&path).unwrap();
    first
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert!(ask(&mut first, "first").contains("GET /first "));
    let mut second = UnixStream::connect(&path).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert!(ask(&mut second, "second").contains("GET /second "));
    // The first connection was closed to make room.
    assert_eq!(first.read(&mut [0u8; 64]).unwrap(), 0);

    handle.shutdown();
    thread.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn serves_over_a_unix_socket() {
    use crate::BlockingUnix as UnixStream;

    let path = std::env::temp_dir().join(format!("giong-http-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let rt = giong::Builder::new()
        .workers(1)
        .shutdown_grace(Duration::from_secs(20))
        .build()
        .unwrap();
    let handle = rt.handle();
    let (tx, rx) = mpsc::channel();
    let server_path = path.clone();
    let thread = std::thread::spawn(move || {
        rt.run(move |_| {
            let (tx, path) = (tx.clone(), server_path.clone());
            async move {
                let listener = giong::net::UnixListener::bind(path).unwrap();
                tx.send(()).unwrap();
                Server::new().serve_unix(listener, echo).await;
            }
        })
        .unwrap();
    });
    rx.recv().unwrap();

    let mut stream = UnixStream::connect(&path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    // Three requests on one connection, the last one closing it.
    stream
        .write_all(
            b"POST /unix HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n\r\nhi\
              GET /big HTTP/1.1\r\nHost: t\r\n\r\n\
              GET /bye HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut all = String::new();
    stream.read_to_string(&mut all).unwrap();
    assert_eq!(all.matches("HTTP/1.1 200 OK\r\n").count(), 3, "{all}");
    let big = std::str::from_utf8(BIG).unwrap();
    assert!(
        all.contains(&format!(
            "Content-Length: 100000\r\n\r\n{big}HTTP/1.1 200 OK\r\n"
        )),
        "the large body is not whole, or not in its place"
    );
    assert!(
        all.contains("POST /unix q=None v=1.1 ua=None body=hi"),
        "{all}"
    );
    assert!(all.contains("Connection: close\r\n"), "{all}");
    assert!(
        all.ends_with("GET /bye q=None v=1.1 ua=None body="),
        "{all}"
    );

    // An idle connection is closed by the shutdown.
    let mut idle = UnixStream::connect(&path).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    handle.shutdown();
    assert_eq!(idle.read(&mut [0u8; 8]).unwrap(), 0);
    thread.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn handlers_see_the_client_address() {
    async fn peer(req: Request) -> Response {
        Response::text(format!("{:?}", req.peer_addr()))
    }
    let server = TestServer::start(Server::new(), peer);
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    let expected = format!("{:?}", Some(c.stream.local_addr().unwrap()));
    assert_eq!(c.reply().text(), expected);
}

#[test]
fn handlers_see_the_client_address_after_the_connection_parked() {
    async fn peer(req: Request) -> Response {
        Response::text(format!("{:?}", req.peer_addr()))
    }
    let server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        peer,
    );
    let base = server.tasks();
    let mut clients: Vec<_> = (0..4).map(|_| server.client()).collect();
    for round in 0..3 {
        // In another order each time, so that they park in each other's
        // places.
        clients.rotate_left(1);
        for c in &mut clients {
            c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
            let expected = format!("{:?}", Some(c.stream.local_addr().unwrap()));
            assert_eq!(c.reply().text(), expected, "round {round}");
        }
        // No task is left for them: every connection has parked.
        server.wait_for_tasks(base);
    }
}

/// On Windows idle connections are not closed for new clients: they wait.
#[cfg(windows)]
#[test]
fn at_the_connection_limit_new_clients_wait_their_turn() {
    let server = TestServer::start(Server::new().max_connections(1), echo);
    let mut first = server.client();
    first.send("GET /first HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(first.reply().status, 200);

    // The kernel completes the second handshake, but the server does not
    // accept the connection while the first one is open.
    let mut second = server.client();
    second.send("GET /second HTTP/1.1\r\nHost: t\r\n\r\n");
    second
        .stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let err = second.stream.read(&mut [0u8; 64]).unwrap_err();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "{err}"
    );

    // Once the first connection closes, the second one is served.
    drop(first);
    second
        .stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let r = second.reply();
    assert!(r.text().starts_with("GET /second "), "{}", r.text());

    // The slot is reused again and again.
    drop(second);
    for i in 0..20 {
        let mut c = server.client();
        c.send(format!(
            "GET /{i} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"
        ));
        assert_eq!(c.reply().status, 200);
        c.expect_closed();
    }
}

/// The connection asked to make room may have received a request in that
/// moment: while it serves that one, however long, another idle connection
/// makes room.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_a_request_that_comes_late_keeps_no_room_from_others() {
    static BLOCKED: AtomicBool = AtomicBool::new(false);
    static GO_ON: AtomicBool = AtomicBool::new(false);
    static RELEASED: AtomicBool = AtomicBool::new(false);
    let server = TestServer::start(
        Server::new().max_connections(2),
        |req: Request| async move {
            match req.path() {
                // The worker sees nothing of what comes meanwhile.
                "/block" => {
                    BLOCKED.store(true, Ordering::SeqCst);
                    while !GO_ON.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                "/long" => {
                    while !RELEASED.load(Ordering::SeqCst) {
                        sleep(Duration::from_millis(5)).await;
                    }
                }
                _ => {}
            }
            Response::text("done")
        },
    );
    let mut first = server.client();
    first.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(first.reply().status, 200);
    let mut other = server.client();
    other.send("GET /block HTTP/1.1\r\nHost: t\r\n\r\n");
    while !BLOCKED.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
    // The new client is there first, then the request.
    let mut new = server.client();
    new.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    first.send("GET /long HTTP/1.1\r\nHost: t\r\n\r\n");
    GO_ON.store(true, Ordering::SeqCst);
    assert_eq!(other.reply().status, 200);
    assert_eq!(new.reply().status, 200);
    RELEASED.store(true, Ordering::SeqCst);
    assert_eq!(first.reply().status, 200);
}

#[cfg(unix)]
#[test]
fn at_the_connection_limit_a_connection_mid_request_keeps_its_place() {
    let server = TestServer::start(Server::new().max_connections(1), echo);
    let mut first = server.client();
    // Half a request: the connection is busy, not idle, once the server
    // has read it.
    first.send("GET /first HTTP/1.1\r\n");
    std::thread::sleep(Duration::from_millis(200));

    // The kernel completes the second handshake, but the server does not
    // accept the connection while the first one is receiving a request.
    let mut second = server.client();
    second.send("GET /second HTTP/1.1\r\nHost: t\r\n\r\n");
    second
        .stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let err = second.stream.read(&mut [0u8; 64]).unwrap_err();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "{err}"
    );

    // The first request is answered in full. Idle after it, the first
    // connection gives its place to the waiting one: it is closed cleanly,
    // and the second is served.
    first.send("Host: t\r\n\r\n");
    let r = first.reply();
    assert!(r.text().starts_with("GET /first "), "{}", r.text());
    first.expect_closed();
    second
        .stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let r = second.reply();
    assert!(r.text().starts_with("GET /second "), "{}", r.text());

    // The slot is reused again and again.
    drop(second);
    for i in 0..20 {
        let mut c = server.client();
        c.send(format!(
            "GET /{i} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"
        ));
        assert_eq!(c.reply().status, 200);
        c.expect_closed();
    }
}

/// A new connection that has not sent its first request is not idle: its
/// client would not retry a request lost on it, so it keeps its place.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_a_new_connection_keeps_its_place_until_its_first_request() {
    let server = TestServer::start(Server::new().max_connections(1), echo);
    let mut first = server.client();
    std::thread::sleep(Duration::from_millis(200));

    let mut second = server.client();
    second.send("GET /second HTTP/1.1\r\nHost: t\r\n\r\n");
    second
        .stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let err = second.stream.read(&mut [0u8; 64]).unwrap_err();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "{err}"
    );

    // The first connection is answered, then gives its place once idle.
    first.send("GET /first HTTP/1.1\r\nHost: t\r\n\r\n");
    let r = first.reply();
    assert!(r.text().starts_with("GET /first "), "{}", r.text());
    first.expect_closed();
    second
        .stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let r = second.reply();
    assert!(r.text().starts_with("GET /second "), "{}", r.text());
}

/// A new connection that has waited past `park_idle_after` without its
/// first request parks, and still keeps its place at the limit (#936: it
/// was marked idle as it parked and closed to make room, so a slow client
/// lost its first request).
#[cfg(unix)]
#[test]
fn at_the_connection_limit_a_parked_new_connection_keeps_its_place() {
    let server = TestServer::start(
        Server::new()
            .max_connections(1)
            .park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let mut first = server.client();
    // Long past `park_idle_after`: the first connection has parked.
    std::thread::sleep(Duration::from_millis(500));

    let mut second = server.client();
    second.send("GET /second HTTP/1.1\r\nHost: t\r\n\r\n");
    second
        .stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut got = [0u8; 64];
    match second.stream.read(&mut got) {
        Err(e) => assert!(
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "{e}"
        ),
        Ok(n) => panic!(
            "the second connection got an answer while the first held the only place: {:?}",
            String::from_utf8_lossy(&got[..n])
        ),
    }

    // The first connection is still served, then gives its place once idle.
    first.send("GET /first HTTP/1.1\r\nHost: t\r\n\r\n");
    let r = first.reply();
    assert!(r.text().starts_with("GET /first "), "{}", r.text());
    first.expect_closed();
    second
        .stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let r = second.reply();
    assert!(r.text().starts_with("GET /second "), "{}", r.text());
}

/// At the limit, idle keep-alive connections do not keep new clients out:
/// the one idle longest is closed to make room, as nginx does.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_the_longest_idle_connection_makes_room() {
    let server = TestServer::start(Server::new().max_connections(3), echo);
    let mut idle: Vec<Client> = (0..3)
        .map(|i| {
            let mut c = server.client();
            c.send(format!("GET /{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            assert_eq!(c.reply().status, 200);
            c
        })
        .collect();
    // The oldest becomes the newest idle connection again.
    idle[0].send("GET /again HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(idle[0].reply().status, 200);

    // Two new clients: connections 1 and 2, idle longest, close for them.
    let mut fresh: Vec<Client> = (0..2)
        .map(|i| {
            let mut c = server.client();
            c.send(format!("GET /new{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            let r = c.reply();
            assert!(
                r.text().starts_with(&format!("GET /new{i} ")),
                "{}",
                r.text()
            );
            c
        })
        .collect();
    idle[1].expect_closed();
    idle[2].expect_closed();
    // The others carry on.
    idle[0].send("GET /still HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(idle[0].reply().text().starts_with("GET /still "));
    for c in &mut fresh {
        c.send("GET /more HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(c.reply().text().starts_with("GET /more "));
    }
}

/// An idle HTTP/2 connection gives its place the same way, with a GOAWAY.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_an_idle_http2_connection_goes_away() {
    let server = TestServer::start(Server::new().max_connections(1), echo);
    let mut h2 = server.client();
    // The preface and an empty SETTINGS frame: a connection with no stream.
    h2.send(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0");
    // Wait for the server's SETTINGS: the connection is open and idle.
    while h2.buf.len() < 9 {
        assert!(h2.fill());
    }

    let mut c = server.client();
    c.send("GET /new HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().starts_with("GET /new "));

    // The HTTP/2 connection got a GOAWAY, then was closed.
    while h2.fill() {}
    let mut frames = Vec::new();
    let mut at = 0;
    while at + 9 <= h2.buf.len() {
        let len = u32::from_be_bytes([0, h2.buf[at], h2.buf[at + 1], h2.buf[at + 2]]) as usize;
        frames.push(h2.buf[at + 3]);
        at += 9 + len;
    }
    assert_eq!(frames.last(), Some(&7), "frame types {frames:?}");
}

/// Below `min_free_memory`, new connections are refused with a `503` that
/// names the code, and closed. A reserve larger than any machine's memory
/// stands in for a process near its memory limit (`scripts/idle-connections.sh`
/// runs the real thing in a container in CI); `0` turns the check off.
#[test]
fn new_connections_are_refused_while_memory_is_low() {
    let server = TestServer::start(Server::new().min_free_memory(usize::MAX), echo);
    for _ in 0..3 {
        let mut c = server.client();
        c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        let r = c.reply();
        assert_eq!(r.status, 503);
        assert_eq!(r.header("retry-after"), Some("1"));
        assert_eq!(r.header("connection"), Some("close"));
        assert!(r.text().starts_with("GIONG-E1121"), "{}", r.text());
        c.expect_closed();
    }

    let server = TestServer::start(Server::new().min_free_memory(0), echo);
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().status, 200);
}

/// Set by the one test that uses [`hogging`], once it has seen what it
/// waits for: the tasks that keep the worker busy end.
static HOGGED_ENOUGH: AtomicBool = AtomicBool::new(false);

/// Echoes, and on `/hog?ms=N` starts 64 tasks that each compute 1 ms per
/// turn for N ms: ready work waits about 64 ms for the worker.
async fn hogging(req: Request) -> Response {
    if req.path() == "/hog" {
        let ms: u64 = req
            .query()
            .unwrap_or("")
            .trim_start_matches("ms=")
            .parse()
            .unwrap();
        let until = Instant::now() + Duration::from_millis(ms);
        for _ in 0..64 {
            drop(giong::spawn(async move {
                while std::time::Instant::now() < until && !HOGGED_ENOUGH.load(Ordering::Relaxed) {
                    let turn = std::time::Instant::now();
                    while turn.elapsed() < Duration::from_millis(1) {
                        std::hint::spin_loop();
                    }
                    giong::yield_now().await;
                }
            }));
        }
        return Response::text("hogging");
    }
    echo(req).await
}

/// With `max_queue_delay`, a worker that work waits for longer than that
/// refuses part of the new requests with a `503` that names the code and
/// keeps the connection, and refuses new connections in the same share
/// (closing them); once it keeps up again, everything is served.
#[test]
fn past_the_memory_limit_new_work_is_refused() {
    // One page: less than the process holds, so the runtime refuses as soon
    // as it has read its memory.
    let server = TestServer::start_on(
        giong::Builder::new().memory_limit(4096),
        Server::new(),
        echo,
    );
    let start = Instant::now();
    loop {
        let mut c = server.client();
        c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        let r = c.reply();
        if r.status == 503 {
            assert_eq!(r.header("retry-after"), Some("1"));
            assert!(r.text().starts_with("GIONG-E0082"), "{}", r.text());
            break;
        }
        assert_eq!(r.status, 200, "{}", r.text());
        assert!(start.elapsed() < Duration::from_secs(10), "never refused");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_overloaded_worker_refuses_part_of_the_requests() {
    let server = TestServer::start(
        Server::new().max_queue_delay(Duration::from_millis(5)),
        hogging,
    );
    let mut c = server.client();
    // The worker stays busy until this test has seen a refusal, not for a
    // fixed time: how soon the server refuses goes by how many turns the
    // worker has had, and on a crowded machine those come slowly. With
    // less than a seventh of a CPU, a fixed 1.4 s ended with two requests
    // served and none refused (#929). After 20 seconds the checks below
    // fail the test.
    c.send("GET /hog?ms=20000 HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().text(), "hogging");
    let (mut served, mut refused, mut closed) = (0, 0, 0);
    let start = Instant::now();
    loop {
        let busy = start.elapsed();
        if (refused > 0 && busy >= Duration::from_millis(1400)) || busy >= Duration::from_secs(20) {
            break;
        }
        c.send("POST /x HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n\r\nhi");
        let r = c.reply();
        match r.status {
            200 => served += 1,
            503 => {
                assert_eq!(r.header("retry-after"), Some("1"));
                assert_eq!(r.header("connection"), None);
                assert!(r.text().starts_with("GIONG-E1135"), "{}", r.text());
                refused += 1;
            }
            other => panic!("{other}: {}", r.text()),
        }
        if (served + refused) % 8 == 0 {
            let mut fresh = server.client();
            fresh.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
            let r = fresh.reply();
            if r.status == 503 {
                // Refused at the accept (closed), or admitted and then its
                // request refused (kept).
                assert!(r.text().starts_with("GIONG-E1135"), "{}", r.text());
                if r.header("connection") == Some("close") {
                    fresh.expect_closed();
                    closed += 1;
                }
            } else {
                assert_eq!(r.status, 200, "{}", r.text());
            }
        }
    }
    HOGGED_ENOUGH.store(true, Ordering::Relaxed);
    assert!(refused > 0, "served {served}, refused none");
    assert!(served > 0, "refused all {refused}");
    eprintln!("served {served}, refused {refused}, connections refused {closed}");

    let start = Instant::now();
    loop {
        c.send("GET /again HTTP/1.1\r\nHost: t\r\n\r\n");
        if c.reply().status == 200 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "still refused");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A worker that keeps up refuses nothing, bursts included.
///
/// Whether it keeps up is also the machine's doing: a runner that stops
/// the process for longer than the 100 ms a wait must last before the
/// server admits less (138 ms on a macOS runner, #926) makes ready work
/// wait exactly as a worker that has fallen behind does, and the server is
/// right to refuse then. So a witness thread measures how late the machine
/// runs a thread that only sleeps, and, on Linux, how long the worker
/// itself waited for a CPU; a refusal counts against the server unless the
/// sleeps were late for that long one after the other, or the worker waited
/// that long in all, just before it. The sleeper alone misses a worker that
/// has to share its CPU: the scheduler runs a thread that wakes from a
/// sleep at once, ahead of the threads that keep a CPU busy, so it stays on
/// time while the worker waits (#1000: 110 ms under ThreadSanitizer, with
/// the other tests of this file on the same CPUs). On Windows, which keeps
/// no count of a thread's waits, the witness goes by the time the machine
/// had no CPU to spare (#1069).
#[test]
fn a_worker_that_keeps_up_refuses_nothing() {
    /// `max_queue_delay`. Under ThreadSanitizer every request costs the
    /// worker about ten times as long (this test alone, on one CPU: 1.6 s
    /// against 0.16 s of a release build), and so does the wait of what is
    /// queued behind it: the target grows with it, so that the same load
    /// is the same share of what the worker can do (#1000).
    const TARGET: Duration = Duration::from_millis(if cfg!(giong_tsan) { 50 } else { 5 });
    /// What the witness counts as a late sleep: the shortest target.
    const OVER: Duration = Duration::from_millis(5);
    /// For how long the witness must have been late, one sleep after the
    /// other, or the worker must have waited for a CPU in all, to excuse a
    /// refusal: half of the 100 ms that a wait above the target must last
    /// before the server admits less (`STANDING` in src/overload.rs), since
    /// the witness and the worker are not kept from running at exactly the
    /// same moments.
    const LATE: Duration = Duration::from_millis(50);
    /// How far back it may lie: the server admits everything again within
    /// half a second after the wait is back below the target.
    const BACK: Duration = Duration::from_secs(1);

    let pauses = Pauses::watch(OVER);
    let server = TestServer::start(Server::new().max_queue_delay(TARGET), echo);
    #[cfg(target_os = "linux")]
    pauses.include(server.worker_thread());
    let mut clients: Vec<Client> = (0..4).map(|_| server.client()).collect();
    let mut excused = 0;
    for round in 0..300 {
        for c in &mut clients {
            // A pipelined burst of 8.
            for i in 0..8 {
                c.send(format!("GET /{round}/{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            }
            for _ in 0..8 {
                let r = c.reply();
                if r.status == 503 {
                    let refused = Instant::now();
                    // The witness wakes from the same pause as the worker:
                    // time for it to write that down.
                    std::thread::sleep(Duration::from_millis(20));
                    let late = pauses.longest_since(refused.checked_sub(BACK).unwrap_or(refused));
                    assert!(
                        late >= LATE,
                        "refused although the machine kept up (in the second before, a thread \
                         that only sleeps, and the worker waiting for a CPU, were late for \
                         {late:?} at most): {}",
                        r.text()
                    );
                    assert!(r.text().starts_with("GIONG-E1135"), "{}", r.text());
                    excused += 1;
                    continue;
                }
                assert_eq!(r.status, 200, "{}", r.text());
            }
        }
    }
    if excused > 0 {
        eprintln!(
            "{excused} of {} requests were refused while the machine kept this process from running",
            300 * 4 * 8
        );
    }
}

#[test]
fn file_bodies_are_copied_over_a_unix_socket() {
    use crate::BlockingUnix as UnixStream;

    let data = file_data(700_001);
    let tmp = TempFile::new("file-unix", &data);
    let path = std::env::temp_dir().join(format!("giong-http-{}-file.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let (tx, rx) = mpsc::channel();
    let (server_path, handler) = (path.clone(), file_handler(tmp.0.clone()));
    let thread = std::thread::spawn(move || {
        rt.run(move |_| {
            let (tx, path, handler) = (tx.clone(), server_path.clone(), handler.clone());
            async move {
                let listener = giong::net::UnixListener::bind(path).unwrap();
                tx.send(()).unwrap();
                Server::new().serve_unix(listener, handler).await;
            }
        })
        .unwrap();
    });
    rx.recv().unwrap();
    let mut stream = UnixStream::connect(&path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(b"GET /file HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut all = Vec::new();
    stream.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&all[..end]).into_owned();
    assert!(head.contains("Content-Length: 700001\r\n"), "{head}");
    assert!(all[end..] == data[..]);
    handle.shutdown();
    thread.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

thread_local! {
    /// Requests the `/hoard` route keeps until `/release`.
    static HOARD: RefCell<Vec<Request>> = const { RefCell::new(Vec::new()) };
}

/// Echoes the body's length; `/hoard` keeps the request, `/release` drops
/// the kept ones.
async fn budgeted(req: Request) -> Response {
    let len = req.body().len();
    match req.path() {
        "/hoard" => HOARD.with(|kept| kept.borrow_mut().push(req)),
        "/release" => HOARD.with(|kept| kept.borrow_mut().clear()),
        _ => {}
    }
    Response::text(format!("got {len}"))
}

/// Sends the head of a `POST` of `len` bytes with `Expect: 100-continue`
/// and returns the first answer: `100` if the server would take the body.
fn probe(server: &TestServer, len: usize) -> Reply {
    let mut c = server.client();
    c.send(format!(
        "POST / HTTP/1.1\r\nHost: t\r\nExpect: 100-continue\r\nContent-Length: {len}\r\n\r\n"
    ));
    c.reply()
}

/// Probes until the server refuses a body of `len` bytes: the bytes sent
/// before have arrived and been counted.
fn wait_until_refused(server: &TestServer, len: usize) -> Reply {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let reply = probe(server, len);
        if reply.status != 100 {
            return reply;
        }
        assert!(Instant::now() < until, "a {len}-byte body is still taken");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn requests_being_received_share_a_budget_per_worker() {
    let server = TestServer::start(
        Server::new().max_buffered_request_bytes(64 * 1024),
        budgeted,
    );

    // A slow upload holds 40,000 bytes of its 50,000.
    let mut slow = server.client();
    slow.send("POST /a HTTP/1.1\r\nHost: t\r\nContent-Length: 50000\r\n\r\n");
    slow.send(vec![b'a'; 40_000]);

    // Another 40,000 bytes do not fit next to it: refused before the body
    // is read, with a code and a time to retry.
    let refused = wait_until_refused(&server, 40_000);
    assert_eq!(refused.status, 503);
    assert_eq!(refused.header("retry-after"), Some("1"));
    assert_eq!(refused.header("connection"), Some("close"));
    assert!(
        refused.text().starts_with("GIONG-E1120"),
        "{}",
        refused.text()
    );

    // Small requests still get through, and so does a body that fits.
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().text(), "got 0");
    c.send(format!(
        "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 20000\r\n\r\n{}",
        "b".repeat(20_000)
    ));
    assert_eq!(c.reply().text(), "got 20000");

    // A body whose length is not announced is refused once it grows past
    // what is left; chunked, the decoded copy counts too.
    let mut chunked = server.client();
    chunked.send("POST / HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n");
    for _ in 0..10 {
        if chunked
            .stream
            .write_all(format!("1000\r\n{}\r\n", "c".repeat(4096)).as_bytes())
            .is_err()
        {
            break;
        }
    }
    let cut = chunked.reply();
    assert_eq!(cut.status, 503);
    assert!(cut.text().starts_with("GIONG-E1120"));

    // The slow upload finishes; its bytes go back once it is answered, and
    // the refused upload now fits.
    slow.send(vec![b'a'; 10_000]);
    assert_eq!(slow.reply().text(), "got 50000");
    assert_eq!(probe(&server, 40_000).status, 100);

    // Larger than the whole budget: no retry can help.
    assert_eq!(probe(&server, 70_000).status, 413);
}

#[test]
fn a_request_kept_by_its_handler_keeps_its_share_of_the_budget() {
    let server = TestServer::start(
        Server::new().max_buffered_request_bytes(64 * 1024),
        budgeted,
    );
    let mut c = server.client();
    c.send(format!(
        "POST /hoard HTTP/1.1\r\nHost: t\r\nContent-Length: 50000\r\n\r\n{}",
        "h".repeat(50_000)
    ));
    assert_eq!(c.reply().text(), "got 50000");
    // The handler still holds those bytes.
    assert_eq!(probe(&server, 30_000).status, 503);
    c.send("GET /release HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().text(), "got 0");
    assert_eq!(probe(&server, 30_000).status, 100);
}

#[test]
fn the_budget_shows_in_debug_and_defaults_to_auto() {
    let text = format!("{:?}", Server::new());
    assert!(text.contains("max_buffered_request_bytes: auto"), "{text}");
    let text = format!("{:?}", Server::new().max_buffered_request_bytes(1234));
    assert!(text.contains("max_buffered_request_bytes: 1234"), "{text}");
}

/// Answers with the body's length and a checksum that notices any byte out
/// of place.
async fn checksum(req: Request) -> Response {
    Response::text(checksum_of(req.body()))
}

fn checksum_of(body: &[u8]) -> String {
    let sum = body.iter().enumerate().fold(0u64, |a, (i, &b)| {
        a.wrapping_mul(31).wrapping_add(u64::from(b) ^ i as u64)
    });
    format!("{} {sum}", body.len())
}

/// Bodies from 64 KiB up are received straight into the request buffer
/// (`Transport::recv_into`). Large and small requests in turn on one
/// connection, some pipelined behind a large body, some sent in pieces or
/// after `100 Continue`: each body arrives whole and in order.
#[test]
fn large_bodies_arrive_whole_between_other_requests() {
    let server = TestServer::start(Server::new().max_body_size(4 << 20), checksum);
    let mut c = server.client();
    let body = |len: usize, seed: u8| -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
            .collect()
    };
    let post = |len: usize| format!("POST /u HTTP/1.1\r\nHost: t\r\nContent-Length: {len}\r\n\r\n");
    for (round, &len) in [70_000usize, 10, 1 << 20, 65_536, 300_000, 3 << 20]
        .iter()
        .enumerate()
    {
        let b = body(len, round as u8);
        // A large body, with a small request pipelined right behind it.
        let mut bytes = post(len).into_bytes();
        bytes.extend_from_slice(&b);
        bytes.extend_from_slice(b"GET /after HTTP/1.1\r\nHost: t\r\n\r\n");
        c.send(&bytes);
        let r = c.reply();
        assert_eq!(
            (r.status, r.text()),
            (200, checksum_of(&b).as_str()),
            "round {round}"
        );
        let r = c.reply();
        assert_eq!((r.status, r.text()), (200, "0 0"), "round {round}");
        // The same body in pieces, with pauses between them.
        c.send(post(len));
        for piece in b.chunks(len / 3 + 1) {
            std::thread::sleep(Duration::from_millis(5));
            c.send(piece);
        }
        let r = c.reply();
        assert_eq!(
            (r.status, r.text()),
            (200, checksum_of(&b).as_str()),
            "round {round}"
        );
    }
    // After `100 Continue`.
    let b = body(500_000, 9);
    c.send("POST /u HTTP/1.1\r\nHost: t\r\nContent-Length: 500000\r\nExpect: 100-continue\r\n\r\n");
    while !c.buf.ends_with(b"\r\n\r\n") {
        assert!(c.fill());
    }
    assert_eq!(c.buf, b"HTTP/1.1 100 Continue\r\n\r\n");
    c.buf.clear();
    c.send(&b);
    let r = c.reply();
    assert_eq!((r.status, r.text()), (200, checksum_of(&b).as_str()));
}

/// Bodies of 64 KiB and more are received straight into the request buffer,
/// and charged against the worker's budget as they arrive, like any other:
/// two uploads admitted together cannot both hold more than the budget.
#[test]
fn large_bodies_received_straight_into_the_buffer_are_charged_as_they_arrive() {
    let server = TestServer::start(
        Server::new().max_buffered_request_bytes(256 * 1024),
        budgeted,
    );
    let head = "POST /big HTTP/1.1\r\nHost: t\r\nContent-Length: 200000\r\n\r\n";
    // Both are admitted while nothing is held yet.
    let mut a = server.client();
    let mut b = server.client();
    a.send(head);
    b.send(head);
    std::thread::sleep(Duration::from_millis(100));

    // The first holds 150,000 bytes: a probe for as much again is refused.
    a.send(vec![b'a'; 150_000]);
    let refused = wait_until_refused(&server, 150_000);
    assert_eq!(refused.status, 503);

    // The second sends as much: it does not fit next to the first, and is
    // refused once its bytes arrive.
    let _ = b.stream.write_all(&vec![b'b'; 150_000]);
    let cut = b.reply();
    assert_eq!(cut.status, 503);
    assert!(cut.text().starts_with("GIONG-E1120"), "{}", cut.text());

    // The first completes.
    a.send(vec![b'a'; 50_000]);
    assert_eq!(a.reply().text(), "got 200000");
}

/// Writes down what `/proc/net/tcp` says of one socket of this process, for
/// a test that has to tell a server that acts late from a kernel that
/// delivers late: its state (`01` is established, others are closed), the
/// bytes it has not had acknowledged, and its timer (`01` retransmits, `04`
/// probes a closed window) with how often that has fired in a row.
#[cfg(target_os = "linux")]
struct SocketLog {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<(Instant, String)>>>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl SocketLog {
    /// Looks at the socket from `local` to `remote` ten times a second.
    fn watch(local: SocketAddr, remote: SocketAddr) -> SocketLog {
        let hex = |addr: SocketAddr| match addr {
            SocketAddr::V4(a) => {
                format!(
                    "{:08X}:{:04X}",
                    u32::from_ne_bytes(a.ip().octets()),
                    a.port()
                )
            }
            SocketAddr::V6(_) => unreachable!("the tests' servers listen on 127.0.0.1"),
        };
        let ends = [hex(local), hex(remote)];
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stopped, log) = (stop.clone(), seen.clone());
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let table = std::fs::read_to_string("/proc/net/tcp").unwrap_or_default();
                let socket = table.lines().find_map(|line| {
                    let mut fields = line.split_whitespace().skip(1);
                    let is = fields.next()? == ends[0] && fields.next()? == ends[1];
                    let mut field = |name: &str| Some(format!("{name} {} ", fields.next()?));
                    is.then_some(())?;
                    Some(
                        field("state")?
                            + &field("unsent:unread")?
                            + &field("timer")?
                            + &field("fired")?,
                    )
                });
                let socket = socket.unwrap_or_else(|| "gone".into());
                log.lock().unwrap().push((Instant::now(), socket));
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        SocketLog {
            stop,
            seen,
            thread: Some(thread),
        }
    }

    /// Everything seen, one line a look, with the time since `start`.
    fn since(&self, start: Instant) -> String {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .map(|(at, line)| format!("{:?}: {line}\n", at.saturating_duration_since(start)))
            .collect()
    }
}

#[cfg(target_os = "linux")]
impl Drop for SocketLog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The write timeout counts from the last progress of a write, not from its
/// start: a large answer to a client that keeps reading, slowly, goes out
/// whole even when that takes far longer than the timeout. A client that
/// stops reading loses the connection one timeout after the last progress.
#[test]
fn the_write_timeout_counts_from_the_last_progress() {
    const LEN: usize = 32 << 20;
    async fn large(_req: Request) -> Response {
        Response::new(200).body(vec![b'x'; LEN])
    }
    let server = TestServer::start(Server::new().write_timeout(Duration::from_secs(1)), large);
    // Read the whole answer: the head, then `LEN` bytes of body.
    let read_all = |pace: Option<Duration>| {
        let mut c = server.client();
        #[cfg(target_os = "linux")]
        let sending = SocketLog::watch(server.addr, c.stream.local_addr().unwrap());
        c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        let start = Instant::now();
        // When the longest wait for more bytes began, and how long it was.
        let mut longest = (Duration::ZERO, Duration::ZERO);
        let mut got = 0usize;
        let mut buf = vec![0u8; 256 * 1024];
        let mut paced = 0;
        loop {
            let asked = start.elapsed();
            let read = c.stream.read(&mut buf);
            let waited = start.elapsed() - asked;
            if waited > longest.1 {
                longest = (asked, waited);
            }
            match read {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
            // A pause after each 256 KiB.
            if let Some(pace) = pace {
                if got - paced >= buf.len() {
                    paced = got;
                    std::thread::sleep(pace);
                }
            }
            if got > LEN {
                break;
            }
        }
        let took = start.elapsed();
        if got <= LEN {
            // #1105: which side was late? A server that has closed no longer
            // shows as established, however long the kernel then takes to
            // deliver what it had accepted.
            eprintln!(
                "the longest wait for bytes began at {:?} and took {:?}",
                longest.0, longest.1
            );
            #[cfg(target_os = "linux")]
            eprintln!(
                "the server's socket (/proc/net/tcp):\n{}",
                sending.since(start)
            );
        }
        (got, took)
    };
    // About 10 MB a second: some seconds for the part that does not fit in
    // the sockets' buffers, well past the 1 s timeout. The timeout leaves
    // room for a slow CI machine that pauses the reader now and then (a
    // 300 ms one cut the answer on a macOS runner).
    let (got, took) = read_all(Some(Duration::from_millis(25)));
    assert!(
        got > LEN,
        "the answer was cut after {got} bytes, in {took:?}"
    );
    assert!(took > Duration::from_secs(2), "{took:?}");

    // A client that takes nothing more after its first read is dropped.
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    let mut buf = vec![0u8; 64 * 1024];
    let mut got = c.stream.read(&mut buf).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    loop {
        match c.stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    assert!(got < LEN, "a stalled client got the whole answer");
}

/// A client that takes a little all the time gets its answer whole.
#[cfg(target_os = "linux")]
#[test]
fn a_client_that_takes_a_little_all_the_time_is_not_cut_off() {
    const LEN: usize = 6 << 20;
    async fn large(_req: Request) -> Response {
        Response::new(200).body(vec![b'x'; LEN])
    }
    let timeout = Duration::from_millis(1500);
    let server = TestServer::start(Server::new().write_timeout(timeout), large);
    slow_reader::gets_it_whole(timeout, LEN, || {
        let mut c = server.client();
        c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        c.stream
    });
}

/// A blocking client of a Unix socket, as another program would connect:
/// the standard library's on Unix, socket2's on Windows, whose standard
/// library has no Unix sockets.
#[cfg(unix)]
use std::os::unix::net::UnixStream as BlockingUnix;

#[cfg(windows)]
struct BlockingUnix;

#[cfg(windows)]
impl BlockingUnix {
    fn connect(path: impl AsRef<std::path::Path>) -> std::io::Result<socket2::Socket> {
        let sock = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        sock.connect(&socket2::SockAddr::unix(path)?)?;
        Ok(sock)
    }
}

/// Opens a connection to `server` from `ip`, another loopback address.
#[cfg(target_os = "linux")]
fn client_from(server: &TestServer, ip: &str) -> Client {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    let local: SocketAddr = format!("{ip}:0").parse().unwrap();
    socket.bind(&local.into()).unwrap();
    socket.connect(&server.addr.into()).unwrap();
    let stream: TcpStream = socket.into();
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    Client {
        stream,
        buf: Vec::new(),
    }
}

/// Retries a request on new connections until one is answered `200`: a
/// connection the client closed frees its place once the server has seen
/// the close, a moment later.
fn served_again(server: &TestServer) -> Client {
    let start = Instant::now();
    loop {
        let mut c = server.client();
        c.send("GET /again HTTP/1.1\r\nHost: t\r\n\r\n");
        let r = c.reply();
        if r.status == 200 {
            return c;
        }
        assert_eq!(r.status, 429, "{}", r.text());
        assert!(start.elapsed() < Duration::from_secs(10), "still refused");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Past `max_connections_per_ip`, an address's next connection is refused
/// with a `429` that names the code, and closed; its other connections, and
/// a connection it closes giving its place back, are not affected.
#[test]
fn connections_past_max_connections_per_ip_are_refused() {
    let server = TestServer::start(Server::new().max_connections_per_ip(2), echo);
    // One used and idle, one that has sent nothing.
    let mut used = server.client();
    used.send("GET /used HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(used.reply().status, 200);
    let mut quiet = server.client();

    for _ in 0..3 {
        let mut c = server.client();
        c.send("GET /third HTTP/1.1\r\nHost: t\r\n\r\n");
        let r = c.reply();
        assert_eq!(r.status, 429);
        assert_eq!(r.header("retry-after"), Some("1"));
        assert_eq!(r.header("connection"), Some("close"));
        assert!(r.text().starts_with("GIONG-E1124"), "{}", r.text());
        c.expect_closed();
    }

    // The two keep being served.
    used.send("GET /still HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(used.reply().text().starts_with("GET /still "));
    quiet.send("GET /late HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(quiet.reply().text().starts_with("GET /late "));

    // Closing one gives its place to the next.
    drop(quiet);
    let mut again = served_again(&server);
    again.send("GET /more HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(again.reply().status, 200);
}

/// The limit is per address: another address is served while one is at it.
#[cfg(target_os = "linux")]
#[test]
fn max_connections_per_ip_counts_each_address_on_its_own() {
    let server = TestServer::start(Server::new().max_connections_per_ip(1), echo);
    let _held = client_from(&server, "127.0.0.1");
    let mut refused = client_from(&server, "127.0.0.1");
    refused.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(refused.reply().status, 429);

    let mut other = client_from(&server, "127.0.0.2");
    other.send("GET /other HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(other.reply().text().starts_with("GET /other "));
}

/// At `max_connections`, a connection past its address's share is refused
/// before an idle connection is asked to make room for it.
#[cfg(unix)]
#[test]
fn a_connection_past_its_address_share_makes_no_idle_connection_close() {
    let server = TestServer::start(
        Server::new().max_connections(2).max_connections_per_ip(2),
        echo,
    );
    let mut idle: Vec<Client> = (0..2)
        .map(|i| {
            let mut c = server.client();
            c.send(format!("GET /{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            assert_eq!(c.reply().status, 200);
            c
        })
        .collect();
    let mut c = server.client();
    c.send("GET /third HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().status, 429);
    for (i, c) in idle.iter_mut().enumerate() {
        c.send(format!("GET /again{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
        let r = c.reply();
        assert!(
            r.text().starts_with(&format!("GET /again{i} ")),
            "{}",
            r.text()
        );
    }
}

/// `first_request_timeout` bounds the wait for the first request's head,
/// counted from the accept: a connection that sends nothing is closed
/// without an answer, one that trickles a head gets `408`. The body, and
/// the requests after the first, are not counted.
#[test]
fn the_first_request_has_first_request_timeout_for_its_head() {
    let server = TestServer::start(
        Server::new()
            .first_request_timeout(Duration::from_millis(200))
            .request_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(5)),
        echo,
    );

    // Nothing sent: closed silently, well before the idle timeout. The
    // clock starts before the connect: the server counts from its accept,
    // and this thread can lose its CPU between the two.
    let start = Instant::now();
    let mut c = server.client();
    c.expect_closed();
    assert!(start.elapsed() >= Duration::from_millis(200));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );

    // Half a head, then silence: 408 at the first deadline, not at the
    // request timeout.
    let mut c = server.client();
    let start = Instant::now();
    c.send("GET / HTTP/1.1\r\nHost:");
    assert_eq!(c.reply().status, 408);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );

    // The head in time, the body after the deadline: served.
    let mut c = server.client();
    c.send("POST /slow HTTP/1.1\r\nHost: t\r\nContent-Length: 3\r\n\r\n");
    std::thread::sleep(Duration::from_millis(400));
    c.send("abc");
    let r = c.reply();
    assert_eq!((r.status, r.header("x-body-len")), (200, Some("3")));

    // After the first request, an idle connection has `idle_timeout`.
    std::thread::sleep(Duration::from_millis(400));
    c.send("GET /second HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().starts_with("GET /second "));
}

/// Without `first_request_timeout`, a new connection waits `idle_timeout`
/// for its first byte, as before.
#[test]
fn without_first_request_timeout_the_first_request_waits_idle_timeout() {
    let server = TestServer::start(
        Server::new()
            .request_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_millis(600)),
        echo,
    );
    // Before the connect: the server counts from its accept.
    let start = Instant::now();
    let mut c = server.client();
    c.expect_closed();
    assert!(start.elapsed() >= Duration::from_millis(600));
}

#[test]
fn the_new_limits_show_in_debug_and_default_to_off() {
    let text = format!("{:?}", Server::new());
    assert!(text.contains("max_connections_per_ip: 0"), "{text}");
    assert!(text.contains("first_request_timeout: 0ns"), "{text}");
    let text = format!(
        "{:?}",
        Server::new()
            .max_connections_per_ip(64)
            .first_request_timeout(Duration::from_secs(10))
    );
    assert!(text.contains("max_connections_per_ip: 64"), "{text}");
    assert!(text.contains("first_request_timeout: 10s"), "{text}");
}

// ------------------------------------------------------------------ parking

/// Idle connections park (their tasks end) and are served again when their
/// next request comes, however it arrives.
#[test]
fn parked_connections_serve_their_next_request() {
    let server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut clients: Vec<Client> = (0..3)
        .map(|i| {
            let mut c = server.client();
            c.send(format!("GET /{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            assert!(c.reply().text().starts_with(&format!("GET /{i} ")));
            c
        })
        .collect();
    // No task is left for them.
    server.wait_for_tasks(base);

    // A request in one piece.
    clients[0].send("GET /a HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(clients[0].reply().text().starts_with("GET /a "));
    // In two, the second after a pause.
    clients[1].send("POST /b HTTP/1.1\r\nHost: t\r\n");
    std::thread::sleep(Duration::from_millis(30));
    clients[1].send("Content-Length: 3\r\n\r\nxyz");
    let r = clients[1].reply();
    assert!(r.text().starts_with("POST /b "), "{}", r.text());
    assert!(r.text().ends_with("body=xyz"), "{}", r.text());
    // Two pipelined.
    clients[2].send("GET /c1 HTTP/1.1\r\nHost: t\r\n\r\nGET /c2 HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(clients[2].reply().text().starts_with("GET /c1 "));
    assert!(clients[2].reply().text().starts_with("GET /c2 "));
    server.wait_for_tasks(base);

    // Requests sent around the moment the connection parks.
    let c = &mut clients[0];
    for i in 0..20 {
        std::thread::sleep(Duration::from_millis(40 + 2 * i));
        c.send(format!("GET /r{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
        let r = c.reply();
        assert!(r.text().starts_with(&format!("GET /r{i} ")), "{}", r.text());
    }

    // A client that closes a parked connection: the server closes it too.
    let closed = clients.pop().unwrap();
    drop(closed);
    let mut half = clients.pop().unwrap();
    half.send("GET /last HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
    assert!(half.reply().text().starts_with("GET /last "));
    half.expect_closed();
    server.wait_for_tasks(base);
    clients[0].send("GET /still HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(clients[0].reply().text().starts_with("GET /still "));
}

/// A parked connection keeps its idle timeout.
#[test]
fn parked_connections_close_at_their_idle_timeout() {
    let server = TestServer::start(
        Server::new()
            .park_idle_after(Duration::from_millis(50))
            .idle_timeout(Duration::from_millis(400)),
        echo,
    );
    let base = server.tasks();
    let mut c = server.client();
    // Before the request: the server counts from its answer.
    let start = Instant::now();
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().status, 200);
    server.wait_for_tasks(base);
    c.expect_closed();
    assert!(
        start.elapsed() >= Duration::from_millis(350),
        "{:?}",
        start.elapsed()
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    server.wait_for_tasks(base);
}

/// A connection that parks while the sweeper waits only for the release of
/// a burst's memory (nothing else parked) still closes at its idle timeout,
/// not at the release.
///
/// A busy machine closes it late too (Windows CI: 409 ms late once), so one
/// close on time out of five is enough: at the release none is.
#[test]
fn a_parked_connection_closes_on_time_while_a_release_waits() {
    let server = TestServer::start(
        Server::new()
            .park_idle_after(Duration::from_millis(50))
            .idle_timeout(Duration::from_millis(200)),
        echo,
    );
    let base = server.tasks();
    let request = "GET / HTTP/1.1\r\nHost: t\r\n\r\n";
    let mut took = Vec::new();
    while !took.iter().any(|t| *t < Duration::from_millis(600)) {
        assert!(took.len() < 5, "{took:?}");
        // A burst of 64 parks, then 64 more within the release's wait (new
        // connections: those of the first burst may reach their idle timeout
        // first on a slow machine).
        for _ in 0..2 {
            let burst: Vec<Client> = (0..64)
                .map(|_| {
                    let mut c = server.client();
                    c.send(request);
                    assert_eq!(c.reply().status, 200);
                    c
                })
                .collect();
            server.wait_for_tasks(base);
            drop(burst);
            server.wait_for_tasks(base);
        }
        // Nothing parked any more, and the next release is up to 1 s away.
        let mut c = server.client();
        c.send(request);
        assert_eq!(c.reply().status, 200);
        let start = Instant::now();
        c.expect_closed();
        took.push(start.elapsed());
    }
}

/// The shutdown closes parked connections (after `shutdown_linger`).
#[test]
fn shutdown_closes_parked_connections() {
    let mut server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut idle: Vec<Client> = (0..3)
        .map(|_| {
            let mut c = server.client();
            c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
            assert_eq!(c.reply().status, 200);
            c
        })
        .collect();
    server.wait_for_tasks(base);
    let stopped_after = server.stop();
    for c in &mut idle {
        c.expect_closed();
    }
    // Not the 20 s grace period.
    assert!(stopped_after < Duration::from_secs(10), "{stopped_after:?}");
}

/// At the connection limit, a parked connection makes room as an idle one
/// does.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_a_parked_connection_makes_room() {
    let server = TestServer::start(
        Server::new()
            .max_connections(2)
            .park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut idle: Vec<Client> = (0..2)
        .map(|i| {
            let mut c = server.client();
            c.send(format!("GET /{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            assert_eq!(c.reply().status, 200);
            c
        })
        .collect();
    server.wait_for_tasks(base);
    let mut fresh = server.client();
    fresh.send("GET /new HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(fresh.reply().text().starts_with("GET /new "));
    idle[0].expect_closed();
    idle[1].send("GET /still HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(idle[1].reply().text().starts_with("GET /still "));
}

/// Parking is off when it would not come before the idle timeout.
#[test]
fn parking_is_off_from_the_idle_timeout() {
    let server = TestServer::start(
        Server::new()
            .park_idle_after(Duration::from_secs(60))
            .idle_timeout(Duration::from_secs(60)),
        echo,
    );
    let base = server.tasks();
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
    assert_eq!(c.reply().status, 200);
    std::thread::sleep(Duration::from_millis(100));
    // The connection keeps its task.
    assert_eq!(server.tasks(), base + 1);
}
