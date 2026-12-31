//! The HTTP/3 client: against `Server::serve_h3`, and against servers
//! scripted frame by frame that do what a real one rarely does.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::{poll_fn, Future};
use std::net::{SocketAddr, UdpSocket};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use giong_quic::{ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig};

use super::h3::Unsent;
use super::h3_hostile::{ask, data, headers, pattern, serve, Data, Seeded, Source};
use super::{Client, ClientBuilder, ErrorKind};
use crate::h3::frame::{self, kind, Code, Header, Settings};
use crate::{Body, Handler, Request, Response, Server, Version};

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls() -> (rustls::ServerConfig, rustls::ClientConfig) {
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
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

fn run<F: std::future::Future<Output = ()>>(test: impl FnOnce() -> F) {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(test())
        .unwrap();
}

/// A server endpoint on a port of its own, the address to reach it at, and
/// a client that speaks HTTP/3 to it.
fn pair() -> (Endpoint, String, Client) {
    pair_with(|builder| builder)
}

fn pair_with(settings: impl FnOnce(ClientBuilder) -> ClientBuilder) -> (Endpoint, String, Client) {
    let (server_tls, client_tls) = tls();
    let endpoint = Endpoint::server(
        "127.0.0.1:0".parse().unwrap(),
        ServerConfig::new(server_tls).unwrap(),
    )
    .unwrap();
    let addr: SocketAddr = endpoint.local_addr().unwrap();
    let builder = Client::builder()
        .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10));
    let client = settings(builder).build();
    (endpoint, format!("https://{addr}"), client)
}

thread_local! {
    /// The clients' addresses the application saw: one for each connection.
    static PEERS: RefCell<HashSet<SocketAddr>> = RefCell::new(HashSet::new());
}

struct App;

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        assert_eq!(req.version(), Version::Http3);
        PEERS.with(|p| p.borrow_mut().insert(req.peer_addr().unwrap()));
        match req.path() {
            "/" => Response::text("hello over HTTP/3")
                .header("x-method", req.method())
                .header(
                    "x-host",
                    String::from_utf8_lossy(req.header("host").unwrap()),
                ),
            "/echo" => Response::new(200).body(req.body().to_vec()),
            "/big" => Response::new(200).body(pattern(3 << 20)),
            "/empty" => Response::new(204),
            "/early" => Response::text(req.is_early_data().to_string()),
            "/clear" => Response::text("cleared").header("alt-svc", "clear"),
            // Valid, with no HTTP/3: it replaces what was advertised.
            "/h2-only" => Response::text("h2 only").header("alt-svc", "h2=\":443\""),
            // Read as one value, which does not parse: ignored.
            "/two-lines" => Response::text("two lines")
                .header("alt-svc", "h2=\":443\"")
                .header("alt-svc", "h3=:1"),
            "/slow" => {
                giong::time::sleep(Duration::from_millis(30)).await;
                Response::text("slow")
            }
            "/trailers" => {
                let te = String::from_utf8_lossy(req.header("te").unwrap_or_default()).into_owned();
                let (tx, body) = Body::channel();
                drop(giong::spawn(async move {
                    tx.send("body").await.unwrap();
                    let trailers = crate::Trailers::new()
                        .field("grpc-status", "0")
                        .unwrap()
                        .field("x-te", te)
                        .unwrap();
                    tx.send_trailers(trailers).unwrap();
                }));
                Response::new(200).body(body)
            }
            "/events" => {
                let (tx, body) = Body::channel();
                drop(giong::spawn(async move {
                    for i in 0..1000 {
                        if tx.send(format!("event {i}\n")).await.is_err() {
                            return;
                        }
                        giong::time::sleep(Duration::from_millis(1)).await;
                    }
                }));
                Response::new(200).body(body)
            }
            _ => Response::new(404),
        }
    }
}

/// A giong-http server over HTTP/3, and a client for it.
fn served() -> (String, Client) {
    let (endpoint, url, client) = pair();
    drop(giong::spawn(async move {
        Server::new().serve_h3(endpoint, App).await
    }));
    (url, client)
}

#[test]
fn requests_and_responses_go_over_http3() {
    run(|| async {
        let (url, client) = served();
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.version(), Version::Http3);
        assert_eq!(res.text().unwrap(), "hello over HTTP/3");
        assert_eq!(res.header("x-method"), Some("GET"));
        assert_eq!(res.header("x-host"), Some(&url["https://".len()..]));

        // A body larger than the first flight, both ways.
        let body = pattern(700_000);
        let res = client
            .post(&format!("{url}/echo"))
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.body(), body);
        let res = client.get(&format!("{url}/big")).send().await.unwrap();
        assert_eq!(res.body(), pattern(3 << 20));

        // Responses without a body, and the status the application chose.
        let res = client.head(&format!("{url}/")).send().await.unwrap();
        assert_eq!((res.status(), res.body().len()), (200, 0));
        assert_eq!(res.header("content-length"), Some("17"));
        let res = client.get(&format!("{url}/empty")).send().await.unwrap();
        assert_eq!((res.status(), res.body().len()), (204, 0));
        let res = client.get(&format!("{url}/nowhere")).send().await.unwrap();
        assert_eq!(res.status(), 404);

        // All of it on one connection.
        assert_eq!(PEERS.with(|p| p.borrow().len()), 1);
    });
}

/// Serves `App` with early data on, at the address returned.
fn early_server(tls: rustls::ServerConfig) -> String {
    let config = ServerConfig::new(tls).unwrap().early_data(true);
    let endpoint = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let url = format!("https://{}", endpoint.local_addr().unwrap());
    drop(giong::spawn(async move {
        Server::new().serve_h3(endpoint, App).await
    }));
    url
}

thread_local! {
    /// Requests `TooEarly` saw.
    static TOO_EARLY_CALLS: Cell<usize> = const { Cell::new(0) };
}

/// Answers every request 425, as a server that wants no early data at all
/// might.
struct TooEarly;

impl Handler for TooEarly {
    async fn call(&self, _: Request) -> Response {
        TOO_EARLY_CALLS.with(|c| c.set(c.get() + 1));
        Response::new(425)
    }
}

#[test]
fn a_post_that_waited_for_the_handshake_is_not_sent_again_after_a_425() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        let config = ServerConfig::new(server_tls).unwrap().early_data(true);
        let endpoint = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
        let url = format!("https://{}/", endpoint.local_addr().unwrap());
        drop(giong::spawn(async move {
            Server::new().serve_h3(endpoint, TooEarly).await
        }));
        let quic = ClientConfig::new(client_tls).unwrap().early_data(true);
        let client = || {
            Client::builder()
                .http3_prior_knowledge(quic.clone())
                .timeout(Duration::from_secs(10))
                .build()
        };
        // A first connection for the session ticket.
        let first = client();
        first.get(&url).send().await.unwrap();
        drop(first);
        TOO_EARLY_CALLS.with(|c| c.set(0));
        // A resumed connection: the POST opens its stream before the
        // handshake ends, waits for it, and must reach the server once.
        let second = client();
        let res = second.post(&url).body("x").send().await.unwrap();
        assert_eq!(res.status(), 425);
        assert_eq!(TOO_EARLY_CALLS.with(Cell::get), 1);
    });
}

#[test]
fn a_resumed_client_sends_safe_requests_in_early_data_and_waits_with_the_others() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        // A second server with the same certificate and a session cache of
        // its own, so that it cannot take the first one's tickets.
        let mut other_tls = server_tls.clone();
        other_tls.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
        let url = early_server(server_tls);
        let other = early_server(other_tls);
        let quic = ClientConfig::new(client_tls).unwrap().early_data(true);
        let client = || {
            Client::builder()
                .http3_prior_knowledge(quic.clone())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()
        };
        let early = |client: &Client, post: bool| {
            let url = format!("{url}/early");
            let req = if post {
                client.post(&url).body("x")
            } else {
                client.get(&url)
            };
            async move { req.send().await.unwrap().text().unwrap().to_owned() }
        };

        // The first connection gets a session ticket and sends nothing early.
        let first = client();
        assert_eq!(early(&first, false).await, "false");
        // A POST on a connection without 0-RTT is never taken for early
        // data, even when it shares a datagram with the client's Finished.
        assert_eq!(early(&first, true).await, "false");
        drop(first);

        // A new connection resumes: the GET goes out in early data, the
        // POST, sent at the same time, waits for the handshake.
        let second = client();
        let get = giong::spawn(early(&second, false));
        let post = giong::spawn(early(&second, true));
        assert_eq!(get.await.unwrap(), "true");
        assert_eq!(post.await.unwrap(), "false");
        assert_eq!(early(&second, true).await, "false");
        drop(second);

        // A server that refuses the early data gets the request again
        // after the handshake.
        let third = client();
        let res = third.get(&format!("{other}/early")).send().await.unwrap();
        assert_eq!((res.status(), res.text().unwrap()), (200, "false"));
    });
}

#[test]
fn a_post_started_before_an_early_get_is_not_taken_for_early_data() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        let url = early_server(server_tls);
        let quic = ClientConfig::new(client_tls).unwrap().early_data(true);
        let client = || {
            Client::builder()
                .http3_prior_knowledge(quic.clone())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()
        };
        let early = |client: &Client, post: bool| {
            let url = format!("{url}/early");
            let req = if post {
                client.post(&url).body("x")
            } else {
                client.get(&url)
            };
            async move {
                let res = req.send().await.unwrap();
                (res.status(), res.text().unwrap().to_owned())
            }
        };
        let first = client();
        assert_eq!(early(&first, false).await, (200, "false".into()));
        drop(first);

        // The POST starts first, so a stream it opened at once would take
        // a lower number than the GET's, which goes out in 0-RTT data; the
        // server would count the POST's stream as opened early too and
        // answer it 425 Too Early. It waits for the handshake before it
        // opens its stream instead.
        let second = client();
        let post = giong::spawn(early(&second, true));
        let get = giong::spawn(early(&second, false));
        assert_eq!(post.await.unwrap(), (200, "false".into()));
        assert_eq!(get.await.unwrap(), (200, "true".into()));
    });
}

/// The datagram that opens a connection is filled up to 1,200 bytes (RFC
/// 9000, section 14.1), so a GET that waits for nothing has room in it. It
/// also is there before the server can answer then, whatever the order in
/// which the tasks of one thread have their turns.
#[test]
fn an_early_get_goes_out_in_the_datagram_that_opens_its_connection() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        let url = early_server(server_tls);
        let quic = ClientConfig::new(client_tls).unwrap().early_data(true);
        let client = || {
            Client::builder()
                .http3_prior_knowledge(quic.clone())
                .build()
        };
        // A connection for the session ticket.
        let first = client();
        first.get(&format!("{url}/early")).send().await.unwrap();
        drop(first);

        // A server of the same name, which never answers.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        silent.set_nonblocking(true).unwrap();
        let url = format!("https://{}/", silent.local_addr().unwrap());
        let second = client();
        let get = giong::spawn(second.get(&url).send());
        let mut datagram = [0; 2048];
        let mut sizes = Vec::new();
        // The first datagram, and turns enough for a second one.
        let mut turns = 0;
        while turns < 100 {
            assert!(!get.is_finished(), "nothing answers it");
            giong::yield_now().await;
            while let Ok(n) = silent.recv(&mut datagram) {
                sizes.push(n);
            }
            turns += usize::from(!sizes.is_empty());
        }
        // There without an answer: it has early data.
        let origins = second.shared.h3.origins.borrow();
        let slot = origins.values().flatten().next();
        assert!(slot.is_some_and(|slot| slot.open().is_some()));
        // A GET alone is some hundred bytes. (After a second without an answer
        // the client sends the whole again.)
        assert!(sizes.iter().all(|n| *n == 1200), "{sizes:?}");
    });
}

#[test]
fn a_burst_of_requests_shares_one_connection() {
    run(|| async {
        let (url, client) = served();
        let mut tasks = Vec::new();
        for i in 0..40 {
            let (client, url) = (client.clone(), url.clone());
            tasks.push(giong::spawn(async move {
                let path = if i % 2 == 0 { "/slow" } else { "/" };
                let res = client.get(&format!("{url}{path}")).send().await.unwrap();
                assert_eq!(res.status(), 200);
                res.into_body().len()
            }));
        }
        let mut total = 0;
        for task in tasks {
            total += task.await.unwrap();
        }
        assert_eq!(total, 20 * 4 + 20 * 17);
        assert_eq!(PEERS.with(|p| p.borrow().len()), 1);
    });
}

/// So does one after the connection was closed, which is not kept beside the
/// new one.
#[test]
fn a_burst_after_the_connection_closed_shares_one_too() {
    run(|| async {
        let (url, client) = served();
        // How many are open, and how many are kept.
        let kept = || {
            let origins = client.shared.h3.origins.borrow();
            let slots: Vec<_> = origins.values().flatten().collect();
            (slots.iter().filter_map(|s| s.open()).count(), slots.len())
        };
        for _ in 0..3 {
            let tasks: Vec<_> = (0..10)
                .map(|_| giong::spawn(client.get(&format!("{url}/")).send()))
                .collect();
            for task in tasks {
                assert_eq!(task.await.unwrap().unwrap().status(), 200);
            }
            assert_eq!(kept(), (1, 1));
            for slot in client.shared.h3.origins.borrow().values().flatten() {
                slot.open().unwrap().conn.close();
            }
            while kept().0 > 0 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        }
    });
}

#[test]
fn a_response_is_read_as_it_arrives_and_can_be_given_up() {
    run(|| async {
        let (url, client) = served();
        let mut res = client
            .get(&format!("{url}/events"))
            .send_streaming()
            .await
            .unwrap();
        assert_eq!(res.version(), Version::Http3);
        let mut seen = Vec::new();
        while seen.len() < 60 {
            seen.extend(res.chunk().await.unwrap().expect("more events"));
        }
        assert!(seen.starts_with(b"event 0\nevent 1\n"));
        // Dropped in the middle: the stream alone is given up.
        drop(res);
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(PEERS.with(|p| p.borrow().len()), 1);
    });
}

#[test]
fn the_trailers_of_a_streamed_response_are_read_over_http3() {
    run(|| async {
        let (url, client) = served();
        let mut res = client
            .get(&format!("{url}/trailers"))
            .send_streaming()
            .await
            .unwrap();
        assert_eq!(res.version(), Version::Http3);
        assert!(res.trailers().is_none(), "no trailers before the end");
        let mut body = Vec::new();
        while let Some(piece) = res.chunk().await.unwrap() {
            body.extend_from_slice(&piece);
        }
        assert_eq!(body, b"body");
        let trailers = res.trailers().expect("the server's trailers");
        assert_eq!(trailers.get_str("grpc-status"), Some("0"));
        // The request said it reads them.
        assert_eq!(trailers.get_str("x-te"), Some("trailers"));
        assert_eq!(trailers.len(), 2);
    });
}

#[test]
fn a_streamed_request_body_goes_over_http3_with_prior_knowledge() {
    run(|| async {
        let (url, client) = served();
        let (request, body) = client.post(&format!("{url}/echo")).streamed_body();
        body.send("piece").await.unwrap();
        drop(body);
        let res = request.send().await.unwrap();
        assert_eq!((res.version(), res.body()), (Version::Http3, &b"piece"[..]));
        assert_eq!(PEERS.with(|p| p.borrow().len()), 1);
    });
}

#[test]
fn preconnect_opens_the_quic_connection_requests_then_use() {
    run(|| async {
        let (url, client) = served();
        assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http3);
        // Again: the connection is there.
        assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http3);
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.version(), Version::Http3);
        // One connection for both, and nothing tried over TCP.
        assert_eq!(PEERS.with(|p| p.borrow().len()), 1);
    });
}

/// What a scripted server sends first: its control stream with SETTINGS.
async fn control(conn: &Connection) -> SendStream {
    let mut control = conn.open_uni().await.unwrap();
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    control.write_all(&out).await.unwrap();
    control
}

/// The next request on `conn`, read to its end: the stream to answer on.
async fn request(conn: &Connection) -> SendStream {
    let (send, mut recv) = conn.accept_bi().await.unwrap();
    recv.read_to_end(1 << 20).await.unwrap();
    send
}

/// Answers every request on one connection with what `answer` gives for
/// the request's number, counted from 0; `None` resets the stream with
/// H3_REQUEST_REJECTED.
fn scripted(endpoint: Endpoint, answer: impl Fn(usize) -> Option<Vec<u8>> + 'static) {
    drop(giong::spawn(async move {
        let conn = endpoint.accept().await.unwrap();
        let _control = control(&conn).await;
        let mut n = 0;
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let _ = recv.read_to_end(1 << 20).await;
            match answer(n) {
                Some(bytes) => {
                    let _ = send.write_all(&bytes).await;
                    let _ = send.finish();
                }
                None => send.reset(0x10b),
            }
            n += 1;
        }
    }));
}

#[test]
fn interim_responses_trailers_and_unknown_frames_are_read_past() {
    run(|| async {
        let (endpoint, url, client) = pair();
        scripted(endpoint, |_| {
            let mut out = headers(Some(103), &[("link", "</style.css>; rel=preload")]);
            // A frame of a type nobody knows, between the others.
            Header::write(&mut out, 0x21, 3);
            out.extend_from_slice(b"abc");
            out.extend(headers(Some(200), &[("content-length", "9")]));
            out.extend(data(b"the "));
            out.extend(data(b""));
            out.extend(data(b"body!"));
            out.extend(headers(None, &[("x-checksum", "1")]));
            Some(out)
        });
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.body(), b"the body!");
        assert_eq!(res.header("x-checksum"), None);
    });
}

#[test]
fn a_request_the_server_rejected_unprocessed_is_sent_again() {
    run(|| async {
        let (endpoint, url, client) = pair();
        scripted(endpoint, |n| {
            (n >= 2).then(|| {
                let mut out = headers(Some(200), &[]);
                out.extend(data(n.to_string().as_bytes()));
                out
            })
        });
        // Whatever its method: nothing of it was processed.
        let res = client
            .post(&format!("{url}/"))
            .body("once")
            .send()
            .await
            .unwrap();
        assert_eq!(res.body(), b"2");
    });
}

/// A server that rejects its first request with H3_REQUEST_REJECTED,
/// before or after reading it to its end, then answers the next with the
/// length of its body. Says how many requests it took so far.
fn rejects_first(endpoint: Endpoint, read_first: bool) -> Rc<Cell<u32>> {
    let requests = Rc::new(Cell::new(0));
    let took = requests.clone();
    drop(giong::spawn(async move {
        let conn = endpoint.accept().await.unwrap();
        let _control = control(&conn).await;
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        took.set(1);
        if read_first {
            let _ = recv.read_to_end(1 << 20).await;
        }
        send.reset(0x10b);
        recv.stop(0x10b);
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            took.set(took.get() + 1);
            let bytes = recv.read_to_end(1 << 20).await.unwrap_or_default();
            // The HEADERS frame, then the body's DATA frames.
            let mut rest = &bytes[..];
            let mut len = 0;
            while let Some((kind, a)) = frame::read_varint(rest) {
                let (n, b) = frame::read_varint(&rest[a..]).unwrap();
                if kind == kind::DATA {
                    len += n;
                }
                rest = &rest[a + b + n as usize..];
            }
            let mut out = headers(Some(200), &[]);
            out.extend(data(len.to_string().as_bytes()));
            let _ = send.write_all(&out).await;
            let _ = send.finish();
        }
    }));
    requests
}

#[test]
fn a_streamed_request_rejected_before_its_body_was_taken_is_sent_again() {
    run(|| async {
        let (endpoint, url, client) = pair();
        let requests = rejects_first(endpoint, false);
        let (request, body) = client.post(&format!("{url}/")).streamed_body();
        let producer = giong::spawn(async move {
            // After the client met the rejection, for it sends the request
            // again: the source is still whole.
            while requests.get() < 2 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            body.send("abc").await.unwrap();
        });
        let res = request.send().await.unwrap();
        producer.await.unwrap();
        assert_eq!(res.body(), b"3");
    });
}

#[test]
fn a_streamed_request_rejected_after_its_body_was_taken_is_not_sent_again() {
    run(|| async {
        let (endpoint, url, client) = pair();
        rejects_first(endpoint, true);
        let (request, body) = client.post(&format!("{url}/")).streamed_body();
        body.send("abc").await.unwrap();
        drop(body);
        let err = request.send().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed, "{err}");
        assert!(err.to_string().contains("not sent again"), "{err}");
    });
}

/// The requests a server got: the streams to answer on and to read from.
type Requests = Rc<RefCell<Vec<(SendStream, RecvStream)>>>;

/// A server with small windows (four bodies it does not read fill the
/// connection's) that sends the head of an answer at once, and the end after
/// it if `whole`. The rest is the test's: it says nothing of the body, not
/// that it will not read it either (STOP_SENDING). And a client for it.
fn answers_at_once(whole: bool) -> (String, Client, Requests) {
    answers_with(whole, 64 << 10, 256 << 10)
}

/// The same with these windows, a stream's and the connection's.
fn answers_with(whole: bool, stream: u32, connection: u32) -> (String, Client, Requests) {
    let (server_tls, client_tls) = tls();
    let transport = giong_quic::TransportConfig::default().windows(stream, connection);
    let config = ServerConfig::new(server_tls).unwrap().transport(transport);
    let endpoint = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let url = format!("https://{}/", endpoint.local_addr().unwrap());
    let client = Client::builder()
        .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap())
        .timeout(Duration::from_secs(20))
        .build();
    let requests = Requests::default();
    let taken = requests.clone();
    drop(giong::spawn(async move {
        let conn = endpoint.accept().await.unwrap();
        let _control = control(&conn).await;
        while let Ok((mut send, recv)) = conn.accept_bi().await {
            let _ = send.write_all(&headers(Some(200), &[])).await;
            if whole {
                let _ = send.finish();
            }
            taken.borrow_mut().push((send, recv));
        }
    }));
    (url, client, requests)
}

/// The next request of [`answers_at_once`], once it is there.
async fn taken(requests: &Requests) -> (SendStream, RecvStream) {
    loop {
        if let Some(request) = requests.borrow_mut().pop() {
            return request;
        }
        giong::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The bodies of the first `count` requests were reset with `code`.
async fn bodies_reset(requests: &Requests, count: usize, code: u64) {
    let mut requests = requests.take();
    assert!(requests.len() >= count, "{} requests", requests.len());
    for (_, body) in &mut requests[..count] {
        let end = body.read_to_end(2 << 20).await.map(|b| b.len());
        let end = end.expect_err("a body that came whole");
        assert_eq!(giong_quic::reset_code(&end), Some(code), "{end}");
    }
}

/// Until it is let go, what is left of such a body holds the connection's
/// window, and a request after them waits. Reset with H3_NO_ERROR: their
/// requests were answered, not cancelled.
#[test]
fn bodies_in_memory_that_an_answered_server_never_reads_are_let_go() {
    run(|| async {
        let (url, client, requests) = answers_at_once(true);
        let post = || giong::spawn(client.post(&url).body(vec![7; 1 << 20]).send());
        let posts = [post(), post(), post(), post()];
        while requests.borrow().len() < 4 {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        let res = client.get(&url).send().await.unwrap();
        assert_eq!(res.status(), 200);
        for post in posts {
            assert_eq!(post.await.unwrap().unwrap().status(), 200);
        }
        bodies_reset(&requests, 4, 0x100).await;
    });
}

/// The same for streamed bodies, whose producers are told. While the
/// program holds the responses, the bodies go on.
#[test]
fn streamed_bodies_that_an_answered_server_never_reads_are_let_go() {
    run(|| async {
        let (url, client, requests) = answers_at_once(true);
        let mut kept = Vec::new();
        for _ in 0..4 {
            let (request, body) = client.post(&url).streamed_body();
            let mut res = request.send_streaming().await.unwrap();
            assert!(res.chunk().await.unwrap().is_none());
            // The server has room for the first piece, not for the second.
            body.send(vec![7; 1000]).await.unwrap();
            body.send(vec![7; 1 << 20]).await.unwrap();
            kept.push((res, body));
        }
        giong::time::sleep(Duration::from_millis(1500)).await;
        assert!(kept.iter().all(|(_, body)| !body.is_closed()));
        let producers: Vec<_> = kept.into_iter().map(|(_, body)| body).collect();
        let res = client.get(&url).send().await.unwrap();
        assert_eq!(res.status(), 200);
        for body in producers {
            let told = async { while body.send(vec![7; 1000]).await.is_ok() {} };
            let told = giong::time::timeout(Duration::from_secs(10), told).await;
            told.expect("the producer was not told");
        }
        bodies_reset(&requests, 4, 0x100).await;
    });
}

/// `send` holds the program back until a body in memory is out, as slow as
/// the server may read it: bodies sent one after the other do not pile up.
/// What ends one is how long the server takes nothing, not how long it takes
/// for the whole: here half as long again as it may take nothing.
#[test]
fn a_response_is_over_once_the_body_in_memory_is_out() {
    run(|| async {
        let (url, client, requests) = answers_at_once(true);
        let read = Rc::new(Cell::new(0));
        let (request, so_far) = (client.post(&url).body(vec![7; 1 << 20]), read.clone());
        let sent = giong::spawn(async move {
            let res = request.send().await;
            (res.unwrap().status(), so_far.get())
        });
        let (_answer, mut body) = taken(&requests).await;
        let mut next = 0;
        while let Some(piece) = body.read().await.unwrap() {
            read.set(read.get() + piece.len());
            if read.get() > next {
                next += 64 << 10;
                giong::time::sleep(Duration::from_millis(100)).await;
            }
        }
        assert!(read.get() > 1 << 20, "{read:?}");
        let (status, before) = sent.await.unwrap();
        assert_eq!(status, 200);
        // All but what the stream's window has room for.
        assert!(before >= (1 << 20) - (64 << 10), "{before}");
    });
}

/// The head and the pieces of the response are given out as they come, its end
/// once the body is out. Asking for it again and again starts nothing anew, not
/// the time of a server that takes nothing either.
#[test]
fn the_end_of_a_response_waits_for_the_body_in_memory() {
    for reads in [true, false] {
        run(|| async move {
            let (url, client, requests) = answers_at_once(false);
            let request = client.post(&url).body(vec![7; 1 << 20]);
            let mut res = request.send_streaming().await.unwrap();
            let (mut answer, mut body) = taken(&requests).await;
            answer.write_all(&data(b"piece")).await.unwrap();
            answer.finish().unwrap();
            assert_eq!(res.chunk().await.unwrap().unwrap(), b"piece");
            let mut asked = 0;
            loop {
                let soon = Duration::from_millis(300);
                if let Ok(end) = giong::time::timeout(soon, res.chunk()).await {
                    assert_eq!(end.unwrap(), None);
                    break;
                }
                asked += 1;
                assert!(asked < 10, "read: {reads}");
                if reads {
                    assert!(body.read_to_end(2 << 20).await.unwrap().len() > 1 << 20);
                }
            }
            assert!(asked > 0, "read: {reads}");
            if !reads {
                requests.borrow_mut().push((answer, body));
                bodies_reset(&requests, 1, 0x100).await;
            }
        });
    }
}

/// The wait for the body is part of `send`, which has a timeout, and over when
/// the server says that it wants no more of it, with any code: it has answered.
#[test]
fn a_wait_for_the_body_ends_with_the_request_and_at_the_servers_word() {
    run(|| async {
        let (url, client, requests) = answers_at_once(true);
        client.preconnect(&url).await.unwrap();
        let request = client.post(&url).body(vec![7; 1 << 20]);
        let err = request.timeout(Duration::from_millis(500)).send().await;
        let err = err.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout, "{err}");
        bodies_reset(&requests, 1, 0x10c).await;

        let sent = giong::spawn(client.post(&url).body(vec![7; 1 << 20]).send());
        let (_answer, mut body) = taken(&requests).await;
        body.stop(0);
        let sent = giong::time::timeout(Duration::from_millis(500), sent).await;
        let res = sent.expect("a wait after STOP_SENDING").unwrap();
        assert_eq!(res.unwrap().status(), 200);
    });
}

/// A way to `server` that takes `rate` bytes a second, for `slow` after its
/// first datagram, and any number then. Back it has no limit. What a sleep
/// that ended late cost, it makes up for: macOS wakes a thread late by up to
/// the length of its sleep, a tenth of a second at 13 KiB/s.
fn slow_link(server: SocketAddr, rate: u32, slow: Duration) -> SocketAddr {
    let bind = || Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (front, back) = (bind(), bind());
    let addr = front.local_addr().unwrap();
    let client = Arc::new(Mutex::new(None));
    let (from, to, seen) = (front.clone(), back.clone(), client.clone());
    std::thread::spawn(move || {
        let mut buf = [0; 65536];
        let mut first = None;
        // When it is to have taken all that it was given.
        let mut free = Instant::now();
        let late = Duration::from_millis(250);
        while let Ok((n, peer)) = from.recv_from(&mut buf) {
            *seen.lock().unwrap() = Some(peer);
            let now = Instant::now();
            if now - *first.get_or_insert(now) < slow {
                free = free.max(now - late) + Duration::from_secs(n as u64) / rate;
                std::thread::sleep(free.saturating_duration_since(now));
            }
            let _ = to.send_to(&buf[..n], server);
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0; 65536];
        while let Ok((n, _)) = back.recv_from(&mut buf) {
            if let Some(peer) = *client.lock().unwrap() {
                let _ = front.send_to(&buf[..n], peer);
            }
        }
    });
    addr
}

/// The windows open in steps, an eighth of 256 KiB here. A link that takes
/// two and a half seconds for one, longer than the server may take nothing,
/// does not cost the body: it is on its way all the time. Nor do two of them,
/// longer together than a busy connection may take for one.
#[test]
fn a_body_goes_out_whole_over_a_slow_link() {
    run(|| async {
        let (url, client, requests) = answers_with(true, 256 << 10, 256 << 10);
        let server = url["https://".len()..url.len() - 1].parse().unwrap();
        let link = slow_link(server, 13 << 10, Duration::from_secs(8));
        let request = client.post(&format!("https://{link}/"));
        let sent = giong::spawn(request.body(vec![7; 400 << 10]).send());
        let (_answer, mut body) = taken(&requests).await;
        let read = body.read_to_end(1 << 20).await.unwrap().len();
        assert!(read > 400 << 10, "{read}");
        assert_eq!(sent.await.unwrap().unwrap().status(), 200);
    });
}

/// What goes out may be all for other requests: a body that is never read is
/// let go beside them too, after four times as long (twelve outside of tests).
#[test]
fn a_body_never_read_is_let_go_on_a_busy_connection() {
    run(|| async {
        let (url, client, requests) = answers_at_once(true);
        let started = Instant::now();
        let sent = giong::spawn(client.post(&url).body(vec![7; 1 << 20]).send());
        let unread = taken(&requests).await;
        while !sent.is_finished() {
            let other = giong::spawn(client.post(&url).body(vec![7; 32 << 10]).send());
            let (_answer, mut body) = taken(&requests).await;
            body.read_to_end(64 << 10).await.unwrap();
            assert_eq!(other.await.unwrap().unwrap().status(), 200);
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        let took = started.elapsed();
        assert!(took > Duration::from_secs(3), "{took:?}");
        // Not after its timeout, 20 seconds.
        assert_eq!(sent.await.unwrap().unwrap().status(), 200);
        requests.borrow_mut().push(unread);
        bodies_reset(&requests, 1, 0x100).await;
    });
}

/// The time in which the producer has nothing to send does not count.
#[test]
fn a_streamed_body_may_pause_after_its_response_is_read_and_dropped() {
    run(|| async {
        let (url, client, requests) = answers_at_once(true);
        let (request, body) = client.post(&url).streamed_body();
        let mut res = request.send_streaming().await.unwrap();
        assert!(res.chunk().await.unwrap().is_none());
        drop(res);
        for piece in ["one", "two"] {
            body.send(piece).await.unwrap();
            giong::time::sleep(Duration::from_millis(1500)).await;
        }
        body.send("three").await.unwrap();
        drop(body);
        let (_answer, mut recv) = requests.take().remove(0);
        let sent = recv.read_to_end(1000).await.unwrap();
        let expected = [data(b"one"), data(b"two"), data(b"three")].concat();
        assert!(sent.ends_with(&expected), "{sent:?}");
    });
}

/// A response that failed, or whose next piece did not come in time, takes
/// the request's body with it at once, also while the program keeps it.
#[test]
fn a_response_that_fails_ends_the_body_of_its_request() {
    for streamed in [false, true] {
        run(|| async move {
            let (url, client, requests) = answers_at_once(false);
            let mut kept = Vec::new();
            for expected in [ErrorKind::Timeout, ErrorKind::Closed, ErrorKind::Protocol] {
                let request = client.post(&url).timeout(Duration::from_secs(1));
                let (request, body) = if streamed {
                    let (request, body) = request.streamed_body();
                    (request, Some(body))
                } else {
                    (request.body(vec![7; 1 << 20]), None)
                };
                let mut res = request.send_streaming().await.unwrap();
                let (mut answer, recv) = requests.borrow_mut().pop().unwrap();
                match expected {
                    ErrorKind::Closed => answer.reset(0x102),
                    // Trailers with a status.
                    ErrorKind::Protocol => {
                        let trailers = headers(Some(200), &[]);
                        answer.write_all(&trailers).await.unwrap();
                    }
                    _ => {}
                }
                let err = res.chunk().await.unwrap_err();
                assert_eq!(err.kind(), expected, "{err}");
                requests.borrow_mut().push((answer, recv));
                bodies_reset(&requests, 1, 0x10c).await;
                assert!(body.as_ref().map_or(true, |body| body.is_closed()));
                kept.push((res, body));
            }
        });
    }
}

/// A server that stops the body of its first request with `code` (and does
/// not reset its own side, which RFC 9114 asks of one that rejects or cancels
/// a request), and answers it with a 413 after `answer`, if that is given. It
/// reads the next requests and answers them. Counts the requests.
fn stops_first(endpoint: Endpoint, code: u32, answer: Option<Duration>) -> Rc<Cell<usize>> {
    let requests = Rc::new(Cell::new(0));
    let count = requests.clone();
    drop(giong::spawn(async move {
        let conn = endpoint.accept().await.unwrap();
        let _control = control(&conn).await;
        let (mut first, mut recv) = conn.accept_bi().await.unwrap();
        count.set(1);
        recv.stop(code);
        if let Some(after) = answer {
            giong::time::sleep(after).await;
            let _ = first.write_all(&headers(Some(413), &[])).await;
            let _ = first.finish();
        }
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            count.set(count.get() + 1);
            recv.read_to_end(4 << 20).await.unwrap();
            send.write_all(&headers(Some(200), &[])).await.unwrap();
            send.finish().unwrap();
        }
    }));
    requests
}

/// The status, or the error, of a request whose body, too large to be out
/// before the server says something, meets [`stops_first`]; and how many
/// requests that took. A streamed body begins with the second.
async fn stopped(
    streamed: bool,
    code: u32,
    answer: Option<Duration>,
) -> (Result<u16, super::Error>, usize) {
    let (endpoint, url, client) = pair();
    let requests = stops_first(endpoint, code, answer);
    let request = client.post(&format!("{url}/"));
    let sent = if streamed {
        let (request, body) = request.streamed_body();
        let count = requests.clone();
        let producer = giong::spawn(async move {
            while count.get() < 2 {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            body.send(vec![7; 2 << 20]).await.unwrap();
        });
        let sent = request.send().await;
        drop(producer);
        sent
    } else {
        request.body(vec![7; 2 << 20]).send().await
    };
    (sent.map(|res| res.status()), requests.get())
}

/// H3_REQUEST_REJECTED says that nothing of the request was processed.
#[test]
fn a_request_whose_body_the_server_rejects_is_sent_again() {
    for streamed in [false, true] {
        run(|| async move {
            let (status, requests) = stopped(streamed, 0x10b, None).await;
            assert_eq!((status.unwrap(), requests), (200, 2), "{streamed}");
        });
    }
}

/// A server that stops a body with another error may answer all the same
/// (one that drops the body it does not want, with an error code of its QUIC
/// library, then sends its 413), and is waited for, but not for long.
#[test]
fn a_server_that_stops_a_body_with_an_error_has_a_while_to_answer() {
    for streamed in [false, true] {
        run(|| async move {
            let soon = Some(Duration::from_millis(100));
            let (status, requests) = stopped(streamed, 0, soon).await;
            assert_eq!((status.unwrap(), requests), (413, 1), "{streamed}");
            let (status, requests) = stopped(streamed, 0x10c, None).await;
            let err = status.unwrap_err();
            assert_eq!((err.kind(), requests), (ErrorKind::Closed, 1), "{err}");
            assert!(err.to_string().contains("error code 0x10c"), "{err}");
        });
    }
}

/// With H3_NO_ERROR the answer is certain, and may take its time.
#[test]
fn a_server_that_wants_no_more_of_a_body_has_time_to_answer() {
    for streamed in [false, true] {
        run(|| async move {
            let late = Some(Duration::from_millis(1500));
            let (status, requests) = stopped(streamed, 0x100, late).await;
            assert_eq!((status.unwrap(), requests), (413, 1), "{streamed}");
        });
    }
}

/// The producer of a streamed one hears of it at once, not when the answer
/// comes, also when it has not begun.
#[test]
fn a_producer_whose_body_is_not_wanted_is_told_before_the_answer() {
    run(|| async {
        let (endpoint, url, client) = pair();
        let requests = stops_first(endpoint, 0x100, Some(Duration::from_millis(1500)));
        let (request, body) = client.post(&format!("{url}/")).streamed_body();
        let answered = Rc::new(Cell::new(false));
        let after = answered.clone();
        let producer = giong::spawn(async move {
            while requests.get() == 0 {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            giong::time::sleep(Duration::from_millis(200)).await;
            assert!(body.send("first").await.is_err());
            assert!(!after.get(), "told after the answer");
        });
        let res = request.send().await.unwrap();
        answered.set(true);
        assert_eq!(res.status(), 413);
        producer.await.unwrap();
    });
}

/// Checked here and not at a server: neither QUIC engine shows what a stream
/// is reset with once its reader has asked to stop.
#[test]
fn a_request_the_server_has_its_answer_for_is_not_cancelled() {
    for (unsent, code) in [
        (Unsent::Stopped(0x100), Code::NoError),
        (Unsent::NotTaken, Code::NoError),
        (Unsent::Stopped(0x10b), Code::RequestCancelled),
        (Unsent::Stopped(0), Code::RequestCancelled),
        (Unsent::Aborted, Code::RequestCancelled),
        (Unsent::Lost, Code::RequestCancelled),
    ] {
        assert_eq!(unsent.code(), code, "{unsent:?}");
    }
}

#[test]
fn a_reset_stream_fails_its_request_alone() {
    run(|| async {
        let (endpoint, url, client) = pair();
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            let _control = control(&conn).await;
            // H3_INTERNAL_ERROR, then an answer.
            request(&conn).await.reset(0x102);
            let mut send = request(&conn).await;
            send.write_all(&headers(Some(200), &[])).await.unwrap();
            send.finish().unwrap();
            let _ = conn.accept_bi().await;
        }));
        let error = client.get(&format!("{url}/")).send().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Closed, "{error}");
        assert!(error.to_string().contains("0x102"), "{error}");
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
    });
}

#[test]
fn a_malformed_response_fails_its_request_alone() {
    run(|| async {
        let (endpoint, url, client) = pair();
        scripted(endpoint, |n| {
            Some(match n {
                // An uppercase field name.
                0 => headers(Some(200), &[("X-Loud", "1")]),
                // No :status.
                1 => headers(None, &[("server", "x")]),
                // 101 does not exist in HTTP/3.
                2 => headers(Some(101), &[]),
                // More body than content-length says, and less.
                3 => {
                    let mut out = headers(Some(200), &[("content-length", "3")]);
                    out.extend(data(b"four"));
                    out
                }
                4 => {
                    let mut out = headers(Some(200), &[("content-length", "5")]);
                    out.extend(data(b"four"));
                    out
                }
                // Trailers with a pseudo-header field.
                5 => {
                    let mut out = headers(Some(200), &[]);
                    out.extend(headers(Some(200), &[]));
                    out
                }
                // A body where there cannot be one.
                6 => {
                    let mut out = headers(Some(204), &[]);
                    out.extend(data(b"x"));
                    out
                }
                // 1xx answers for ever.
                7 => {
                    let mut out = Vec::new();
                    for _ in 0..33 {
                        out.extend(headers(Some(100), &[]));
                    }
                    out.extend(headers(Some(200), &[]));
                    out
                }
                // As many as are allowed.
                8 => {
                    let mut out = Vec::new();
                    for _ in 0..32 {
                        out.extend(headers(Some(103), &[("link", "</a.css>")]));
                    }
                    out.extend(headers(Some(200), &[]));
                    out
                }
                _ => headers(Some(200), &[]),
            })
        });
        for n in 0..8 {
            let error = client.get(&format!("{url}/")).send().await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Protocol, "{n}: {error}");
        }
        // The connection outlived them all.
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
    });
}

/// Bytes the client sent on a unidirectional stream of type `kind`, as
/// they arrive.
type Heard = Rc<RefCell<Vec<u8>>>;

/// Reads the client's next unidirectional stream of type `kind` into
/// `heard`, for as long as it lasts.
fn listen(conn: Rc<Connection>, kind: u8, heard: Heard) {
    drop(giong::spawn(async move {
        loop {
            let Ok(mut stream) = conn.accept_uni().await else {
                return;
            };
            let mut first = Vec::new();
            while first.is_empty() {
                match stream.read().await {
                    Ok(Some(piece)) => first.extend_from_slice(&piece),
                    _ => break,
                }
            }
            if first.first() != Some(&kind) {
                // The client's control stream: kept so that it stays open.
                drop(giong::spawn(async move {
                    while let Ok(Some(_)) = stream.read().await {}
                }));
                continue;
            }
            heard.borrow_mut().extend_from_slice(&first[1..]);
            while let Ok(Some(piece)) = stream.read().await {
                heard.borrow_mut().extend_from_slice(&piece);
            }
            return;
        }
    }));
}

/// Waits up to two seconds for `heard` to hold `len` bytes.
async fn heard_len(heard: &Heard, len: usize) {
    for _ in 0..400 {
        if heard.borrow().len() >= len {
            return;
        }
        giong::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What a server's encoder stream says to fill a table of 4096 bytes:
/// Set Dynamic Table Capacity 4096, `server: giong` (a name of the static
/// table, index 92) and `x-tag: dyn` (a literal name).
const SERVER_INSERTS: &[u8] = b"\x02\x3f\xe1\x1f\xff\x1d\x05giong\x45x-tag\x03dyn";

/// A response head that refers to both [`SERVER_INSERTS`] entries:
/// Required Insert Count 2 (encoded 3 for a table of 4096 bytes), Base 2,
/// `:status 200` (static index 25), then relative indexes 1 and 0.
fn dynamic_response() -> Vec<u8> {
    let block = [0x03, 0x00, 0xd9, 0x81, 0x80];
    let mut out = Vec::new();
    Header::write(&mut out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
    out
}

/// A server that answers one request with [`dynamic_response`], after
/// `skip` others, sending [`SERVER_INSERTS`] before it or, when `late`,
/// 50 ms after it. Records the client's SETTINGS frame in `settings` and
/// what the client's decoder stream says in `decoder`.
fn dynamic_server(endpoint: Endpoint, skip: usize, late: bool, settings: Heard, decoder: Heard) {
    drop(giong::spawn(async move {
        let conn = Rc::new(endpoint.accept().await.unwrap());
        let _control = control(&conn).await;
        // The client's control stream comes first, then its decoder stream.
        let mut stream = conn.accept_uni().await.unwrap();
        while settings.borrow().len() < 13 {
            let Ok(Some(piece)) = stream.read().await else {
                break;
            };
            settings.borrow_mut().extend_from_slice(&piece);
        }
        listen(conn.clone(), 0x03, decoder);
        let mut encoder = conn.open_uni().await.unwrap();
        if !late {
            encoder.write_all(SERVER_INSERTS).await.unwrap();
        }
        let mut skipped = Vec::new();
        for _ in 0..skip {
            skipped.push(conn.accept_bi().await.unwrap());
        }
        let mut send = request(&conn).await;
        send.write_all(&dynamic_response()).await.unwrap();
        send.finish().unwrap();
        if late {
            giong::time::sleep(Duration::from_millis(50)).await;
            encoder.write_all(SERVER_INSERTS).await.unwrap();
        }
        answer_until_closed(&conn, &Told::default()).await;
        drop((stream, encoder));
    }));
}

#[test]
fn a_server_may_use_the_dynamic_table_the_client_allows() {
    for late in [false, true] {
        run(|| async move {
            let (endpoint, url, client) = pair_with(|b| b.qpack_table_size(4096));
            let (settings, decoder) = (Heard::default(), Heard::default());
            dynamic_server(endpoint, 0, late, settings.clone(), decoder.clone());
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.status(), 200);
            assert_eq!(res.header("server"), Some("giong"));
            assert_eq!(res.header("x-tag"), Some("dyn"));
            // The control stream type, then SETTINGS: a field section of up
            // to 64 KiB, a table of 4096 bytes, 16 blocked streams.
            assert_eq!(
                settings.borrow()[..13],
                [0x00, 0x04, 0x0a, 0x06, 0x80, 0x01, 0x00, 0x00, 0x01, 0x50, 0x00, 0x07, 0x10]
            );
            // Insert Count Increment 2 (in one instruction or two, as the
            // insertions arrived), then Section Acknowledgment of stream 0.
            heard_len(&decoder, 2).await;
            let heard = decoder.borrow().clone();
            assert!(
                heard == [0x02, 0x80] || heard == [0x01, 0x01, 0x80],
                "late {late}: {heard:02x?}"
            );
        });
    }
}

/// What the client's decoder stream says when a request is given up in early
/// data, which the server refuses or takes, and another one answered; the
/// first is given up before the client knows what became of the data, or
/// `after` that.
async fn given_up_in_early_data(refused: bool, after: bool) -> Vec<u8> {
    let (server_tls, client_tls) = tls();
    let mut other_tls = server_tls.clone();
    if refused {
        // It does not know the ticket that the client got from the first.
        other_tls.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
    }
    let url = early_server(server_tls);
    let other = ServerConfig::new(other_tls).unwrap().early_data(true);
    let other = Endpoint::server("127.0.0.1:0".parse().unwrap(), other).unwrap();
    let to = format!("https://{}/", other.local_addr().unwrap());
    let quic = ClientConfig::new(client_tls).unwrap().early_data(true);
    let client = || {
        Client::builder()
            .http3_prior_knowledge(quic.clone())
            .timeout(Duration::from_secs(5))
            .qpack_table_size(4096)
            .build()
    };
    let first = client();
    first.get(&format!("{url}/")).send().await.unwrap();
    drop(first);
    let (settings, decoder) = (Heard::default(), Heard::default());
    dynamic_server(
        other,
        usize::from(!refused),
        false,
        settings,
        decoder.clone(),
    );
    let client = client();
    // The connection opens without an answer from the server. One poll writes
    // the request, before any can come.
    client.preconnect(&to).await.unwrap();
    let mut given_up = Some(Box::pin(client.get(&to).send()));
    poll_fn(|cx| {
        let request = given_up.as_mut().unwrap().as_mut();
        assert!(request.poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    if !after {
        given_up = None;
    }
    let res = client.get(&to).send().await.unwrap();
    assert_eq!((res.status(), res.header("x-tag")), (200, Some("dyn")));
    drop(given_up);
    heard_len(&decoder, if refused { 2 } else { 3 }).await;
    giong::time::sleep(Duration::from_millis(50)).await;
    let heard = decoder.borrow().clone();
    heard
}

/// A server that refuses early data refuses the decoder stream opened in it
/// too, for a request given up. What its encoder waits for later comes all
/// the same, and nothing of the request it never saw, given up before the
/// refusal is known or after: a new request has its stream's number.
#[test]
fn the_decoder_stream_outlives_refused_early_data() {
    for after in [false, true] {
        run(|| async move {
            let heard = given_up_in_early_data(true, after).await;
            assert!(
                heard == [0x02, 0x80] || heard == [0x01, 0x01, 0x80],
                "after {after}: {heard:02x?}"
            );
        });
    }
}

/// A server that took the data saw the request, and its encoder is told that
/// nothing of an answer to it is read: Stream Cancellation of stream 0,
/// beside what it is told of the answer on stream 4.
#[test]
fn a_request_given_up_in_accepted_early_data_is_cancelled_for_the_encoder() {
    for after in [false, true] {
        run(|| async move {
            let mut heard = given_up_in_early_data(false, after).await;
            heard.sort_unstable();
            assert!(
                heard == [0x02, 0x40, 0x84] || heard == [0x01, 0x01, 0x40, 0x84],
                "after {after}: {heard:02x?}"
            );
        });
    }
}

#[test]
fn a_response_given_up_while_it_waits_is_cancelled_for_the_encoder() {
    run(|| async {
        let (endpoint, url, client) = pair_with(|b| b.qpack_table_size(4096));
        let decoder = Heard::default();
        let heard = decoder.clone();
        drop(giong::spawn(async move {
            let conn = Rc::new(endpoint.accept().await.unwrap());
            let _control = control(&conn).await;
            listen(conn.clone(), 0x03, heard);
            // Refers to insertions that never come.
            let mut send = request(&conn).await;
            send.write_all(&dynamic_response()).await.unwrap();
            send.finish().unwrap();
            answer_until_closed(&conn, &Told::default()).await;
        }));
        let error = client
            .get(&format!("{url}/"))
            .timeout(Duration::from_millis(200))
            .send()
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Timeout, "{error}");
        // Stream Cancellation of stream 0, once.
        heard_len(&decoder, 1).await;
        giong::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*decoder.borrow(), [0x40]);
        // The connection goes on: the next request is answered.
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
    });
}

#[test]
fn a_response_head_too_large_to_decode_is_cancelled_for_the_encoder() {
    run(|| async {
        let (endpoint, url, client) = pair_with(|b| b.max_head_size(4096).qpack_table_size(4096));
        let decoder = Heard::default();
        let heard = decoder.clone();
        drop(giong::spawn(async move {
            let conn = Rc::new(endpoint.accept().await.unwrap());
            let _control = control(&conn).await;
            listen(conn.clone(), 0x03, heard);
            let mut send = request(&conn).await;
            let value = "v".repeat(20_000);
            send.write_all(&headers(Some(200), &[("x-large", &value)]))
                .await
                .unwrap();
            send.finish().unwrap();
            answer_until_closed(&conn, &Told::default()).await;
        }));
        let error = client.get(&format!("{url}/")).send().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TooLarge, "{error}");
        heard_len(&decoder, 1).await;
        assert_eq!(*decoder.borrow(), [0x40]);
    });
}

#[test]
fn a_server_that_never_reads_the_decoder_stream_cannot_grow_it() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        // 32 bytes of credit on each stream the client opens: what the
        // client's decoder stream says past that waits, since the server
        // reads none of it.
        let transport = giong_quic::TransportConfig::default().windows(32, 1 << 20);
        let endpoint = Endpoint::server(
            "127.0.0.1:0".parse().unwrap(),
            ServerConfig::new(server_tls).unwrap().transport(transport),
        )
        .unwrap();
        let addr: SocketAddr = endpoint.local_addr().unwrap();
        let client = Client::builder()
            .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap())
            .qpack_table_size(4096)
            .timeout(Duration::from_secs(10))
            .build();
        let told = Told::default();
        let seen = told.clone();
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            let _control = control(&conn).await;
            let mut encoder = conn.open_uni().await.unwrap();
            encoder.write_all(SERVER_INSERTS).await.unwrap();
            // Each Duplicate (000 index(5)) read on its own is one more
            // Insert Count Increment to say: past the cap (64 bytes in
            // tests, 16 KiB otherwise), H3_EXCESSIVE_LOAD (0x107).
            for _ in 0..200 {
                if encoder.write_all(&[0x00]).await.is_err() {
                    break;
                }
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            answer_until_closed(&conn, &told).await;
        }));
        // The request opens the connection; its answer does not matter.
        let _ = client.get(&format!("https://{addr}/")).send().await;
        for _ in 0..400 {
            if !seen.borrow().is_empty() {
                break;
            }
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        let seen = seen.borrow();
        assert!(seen.contains("263"), "{seen}");
    });
}

#[test]
fn a_response_head_larger_than_allowed_is_refused() {
    run(|| async {
        let (endpoint, url, client) = pair_with(|b| b.max_head_size(4096));
        scripted(endpoint, |n| {
            let value = "v".repeat(if n == 0 { 9000 } else { 90 });
            Some(headers(Some(200), &[("x-large", &value)]))
        });
        let error = client.get(&format!("{url}/")).send().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TooLarge, "{error}");
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
    });
}

/// What the server learns when the client closes the connection on it.
type Told = Rc<RefCell<String>>;

/// Answers requests on `conn` with 200 until the connection ends, and
/// notes how it ended.
async fn answer_until_closed(conn: &Connection, told: &Told) {
    loop {
        match conn.accept_bi().await {
            Ok((mut send, mut recv)) => {
                let _ = recv.read_to_end(1 << 20).await;
                let _ = send.write_all(&headers(Some(200), &[])).await;
                let _ = send.finish();
            }
            Err(e) => {
                *told.borrow_mut() = e.to_string();
                return;
            }
        }
    }
}

/// A server whose answer to the first request breaks the protocol in a
/// way that ends the connection: the request fails, the server is told
/// why with `code`, and the next request gets a new connection.
fn broken_response(code: u32, answer: Vec<u8>) {
    run(|| async move {
        let (endpoint, url, client) = pair();
        let told = Told::default();
        let seen = told.clone();
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            let _control = control(&conn).await;
            let mut send = request(&conn).await;
            let _ = send.write_all(&answer).await;
            let _ = send.finish();
            answer_until_closed(&conn, &told).await;
            let conn = endpoint.accept().await.unwrap();
            let _control = control(&conn).await;
            answer_until_closed(&conn, &Told::default()).await;
        }));
        let error = client.get(&format!("{url}/")).send().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Protocol, "{code}: {error}");
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        let seen = seen.borrow();
        assert!(seen.contains(&code.to_string()), "{code}: {seen}");
    });
}

#[test]
fn a_response_that_breaks_the_protocol_closes_the_connection_with_its_code() {
    // DATA before the head: H3_FRAME_UNEXPECTED (0x105 = 261).
    broken_response(261, data(b"early"));
    // A frame of HTTP/2 that HTTP/3 does not have (PING).
    let mut ping = Vec::new();
    Header::write(&mut ping, 0x06, 8);
    ping.extend_from_slice(&[0; 8]);
    broken_response(261, ping);
    // A control frame on a request stream.
    let mut settings = Vec::new();
    Settings::write_frame(&mut settings, 1 << 20, 0);
    broken_response(261, settings);
    // A stream that ends inside a frame: H3_FRAME_ERROR (0x106 = 262).
    let mut cut = headers(Some(200), &[("server", "x")]);
    cut.truncate(cut.len() - 2);
    broken_response(262, cut);
    // A field section that needs a dynamic table:
    // QPACK_DECOMPRESSION_FAILED (0x200 = 512).
    let mut qpack = Vec::new();
    Header::write(&mut qpack, kind::HEADERS, 3);
    qpack.extend_from_slice(&[0x02, 0x00, 0x80]);
    broken_response(512, qpack);
    // PUSH_PROMISE, when no push was allowed: H3_ID_ERROR (0x108 = 264).
    let mut push = Vec::new();
    Header::write(&mut push, kind::PUSH_PROMISE, 3);
    push.extend_from_slice(&[0x00, 0x00, 0x00]);
    broken_response(264, push);
}

/// A server that breaks the protocol on a unidirectional stream it opens
/// with `bytes` (after its control stream when `with_control`): the
/// client closes the connection with `code` and goes on with a new one.
fn broken_stream(code: u32, with_control: bool, bytes: Vec<u8>) {
    run(|| async move {
        let (endpoint, url, client) = pair();
        let told = Told::default();
        let seen = told.clone();
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            let _control = if with_control {
                Some(control(&conn).await)
            } else {
                None
            };
            let mut stream = conn.open_uni().await.unwrap();
            stream.write_all(&bytes).await.unwrap();
            answer_until_closed(&conn, &told).await;
            drop(stream);
            let conn = endpoint.accept().await.unwrap();
            let _control = control(&conn).await;
            answer_until_closed(&conn, &Told::default()).await;
        }));
        // The request that is under way when the connection closes may
        // fail; those after it get the new connection.
        for _ in 0..200 {
            let _ = client.get(&format!("{url}/")).send().await;
            if !seen.borrow().is_empty() {
                break;
            }
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            seen.borrow().contains(&code.to_string()),
            "{code}: {}",
            seen.borrow()
        );
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
    });
}

fn goaway(id: u64) -> Vec<u8> {
    let mut out = Vec::new();
    frame::write_goaway(&mut out, id);
    out
}

#[test]
fn a_server_stream_that_breaks_the_protocol_closes_the_connection_with_its_code() {
    // A control stream that does not start with SETTINGS:
    // H3_MISSING_SETTINGS (0x10a = 266).
    let mut out = vec![0x00];
    out.extend(goaway(0));
    broken_stream(266, false, out);
    // A second control stream: H3_STREAM_CREATION_ERROR (0x103 = 259).
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    broken_stream(259, true, out);
    // SETTINGS twice: H3_FRAME_UNEXPECTED (0x105 = 261).
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    Settings::write_frame(&mut out, 1 << 20, 0);
    broken_stream(261, false, out);
    // A setting of HTTP/2: H3_SETTINGS_ERROR (0x109 = 265).
    let mut out = vec![0x00];
    Header::write(&mut out, kind::SETTINGS, 2);
    out.extend_from_slice(&[0x02, 0x00]);
    broken_stream(265, false, out);
    // MAX_PUSH_ID from a server: H3_FRAME_UNEXPECTED.
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    Header::write(&mut out, kind::MAX_PUSH_ID, 1);
    out.push(0x01);
    broken_stream(261, false, out);
    // GOAWAY going up, and one that names no request stream: H3_ID_ERROR
    // (0x108 = 264).
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    out.extend(goaway(400));
    out.extend(goaway(404));
    broken_stream(264, false, out);
    let mut out = vec![0x00];
    Settings::write_frame(&mut out, 1 << 20, 0);
    out.extend(goaway(3));
    broken_stream(264, false, out);
    // A push stream, when no push was allowed: H3_ID_ERROR.
    broken_stream(264, true, vec![0x01, 0x00]);
    // The QPACK encoder stream filling a table that does not exist:
    // QPACK_ENCODER_STREAM_ERROR (0x201 = 513).
    broken_stream(513, true, vec![0x02, 0x3f, 0xe1, 0x1f]);
}

#[test]
fn what_a_server_may_do_on_its_other_streams_is_accepted() {
    run(|| async {
        let (endpoint, url, client) = pair();
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            let mut control = control(&conn).await;
            // An unknown frame on the control stream.
            let mut out = Vec::new();
            Header::write(&mut out, 0x21, 3);
            out.extend_from_slice(b"abc");
            control.write_all(&out).await.unwrap();
            // The QPACK streams, saying what remains legal without a table.
            let mut encoder = conn.open_uni().await.unwrap();
            encoder.write_all(&[0x02, 0x20]).await.unwrap();
            let mut decoder = conn.open_uni().await.unwrap();
            decoder.write_all(&[0x03]).await.unwrap();
            // A stream of a type nobody knows.
            let mut unknown = conn.open_uni().await.unwrap();
            unknown.write_all(&[0x21, 1, 2, 3]).await.unwrap();
            answer_until_closed(&conn, &Told::default()).await;
        }));
        for _ in 0..5 {
            giong::time::sleep(Duration::from_millis(10)).await;
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.status(), 200);
        }
    });
}

#[test]
fn a_server_that_goes_away_gets_no_more_requests_on_that_connection() {
    run(|| async {
        let (endpoint, url, client) = pair();
        let connections = Rc::new(RefCell::new(0));
        let count = connections.clone();
        drop(giong::spawn(async move {
            loop {
                let conn = endpoint.accept().await.unwrap();
                *count.borrow_mut() += 1;
                let first = *count.borrow() == 1;
                drop(giong::spawn(async move {
                    let mut control = control(&conn).await;
                    if first {
                        // The first request is answered, then no more:
                        // GOAWAY names the next stream.
                        let mut send = request(&conn).await;
                        control.write_all(&goaway(4)).await.unwrap();
                        send.write_all(&headers(Some(200), &[])).await.unwrap();
                        send.finish().unwrap();
                    }
                    answer_until_closed(&conn, &Told::default()).await;
                }));
            }
        }));
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        giong::time::sleep(Duration::from_millis(50)).await;
        for _ in 0..3 {
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.status(), 200);
        }
        assert_eq!(*connections.borrow(), 2);
    });
}

#[test]
fn a_server_that_does_not_answer_is_a_connect_error_in_time() {
    run(|| async {
        // A UDP port nothing speaks QUIC on.
        let silent = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let (_, client_tls) = tls();
        let client = Client::builder()
            .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap())
            .connect_timeout(Duration::from_millis(300))
            .build();
        let started = std::time::Instant::now();
        let error = client
            .get(&format!("https://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(
            matches!(error.kind(), ErrorKind::Connect | ErrorKind::Timeout),
            "{error}"
        );
        assert!(error.to_string().contains("HTTP/3"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3));
    });
}

#[test]
fn http_urls_and_other_clients_stay_on_tcp() {
    run(|| async {
        // Prior knowledge of HTTP/3 is about https: a plain URL is HTTP/1.1.
        let (_, client_tls) = tls();
        let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(giong::spawn(async move {
            Server::new().serve(listener, App1).await
        }));
        let client = Client::builder()
            .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap())
            .build();
        let res = client.get(&format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(res.version(), Version::Http11);
    });
}

struct App1;

impl Handler for App1 {
    async fn call(&self, _: Request) -> Response {
        Response::text("over TCP")
    }
}

#[test]
fn a_client_that_is_dropped_closes_its_connections() {
    run(|| async {
        let (endpoint, url, client) = pair();
        let told = Told::default();
        let seen = told.clone();
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            let _control = control(&conn).await;
            answer_until_closed(&conn, &told).await;
        }));
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        // A response still being read keeps its connection.
        let streaming = client
            .get(&format!("{url}/"))
            .send_streaming()
            .await
            .unwrap();
        drop(client);
        giong::time::sleep(Duration::from_millis(50)).await;
        assert!(seen.borrow().is_empty(), "{}", seen.borrow());
        drop(streaming);
        for _ in 0..200 {
            if !seen.borrow().is_empty() {
                break;
            }
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        // H3_NO_ERROR (0x100 = 256).
        assert!(seen.borrow().contains("256"), "{}", seen.borrow());
    });
}

/// A request has a connection opened that others wait for, and its capability
/// grants refuse it: that says nothing about the server. The others may be
/// under other grants and are not told, and an alternative is as good as it
/// was.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_refusal_by_a_grant_is_kept_for_nobody() {
    use super::{Alternative, Error, Gate, H3Opening, H3Slot, H3State};
    use giong::grant::{check, Effect, Grant};
    use std::io;
    use std::time::Instant;

    run(|| async {
        let (endpoint, url, client) = pair();
        drop(giong::spawn(async move {
            Server::new().serve_h3(endpoint, App).await
        }));
        let url = format!("{url}/");
        let origin = super::Url::parse(&url).unwrap().origin();
        let nothing = Grant::builder("nothing").build().unwrap();
        let ask = async { check(Effect::connect(([192, 0, 2, 1], 443).into())) };
        let refusal = nothing.scope(|| ask).await.unwrap_err();
        let failure = io::ErrorKind::ConnectionRefused.into();
        for (e, told) in [(failure, true), (refusal, false)] {
            let opening = H3Opening {
                client: client.clone(),
                origin: origin.clone(),
                only: None,
                gate: Rc::new(Gate::default()),
            };
            let slot = H3Slot {
                only: None,
                state: H3State::Opening(opening.gate.clone()),
            };
            let origins = &client.shared.h3.origins;
            origins.borrow_mut().insert(origin.clone(), vec![slot]);
            let mut waits = Box::pin(client.get(&url).send());
            assert!(polled_once(&mut waits).await);
            opening.ended(Err(Error::io(ErrorKind::Connect, "cannot connect", e)));
            // Not told, it has a connection opened itself.
            assert_eq!(waits.await.is_err(), told);
        }

        let quic = &client.shared.config.http3.as_ref().unwrap().quic;
        let origin = super::Url::parse("https://service.test/").unwrap().origin();
        let refused = nothing.scope(|| async { Ok::<_, io::Error>(Client::new()) });
        let nowhere = Some((Vec::new(), Duration::ZERO));
        let clients = [
            (refused.await.unwrap(), None, false),
            (Client::new(), nowhere, true),
        ];
        for (client, leads, broken) in clients {
            let known = Alternative {
                port: 443,
                until: Instant::now() + Duration::from_secs(60),
                broken_until: None,
            };
            let alternatives = &client.shared.h3.alternatives;
            alternatives.borrow_mut().insert(origin.clone(), known);
            let within = Duration::from_secs(20);
            let opened = client.h3_open_usable(quic, &origin, 443, within, leads);
            let e = opened.await.map(drop).unwrap_err();
            assert_eq!(giong::grant::is_refusal(&e), !broken, "{e}");
            let until = alternatives.borrow()[&origin].broken_until;
            assert_eq!(until.is_some(), broken);
        }
    });
}

/// Finding HTTP/3 through `Alt-Svc`: the origin is an HTTPS server over
/// TCP that says where its HTTP/3 is.
#[cfg(feature = "tls")]
mod alt_svc {
    use super::*;
    use crate::client::ALTERNATIVE_TIMEOUT;
    use giong_tls::{Certificates, TlsAcceptor, TlsConnector};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// An HTTPS server over TCP whose responses carry `alt_svc(port)` as
    /// their `Alt-Svc`, with `Server::serve_h3` behind `port`; and a client
    /// that follows what the origin advertises. The client keeps its default
    /// connect timeout, far above [`ALTERNATIVE_TIMEOUT`]: a short one would
    /// also be the limit of the connects that must succeed, and those take
    /// ten times as long on a crowded machine as on a quiet one.
    fn origin(alt_svc: impl Fn(u16) -> String + 'static, h3: bool) -> (String, Client) {
        let serve = |endpoint| {
            drop(giong::spawn(async move {
                Server::new().serve_h3(endpoint, App).await
            }))
        };
        let (url, client) = origin_with(alt_svc, h3.then_some(serve));
        (url, client.build())
    }

    /// The same with another server behind the port, or none.
    fn origin_with(
        alt_svc: impl Fn(u16) -> String + 'static,
        h3: Option<impl FnOnce(Endpoint)>,
    ) -> (String, ClientBuilder) {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let (pem, key_pem) = (cert.cert.pem(), cert.key_pair.serialize_pem());
        let der = cert.cert.der().clone();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let mut server_tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key.into())
            .unwrap();
        server_tls.alpn_protocols = vec![b"h3".to_vec()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der).unwrap();
        let mut client_tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![b"h3".to_vec()];

        // HTTP/3 on a UDP port, or a UDP port where nothing answers.
        let udp_port = if let Some(serve) = h3 {
            let endpoint = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(server_tls).unwrap(),
            )
            .unwrap();
            let port = endpoint.local_addr().unwrap().port();
            serve(endpoint);
            port
        } else {
            let silent = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = silent.local_addr().unwrap().port();
            std::mem::forget(silent);
            port
        };
        let acceptor = TlsAcceptor::with_certificates(
            &Certificates::from_pem(pem.as_bytes(), key_pem.as_bytes()).unwrap(),
        )
        .unwrap();
        let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let value = alt_svc(udp_port);
        drop(giong::spawn(async move {
            let handler = move |req: Request| {
                let value = value.clone();
                async move {
                    Response::text("over TCP")
                        .header("alt-svc", value)
                        .header("x-length", req.body().len().to_string())
                }
            };
            Server::new().serve_tls(listener, acceptor, handler).await
        }));
        let client = Client::builder()
            .tls(TlsConnector::with_root_pem(pem.as_bytes()).unwrap())
            .http3(ClientConfig::new(client_tls).unwrap());
        (format!("https://{addr}"), client)
    }

    #[test]
    fn an_origin_that_advertises_http3_gets_its_next_requests_over_it() {
        run(|| async {
            let (url, client) = origin(|port| format!("h3=\":{port}\"; ma=60"), true);
            // The first request has only TCP to go over.
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            assert_eq!(res.text().unwrap(), "over TCP");
            for _ in 0..3 {
                let res = client.get(&format!("{url}/")).send().await.unwrap();
                assert_eq!(res.version(), Version::Http3);
                assert_eq!(res.text().unwrap(), "hello over HTTP/3");
                // The origin is the one the URL names, whatever the port
                // HTTP/3 is on.
                assert_eq!(res.header("x-host"), Some(&url["https://".len()..]));
            }
            // The origin takes it back: TCP again.
            let res = client.get(&format!("{url}/clear")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http3);
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
        });
    }

    #[test]
    fn an_alternative_that_does_not_answer_costs_one_short_wait() {
        run(|| async {
            let (url, client) = origin(|port| format!("h3=\":{port}\""), false);
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            // The request that tries the alternative waits for it, then
            // goes over TCP.
            let started = std::time::Instant::now();
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            let waited = started.elapsed();
            assert!(
                waited >= ALTERNATIVE_TIMEOUT && waited < 2 * ALTERNATIVE_TIMEOUT,
                "{waited:?}"
            );
            // Those after it do not try again, though the origin goes on
            // advertising.
            let started = std::time::Instant::now();
            for _ in 0..5 {
                let res = client.get(&format!("{url}/")).send().await.unwrap();
                assert_eq!(res.version(), Version::Http2);
            }
            let took = started.elapsed();
            assert!(took < ALTERNATIVE_TIMEOUT, "{took:?}");
        });
    }

    /// A server that answers one request over HTTP/3 and stops: it closes the
    /// connection under the next one, or says that it goes away and rejects
    /// it, and takes no other connection.
    fn stops(endpoint: Endpoint, rejects: bool) {
        drop(giong::spawn(async move {
            let conn = endpoint.accept().await.unwrap();
            drop(endpoint);
            let mut control = control(&conn).await;
            let mut send = request(&conn).await;
            send.write_all(&headers(Some(200), &[])).await.unwrap();
            send.finish().unwrap();
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                if !rejects {
                    return conn.close(0x100, b"");
                }
                // What comes after it is on the way already.
                let _ = control.write_all(&goaway(4)).await;
                send.reset(0x10b);
                recv.stop(0x10b);
            }
        }));
    }

    #[test]
    fn a_request_that_http3_leaves_unanswered_goes_over_tcp() {
        run(|| async {
            for rejects in [false, true] {
                let known = || async move {
                    let serve = move |endpoint| stops(endpoint, rejects);
                    let (url, client) =
                        origin_with(|port| format!("h3=\":{port}\"; ma=60"), Some(serve));
                    let (url, client) = (format!("{url}/"), client.build());
                    for version in [Version::Http2, Version::Http3] {
                        let res = client.get(&url).send().await.unwrap();
                        assert_eq!(res.version(), version);
                    }
                    (url, client)
                };
                let answered = |res: crate::client::Response, length| {
                    assert_eq!(res.version(), Version::Http2);
                    assert_eq!(res.header("x-length"), Some(length));
                };
                let (url, client) = known().await;
                answered(client.get(&url).send().await.unwrap(), "0");
                if !rejects {
                    continue;
                }
                // Nothing of it was processed: whatever its method, and with
                // its body, one written meanwhile too.
                let (url, client) = known().await;
                answered(client.post(&url).body("once").send().await.unwrap(), "4");
                let (url, client) = known().await;
                let (request, body) = client.post(&url).streamed_body();
                let writes = giong::spawn(async move {
                    // Once HTTP/3 is given up: nothing was taken before.
                    let gone = |a: &super::super::Alternative| a.broken_until.is_some();
                    let known = &client.shared.h3.alternatives;
                    while !known.borrow().values().any(gone) {
                        giong::time::sleep(Duration::from_millis(1)).await;
                    }
                    body.send("in pieces").await.unwrap();
                });
                answered(request.send().await.unwrap(), "9");
                writes.await.unwrap();
            }
        });
    }

    #[test]
    fn preconnect_takes_a_known_alternative_or_falls_back_to_tcp() {
        run(|| async {
            let (url, client) = origin(|port| format!("h3=\":{port}\"; ma=60"), true);
            // Nothing known yet: TCP.
            assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http2);
            client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http3);

            // An alternative that does not answer: TCP, after one short wait.
            let (url, client) = origin(|port| format!("h3=\":{port}\""), false);
            client.get(&format!("{url}/")).send().await.unwrap();
            let started = std::time::Instant::now();
            assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http2);
            let waited = started.elapsed();
            assert!(waited < 2 * ALTERNATIVE_TIMEOUT, "{waited:?}");
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
        });
    }

    #[test]
    fn a_new_advertisement_replaces_the_old_one() {
        run(|| async {
            let (url, client) = origin(|port| format!("h3=\":{port}\"; ma=60"), true);
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            // A value that does not parse, once its lines are joined,
            // changes nothing.
            let res = client
                .get(&format!("{url}/two-lines"))
                .send()
                .await
                .unwrap();
            assert_eq!(res.version(), Version::Http3);
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http3);
            // A valid one without HTTP/3 takes it back (RFC 7838 section 3).
            let res = client.get(&format!("{url}/h2-only")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http3);
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
        });
    }

    #[test]
    fn a_burst_to_an_alternative_that_does_not_answer_waits_once() {
        run(|| async {
            let (url, client) = origin(|port| format!("h3=\":{port}\""), false);
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            // All at once: one tries the alternative, the others wait for
            // it and go over TCP with it, not each after the other.
            let started = std::time::Instant::now();
            let tasks: Vec<_> = (0..8)
                .map(|_| {
                    let (client, url) = (client.clone(), format!("{url}/"));
                    giong::spawn(async move { client.get(&url).send().await.unwrap().version() })
                })
                .collect();
            for task in tasks {
                assert_eq!(task.await.unwrap(), Version::Http2);
            }
            let waited = started.elapsed();
            assert!(waited < 2 * ALTERNATIVE_TIMEOUT, "{waited:?}");
        });
    }

    /// A UDP relay to `server` that drops everything once `cut` is set.
    fn relay(server: std::net::SocketAddr, cut: Arc<AtomicBool>) -> u16 {
        use std::net::UdpSocket;
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let port = front.local_addr().unwrap().port();
        let client = Arc::new(std::sync::Mutex::new(None));
        {
            let (front, back, client, cut) =
                (front.clone(), back.clone(), client.clone(), cut.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 65536];
                while let Ok((n, from)) = front.recv_from(&mut buf) {
                    *client.lock().unwrap() = Some(from);
                    if !cut.load(Ordering::Relaxed) {
                        let _ = back.send_to(&buf[..n], server);
                    }
                }
            });
        }
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok((n, _)) = back.recv_from(&mut buf) {
                let to = *client.lock().unwrap();
                if let (Some(to), false) = (to, cut.load(Ordering::Relaxed)) {
                    let _ = front.send_to(&buf[..n], to);
                }
            }
        });
        port
    }

    #[test]
    fn a_ticket_does_not_commit_requests_to_an_alternative_that_no_longer_answers() {
        run(|| async {
            let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
            let (pem, key_pem) = (cert.cert.pem(), cert.key_pair.serialize_pem());
            let der = cert.cert.der().clone();
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
            let mut server_tls = rustls::ServerConfig::builder_with_provider(provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![der.clone()], key.into())
                .unwrap();
            server_tls.alpn_protocols = vec![b"h3".to_vec()];
            let mut roots = rustls::RootCertStore::empty();
            roots.add(der).unwrap();
            let mut client_tls = rustls::ClientConfig::builder_with_provider(provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            client_tls.alpn_protocols = vec![b"h3".to_vec()];

            let endpoint = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(server_tls).unwrap().early_data(true),
            )
            .unwrap();
            let cut = Arc::new(AtomicBool::new(false));
            let port = relay(endpoint.local_addr().unwrap(), cut.clone());
            drop(giong::spawn(async move {
                Server::new().serve_h3(endpoint, App).await
            }));
            let acceptor = TlsAcceptor::with_certificates(
                &Certificates::from_pem(pem.as_bytes(), key_pem.as_bytes()).unwrap(),
            )
            .unwrap();
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("https://{}", listener.local_addr().unwrap());
            let value = format!("h3=\":{port}\"; ma=60");
            drop(giong::spawn(async move {
                let handler = move |_: Request| {
                    let value = value.clone();
                    async move { Response::text("over TCP").header("alt-svc", value) }
                };
                Server::new().serve_tls(listener, acceptor, handler).await
            }));
            // Clients that share their tickets.
            let quic = ClientConfig::new(client_tls).unwrap().early_data(true);
            let client = || {
                Client::builder()
                    .tls(TlsConnector::with_root_pem(pem.as_bytes()).unwrap())
                    .http3(quic.clone())
                    .timeout(Duration::from_secs(20))
                    .build()
            };
            // The first leaves a ticket behind.
            let first = client();
            for version in [Version::Http2, Version::Http3, Version::Http3] {
                let res = first.get(&format!("{url}/")).send().await.unwrap();
                assert_eq!(res.version(), version);
            }
            // UDP goes dark. The next client has a ticket, so it could
            // send at once in 0-RTT; it waits for an answer instead, and
            // goes over TCP when none comes.
            cut.store(true, Ordering::Relaxed);
            let second = client();
            let res = second.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            let started = std::time::Instant::now();
            let res = second.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http2);
            let waited = started.elapsed();
            assert!(waited < 2 * ALTERNATIVE_TIMEOUT, "{waited:?}");
        });
    }

    #[test]
    fn an_alternative_on_another_host_is_not_followed() {
        run(|| async {
            let (url, client) = origin(|port| format!("h3=\"127.0.0.1:{port}\""), true);
            for _ in 0..3 {
                let res = client.get(&format!("{url}/")).send().await.unwrap();
                assert_eq!(res.version(), Version::Http2);
            }
        });
    }

    #[test]
    fn prior_knowledge_does_not_wait_for_an_advertisement() {
        run(|| async {
            let (endpoint, url, client) = pair();
            drop(giong::spawn(async move {
                Server::new().serve_h3(endpoint, App).await
            }));
            let res = client.get(&format!("{url}/")).send().await.unwrap();
            assert_eq!(res.version(), Version::Http3);
        });
    }
}

/// Requests to servers that do what `source` says, a new server and a
/// new client for each seed; gives how many were answered and how many
/// failed.
async fn against_hostile_servers<S: Source>(source: impl Fn(u64) -> S) -> (usize, usize) {
    let (mut answered, mut failed) = (0, 0);
    for seed in 1..=120u64 {
        let (endpoint, url, client) = pair();
        let mut src = source(seed);
        let mut fork = src.fork();
        let server = giong::spawn(async move {
            while let Some(conn) = endpoint.accept().await {
                drop(giong::spawn(serve(conn, fork.fork())));
            }
        });
        for _ in 0..4 {
            // Some one after another, some at once.
            let mut tasks = Vec::new();
            for _ in 0..1 + src.below(6) {
                let (client, url) = (client.clone(), format!("{url}/"));
                tasks.push(giong::spawn(async move { ask(&client, &url).await }));
            }
            for task in tasks {
                match task.await {
                    Ok(true) => answered += 1,
                    Ok(false) => failed += 1,
                    Err(_) => panic!("seed {seed}: a request panicked"),
                }
            }
        }
        drop(client);
        server.abort();
    }
    (answered, failed)
}

#[test]
fn a_hostile_server_neither_hangs_nor_fools_the_client() {
    run(|| async {
        let (answered, failed) =
            against_hostile_servers(|seed| Seeded(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15))).await;
        // Both happen, or the test checks nothing.
        assert!(answered > 300, "{answered} answered, {failed} failed");
        assert!(failed > 50, "{answered} answered, {failed} failed");
    });
}

/// The same from bytes, as the `h3_client` fuzz target reads them.
#[test]
fn a_hostile_server_made_of_fuzz_data_neither_hangs_nor_fools_the_client() {
    run(|| async {
        let (answered, failed) = against_hostile_servers(|seed| {
            let mut rng = Seeded(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            Data::new(&rng.bytes(400))
        })
        .await;
        assert!(answered > 300, "{answered} answered, {failed} failed");
        assert!(failed > 50, "{answered} answered, {failed} failed");
    });
}

/// A dead first address (`localhost` resolving to ::1 first while the
/// server listens on 127.0.0.1, as on Windows) costs one attempt delay,
/// not a share of the connect timeout: the next address starts alongside.
#[test]
fn a_dead_first_address_costs_one_attempt_delay() {
    run(|| async {
        let (server_tls, client_tls) = tls();
        let endpoint = Endpoint::server(
            "127.0.0.1:0".parse().unwrap(),
            ServerConfig::new(server_tls).unwrap(),
        )
        .unwrap();
        let addr: SocketAddr = endpoint.local_addr().unwrap();
        drop(giong::spawn(async move {
            Server::new().serve_h3(endpoint, App).await
        }));
        let client = Client::builder()
            .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap())
            .connect_timeout(Duration::from_secs(10))
            .build();
        let url = format!("https://{addr}");
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let quic = client.shared.config.http3.as_ref().unwrap().quic.clone();
        let origin = super::url::Url::parse(&url).unwrap().origin();
        for addrs in [
            vec![dead.local_addr().unwrap(), addr],
            vec![dead.local_addr().unwrap(), dead.local_addr().unwrap(), addr],
        ] {
            let started = std::time::Instant::now();
            let conn = giong::time::timeout(
                Duration::from_secs(4),
                client.h3_open_any(&quic, &origin, &addrs),
            )
            .await
            .expect("a dead address held the others back")
            .expect("no address answered");
            assert!(conn.is_open());
            // One delay per dead address before the live one, plus the
            // handshake; serial shares of 10 s took 5 s and 6.7 s here.
            let took = started.elapsed();
            assert!(took < Duration::from_secs(2), "{took:?} for {addrs:?}");
        }
        // Every address dead: the last error, once every attempt failed or
        // the caller's timeout passes.
        let all_dead = [dead.local_addr().unwrap()];
        let gave_up = giong::time::timeout(
            Duration::from_millis(600),
            client.h3_open_any(&quic, &origin, &all_dead),
        )
        .await;
        assert!(gave_up.is_err(), "a dead address answered");
        assert!(client.h3_open_any(&quic, &origin, &[]).await.is_err());
    });
}

/// With prior knowledge and a ticket, a connection opens before any packet
/// comes back: a host whose first address does not answer still gets its
/// next one tried.
#[test]
fn a_dead_first_address_does_not_hide_the_next_one_with_a_ticket() {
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
        let client = Client::builder()
            .http3_prior_knowledge(ClientConfig::new(client_tls).unwrap().early_data(true))
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(10))
            .build();
        let url = format!("https://{addr}");
        // A first request leaves a ticket behind.
        let res = client.get(&format!("{url}/")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        giong::time::sleep(Duration::from_millis(100)).await;
        // An address where nothing answers, listed first.
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addrs = [dead.local_addr().unwrap(), addr];
        let quic = client.shared.config.http3.as_ref().unwrap().quic.clone();
        let origin = super::url::Url::parse(&url).unwrap().origin();
        let conn = giong::time::timeout(
            Duration::from_secs(3),
            client.h3_open_any(&quic, &origin, &addrs),
        )
        .await
        .expect("the addresses took too long")
        .expect("no address answered");
        giong::time::timeout(Duration::from_secs(1), conn.handshake())
            .await
            .expect("the connection is to the address that does not answer");
        assert!(conn.is_open());
    });
}

/// Polls `fut` once and keeps it, as a `select!` that turns to something else
/// does: returns whether it is still pending.
async fn polled_once<F: Future + Unpin>(fut: &mut F) -> bool {
    poll_fn(|cx| Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx).is_pending())).await
}

/// As over HTTP/2: the first request has the connection opened that all
/// others wait for, and may not be polled again.
#[test]
fn a_first_request_that_is_not_polled_again_holds_up_no_other() {
    run(|| async {
        let (url, client) = served();
        let url = format!("{url}/");
        let mut first = Box::pin(client.get(&url).send());
        assert!(polled_once(&mut first).await);
        for _ in 0..3 {
            let other = client.get(&url).send().await.unwrap();
            assert_eq!(other.version(), Version::Http3);
        }
        // It was not given up.
        assert_eq!(first.await.unwrap().version(), Version::Http3);
        assert_eq!(PEERS.with(|p| p.borrow().len()), 1);
    });
}

/// As over HTTP/2: what is being opened belongs to those who wait for it.
#[test]
fn an_opening_goes_on_while_a_request_waits_for_it() {
    run(|| async {
        let (endpoint, url, client) = pair();
        let url = format!("{url}/");
        let opening = |client: &Client| {
            let origins = client.shared.h3.origins.borrow();
            let slot = origins.values().flatten().next();
            slot.map(|slot| Rc::as_ptr(slot.opening().expect("nobody accepts yet")))
        };
        let mut waiting: Vec<_> = (0..3).map(|_| Box::pin(client.get(&url).send())).collect();
        for request in &mut waiting {
            assert!(polled_once(request).await);
        }
        let begun = opening(&client).expect("a connection is being opened");
        let last = waiting.pop().unwrap();
        drop(waiting);
        assert_eq!(opening(&client), Some(begun), "one waits for it");
        drop(last);
        assert_eq!(opening(&client), None, "nobody waits for it");

        // The next one has another opened.
        drop(giong::spawn(async move {
            Server::new().serve_h3(endpoint, App).await
        }));
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.version(), Version::Http3);
    });
}

/// As over HTTP/2: the endpoint and the connection serve every task, so the
/// budget of the request that needed them first pays for none of them, and
/// holds up nobody when it is used up.
#[test]
fn a_connection_is_outside_the_budget_of_the_request_that_opened_it() {
    use giong::budget::{Budget, Limits};
    run(|| async {
        let (url, client) = served();
        let tenant = Budget::new("tenant", Limits::new().tasks(1).io(1));
        let (opens, to) = (client.clone(), format!("{url}/"));
        let first = tenant.spawn(async move { opens.get(&to).send().await });
        giong::time::timeout(Duration::from_secs(20), first.await)
            .await
            .expect("reading holds the only I/O slot, and writing waits for it")
            .unwrap()
            .unwrap();
        assert_eq!(tenant.stats().tasks.used, 0, "{:?}", tenant.stats());

        // The tenant's only I/O slot goes to a write that nobody reads.
        let (stream, _unread) = giong::net::UnixStream::pair().unwrap();
        let stuck = tenant.spawn(async move { stream.write_all(vec![0; 64 << 20]).await.0 });
        let stuck = stuck.await;
        while tenant.stats().io.used == 0 {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        let response = client.get(&format!("{url}/slow")).send().await.unwrap();
        assert_eq!(response.text().unwrap(), "slow");
        stuck.abort();
    });
}
