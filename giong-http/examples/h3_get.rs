//! The HTTP/3 client of giong-http: GETs a URL over QUIC, for trying it
//! against other servers, behind the `http3` and `client` features.
//!
//!     cargo run --release -p giong-http --features http3,client \
//!         --example h3_get -- https://localhost:8443/ 10
//!
//! The second argument is how many requests to send, one after another on
//! one connection (default 1). `GIONG_CA=<file>` (PEM) holds the
//! certificates trusted to sign the server's, and no others are; without
//! it, the certificate authorities installed on the machine are.
//! `GIONG_QPACK_TABLE=<bytes>` allows the server a QPACK dynamic table for
//! its responses.

use std::time::Instant;

use giong_http::client::Client;
use giong_quic::ClientConfig;

fn main() {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("a URL");
    let n: usize = args.next().map_or(1, |n| n.parse().expect("a count"));
    let table = std::env::var("GIONG_QPACK_TABLE").map_or(0, |v| v.parse().expect("bytes"));
    let quic = match std::env::var("GIONG_CA") {
        Ok(ca) => ClientConfig::with_root_pem(&std::fs::read(ca).expect("GIONG_CA")),
        Err(_) => giong_tls::system_roots().and_then(ClientConfig::with_roots),
    }
    .expect("trusted certificates")
    .alpn(&[b"h3"]);
    let client = Client::builder()
        .http3_prior_knowledge(quic)
        .qpack_table_size(table)
        .build();
    giong::Builder::new()
        .block_on(async move {
            let start = Instant::now();
            let mut bytes = 0;
            for i in 0..n {
                let res = client.get(&url).send().await.unwrap();
                bytes += res.body().len();
                if i == 0 {
                    println!("{} {:?}", res.status(), res.version());
                    for (name, value) in res.headers() {
                        println!("{name}: {}", String::from_utf8_lossy(value));
                    }
                }
            }
            println!("{n} requests, {bytes} body bytes, {:?}", start.elapsed());
        })
        .unwrap();
}
