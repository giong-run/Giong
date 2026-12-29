//! The cases: what one operation is, and how it is set up.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use giong::net::{TcpListener, TcpStream, UdpSocket};
use giong_http::{Request, Response, Server};

use crate::Meter;

type Run = for<'a> fn(&'a Meter) -> Pin<Box<dyn Future<Output = ()> + 'a>>;

pub struct Case {
    pub name: &'static str,
    pub what: &'static str,
    pub run: Run,
}

macro_rules! case {
    ($name:literal, $what:literal, $f:path) => {
        Case {
            name: $name,
            what: $what,
            run: |m| Box::pin($f(m)),
        }
    };
}

pub const CASES: &[Case] = &[
    case!(
        "spawn",
        "spawn a task that returns at once and await it",
        spawn
    ),
    case!(
        "yield",
        "yield_now: one trip through the run queue",
        yield_now
    ),
    case!(
        "oneshot",
        "a oneshot channel: create, send, receive",
        oneshot
    ),
    case!(
        "channel",
        "a round trip between two tasks over two bounded channels",
        channel
    ),
    case!(
        "timeout",
        "a timeout around a future that is ready at once: arm and disarm a timer",
        timeout
    ),
    case!(
        "tcp-echo",
        "64 bytes to a TCP echo task and back over loopback",
        tcp_echo
    ),
    case!(
        "udp-echo",
        "a 64-byte datagram to a UDP echo task and back",
        udp_echo
    ),
    case!(
        "conn-churn",
        "connect, accept, one byte each way, close: a short-lived TCP connection",
        conn_churn
    ),
    case!(
        "file-read",
        "read 4 KiB at an offset of an open file (page cache)",
        file_read
    ),
    case!(
        "http1",
        "giong-http server, HTTP/1.1 GET /json, raw keep-alive client",
        http1
    ),
    case!(
        "http1-browser",
        "giong-http server, HTTP/1.1 GET /json with a browser's 15 headers, raw keep-alive client",
        http1_browser
    ),
    case!(
        "http1-client",
        "giong-http client to giong-http server, HTTP/1.1 GET /json",
        http1_client
    ),
    case!(
        "h2",
        "giong-http client to giong-http server, HTTP/2 (prior knowledge) GET /json",
        h2
    ),
    case!(
        "h2-streams",
        "giong-http client to giong-http server, ten HTTP/2 GET /json at once on one connection",
        h2_streams
    ),
    case!(
        "https",
        "giong-http client to giong-http server over TLS (rustls), HTTP/1.1 GET /json",
        https
    ),
    case!(
        "web",
        "giong-web router (3 routes, a path parameter) on giong-http, raw client",
        web
    ),
    case!(
        "redis-get",
        "giong-redis GET against an in-process fake server",
        crate::db::redis_get
    ),
    case!(
        "postgres-query",
        "giong-postgres query with one parameter and one row, fake server",
        crate::db::postgres_query
    ),
    case!(
        "mysql-query",
        "giong-mysql query with one parameter and one row, fake server",
        crate::db::mysql_query
    ),
    // Built only with `--features lanes`: wake-path studies, not in the
    // baseline.
    #[cfg(feature = "lanes")]
    case!(
        "pingpong",
        "a round trip over two unbounded mpsc channels",
        crate::lanes::pingpong
    ),
    #[cfg(feature = "lanes")]
    case!(
        "pingpong-local",
        "pingpong over sync::local unbounded channels",
        crate::lanes::pingpong_local
    ),
    #[cfg(feature = "lanes")]
    case!(
        "mpsc-stream",
        "one value streamed over an unbounded mpsc channel, yield every 64",
        crate::lanes::mpsc_stream
    ),
    #[cfg(feature = "lanes")]
    case!(
        "mpsc-stream-local",
        "mpsc-stream over sync::local",
        crate::lanes::mpsc_stream_local
    ),
    #[cfg(feature = "lanes")]
    case!(
        "bounded4",
        "one value from 4 producers through a bounded(128) channel",
        crate::lanes::bounded4
    ),
    #[cfg(feature = "lanes")]
    case!(
        "bounded4-local",
        "bounded4 over sync::local",
        crate::lanes::bounded4_local
    ),
    #[cfg(feature = "lanes")]
    case!(
        "channel-local",
        "the channel case over sync::local",
        crate::lanes::channel_local
    ),
    #[cfg(feature = "lanes")]
    case!(
        "mutex",
        "giong::sync::Mutex lock and unlock, uncontended",
        crate::lanes::mutex
    ),
    #[cfg(feature = "lanes")]
    case!(
        "notify",
        "Notify::notify_one then notified().await",
        crate::lanes::notify
    ),
    #[cfg(feature = "lanes")]
    case!(
        "rr-busy",
        "pingpong while 64 other tasks keep yielding",
        crate::lanes::rr_busy
    ),
    // Built only with `--features arena` (Rust 1.100), by bench/arena.sh:
    // not in the baseline, whose compiler is older.
    #[cfg(feature = "arena")]
    case!(
        "postgres-query-in",
        "postgres-query with the rows in a giong::arena::Arena made per request",
        crate::db::postgres_query_in
    ),
    #[cfg(feature = "arena")]
    case!(
        "mysql-query-in",
        "mysql-query with the rows in a giong::arena::Arena made per request",
        crate::db::mysql_query_in
    ),
];

type Idle = for<'a> fn(&'static str, usize) -> Pin<Box<dyn Future<Output = ()>>>;

/// How many connections the idle client opens before it waits for the
/// server to have accepted them (see [`idle`]).
const IDLE_BATCH: usize = 32;

pub struct IdleCase {
    pub name: &'static str,
    pub what: &'static str,
    pub run: Idle,
}

pub const IDLE: &[IdleCase] = &[
    IdleCase {
        name: "idle-http1",
        what: "heap and RSS per idle HTTP/1.1 connection of giong-http's server",
        run: |name, n| Box::pin(idle(name, n, Proto::Http1)),
    },
    IdleCase {
        name: "idle-h2",
        what: "heap and RSS per idle HTTP/2 connection, after one request",
        run: |name, n| Box::pin(idle(name, n, Proto::Http2)),
    },
    IdleCase {
        name: "idle-https",
        what: "heap and RSS per idle HTTPS (HTTP/1.1 over rustls) connection, after one request",
        run: |name, n| Box::pin(idle(name, n, Proto::Https)),
    },
    IdleCase {
        name: "idle-h2-tls",
        what: "heap and RSS per idle HTTP/2-over-TLS (ALPN h2) connection, after one request",
        run: |name, n| Box::pin(idle(name, n, Proto::H2Tls)),
    },
];

#[derive(Clone, Copy, PartialEq)]
enum Proto {
    Http1,
    Http2,
    Https,
    H2Tls,
}

async fn spawn(m: &Meter) {
    for i in m.iter() {
        let v = giong::spawn(async move { i })
            .await
            .expect("the task returned");
        std::hint::black_box(v);
    }
}

async fn yield_now(m: &Meter) {
    for _ in m.iter() {
        giong::yield_now().await;
    }
}

async fn oneshot(m: &Meter) {
    for i in m.iter() {
        let (tx, rx) = giong::sync::oneshot::channel();
        tx.send(i).expect("the receiver is alive");
        std::hint::black_box(rx.await.expect("sent"));
    }
}

async fn channel(m: &Meter) {
    let (to_echo, mut echo_rx) = giong::sync::mpsc::bounded::<u64>(16);
    let (back, mut rx) = giong::sync::mpsc::bounded::<u64>(16);
    let echo = giong::spawn(async move {
        while let Some(v) = echo_rx.recv().await {
            if back.send(v).await.is_err() {
                return;
            }
        }
    });
    for i in m.iter() {
        to_echo.send(i).await.expect("the echo task is alive");
        std::hint::black_box(rx.recv().await.expect("echoed"));
    }
    drop(to_echo);
    let _ = echo.await;
}

async fn timeout(m: &Meter) {
    for i in m.iter() {
        let v = giong::time::timeout(Duration::from_secs(60), async move { i }).await;
        std::hint::black_box(v.expect("ready at once"));
    }
}

/// A listener on a free loopback port, and its address.
fn listen() -> (TcpListener, std::net::SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let addr = listener.local_addr().expect("its address");
    (listener, addr)
}

async fn tcp_echo(m: &Meter) {
    let (listener, addr) = listen();
    let server = giong::spawn(async move {
        let stream = listener.accept().await.expect("accept");
        loop {
            let Ok(data) = stream.recv().await else {
                return;
            };
            if data.is_empty() {
                return;
            }
            let reply = data.to_vec();
            drop(data);
            if stream.write_all(reply).await.0.is_err() {
                return;
            }
        }
    });
    let stream = TcpStream::connect(addr).await.expect("connect");
    stream.set_nodelay(true).expect("nodelay");
    static PING: [u8; 64] = [7; 64];
    for _ in m.iter() {
        stream.write_all(&PING[..]).await.0.expect("write");
        let mut got = 0;
        while got < PING.len() {
            let data = stream.recv().await.expect("recv");
            assert!(!data.is_empty(), "the echo task closed");
            got += data.len();
        }
    }
    drop(stream);
    let _ = server.await;
}

/// One short-lived connection per operation: the client connects, sends a
/// byte, reads the answer and closes; the server task accepts, answers and
/// closes. What a connection costs to set up and tear down, both ends.
async fn conn_churn(m: &Meter) {
    let (listener, addr) = listen();
    let server = giong::spawn(async move {
        loop {
            let Ok(stream) = listener.accept().await else {
                return;
            };
            let Ok(data) = stream.recv().await else {
                return;
            };
            if data.is_empty() {
                return;
            }
            drop(data);
            if stream.write_all(&b"y"[..]).await.0.is_err() {
                return;
            }
        }
    });
    for _ in m.iter() {
        let stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(&b"x"[..]).await.0.expect("write");
        let data = stream.recv().await.expect("recv");
        assert_eq!(data.len(), 1);
    }
    // A connection that sends nothing ends the server task.
    let stream = TcpStream::connect(addr).await.expect("connect");
    drop(stream);
    let _ = server.await;
}

async fn udp_echo(m: &Meter) {
    let server = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let addr = server.local_addr().expect("its address");
    let echo = giong::spawn(async move {
        loop {
            let Ok((data, from)) = server.recv_from().await else {
                return;
            };
            if data.is_empty() {
                return;
            }
            let reply = data.to_vec();
            drop(data);
            if server.send_to(reply, from).await.0.is_err() {
                return;
            }
        }
    });
    let client = UdpSocket::bind("127.0.0.1:0").expect("bind");
    client.connect(addr).expect("connect");
    static PING: [u8; 64] = [7; 64];
    for _ in m.iter() {
        client.send(&PING[..]).await.0.expect("send");
        let data = client.recv().await.expect("recv");
        assert_eq!(data.len(), PING.len());
    }
    client
        .send(&[][..])
        .await
        .0
        .expect("send the stop datagram");
    let _ = echo.await;
}

async fn file_read(m: &Meter) {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("giong-instr-{}", std::process::id()));
    std::fs::write(&path, vec![b'x'; 1 << 20]).expect("write the file");
    let file = giong::fs::File::open(&path).await.expect("open");
    let mut buf = vec![0u8; 4096];
    for i in m.iter() {
        let offset = (i % 256) * 4096;
        let (n, b) = file.read_at(buf, offset).await;
        assert_eq!(n.expect("read"), 4096);
        buf = b;
    }
    drop(file);
    let _ = std::fs::remove_file(path);
}

async fn json(_req: Request) -> Response {
    Response::json(r#"{"message":"Hello, World!"}"#)
}

/// Sends `request` and reads one response of `len` bytes (learnt from the
/// first response) over a raw connection.
struct RawClient {
    stream: TcpStream,
    request: &'static [u8],
    len: usize,
}

impl RawClient {
    async fn connect(addr: std::net::SocketAddr, request: &'static [u8]) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        let mut c = RawClient {
            stream,
            request,
            len: 0,
        };
        // The first response: find the end of its head and its length.
        c.stream.write_all(request).await.0.expect("write");
        let mut got = Vec::new();
        loop {
            let data = c.stream.recv().await.expect("recv");
            assert!(!data.is_empty(), "the server closed");
            got.extend_from_slice(&data);
            let Some(end) = find(&got, b"\r\n\r\n") else {
                continue;
            };
            let head = std::str::from_utf8(&got[..end]).expect("an ASCII head");
            assert!(
                head.starts_with("HTTP/1.1 200"),
                "unexpected response: {head}"
            );
            let body: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .expect("a Content-Length");
            if got.len() >= end + 4 + body {
                assert_eq!(got.len(), end + 4 + body, "one response at a time");
                c.len = got.len();
                return c;
            }
        }
    }

    async fn round_trip(&self) {
        self.stream.write_all(self.request).await.0.expect("write");
        let mut got = 0;
        while got < self.len {
            let data = self.stream.recv().await.expect("recv");
            assert!(!data.is_empty(), "the server closed");
            got += data.len();
        }
        assert_eq!(got, self.len, "responses of one length");
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn http1(m: &Meter) {
    let (listener, addr) = listen();
    let _server = giong::spawn(async move { Server::new().serve(listener, json).await });
    let client = RawClient::connect(addr, b"GET /json HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    for _ in m.iter() {
        client.round_trip().await;
    }
}

/// The request a desktop browser sends for a page, 767 bytes: the head size
/// a server parses on real traffic, where `http1` has one header.
const BROWSER_REQUEST: &[u8] = b"GET /json HTTP/1.1\r\n\
Host: localhost\r\n\
Connection: keep-alive\r\n\
sec-ch-ua: \"Chromium\";v=\"142\", \"Google Chrome\";v=\"142\", \"Not_A Brand\";v=\"99\"\r\n\
sec-ch-ua-mobile: ?0\r\n\
sec-ch-ua-platform: \"Windows\"\r\n\
Upgrade-Insecure-Requests: 1\r\n\
User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
Chrome/142.0.0.0 Safari/537.36\r\n\
Accept: text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,\
image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7\r\n\
Sec-Fetch-Site: none\r\n\
Sec-Fetch-Mode: navigate\r\n\
Sec-Fetch-User: ?1\r\n\
Sec-Fetch-Dest: document\r\n\
Accept-Encoding: gzip, deflate, br, zstd\r\n\
Accept-Language: en-US,en;q=0.9,vi;q=0.8\r\n\
Cookie: session=4f9c2a7e1b8d4c3fa6e5d2b1c0a99887; theme=dark; _ga=GA1.1.1234567890.1732838400\r\n\
\r\n";

async fn http1_browser(m: &Meter) {
    let (listener, addr) = listen();
    let _server = giong::spawn(async move { Server::new().serve(listener, json).await });
    let client = RawClient::connect(addr, BROWSER_REQUEST).await;
    for _ in m.iter() {
        client.round_trip().await;
    }
}

async fn client_loop(m: &Meter, client: giong_http::client::Client, url: &str) {
    for _ in m.iter() {
        let resp = client.get(url).send().await.expect("a response");
        assert_eq!(resp.status(), 200);
        std::hint::black_box(resp.body().len());
    }
}

async fn http1_client(m: &Meter) {
    let (listener, addr) = listen();
    let _server = giong::spawn(async move { Server::new().serve(listener, json).await });
    let client = giong_http::client::Client::builder().http2(false).build();
    client_loop(m, client, &format!("http://{addr}/json")).await;
}

async fn h2(m: &Meter) {
    let (listener, addr) = listen();
    let _server = giong::spawn(async move { Server::new().serve(listener, json).await });
    let client = giong_http::client::Client::builder()
        .http2_prior_knowledge(true)
        .build();
    let url = format!("http://{addr}/json");
    let first = client.get(&url).send().await.expect("a response");
    assert_eq!(
        first.version(),
        giong_http::Version::Http2,
        "HTTP/2 was used"
    );
    client_loop(m, client, &url).await;
}

/// Requests in flight together in `h2-streams`.
const STREAMS: usize = 10;

/// One operation is `STREAMS` requests sent together over one HTTP/2
/// connection, as from a client with many streams in flight. Requests that
/// arrive in one read queue up for their handlers, which `h2` (one request
/// at a time) never does: 0.8.0's fix for idle memory gave the queue back
/// each time it emptied, which cost 2% more instructions per request with
/// ten streams and 4.5% with a hundred, unseen here until this case.
async fn h2_streams(m: &Meter) {
    let (listener, addr) = listen();
    let _server = giong::spawn(async move { Server::new().serve(listener, json).await });
    let client = giong_http::client::Client::builder()
        .http2_prior_knowledge(true)
        .build();
    let url = std::rc::Rc::<str>::from(format!("http://{addr}/json"));
    let first = client.get(&url).send().await.expect("a response");
    assert_eq!(
        first.version(),
        giong_http::Version::Http2,
        "HTTP/2 was used"
    );
    let mut tasks = Vec::with_capacity(STREAMS);
    for _ in m.iter() {
        for _ in 0..STREAMS {
            let (client, url) = (client.clone(), url.clone());
            tasks.push(giong::spawn(async move {
                let resp = client.get(&url).send().await.expect("a response");
                assert_eq!(resp.status(), 200);
                resp.body().len()
            }));
        }
        for task in tasks.drain(..) {
            std::hint::black_box(task.await.expect("the request task"));
        }
    }
}

async fn https(m: &Meter) {
    let (listener, addr) = listen();
    // A fresh P-256 certificate: the handshake is not counted, and the
    // records' cost does not depend on the key.
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("a key");
    let cert = key.cert.pem();
    let certs =
        giong_tls::Certificates::from_pem(cert.as_bytes(), key.key_pair.serialize_pem().as_bytes())
            .expect("the test certificate");
    let acceptor = giong_tls::TlsAcceptor::with_certificates(&certs).expect("the test certificate");
    let _server =
        giong::spawn(async move { Server::new().serve_tls(listener, acceptor, json).await });
    let connector = giong_tls::TlsConnector::with_root_pem(cert.as_bytes()).expect("the test root");
    let client = giong_http::client::Client::builder()
        .tls(connector)
        .http2(false)
        .build();
    client_loop(
        m,
        client,
        &format!("https://localhost:{}/json", addr.port()),
    )
    .await;
}

async fn web(m: &Meter) {
    use giong_web::{Error, Req, Router};
    async fn user(req: Req<()>) -> Result<giong_web::Response, Error> {
        let id: u64 = req.param("id")?;
        Ok(giong_web::Response::json(format!(
            r#"{{"id":{id},"name":"Ada"}}"#
        )))
    }
    async fn health(_req: Req<()>) -> Result<giong_web::Response, Error> {
        Ok(giong_web::Response::text("ok"))
    }
    let (listener, addr) = listen();
    let _server = giong::spawn(async move {
        let app = Router::new()
            .get("/health", health)
            .get("/users/{id}", user)
            .post("/users", health)
            .build(());
        giong_web::Server::new().serve(listener, app).await
    });
    let client =
        RawClient::connect(addr, b"GET /users/42 HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    for _ in m.iter() {
        client.round_trip().await;
    }
}

/// How long the TLS connections of [`idle`] are idle before they park:
/// longer than it takes to open them all.
const IDLE_TLS_PARKS: Duration = Duration::from_secs(3);

/// Opens `n` idle connections to a giong-http server in this process from
/// a child process (`bench-instr idle-client`, blocking std sockets) and
/// prints the server's heap and RSS growth per connection.
///
/// The clients live in another process so that this one numbers only the
/// server's descriptors, in the order it accepts them. With the clients on a
/// thread here, the two ends took descriptor numbers in whatever order the
/// scheduler ran them, and the driver's table of descriptors (indexed by
/// number) grew by different steps from run to run: the same build measured
/// 2166 or 2211 heap bytes per idle HTTP/1.1 connection.
///
/// For HTTPS the child does each handshake and one keep-alive request with
/// rustls, then drops the client's TLS state and keeps only the socket (the
/// server cannot tell, nothing is sent). Every count here is the server's.
/// HTTP/2 over TLS is the same with ALPN `h2` and the request of `h2`.
async fn idle(name: &'static str, n: usize, proto: Proto) {
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let (listener, addr) = listen();
    // The test certificate, for the child, in a file of this process's own.
    let mut cert_file = None;
    if matches!(proto, Proto::Https | Proto::H2Tls) {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("a key");
        let cert = key.cert.pem();
        let certs = giong_tls::Certificates::from_pem(
            cert.as_bytes(),
            key.key_pair.serialize_pem().as_bytes(),
        )
        .expect("the test certificate");
        let acceptor =
            giong_tls::TlsAcceptor::with_certificates(&certs).expect("the test certificate");
        // No connection parks before the last one is open: the memory of its
        // task would serve a later one, and the resident set would depend on
        // how long the machine takes for the handshakes (after 1 s, -11% on a
        // slow CI runner, half on a busy machine).
        let server = Server::new().park_idle_after(IDLE_TLS_PARKS);
        let _server = giong::spawn(async move { server.serve_tls(listener, acceptor, json).await });
        // One request first, so whatever the server sets up once is not
        // counted.
        let connector =
            giong_tls::TlsConnector::with_root_pem(cert.as_bytes()).expect("the test root");
        let client = giong_http::client::Client::builder()
            .tls(connector)
            .http2(proto == Proto::H2Tls)
            .build();
        let url = format!("https://localhost:{}/json", addr.port());
        let resp = client.get(&url).send().await.expect("a response");
        assert_eq!(resp.status(), 200);
        drop((resp, client));
        let path = std::env::temp_dir().join(format!("bench-instr-{}.der", std::process::id()));
        std::fs::write(&path, key.cert.der()).expect("write the test root");
        cert_file = Some(path);
    } else {
        let _server = giong::spawn(async move { Server::new().serve(listener, json).await });
        let warm = RawClient::connect(addr, b"GET /json HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        drop(warm);
    }
    let proto_arg = match proto {
        Proto::Http1 => "http1",
        Proto::Http2 => "h2",
        Proto::Https => "https",
        Proto::H2Tls => "h2-tls",
    };
    let mut child = Command::new(std::env::current_exe().expect("this program's path"))
        .arg("idle-client")
        .arg(proto_arg)
        .arg(addr.to_string())
        .arg(n.to_string())
        .args(cert_file.iter())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the client process");
    let mut to_child = child.stdin.take().expect("the child's stdin");
    let from_child = child.stdout.take().expect("the child's stdout");
    // The child says "batch" once each batch has its answers (but for
    // `http1`, which sends no request) and "done" once every connection is
    // open; a thread here reads those lines so the runtime is not blocked.
    let done = Arc::new(AtomicBool::new(false));
    let batches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reader = {
        let (done, batches) = (done.clone(), batches.clone());
        std::thread::spawn(move || {
            let mut from_child = std::io::BufReader::new(from_child);
            loop {
                let mut line = String::new();
                from_child
                    .read_line(&mut line)
                    .expect("read from the client process");
                match line.trim() {
                    "batch" => {
                        batches.fetch_add(1, Ordering::AcqRel);
                    }
                    "done" => break,
                    other => panic!("the client process failed: {other:?}"),
                }
            }
            done.store(true, Ordering::Release);
        })
    };
    // Let the server settle after the warm-up connection closed.
    giong::time::sleep(Duration::from_millis(200)).await;
    let tasks0 = giong::observe::worker_stats().tasks;
    let (heap0, rss0, allocs0) = (crate::live_bytes(), crate::rss(), crate::allocations());
    // The child opens IDLE_BATCH connections at a time and waits for a line
    // before the next batch, sent once the server has accepted the batch
    // (each accepted connection has its task). Without the pause, how many
    // connections the server takes in one turn depends on how fast the
    // runner is, and the driver's buffers sized by the largest such turn
    // moved the io_uring `idle-http1` heap by 24.6 or 36.9 bytes per
    // connection from one CI run to the next (#507).
    // A connection that has had its answer was accepted too, and may have
    // parked since (a TLS one, after 1 s of handshakes): its task is gone,
    // so the task count alone could wait forever.
    let mut opened = 0;
    let mut sent = 0;
    while opened < n {
        to_child
            .write_all(b"go\n")
            .expect("start the client process");
        to_child.flush().expect("start the client process");
        opened = (opened + IDLE_BATCH).min(n);
        sent += 1;
        while giong::observe::worker_stats().tasks < tasks0 + opened
            && (proto == Proto::Http1 || batches.load(Ordering::Acquire) < sent)
        {
            giong::yield_now().await;
        }
    }
    while !done.load(Ordering::Acquire) {
        giong::time::sleep(Duration::from_millis(5)).await;
    }
    // An idle connection parks after Server::park_idle_after, and its
    // task's memory goes back to the allocator at the latest a second after
    // the last connection parked (`Parking::release_at` in giong-http). Over
    // TLS, wait until every connection has, or the count would
    // depend on how long the handshakes took. The other cases measure what
    // a connection holds before it parks, after 200 ms.
    // BENCH_IDLE_SETTLE_MS overrides them all.
    let settle = std::env::var("BENCH_IDLE_SETTLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(match proto {
            Proto::Https | Proto::H2Tls => IDLE_TLS_PARKS.as_millis() as u64 + 1500,
            _ => 200,
        });
    giong::time::sleep(Duration::from_millis(settle)).await;
    let (heap1, rss1, allocs1) = (crate::live_bytes(), crate::rss(), crate::allocations());
    let tasks1 = giong::observe::worker_stats().tasks;
    println!(
        "case={name} connections={n} tasks={} heap_bytes_per_conn={:.1} rss_bytes_per_conn={:.1} allocations_per_conn={:.2}",
        tasks1 - tasks0,
        (heap1 as f64 - heap0 as f64) / n as f64,
        (rss1 as f64 - rss0 as f64) / n as f64,
        (allocs1 - allocs0) as f64 / n as f64,
    );
    // Closing its stdin ends the child, and its connections with it.
    drop(to_child);
    reader.join().expect("the reader thread");
    child.wait().expect("the client process");
    if let Some(path) = cert_file {
        let _ = std::fs::remove_file(path);
    }
}

/// `bench-instr idle-client <http1|h2|https|h2-tls> <addr> <n> [root.der]`:
/// the client end of [`idle`], in its own process. Opens `n` connections
/// (each with one request but for `http1`), [`IDLE_BATCH`] at a time, each
/// batch after a line on stdin, prints `done`, and keeps them open until
/// stdin closes.
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
pub fn idle_client(args: &[String]) {
    use std::io::{BufRead, Write};
    use std::sync::Arc;

    let (Some(proto), Some(addr), Some(n)) = (args.first(), args.get(1), args.get(2)) else {
        eprintln!("usage: bench-instr idle-client <http1|h2|https|h2-tls> <addr> <n> [root.der]");
        std::process::exit(2)
    };
    let addr: std::net::SocketAddr = addr.parse().expect("an address");
    let n: usize = n.parse().expect("a number of connections");
    let tls = (proto == "https" || proto == "h2-tls").then(|| {
        let der = std::fs::read(args.get(3).expect("the test root")).expect("read the test root");
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(der))
            .expect("the test root");
        let mut provider = rustls::crypto::ring::default_provider();
        // As OpenSSL lists them. rustls has secp384r1 first since 0.23.48, for
        // which the server makes a table of 117 KB once: 59 bytes of each of
        // the 2,000 connections.
        provider.kx_groups = vec![
            rustls::crypto::ring::kx_group::X25519,
            rustls::crypto::ring::kx_group::SECP256R1,
            rustls::crypto::ring::kx_group::SECP384R1,
        ];
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        config.alpn_protocols = if proto == "h2-tls" {
            vec![b"h2".to_vec()]
        } else {
            vec![b"http/1.1".to_vec()]
        };
        Arc::new(config)
    });
    let stdin = std::io::stdin();
    let mut line = String::new();
    let mut conns = Vec::with_capacity(n);
    for i in 0..n {
        if i % IDLE_BATCH == 0 {
            // The parent's go-ahead for the next batch (see `idle`).
            line.clear();
            stdin
                .lock()
                .read_line(&mut line)
                .expect("wait for the start");
        }
        let mut s = std::net::TcpStream::connect(addr).expect("connect");
        match proto.as_str() {
            "http1" => {}
            "h2" => h2_request(&mut s),
            "https" => tls_request(tls.clone().expect("the client config"), &mut s),
            "h2-tls" => tls_h2_request(tls.clone().expect("the client config"), &mut s),
            other => panic!("unknown protocol {other}"),
        }
        conns.push(s);
        if proto != "http1" && (i + 1 == n || (i + 1) % IDLE_BATCH == 0) {
            let mut out = std::io::stdout();
            writeln!(out, "batch").expect("report to the parent");
            out.flush().expect("report to the parent");
        }
    }
    let mut out = std::io::stdout();
    writeln!(out, "done").expect("report to the parent");
    out.flush().expect("report to the parent");
    // Until the parent closes our stdin.
    let mut rest = Vec::new();
    let _ = std::io::Read::read_to_end(&mut stdin.lock(), &mut rest);
    drop(conns);
}

/// The HTTP/2 preface, SETTINGS and one `GET /` over `sock` (prior
/// knowledge), read to the end of the response, as `bench/h2.sh`'s `h2-idle`
/// does: a connection that has made a request holds what a request leaves
/// behind (an HTTP/2 connection kept the memory for its streams for a second
/// after each request in 0.8.0, which only shows when the connection has
/// had one). Waiting for the answer before the next connection also keeps
/// the server from falling behind: with thousands of prefaces queued, the
/// receive buffer pool runs low and the driver copies data to the heap, by
/// timing.
fn h2_request(sock: &mut (impl std::io::Read + std::io::Write)) {
    // HEADERS on stream 1, END_STREAM and END_HEADERS: :method GET,
    // :scheme http, :path / (static table entries 2, 6 and 4) and
    // :authority localhost (literal, not indexed, name from entry 1).
    const HEADERS: &[u8] = b"\0\0\x0e\x01\x05\0\0\0\x01\x82\x86\x84\x01\x09localhost";
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0".to_vec();
    out.extend_from_slice(HEADERS);
    sock.write_all(&out)
        .expect("write the preface and the request");
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        // Every complete frame so far.
        let mut at = 0;
        while got.len() >= at + 9 {
            let len = usize::from(got[at]) << 16
                | usize::from(got[at + 1]) << 8
                | usize::from(got[at + 2]);
            if got.len() < at + 9 + len {
                break;
            }
            let (kind, flags) = (got[at + 3], got[at + 4]);
            let stream = u32::from_be_bytes([got[at + 5], got[at + 6], got[at + 7], got[at + 8]]);
            if kind == 4 && flags & 1 == 0 {
                sock.write_all(b"\0\0\0\x04\x01\0\0\0\0")
                    .expect("acknowledge SETTINGS");
            }
            if (kind == 0 || kind == 1) && stream == 1 && flags & 1 == 1 {
                return;
            }
            assert!(kind != 7, "the server sent GOAWAY");
            at += 9 + len;
        }
        got.drain(..at);
        let k = sock.read(&mut buf).expect("read the response");
        assert!(k > 0, "the server closed");
        got.extend_from_slice(&buf[..k]);
    }
}

/// A TLS handshake with ALPN `h2` and the request of [`h2_request`] over
/// `sock`; the client's TLS state is then dropped.
fn tls_h2_request(config: std::sync::Arc<rustls::ClientConfig>, sock: &mut std::net::TcpStream) {
    let name = rustls::pki_types::ServerName::try_from("localhost").expect("a name");
    let mut conn = rustls::ClientConnection::new(config, name).expect("a TLS client");
    h2_request(&mut rustls::Stream::new(&mut conn, sock));
    assert_eq!(
        conn.alpn_protocol(),
        Some(&b"h2"[..]),
        "the server did not pick h2"
    );
}

/// A TLS handshake and one keep-alive `GET /json` over `sock`, read to the
/// end of the response; the client's TLS state is then dropped.
fn tls_request(config: std::sync::Arc<rustls::ClientConfig>, sock: &mut std::net::TcpStream) {
    use std::io::{Read, Write};
    let name = rustls::pki_types::ServerName::try_from("localhost").expect("a name");
    let mut conn = rustls::ClientConnection::new(config, name).expect("a TLS client");
    let mut tls = rustls::Stream::new(&mut conn, sock);
    tls.write_all(b"GET /json HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("write the request");
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let k = tls.read(&mut buf).expect("read the response");
        assert!(k > 0, "the server closed");
        got.extend_from_slice(&buf[..k]);
        let Some(end) = find(&got, b"\r\n\r\n") else {
            continue;
        };
        let head = std::str::from_utf8(&got[..end]).expect("an ASCII head");
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "unexpected response: {head}"
        );
        let body: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())?
            })
            .expect("a Content-Length");
        if got.len() >= end + 4 + body {
            return;
        }
    }
}
