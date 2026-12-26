//! What a program sees of HTTP/3 when things go wrong, in words: the same
//! on either QUIC engine, at either end (`Client` over HTTP/3 and
//! `Server::serve_h3`, each against a peer written by hand).
//!
//! One test, in a program of its own: it sets `GIONG_QUIC_ENGINE`, which each
//! endpoint reads when it is bound.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use giong::time::{sleep, timeout};
use giong_http::client::Client;
use giong_http::{Body, Handler, Request, Response, Server};
use giong_quic::{ClientConfig, Connection, Endpoint, SendStream, ServerConfig, TransportConfig};

const LONG: Duration = Duration::from_secs(20);

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn idle(ms: u64) -> TransportConfig {
    TransportConfig::default().idle_timeout(Duration::from_millis(ms))
}

/// A server endpoint, and what a client needs to trust it.
fn server(alpn: &[u8], t: TransportConfig) -> (Endpoint, String) {
    let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let (cert, key) = (made.cert.pem(), made.key_pair.serialize_pem());
    let config = ServerConfig::from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
    let config = config.alpn(&[alpn]).transport(t);
    (Endpoint::server(any(), config).unwrap(), cert)
}

fn trusting(cert: &str, t: TransportConfig) -> ClientConfig {
    let config = ClientConfig::with_root_pem(cert.as_bytes()).unwrap();
    config.alpn(&[b"h3"]).transport(t)
}

type Log = Rc<RefCell<Vec<String>>>;

const STARTED: &str = "started";

fn started(log: &Log) {
    if log.borrow().is_empty() {
        log.borrow_mut().push(STARTED.into());
    }
}

/// Until `n` lines are in `log`.
async fn logged(log: &Log, n: usize) {
    let all = async {
        while log.borrow().len() < n {
            sleep(Duration::from_millis(2)).await;
        }
    };
    let _ = timeout(LONG, all).await;
}

/// Its handlers go on in tasks of their own, which a request given up on
/// does not end, and log how their body ended.
struct App(Log);

impl Handler for App {
    fn stream_body(&self, req: &Request) -> Option<u64> {
        (req.path() == "/read").then_some(1 << 20)
    }

    async fn call(&self, req: Request) -> Response {
        let log = self.0.clone();
        let (sender, out) = Body::channel();
        match req.path() {
            "/read" => {
                let body = req.body_stream().expect("a streamed body");
                drop(giong::spawn(async move {
                    let _open = sender;
                    let end = loop {
                        match body.chunk().await {
                            Ok(Some(_)) => started(&log),
                            Ok(None) => break "the end".to_owned(),
                            Err(e) => break format!("{:?}: {e}", e.kind()),
                        }
                    };
                    log.borrow_mut().push(end);
                }));
                Response::new(200).body(out)
            }
            "/write" => {
                drop(giong::spawn(async move {
                    started(&log);
                    let end = loop {
                        if let Err(e) = sender.send(vec![7; 20_000]).await {
                            break format!("{:?}: {e}", e.kind());
                        }
                    };
                    log.borrow_mut().push(end);
                }));
                Response::new(200).body(out)
            }
            _ => {
                let peer = req.peer_addr().map(|a| a.ip().to_string());
                Response::text(format!("{peer:?} {}", req.is_early_data()))
            }
        }
    }
}

fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 64);
    [&[kind, body.len() as u8], body].concat()
}

/// A request head: `method` is its place in QPACK's static table.
fn head(method: u8, path: &str) -> Vec<u8> {
    let mut fields = vec![0, 0, 0xc0 | method, 0xc0 | 23, 0x50, 1, b'a', 0x51];
    fields.push(path.len() as u8);
    fields.extend_from_slice(path.as_bytes());
    frame(1, &fields)
}

const GET: u8 = 17;
const POST: u8 = 20;

/// The control stream of `conn`, to be held: closing it is an error of its own.
async fn control(conn: &Connection) -> SendStream {
    let mut control = conn.open_uni().await.unwrap();
    control.write_all(&[0, 4, 0]).await.unwrap();
    control
}

/// What `Client` says of a server that does `how` once it has a request, and
/// for all but the first two has begun its response.
async fn hostile_server(how: &'static str) -> String {
    let (endpoint, cert) = server(b"h3", idle(30_000));
    let url = format!("https://{}/", endpoint.local_addr().unwrap());
    let limit = if how == "says nothing more" {
        3000
    } else {
        30_000
    };
    let client = Client::builder()
        .http3_prior_knowledge(trusting(&cert, idle(limit)))
        .timeout(LONG)
        .build();
    let begun = Log::default();
    let seen = begun.clone();
    let task = giong::spawn(async move {
        let conn = endpoint.accept().await.unwrap();
        let _control = control(&conn).await;
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        recv.read_to_end(1000).await.unwrap();
        if !how.ends_with("before it answers") {
            let start = [frame(1, &[0, 0, 0xd9]), vec![0, 40], vec![1; 4]].concat();
            send.write_all(&start).await.unwrap();
            logged(&seen, 1).await;
        }
        match how {
            "resets before it answers" | "resets" => send.reset(0x102),
            "closes before it answers" | "closes" => conn.close(0x102, b"enough"),
            "ends the stream" => send.finish().unwrap(),
            "says nothing more" => {}
            _ => unreachable!(),
        }
        // Dropping them would be another end.
        sleep(LONG).await;
        drop((send, recv, conn, endpoint));
    });
    let all = async {
        let mut r = client.get(&url).send_streaming().await?;
        started(&begun);
        while r.chunk().await?.is_some() {}
        Ok::<_, giong_http::client::Error>(())
    };
    let r = all.await;
    task.abort();
    match r {
        Ok(()) => "a whole response".into(),
        Err(e) => format!("{:?}: {e}", e.kind()),
    }
}

/// What a handler of `Server::serve_h3` sees of a client that does `how` in
/// the middle of its request (`POST /read`) or of the response (`GET /write`).
async fn hostile_client(path: &str, how: &str) -> String {
    let log = Log::default();
    let (endpoint, cert) = server(b"h3", idle(30_000));
    let at = endpoint.local_addr().unwrap();
    let app = App(log.clone());
    drop(giong::spawn(async move {
        Server::new().serve_h3(endpoint, app).await;
    }));
    let own = Endpoint::client(any()).unwrap();
    let cfg = trusting(&cert, idle(30_000).windows(100_000, 100_000));
    let conn = own.connect(at, "127.0.0.1", &cfg).await.unwrap();
    let _control = control(&conn).await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    if path == "/read" {
        let start = [head(POST, path), vec![0, 40], vec![1; 4]].concat();
        send.write_all(&start).await.unwrap();
        logged(&log, 1).await;
    } else {
        send.write_all(&head(GET, path)).await.unwrap();
        send.finish().unwrap();
    }
    // The response has begun.
    assert!(recv.read().await.unwrap().is_some());
    match how {
        "resets" => send.reset(0x10c),
        "stops" => recv.stop(0x10c),
        "closes" => conn.close(0x100, b"bye"),
        "ends the stream" => send.finish().unwrap(),
        _ => unreachable!(),
    }
    logged(&log, 2).await;
    let seen = log.borrow().join(", ");
    drop((send, recv, conn));
    seen
}

/// What `Client` says when there is no connection to be had.
async fn no_connection(how: &str) -> String {
    let alpn: &[u8] = if how == "another protocol" {
        b"other"
    } else {
        b"h3"
    };
    let (endpoint, cert) = server(alpn, idle(30_000));
    let mut addr = endpoint.local_addr().unwrap();
    let (_, other) = server(b"h3", idle(30_000));
    let ca = if how == "another authority" {
        &other
    } else {
        &cert
    };
    let nobody = std::net::UdpSocket::bind(any()).unwrap();
    if how == "nobody there" {
        addr = nobody.local_addr().unwrap();
    }
    let client = Client::builder()
        .http3_prior_knowledge(trusting(ca, idle(30_000)))
        .connect_timeout(Duration::from_millis(if how == "nobody there" {
            300
        } else {
            9000
        }))
        .build();
    match client.get(&format!("https://{addr}/")).send().await {
        Ok(r) => format!("{} {:?}", r.status(), r.body()),
        Err(e) => format!("{:?}: {e}", e.kind()),
    }
}

async fn whole() -> String {
    let (endpoint, cert) = server(b"h3", idle(30_000));
    let url = format!("https://{}/", endpoint.local_addr().unwrap());
    let app = App(Log::default());
    drop(giong::spawn(async move {
        Server::new().serve_h3(endpoint, app).await;
    }));
    let cfg = trusting(&cert, idle(30_000));
    let client = Client::builder().http3_prior_knowledge(cfg).build();
    let r = client.get(&url).send().await.unwrap();
    format!("{:?} {} {}", r.version(), r.status(), r.text().unwrap())
}

async fn all() -> Vec<String> {
    let mut seen = vec![format!("a request: {}", whole().await)];
    for how in ["another protocol", "another authority", "nobody there"] {
        seen.push(format!("{how}: {}", no_connection(how).await));
    }
    for how in [
        "resets before it answers",
        "closes before it answers",
        "resets",
        "closes",
        "ends the stream",
        "says nothing more",
    ] {
        seen.push(format!(
            "a server that {how}: {}",
            hostile_server(how).await
        ));
    }
    for (path, how) in [
        ("/read", "resets"),
        ("/read", "closes"),
        ("/read", "ends the stream"),
        ("/write", "stops"),
        ("/write", "closes"),
    ] {
        let saw = hostile_client(path, how).await;
        seen.push(format!("{path}, a client that {how}: {saw}"));
    }
    seen
}

/// Without the ports, new ones each time.
fn portless(line: &str) -> String {
    let mut out = String::new();
    for (i, part) in line.split("127.0.0.1:").enumerate() {
        let rest = part.trim_start_matches(|c: char| i > 0 && c.is_ascii_digit());
        out += if i > 0 { "<address>" } else { "" };
        out += rest;
    }
    match out.split_once("UDP port ") {
        Some((a, b)) => {
            let b = b.trim_start_matches(|c: char| c.is_ascii_digit());
            format!("{a}UDP port <port>{b}")
        }
        None => out,
    }
}

#[test]
fn a_program_reads_the_same_words_on_either_engine() {
    let on = |engine: &str| {
        std::env::set_var("GIONG_QUIC_ENGINE", engine);
        giong::block_on(async {
            if let Err(e) = Endpoint::client(any()) {
                println!("skipped, no {engine} engine in this build: {e}");
                return None;
            }
            Some(all().await)
        })
    };
    let (Some(quinn), Some(native)) = (on("quinn"), on("native")) else {
        return;
    };
    assert_eq!(quinn.len(), native.len());
    for (q, n) in quinn.iter().zip(&native) {
        println!("{q}\n");
        assert_eq!(portless(q), portless(n));
        // Nor are they the words of HTTP/2 alone.
        assert!(!q.contains("RST_STREAM"), "{q}");
        assert!(!q.contains("HTTP/2") || q.contains("HTTP/3"), "{q}");
    }
}
