//! `client <base url> <tasks> <seconds> bytes|file|post h1|h2`: requests a
//! second of giong's client on one thread. `CERT` has the server's
//! certificate.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong_http::client::Client;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (base, mode) = (args[1].clone(), args[4].clone());
    let (tasks, secs): (usize, f64) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    let http2 = args[5] == "h2";
    giong::block_on(async move {
        let mut client = Client::builder()
            .http2(http2)
            .max_connections_per_host(1000)
            .max_response_size(64 << 20);
        if let Ok(cert) = std::env::var("CERT") {
            let pem = std::fs::read(cert).unwrap();
            client = client.tls(giong_tls::TlsConnector::with_root_pem_any_name(&pem).unwrap());
        }
        let client = client.build();
        let done = Rc::new(Cell::new(0u32));
        let start = Instant::now();
        let end = start + Duration::from_secs_f64(secs);
        let tasks: Vec<_> = (0..tasks)
            .map(|_| {
                let (client, done) = (client.clone(), done.clone());
                let (base, mode) = (base.clone(), mode.clone());
                giong::spawn(async move {
                    while Instant::now() < end {
                        one(&client, &base, &mode).await;
                        done.set(done.get() + 1);
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        println!("{}", f64::from(done.get()) / start.elapsed().as_secs_f64());
    });
}

async fn one(client: &Client, base: &str, mode: &str) {
    match mode {
        "bytes" => {
            let res = client.get(&format!("{base}/bytes")).send().await.unwrap();
            assert_eq!(res.body().len(), 900_000);
        }
        "file" => {
            let req = client.get(&format!("{base}/file"));
            let mut res = req.send_streaming().await.unwrap();
            let mut got = 0;
            while let Some(piece) = res.chunk().await.unwrap() {
                got += piece.len();
            }
            assert_eq!(got, 16 << 20);
        }
        "post" => {
            let req = client.post(&format!("{base}/live/stream"));
            let res = req.body(vec![b'z'; 900_000]).send().await.unwrap();
            assert_eq!(res.text().unwrap(), "900000");
        }
        _ => panic!("bytes, file or post"),
    }
}
