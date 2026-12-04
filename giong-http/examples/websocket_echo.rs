//! A WebSocket echo server, for the Autobahn TestSuite (`autobahn/run.sh`)
//! and for trying a client against.
//!
//! ```text
//! cargo run --release -p giong-http --features websocket --example websocket_echo -- 127.0.0.1:9001 [off|shared|dedicated]
//! ```

use giong::net::TcpListener;
use giong_http::websocket::{self, Compression, Config};
use giong_http::{Request, Response, Server};

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:9001".into());
    let compression = match args.next().as_deref() {
        Some("shared") => Compression::Shared,
        Some("dedicated") => Compression::Dedicated,
        _ => Compression::Off,
    };
    let workers: usize = std::env::var("WORKERS")
        .ok()
        .and_then(|w| w.parse().ok())
        .unwrap_or(1);
    let config = Config::new()
        // Autobahn sends messages up to 16 MiB.
        .max_message_size(64 << 20)
        .compression(compression)
        .any_origin();
    giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .build()?
        .run(move |_| {
            let config = config.clone();
            let addr = addr.clone();
            async move {
                let listener = TcpListener::bind(addr.as_str()).expect("bind");
                let handler = move |req: Request| {
                    let config = config.clone();
                    async move {
                        if !websocket::is_upgrade(&req) {
                            return Response::text("a WebSocket echo server\n");
                        }
                        websocket::upgrade(&req, &config, |ws| async move {
                            while let Ok(Some(msg)) = ws.recv().await {
                                if ws.send(msg).await.is_err() {
                                    break;
                                }
                            }
                        })
                    }
                };
                Server::new()
                    .max_connections(1 << 20)
                    .serve(listener, handler)
                    .await;
            }
        })
}
