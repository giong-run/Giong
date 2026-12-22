//! `Client::websocket` against giong's own server, plain and over TLS, with
//! and without permessage-deflate, and against a server that is not
//! giong's (tokio-tungstenite, on Tokio in another thread).

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use giong::net::TcpListener;
use giong_http::client::{Client, ErrorKind};
use giong_http::websocket::{self, CloseCode, Compression, Config, Message, WebSocket};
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
