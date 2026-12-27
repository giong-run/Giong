//! `Server::max_queue_delay` with several servers on one worker: the
//! shortest delay counts of those that are still there, not of those that
//! were.

use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::net::{TcpListener, TcpStream};
use giong::time::{sleep, timeout};
use giong_http::{Request, Response, Server};

/// Both far above what work waits on a busy machine: nothing is refused here.
const SHORT: Duration = Duration::from_secs(10);
const LONG: Duration = Duration::from_secs(20);

/// What only a hang reaches.
const LIMIT: Duration = Duration::from_secs(20);

async fn ok(_: Request) -> Response {
    Response::text("ok")
}

/// The delay this worker goes by now, as giong-mcp's `sources` shows it.
fn target() -> Option<Duration> {
    let sources = giong::observe::snapshot().sources;
    let mut stats = sources
        .iter()
        .filter(|source| source.kind == "giong-http overload control")
        .flat_map(|source| &source.stats);
    let (_, us) = stats.find(|(name, _)| *name == "target_us")?;
    Some(Duration::from_micros(*us))
}

/// Waits until this worker goes by `delay`: a connection ends a moment after
/// its client has closed it.
async fn target_becomes(delay: Duration) {
    let start = Instant::now();
    while target() != Some(delay) {
        assert!(start.elapsed() < LIMIT, "still {:?}", target());
        sleep(Duration::from_millis(5)).await;
    }
}

/// Listens, and connects to that.
async fn connect() -> (TcpListener, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).await;
    (listener, client.unwrap())
}

/// Sends a request and reads its answer; the connection stays open.
async fn served(client: &TcpStream) {
    let request = b"GET / HTTP/1.1\r\nHost: t\r\n\r\n".to_vec();
    client.write_all(request).await.0.unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\nok") {
        let more = timeout(LIMIT, client.recv()).await.unwrap().unwrap();
        assert!(!more.is_empty(), "{}", String::from_utf8_lossy(&answer));
        answer.extend_from_slice(&more);
    }
    assert!(answer.starts_with(b"HTTP/1.1 200 "));
}

/// A server on a connection of its own, as a plugin may have one, that has
/// ended.
#[test]
fn a_server_that_has_ended_counts_no_more() {
    giong::block_on(async {
        let (listener, service) = connect().await;
        let _service = giong::spawn(async move {
            Server::new()
                .max_queue_delay(LONG)
                .serve(listener, ok)
                .await;
        });
        served(&service).await;
        assert_eq!(target(), Some(LONG));

        let (listener, plugin) = connect().await;
        let stream = listener.accept().await.unwrap();
        let ends = giong::spawn(async move {
            let server = Server::new().max_queue_delay(SHORT);
            server.serve_connection(stream, Rc::new(ok)).await;
        });
        served(&plugin).await;
        served(&service).await;
        assert_eq!(target(), Some(SHORT), "the shortest of the two");
        drop(plugin);
        timeout(LIMIT, ends).await.unwrap().unwrap();
        served(&service).await;
        target_becomes(LONG).await;
    });
}

/// A server whose accept loop has ended goes on serving the connections it
/// has: it counts until the last one is closed, also while they are parked.
#[test]
fn a_server_counts_while_it_has_a_connection() {
    for park in [Duration::ZERO, Duration::from_millis(1)] {
        giong::block_on(async {
            let (listener, long) = connect().await;
            let _long = giong::spawn(async move {
                Server::new()
                    .max_queue_delay(LONG)
                    .park_idle_after(Duration::ZERO)
                    .serve(listener, ok)
                    .await;
            });
            served(&long).await;

            let (listener, short) = connect().await;
            let accepts = giong::spawn(async move {
                Server::new()
                    .max_queue_delay(SHORT)
                    .park_idle_after(park)
                    .serve(listener, ok)
                    .await;
            });
            served(&short).await;
            assert_eq!(target(), Some(SHORT));
            let tasks = giong::observe::snapshot().tasks;
            accepts.abort();
            assert!(timeout(LIMIT, accepts).await.unwrap().is_err());
            if !park.is_zero() {
                // Its task and that of the accept loop.
                let start = Instant::now();
                while giong::observe::snapshot().tasks > tasks - 2 {
                    assert!(start.elapsed() < LIMIT, "the connection never parked");
                    sleep(Duration::from_millis(5)).await;
                }
            }
            served(&long).await;
            assert_eq!(target(), Some(SHORT), "it can still get a request");
            served(&short).await;
            assert_eq!(target(), Some(SHORT));

            drop(short);
            target_becomes(LONG).await;
            served(&long).await;
        });
    }
}

/// HTTP/2 and HTTP/3 connections are ones of a server like any other.
#[cfg(all(feature = "client", feature = "http3"))]
#[test]
fn a_server_counts_while_it_has_a_connection_of_a_later_version() {
    use giong_http::client::Client;
    for http3 in [false, true] {
        giong::block_on(async {
            let (listener, long) = connect().await;
            let _long = giong::spawn(async move {
                let server = Server::new().max_queue_delay(LONG);
                server.serve(listener, ok).await;
            });
            served(&long).await;

            // With parking, what it needs to park counts already.
            let server = Server::new()
                .max_queue_delay(SHORT)
                .park_idle_after(Duration::ZERO);
            let (accepts, client, url) = if http3 {
                let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
                let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
                let h3: &[&[u8]] = &[b"h3"];
                let config = giong_quic::ServerConfig::from_pem(pem.as_bytes(), key.as_bytes());
                let any = "127.0.0.1:0".parse().unwrap();
                let endpoint = giong_quic::Endpoint::server(any, config.unwrap().alpn(h3)).unwrap();
                let port = endpoint.local_addr().unwrap().port();
                let trust = giong_quic::ClientConfig::with_root_pem(pem.as_bytes());
                (
                    giong::spawn(async move { server.serve_h3(endpoint, ok).await }),
                    Client::builder().http3_prior_knowledge(trust.unwrap().alpn(h3)),
                    format!("https://localhost:{port}/"),
                )
            } else {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                (
                    giong::spawn(async move { server.serve(listener, ok).await }),
                    Client::builder().http2_prior_knowledge(true),
                    format!("http://{addr}/"),
                )
            };
            let client = client.build();
            assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
            assert_eq!(target(), Some(SHORT));
            accepts.abort();
            assert!(timeout(LIMIT, accepts).await.unwrap().is_err());
            // Nobody accepts another connection: this is the one it has.
            assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
            served(&long).await;
            assert_eq!(target(), Some(SHORT), "HTTP/3: {http3}");
            drop(client);
            target_becomes(LONG).await;
        });
    }
}

/// Taking connections over from an older process ends with the accept loop
/// that does it, too.
#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
#[test]
fn a_server_with_a_handoff_path_that_has_ended_counts_no_more() {
    let name = format!("giong-queue-delay-{}.sock", std::process::id());
    let path = std::env::temp_dir().join(name);
    let server = Server::new().max_queue_delay(SHORT).handoff_path(&path);
    giong::block_on(async {
        let (listener, long) = connect().await;
        let _long = giong::spawn(async move {
            let server = Server::new().max_queue_delay(LONG);
            server.serve(listener, ok).await;
        });
        served(&long).await;

        let (listener, short) = connect().await;
        let accepts = giong::spawn(async move { server.serve(listener, ok).await });
        served(&short).await;
        assert_eq!(target(), Some(SHORT));
        accepts.abort();
        drop(short);
        target_becomes(LONG).await;
    });
    let _ = std::fs::remove_file(&path);
}

/// The state of a thread's first runtime is not that of its second: the task
/// that measures ended with the first.
#[test]
fn the_next_runtime_on_a_thread_measures_too() {
    for round in ["first", "second"] {
        giong::block_on(async {
            let (listener, client) = connect().await;
            let _server = giong::spawn(async move {
                Server::new()
                    .max_queue_delay(SHORT)
                    .serve(listener, ok)
                    .await;
            });
            served(&client).await;
            assert_eq!(target(), Some(SHORT), "in the {round} runtime");
        });
    }
}
