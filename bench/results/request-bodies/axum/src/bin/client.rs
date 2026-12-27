//! The client of `../giong`, with reqwest on one thread.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::Client;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (base, mode) = (args[1].clone(), args[4].clone());
    let (tasks, secs): (usize, f64) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    let http2 = args[5] == "h2";
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, async move {
        let mut client = Client::builder()
            .danger_accept_invalid_certs(true)
            .tcp_nodelay(true);
        if !http2 {
            client = client.http1_only();
        }
        let client = client.build().unwrap();
        let done = Rc::new(Cell::new(0u32));
        let start = Instant::now();
        let end = start + Duration::from_secs_f64(secs);
        let tasks: Vec<_> = (0..tasks)
            .map(|_| {
                let (client, done) = (client.clone(), done.clone());
                let (base, mode) = (base.clone(), mode.clone());
                tokio::task::spawn_local(async move {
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
            let res = client.get(format!("{base}/bytes")).send().await.unwrap();
            assert_eq!(res.bytes().await.unwrap().len(), 900_000);
        }
        "file" => {
            let res = client.get(format!("{base}/file")).send().await.unwrap();
            let mut pieces = res.bytes_stream();
            let mut got = 0;
            while let Some(piece) = pieces.next().await {
                got += piece.unwrap().len();
            }
            assert_eq!(got, 16 << 20);
        }
        "post" => {
            let req = client.post(format!("{base}/live/stream"));
            let res = req.body(vec![b'z'; 900_000]).send().await.unwrap();
            assert_eq!(res.text().await.unwrap(), "900000");
        }
        _ => panic!("bytes, file or post"),
    }
}
