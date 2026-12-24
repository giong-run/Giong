//! Opens `N` HTTP/3 connections (default 1000) with one GET each, in `WAVES` waves (default
//! 1) 2.5 s apart, then sends `R` more requests on each (default 0), one after another, or
//! with `PAUSE` one every so many milliseconds, those of the connections spread evenly; prints
//! `connected` before these and `open` once every answer came. It holds the connections,
//! silent, until its standard input ends, and then closes them. A client on the `h3` crate,
//! quinn and Tokio.

use std::sync::Arc;

use bytes::{Buf, Bytes};
use rustls::pki_types::{pem::PemObject, CertificateDer};

type Requests = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

async fn get(requests: &mut Requests) {
    let request = http::Request::get("https://localhost/json").body(()).unwrap();
    let mut stream = requests.send_request(request).await.expect("a request");
    stream.finish().await.expect("the end of a request");
    let response = stream.recv_response().await.expect("a response");
    assert_eq!(response.status(), 200);
    while let Some(mut body) = stream.recv_data().await.expect("a body") {
        body.advance(body.remaining());
    }
}

async fn open(endpoint: quinn::Endpoint) -> Requests {
    let connecting = endpoint.connect(bench_h3::addr(), "localhost").expect("connect");
    let conn = h3_quinn::Connection::new(connecting.await.expect("a connection"));
    let (mut driver, mut requests) = h3::client::new(conn).await.expect("HTTP/3");
    tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    get(&mut requests).await;
    requests
}

fn client() -> quinn::ClientConfig {
    let ca = std::env::var("TLS_CA").expect("TLS_CA");
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca).expect("TLS_CA") {
        roots.add(cert.expect("TLS_CA")).expect("TLS_CA");
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(bench_h3::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("QUIC TLS");
    quinn::ClientConfig::new(Arc::new(crypto))
}

fn count(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |v| v.parse().expect(name))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let (n, more, waves) = (count("N", 1000), count("R", 0), count("WAVES", 1));
    // Several sockets, so that no one receive buffer has to take every answer.
    let endpoints: Vec<_> = (0..8)
        .map(|_| {
            let mut e = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).expect("bind");
            e.set_default_client_config(client());
            e
        })
        .collect();
    let mut held = Vec::with_capacity(n);
    let mut wave = 0;
    while held.len() < n {
        let batch: Vec<_> = (held.len()..n.min(held.len() + 32))
            .map(|i| tokio::spawn(open(endpoints[i % 8].clone())))
            .collect();
        for conn in batch {
            held.push(conn.await.expect("a connection"));
        }
        // The next wave comes once this one has been silent for a while.
        if held.len() * waves / n > wave && held.len() < n {
            wave += 1;
            tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        }
    }
    println!("connected");
    let pause = std::time::Duration::from_millis(count("PAUSE", 0) as u64);
    let start = tokio::time::Instant::now();
    let busy: Vec<_> = held
        .into_iter()
        .enumerate()
        .map(|(i, mut requests)| {
            tokio::spawn(async move {
                let mut next = start + pause + pause * i as u32 / n as u32;
                for _ in 0..more {
                    if !pause.is_zero() {
                        tokio::time::sleep_until(next).await;
                        next += pause;
                    }
                    get(&mut requests).await;
                }
                requests
            })
        })
        .collect();
    let mut held = Vec::with_capacity(n);
    for conn in busy {
        held.push(conn.await.expect("a connection"));
    }
    println!("open");
    // The connections stay open while the other end of the pipe does.
    let wait = || std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    tokio::task::spawn_blocking(wait).await.unwrap().unwrap();
    drop(held);
    for endpoint in endpoints {
        endpoint.wait_idle().await;
    }
}
