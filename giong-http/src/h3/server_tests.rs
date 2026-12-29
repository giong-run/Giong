//! The HTTP/3 server end to end: a giong-quic client that writes the
//! frames by hand (so that it can also write wrong ones) against
//! `Server::serve_h3` on the same worker.

use std::cell::{Cell, RefCell};
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong_quic::{ClientConfig, Connection, Endpoint, SendStream, ServerConfig, TransportConfig};

use super::frame::{kind, read_varint, write_varint, Header, Settings};
use super::qpack::{self, Encoder};
use crate::h2::hpack::Index;
use crate::{Body, Handler, Request, Response, Server, Version};

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls() -> (rustls::ServerConfig, rustls::ClientConfig) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    server.alpn_protocols = vec![b"h3".to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"h3".to_vec()];
    (server, client)
}

/// The application under test.
struct App;

/// Handlers of `/counted` started so far: only one test asks for it.
static COUNTED: AtomicUsize = AtomicUsize::new(0);

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        match req.path() {
            "/" => {
                assert_eq!(req.version(), Version::Http3);
                assert!(req.peer_addr().is_some());
                Response::text("hello over HTTP/3")
                    .header("x-version", req.version().to_string())
                    .header(
                        "x-host",
                        String::from_utf8_lossy(req.header("host").unwrap()),
                    )
            }
            "/early" => Response::text(req.is_early_data().to_string()),
            "/echo" => Response::new(200).body(req.body().to_vec()),
            "/big" => Response::new(200).body(pattern(1 << 20)),
            "/counted" => {
                COUNTED.fetch_add(1, Ordering::Relaxed);
                Response::new(200).body(pattern(1 << 20))
            }
            "/empty" => Response::new(204),
            "/upload" | "/upload-late" => {
                if req.path() == "/upload-late" {
                    // Work before the body is asked for (an authorization
                    // check, say).
                    giong::time::sleep(std::time::Duration::from_millis(700)).await;
                }
                let body = req.body_stream().expect("a streamed body");
                let mut sum = 0u64;
                let mut len = 0u64;
                loop {
                    match body.chunk().await {
                        Ok(Some(piece)) => {
                            len += piece.len() as u64;
                            sum += piece.iter().map(|&b| u64::from(b)).sum::<u64>();
                        }
                        Ok(None) => break Response::text(format!("{len} {sum}")),
                        Err(e) => {
                            break Response::new(400).body(format!(
                                "{:?}",
                                giong::error::code(&e).map(|c| c.to_string())
                            ))
                        }
                    }
                }
            }
            "/events" => {
                let (tx, body) = Body::channel();
                drop(giong::spawn(async move {
                    for piece in ["one ", "two ", "three"] {
                        if tx.send(piece).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(pattern(100_000)).await;
                }));
                Response::new(200).body(body)
            }
            "/file" => {
                let path = std::env::temp_dir().join(format!("giong-h3-{}", std::process::id()));
                std::fs::write(&path, pattern(300_000)).unwrap();
                let file = giong::fs::File::open(&path).await.unwrap();
                let _ = std::fs::remove_file(&path);
                Response::new(200).body(Body::file(file).unwrap())
            }
            "/sleep" => {
                giong::time::sleep(std::time::Duration::from_millis(200)).await;
                Response::text("slept")
            }
            "/sleep-big" => {
                giong::time::sleep(std::time::Duration::from_millis(100)).await;
                Response::new(200).body(pattern(512 << 10))
            }
            "/trailers" => {
                // Reads the body, then answers with its size, the trailers
                // it came with echoed in trailers of the response.
                let body = req.body_stream().expect("a streamed body");
                let mut len = 0;
                while let Some(piece) = body.chunk().await.unwrap() {
                    len += piece.len();
                }
                let mut trailers = crate::Trailers::new()
                    .field("x-size", len.to_string())
                    .unwrap();
                if let Some(sent) = body.trailers() {
                    for (name, value) in sent.iter() {
                        trailers = trailers.field(&format!("x-echo-{name}"), value).unwrap();
                    }
                }
                let (tx, out) = Body::channel();
                drop(giong::spawn(async move {
                    tx.send(format!("{len} bytes")).await.unwrap();
                    tx.send_trailers(trailers).unwrap();
                }));
                Response::new(200).body(out)
            }
            "/panic" => panic!("the handler panics on purpose (expected by this test)"),
            _ => Response::new(404),
        }
    }

    fn stream_body(&self, req: &Request) -> Option<u64> {
        matches!(req.path(), "/upload" | "/upload-late" | "/trailers").then_some(1 << 20)
    }
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 + i / 253) as u8).collect()
}

/// A client connection with its control stream open.
struct Client {
    conn: Rc<Connection>,
    control: SendStream,
    _endpoint: Endpoint,
}

/// Starts a server with `server` and connects a client to it, without the
/// client's control stream.
async fn connect_bare(server: Server) -> (Rc<Connection>, Endpoint) {
    connect_bare_with(server, TransportConfig::default()).await
}

/// [`connect_bare`] with the client's transport settings.
async fn connect_bare_with(
    server: Server,
    transport: TransportConfig,
) -> (Rc<Connection>, Endpoint) {
    connect_over(server, transport, |server| server).await
}

/// [`connect_bare_with`] by way of the address that `path` gives for the
/// server's.
async fn connect_over(
    server: Server,
    transport: TransportConfig,
    path: impl FnOnce(SocketAddr) -> SocketAddr,
) -> (Rc<Connection>, Endpoint) {
    let (server_tls, client_tls) = tls();
    let endpoint = Endpoint::server(
        "127.0.0.1:0".parse().unwrap(),
        ServerConfig::new(server_tls).unwrap(),
    )
    .unwrap();
    let addr = path(endpoint.local_addr().unwrap());
    drop(giong::spawn(
        async move { server.serve_h3(endpoint, App).await },
    ));
    let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let cfg = ClientConfig::new(client_tls).unwrap().transport(transport);
    let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
    (Rc::new(conn), client)
}

/// A way to `server` that takes `delay` in each direction and loses as many of
/// the server's next datagrams as `lose` says.
fn by_way_of(server: SocketAddr, delay: Duration, lose: Arc<AtomicUsize>) -> SocketAddr {
    let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = front.local_addr().unwrap();
    let client = Arc::new(std::sync::Mutex::new(addr));
    for to_server in [true, false] {
        let (from, to) = match to_server {
            true => (front.clone(), back.clone()),
            false => (back.clone(), front.clone()),
        };
        let (client, lose) = (client.clone(), lose.clone());
        let (put, take) = std::sync::mpsc::channel::<(Instant, SocketAddr, Vec<u8>)>();
        std::thread::spawn(move || {
            for (due, addr, datagram) in take {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let _ = to.send_to(&datagram, addr);
            }
        });
        std::thread::spawn(move || {
            let mut buf = [0; 65_536];
            while let Ok((n, peer)) = from.recv_from(&mut buf) {
                let mut seen = client.lock().unwrap();
                let addr = if to_server {
                    *seen = peer;
                    server
                } else if lose.load(Ordering::Relaxed) > 0 {
                    lose.fetch_sub(1, Ordering::Relaxed);
                    continue;
                } else {
                    *seen
                };
                let _ = put.send((Instant::now() + delay, addr, buf[..n].to_vec()));
            }
        });
    }
    addr
}

async fn connect_to(server: Server) -> Client {
    connect_with(server, TransportConfig::default()).await
}

/// [`connect_to`] with the client's transport settings.
async fn connect_with(server: Server, transport: TransportConfig) -> Client {
    begin(connect_bare_with(server, transport).await).await
}

/// Opens the control stream of a client that [`connect_bare`] connected.
async fn begin((conn, endpoint): (Rc<Connection>, Endpoint)) -> Client {
    let mut control = conn.open_uni().await.unwrap();
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    control.write_all(&out).await.unwrap();
    Client {
        conn,
        control,
        _endpoint: endpoint,
    }
}

/// One more client of a server already running at `addr`.
async fn dial(addr: SocketAddr, cfg: &ClientConfig) -> Client {
    let endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let conn = endpoint.connect(addr, "localhost", cfg).await.unwrap();
    let mut control = conn.open_uni().await.unwrap();
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    control.write_all(&out).await.unwrap();
    Client {
        conn: Rc::new(conn),
        control,
        _endpoint: endpoint,
    }
}

async fn connect() -> Client {
    connect_to(Server::new()).await
}

/// A HEADERS frame with these fields.
fn headers(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut block = Vec::new();
    Encoder::begin(&mut block);
    for (name, value) in fields {
        Encoder::field(name.as_bytes(), value.as_bytes(), Index::Yes, &mut block);
    }
    let mut out = Vec::new();
    Header::write(&mut out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
    out
}

fn get(path: &str) -> Vec<u8> {
    headers(&[
        (":method", "GET"),
        (":scheme", "https"),
        (":authority", "localhost"),
        (":path", path),
    ])
}

fn post(path: &str, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut fields = vec![
        (":method", "POST"),
        (":scheme", "https"),
        (":authority", "localhost"),
        (":path", path),
    ];
    fields.extend_from_slice(extra);
    headers(&fields)
}

fn data(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    Header::write(&mut out, kind::DATA, body.len() as u64);
    out.extend_from_slice(body);
    out
}

#[derive(Debug, Default)]
struct Reply {
    /// The statuses of the interim responses, then of the final one.
    statuses: Vec<u16>,
    fields: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn status(&self) -> u16 {
        *self.statuses.last().expect("a response")
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Reads the frames of a whole response stream.
fn parse(mut bytes: &[u8]) -> Reply {
    let mut reply = Reply::default();
    while !bytes.is_empty() {
        let (kind, a) = read_varint(bytes).expect("a frame type");
        let (len, b) = read_varint(&bytes[a..]).expect("a frame length");
        let payload = &bytes[a + b..a + b + len as usize];
        bytes = &bytes[a + b + len as usize..];
        match kind {
            kind::HEADERS => {
                reply.fields.clear();
                qpack::decode(payload, |name, value| {
                    let (name, value) = (
                        String::from_utf8(name.to_vec()).unwrap(),
                        String::from_utf8(value.to_vec()).unwrap(),
                    );
                    if name == ":status" {
                        reply.statuses.push(value.parse().unwrap());
                    } else {
                        reply.fields.push((name, value));
                    }
                })
                .expect("a field section that decodes");
            }
            kind::DATA => reply.body.extend_from_slice(payload),
            other => panic!("unexpected frame type {other}"),
        }
    }
    reply
}

/// Sends `request` on a new stream and reads the whole response.
async fn roundtrip(client: &Client, request: Vec<u8>) -> io::Result<Reply> {
    let (mut send, mut recv) = client.conn.open_bi().await?;
    send.write_all(&request).await?;
    send.finish()?;
    Ok(parse(&recv.read_to_end(8 << 20).await?))
}

fn run<F: std::future::Future<Output = ()>>(test: impl FnOnce() -> F) {
    crate::quiet_panics::quiet_expected_panics();
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(test())
        .unwrap();
}

fn text(e: &io::Error) -> String {
    e.to_string()
}

#[test]
fn requests_without_a_body_are_answered() {
    run(|| async {
        let client = connect().await;
        let reply = roundtrip(&client, get("/")).await.unwrap();
        assert_eq!(reply.statuses, [200]);
        assert_eq!(reply.body, b"hello over HTTP/3");
        assert_eq!(reply.field("x-version"), Some("HTTP/3"));
        assert_eq!(reply.field("x-host"), Some("localhost"));
        assert_eq!(reply.field("content-length"), Some("17"));
        assert!(reply.field("date").is_some());

        // HEAD: the fields of GET, no body.
        let mut head = headers(&[
            (":method", "HEAD"),
            (":scheme", "https"),
            (":authority", "localhost"),
            (":path", "/"),
        ]);
        // Frames of unknown types are ignored, wherever they are.
        Header::write(&mut head, 0x21 + 0x1f * 3, 4);
        head.extend_from_slice(b"skip");
        let reply = roundtrip(&client, head).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.field("content-length"), Some("17"));
        assert!(reply.body.is_empty());

        let reply = roundtrip(&client, get("/empty")).await.unwrap();
        assert_eq!(reply.status(), 204);
        assert_eq!(reply.field("content-length"), None);
        assert_eq!(
            roundtrip(&client, get("/nowhere")).await.unwrap().status(),
            404
        );

        // Many at once on one connection, with a large response among them.
        let client = Rc::new(client);
        let mut tasks = Vec::new();
        for i in 0..40 {
            let client = client.clone();
            tasks.push(giong::spawn(async move {
                if i % 8 == 0 {
                    let reply = roundtrip(&client, get("/big")).await.unwrap();
                    assert_eq!(reply.body, pattern(1 << 20));
                } else {
                    let reply = roundtrip(&client, get("/")).await.unwrap();
                    assert_eq!(reply.body, b"hello over HTTP/3");
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    });
}

#[test]
fn bodies_are_received_whole_or_as_a_stream() {
    run(|| async {
        let client = connect().await;
        // Buffered, in several DATA frames, with trailers after them.
        let body = pattern(200_000);
        let mut request = post("/echo", &[("content-length", "200000")]);
        request.extend(data(&body[..1]));
        request.extend(data(&[]));
        request.extend(data(&body[1..70_000]));
        request.extend(data(&body[70_000..]));
        request.extend(headers(&[("x-checksum", "abc")]));
        let reply = roundtrip(&client, request).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.body, body);

        // Without a length.
        let mut request = post("/echo", &[]);
        request.extend(data(b"no length"));
        let reply = roundtrip(&client, request).await.unwrap();
        assert_eq!(reply.body, b"no length");

        // Streamed to the handler, which is called before the body is in,
        // and asked to go on with `100 Continue` when it reads.
        let body = pattern(500_000);
        let sum: u64 = body.iter().map(|&b| u64::from(b)).sum();
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&post("/upload", &[("expect", "100-continue")]))
            .await
            .unwrap();
        for piece in body.chunks(50_000) {
            send.write_all(&data(piece)).await.unwrap();
        }
        send.finish().unwrap();
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!(reply.statuses, [100, 200]);
        assert_eq!(reply.body, format!("500000 {sum}").into_bytes());

        // Past the limit the handler gave: it is told, and answers.
        let mut request = post("/upload", &[]);
        request.extend(data(&pattern((1 << 20) + 1)));
        let reply = roundtrip(&client, request).await.unwrap();
        assert_eq!(reply.status(), 400);
        assert_eq!(reply.body, b"Some(\"GIONG-E1111\")");
        // Announced as longer than the limit: refused before the handler.
        let request = post("/upload", &[("content-length", "1048577")]);
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&request).await.unwrap();
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!(reply.status(), 413);
        drop(send);
    });
}

#[test]
fn trailers_travel_both_ways_after_streamed_bodies() {
    run(|| async {
        let client = connect().await;
        let mut request = post("/trailers", &[]);
        request.extend(data(b"one"));
        request.extend(data(&[b'z'; 70_000]));
        request.extend(headers(&[("x-checksum", "abc"), ("x-other", "1")]));
        let reply = roundtrip(&client, request).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.body, b"70003 bytes");
        // The last HEADERS frame: the trailers.
        assert_eq!(reply.field("x-size"), Some("70003"));
        assert_eq!(reply.field("x-echo-x-checksum"), Some("abc"));
        assert_eq!(reply.field("x-echo-x-other"), Some("1"));
        assert_eq!(reply.fields.len(), 3);

        // Without trailers: the response has its own only.
        let mut request = post("/trailers", &[]);
        request.extend(data(b"hello"));
        let reply = roundtrip(&client, request).await.unwrap();
        assert_eq!(reply.body, b"5 bytes");
        assert_eq!(reply.fields, [("x-size".to_owned(), "5".to_owned())]);
    });
}

#[test]
fn responses_are_streamed_and_read_from_files() {
    run(|| async {
        let client = connect().await;
        let reply = roundtrip(&client, get("/events")).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.field("content-length"), None);
        let mut want = b"one two three".to_vec();
        want.extend(pattern(100_000));
        assert_eq!(reply.body, want);

        let reply = roundtrip(&client, get("/file")).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.field("content-length"), Some("300000"));
        assert_eq!(reply.body, pattern(300_000));
    });
}

#[test]
fn the_limits_of_the_server_apply() {
    run(|| async {
        let server = Server::new().max_head_size(2048).max_body_size(10_000);
        let client = connect_to(server).await;
        // A field list over the limit.
        let long = "v".repeat(3000);
        let mut fields = vec![
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "localhost"),
            (":path", "/"),
        ];
        fields.push(("x-long", &long));
        let reply = roundtrip(&client, headers(&fields)).await.unwrap();
        assert_eq!(reply.status(), 431);
        // A body announced, or found, to be over the limit.
        let mut request = post("/echo", &[("content-length", "10001")]);
        request.extend(data(&pattern(10_001)));
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&request).await.unwrap();
        assert_eq!(
            parse(&recv.read_to_end(1 << 20).await.unwrap()).status(),
            413
        );
        drop(send);
        let mut request = post("/echo", &[]);
        request.extend(data(&pattern(10_001)));
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&request).await.unwrap();
        assert_eq!(
            parse(&recv.read_to_end(1 << 20).await.unwrap()).status(),
            413
        );
        drop(send);
        // At the limit it passes.
        let mut request = post("/echo", &[]);
        request.extend(data(&pattern(10_000)));
        let reply = roundtrip(&client, request).await.unwrap();
        assert_eq!(reply.body, pattern(10_000));
    });
}

#[test]
fn responses_the_client_does_not_take_are_held_within_the_budget() {
    run(|| async {
        // A client that takes 64 KiB at most before it reads, and asks for
        // 40 answers of 1 MiB on one connection. Each handler holds its
        // answer until QUIC takes it; QUIC itself takes up to its send
        // window (8 MiB). The connection's budget for answers not taken
        // is 1 MiB here: about ten handlers may run before the client
        // reads, not forty, as each would without the budget.
        let client = connect_with(
            Server::new(),
            TransportConfig::default().windows(64 * 1024, 64 * 1024),
        )
        .await;
        let mut streams = Vec::new();
        for _ in 0..40 {
            let (mut send, recv) = client.conn.open_bi().await.unwrap();
            send.write_all(&get("/counted")).await.unwrap();
            send.finish().unwrap();
            streams.push((send, recv));
        }
        giong::time::sleep(std::time::Duration::from_millis(500)).await;
        let started = COUNTED.load(Ordering::Relaxed);
        assert!(
            (1..=12).contains(&started),
            "{started} handlers ran while the client took nothing"
        );
        // Once the client reads (every stream at once: data for the streams
        // not read would fill the 64 KiB window), every waiting handler
        // runs in turn.
        let reads: Vec<_> = streams
            .into_iter()
            .map(|(send, mut recv)| {
                giong::spawn(async move {
                    let _send = send;
                    parse(&recv.read_to_end(2 << 20).await.unwrap())
                })
            })
            .collect();
        for read in reads {
            let reply = read.await.unwrap();
            assert_eq!(reply.status(), 200);
            assert_eq!(reply.body.len(), 1 << 20);
        }
        assert_eq!(COUNTED.load(Ordering::Relaxed), 40);
        // Each time the bytes fell below the budget, one waiting handler
        // was woken, not every one (#282): about 75 woken to wait again
        // here, where waking all of them each time made 703.
        let in_vain = super::server::WOKEN_IN_VAIN.with(|n| n.get());
        assert!(in_vain < 200, "{in_vain} handlers woken to wait again");
    });
}

#[test]
fn waiting_handlers_given_up_on_pass_their_turn_on() {
    run(|| async {
        // As above, with 40 answers of 1 MiB waiting on a 1 MiB budget, then
        // the client stops every other stream before it reads: with one
        // waiting handler woken at a time (#282), the handlers of the
        // streams it reads must each still get their turn.
        let client = connect_with(
            Server::new(),
            TransportConfig::default().windows(64 * 1024, 64 * 1024),
        )
        .await;
        let mut streams = Vec::new();
        for _ in 0..40 {
            let (mut send, recv) = client.conn.open_bi().await.unwrap();
            send.write_all(&get("/big")).await.unwrap();
            send.finish().unwrap();
            streams.push((send, recv));
        }
        giong::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut kept = Vec::new();
        for (i, (send, mut recv)) in streams.into_iter().enumerate() {
            if i % 2 == 1 {
                recv.stop(0x10c);
            } else {
                kept.push((send, recv));
            }
        }
        let reads: Vec<_> = kept
            .into_iter()
            .map(|(send, mut recv)| {
                giong::spawn(async move {
                    let _send = send;
                    parse(&recv.read_to_end(2 << 20).await.unwrap())
                })
            })
            .collect();
        let total = reads.len();
        let answered = std::rc::Rc::new(std::cell::Cell::new(0));
        let all = {
            let answered = answered.clone();
            async move {
                for read in reads {
                    let reply = read.await.unwrap();
                    assert_eq!(reply.status(), 200);
                    assert_eq!(reply.body, pattern(1 << 20));
                    answered.set(answered.get() + 1);
                }
            }
        };
        // A hang shows as a failure, not a stuck job. About 2 s here, but
        // ThreadSanitizer, with the rest of the suite running beside it,
        // ran past 20 s (#650): 20 MiB through QUIC's encryption is slow
        // under it.
        // How many came tells a stall (stuck at some count) from slowness.
        if giong::time::timeout(Duration::from_secs(120), all)
            .await
            .is_err()
        {
            panic!(
                "{} of {total} handlers left waiting answered in 120 s",
                answered.get()
            );
        }
    });
}

#[test]
fn a_bad_request_loses_its_stream_and_the_connection_goes_on() {
    run(|| async {
        let client = connect().await;
        // Malformed requests (RFC 9114, section 4.1.2): H3_MESSAGE_ERROR,
        // 0x10e = 270.
        let malformed: Vec<Vec<u8>> = vec![
            // No :path.
            headers(&[
                (":method", "GET"),
                (":scheme", "https"),
                (":authority", "x"),
            ]),
            // A connection-specific field.
            {
                let mut fields = get("/");
                fields.clear();
                fields.extend(headers(&[
                    (":method", "GET"),
                    (":scheme", "https"),
                    (":authority", "localhost"),
                    (":path", "/"),
                    ("connection", "close"),
                ]));
                fields
            },
            // Neither :authority nor host (section 4.3.1).
            headers(&[(":method", "GET"), (":scheme", "https"), (":path", "/")]),
            // A pseudo-header field after a regular one.
            headers(&[
                (":method", "GET"),
                (":scheme", "https"),
                ("accept", "*/*"),
                (":path", "/"),
            ]),
            // A body longer than its content-length.
            {
                let mut request = post("/echo", &[("content-length", "3")]);
                request.extend(data(b"four"));
                request
            },
            // And shorter.
            {
                let mut request = post("/echo", &[("content-length", "5")]);
                request.extend(data(b"four"));
                request
            },
            // Trailers with a pseudo-header field.
            {
                let mut request = post("/echo", &[]);
                request.extend(data(b"body"));
                request.extend(headers(&[(":status", "200")]));
                request
            },
        ];
        for (i, request) in malformed.into_iter().enumerate() {
            let error = roundtrip(&client, request).await.expect_err("a reset");
            assert_eq!(
                giong::error::code(&error),
                Some(giong::error::Code::QuicStreamReset),
                "request {i}: {error}"
            );
            assert!(text(&error).contains("code 270"), "request {i}: {error}");
        }
        // A stream that ends before its request does: H3_REQUEST_INCOMPLETE.
        let error = roundtrip(&client, Vec::new()).await.expect_err("a reset");
        assert!(text(&error).contains("code 269"), "{error}");
        // A request the client gives up: its response does not end as if
        // it were whole. H3_REQUEST_CANCELLED, 0x10c = 268.
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&post("/echo", &[])).await.unwrap();
        send.reset(0x10c);
        let error = recv.read_to_end(1 << 20).await.expect_err("a reset");
        assert!(text(&error).contains("code 268"), "{error}");
        // A handler that panics: 500, and nothing else is lost.
        assert_eq!(
            roundtrip(&client, get("/panic")).await.unwrap().status(),
            500
        );
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
    });
}

#[test]
fn a_request_dropped_mid_frame_is_cancelled_and_the_connection_lives_on() {
    run(|| async {
        let client = connect().await;
        // An upload whose sending half is dropped inside a DATA frame, as
        // when its future is cancelled: the stream is reset, not ended
        // with a FIN the server would read as a frame cut short (a
        // connection error).
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        let mut request = post("/echo", &[("content-length", "100000")]);
        let mut frame = Vec::new();
        Header::write(&mut frame, kind::DATA, 100_000);
        request.extend(frame);
        request.extend(pattern(5000));
        send.write_all(&request).await.unwrap();
        drop(send);
        assert!(recv.read_to_end(1 << 20).await.is_err());
        // Other requests on the connection go on.
        for _ in 0..3 {
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
    });
}

#[test]
fn a_header_section_announced_too_large_gets_its_431_at_once() {
    run(|| async {
        let client = connect().await;
        // A HEADERS frame that says it is a gigabyte, with little of it
        // sent: the answer does not wait for the rest.
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        let mut out = Vec::new();
        Header::write(&mut out, kind::HEADERS, 1 << 30);
        out.extend_from_slice(&[0; 100]);
        send.write_all(&out).await.unwrap();
        let reply =
            giong::time::timeout(std::time::Duration::from_secs(3), recv.read_to_end(1 << 20))
                .await
                .expect("the 431 waited for the rest of the frame")
                .unwrap();
        assert_eq!(parse(&reply).status(), 431);
        drop(send);
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
    });
}

/// `n` frames of a reserved (grease) type, which the server ignores.
fn unknown_frames(n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..n {
        Header::write(&mut out, 0x21, 1);
        out.push(0);
    }
    out
}

#[test]
fn unknown_control_frames_are_bounded_per_second_not_for_the_connection_s_life() {
    run(|| async {
        // A long session that sends extension frames now and then keeps
        // its connection, past any count over its whole life.
        let mut client = connect().await;
        for _ in 0..3 {
            client
                .control
                .write_all(&unknown_frames(3000))
                .await
                .unwrap();
            giong::time::sleep(std::time::Duration::from_millis(1100)).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
        // A flood within a second ends it: H3_EXCESSIVE_LOAD, 0x107 = 263.
        let mut client = connect().await;
        client
            .control
            .write_all(&unknown_frames(5000))
            .await
            .unwrap();
        let why = closed_with(&client).await;
        assert!(why.contains("263"), "{why}");
    });
}

/// What a client sees of a connection the server closed with an error.
async fn closed_with(client: &Client) -> String {
    let start = Instant::now();
    // The next thing done on the connection reports its end.
    loop {
        assert!(start.elapsed() < Duration::from_secs(60), "still open");
        match roundtrip(client, get("/")).await {
            Ok(_) => giong::time::sleep(std::time::Duration::from_millis(5)).await,
            Err(e) => return text(&e),
        }
    }
}

/// How the connection ended after a shutdown: requests the server refuses
/// while it waits for the client to have its last responses (code 267,
/// `H3_REQUEST_REJECTED`) are skipped.
async fn closed_after_shutdown(client: &Client) -> String {
    loop {
        let end = closed_with(client).await;
        if !end.contains("code 267") {
            return end;
        }
        giong::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[test]
fn breaking_the_protocol_closes_the_connection_with_its_code() {
    run(|| async {
        // DATA before HEADERS: H3_FRAME_UNEXPECTED (0x105).
        let client = connect().await;
        let _ = roundtrip(&client, data(b"early")).await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x105") || seen.contains("261"), "{seen}");

        // A frame of HTTP/2 that HTTP/3 does not have (PING, 0x06).
        let client = connect().await;
        let mut request = Vec::new();
        Header::write(&mut request, 0x06, 8);
        request.extend_from_slice(&[0; 8]);
        let _ = roundtrip(&client, request).await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x105") || seen.contains("261"), "{seen}");

        // A stream that ends inside a frame: H3_FRAME_ERROR (0x106).
        let client = connect().await;
        let mut request = get("/");
        request.truncate(request.len() - 3);
        let _ = roundtrip(&client, request).await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x106") || seen.contains("262"), "{seen}");

        // A field section that does not decode:
        // QPACK_DECOMPRESSION_FAILED (0x200).
        let client = connect().await;
        let mut request = Vec::new();
        Header::write(&mut request, kind::HEADERS, 3);
        // Required Insert Count 1: a dynamic table that does not exist.
        request.extend_from_slice(&[0x02, 0x00, 0x80]);
        let _ = roundtrip(&client, request).await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x200") || seen.contains("512"), "{seen}");

        // A second control stream: H3_STREAM_CREATION_ERROR (0x103).
        let client = connect().await;
        let mut second = client.conn.open_uni().await.unwrap();
        let mut out = vec![0x00];
        Settings::write_frame(&mut out, 1 << 20, 0);
        second.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x103") || seen.contains("259"), "{seen}");

        // A control stream that does not start with SETTINGS:
        // H3_MISSING_SETTINGS (0x10a).
        let (conn, endpoint) = connect_bare(Server::new()).await;
        let mut control = conn.open_uni().await.unwrap();
        let mut out = vec![0x00];
        super::frame::write_goaway(&mut out, 0);
        control.write_all(&out).await.unwrap();
        let client = Client {
            conn,
            control,
            _endpoint: endpoint,
        };
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x10a") || seen.contains("266"), "{seen}");

        // The control stream closed: H3_CLOSED_CRITICAL_STREAM (0x104).
        let mut client = connect().await;
        client.control.finish().unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x104") || seen.contains("260"), "{seen}");

        // SETTINGS twice: H3_FRAME_UNEXPECTED.
        let mut client = connect().await;
        let mut out = Vec::new();
        Settings::write_frame(&mut out, 1 << 20, 0);
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x105") || seen.contains("261"), "{seen}");

        // A setting sent twice, one nobody defined: H3_SETTINGS_ERROR
        // (0x109).
        let (conn, endpoint) = connect_bare(Server::new()).await;
        let mut control = conn.open_uni().await.unwrap();
        let mut out = vec![0x00];
        Header::write(&mut out, kind::SETTINGS, 6);
        out.extend_from_slice(&[0x40, 0x40, 0x00, 0x40, 0x40, 0x00]);
        control.write_all(&out).await.unwrap();
        let client = Client {
            conn,
            control,
            _endpoint: endpoint,
        };
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x109") || seen.contains("265"), "{seen}");

        // GOAWAY going up: H3_ID_ERROR (0x108).
        let mut client = connect().await;
        let mut out = Vec::new();
        super::frame::write_goaway(&mut out, 0);
        super::frame::write_goaway(&mut out, 4);
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x108") || seen.contains("264"), "{seen}");

        // A GOAWAY that says it is a gibibyte long, and none of it sent:
        // H3_EXCESSIVE_LOAD (0x107), without waiting for the payload.
        let mut client = connect().await;
        let out = [0x07, 0xc0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00];
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x107") || seen.contains("263"), "{seen}");

        // SETTINGS as long, before any other: the same.
        let (conn, endpoint) = connect_bare(Server::new()).await;
        let mut control = conn.open_uni().await.unwrap();
        let out = [0x00, 0x04, 0xc0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00];
        control.write_all(&out).await.unwrap();
        let client = Client {
            conn,
            control,
            _endpoint: endpoint,
        };
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x107") || seen.contains("263"), "{seen}");

        // One that is only too long for its integer: H3_FRAME_ERROR.
        let mut client = connect().await;
        let mut out = Vec::new();
        Header::write(&mut out, kind::GOAWAY, 9);
        out.extend_from_slice(&[0; 9]);
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x106") || seen.contains("262"), "{seen}");

        // A push stream from a client: H3_STREAM_CREATION_ERROR.
        let client = connect().await;
        let mut push = client.conn.open_uni().await.unwrap();
        push.write_all(&[0x01, 0x00]).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x103") || seen.contains("259"), "{seen}");
    });
}

#[test]
fn a_control_stream_cut_inside_a_frame_is_told_from_one_that_closed() {
    run(|| async {
        let mut goaway = Vec::new();
        super::frame::write_goaway(&mut goaway, 1 << 20);
        let mut unknown = Vec::new();
        Header::write(&mut unknown, 0x21, 9);
        // Inside a frame's header, a payload that is read and one that is
        // skipped: H3_FRAME_ERROR (0x106 = 262).
        for cut in [&goaway[..1], &goaway[..3], &unknown[..], b"\x21\x09ab"] {
            let mut client = connect().await;
            client.control.write_all(cut).await.unwrap();
            client.control.finish().unwrap();
            let seen = closed_with(&client).await;
            assert!(seen.contains("262"), "{cut:?}: {seen}");
        }
        // Reset there, it is the loss of a critical stream (0x104 = 260).
        let mut client = connect().await;
        client.control.write_all(&goaway[..3]).await.unwrap();
        // Once the server has read that far: a reset may overtake the bytes.
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        client.control.reset(0);
        let seen = closed_with(&client).await;
        assert!(seen.contains("260"), "{seen}");
    });
}

#[test]
fn a_control_stream_is_read_however_it_is_cut() {
    run(|| async {
        let mut client = connect().await;
        let mut frames = Vec::new();
        super::frame::write_goaway(&mut frames, 1 << 20);
        // Unknown frames, one of them empty, and MAX_PUSH_ID 5.
        frames.extend_from_slice(b"\x21\x03abc\x21\x00\x0d\x01\x05");
        for byte in frames {
            client.control.write_all(&[byte]).await.unwrap();
            // The server has it before the next one is sent.
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
        // Each was taken for what it is: MAX_PUSH_ID may not go down
        // (H3_ID_ERROR, 0x108 = 264).
        client.control.write_all(b"\x0d\x01\x04").await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("264"), "{seen}");
    });
}

/// A PRIORITY_UPDATE frame (RFC 9218, section 7.1) for element `id`.
fn priority_update(kind: u64, id: u64, value: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    write_varint(&mut payload, id);
    payload.extend_from_slice(value.as_bytes());
    let mut out = Vec::new();
    Header::write(&mut out, kind, payload.len() as u64);
    out.extend_from_slice(&payload);
    out
}

#[test]
fn priority_updates_follow_rfc_9218() {
    run(|| async {
        // For requests, those to come and those answered, with values
        // valid or not, and for a push that was allowed: accepted. The
        // requests are answered.
        let mut client = connect().await;
        let mut out = Vec::new();
        let mut max_push = Vec::new();
        write_varint(&mut max_push, 3);
        Header::write(&mut out, kind::MAX_PUSH_ID, max_push.len() as u64);
        out.extend_from_slice(&max_push);
        for (id, value) in [(0, "u=0"), (4, "u=7, i"), (8, "nonsense"), (400, "u=1")] {
            out.extend(priority_update(kind::PRIORITY_UPDATE_REQUEST, id, value));
        }
        out.extend(priority_update(kind::PRIORITY_UPDATE_PUSH, 2, "u=1"));
        // Too long to be read: skipped as a frame not understood would be.
        out.extend(priority_update(
            kind::PRIORITY_UPDATE_REQUEST,
            12,
            &"u=1,".repeat(100),
        ));
        client.control.write_all(&out).await.unwrap();
        for _ in 0..4 {
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
        client
            .control
            .write_all(&priority_update(kind::PRIORITY_UPDATE_REQUEST, 0, "u=2"))
            .await
            .unwrap();
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);

        // For a stream that is not a request stream: H3_ID_ERROR (0x108).
        let mut client = connect().await;
        let out = priority_update(kind::PRIORITY_UPDATE_REQUEST, 2, "u=1");
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x108") || seen.contains("264"), "{seen}");

        // For a push the client did not allow: H3_ID_ERROR.
        let mut client = connect().await;
        let out = priority_update(kind::PRIORITY_UPDATE_PUSH, 0, "u=1");
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x108") || seen.contains("264"), "{seen}");

        // Without an ID: H3_FRAME_ERROR (0x106).
        let mut client = connect().await;
        let mut out = Vec::new();
        Header::write(&mut out, kind::PRIORITY_UPDATE_REQUEST, 0);
        client.control.write_all(&out).await.unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x106") || seen.contains("262"), "{seen}");

        // On a request stream: H3_FRAME_UNEXPECTED (0x105).
        let client = connect().await;
        let mut request = priority_update(kind::PRIORITY_UPDATE_REQUEST, 0, "u=1");
        request.extend(get("/"));
        let _ = roundtrip(&client, request).await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x105") || seen.contains("261"), "{seen}");
    });
}

#[test]
fn what_a_client_may_do_on_its_other_streams_is_accepted() {
    run(|| async {
        let mut client = connect().await;
        // Unknown frames on the control stream, MAX_PUSH_ID going up, and
        // a CANCEL_PUSH for a push that was allowed.
        let mut out = Vec::new();
        Header::write(&mut out, 0x21, 3);
        out.extend_from_slice(b"abc");
        for (kind, id) in [
            (kind::MAX_PUSH_ID, 3),
            (kind::MAX_PUSH_ID, 7),
            (kind::CANCEL_PUSH, 5),
            // GOAWAY more than once, as long as it does not go up.
            (kind::GOAWAY, 4),
            (kind::GOAWAY, 4),
            (kind::GOAWAY, 0),
        ] {
            let mut payload = Vec::new();
            write_varint(&mut payload, id);
            Header::write(&mut out, kind, payload.len() as u64);
            out.extend_from_slice(&payload);
        }
        client.control.write_all(&out).await.unwrap();
        // The QPACK streams, saying what remains legal without a table.
        let mut encoder = client.conn.open_uni().await.unwrap();
        encoder.write_all(&[0x02, 0x20]).await.unwrap();
        let mut decoder = client.conn.open_uni().await.unwrap();
        decoder.write_all(&[0x03, 0x44]).await.unwrap();
        // A stream of a type nobody knows: not an error.
        let mut unknown = client.conn.open_uni().await.unwrap();
        unknown.write_all(&[0x21, 1, 2, 3]).await.unwrap();
        // It is not read on: more on it is not taken for another type.
        assert_eq!(
            unknown.stopped().await.unwrap(),
            super::frame::Code::StreamCreationError as u64
        );
        for _ in 0..5 {
            giong::time::sleep(std::time::Duration::from_millis(10)).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
    });
}

/// A connection counts against `max_connections` until it ends, not only
/// until it is served.
#[test]
fn a_connection_keeps_its_place_for_as_long_as_it_is_open() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        let endpoint = Endpoint::server(
            "127.0.0.1:0".parse().unwrap(),
            ServerConfig::new(server_tls).unwrap(),
        )
        .unwrap();
        let addr = endpoint.local_addr().unwrap();
        let server = Server::new().max_connections(1);
        drop(giong::spawn(
            async move { server.serve_h3(endpoint, App).await },
        ));
        let cfg = ClientConfig::new(client_tls).unwrap();
        let first = dial(addr, &cfg).await;
        assert_eq!(roundtrip(&first, get("/")).await.unwrap().status(), 200);
        let second = dial(addr, &cfg).await;
        let mut waiting = std::pin::pin!(roundtrip(&second, get("/")));
        let early = giong::time::timeout(Duration::from_millis(100), waiting.as_mut()).await;
        assert!(early.is_err(), "the only place was taken");
        assert_eq!(roundtrip(&first, get("/")).await.unwrap().status(), 200);
        first.conn.close(0x100, b"");
        assert_eq!(waiting.await.unwrap().status(), 200);
    });
}

/// The server's control stream, read as far as the GOAWAY frames asked
/// for.
struct ControlStream {
    stream: giong_quic::RecvStream,
    bytes: Vec<u8>,
    /// Where the next frame starts in `bytes`, past the stream type.
    at: usize,
}

impl ControlStream {
    async fn accept(conn: &Connection) -> Self {
        Self {
            stream: conn.accept_uni().await.unwrap(),
            bytes: Vec::new(),
            at: 1,
        }
    }

    /// The stream ID the next GOAWAY announces.
    async fn goaway(&mut self) -> u64 {
        self.next_goaway().await.unwrap()
    }

    /// [`goaway`](Self::goaway), or how the connection ended before it.
    async fn next_goaway(&mut self) -> io::Result<u64> {
        loop {
            while let Some(rest) = self.bytes.get(self.at..) {
                let Some((kind, a)) = read_varint(rest) else {
                    break;
                };
                let Some((len, b)) = read_varint(&rest[a..]) else {
                    break;
                };
                let Some(payload) = rest.get(a + b..a + b + len as usize) else {
                    break;
                };
                self.at += a + b + len as usize;
                if kind == kind::GOAWAY {
                    assert_eq!(self.bytes[0], 0x00, "the control stream");
                    return Ok(read_varint(payload).expect("a stream ID").0);
                }
            }
            let piece = self.stream.read().await?.expect("a GOAWAY");
            self.bytes.extend_from_slice(&piece);
        }
    }
}

#[test]
fn shutdown_finishes_accepted_requests_and_rejects_later_ones() {
    run(|| async {
        // In one step: GOAWAY at once.
        let client = connect_to(Server::new().shutdown_linger(Duration::ZERO)).await;
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        // A request in progress when the shutdown is asked for.
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&get("/sleep")).await.unwrap();
        send.finish().unwrap();
        giong::time::sleep(Duration::from_millis(50)).await;
        giong::handle().shutdown();

        // GOAWAY names the first stream that will not be handled (RFC
        // 9114, section 5.2): streams 0 and 4 were accepted.
        let mut control = ControlStream::accept(&client.conn).await;
        assert_eq!(control.goaway().await, 8);
        // A request after it is rejected so that it can be retried on
        // another connection: H3_REQUEST_REJECTED, 0x10b = 267.
        let error = roundtrip(&client, get("/")).await.expect_err("a reset");
        assert!(text(&error).contains("code 267"), "{error}");
        // The one in progress is finished ...
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!((reply.status(), &reply.body[..]), (200, &b"slept"[..]));
        // ... and then the connection is closed without an error:
        // H3_NO_ERROR, 0x100 = 256.
        let end = closed_after_shutdown(&client).await;
        assert!(end.contains("closed by peer: 256"), "{end}");
    });
}

/// The GOAWAY is what tells a client which of its requests it may send again
/// elsewhere: closing the connection at once would drop it unsent.
#[test]
fn an_idle_connection_hears_which_requests_were_refused_before_it_is_closed() {
    for linger in [Duration::ZERO, Duration::from_millis(20)] {
        run(|| async move {
            let client = connect_to(Server::new().shutdown_linger(linger)).await;
            let mut control = ControlStream::accept(&client.conn).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            giong::handle().shutdown();
            if !linger.is_zero() {
                assert_eq!(control.goaway().await, (1 << 62) - 4);
            }
            assert_eq!(control.goaway().await, 4);
            let end = closed_after_shutdown(&client).await;
            assert!(end.contains("closed by peer: 256"), "{end}");
        });
    }
}

/// What arrives after that GOAWAY is refused as long as the connection is
/// open, with a request in progress and without one, and a client that does
/// not stop asking keeps it open no longer than one that does: each refusal is
/// one more thing it has to acknowledge, and waiting for all of them took as
/// long as a write may take.
#[test]
fn requests_after_the_last_goaway_are_refused_and_do_not_hold_the_shutdown() {
    for in_progress in [true, false] {
        run(move || async move {
            let server = Server::new()
                .shutdown_linger(Duration::ZERO)
                .write_timeout(Duration::from_secs(600));
            // The connection stays open for some 550 ms. Refusals are on their
            // way all that time, as the client asks without waiting for them.
            let path = |server| by_way_of(server, Duration::from_millis(25), Arc::default());
            let client = connect_over(server, TransportConfig::default(), path).await;
            let client = Rc::new(begin(client).await);
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            let mut answer = None;
            if in_progress {
                let (mut send, recv) = client.conn.open_bi().await.unwrap();
                send.write_all(&get("/sleep")).await.unwrap();
                send.finish().unwrap();
                // The server has it before the shutdown.
                send.acknowledged().await.unwrap();
                answer = Some(recv);
            }
            giong::handle().shutdown();
            let (refused, end) = (Rc::new(Cell::new(0)), Rc::new(RefCell::new(None)));
            let began = Instant::now();
            while end.borrow().is_none() {
                assert!(began.elapsed().as_secs() < 60, "refusals hold the shutdown");
                let (client, refused, end) = (client.clone(), refused.clone(), end.clone());
                drop(giong::spawn(async move {
                    match roundtrip(&client, get("/")).await {
                        Err(e) if text(&e).contains("code 267") => refused.set(refused.get() + 1),
                        Err(e) => *end.borrow_mut() = Some(text(&e)),
                        // It was on its way before the shutdown.
                        Ok(answer) => assert_eq!(answer.status(), 200),
                    }
                }));
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            let end = end.take().unwrap();
            assert!(end.contains("closed by peer: 256"), "{end}");
            if let Some(mut recv) = answer {
                let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
                assert_eq!((reply.status(), &reply.body[..]), (200, &b"slept"[..]));
            }
            assert!(refused.get() > 0);
        });
    }
}

/// A GOAWAY that is lost arrives before the connection is closed also where
/// the round-trip time still varies as much as it can: after a handshake that
/// took far longer than the path does (RFC 9002, sections 5.3 and 6.2.1).
#[test]
fn a_connection_stays_open_for_as_long_as_a_lost_goaway_takes() {
    let ms = |ms: f64| Duration::from_secs_f64(ms / 1_000.0);
    for (path, handshake) in [
        (0.05, 1.0),
        (0.1, 20.0),
        (1.0, 1.0),
        (1.0, 200.0),
        (20.0, 60.0),
    ] {
        let (mut rtt, mut varies): (f64, f64) = (handshake, handshake / 2.0);
        for _ in 0..200 {
            let probe = rtt + f64::max(4.0 * varies, 1.0) + 25.0;
            let heard = probe + 1.5 * rtt;
            assert!(
                ms(heard) <= super::server::hears_within(ms(rtt)),
                "{path} {handshake} {rtt} {varies}"
            );
            varies = 0.75 * varies + 0.25 * (rtt - path).abs();
            rtt = 0.875 * rtt + 0.125 * path;
        }
    }
    assert_eq!(
        super::server::hears_within(Duration::from_secs(5)),
        Duration::from_secs(1)
    );
}

/// The same when the datagram with the GOAWAY is lost: the server is still
/// there to send it again. A machine that stands still for longer than the
/// server waits hides that, so the best of twenty tries counts.
#[test]
fn a_goaway_that_is_lost_is_sent_again_before_the_connection_is_closed() {
    let heard = Arc::new(AtomicUsize::new(0));
    for _ in 0..20 {
        let tells = heard.clone();
        run(move || async move {
            let lose = Arc::new(AtomicUsize::new(0));
            let path = |server| by_way_of(server, Duration::ZERO, lose.clone());
            let server = Server::new().shutdown_linger(Duration::ZERO);
            let client = connect_over(server, TransportConfig::default(), path).await;
            let client = begin(client).await;
            let mut from_server = ControlStream::accept(&client.conn).await;
            // Until the server has nothing else to say: its acknowledgements
            // wait 25 ms at most.
            giong::time::sleep(Duration::from_millis(100)).await;
            lose.store(1, Ordering::Relaxed);
            giong::handle().shutdown();
            // Only the idle timeout ends the connection if the close was lost.
            let next = giong::time::timeout(Duration::from_secs(1), from_server.next_goaway());
            if let Ok(Ok(id)) = next.await {
                assert_eq!(id, 0);
                assert_eq!(lose.load(Ordering::Relaxed), 0, "nothing was lost");
                tells.fetch_add(1, Ordering::Relaxed);
            }
        });
        if heard.load(Ordering::Relaxed) > 0 {
            return;
        }
    }
    panic!("the connection was closed twenty times before the GOAWAY was sent again");
}

#[test]
fn shutdown_in_two_steps_takes_the_requests_already_on_their_way() {
    run(|| async {
        // Longer than the machine pauses: the request below must come within
        // it.
        let linger = Duration::from_secs(2);
        let client = connect_to(Server::new().shutdown_linger(linger)).await;
        let mut control = ControlStream::accept(&client.conn).await;
        // A request in progress when the shutdown is asked for. It ends when
        // the client ends its body, and keeps the connection open until then.
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&post("/upload", &[])).await.unwrap();
        // Sent after it, and answered: the server has it.
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        let asked = Instant::now();
        giong::handle().shutdown();
        // The first GOAWAY refuses nothing: it names the last stream a
        // client can open.
        assert_eq!(control.goaway().await, (1 << 62) - 4);
        // A request sent before the client heard of it (here, just after)
        // is still taken and answered.
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        // Then the GOAWAY that names the first stream refused: streams 0,
        // 4 and 8 were accepted.
        assert_eq!(control.goaway().await, 12);
        assert!(asked.elapsed() >= linger, "{:?}", asked.elapsed());
        let error = roundtrip(&client, get("/")).await.expect_err("a reset");
        assert!(text(&error).contains("code 267"), "{error}");
        send.write_all(&data(&[1, 2, 3])).await.unwrap();
        send.finish().unwrap();
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!((reply.status(), &reply.body[..]), (200, &b"3 6"[..]));
        let end = closed_after_shutdown(&client).await;
        assert!(end.contains("closed by peer: 256"), "{end}");
    });
}

#[test]
fn a_shutdown_closes_the_connection_only_once_the_last_response_has_arrived() {
    run(|| async {
        // Closing a QUIC connection drops what is still unsent or
        // unacknowledged on its streams: half a megabyte written at once is
        // still mostly in the send buffer when the request ends.
        let client = connect_to(Server::new().shutdown_linger(Duration::ZERO)).await;
        let mut control = ControlStream::accept(&client.conn).await;
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&get("/sleep-big")).await.unwrap();
        send.finish().unwrap();
        giong::time::sleep(Duration::from_millis(50)).await;
        giong::handle().shutdown();
        assert_eq!(control.goaway().await, 4);
        // The response is read only once the server has closed the
        // connection; requests sent until then are refused.
        let end = closed_after_shutdown(&client).await;
        assert!(end.contains("closed by peer: 256"), "{end}");
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.body, pattern(512 << 10));
    });
}

/// Plays `input` on a new connection to the server at `addr` and checks
/// every response that arrives whole. Returns how many did.
async fn play(
    endpoint: &Endpoint,
    addr: SocketAddr,
    cfg: &ClientConfig,
    input: &crate::invariants::H3Input,
) -> usize {
    let conn = endpoint.connect(addr, "localhost", cfg).await.unwrap();
    // Streams stay open until the responses are read: an error on any of
    // them only shows in what the server does next.
    let mut open = Vec::new();
    for bytes in input.control.iter().chain(&input.uni) {
        let Ok(mut stream) = conn.open_uni().await else {
            break;
        };
        let _ = stream.write_all(bytes).await;
        open.push(stream);
    }
    let mut responses = Vec::new();
    for request in &input.requests {
        let Ok((mut send, recv)) = conn.open_bi().await else {
            break;
        };
        let _ = send.write_all(&request.bytes).await;
        if request.finish {
            let _ = send.finish();
        } else {
            send.reset(0x10c);
        }
        responses.push(recv);
    }
    let mut whole = 0;
    for mut recv in responses {
        if let Ok(output) = recv.read_to_end(1 << 20).await {
            crate::invariants::check_h3_response(&output);
            whole += 1;
        }
    }
    conn.close(0x100, b"");
    whole
}

#[test]
fn connections_answer_with_well_formed_responses_whatever_the_client_sends() {
    use crate::invariants::h3_connection::{server, Fuzzed};
    use crate::invariants::h3_input;

    const ROUNDS: usize = 400;
    let mut state: u64 = std::env::var("GIONG_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xE703_7ED1_A0B4_28DB);
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    run(|| async move {
        let (server_tls, client_tls) = tls();
        let endpoint = Endpoint::server(
            "127.0.0.1:0".parse().unwrap(),
            ServerConfig::new(server_tls).unwrap(),
        )
        .unwrap();
        let addr: SocketAddr = endpoint.local_addr().unwrap();
        drop(giong::spawn(async move {
            server().serve_h3(endpoint, Fuzzed).await
        }));
        let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let cfg = ClientConfig::new(client_tls).unwrap();
        let mut whole = 0;
        for round in 0..ROUNDS {
            let len = 1 + next() as usize % 120;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let input = h3_input(&data);
            let played = giong::time::timeout(
                std::time::Duration::from_secs(10),
                play(&client, addr, &cfg, &input),
            )
            .await;
            whole += played.unwrap_or_else(|_| panic!("round {round} hangs: {data:?}"));
        }
        assert!(whole > ROUNDS / 4, "only {whole} responses");
    });
}

/// A server that takes 0-RTT data: requests that come in it are marked,
/// and those of methods that are not safe are answered 425 Too Early
/// without reaching the handler.
#[test]
fn requests_in_early_data_are_marked_and_unsafe_ones_wait() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        let endpoint = Endpoint::server(
            "127.0.0.1:0".parse().unwrap(),
            ServerConfig::new(server_tls).unwrap().early_data(true),
        )
        .unwrap();
        let addr: SocketAddr = endpoint.local_addr().unwrap();
        drop(giong::spawn(async move {
            Server::new().serve_h3(endpoint, App).await
        }));
        let quic = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let cfg = ClientConfig::new(client_tls).unwrap().early_data(true);
        // Opens a request stream and sends `request` on it; the response
        // is read later.
        async fn send(conn: &Connection, request: Vec<u8>) -> giong_quic::RecvStream {
            let (mut send, recv) = conn.open_bi().await.unwrap();
            send.write_all(&request).await.unwrap();
            send.finish().unwrap();
            recv
        }
        let mut control_frame = vec![0x00];
        Settings::write_frame(&mut control_frame, 1 << 20, 0);
        let mut post_hi = post("/echo", &[("content-length", "2")]);
        post_hi.extend_from_slice(&data(b"hi"));

        // The first connection is not early, and leaves a ticket.
        let first = quic.connect_early(addr, "localhost", &cfg).await.unwrap();
        let mut control = first.open_uni().await.unwrap();
        control.write_all(&control_frame).await.unwrap();
        let mut recv = send(&first, get("/early")).await;
        assert!(!recv.is_early());
        let reply = parse(&recv.read_to_end(1 << 16).await.unwrap());
        assert_eq!((reply.status(), &reply.body[..]), (200, &b"false"[..]));
        first.close(0x100, b"");
        drop((control, recv, first));

        // The second sends its requests before its handshake ends.
        let second = quic.connect_early(addr, "localhost", &cfg).await.unwrap();
        let mut control = second.open_uni().await.unwrap();
        control.write_all(&control_frame).await.unwrap();
        let mut early_get = send(&second, get("/early")).await;
        let mut early_post = send(&second, post_hi.clone()).await;
        assert!(early_get.is_early() && early_post.is_early());
        let reply = parse(&early_get.read_to_end(1 << 16).await.unwrap());
        assert_eq!((reply.status(), &reply.body[..]), (200, &b"true"[..]));
        let reply = parse(&early_post.read_to_end(1 << 16).await.unwrap());
        assert_eq!(reply.status(), 425);
        assert!(second.handshake().await.unwrap());

        // After the handshake, nothing is early: the POST goes through.
        let mut late = send(&second, get("/early")).await;
        assert!(!late.is_early());
        let reply = parse(&late.read_to_end(1 << 16).await.unwrap());
        assert_eq!(&reply.body[..], b"false");
        let mut late = send(&second, post_hi).await;
        let reply = parse(&late.read_to_end(1 << 16).await.unwrap());
        assert_eq!((reply.status(), &reply.body[..]), (200, &b"hi"[..]));
        drop(control);
    });
}

#[test]
fn a_body_waiting_for_100_continue_has_no_timeout_until_the_handler_asks() {
    use std::time::Duration;
    run(|| async {
        // The client waits for `100 Continue`, which goes out when the
        // handler asks for the body: the time before that is the handler's,
        // not the client's, for the request timeout and the minimum rate.
        let servers = [
            Server::new().request_timeout(Duration::from_millis(300)),
            Server::new().min_body_rate(1000, Duration::from_millis(200)),
        ];
        for server in servers {
            let client = connect_to(server).await;
            let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
            let head = post(
                "/upload-late",
                &[("expect", "100-continue"), ("content-length", "3")],
            );
            send.write_all(&head).await.unwrap();
            let mut got = Vec::new();
            while let Ok(Some(bytes)) = recv.read().await {
                got.extend_from_slice(&bytes);
                if !parse(&got).statuses.is_empty() {
                    break;
                }
            }
            assert_eq!(parse(&got).statuses, [100], "{:?}", parse(&got));
            send.write_all(&data(b"xyz")).await.unwrap();
            send.finish().unwrap();
            got.extend(recv.read_to_end(1 << 20).await.unwrap());
            let reply = parse(&got);
            assert_eq!(reply.statuses, [100, 200]);
            assert_eq!(reply.body, b"3 363");
        }
    });
}

#[test]
fn a_trickling_streamed_body_is_cut_once_it_falls_below_the_minimum_rate() {
    use std::future::Future;
    use std::time::{Duration, Instant};
    run(|| async {
        let server = Server::new().min_body_rate(1000, Duration::from_millis(200));
        let client = connect_to(server).await;

        // 200 bytes every 50 ms (4,000 bytes a second): answered. The first
        // piece goes right after the head, so that a stretched sleep has 350
        // ms to spare instead of the 150 ms the grace leaves (#532).
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&post("/upload", &[])).await.unwrap();
        for (i, piece) in pattern(2000).chunks(200).enumerate() {
            if i > 0 {
                giong::time::sleep(Duration::from_millis(50)).await;
            }
            send.write_all(&data(piece)).await.unwrap();
        }
        send.finish().unwrap();
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!(reply.status(), 200);

        // One byte every 100 ms (10 bytes a second): the stream is reset
        // soon after the grace, not after the request timeout (30 s).
        let started = Instant::now();
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&post("/upload", &[])).await.unwrap();
        let trickle = async {
            for _ in 0..100 {
                giong::time::sleep(Duration::from_millis(100)).await;
                if send.write_all(&data(b"x")).await.is_err() {
                    break;
                }
            }
        };
        let read = recv.read_to_end(1 << 20);
        let (mut trickle, mut read) = (std::pin::pin!(trickle), std::pin::pin!(read));
        let outcome = std::future::poll_fn(|cx| {
            let _ = trickle.as_mut().poll(cx);
            read.as_mut().poll(cx)
        })
        .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // Only that stream: the connection goes on.
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
    });
}

/// The server's unidirectional stream of type `kind`, and the bytes after
/// the type once at least `want` of them arrived.
async fn server_stream(
    conn: &Connection,
    kind: u8,
    want: usize,
) -> (giong_quic::RecvStream, Vec<u8>) {
    loop {
        let mut stream = conn.accept_uni().await.unwrap();
        let mut bytes = Vec::new();
        while bytes.is_empty() {
            bytes.extend_from_slice(&stream.read().await.unwrap().expect("a stream type"));
        }
        if bytes[0] != kind {
            continue;
        }
        bytes.remove(0);
        while bytes.len() < want {
            let piece = stream.read().await.unwrap().expect("more bytes");
            bytes.extend_from_slice(&piece);
        }
        return (stream, bytes);
    }
}

/// Opens the client's QPACK encoder stream and writes `instructions`.
async fn encoder_stream(client: &Client, instructions: &[u8]) -> SendStream {
    let mut stream = client.conn.open_uni().await.unwrap();
    let mut out = vec![0x02];
    out.extend_from_slice(instructions);
    stream.write_all(&out).await.unwrap();
    stream
}

/// Inserts `:authority: localhost` and `:path: /` into a table of capacity
/// 220 (RFC 9204, appendix B.2, with this test's values).
const INSERTS: &[u8] = b"\x3f\xbd\x01\xc0\x09localhost\xc1\x01/";

/// A GET of `/` whose `:authority` and `:path` are the two entries
/// [`INSERTS`] makes, as post-base references: Required Insert Count 2,
/// Base 0.
fn dynamic_get() -> Vec<u8> {
    // :method GET (static 17), :scheme https (static 23).
    let block = [0x03, 0x81, 0x10, 0x11, 0xd1, 0xd7];
    let mut out = Vec::new();
    Header::write(&mut out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
    out
}

#[test]
fn a_client_may_use_the_dynamic_table_it_is_allowed() {
    run(|| async {
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        // The SETTINGS frame announces the table and the blocked streams.
        let (_control, bytes) = server_stream(&client.conn, 0x00, 12).await;
        // SETTINGS comes first: 12 bytes with these three settings.
        let (kind, a) = read_varint(&bytes).unwrap();
        let (len, b) = read_varint(&bytes[a..]).unwrap();
        assert_eq!(kind, kind::SETTINGS);
        let control = &bytes[a + b..];
        let settings = Settings::parse(&control[..len as usize]).unwrap();
        assert_eq!(settings.qpack_max_table_capacity, 220);
        assert_eq!(settings.qpack_blocked_streams, qpack::BLOCKED_STREAMS);

        let _encoder = encoder_stream(&client, INSERTS).await;
        let reply = roundtrip(&client, dynamic_get()).await.unwrap();
        assert_eq!(reply.statuses, [200]);
        assert_eq!(reply.body, b"hello over HTTP/3");
        // The decoder stream: Insert Count Increment 2, then the Section
        // Acknowledgment of stream 0.
        let (_decoder, said) = server_stream(&client.conn, 0x03, 2).await;
        assert_eq!(said, [0x02, 0x80]);
        // Later requests refer to the same entries.
        for _ in 0..3 {
            let reply = roundtrip(&client, dynamic_get()).await.unwrap();
            assert_eq!(reply.status(), 200);
        }
    });
}

#[test]
fn a_request_waits_for_the_insertions_it_needs() {
    run(|| async {
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&dynamic_get()).await.unwrap();
        send.finish().unwrap();
        // The section is blocked: nothing can be answered yet.
        let early = giong::time::timeout(
            std::time::Duration::from_millis(100),
            recv.read_to_end(1 << 20),
        )
        .await;
        assert!(early.is_err(), "answered before the insertions arrived");
        let _encoder = encoder_stream(&client, INSERTS).await;
        let reply = parse(&recv.read_to_end(1 << 20).await.unwrap());
        assert_eq!(reply.status(), 200);
    });
}

#[test]
fn too_many_waiting_requests_are_a_connection_error() {
    run(|| async {
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        let mut streams = Vec::new();
        for _ in 0..=qpack::BLOCKED_STREAMS {
            let (mut send, recv) = client.conn.open_bi().await.unwrap();
            send.write_all(&dynamic_get()).await.unwrap();
            streams.push((send, recv));
        }
        // QPACK_DECOMPRESSION_FAILED (0x200).
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x200") || seen.contains("512"), "{seen}");
    });
}

#[test]
fn a_request_that_gives_up_waiting_is_cancelled_for_the_encoder() {
    run(|| async {
        let server = Server::new()
            .qpack_table_size(220)
            .request_timeout(std::time::Duration::from_millis(100));
        let client = connect_to(server).await;
        let (mut send, _recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&dynamic_get()).await.unwrap();
        // The request times out while it waits: Stream Cancellation of
        // stream 0 (01 stream id(6)).
        let (mut decoder, said) = server_stream(&client.conn, 0x03, 1).await;
        assert_eq!(said, [0x40]);
        // And no longer counts as waiting: 16 more may wait.
        let mut streams = Vec::new();
        for _ in 0..qpack::BLOCKED_STREAMS {
            let (mut send, recv) = client.conn.open_bi().await.unwrap();
            send.write_all(&dynamic_get()).await.unwrap();
            streams.push((send, recv));
        }
        let _encoder = encoder_stream(&client, INSERTS).await;
        // The Insert Count Increment comes before anything else the
        // decoder says of these insertions: once it is here, a request
        // that needs them does not wait. Sent before it, the request could
        // reach the server ahead of the insertions, as a 17th waiting.
        let piece = decoder.read().await.unwrap().expect("an increment");
        // Insert Count Increment: 00 increment(6), here 2 (or 1 and 1).
        assert_eq!(piece[0] & 0xc0, 0, "{piece:02x?}");
        let reply = roundtrip(&client, dynamic_get()).await.unwrap();
        assert_eq!(reply.status(), 200);
    });
}

#[test]
fn a_section_answered_431_undecoded_is_cancelled_for_the_encoder() {
    run(|| async {
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        let mut out = Vec::new();
        Header::write(&mut out, kind::HEADERS, 1 << 30);
        out.extend_from_slice(&[0; 100]);
        send.write_all(&out).await.unwrap();
        let reply = recv.read_to_end(1 << 20).await.unwrap();
        assert_eq!(parse(&reply).status(), 431);
        // Stream Cancellation of stream 0: the encoder stops counting the
        // references of a section nobody decoded.
        let (_decoder, said) = server_stream(&client.conn, 0x03, 1).await;
        assert_eq!(said, [0x40]);
    });
}

/// An encoder keeps an entry for as long as a section that refers to it may
/// still be read: a request given up without all of its sections read says
/// so (RFC 9204, section 2.2.2.2).
#[test]
fn a_request_not_read_to_its_end_is_cancelled_for_the_encoder() {
    run(|| async {
        // Reset by the client with a part of its section on the way.
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        let (mut send, _recv) = client.conn.open_bi().await.unwrap();
        send.write_all(&dynamic_get()[..5]).await.unwrap();
        giong::time::sleep(std::time::Duration::from_millis(50)).await;
        send.reset(0x10c);
        let decoder = server_stream(&client.conn, 0x03, 1);
        let said = giong::time::timeout(std::time::Duration::from_secs(5), decoder).await;
        assert_eq!(said.expect("nothing said of a reset request").1, [0x40]);

        // Answered with 413, its trailers not read.
        let server = Server::new().qpack_table_size(220).max_body_size(10);
        let client = connect_to(server).await;
        let (mut send, mut recv) = client.conn.open_bi().await.unwrap();
        let mut request = post("/echo", &[]);
        request.extend_from_slice(&data(&[7; 20]));
        send.write_all(&request).await.unwrap();
        let reply = recv.read_to_end(1 << 20).await.unwrap();
        assert_eq!(parse(&reply).status(), 413);
        let decoder = server_stream(&client.conn, 0x03, 1);
        let said = giong::time::timeout(std::time::Duration::from_secs(5), decoder).await;
        assert_eq!(said.expect("nothing said of unread trailers").1, [0x40]);

        // One read to its end is not: the acknowledgment says it all.
        let _encoder = encoder_stream(&client, INSERTS).await;
        assert_eq!(
            roundtrip(&client, dynamic_get()).await.unwrap().status(),
            200
        );
    });
}

#[test]
fn a_client_that_never_reads_the_decoder_stream_cannot_grow_it() {
    run(|| async {
        // 32 bytes of credit on each stream the server opens: what the
        // decoder stream says past that waits, since the client reads none
        // of it.
        let transport = TransportConfig::default().windows(32, 1 << 20);
        let client = connect_with(Server::new().qpack_table_size(220), transport).await;
        let mut encoder = encoder_stream(&client, INSERTS).await;
        // Each Duplicate (000 index(5)) read on its own is one more Insert
        // Count Increment to say: past the cap (64 bytes in tests, 16 KiB
        // otherwise), H3_EXCESSIVE_LOAD (0x107).
        for _ in 0..200 {
            if encoder.write_all(&[0x00]).await.is_err() {
                break;
            }
            giong::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x107") || seen.contains("263"), "{seen}");
    });
}

/// Every request not read adds a Stream Cancellation to the decoder stream,
/// those refused under load too.
#[test]
fn refused_requests_cannot_grow_the_decoder_stream_either() {
    run(|| async {
        let transport = TransportConfig::default().windows(32, 1 << 20);
        let client = connect_with(Server::new().qpack_table_size(220), transport).await;
        // Served, so that it is requests that are refused from here on, not the
        // connection.
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        crate::memlimit::FORCED.with(|f| f.set(Some(giong::observe::MemoryStage::Refuse)));
        let mut end = String::new();
        for _ in 0..200 {
            end = match roundtrip(&client, get("/")).await {
                Ok(reply) => panic!("answered {}", reply.status()),
                Err(e) => text(&e),
            };
            // H3_REQUEST_REJECTED, until too much is unsaid:
            // H3_EXCESSIVE_LOAD.
            if !end.contains("267") {
                break;
            }
        }
        assert!(end.contains("0x107") || end.contains("263"), "{end}");
    });
}

#[test]
fn an_encoder_stream_that_breaks_rfc_9204_closes_the_connection() {
    run(|| async {
        // A capacity above the one allowed: QPACK_ENCODER_STREAM_ERROR
        // (0x201).
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        let _encoder = encoder_stream(&client, b"\x3f\xbe\x01").await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x201") || seen.contains("513"), "{seen}");
        // A section referring to an entry the table no longer holds:
        // QPACK_DECOMPRESSION_FAILED. Capacity 64 holds one entry of
        // `:authority: localhost` (32 + 19); the second insertion evicts
        // the first.
        let client = connect_to(Server::new().qpack_table_size(220)).await;
        let _encoder = encoder_stream(&client, b"\x3f\x21\xc0\x09localhost\xc0\x09localhost").await;
        // Required Insert Count 1 (encoded 2), Base 1: entry 0.
        let block = [0x02, 0x00, 0x80, 0xd1, 0xd7, 0xc1];
        let mut request = Vec::new();
        Header::write(&mut request, kind::HEADERS, block.len() as u64);
        request.extend_from_slice(&block);
        giong::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = roundtrip(&client, request).await;
        let seen = closed_with(&client).await;
        assert!(seen.contains("0x200") || seen.contains("512"), "{seen}");
    });
}

const ENGINE: &str = "GIONG_QUIC_ENGINE";

fn native() -> bool {
    std::env::var_os(ENGINE).is_some_and(|engine| engine == "native")
}

/// All of these tests again, on Gióng's own QUIC engine, which a process
/// chooses.
#[test]
fn on_the_native_quic_engine() {
    if !native() {
        let mut all = std::process::Command::new(std::env::current_exe().unwrap());
        all.arg("h3::server_tests::").env(ENGINE, "native");
        assert!(all.status().unwrap().success());
    }
}

/// [`run`] for the tests of connections that park, which those of Gióng's
/// own QUIC engine do: on the other one there is nothing to test.
fn run_parking<F: std::future::Future<Output = ()>>(test: impl FnOnce() -> F) {
    if native() {
        run(test);
    }
}

/// How long a connection is idle before it parks, in the tests of that.
const PARK: Duration = Duration::from_millis(30);

fn parks() -> usize {
    crate::park::PARKS.with(std::cell::Cell::get)
}

/// Waits for the server to have parked `n` connections since the test began.
async fn parked(n: usize) {
    let start = Instant::now();
    while parks() < n {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{} parks",
            parks()
        );
        giong::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(parks(), n);
}

/// A client whose connection has answered a request and parked.
async fn connect_parked(server: Server) -> Client {
    let before = parks();
    let client = connect_to(server.park_idle_after(PARK)).await;
    assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
    parked(before + 1).await;
    client
}

#[test]
fn an_idle_connection_parks_and_answers_the_next_request() {
    run_parking(|| async {
        let client = connect_parked(Server::new()).await;
        for round in 2..5 {
            // The handler looks at the client's address.
            let reply = roundtrip(&client, get("/")).await.unwrap();
            assert_eq!(&reply.body[..], b"hello over HTTP/3");
            let body = pattern(100_000);
            let request = [post("/echo", &[]), data(&body)].concat();
            assert_eq!(roundtrip(&client, request).await.unwrap().body, body);
            parked(round).await;
        }
    });
}

#[test]
fn a_connection_that_never_asked_for_anything_parks_too() {
    run_parking(|| async {
        let (conn, _endpoint) = connect_bare(Server::new().park_idle_after(PARK)).await;
        parked(1).await;
        // Its first streams come only now.
        let mut control = conn.open_uni().await.unwrap();
        let mut out = vec![0x00];
        Settings::write_frame(&mut out, 1 << 20, 0);
        control.write_all(&out).await.unwrap();
        let client = Client {
            conn,
            control,
            _endpoint,
        };
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        parked(2).await;
    });
}

#[test]
fn no_connection_parks_with_parking_off() {
    run_parking(|| async {
        for server in [
            Server::new().park_idle_after(Duration::ZERO),
            Server::new().park_idle_after(Duration::from_secs(3600)),
            // Its table would have to be kept.
            Server::new().park_idle_after(PARK).qpack_table_size(4096),
        ] {
            let client = connect_to(server).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            // The other one parks, and was idle for less long.
            connect_parked(Server::new()).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
        assert_eq!(parks(), 3);
    });
}

/// Not even one whose client refuses the decoder's stream: the task that
/// writes it holds the connection until then.
#[test]
fn a_connection_with_a_qpack_table_never_parks() {
    run_parking(|| async {
        let server = Server::new().park_idle_after(PARK).qpack_table_size(220);
        let client = connect_to(server).await;
        let _encoder = encoder_stream(&client, INSERTS).await;
        assert_eq!(
            roundtrip(&client, dynamic_get()).await.unwrap().status(),
            200
        );
        let (mut decoder, _) = server_stream(&client.conn, 0x03, 2).await;
        decoder.stop(0);
        // Acknowledged by the server, which finds the stream refused.
        for _ in 0..3 {
            let reply = roundtrip(&client, dynamic_get()).await.unwrap();
            assert_eq!(reply.status(), 200);
        }
        // Another one parks, and was idle for less long.
        connect_parked(Server::new()).await;
        // The entries are there still.
        let reply = roundtrip(&client, dynamic_get()).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(parks(), 1);
    });
}

#[test]
fn a_connection_of_the_default_quic_engine_does_not_park() {
    if native() {
        return;
    }
    run(|| async {
        let client = connect_to(Server::new().park_idle_after(PARK)).await;
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        giong::time::sleep(5 * PARK).await;
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        assert_eq!(parks(), 0);
    });
}

#[test]
fn a_connection_that_came_back_soon_waits_longer_before_it_parks_again() {
    run_parking(|| async {
        let client = connect_parked(Server::new()).await;
        // Woken just after it had parked. A machine that pauses here for
        // eight times the wait makes the client one that came back late: then
        // once more.
        let mut n = 1;
        loop {
            let woken = Instant::now();
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            let came_back = woken.elapsed();
            n += 1;
            parked(n).await;
            if came_back < 4 * PARK {
                assert!(woken.elapsed() >= 10 * PARK, "{:?}", woken.elapsed());
                break;
            }
        }
        // Then after a pause that is no short one: no longer, once the
        // machine does not pause.
        for round in 1.. {
            assert!(round < 20);
            giong::time::sleep(9 * PARK).await;
            let woken = Instant::now();
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            parked(n + round).await;
            if woken.elapsed() < 10 * PARK {
                break;
            }
        }
    });
}

/// What the client said before its connection parked holds after it.
#[test]
fn a_parked_connection_remembers_what_the_client_said() {
    // MAX_PUSH_ID 5, GOAWAY 8.
    const SAID: &[u8] = b"\x0d\x01\x05\x07\x01\x08";
    async fn told(open: &RefCell<Vec<SendStream>>) -> Client {
        let mut client = connect_to(Server::new().park_idle_after(PARK)).await;
        client.control.write_all(SAID).await.unwrap();
        for kind in [0x02, 0x03] {
            let mut qpack = client.conn.open_uni().await.unwrap();
            qpack.write_all(&[kind]).await.unwrap();
            // Open for as long as the connection.
            open.borrow_mut().push(qpack);
        }
        let before = parks();
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        parked(before + 1).await;
        client
    }
    run_parking(|| async {
        let open = RefCell::new(Vec::new());
        let control: [(&[u8], &str); 6] = [
            // MAX_PUSH_ID 4 goes down, GOAWAY 12 goes up: H3_ID_ERROR.
            (b"\x0d\x01\x04", "264"),
            (b"\x07\x01\x0c", "264"),
            // A push that was not allowed.
            (b"\x03\x01\x06", "264"),
            // SETTINGS a second time: H3_FRAME_UNEXPECTED.
            (b"\x04\x00", "261"),
            // As it was, or further that way, and a push that was allowed;
            // then DATA on the control stream.
            (b"\x0d\x01\x05\x07\x01\x04\x03\x01\x05\x00\x00", "261"),
            // H3_FRAME_ERROR.
            (b"\x07\x02\x04\x04", "262"),
        ];
        for (bytes, code) in control {
            let mut client = told(&open).await;
            client.control.write_all(bytes).await.unwrap();
            let seen = closed_with(&client).await;
            assert!(seen.contains(code), "{bytes:?}: {seen}");
        }
        // A second stream of each critical kind: H3_STREAM_CREATION_ERROR.
        for kind in [0x00, 0x02, 0x03] {
            let client = told(&open).await;
            let mut second = client.conn.open_uni().await.unwrap();
            second.write_all(&[kind]).await.unwrap();
            let seen = closed_with(&client).await;
            assert!(seen.contains("259"), "{kind}: {seen}");
        }
        // The end of one: H3_CLOSED_CRITICAL_STREAM.
        let mut client = told(&open).await;
        client.control.finish().unwrap();
        let seen = closed_with(&client).await;
        assert!(seen.contains("260"), "{seen}");
        let mut client = told(&open).await;
        client.control.reset(0);
        let seen = closed_with(&client).await;
        assert!(seen.contains("260"), "{seen}");
        // An urgency for the request before the park: nothing to keep for
        // it, so the connection parks again.
        let mut client = told(&open).await;
        let before = parks();
        let update = priority_update(kind::PRIORITY_UPDATE_REQUEST, 0, "u=0");
        client.control.write_all(&update).await.unwrap();
        parked(before + 1).await;
        // What the QPACK streams may not carry without a dynamic table.
        for (kind, bytes, code) in [
            (0x02, &[0x3f, 0xff, 0x01][..], "513"),
            (0x03, &[0x01], "514"),
        ] {
            let client = connect_to(Server::new().park_idle_after(PARK)).await;
            let mut qpack = client.conn.open_uni().await.unwrap();
            qpack.write_all(&[kind]).await.unwrap();
            let before = parks();
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            parked(before + 1).await;
            qpack.write_all(bytes).await.unwrap();
            let seen = closed_with(&client).await;
            assert!(seen.contains(code), "{kind}: {seen}");
        }
    });
}

#[test]
fn a_connection_in_the_middle_of_something_does_not_park() {
    run_parking(|| async {
        // Each of these holds something of the client's that would be lost.
        let server = || Server::new().park_idle_after(PARK);
        // A request being answered.
        let sleeping = connect_to(server()).await;
        let (mut send, mut answer) = sleeping.conn.open_bi().await.unwrap();
        send.write_all(&post("/upload", &[])).await.unwrap();
        // A frame on the control stream of which a part has come, read or
        // skipped.
        let mut cut = Vec::new();
        for part in [&b"\x0d"[..], b"\x07\x02\x40", b"\x21\x04ab"] {
            let mut client = connect_to(server()).await;
            client.control.write_all(part).await.unwrap();
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            cut.push(client);
        }
        // A stream that has not said what it is.
        let unsaid = connect_to(server()).await;
        let mut stream = unsaid.conn.open_uni().await.unwrap();
        stream.write_all(&[0x40]).await.unwrap();
        assert_eq!(roundtrip(&unsaid, get("/")).await.unwrap().status(), 200);
        // An urgency for a request that is still to come.
        let mut urgent = connect_to(server()).await;
        let update = priority_update(kind::PRIORITY_UPDATE_REQUEST, 4, "u=0");
        urgent.control.write_all(&update).await.unwrap();
        assert_eq!(roundtrip(&urgent, get("/")).await.unwrap().status(), 200);
        // A control stream before its SETTINGS.
        let (bare, _endpoint) = connect_bare(server()).await;
        let mut control = bare.open_uni().await.unwrap();
        control.write_all(&[0x00]).await.unwrap();
        // Later than all of them, one that parks, and once more after ten
        // times the wait.
        let last = connect_parked(Server::new()).await;
        assert_eq!(roundtrip(&last, get("/")).await.unwrap().status(), 200);
        parked(2).await;
        // Longer than the count of odd frames holds a connection up.
        giong::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(parks(), 2);
        // They go on where they were, and then park.
        send.write_all(&data(b"abc")).await.unwrap();
        send.finish().unwrap();
        let reply = parse(&answer.read_to_end(1 << 20).await.unwrap());
        assert_eq!(&reply.body[..], b"3 294");
        parked(3).await;
        for (client, rest) in cut.iter_mut().zip([&b"\x01\x05"[..], b"\x04", b"cd"]) {
            client.control.write_all(rest).await.unwrap();
        }
        // Stream type 0x2f, unknown: refused, and no more said of it.
        stream.write_all(&[0x2f]).await.unwrap();
        // The request the urgency was for.
        assert_eq!(roundtrip(&urgent, get("/")).await.unwrap().status(), 200);
        let mut settings = Vec::new();
        Settings::write_frame(&mut settings, 1 << 20, 0);
        control.write_all(&settings).await.unwrap();
        parked(9).await;
        for client in cut.iter().chain([&sleeping, &unsaid, &urgent]) {
            assert_eq!(roundtrip(client, get("/")).await.unwrap().status(), 200);
        }
    });
}

/// What comes in the very turn in which the connection is to park, before the
/// task that reads it has run, is not lost with that task.
#[test]
fn what_arrives_as_a_connection_parks_is_not_lost() {
    run_parking(|| async {
        for round in 0..12 {
            let mut client = connect_to(Server::new().park_idle_after(PARK)).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            // MAX_PUSH_ID 5, cut. It is on its way after some turns; then
            // nothing runs until it is past time to park.
            client.control.write_all(b"\x0d").await.unwrap();
            for _ in 0..round {
                giong::yield_now().await;
            }
            std::thread::sleep(2 * PARK);
            giong::time::sleep(PARK / 3).await;
            client.control.write_all(b"\x01\x05").await.unwrap();
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            // Allowed since; the next is not.
            client.control.write_all(b"\x03\x01\x05").await.unwrap();
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            client.control.write_all(b"\x03\x01\x06").await.unwrap();
            assert!(closed_with(&client).await.contains("264"));
        }
    });
}

/// So is the end of the connection, by the client or for a fault of the
/// client's: it gives its place up.
#[test]
fn a_connection_that_ends_as_it_parks_gives_its_place_up() {
    run_parking(|| async {
        let (addr, cfg) = one_place(TransportConfig::default());
        let mut before: Option<Client> = None;
        for round in 0..24 {
            let start = Instant::now();
            let mut client = connect_at(addr, &cfg).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            assert!(start.elapsed() < Duration::from_secs(20), "round {round}");
            drop(before.take());
            if round % 2 == 0 {
                client.conn.close(0x100, b"");
            } else {
                // DATA on the control stream.
                client.control.write_all(&[0x00; 3]).await.unwrap();
            }
            for _ in 0..round / 2 {
                giong::yield_now().await;
            }
            std::thread::sleep(2 * PARK);
            // Says nothing more, but is there.
            before = Some(client);
        }
    });
}

/// It parks when it has had no request for so long, not when it had none at
/// the last look.
#[test]
fn a_connection_that_is_asked_often_never_parks() {
    run_parking(|| async {
        let client = connect_to(Server::new().park_idle_after(PARK)).await;
        // The last two times it was asked something.
        let (mut asked, mut before) = ([Instant::now(); 2], parks());
        for i in 0..80 {
            // Not in step with the server's looks.
            giong::time::sleep(PARK / 9 * (1 + i % 4)).await;
            // It may have, if the machine paused. The server's time for the
            // last request is that of the start of its turn, which was
            // after the request before.
            assert!(parks() == before || asked[0].elapsed() >= PARK);
            (asked, before) = ([asked[1], Instant::now()], parks());
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        }
    });
}

/// How many unknown frames a client may send in a second is counted on the
/// connection: it does not park before that second is over.
#[test]
fn a_connection_does_not_park_to_get_a_new_budget() {
    run_parking(|| async {
        let mut client = connect_to(Server::new().park_idle_after(PARK)).await;
        let sent = Instant::now();
        client.control.write_all(&[0x21, 0x01, 0x00]).await.unwrap();
        assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
        parked(1).await;
        assert!(sent.elapsed() >= Duration::from_secs(1));
    });
}

/// At its start, not when the time for the last requests is over.
#[test]
fn a_parked_connection_is_told_of_a_shutdown_at_once() {
    run_parking(|| async {
        let linger = Duration::from_secs(60);
        let client = connect_parked(Server::new().shutdown_linger(linger)).await;
        let mut control = ControlStream::accept(&client.conn).await;
        giong::handle().shutdown();
        let asked = Instant::now();
        assert_eq!(control.goaway().await, (1 << 62) - 4);
        assert!(asked.elapsed() < linger / 2);
        client.conn.close(0x100, b"");
    });
}

#[test]
fn a_parked_connection_is_told_of_a_shutdown() {
    run_parking(|| async {
        // Longer than the machine pauses: the request must come within it.
        let linger = Duration::from_secs(2);
        let client = connect_parked(Server::new().shutdown_linger(linger)).await;
        let mut control = ControlStream::accept(&client.conn).await;
        giong::handle().shutdown();
        assert_eq!(control.goaway().await, (1 << 62) - 4);
        // Still taken: stream 4, after one before the park. Being answered
        // (/upload) it keeps the connection open after the second GOAWAY.
        let (mut send, mut answer) = client.conn.open_bi().await.unwrap();
        send.write_all(&post("/upload", &[])).await.unwrap();
        assert_eq!(control.goaway().await, 8);
        send.finish().unwrap();
        let reply = parse(&answer.read_to_end(1 << 20).await.unwrap());
        assert_eq!(&reply.body[..], b"0 0");
        let end = closed_after_shutdown(&client).await;
        assert!(end.contains("closed by peer: 256"), "{end}");
    });
}

/// Also where nothing is left to wait for.
#[test]
fn a_parked_connection_hears_which_requests_were_refused_before_it_is_closed() {
    run_parking(|| async {
        let client = connect_parked(Server::new().shutdown_linger(Duration::ZERO)).await;
        let mut control = ControlStream::accept(&client.conn).await;
        giong::handle().shutdown();
        assert_eq!(control.goaway().await, 4);
        let end = closed_after_shutdown(&client).await;
        assert!(end.contains("closed by peer: 256"), "{end}");
    });
}

/// A server that parks and has a place for one connection: the next one is
/// served once the one before has given it up.
fn one_place(transport: TransportConfig) -> (std::net::SocketAddr, ClientConfig) {
    let (server_tls, client_tls) = tls();
    let config = ServerConfig::new(server_tls).unwrap().transport(transport);
    let endpoint = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let addr = endpoint.local_addr().unwrap();
    drop(giong::spawn(async move {
        let server = Server::new().max_connections(1).park_idle_after(PARK);
        server.serve_h3(endpoint, App).await;
    }));
    (addr, ClientConfig::new(client_tls).unwrap())
}

async fn connect_at(addr: std::net::SocketAddr, cfg: &ClientConfig) -> Client {
    let endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let conn = endpoint.connect(addr, "localhost", cfg).await.unwrap();
    let control = conn.open_uni().await.unwrap();
    Client {
        conn: Rc::new(conn),
        control,
        _endpoint: endpoint,
    }
}

#[test]
fn a_parked_connection_gives_its_place_up_once_it_is_over() {
    run_parking(|| async {
        // Closed by the server's idle timeout, too.
        let transport = TransportConfig::default().idle_timeout(Duration::from_secs(1));
        let (addr, cfg) = one_place(transport);
        for round in 0..3 {
            let client = connect_at(addr, &cfg).await;
            assert_eq!(roundtrip(&client, get("/")).await.unwrap().status(), 200);
            parked(round + 1).await;
            if round == 0 {
                client.conn.close(0x100, b"");
            } else {
                // Not a word from the client any more, if it is dropped with
                // its endpoint before the close is sent; or its close.
                drop(client);
            }
        }
    });
}
