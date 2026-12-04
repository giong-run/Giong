//! Drives the Autobahn TestSuite's fuzzing server (`autobahn/run-client.sh`)
//! with giong-http's WebSocket client: every case echoes what the server
//! sends.
//!
//! ```text
//! cargo run --release -p giong-http --features websocket,client --example websocket_autobahn_client -- ws://127.0.0.1:9002 [off|shared|dedicated]
//! ```

use giong_http::client::Client;
use giong_http::websocket::{Compression, Config};

fn main() {
    let mut args = std::env::args().skip(1);
    let base = args.next().unwrap_or_else(|| "ws://127.0.0.1:9002".into());
    let compression = match args.next().as_deref() {
        Some("shared") => Compression::Shared,
        Some("dedicated") => Compression::Dedicated,
        _ => Compression::Off,
    };
    giong::block_on(async move {
        let client = Client::new();
        let config = Config::new()
            .max_message_size(64 << 20)
            .compression(compression);
        let count = client
            .websocket(&format!("{base}/getCaseCount"))
            .connect()
            .await
            .expect("getCaseCount");
        let n: u32 = count
            .recv()
            .await
            .expect("the case count")
            .and_then(|m| m.as_text().and_then(|t| t.parse().ok()))
            .expect("a number");
        drop(count);
        for case in 1..=n {
            let url = format!("{base}/runCase?case={case}&agent=giong");
            let Ok(ws) = client
                .websocket(&url)
                .config(config.clone())
                .connect()
                .await
            else {
                continue;
            };
            while let Ok(Some(msg)) = ws.recv().await {
                if ws.send(msg).await.is_err() {
                    break;
                }
            }
        }
        let done = client
            .websocket(&format!("{base}/updateReports?agent=giong"))
            .connect()
            .await
            .expect("updateReports");
        while let Ok(Some(_)) = done.recv().await {}
        println!("ran {n} cases");
    });
}
