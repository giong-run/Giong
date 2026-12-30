//! HTTPS end to end: `Server::serve_tls` on a real socket, driven by a
//! blocking rustls client.

use std::future::Future;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::time::sleep;
use giong_http::{Request, Response, Server};
use giong_tls::{Certificates, TlsAcceptor};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

#[cfg(target_os = "linux")]
#[path = "support/slow_reader.rs"]
mod slow_reader;

// ------------------------------------------------------------------ harness

struct TestServer {
    addr: SocketAddr,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
    /// Trusts only the server's self-signed certificate.
    roots: RootCertStore,
    client_config: Arc<ClientConfig>,
}

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn client_config(
    roots: RootCertStore,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Arc<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

impl TestServer {
    fn start<H, Fut>(server: Server, handler: H) -> Self
    where
        H: Fn(Request) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Response> + 'static,
    {
        // Generous: under a sanitizer a handshake takes a while.
        Self::start_with(server, handler, Duration::from_secs(30))
    }

    fn start_with<H, Fut>(server: Server, handler: H, handshake_timeout: Duration) -> Self
    where
        H: Fn(Request) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Response> + 'static,
    {
        Self::start_on(1, server, handler, handshake_timeout)
    }

    /// A server with `workers` workers, each serving the same port.
    fn start_on<H, Fut>(
        workers: usize,
        server: Server,
        handler: H,
        handshake_timeout: Duration,
    ) -> Self
    where
        H: Fn(Request) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Response> + 'static,
    {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let acceptor = TlsAcceptor::with_certificates(
            &Certificates::from_pem(
                key.cert.pem().as_bytes(),
                key.key_pair.serialize_pem().as_bytes(),
            )
            .unwrap(),
        )
        .unwrap()
        .handshake_timeout(handshake_timeout);
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(key.cert.der().to_vec()))
            .unwrap();

        let rt = giong::Builder::new()
            .workers(workers)
            .shutdown_grace(Duration::from_secs(20))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        // The first worker chooses the port.
        let addr = Arc::new(std::sync::OnceLock::new());
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server, handler) = (tx.clone(), server.clone(), handler.clone());
                let (acceptor, addr) = (acceptor.clone(), addr.clone());
                async move {
                    let mut listener = None;
                    let addr = *addr.get_or_init(|| {
                        let first = TcpListener::bind("127.0.0.1:0").unwrap();
                        listener.insert(first).local_addr().unwrap()
                    });
                    let listener = listener.unwrap_or_else(|| TcpListener::bind(addr).unwrap());
                    tx.send(addr).unwrap();
                    server.serve_tls(listener, acceptor, handler).await;
                }
            })
            .unwrap();
        });
        for _ in 1..workers {
            rx.recv().unwrap();
        }
        Self {
            addr: rx.recv().unwrap(),
            handle,
            thread: Some(thread),
            client_config: client_config(roots.clone(), rustls::ALL_VERSIONS),
            roots,
        }
    }

    fn tcp(&self) -> TcpStream {
        let tcp = TcpStream::connect(self.addr).unwrap();
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        tcp
    }

    fn client_with(&self, config: &Arc<ClientConfig>) -> Client {
        let name = ServerName::try_from("localhost").unwrap();
        let conn = ClientConnection::new(config.clone(), name).unwrap();
        Client {
            stream: StreamOwned::new(conn, self.tcp()),
            buf: Vec::new(),
        }
    }

    fn client(&self) -> Client {
        self.client_with(&self.client_config)
    }

    /// How many tasks the worker runs, counting the one that counts them.
    fn tasks(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        drop(self.handle.spawn_on(0, move || async move {
            let _ = tx.send(giong::observe::snapshot().tasks);
        }));
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Waits until the worker runs `tasks` tasks, as when every idle
    /// connection has parked.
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
    stream: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

impl Client {
    fn send(&mut self, bytes: impl AsRef<[u8]>) {
        self.stream.write_all(bytes.as_ref()).unwrap();
        self.stream.flush().unwrap();
    }

    /// Reads more input; `false` once the server has closed the TLS session
    /// with `close_notify`. A connection that just disappears is an error.
    fn fill(&mut self) -> bool {
        self.try_fill().expect("the connection was cut off")
    }

    /// Like `fill`, but `None` when the connection is cut off.
    fn try_fill(&mut self) -> Option<bool> {
        let mut chunk = [0u8; 16 * 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => Some(false),
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Some(true)
            }
            Err(_) => None,
        }
    }

    fn reply(&mut self) -> Reply {
        self.try_reply()
            .expect("connection closed before a full response")
    }

    /// Reads one response; `None` if the connection ends first.
    fn try_reply(&mut self) -> Option<Reply> {
        let end = loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if !self.try_fill()? {
                return None;
            }
        };
        let head = String::from_utf8(self.buf[..end].to_vec()).unwrap();
        let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
        let mut reply = Reply {
            status,
            head,
            body: Vec::new(),
        };
        let len: usize = reply
            .header("content-length")
            .map_or(0, |v| v.parse().unwrap());
        while self.buf.len() < end + len {
            if !self.try_fill()? {
                return None;
            }
        }
        reply.body = self.buf[end..end + len].to_vec();
        self.buf.drain(..end + len);
        Some(reply)
    }

    /// Asserts that the server ends the TLS session cleanly, sending nothing
    /// more.
    fn expect_closed(&mut self) {
        while self.fill() {}
        assert!(
            self.buf.is_empty(),
            "unexpected data before close: {:?}",
            String::from_utf8_lossy(&self.buf)
        );
    }
}

async fn echo(req: Request) -> Response {
    let text = format!(
        "{} {} body={}",
        req.method(),
        req.path(),
        String::from_utf8_lossy(req.body()),
    );
    Response::text(text)
}

// -------------------------------------------------------------------- tests

#[test]
fn answers_requests_on_a_kept_alive_tls_connection() {
    let server = TestServer::start(Server::new(), echo);
    let mut c = server.client();
    c.send("GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let r = c.reply();
    assert_eq!((r.status, r.text()), (200, "GET /hello body="));
    assert_eq!(r.header("connection"), None);

    c.send("POST /post HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello");
    assert_eq!(c.reply().text(), "POST /post body=hello");

    c.send(
        "POST /chunked HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
         3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
    );
    assert_eq!(c.reply().text(), "POST /chunked body=abcde");

    // `Connection: close` ends the TLS session properly, not just the socket.
    c.send("GET /bye HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let r = c.reply();
    assert_eq!(r.header("connection"), Some("close"));
    c.expect_closed();
}

/// Below `min_free_memory`, a new TLS connection is closed before its
/// handshake, which is what would take the memory.
#[test]
fn new_tls_connections_are_closed_while_memory_is_low() {
    let server = TestServer::start(Server::new().min_free_memory(usize::MAX), echo);
    let mut c = server.client();
    let err = c
        .stream
        .write_all(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n")
        .and_then(|()| c.stream.flush())
        .and_then(|()| c.stream.read(&mut [0u8; 64]).map(|_| ()));
    assert!(err.is_err(), "the server answered");
    assert!(c.stream.conn.is_handshaking(), "the handshake completed");
}

#[test]
fn works_with_tls_1_2_and_tls_1_3_clients() {
    let server = TestServer::start(Server::new(), echo);
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        let config = client_config(server.roots.clone(), &[version]);
        let mut c = server.client_with(&config);
        c.send("GET /v HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(c.reply().text(), "GET /v body=");
        assert_eq!(
            c.stream.conn.protocol_version(),
            Some(version.version),
            "the client did not get the version it asked for"
        );
    }
}

#[test]
fn pipelined_requests_are_answered_in_order_over_tls() {
    let server = TestServer::start(Server::new(), echo);
    let mut c = server.client();
    let mut batch = String::new();
    for i in 0..200 {
        batch.push_str(&format!("GET /p/{i} HTTP/1.1\r\nHost: localhost\r\n\r\n"));
    }
    c.send(batch);
    for i in 0..200 {
        assert_eq!(c.reply().text(), format!("GET /p/{i} body="));
    }
}

#[test]
fn large_bodies_survive_in_both_directions_over_tls() {
    async fn reverse(req: Request) -> Response {
        let mut body = req.body().to_vec();
        body.reverse();
        Response::new(200).body(body)
    }
    let server = TestServer::start(Server::new().max_body_size(4 << 20), reverse);
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let mut c = server.client();
    c.send(format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    ));
    c.send(&body);
    let r = c.reply();
    let mut expected = body;
    expected.reverse();
    assert!(r.body == expected);
}

/// A client that takes a little all the time gets its answer whole.
#[cfg(target_os = "linux")]
#[test]
fn a_client_that_takes_a_little_all_the_time_is_not_cut_off_over_tls() {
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

/// `write_timeout` goes by the kernel's count over TLS too: without it every
/// poll of a write would pass for progress.
#[cfg(target_os = "linux")]
#[test]
fn what_the_client_acknowledged_is_known_over_tls() {
    use giong_http::Transport;
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert, private) = (key.cert.pem(), key.key_pair.serialize_pem());
    let certificates = Certificates::from_pem(cert.as_bytes(), private.as_bytes()).unwrap();
    let acceptor = TlsAcceptor::with_certificates(&certificates).unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(key.cert.der().to_vec()))
        .unwrap();
    let config = client_config(roots, rustls::ALL_VERSIONS);
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let name = ServerName::try_from("localhost").unwrap();
            let conn = ClientConnection::new(config, name).unwrap();
            let mut stream = StreamOwned::new(conn, TcpStream::connect(addr).unwrap());
            let mut got = [0; 5];
            stream.read_exact(&mut got).unwrap();
            got
        });
        let stream = acceptor
            .accept(listener.accept().await.unwrap())
            .await
            .unwrap();
        stream.write_all(b"hello".to_vec()).await.0.unwrap();
        // Between two looks at the socket that found the same.
        let tcp = || Transport::acknowledged(stream.tcp());
        let mut looks = (tcp(), Transport::acknowledged(&stream), tcp());
        while looks.0 != looks.2 {
            looks = (tcp(), Transport::acknowledged(&stream), tcp());
        }
        // gVisor has no such count, whatever was acknowledged.
        let gvisor = std::env::var_os("GIONG_TEST_GVISOR").is_some();
        assert_eq!(looks.0.is_some(), !gvisor, "the handshake was acknowledged");
        assert_eq!(looks.1, looks.0);
        assert_eq!(client.join().unwrap(), *b"hello");
    });
}

#[test]
fn file_bodies_are_encrypted_and_sent_over_tls() {
    let data: Vec<u8> = (0..1_500_007u32).map(|i| (i * 13 % 251) as u8).collect();
    let path = std::env::temp_dir().join(format!("giong-http-tls-{}-file", std::process::id()));
    std::fs::write(&path, &data).unwrap();
    let served = path.clone();
    let handler = move |req: Request| {
        let path = served.clone();
        async move {
            let file = giong::fs::File::open(&path).await.unwrap();
            let body = match req.path() {
                "/range" => giong_http::Body::file_range(file, 1_000, 70_000),
                _ => giong_http::Body::file(file).unwrap(),
            };
            Response::new(200).body(body)
        }
    };
    let server = TestServer::start(Server::new(), handler);
    let mut c = server.client();
    c.send("GET /file HTTP/1.1\r\nHost: localhost\r\n\r\nGET /range HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let r = c.reply();
    assert_eq!(r.header("content-length"), Some("1500007"));
    assert!(r.body == data);
    assert!(c.reply().body == data[1_000..71_000]);
    std::fs::remove_file(&path).unwrap();
}

/// Ranges of a file past its end over HTTPS (the over-read of HTTP.sys's
/// IIS2Bleed, CVE-2026-145705; the plain HTTP/1.1, HTTP/2 and HTTP/3 cases
/// are in `tests/attacks/files.rs` and `h3.rs`): after a large response of
/// `#` on the same connection, the client gets what the file has from the
/// offset and nothing else, and then the end of the connection, without
/// `close_notify`, so it can tell the body was cut short. In process or
/// with kernel TLS, whichever the acceptor picks.
#[test]
fn file_ranges_past_the_end_send_only_the_file_iis2bleed() {
    const LEN: usize = 100_000;
    let data: Vec<u8> = (0..LEN).map(|i| b'a' + (i % 26) as u8).collect();
    let path = std::env::temp_dir().join(format!("giong-http-tls-{}-range", std::process::id()));
    std::fs::write(&path, &data).unwrap();
    let served = path.clone();
    let handler = move |req: Request| {
        let path = served.clone();
        async move {
            let number = |name: &str| -> u64 {
                req.query()
                    .unwrap_or("")
                    .split('&')
                    .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
                    .map_or(0, |n| n.parse().unwrap())
            };
            if req.path() == "/secret" {
                return Response::new(200).body(vec![b'#'; 300_000]);
            }
            let file = giong::fs::File::open(&path).await.unwrap();
            Response::new(206).body(giong_http::Body::file_range(file, number("o"), number("n")))
        }
    };
    let server = TestServer::start(Server::new(), handler);
    for (offset, len) in [
        (LEN as u64 - 1_000, 200_000),
        (LEN as u64, 4_096),
        (LEN as u64 + 5_000, 100),
        (0, LEN as u64 + 1),
        (u64::MAX - 10, 100),
    ] {
        let mut c = server.client();
        c.send(format!(
            "GET /secret HTTP/1.1\r\nHost: localhost\r\n\r\n\
             GET /range?o={offset}&n={len} HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ));
        assert_eq!(c.reply().body.len(), 300_000);
        // Until the connection ends: cut off (`None`), or closed with
        // `close_notify` (`Some(false)`).
        let ended = loop {
            match c.try_fill() {
                Some(true) => {}
                other => break other,
            }
        };
        let end = c
            .buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no response for {len} bytes from {offset}"))
            + 4;
        let head = String::from_utf8_lossy(&c.buf[..end]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 206 "), "{head}");
        assert!(
            head.contains(&format!("content-length: {len}\r\n")),
            "{head}"
        );
        let body = &c.buf[end..];
        let start = usize::try_from(offset).unwrap_or(LEN).min(LEN);
        assert!(
            !body.contains(&b'#'),
            "bytes of another response went out for {len} bytes from {offset}"
        );
        assert!(
            body.len() <= LEN - start && body == &data[start..start + body.len()],
            "bytes other than the file's went out for {len} bytes from {offset}"
        );
        assert_eq!(
            ended, None,
            "a body cut short ended with close_notify, as a whole one would"
        );
    }
    std::fs::remove_file(&path).unwrap();
}

/// A request head sent one field per TLS record, 70,000 of them: the shape
/// of HTTP.sys's CVE-2026-47291 (2026), where each record of a head added
/// a buffer reference to an array whose 16-bit capacity wrapped past
/// 65,535, and the copy into the array, sized by the wrapped capacity,
/// overflowed the kernel pool. giong-http keeps a head in one buffer
/// whatever the records, bounded by `max_head_size` (raised here so that
/// the head fits), and counts in `usize`: the request is answered, every
/// field read, in time linear in the records.
#[test]
fn a_head_of_one_field_per_record_http_sys_cve_2026_47291() {
    const FIELDS: usize = 70_000;
    let server = TestServer::start(
        Server::new().max_head_size(1 << 20),
        |req: Request| async move { Response::text(req.headers().count().to_string()) },
    );
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: localhost\r\n");
    let start = Instant::now();
    for i in 0..FIELDS {
        // One `write` is one record.
        c.stream
            .conn
            .writer()
            .write_all(format!("x{}: y\r\n", i % 10).as_bytes())
            .unwrap();
        if i % 256 == 255 {
            while c.stream.conn.wants_write() {
                c.stream.conn.write_tls(&mut c.stream.sock).unwrap();
            }
        }
    }
    c.send("\r\n");
    let reply = c.reply();
    let took = start.elapsed();
    assert_eq!(reply.status, 200);
    // Host and the fields.
    assert_eq!(reply.text(), (FIELDS + 1).to_string());
    // About 0.1 s in a release build on a 4-vCPU VM; a debug build or a
    // sanitizer is far slower.
    assert!(
        took < Duration::from_secs(60),
        "{FIELDS} records took {took:?}"
    );
}

#[test]
fn errors_are_answered_and_the_session_is_closed() {
    let server = TestServer::start(Server::new().max_body_size(10), echo);
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\n\r\n"); // no Host
    assert_eq!(c.reply().status, 400);
    c.expect_closed();

    let mut c = server.client();
    c.send("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 11\r\n\r\n");
    assert_eq!(c.reply().status, 413);
    c.expect_closed();
}

/// Idle TLS connections park (their tasks end, their record keys given
/// back), sit there without spending the CPU, and answer their next
/// request, in one piece or pipelined.
#[test]
fn idle_tls_connections_park_and_serve_their_next_request() {
    let server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut clients: Vec<Client> = (0..3)
        .map(|i| {
            let mut c = server.client();
            c.send(format!("GET /{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
            assert_eq!(c.reply().status, 200);
            c
        })
        .collect();
    server.wait_for_tasks(base);

    // Parked, the connections leave the worker asleep: no turn of its loop.
    let ticks = || server.handle.pulse(0).ticks;
    let before = ticks();
    std::thread::sleep(Duration::from_millis(500));
    let polled = ticks() - before;
    assert!(polled <= 10, "{polled} turns of the event loop in 500 ms");
    assert_eq!(server.tasks(), base);

    clients[0].send("GET /a HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(clients[0].reply().text().contains("/a"));
    clients[1].send("GET /b1 HTTP/1.1\r\nHost: t\r\n\r\nGET /b2 HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(clients[1].reply().text().contains("/b1"));
    assert!(clients[1].reply().text().contains("/b2"));
    server.wait_for_tasks(base);

    // Requests sent around the moment the connection parks.
    let c = &mut clients[2];
    for i in 0..10 {
        std::thread::sleep(Duration::from_millis(40 + 2 * i));
        c.send(format!("GET /r{i} HTTP/1.1\r\nHost: t\r\n\r\n"));
        assert!(c.reply().text().contains(&format!("/r{i}")));
    }

    // A client that closes a parked connection: the server closes it too.
    drop(clients.pop());
    server.wait_for_tasks(base);
    let mut last = clients.pop().unwrap();
    last.send("GET /last HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
    assert!(last.reply().text().contains("/last"));
    last.expect_closed();
}

/// A response whose producer is quiet, past `park_idle_after` too, leaves the
/// worker asleep. The next piece, the end of the body and a request sent
/// before the stream began come through all the same.
#[test]
fn a_quiet_event_stream_over_tls_goes_on() {
    let (say, heard) = mpsc::channel::<giong::sync::oneshot::Sender<()>>();
    let server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(20)),
        move |req: Request| {
            let say = say.clone();
            async move {
                if req.path() != "/events" {
                    return echo(req).await;
                }
                let (tx, body) = giong_http::Body::channel();
                drop(giong::spawn(async move {
                    for event in ["one", "two", "three"] {
                        tx.send(format!("data: {event}\n\n")).await.unwrap();
                        let (go, going) = giong::sync::oneshot::channel();
                        say.send(go).unwrap();
                        let _ = going.await;
                    }
                }));
                Response::new(200).body(body)
            }
        },
    );
    let mut c = server.client();
    c.send("GET /events HTTP/1.1\r\nHost: t\r\n\r\nGET /after HTTP/1.1\r\nHost: t\r\n\r\n");
    let until = |c: &mut Client, end: &str| {
        while !String::from_utf8_lossy(&c.buf).contains(end) {
            assert!(c.fill(), "closed before {end:?}");
        }
    };
    for (event, quiet) in [("one", 300), ("two", 0), ("three", 300)] {
        until(&mut c, &format!("data: {event}\n\n\r\n"));
        let go = heard.recv_timeout(Duration::from_secs(30)).unwrap();
        std::thread::sleep(Duration::from_millis(quiet));
        let ticks = || server.handle.pulse(0).ticks;
        let before = ticks();
        std::thread::sleep(Duration::from_millis(quiet));
        let polled = ticks() - before;
        assert!(polled <= 10, "{polled} turns of the event loop while quiet");
        let _ = go.send(());
    }
    until(&mut c, "0\r\n\r\n");
    let end = String::from_utf8_lossy(&c.buf).find("0\r\n\r\n").unwrap();
    c.buf.drain(..end + 5);
    // Sent before the stream began, and kept while it went on.
    assert!(c.reply().text().contains("/after"));
}

/// A parked TLS connection is revived by socket readiness alone: half a
/// record that arrives while it is parked is kept in the TLS stream while it
/// parks again, and with the rest of the record and a second one makes a
/// request, which is answered.
#[test]
fn parked_tls_connections_keep_records_that_arrive_in_pieces() {
    let server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut c = server.client();
    c.send("GET /first HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().contains("/first"));
    server.wait_for_tasks(base);

    // Two records: the first half of the request, then the rest.
    let request = b"POST /split HTTP/1.1\r\nHost: t\r\nContent-Length: 3\r\n\r\nxyz";
    let (front, back) = request.split_at(20);
    let mut records = Vec::new();
    for part in [front, back] {
        c.stream.conn.writer().write_all(part).unwrap();
        let mut record = Vec::new();
        while c.stream.conn.wants_write() {
            c.stream.conn.write_tls(&mut record).unwrap();
        }
        records.push(record);
    }
    let first = &records[0];
    let cut = first.len() / 2;
    // Half a record, then the connection parks again before the rest.
    c.stream.sock.write_all(&first[..cut]).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    server.wait_for_tasks(base);
    // The first record completes part of a request: the connection waits
    // for the rest (the request timeout, not parked).
    c.stream.sock.write_all(&first[cut..]).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(server.tasks(), base + 1);
    c.stream.sock.write_all(&records[1]).unwrap();
    let r = c.reply();
    assert!(r.text().starts_with("POST /split "), "{}", r.text());
    assert!(r.text().ends_with("body=xyz"), "{}", r.text());
    server.wait_for_tasks(base);
    c.send("GET /after HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().contains("/after"));
}

/// A TLS 1.3 key update that reaches a parked connection on its own revives
/// it; the connection takes the client's new keys, answers with its own, and
/// serves the next request under them.
#[test]
fn parked_tls_connections_take_a_key_update() {
    let server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut c = server.client_with(&client_config(
        server.roots.clone(),
        &[&rustls::version::TLS13],
    ));
    c.send("GET /first HTTP/1.1\r\nHost: t\r\n\r\n");
    assert!(c.reply().text().contains("/first"));
    for round in 0..3 {
        server.wait_for_tasks(base);
        // The key update alone, while parked.
        c.stream.conn.refresh_traffic_keys().unwrap();
        while c.stream.conn.wants_write() {
            c.stream.conn.write_tls(&mut c.stream.sock).unwrap();
        }
        std::thread::sleep(Duration::from_millis(150));
        c.send(format!("GET /k{round} HTTP/1.1\r\nHost: t\r\n\r\n"));
        let r = c.reply();
        assert!(r.text().contains(&format!("/k{round}")), "{}", r.text());
    }
    server.wait_for_tasks(base);
}

#[test]
fn idle_tls_connections_are_closed() {
    let server = TestServer::start(Server::new().idle_timeout(Duration::from_millis(200)), echo);
    let mut c = server.client();
    // Before the request: the server counts from its answer.
    let start = Instant::now();
    c.send("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(c.reply().status, 200);
    c.expect_closed();
    assert!(start.elapsed() >= Duration::from_millis(150));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn clients_that_do_not_speak_tls_are_dropped() {
    let server = TestServer::start_with(Server::new(), echo, Duration::from_millis(500));

    // Plain HTTP on the HTTPS port gets no HTTP answer.
    let mut plain = server.tcp();
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut reply = Vec::new();
    let _ = plain.read_to_end(&mut reply);
    assert!(!reply.starts_with(b"HTTP/"));

    // A connection that never starts a handshake is closed after the
    // handshake timeout (500 ms here), not kept for the idle timeout.
    let mut silent = server.tcp();
    let start = Instant::now();
    let mut buf = [0u8; 16];
    match silent.read(&mut buf) {
        Ok(0) => {}
        Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
        other => panic!("expected the connection to be closed: {other:?}"),
    }
    assert!(start.elapsed() >= Duration::from_millis(400));
    assert!(start.elapsed() < Duration::from_secs(5));

    // A client that does not trust the certificate gives up by itself.
    let distrustful = client_config(RootCertStore::empty(), rustls::ALL_VERSIONS);
    let mut c = server.client_with(&distrustful);
    assert!(c.stream.write_all(b"GET / HTTP/1.1\r\n\r\n").is_err());

    // None of that disturbed the server. (The handshake may take longer than
    // the short timeout on a slow machine, so try a few times.)
    let answered = (0..20).any(|_| {
        let mut c = server.client();
        let request = b"GET /ok HTTP/1.1\r\nHost: localhost\r\n\r\n";
        c.stream.write_all(request).is_ok()
            && c.stream.flush().is_ok()
            && c.try_reply().is_some_and(|r| r.text() == "GET /ok body=")
    });
    assert!(answered);
}

#[test]
fn shutdown_finishes_requests_in_progress_over_tls() {
    async fn handler(req: Request) -> Response {
        if req.path() == "/slow" {
            sleep(Duration::from_millis(400)).await;
        }
        Response::text("done")
    }
    let mut server = TestServer::start(Server::new(), handler);
    let mut idle = server.client();
    idle.send("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(idle.reply().text(), "done");

    let mut busy = server.client();
    let sent = Instant::now();
    busy.send("GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n");
    std::thread::sleep(Duration::from_millis(100));
    // A loaded machine sleeps longer, and the request is that much nearer
    // its end when the server is told to stop.
    let waited = sent.elapsed();

    let stopped_after = server.stop();

    let r = busy.reply();
    assert_eq!((r.status, r.text()), (200, "done"));
    assert_eq!(r.header("connection"), Some("close"));
    busy.expect_closed();
    idle.expect_closed();
    assert!(
        waited + stopped_after >= Duration::from_millis(350),
        "{stopped_after:?} after {waited:?}"
    );
    assert!(stopped_after < Duration::from_secs(10), "{stopped_after:?}");
}

#[test]
fn many_tls_connections_at_once() {
    let server = Arc::new(TestServer::start(Server::new(), echo));
    let threads: Vec<_> = (0..16)
        .map(|t| {
            let server = server.clone();
            std::thread::spawn(move || {
                for i in 0..20 {
                    let mut c = server.client();
                    for j in 0..5 {
                        c.send(format!(
                            "GET /{t}/{i}/{j} HTTP/1.1\r\nHost: localhost\r\n\r\n"
                        ));
                        assert_eq!(c.reply().text(), format!("GET /{t}/{i}/{j} body="));
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn handlers_see_the_client_address_over_tls() {
    async fn peer(req: Request) -> Response {
        Response::text(format!("{:?}", req.peer_addr()))
    }
    let server = TestServer::start(Server::new(), peer);
    let mut c = server.client();
    let expected = format!("{:?}", Some(c.stream.sock.local_addr().unwrap()));
    c.send("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(c.reply().text(), expected);
}

/// At the limit, an idle TLS connection makes room for a new client: it
/// ends its session cleanly.
#[cfg(unix)]
#[test]
fn at_the_connection_limit_an_idle_tls_connection_makes_room() {
    let server = TestServer::start(Server::new().max_connections(1), echo);
    let mut first = server.client();
    first.send("GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(first.reply().text(), "GET /first body=");
    let mut second = server.client();
    second.send("GET /second HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(second.reply().text(), "GET /second body=");
    first.expect_closed();
}

#[test]
fn the_connection_limit_counts_tls_connections() {
    let server = TestServer::start(Server::new().max_connections(1), echo);
    let mut first = server.client();
    first.send("GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(first.reply().text(), "GET /first body=");
    drop(first);
    // The slot comes back when the first session ends.
    let mut second = server.client();
    second.send("GET /second HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(second.reply().text(), "GET /second body=");
}

/// Past `max_connections_per_ip`, a new TLS connection is closed before its
/// handshake; the connection the address has keeps being served.
#[test]
fn tls_connections_past_max_connections_per_ip_are_closed() {
    let server = TestServer::start(Server::new().max_connections_per_ip(1), echo);
    let mut held = server.client();
    held.send("GET /held HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(held.reply().status, 200);

    let mut c = server.client();
    let err = c
        .stream
        .write_all(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n")
        .and_then(|()| c.stream.flush())
        .and_then(|()| c.stream.read(&mut [0u8; 64]).map(|_| ()));
    assert!(err.is_err(), "the server answered");
    assert!(c.stream.conn.is_handshaking(), "the handshake completed");

    held.send("GET /still HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(held.reply().status, 200);
}

/// Over TLS, `first_request_timeout` counts from the accept: a session
/// that completes its handshake and sends nothing is closed by then.
#[test]
fn a_tls_connection_that_sends_no_request_is_closed_at_the_first_deadline() {
    let server = TestServer::start(
        Server::new()
            .first_request_timeout(Duration::from_millis(300))
            .idle_timeout(Duration::from_secs(5)),
        echo,
    );
    // Before the connect: the server counts from its accept.
    let start = Instant::now();
    let mut c = server.client();
    // Drive the handshake: rustls completes it on the first write or read.
    c.send(b"");
    c.expect_closed();
    assert!(
        start.elapsed() >= Duration::from_millis(250),
        "{:?}",
        start.elapsed()
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );

    // A request in time, then the connection idles past the first deadline.
    let mut c = server.client();
    c.send("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(c.reply().status, 200);
    std::thread::sleep(Duration::from_millis(500));
    c.send("GET /later HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(c.reply().status, 200);
}

/// An HTTP/2 connection over TLS parks and serves its next request with the
/// header table it had, and tells its client when the server shuts down.
#[test]
fn parked_http2_connections_over_tls_go_on_where_they_were() {
    let mut server = TestServer::start(
        Server::new().park_idle_after(Duration::from_millis(50)),
        echo,
    );
    let base = server.tasks();
    let mut config = (*server.client_config).clone();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let mut c = server.client_with(&Arc::new(config));
    // The preface, an empty SETTINGS and the acknowledgement of the server's.
    c.send(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0\0\0\0\x04\x01\0\0\0\0");
    // The payload of the next frame of `kind`, with its flags.
    let next = |c: &mut Client, kind: u8| loop {
        while c.buf.len() < 9
            || c.buf.len() < 9 + usize::from(c.buf[2]) + 256 * usize::from(c.buf[1])
        {
            assert!(c.fill(), "closed");
        }
        let len = usize::from(c.buf[2]) + 256 * usize::from(c.buf[1]);
        let frame: Vec<u8> = c.buf.drain(..9 + len).collect();
        if frame[3] == kind {
            break (frame[4], frame[9..].to_vec());
        }
    };
    // GET https /indexed, authority "t": the path goes into the header
    // table, and the later requests name it by its place there (62, or 63
    // once the authority is in too).
    let mut first = vec![0, 0, 15, 1, 5, 0, 0, 0, 1, 0x82, 0x87, 0x44, 8];
    first.extend_from_slice(b"/indexed");
    first.extend_from_slice(&[0x41, 1, b't']);
    c.send(&first);
    let (_, body) = next(&mut c, 0);
    assert!(String::from_utf8_lossy(&body).starts_with("GET /indexed "));
    for id in [3, 5, 7] {
        server.wait_for_tasks(base);
        c.send([0, 0, 4, 1, 5, 0, 0, 0, id, 0x82, 0x87, 0x80 | 63, 0x80 | 62]);
        let (_, again) = next(&mut c, 0);
        assert_eq!(again, body, "stream {id}");
    }
    server.wait_for_tasks(base);
    server.stop();
    let (_, goaway) = next(&mut c, 7);
    assert_eq!(goaway, [0, 0, 0, 7, 0, 0, 0, 0]);
}

/// `Server::spread_connections` over TLS: the worker with all the load gives
/// connections away, each closed with a `close_notify`.
#[cfg(target_os = "linux")]
#[test]
fn a_full_worker_gives_connections_away_over_tls() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    async fn worker(_: Request) -> Response {
        sleep(Duration::from_millis(20)).await;
        Response::text(format!("{}", giong::worker_id()))
    }
    let spreading = Server::new().spread_connections(true);
    let server = TestServer::start_on(2, spreading, worker, Duration::from_secs(30));
    // Whether worker 1 answers, and whether the connection closes.
    let ask = |client: &mut Client| {
        client.send("GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        let reply = client.reply();
        (
            reply.text() == "1",
            reply.header("connection") == Some("close"),
        )
    };
    let mut clients = Vec::new();
    while clients.len() < 20 {
        let mut client = server.client();
        if ask(&mut client) == (false, false) {
            clients.push(client);
        }
    }
    let moved = AtomicUsize::new(0);
    let from = Instant::now();
    std::thread::scope(|scope| {
        for mut client in clients {
            let (server, moved) = (&server, &moved);
            scope.spawn(move || {
                let mut new = false;
                while moved.load(SeqCst) < 3 && from.elapsed() < Duration::from_secs(60) {
                    let (on_1, closes) = ask(&mut client);
                    moved.fetch_add(usize::from(new && on_1), SeqCst);
                    new = closes;
                    if closes {
                        client.expect_closed();
                        client = server.client();
                    }
                }
            });
        }
    });
    assert!(moved.load(SeqCst) >= 3);
}
