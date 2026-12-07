//! giong-http's WebSocket: `/echo` echoes, `/sub` subscribes to the
//! broadcast, and every message on `/pub` goes to every subscriber (one
//! `Frame`, queued on each). `/chat` is a room: every message from one of
//! its connections goes to all of them.
use std::cell::RefCell;
use std::rc::Rc;

use giong::net::TcpListener;
use giong_http::websocket::{self, Config, Frame, Message, WebSocket};
use giong_http::{Request, Response, Server};

/// Writes the time the server handled a chat message into its bytes
/// 8..16 (wall-clock ns), for `loadgen chat` to split the latency.
fn stamp(b: &mut [u8]) {
    if b.len() >= 16 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        b[8..16].copy_from_slice(&now.to_le_bytes());
    }
}

fn main() -> std::io::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:9100".into());
    let workers: usize = std::env::var("WORKERS")
        .ok()
        .and_then(|w| w.parse().ok())
        .unwrap_or(1);
    giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .build()?
        .run(move |_| {
            let addr = addr.clone();
            async move {
                let subs: Rc<RefCell<Vec<WebSocket>>> = Rc::default();
                let room: Rc<RefCell<Vec<WebSocket>>> = Rc::default();
                let split = std::env::var_os("SPLIT").is_some();
                let config = Config::new()
                    .max_message_size(16 << 20)
                    .max_queued_bytes(64 << 20)
                    .any_origin();
                let listener = TcpListener::bind(addr.as_str()).expect("bind");
                let handler = move |req: Request| {
                    let subs = subs.clone();
                    let room = room.clone();
                    let config = config.clone();
                    async move {
                        match req.path() {
                            "/echo" => websocket::upgrade(&req, &config, |ws| async move {
                                while let Ok(Some(msg)) = ws.recv().await {
                                    if ws.send(msg).await.is_err() {
                                        break;
                                    }
                                }
                            }),
                            "/sub" => websocket::upgrade(&req, &config, move |ws| async move {
                                subs.borrow_mut().push(ws.clone());
                                while let Ok(Some(_)) = ws.recv().await {}
                                subs.borrow_mut().retain(|s| !s.is_closed());
                            }),
                            "/pub" => websocket::upgrade(&req, &config, move |ws| async move {
                                while let Ok(Some(msg)) = ws.recv().await {
                                    let frame = match &msg {
                                        Message::Text(t) => Frame::text(t),
                                        Message::Binary(b) => Frame::binary(b),
                                    };
                                    for s in subs.borrow().iter() {
                                        let _ = s.queue(&frame);
                                    }
                                }
                            }),
                            // A chat room: every message goes to everyone in it.
                            "/chat" => websocket::upgrade(&req, &config, move |ws| async move {
                                room.borrow_mut().push(ws.clone());
                                while let Ok(Some(msg)) = ws.recv().await {
                                    let mut msg = msg;
                                    if split {
                                        if let Message::Binary(b) = &mut msg {
                                            stamp(b);
                                        }
                                    }
                                    let frame = match &msg {
                                        Message::Text(t) => Frame::text(t),
                                        Message::Binary(b) => Frame::binary(b),
                                    };
                                    for s in room.borrow().iter() {
                                        let _ = s.queue(&frame);
                                    }
                                }
                                room.borrow_mut().retain(|s| !s.is_closed());
                            }),
                            _ => Response::new(404),
                        }
                    }
                };
                Server::new()
                    .max_connections(1 << 20)
                    .serve(listener, handler)
                    .await;
            }
        })
}
