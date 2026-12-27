//! `Client::websocket` against giong's own server, plain and over TLS, with
//! and without permessage-deflate, and against a server that is not
//! giong's (tokio-tungstenite, on Tokio in another thread); through an HTTP
//! proxy; and a WebSocket that tasks of several budgets send on.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use giong::budget::{Budget, Limits};
use giong::net::{TcpListener, TcpStream, UnixStream};
use giong::time::timeout;
use giong_http::client::{Client, ErrorKind, Proxy};
use giong_http::websocket::{self, CloseCode, Compression, Config, Frame, Message, WebSocket};
use giong_http::{Request, Response, Server};
use giong_tls::{Certificates, TlsAcceptor, TlsConnector};

/// The idle timeout of `/quiet`: a ping after half of it.
const QUIET: Duration = Duration::from_secs(2);

async fn echo(ws: WebSocket) {
    while let Ok(Some(msg)) = ws.recv().await {
        if ws.send(msg).await.is_err() {
            break;
        }
    }
}

async fn handler(req: Request) -> Response {
    let cfg = match req.path() {
        "/shared" => Config::new().compression(Compression::Shared),
        "/dedicated" => Config::new().compression(Compression::Dedicated),
        "/quiet" => Config::new().idle_timeout(QUIET),
        "/proto" => Config::new().protocols(["b", "a"]),
        "/nope" => return Response::new(403),
        _ => Config::new(),
    };
    websocket::upgrade(&req, &cfg.max_message_size(4 << 20), echo)
}

fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    giong::spawn(async move { Server::new().serve(listener, handler).await });
    port
}

fn serve_tls() -> (u16, String) {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert, key) = (key.cert.pem(), key.key_pair.serialize_pem());
    let acceptor = TlsAcceptor::with_certificates(
        &Certificates::from_pem(cert.as_bytes(), key.as_bytes()).unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    giong::spawn(async move { Server::new().serve_tls(listener, acceptor, handler).await });
    (port, cert)
}

async fn round_trips(ws: &WebSocket) {
    ws.send("hello").await.unwrap();
    assert_eq!(
        ws.recv().await.unwrap(),
        Some(Message::Text("hello".into()))
    );
    let json = r#"{"id": 1, "user": "someone", "text": "hello hello hello"}"#.repeat(40);
    for _ in 0..20 {
        ws.send(json.as_str()).await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), Some(Message::Text(json.clone())));
    }
    let big: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
    ws.send(big.clone()).await.unwrap();
    assert_eq!(ws.recv().await.unwrap(), Some(Message::Binary(big)));
    ws.close(CloseCode::NORMAL, "bye").await.unwrap();
    assert_eq!(ws.recv().await.unwrap(), None);
    assert_eq!(ws.close_frame().unwrap().code, CloseCode::NORMAL);
    assert!(ws.send("late").await.is_err());
}

#[test]
fn giong_to_giong_plain_shared_and_dedicated() {
    giong::block_on(async {
        let port = serve();
        for (path, mode) in [
            ("/", Compression::Off),
            ("/shared", Compression::Shared),
            ("/dedicated", Compression::Dedicated),
            ("/dedicated", Compression::Shared),
            ("/shared", Compression::Dedicated),
        ] {
            let ws = Client::new()
                .websocket(&format!("ws://127.0.0.1:{port}{path}"))
                .config(Config::new().compression(mode).max_message_size(4 << 20))
                .connect()
                .await
                .unwrap();
            round_trips(&ws).await;
        }
    });
}

#[test]
fn giong_to_giong_over_tls() {
    giong::block_on(async {
        let (port, cert) = serve_tls();
        let client = Client::builder()
            .tls(TlsConnector::with_root_pem(cert.as_bytes()).unwrap())
            .build();
        let ws = client
            .websocket(&format!("wss://localhost:{port}/shared"))
            .config(
                Config::new()
                    .compression(Compression::Shared)
                    .max_message_size(4 << 20),
            )
            .connect()
            .await
            .unwrap();
        round_trips(&ws).await;
    });
}

/// Both ends have waited for half the idle timeout, and so wait in the
/// cheaper way (see `TcpStream::recv_idle`), when the messages begin.
#[test]
fn messages_after_a_quiet_time_plain_and_over_tls() {
    giong::block_on(async {
        let (tls_port, cert) = serve_tls();
        let client = Client::builder()
            .tls(TlsConnector::with_root_pem(cert.as_bytes()).unwrap())
            .build();
        for url in [
            format!("ws://127.0.0.1:{}/quiet", serve()),
            format!("wss://localhost:{tls_port}/quiet"),
        ] {
            let config = Config::new().idle_timeout(QUIET).max_message_size(4 << 20);
            let ws = client
                .websocket(&url)
                .config(config)
                .connect()
                .await
                .unwrap();
            for _ in 0..2 {
                let silent = giong::time::timeout(QUIET * 3 / 4, ws.recv()).await;
                assert!(silent.is_err(), "{url}: {silent:?}");
                ws.send("hello").await.unwrap();
                let answer = ws.recv().await.unwrap();
                assert_eq!(answer, Some(Message::Text("hello".into())), "{url}");
            }
            let silent = giong::time::timeout(QUIET * 3 / 4, ws.recv()).await;
            assert!(silent.is_err(), "{url}: {silent:?}");
            round_trips(&ws).await;
        }
    });
}

#[test]
fn subprotocols_refusals_and_bad_urls() {
    giong::block_on(async {
        let port = serve();
        let ws = Client::new()
            .websocket(&format!("ws://127.0.0.1:{port}/proto"))
            .config(Config::new().protocols(["a", "b"]))
            .connect()
            .await
            .unwrap();
        assert_eq!(ws.protocol(), Some("b"));
        let e = Client::new()
            .websocket(&format!("ws://127.0.0.1:{port}/nope"))
            .connect()
            .await
            .unwrap_err();
        assert_eq!((e.kind(), e.status()), (ErrorKind::WebSocket, Some(403)));
        assert!(e.to_string().contains("GIONG-E1134"), "{e}");
        let e = Client::new()
            .websocket("ftp://x/")
            .connect()
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Request);
    });
}

#[test]
fn giong_client_to_a_tungstenite_server() {
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
                if msg.is_text() || msg.is_binary() {
                    ws.send(msg).await.unwrap();
                }
            }
        });
    });
    let addr = rx.recv().unwrap();
    giong::block_on(async move {
        let ws = Client::new()
            .websocket(&format!("ws://{addr}/"))
            .config(Config::new().max_message_size(4 << 20))
            .connect()
            .await
            .unwrap();
        ws.send("from giong").await.unwrap();
        assert_eq!(
            ws.recv().await.unwrap(),
            Some(Message::Text("from giong".into()))
        );
        let big = vec![7u8; 200_000];
        ws.send(big.clone()).await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), Some(Message::Binary(big)));
        ws.close(CloseCode::NORMAL, "").await.unwrap();
        let end = giong::time::timeout(Duration::from_secs(5), ws.recv())
            .await
            .unwrap();
        assert_eq!(end.unwrap(), None);
    });
}

/// Passes on what `from` sends to `to`, until it ends.
async fn copy(from: Rc<TcpStream>, to: Rc<TcpStream>) {
    while let Ok(chunk) = from.recv().await {
        if chunk.is_empty() || to.write_all(chunk.to_vec()).await.0.is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
}

/// A forward proxy that writes down the head of the first request on each
/// connection. It opens tunnels to 127.0.0.1, except to port 1, and answers
/// any other request itself, as proxies do one that names no host to go to.
fn forward_proxy() -> (SocketAddr, Rc<RefCell<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Rc::new(RefCell::new(Vec::new()));
    let log = heads.clone();
    let serve = move |client: TcpStream| {
        let log = log.clone();
        async move {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let more = client.recv().await.unwrap();
                assert!(!more.is_empty(), "the head is cut short");
                head.extend_from_slice(&more);
            }
            let head = String::from_utf8(head).unwrap();
            log.borrow_mut().push(head.clone());
            let port = head
                .strip_prefix("CONNECT 127.0.0.1:")
                .and_then(|rest| rest.split(' ').next()?.parse::<u16>().ok());
            let answer: &[u8] = match port {
                Some(1) => b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
                Some(_) => b"HTTP/1.1 200 Connection established\r\n\r\n",
                None => b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n",
            };
            client.write_all(answer.to_vec()).await.0.unwrap();
            if let Some(port) = port.filter(|&port| port != 1) {
                let server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let (client, server) = (Rc::new(client), Rc::new(server));
                giong::spawn(copy(server.clone(), client.clone()));
                copy(client, server).await;
            }
        }
    };
    giong::spawn(async move {
        while let Ok(client) = listener.accept().await {
            giong::spawn(serve(client));
        }
    });
    (addr, heads)
}

/// `ws://` goes through a tunnel, as RFC 6455 has it (section 4.1): sent to
/// the proxy, the upgrade would be a request to the proxy itself. The proxy's
/// user name and password go no further than the proxy.
#[test]
fn a_websocket_goes_through_a_proxy_in_a_tunnel() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let plain = listener.local_addr().unwrap().port();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        giong::spawn(async move {
            let handler = move |req: Request| {
                let auth = req.header("proxy-authorization").is_some();
                log.borrow_mut().push((req.path().to_owned(), auth));
                handler(req)
            };
            Server::new().serve(listener, handler).await;
        });
        let (proxy, heads) = forward_proxy();
        let client = Client::builder()
            .proxy(Proxy::all(&format!("http://u:pw@{proxy}")).unwrap())
            .build();
        let url = format!("ws://127.0.0.1:{plain}/chat");
        let ws = client.websocket(&url).connect().await;
        assert_eq!(
            *heads.borrow(),
            [format!(
                "CONNECT 127.0.0.1:{plain} HTTP/1.1\r\nHost: 127.0.0.1:{plain}\r\n\
                 Proxy-Authorization: Basic dTpwdw==\r\n\r\n"
            )]
        );
        let ws = ws.unwrap();
        ws.send("hello").await.unwrap();
        let echoed = ws.recv().await.unwrap();
        assert_eq!(echoed, Some(Message::Text("hello".into())));
        assert_eq!(*seen.borrow(), [("/chat".to_owned(), false)]);

        // What the proxy says when it opens no tunnel.
        let ws = client.websocket("ws://127.0.0.1:1/").connect().await;
        let e = ws.unwrap_err();
        assert_eq!((e.kind(), e.status()), (ErrorKind::Proxy, Some(403)), "{e}");
        // A host that is not for the proxy is reached without it.
        let direct = Client::builder()
            .proxy(
                Proxy::all("http://127.0.0.1:1")
                    .unwrap()
                    .no_proxy("127.0.0.1")
                    .unwrap(),
            )
            .build();
        let ws = direct
            .websocket(&format!("ws://127.0.0.1:{plain}/"))
            .connect()
            .await;
        ws.unwrap().send("hello").await.unwrap();
    });
}

/// What only a hang reaches.
const LIMIT: Duration = Duration::from_secs(10);

/// A WebSocket of the server's side, which several tasks send on (a chat
/// room), and its client.
async fn room() -> (Rc<WebSocket>, WebSocket) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = giong::sync::oneshot::channel();
    let tx = RefCell::new(Some(tx));
    giong::spawn(async move {
        let handler = move |req: Request| {
            let tx = tx.borrow_mut().take();
            std::future::ready(websocket::upgrade(&req, &Config::new(), |ws| async move {
                let ws = Rc::new(ws);
                let _ = tx.unwrap().send(ws.clone());
                while let Ok(Some(_)) = ws.recv().await {}
            }))
        };
        Server::new().serve(listener, handler).await;
    });
    let ws = Client::new().websocket(&format!("ws://{addr}/"));
    let client = ws.connect().await.unwrap();
    (rx.await.unwrap(), client)
}

/// A tenant that may have one operation in flight and has it: a read, until
/// the stream given back is dropped.
async fn waiting_tenant() -> (Budget, UnixStream) {
    let (near, far) = UnixStream::pair().unwrap();
    let tenant = Budget::new("tenant", Limits::new().io(1));
    let read = async move { near.read(vec![0; 8]).await.0 };
    drop(tenant.spawn(read).await);
    while tenant.stats().io.used == 0 {
        giong::yield_now().await;
    }
    (tenant, far)
}

/// What a WebSocket sends goes out for all who send on it: a tenant that has
/// no operation left holds up nobody's messages by having queued the first.
#[test]
fn a_websocket_is_written_outside_the_budget_of_the_first_sender() {
    giong::block_on(async {
        for queued in [true, false] {
            let (ws, client) = room().await;
            let (tenant, _busy) = waiting_tenant().await;
            let first = ws.clone();
            let first = tenant.spawn(async move {
                if queued {
                    // A writer task sends it.
                    first.queue(&Frame::text("first")).unwrap();
                } else {
                    // This task does, and what others queued before it.
                    let _ = first.send("first").await;
                }
            });
            let _first = first.await;
            // It has begun.
            giong::yield_now().await;
            let sent = timeout(LIMIT, ws.send("second")).await;
            assert!(sent.is_ok(), "the first sender holds it up: {queued}");
            for text in ["first", "second"] {
                let got = timeout(LIMIT, client.recv()).await.unwrap().unwrap();
                assert_eq!(got, Some(Message::Text(text.into())), "queued: {queued}");
            }
            // The tenant pays for no part of it.
            assert_eq!(tenant.stats().tasks.used, 1, "its read: {queued}");
        }
    });
}
