//! `BodySender::send_shared`: one allocation sent to many streams, over
//! HTTP/1.1 (plain and TLS), HTTP/2 and HTTP/3, by raw clients that see the
//! framing and decide what they read (giong-http's own client for HTTP/3).

use std::future::{poll_fn, Future};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::pin::{pin, Pin};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::task::Poll;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_http::client::Client;
use giong_http::{Body, BodySender, Handler, Request, Response, Server, Trailers};
use giong_quic::{ClientConfig, Endpoint, ServerConfig};
use giong_tls::{Certificates, TlsAcceptor};

/// How long anything here may take: only a hang gets there.
const PATIENCE: Duration = Duration::from_secs(30);

/// More than the socket buffers of a connection hold: a client that does not
/// read stops the server in the middle of it.
const HUGE: usize = 12 << 20;

// ------------------------------------------------------------------ harness

type Produced = Pin<Box<dyn Future<Output = ()>>>;
type Produce = Arc<dyn Fn(BodySender, String) -> Produced + Send + Sync>;

/// Answers every request with a body that `produce` sends, given the path.
/// `/204` has the status that allows no body.
#[derive(Clone)]
struct App(Produce);

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        let (tx, body) = Body::channel();
        drop(giong::spawn((self.0)(tx, req.path().to_owned())));
        let status = if req.path() == "/204" { 204 } else { 200 };
        Response::new(status).body(body)
    }
}

/// One worker that serves the same app over every protocol.
struct TestServer {
    plain: SocketAddr,
    tls: SocketAddr,
    quic: SocketAddr,
    root: rustls::RootCertStore,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
}

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl TestServer {
    fn start<P, F>(server: Server, produce: P) -> Self
    where
        P: Fn(BodySender, String) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + 'static,
    {
        let app = App(Arc::new(move |tx, path| Box::pin(produce(tx, path))));
        let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let mut root = rustls::RootCertStore::empty();
        root.add(key.cert.der().clone()).unwrap();
        let (cert, secret) = (key.cert.pem(), key.key_pair.serialize_pem());
        let certificates = Certificates::from_pem(cert.as_bytes(), secret.as_bytes()).unwrap();
        let acceptor = TlsAcceptor::with_certificates(&certificates).unwrap();
        let secret = rustls::pki_types::PrivatePkcs8KeyDer::from(key.key_pair.serialize_der());
        let mut quic = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![key.cert.der().clone()], secret.into())
            .unwrap();
        quic.alpn_protocols = vec![b"h3".to_vec()];

        let rt = giong::Builder::new()
            .workers(1)
            .shutdown_grace(Duration::from_millis(100))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tell, told) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let server = server.clone().http2_prior_knowledge(true);
                let (app, tell) = (app.clone(), tell.clone());
                let (acceptor, quic) = (acceptor.clone(), quic.clone());
                async move {
                    let any = "127.0.0.1:0".parse().unwrap();
                    let plain = TcpListener::bind("127.0.0.1:0").unwrap();
                    let tls = TcpListener::bind("127.0.0.1:0").unwrap();
                    let quic = Endpoint::server(any, ServerConfig::new(quic).unwrap()).unwrap();
                    tell.send([
                        plain.local_addr().unwrap(),
                        tls.local_addr().unwrap(),
                        quic.local_addr().unwrap(),
                    ])
                    .unwrap();
                    let (serve, plain_app) = (server.clone(), app.clone());
                    drop(giong::spawn(async move {
                        serve.serve(plain, plain_app).await;
                    }));
                    let (serve, quic_app) = (server.clone(), app.clone());
                    drop(giong::spawn(async move {
                        serve.serve_h3(quic, quic_app).await;
                    }));
                    server.serve_tls(tls, acceptor, app).await;
                }
            })
            .unwrap();
        });
        let [plain, tls, quic] = told.recv_timeout(PATIENCE).unwrap();
        Self {
            plain,
            tls,
            quic,
            root,
            handle,
            thread: Some(thread),
        }
    }

    /// An HTTP/1.1 connection, over TLS or not.
    fn h1(&self, tls: bool) -> Http1 {
        let tcp = connect(if tls { self.tls } else { self.plain });
        let wire: Box<dyn Wire> = if tls {
            let config = self.client_tls(b"http/1.1");
            let name = "127.0.0.1".try_into().unwrap();
            let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
            Box::new(rustls::StreamOwned::new(conn, tcp))
        } else {
            Box::new(tcp)
        };
        Http1 {
            wire,
            buf: Vec::new(),
        }
    }

    fn client_tls(&self, alpn: &[u8]) -> rustls::ClientConfig {
        let mut config = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(self.root.clone())
            .with_no_client_auth();
        config.alpn_protocols = vec![alpn.to_vec()];
        config
    }

    /// Runs `test` with giong-http's client over HTTP/3 and the server's URL.
    fn h3<F: Future<Output = ()>>(&self, test: impl FnOnce(Client, String) -> F) {
        let config = ClientConfig::new(self.client_tls(b"h3")).unwrap();
        let base = format!("https://{}", self.quic);
        giong::Builder::new()
            .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
            .block_on(async move {
                let client = Client::builder()
                    .http3_prior_knowledge(config)
                    .timeout(PATIENCE)
                    .build();
                test(client, base).await;
            })
            .unwrap();
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            let ended = thread.join();
            if !std::thread::panicking() {
                ended.unwrap();
            }
        }
    }
}

trait Wire: Read + Write {}
impl<T: Read + Write> Wire for T {}

fn connect(addr: SocketAddr) -> TcpStream {
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_nodelay(true).unwrap();
    tcp.set_read_timeout(Some(PATIENCE)).unwrap();
    tcp
}

/// Reads what `wire` has into `buf`; `false` at the end of the stream, clean
/// or not. `true` may also mean that nothing came yet.
fn fill(wire: &mut dyn Wire, buf: &mut Vec<u8>) -> bool {
    let mut chunk = [0; 64 * 1024];
    match wire.read(&mut chunk) {
        Ok(0) => false,
        Ok(n) => {
            buf.extend_from_slice(&chunk[..n]);
            true
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            false
        }
        // A runtime of this thread's own has ended a moment ago: the kernel
        // interrupts the thread once while it takes the io_uring apart.
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => true,
        Err(e) => panic!("read failed: {e}"),
    }
}

/// An HTTP/1.1 client that sees each chunk.
struct Http1 {
    wire: Box<dyn Wire>,
    buf: Vec<u8>,
}

impl Http1 {
    fn ask(&mut self, method: &str, path: &str, version: &str) {
        write!(self.wire, "{method} {path} {version}\r\nHost: t\r\n\r\n").unwrap();
        self.wire.flush().unwrap();
    }

    fn get(&mut self, path: &str) {
        self.ask("GET", path, "HTTP/1.1");
        let head = self.head();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("chunked"), "{head}");
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        while self.buf.len() < n {
            assert!(fill(&mut *self.wire, &mut self.buf), "cut short");
        }
        self.buf.drain(..n).collect()
    }

    /// Up to and without `end`.
    fn until(&mut self, end: &[u8]) -> String {
        loop {
            if let Some(at) = self.buf.windows(end.len()).position(|w| w == end) {
                let line = self.take(at + end.len());
                return String::from_utf8(line[..at].to_vec()).unwrap();
            }
            assert!(fill(&mut *self.wire, &mut self.buf), "cut short");
        }
    }

    fn head(&mut self) -> String {
        self.until(b"\r\n\r\n")
    }

    /// The next chunk with the CRLF after it; empty for the last one, whose
    /// trailer section is left.
    fn chunk(&mut self) -> Vec<u8> {
        let size = usize::from_str_radix(&self.until(b"\r\n"), 16).unwrap();
        let data = self.take(size);
        if size > 0 {
            assert_eq!(self.take(2), b"\r\n");
        }
        data
    }

    /// What comes until the server closes.
    fn rest(mut self) -> Vec<u8> {
        while fill(&mut *self.wire, &mut self.buf) {}
        self.buf
    }
}

/// An HTTP/2 client that opens windows only when a test says so.
struct Http2 {
    tcp: TcpStream,
    buf: Vec<u8>,
}

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const WINDOW_UPDATE: u8 = 8;
const END_STREAM: u8 = 1;

impl Http2 {
    /// Every stream starts with a window of `window` bytes, the connection
    /// with the 65,535 of the protocol.
    fn connect(server: &TestServer, window: u32) -> Self {
        let mut c = Self {
            tcp: connect(server.plain),
            buf: Vec::new(),
        };
        c.tcp
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .unwrap();
        let mut settings = vec![0, 4];
        settings.extend(window.to_be_bytes());
        c.send(SETTINGS, 0, 0, &settings);
        c.send(SETTINGS, 1, 0, &[]);
        c
    }

    fn send(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut frame = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        frame.extend([kind, flags]);
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        self.tcp.write_all(&frame).unwrap();
    }

    fn get(&mut self, stream: u32, path: &str) {
        // :method GET, :scheme http, :authority t, :path.
        let mut block = vec![0x82, 0x86, 0x01, 1, b't', 0x04, path.len() as u8];
        block.extend(path.as_bytes());
        self.send(HEADERS, 0x4 | END_STREAM, stream, &block);
    }

    fn open_window(&mut self, stream: u32, by: u32) {
        self.send(WINDOW_UPDATE, 0, stream, &by.to_be_bytes());
    }

    /// The next frame that is not about the connection: its kind, its
    /// flags, its stream and its payload.
    fn frame(&mut self) -> (u8, u8, u32, Vec<u8>) {
        loop {
            while self.buf.len() < 9 {
                assert!(fill(&mut self.tcp, &mut self.buf), "cut short");
            }
            let len = u32::from_be_bytes([0, self.buf[0], self.buf[1], self.buf[2]]) as usize;
            while self.buf.len() < 9 + len {
                assert!(fill(&mut self.tcp, &mut self.buf), "cut short");
            }
            let frame: Vec<u8> = self.buf.drain(..9 + len).collect();
            let stream = u32::from_be_bytes(frame[5..9].try_into().unwrap());
            if stream != 0 {
                return (frame[3], frame[4], stream, frame[9..].to_vec());
            }
        }
    }

    /// The bodies of `streams`, read to their ends with windows that open
    /// again as the data arrives. No DATA frame is above 16 KiB.
    fn bodies(&mut self, streams: &[u32]) -> Vec<Vec<u8>> {
        let mut bodies = vec![Vec::new(); streams.len()];
        let mut open = streams.len();
        while open > 0 {
            let (kind, flags, stream, payload) = self.frame();
            let at = streams.iter().position(|&s| s == stream).unwrap();
            assert_ne!(kind, RST_STREAM, "stream {stream} was reset");
            if kind == DATA && !payload.is_empty() {
                assert!(payload.len() <= 16 * 1024);
                bodies[at].extend(&payload);
                self.open_window(0, payload.len() as u32);
                if flags & END_STREAM == 0 {
                    self.open_window(stream, payload.len() as u32);
                }
            }
            if flags & END_STREAM != 0 {
                open -= 1;
            }
        }
        bodies
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 + i / 253) as u8).collect()
}

fn shared(len: usize) -> Arc<[u8]> {
    pattern(len).into()
}

/// Waits until `done`.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until nothing but the test and the producer's closure hold `frame`.
fn wait_until_let_go(frame: &Arc<[u8]>) {
    eventually("a connection still holds the allocation", || {
        Arc::strong_count(frame) == AT_REST
    });
}

const AT_REST: usize = 2;

fn next<T>(told: &Receiver<T>) -> T {
    told.recv_timeout(PATIENCE).expect("nothing came")
}

/// What a producer tells the test about how a send ended.
fn outcome(result: std::io::Result<()>) -> String {
    result.map_or_else(|e| e.to_string(), |()| "sent".into())
}

// ------------------------------------------------------- bytes and framing

/// Around every size at which a path changes: 4 KiB and 32 KiB (HTTP/1.1),
/// 16 KiB (a DATA frame, a TLS record), 64 KiB (the first windows of
/// HTTP/2), and the 1 KiB of HTTP/3.
const SIZES: &[usize] = &[
    1,
    200,
    1024,
    1025,
    4095,
    4096,
    16 * 1024,
    16 * 1024 + 1,
    32 * 1024 - 1,
    32 * 1024,
    70_000,
    300_000,
];

#[test]
fn the_same_frames_reach_every_stream_of_every_protocol() {
    let frames: Vec<_> = SIZES.iter().map(|&n| shared(n)).collect();
    let all = frames.concat();
    let sent = frames.clone();
    let server = TestServer::start(Server::new(), move |tx, _| {
        let sent = sent.clone();
        async move {
            for frame in &sent {
                tx.send_shared(frame.clone()).await.unwrap();
            }
        }
    });

    // Two subscribers each, and over HTTP/1.1 a chunk for each frame.
    for tls in [false, true] {
        let mut subscribers = [server.h1(tls), server.h1(tls)];
        subscribers.iter_mut().for_each(|c| c.get("/"));
        for frame in &frames {
            for c in &mut subscribers {
                assert!(c.chunk() == **frame, "{} bytes, TLS {tls}", frame.len());
            }
        }
        for c in &mut subscribers {
            assert!(c.chunk().is_empty());
            assert_eq!(c.take(2), b"\r\n");
            // The connection goes on.
            c.get("/");
            assert_eq!(c.chunk(), pattern(1));
        }
    }

    // On one connection, with windows far smaller than the frames.
    let mut c = Http2::connect(&server, 10_000);
    c.get(1, "/");
    c.get(3, "/");
    for body in c.bodies(&[1, 3]) {
        assert!(body == all);
    }

    server.h3(|client, base| async move {
        let mut responses = Vec::new();
        for _ in 0..2 {
            responses.push(client.get(&base).send_streaming().await.unwrap());
        }
        for mut response in responses {
            let mut body = Vec::new();
            while let Some(piece) = response.chunk().await.unwrap() {
                body.extend(piece);
            }
            assert!(body == all);
        }
    });
    // The list the producer's closure holds is one more owner.
    frames.iter().for_each(wait_until_let_go);
}

#[test]
fn both_kinds_of_send_keep_their_order() {
    let frames = [shared(300), shared(5000), shared(50_000)];
    let mut all = Vec::new();
    for round in 0..4 {
        for frame in &frames {
            all.extend(format!("own {round} ").bytes());
            all.extend(&**frame);
            all.extend(vec![round; 40_000]);
            all.extend(&**frame);
        }
    }
    let server = TestServer::start(Server::new(), move |tx, _| {
        let frames = frames.clone();
        async move {
            for round in 0..4 {
                for frame in &frames {
                    tx.send(format!("own {round} ")).await.unwrap();
                    tx.send_shared(frame.clone()).await.unwrap();
                    // Skipped, as an empty piece of `send` is: an empty
                    // chunk would end the body.
                    tx.send_shared(Arc::from([])).await.unwrap();
                    tx.send(vec![round; 40_000]).await.unwrap();
                    tx.send_shared(frame.clone()).await.unwrap();
                }
            }
            let trailers = Trailers::new().field("x-sum", "7").unwrap();
            tx.send_trailers(trailers).unwrap();
        }
    });
    for tls in [false, true] {
        let mut c = server.h1(tls);
        c.get("/");
        let mut body = Vec::new();
        loop {
            let chunk = c.chunk();
            if chunk.is_empty() {
                break;
            }
            body.extend(chunk);
        }
        assert!(body == all, "TLS {tls}");
        assert_eq!(c.head(), "x-sum: 7");
    }
    let mut c = Http2::connect(&server, 3000);
    c.get(1, "/");
    assert!(c.bodies(&[1]) == [&all[..]]);
    server.h3(|client, base| async move {
        let mut response = client.get(&base).send_streaming().await.unwrap();
        let mut body = Vec::new();
        while let Some(piece) = response.chunk().await.unwrap() {
            body.extend(piece);
        }
        assert!(body == all);
        let trailers = response.trailers().expect("trailers");
        assert_eq!(trailers.get_str("x-sum"), Some("7"));
    });
}

/// An event is of use to a client when it is there, not when the next one
/// is: it arrives to its last byte, the CRLF of its chunk included, while
/// the producer has nothing more to send, and the server lets go of it.
#[test]
fn an_event_arrives_whole_before_the_next_one_exists() {
    for len in [200, 5000, 20_000, 40_000] {
        let frame = shared(len);
        let sent = frame.clone();
        let server = TestServer::start(Server::new(), move |tx, _| {
            let sent = sent.clone();
            async move {
                tx.send_shared(sent).await.unwrap();
                tx.closed().await;
            }
        });
        for tls in [false, true] {
            let mut c = server.h1(tls);
            c.get("/");
            assert!(c.chunk() == *frame, "{len} bytes, TLS {tls}");
            wait_until_let_go(&frame);
        }
        let mut c = Http2::connect(&server, 1 << 20);
        c.get(1, "/");
        let mut got = 0;
        while got < len {
            let (kind, _, _, payload) = c.frame();
            got += if kind == DATA { payload.len() } else { 0 };
        }
        wait_until_let_go(&frame);
        server.h3(|client, base| async move {
            let mut response = client.get(&base).send_streaming().await.unwrap();
            let mut got = 0;
            while got < len {
                got += response.chunk().await.unwrap().unwrap().len();
            }
        });
        wait_until_let_go(&frame);
    }
}

#[test]
fn an_http_1_0_client_gets_the_bytes_alone() {
    let frames = [shared(200), shared(5000), shared(70_000)];
    let all = frames.concat();
    let server = TestServer::start(Server::new(), move |tx, _| {
        let frames = frames.clone();
        async move {
            for frame in &frames {
                tx.send_shared(frame.clone()).await.unwrap();
            }
        }
    });
    for tls in [false, true] {
        let mut c = server.h1(tls);
        c.ask("GET", "/", "HTTP/1.0");
        assert!(!c.head().contains("chunked"));
        assert!(c.rest() == all, "TLS {tls}");
    }
}

#[test]
fn an_aborted_body_ends_without_its_last_chunk() {
    let server = TestServer::start(Server::new(), |tx, _| async move {
        tx.send_shared(shared(5000)).await.unwrap();
        tx.abort();
    });
    let mut c = server.h1(false);
    c.get("/");
    assert_eq!(c.chunk(), pattern(5000));
    assert_eq!(c.rest(), b"");
}

// ------------------------------------------------- the end of the sender

#[test]
fn a_response_without_a_body_refuses_the_piece() {
    let frame = shared(5000);
    let sent = frame.clone();
    let (tell, told) = mpsc::channel();
    let server = TestServer::start(Server::new(), move |tx, _| {
        let (sent, tell) = (sent.clone(), tell.clone());
        async move {
            // The first may get in before the connection has looked.
            while tx.send_shared(sent.clone()).await.is_ok() {}
            tell.send(outcome(tx.send_shared(sent).await)).unwrap();
            tell.send(outcome(tx.send_shared(Arc::from([])).await))
                .unwrap();
        }
    });
    let mut c = server.h1(false);
    for (method, path) in [("HEAD", "/"), ("GET", "/204")] {
        c.ask(method, path, "HTTP/1.1");
        c.head();
        // An empty piece is refused too, as `send` refuses one.
        for _ in 0..2 {
            let outcome = next(&told);
            assert!(outcome.starts_with("GIONG-E1114"), "{outcome}");
        }
    }
    wait_until_let_go(&frame);
}

/// Cancel safety: the future waits for the piece before it, is dropped, and
/// has sent nothing and holds nothing.
#[test]
fn a_send_dropped_while_it_waits_did_not_send() {
    let (first, dropped, last) = (shared(5000), shared(6000), shared(7000));
    let all = [&first[..], &last[..]].concat();
    let sent = dropped.clone();
    let (tell, told) = mpsc::channel();
    let server = TestServer::start(Server::new(), move |tx, _| {
        let (first, last, tell) = (first.clone(), last.clone(), tell.clone());
        let dropped = sent.clone();
        async move {
            // Nothing awaits in between, so the connection cannot take the
            // first piece before the second is given up.
            poll_fn(|cx| {
                assert!(pin!(tx.send_shared(first.clone())).poll(cx).is_ready());
                {
                    let mut waiting = pin!(tx.send_shared(dropped.clone()));
                    assert!(waiting.as_mut().poll(cx).is_pending());
                    // An empty piece waits for nothing.
                    assert!(pin!(tx.send_shared(Arc::from([]))).poll(cx).is_ready());
                }
                Poll::Ready(())
            })
            .await;
            drop(dropped);
            tell.send(()).unwrap();
            tx.send_shared(last).await.unwrap();
        }
    });
    let mut c = server.h1(false);
    c.get("/");
    next(&told);
    wait_until_let_go(&dropped);
    assert!([c.chunk(), c.chunk()].concat() == all);
    assert!(c.chunk().is_empty());
}

// ------------------------------------------------ clients that do not read

/// Sends `frame` over and over, telling the test of each send and of the
/// error that ends them, with the path. `/once` sends it once, untold.
fn repeat(server: Server, frame: &Arc<[u8]>) -> (TestServer, Receiver<(String, String)>) {
    let sent = frame.clone();
    let (tell, told): (Sender<(String, String)>, _) = mpsc::channel();
    let server = TestServer::start(server, move |tx, path| {
        let (sent, tell) = (sent.clone(), tell.clone());
        async move {
            loop {
                let result = tx.send_shared(sent.clone()).await;
                let over = result.is_err() || path == "/once";
                if path != "/once" {
                    let _ = tell.send((path.clone(), outcome(result)));
                }
                if over {
                    return;
                }
            }
        }
    });
    (server, told)
}

/// Twenty requests to the server's one worker: whatever was ready to run
/// before them has run.
fn turns(server: &TestServer) {
    let mut other = server.h1(false);
    for _ in 0..20 {
        other.ask("HEAD", "/once", "HTTP/1.1");
        other.head();
    }
}

/// Waits until the client of `path`, which reads nothing, has stopped the
/// producer: one piece is being written and one waits. Gives how many were
/// sent.
fn wait_until_stalled(server: &TestServer, told: &Receiver<(String, String)>, path: &str) -> usize {
    let mut sent = 0;
    loop {
        while sent < 2 {
            assert_eq!(next(told), (path.into(), "sent".into()));
            sent += 1;
        }
        turns(server);
        let more = told.try_iter().count();
        if more == 0 {
            // On Linux the sockets hold less than the first piece. Windows
            // takes a whole send whose first bytes have room.
            assert!(sent == 2 || !cfg!(target_os = "linux"), "{sent} sent");
            return sent;
        }
        sent += more;
    }
}

/// The producer is stopped, and none of the pieces under way is a copy.
#[test]
fn a_client_that_does_not_read_holds_references_and_stops_the_producer() {
    // Over HTTP/2 the client's windows stop the server, so the frames may be
    // small: small ones are not gathered in a buffer of the stream either.
    for (protocol, len) in [("plain", HUGE), ("tls", HUGE), ("h2", 5000), ("h3", HUGE)] {
        let frame = shared(len);
        let (server, told) = repeat(Server::new(), &frame);
        let (frame, check) = (&frame, || {
            let sent = wait_until_stalled(&server, &told, "/stall");
            // No socket buffer is in the way of HTTP/2's closed window.
            assert!(protocol != "h2" || sent == 2, "{sent} sent");
            // The producer's own, the one written, the one that waits, the one
            // `send_shared` has. More where the driver keeps one for a send
            // without a copy.
            let held = Arc::strong_count(&frame) - AT_REST;
            assert!(held >= 4, "{protocol}: {held}");
        });
        match protocol {
            "h2" => {
                let mut c = Http2::connect(&server, 1000);
                c.get(1, "/stall");
                check();
            }
            "h3" => server.h3(|client, base| async move {
                let url = format!("{base}/stall");
                let response = client.get(&url).send_streaming().await.unwrap();
                // This thread answers the server's packets while it waits.
                let start = Instant::now();
                while Arc::strong_count(frame) < AT_REST + 4 {
                    assert!(start.elapsed() < PATIENCE);
                    giong::time::sleep(Duration::from_millis(5)).await;
                }
                check();
                drop(response);
            }),
            _ => {
                let mut c = server.h1(protocol == "tls");
                c.get("/stall");
                check();
            }
        }
    }
}

#[test]
fn a_client_that_leaves_ends_its_own_stream_and_no_other() {
    let frame = shared(HUGE);
    let (server, told) = repeat(Server::new(), &frame);
    let mut plain = server.h1(false);
    plain.get("/plain");
    wait_until_stalled(&server, &told, "/plain");
    let mut tls = server.h1(true);
    tls.get("/tls");
    wait_until_stalled(&server, &told, "/tls");
    let mut h2 = Http2::connect(&server, 1000);
    h2.get(1, "/h2");
    wait_until_stalled(&server, &told, "/h2");

    let mut reader = server.h1(false);
    reader.get("/reader");
    let gone = |path: &str| loop {
        let (of, outcome) = next(&told);
        if of == path {
            assert!(outcome.starts_with("GIONG-E1114"), "{outcome}");
            break;
        }
        assert_eq!((&*of, &*outcome), ("/reader", "sent"));
    };
    assert!(reader.chunk() == *frame);
    drop(plain);
    gone("/plain");
    assert!(reader.chunk() == *frame);
    drop(tls);
    gone("/tls");
    assert!(reader.chunk() == *frame);
    // One stream of a connection, which goes on.
    h2.send(RST_STREAM, 0, 1, &8u32.to_be_bytes());
    gone("/h2");
    h2.get(3, "/once");
    h2.open_window(0, 1000);
    let mut got = 0;
    while got < 1000 {
        let (kind, _, stream, payload) = h2.frame();
        got += if (kind, stream) == (DATA, 3) {
            payload.len()
        } else {
            0
        };
    }
    assert!(reader.chunk() == *frame);
    drop((reader, h2));
    wait_until_let_go(&frame);
}

#[test]
fn a_client_that_takes_nothing_is_cut_off_after_the_write_timeout() {
    let frame = shared(HUGE);
    let (server, told) = repeat(
        Server::new().write_timeout(Duration::from_millis(500)),
        &frame,
    );
    let gone = |path: &str| {
        let outcome = loop {
            let (of, outcome) = next(&told);
            assert_eq!(of, path);
            if outcome != "sent" {
                break outcome;
            }
        };
        assert!(outcome.starts_with("GIONG-E1114"), "{outcome}");
    };
    // The kernel may keep what an io_uring send without a copy gave it for as
    // long as the client's side of the connection is there. And a request
    // makes the worker turn: it frees a write given up when it next does.
    let let_go = || {
        turns(&server);
        wait_until_let_go(&frame);
    };
    let mut plain = server.h1(false);
    plain.get("/plain");
    gone("/plain");
    drop(plain);
    let_go();
    let mut tls = server.h1(true);
    tls.get("/tls");
    gone("/tls");
    drop(tls);
    let_go();
    let mut h2 = Http2::connect(&server, 1000);
    h2.get(1, "/h2");
    gone("/h2");
    // Its connection is still there, and holds nothing.
    let_go();
    server.h3(|client, base| async move {
        let url = format!("{base}/h3");
        let response = client.get(&url).send_streaming().await.unwrap();
        // The client's connection answers meanwhile; its stream is not read.
        let start = Instant::now();
        let cut = |(_, outcome): (String, String)| outcome.starts_with("GIONG-E1114");
        while !told.try_iter().any(cut) {
            assert!(start.elapsed() < PATIENCE, "never cut off");
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        drop(response);
    });
    let_go();
}
