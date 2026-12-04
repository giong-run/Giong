//! tokio-tungstenite on a current-thread Tokio runtime (one thread, like
//! giong's one worker): `/echo`, `/sub`, `/pub` as in giong-ws.rs, the
//! broadcast through `tokio::sync::broadcast` (the payload shared, `Bytes`).
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

fn main() {
    let addr = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:9101".into());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async move {
        let listener = TcpListener::bind(&addr).await.unwrap();
        let (tx, _) = tokio::sync::broadcast::channel::<Message>(1024);
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = tcp.set_nodelay(true);
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut path = String::new();
                let cb = |req: &Request, resp: Response| {
                    path = req.uri().path().to_owned();
                    Ok(resp)
                };
                let cfg = WebSocketConfig::default().max_message_size(Some(16 << 20));
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async_with_config(tcp, cb, Some(cfg)).await else {
                    return;
                };
                match path.as_str() {
                    "/sub" => {
                        let mut rx = tx.subscribe();
                        loop {
                            tokio::select! {
                                m = rx.recv() => match m {
                                    Ok(m) => if ws.send(m).await.is_err() { return },
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(_) => return,
                                },
                                m = ws.next() => match m {
                                    Some(Ok(m)) if !m.is_close() => {}
                                    _ => return,
                                },
                            }
                        }
                    }
                    "/pub" => {
                        while let Some(Ok(m)) = ws.next().await {
                            if m.is_text() || m.is_binary() {
                                let _ = tx.send(m);
                            }
                        }
                    }
                    _ => {
                        while let Some(Ok(m)) = ws.next().await {
                            if (m.is_text() || m.is_binary()) && ws.send(m).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
}
