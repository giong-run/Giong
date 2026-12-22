//! `websocket::upgrade` against a WebSocket client that is not giong's own
//! (tokio-tungstenite, on Tokio in this thread, with the giong server on
//! another), and against hand-written frames for what that client never
//! sends.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcp};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use giong::net::TcpListener;
use giong_http::websocket::{self, CloseCode, Config, Frame, Message, WebSocket};
use giong_http::{Request, Response, Server};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode as TCode;
use tokio_tungstenite::tungstenite::Message as TMessage;

type Seen = Rc<RefCell<Vec<String>>>;

/// Records what a connection's `recv` ended with, as text, in a file the
/// test thread reads: the server runs on another thread.
fn report(path: &std::path::Path, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

async fn echo(ws: WebSocket) {
    loop {
        match ws.recv().await {
            Ok(Some(msg)) => {
                if ws.send(msg).await.is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(_) => return,
        }
    }
}

struct App {
    log: std::path::PathBuf,
    subscribers: Rc<RefCell<Vec<WebSocket>>>,
}

impl giong_http::Handler for App {
    async fn call(&self, req: Request) -> Response {
        let log = self.log.clone();
        match req.path() {
            "/echo" => websocket::upgrade(&req, &Config::new().max_message_size(8 << 20), echo),
            "/quiet" => {
                let cfg = Config::new().idle_timeout(Duration::from_secs(2));
                websocket::upgrade(&req, &cfg, echo)
            }
            "/small" => websocket::upgrade(&req, &Config::new().max_message_size(100), echo),
            "/proto" => {
                let cfg = Config::new().protocols(["v2.chat", "v1.chat"]);
                websocket::upgrade(&req, &cfg, |ws| async move {
                    let p = ws.protocol().unwrap_or("none").to_owned();
                    let _ = ws.send(p).await;
                    while let Ok(Some(_)) = ws.recv().await {}
                })
                .header("x-extra", "kept")
            }
            "/closer" => websocket::upgrade(&req, &Config::new(), |ws| async move {
                let _ = ws.send("bye").await;
                let _ = ws.close(CloseCode(4001), "done here").await;
                // The peer's answer ends receiving.
                let end = ws.recv().await;
                report(&log, &format!("closer {:?}", end.map(|m| m.is_none()).ok()));
            }),
            "/record" => websocket::upgrade(
                &req,
                &Config::new().max_message_size(1000),
                |ws| async move {
                    let end = loop {
                        match ws.recv().await {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                break format!(
                                    "none {:?}",
                                    ws.close_frame().map(|c| (c.code.0, c.reason))
                                )
                            }
                            Err(e) => {
                                break format!(
                                    "err {:?}",
                                    giong::error::code(&e).map(|c| c.number())
                                )
                            }
                        }
                    };
                    report(&log, &end);
                },
            ),
            "/idle" => {
                let cfg = Config::new().idle_timeout(Duration::from_millis(400));
                websocket::upgrade(&req, &cfg, |ws| async move {
                    let end = ws.recv().await;
                    report(
                        &log,
                        &format!(
                            "idle {:?}",
                            end.err()
                                .and_then(|e| giong::error::code(&e))
                                .map(|c| c.number())
                        ),
                    );
                })
            }
            "/panic" => websocket::upgrade(&req, &Config::new(), |_ws| async move {
                panic!("on purpose");
            }),
            "/sub" => {
                let subs = self.subscribers.clone();
                websocket::upgrade(&req, &Config::new(), |ws| async move {
                    subs.borrow_mut().push(ws.clone());
                    let _ = ws.send("subscribed").await;
                    while let Ok(Some(_)) = ws.recv().await {}
                })
            }
            "/flood" => {
                // As many small frames as the queue takes for a client that
                // reads nothing yet, then the refusal.
                let cfg = Config::new().max_queued_bytes(FLOOD_CAP);
                websocket::upgrade(&req, &cfg, move |ws| async move {
                    let mut queued = 0u32;
                    let refused = loop {
                        let mut payload = queued.to_le_bytes().to_vec();
                        payload.resize(FLOOD_PAYLOAD, b'f');
                        match ws.queue(&Frame::binary(&payload)) {
                            Ok(()) => queued += 1,
                            Err(e) => break giong::error::code(&e).map(|c| c.number()),
                        }
                    };
                    let held = ws.queued_bytes();
                    report(
                        &log,
                        &format!("flood {queued} {refused:?} {}", held <= FLOOD_CAP),
                    );
                    while let Ok(Some(_)) = ws.recv().await {}
                })
            }
            "/publish" => {
                let frame = Frame::text(std::str::from_utf8(req.body()).unwrap());
                let mut sent = 0;
                for ws in self.subscribers.borrow().iter() {
                    if ws.queue(&frame).is_ok() {
                        sent += 1;
                    }
                }
                Response::text(sent.to_string())
            }
            _ => Response::new(404),
        }
    }
}

fn start() -> (SocketAddr, std::path::PathBuf) {
    start_with(Server::new)
}

fn start_with(server: fn() -> Server) -> (SocketAddr, std::path::PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("giong-ws-{}-{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("log");
    let (tx, rx) = mpsc::channel();
    let log2 = log.clone();
    std::thread::spawn(move || {
        giong::block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            let app = App {
                log: log2,
                subscribers: Rc::default(),
            };
            let _ =
                giong::time::timeout(Duration::from_secs(60), server().serve(listener, app)).await;
        });
    });
    (rx.recv().unwrap(), log)
}

fn rand_suffix() -> u64 {
    use std::hash::BuildHasher;
    std::collections::hash_map::RandomState::new().hash_one(1u8)
}

fn read_log(log: &std::path::Path, want: usize) -> Vec<String> {
    read_log_within(log, want, Duration::from_secs(4))
}

/// [`read_log`] for a server with more to do first (and slow builds, such
/// as ThreadSanitizer's).
fn read_log_within(log: &std::path::Path, want: usize, wait: Duration) -> Vec<String> {
    for _ in 0..wait.as_millis() / 10 {
        if let Ok(s) = std::fs::read_to_string(log) {
            let lines: Vec<String> = s.lines().map(str::to_owned).collect();
            if lines.len() >= want {
                return lines;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "the server did not report {want} line(s): {:?}",
        std::fs::read_to_string(log).ok()
    );
}

fn tokio() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn connect(
    addr: SocketAddr,
    path: &str,
) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}{path}"), tcp)
        .await
        .unwrap();
    ws
}

#[test]
fn tungstenite_echo_text_binary_large_and_ping() {
    let (addr, _log) = start();
    tokio().block_on(async move {
        let mut ws = connect(addr, "/echo").await;
        ws.send(TMessage::text("hello")).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::text("hello"));
        let bin: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        ws.send(TMessage::binary(bin.clone())).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::binary(bin));
        let big = "é".repeat(2_000_000);
        ws.send(TMessage::text(big.clone())).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::text(big));
        ws.send(TMessage::Ping(b"are you there".to_vec().into()))
            .await
            .unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            TMessage::Pong(b"are you there".to_vec().into())
        );
        // Many small messages at once: answered in order.
        for i in 0..500 {
            ws.feed(TMessage::text(format!("m{i}"))).await.unwrap();
        }
        ws.flush().await.unwrap();
        for i in 0..500 {
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                TMessage::text(format!("m{i}"))
            );
        }
        ws.close(None).await.unwrap();
        // The server answers the close and closes the connection.
        loop {
            match ws.next().await {
                Some(Ok(TMessage::Close(_))) => continue,
                None => break,
                Some(Err(e)) => panic!("{e}"),
                Some(Ok(m)) => panic!("{m:?}"),
            }
        }
    });
}

#[test]
fn the_server_starts_the_close_and_the_client_answers() {
    let (addr, log) = start();
    tokio().block_on(async move {
        let mut ws = connect(addr, "/closer").await;
        assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::text("bye"));
        match ws.next().await.unwrap().unwrap() {
            TMessage::Close(Some(frame)) => {
                assert_eq!(frame.code, TCode::from(4001));
                assert_eq!(frame.reason.as_str(), "done here");
            }
            other => panic!("{other:?}"),
        }
        // tungstenite answers the close by itself; the stream then ends.
        while let Some(m) = ws.next().await {
            m.unwrap();
        }
    });
    assert_eq!(read_log(&log, 1), ["closer Some(true)"]);
}

#[test]
fn subprotocols_and_extra_headers() {
    let (addr, _log) = start();
    tokio().block_on(async move {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
                format!("ws://{addr}/proto"),
            )
            .unwrap();
        req.headers_mut().insert(
            "sec-websocket-protocol",
            "v1.chat, v2.chat".parse().unwrap(),
        );
        let (mut ws, resp) = tokio_tungstenite::client_async(req, tcp).await.unwrap();
        assert_eq!(resp.headers()["sec-websocket-protocol"], "v2.chat");
        assert_eq!(resp.headers()["x-extra"], "kept");
        assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::text("v2.chat"));
        ws.close(None).await.unwrap();
    });
}

#[test]
fn the_peers_close_code_and_reason_reach_the_handler() {
    let (addr, log) = start();
    tokio().block_on(async move {
        let mut ws = connect(addr, "/record").await;
        ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: TCode::from(4321),
            reason: "see you".into(),
        }))
        .await
        .unwrap();
        match ws.next().await.unwrap().unwrap() {
            TMessage::Close(Some(frame)) => assert_eq!(frame.code, TCode::from(4321)),
            other => panic!("{other:?}"),
        }
    });
    assert_eq!(read_log(&log, 1), ["none Some((4321, \"see you\"))"]);
}

#[test]
fn a_message_over_the_limit_fails_with_1009() {
    let (addr, log) = start();
    tokio().block_on(async move {
        let mut ws = connect(addr, "/record").await;
        ws.send(TMessage::binary(vec![0u8; 1001])).await.unwrap();
        match ws.next().await.unwrap().unwrap() {
            TMessage::Close(Some(frame)) => assert_eq!(frame.code, TCode::Size),
            other => panic!("{other:?}"),
        }
    });
    assert_eq!(read_log(&log, 1), ["err Some(1128)"]);
}

#[test]
fn broadcast_frames_reach_every_subscriber() {
    let (addr, _log) = start();
    tokio().block_on(async move {
        let mut clients = Vec::new();
        for _ in 0..20 {
            let mut ws = connect(addr, "/sub").await;
            assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::text("subscribed"));
            clients.push(ws);
        }
        let body = "x".repeat(40_000);
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /publish HTTP/1.1\r\nHost: a\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::io::AsyncWriteExt::write_all(&mut tcp, req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut tcp, &mut resp).await.unwrap();
        assert!(resp.ends_with("\r\n\r\n20"), "{resp}");
        for ws in &mut clients {
            assert_eq!(ws.next().await.unwrap().unwrap(), TMessage::text(body.clone()));
        }
    });
}

/// `/flood`'s send queue limit: room for a million small frames.
const FLOOD_CAP: usize = 64 << 20;
/// `/flood`'s payloads: 62 bytes, 64 with the frame's head.
const FLOOD_PAYLOAD: usize = 62;

/// A backlog of a million small frames for a peer that reads nothing yet
/// is refused past `max_queued_bytes` with E1133, never held over it, and
/// then written out whole and in order once the peer reads (#793). How
/// the backlog waits (a few buffers, not a piece per frame) is checked by
/// the unit test `small_shared_frames_wait_as_a_few_buffers`.
#[test]
fn a_backlog_of_small_frames_is_capped_then_drains_in_order() {
    let (addr, log) = start();
    let (raw, _) = Raw::open(addr, "/flood", "");
    let line = read_log_within(&log, 1, Duration::from_secs(120)).remove(0);
    let want = FLOOD_CAP / (FLOOD_PAYLOAD + 2);
    assert_eq!(line, format!("flood {want} Some(1133) true"));
    let mut r = std::io::BufReader::with_capacity(1 << 16, raw.0);
    let mut frame = [0u8; FLOOD_PAYLOAD + 2];
    for i in 0..want as u32 {
        r.read_exact(&mut frame).unwrap();
        assert_eq!(frame[..2], [0x82, FLOOD_PAYLOAD as u8]);
        assert_eq!(frame[2..6], i.to_le_bytes(), "frame {i}");
    }
}

// ------------------------------------------------------------- raw frames

/// A blocking client speaking frames by hand.
struct Raw(StdTcp);

impl Raw {
    fn open(addr: SocketAddr, path: &str, extra: &str) -> (Raw, String) {
        let mut tcp = StdTcp::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            tcp,
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n"
        )
        .unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if tcp.read(&mut b).unwrap() == 0 {
                break;
            }
            head.push(b[0]);
        }
        (Raw(tcp), String::from_utf8(head).unwrap())
    }

    fn send(&mut self, fin: bool, opcode: u8, payload: &[u8], masked: bool) {
        let mut out = vec![u8::from(fin) << 7 | opcode];
        let m = if masked { 0x80 } else { 0 };
        if payload.len() < 126 {
            out.push(m | payload.len() as u8);
        } else {
            out.push(m | 126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        let mask = [9u8, 8, 7, 6];
        if masked {
            out.extend_from_slice(&mask);
        }
        out.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, b)| if masked { b ^ mask[i % 4] } else { *b }),
        );
        self.0.write_all(&out).unwrap();
    }

    /// The next frame: opcode and payload; `None` at the end of the
    /// stream.
    fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut h = [0u8; 2];
        if self.0.read_exact(&mut h).is_err() {
            return None;
        }
        assert_eq!(h[1] & 0x80, 0, "servers do not mask");
        let len = match h[1] & 0x7f {
            126 => {
                let mut l = [0u8; 2];
                self.0.read_exact(&mut l).unwrap();
                u16::from_be_bytes(l) as usize
            }
            127 => {
                let mut l = [0u8; 8];
                self.0.read_exact(&mut l).unwrap();
                u64::from_be_bytes(l) as usize
            }
            n => n as usize,
        };
        let mut p = vec![0u8; len];
        self.0.read_exact(&mut p).unwrap();
        Some((h[0] & 0x0f, p))
    }

    fn eof(&mut self) -> bool {
        let mut b = [0u8; 1];
        matches!(self.0.read(&mut b), Ok(0))
    }
}

#[test]
fn the_101_has_the_handshake_headers() {
    let (addr, _log) = start();
    let (mut raw, head) = Raw::open(addr, "/echo", "");
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    assert!(head.contains("\r\nUpgrade: websocket\r\n"), "{head}");
    assert!(head.contains("\r\nConnection: Upgrade\r\n"), "{head}");
    assert!(
        head.contains("\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
        "{head}"
    );
    assert!(
        !head.to_ascii_lowercase().contains("content-length"),
        "{head}"
    );
    // Fragments, with a ping between them.
    raw.send(false, 1, b"frag", true);
    raw.send(true, 9, b"p", true);
    raw.send(true, 0, b"ment", true);
    assert_eq!(raw.frame(), Some((0xa, b"p".to_vec())));
    assert_eq!(raw.frame(), Some((1, b"fragment".to_vec())));
    raw.send(true, 8, &1000u16.to_be_bytes(), true);
    assert_eq!(raw.frame(), Some((8, 1000u16.to_be_bytes().to_vec())));
    assert!(raw.eof());
}

#[test]
fn bad_upgrades_get_their_status() {
    let (addr, _log) = start();
    let mut tcp = StdTcp::connect(addr).unwrap();
    write!(
        tcp,
        "GET /echo HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 8\r\n\r\n"
    )
    .unwrap();
    let mut buf = [0u8; 4096];
    let n = tcp.read(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.starts_with("HTTP/1.1 426 "), "{text}");
    assert!(text.contains("Sec-WebSocket-Version: 13"), "{text}");
    assert!(text.contains("GIONG-E1125"), "{text}");
    // A page from another site.
    let (_raw, head) = Raw::open(addr, "/echo", "Origin: https://evil.example\r\n");
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
}

#[test]
fn protocol_errors_close_with_1002_and_their_code() {
    let (addr, log) = start();
    // An unmasked frame from a client.
    let (mut raw, _) = Raw::open(addr, "/record", "");
    raw.send(true, 1, b"x", false);
    let (op, p) = raw.frame().unwrap();
    assert_eq!((op, &p[..2]), (8, &1002u16.to_be_bytes()[..]));
    assert!(raw.eof());
    // Invalid UTF-8 in a text message.
    let (mut raw, _) = Raw::open(addr, "/record", "");
    raw.send(true, 1, &[0xc3, 0x28], true);
    let (op, p) = raw.frame().unwrap();
    assert_eq!((op, &p[..2]), (8, &1007u16.to_be_bytes()[..]));
    let mut lines = read_log(&log, 2);
    lines.sort();
    assert_eq!(lines, ["err Some(1126)", "err Some(1127)"]);
}

#[test]
fn a_quiet_peer_gets_a_ping_then_a_close() {
    let (addr, log) = start();
    let (mut raw, _) = Raw::open(addr, "/idle", "");
    // A ping after half the idle timeout, which this peer does not answer.
    assert_eq!(raw.frame().map(|f| f.0), Some(9));
    let (op, p) = raw.frame().unwrap();
    assert_eq!((op, &p[..2]), (8, &1001u16.to_be_bytes()[..]));
    assert_eq!(read_log(&log, 1), ["idle Some(1131)"]);
}

/// A peer that says nothing for half the idle timeout is waited for in a
/// cheaper way from then on (io_uring: with a poll request instead of a
/// receive). Whatever it sends then, and at whatever pace, is answered in
/// order.
#[test]
fn a_peer_that_was_quiet_is_served_as_before() {
    let (addr, _log) = start();
    let long: Vec<u8> = (0..60_000u32).map(|i| (i % 251) as u8).collect();
    let quiet = |raw: &mut Raw| assert_eq!(raw.frame(), Some((9, Vec::new())));
    let echoes = |raw: &mut Raw, messages: &[&[u8]]| {
        for m in messages {
            raw.send(true, 2, m, true);
        }
        for m in messages {
            assert_eq!(raw.frame().as_ref().map(|f| (f.0, &f.1[..])), Some((2, *m)));
        }
    };
    let (mut raw, _) = Raw::open(addr, "/quiet", "");
    // The pong ends the first quiet wait; messages end the next one, which
    // began as a quiet one. More than a buffer's worth of them.
    quiet(&mut raw);
    raw.send(true, 10, b"", true);
    std::thread::sleep(Duration::from_millis(100));
    echoes(&mut raw, &[b"after the pong"]);
    echoes(&mut raw, &[b"again", &long, b"and", &long, b"more"]);
    // Messages with no pong before them, at once.
    quiet(&mut raw);
    echoes(&mut raw, &[&long, b"no pong"]);
    // One message in pieces, each after a wait of its own.
    quiet(&mut raw);
    raw.send(true, 10, b"", true);
    for piece in 0..4 {
        raw.send(piece == 3, u8::from(piece == 0), b"piece ", true);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(raw.frame(), Some((1, b"piece piece piece piece ".to_vec())));
    // The peer closes from a quiet wait.
    quiet(&mut raw);
    raw.send(true, 8, &1000u16.to_be_bytes(), true);
    assert_eq!(raw.frame(), Some((8, 1000u16.to_be_bytes().to_vec())));
    assert!(raw.eof());
}

#[test]
fn a_panicking_handler_closes_with_1011() {
    let (addr, _log) = start();
    let (mut raw, _) = Raw::open(addr, "/panic", "");
    let (op, p) = raw.frame().unwrap();
    assert_eq!((op, &p[..2]), (8, &1011u16.to_be_bytes()[..]));
    raw.send(true, 8, &1011u16.to_be_bytes(), true);
    assert!(raw.eof());
}

#[test]
fn frames_sent_right_after_the_upgrade_request_are_read() {
    let (addr, _log) = start();
    let mut tcp = StdTcp::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    // The request and a first frame in one write.
    let mut out = format!(
        "GET /echo HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .into_bytes();
    let mask = [1u8, 2, 3, 4];
    out.extend_from_slice(&[0x81, 0x82]);
    out.extend_from_slice(&mask);
    out.extend(b"hi".iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    tcp.write_all(&out).unwrap();
    let mut raw = Raw(tcp);
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        raw.0.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    assert_eq!(raw.frame(), Some((1, b"hi".to_vec())));
}

/// With `Server::rescue_after`, a connection is one other workers can take
/// waiting requests from until it is upgraded: the upgrade, the frames that
/// came with it, and what follows are the WebSocket's as on any connection.
#[cfg(all(feature = "rescue", target_os = "linux"))]
#[test]
fn a_connection_that_could_be_rescued_upgrades_like_any_other() {
    let (addr, _log) = start_with(|| Server::new().rescue_after(Duration::from_millis(1)));
    let mut tcp = StdTcp::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    // A request before the upgrade, then the upgrade and a first frame in
    // one write.
    write!(tcp, "GET /nothing HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        tcp.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("content-length: 0"),
        "{head}"
    );
    let mut out = format!(
        "GET /echo HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .into_bytes();
    let mask = [1u8, 2, 3, 4];
    out.extend_from_slice(&[0x81, 0x82]);
    out.extend_from_slice(&mask);
    out.extend(b"hi".iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    tcp.write_all(&out).unwrap();
    let mut raw = Raw(tcp);
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        raw.0.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101"), "{head:?}");
    assert_eq!(raw.frame(), Some((1, b"hi".to_vec())));
    // Frames after the upgrade, then the close handshake.
    raw.send(true, 2, &[7u8; 300], true);
    assert_eq!(raw.frame(), Some((2, vec![7u8; 300])));
    raw.send(true, 8, &1000u16.to_be_bytes(), true);
    assert_eq!(raw.frame(), Some((8, 1000u16.to_be_bytes().to_vec())));
    assert!(raw.eof());
}

#[allow(dead_code)]
fn _types_are_usable(_: Seen, _: Message) {}
