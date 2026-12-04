//! fastwebsockets with hyper's upgrade, on a current-thread Tokio runtime:
//! `/echo`, `/sub`, `/pub` as in giong-ws.rs, the broadcast through
//! `tokio::sync::broadcast` (the payload shared, `Bytes`).
use bytes::Bytes;
use fastwebsockets::{upgrade, FragmentCollector, Frame, OpCode, Payload, WebSocketError};
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

type Tx = tokio::sync::broadcast::Sender<(OpCode, Bytes)>;

async fn run(fut: upgrade::UpgradeFut, path: String, tx: Tx) -> Result<(), WebSocketError> {
    let mut ws = FragmentCollector::new(fut.await?);
    match path.as_str() {
        "/sub" => {
            let mut rx = tx.subscribe();
            loop {
                tokio::select! {
                    m = rx.recv() => match m {
                        Ok((op, b)) => ws.write_frame(Frame::new(true, op, None, Payload::Borrowed(&b))).await?,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => return Ok(()),
                    },
                    f = ws.read_frame() => {
                        if f?.opcode == OpCode::Close { return Ok(()) }
                    }
                }
            }
        }
        "/pub" => loop {
            let f = ws.read_frame().await?;
            match f.opcode {
                OpCode::Close => return Ok(()),
                OpCode::Text | OpCode::Binary => {
                    let _ = tx.send((f.opcode, Bytes::copy_from_slice(&f.payload)));
                }
                _ => {}
            }
        },
        _ => loop {
            let f = ws.read_frame().await?;
            match f.opcode {
                OpCode::Close => return Ok(()),
                OpCode::Text | OpCode::Binary => ws.write_frame(f).await?,
                _ => {}
            }
        },
    }
}

fn main() {
    let addr = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:9102".into());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async move {
        let listener = TcpListener::bind(&addr).await.unwrap();
        let (tx, _) = tokio::sync::broadcast::channel::<(OpCode, Bytes)>(1024);
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = tcp.set_nodelay(true);
            let tx = tx.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |mut req: Request<Incoming>| {
                    let tx = tx.clone();
                    async move {
                        let path = req.uri().path().to_owned();
                        let (resp, fut) = upgrade::upgrade(&mut req)?;
                        tokio::spawn(async move {
                            let _ = run(fut, path, tx).await;
                        });
                        Ok::<Response<Empty<Bytes>>, WebSocketError>(resp)
                    }
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(tcp), svc).with_upgrades().await;
            });
        }
    });
}
