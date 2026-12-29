//! giong-quic, the crate users run: one endpoint per worker, a task per
//! connection and per stream, as `server-quinn` does with quinn. The other
//! giong servers run the benchmark's own engine; this one measures the
//! released QUIC stack.
use std::net::SocketAddr;

use bytes::Bytes;

include!("../args.rs");

static ZEROS: [u8; 65536] = [0; 65536];

fn main() {
    let addr: SocketAddr = arg("addr", "127.0.0.1:4433".parse().unwrap());
    let workers: usize = arg("workers", 1);
    let epoll: bool = arg("epoll", 0u8) == 1;
    // `--chunk 1`: hand each answer over as `Bytes` (`write_chunk`, no
    // copy), as `server-quinn` does by default, instead of a borrowed slice
    // (`write_all`, which copies it into the stream).
    let chunk: bool = arg("chunk", 0u8) == 1;
    let mut b = giong::Builder::new()
        .workers(workers)
        .recv_buffers(256, giong::net::GRO_RECV_BUFFER);
    // `--pin 0` leaves the workers to the kernel's scheduler instead of
    // pinning each to a CPU (giong's default).
    if let Some(pin) = std::env::args().position(|a| a == "--pin") {
        let on = std::env::args().nth(pin + 1).is_some_and(|v| v != "0");
        b = b.pin_cores(on);
    }
    if epoll {
        b = b.driver(giong::DriverKind::Epoll);
    }
    b.build()
        .unwrap()
        .run(move |worker| serve(worker, addr, chunk))
        .unwrap();
}

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn config() -> giong_quic::ServerConfig {
    let (certs, key) = bench_quic::certificate();
    let mut tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    tls.alpn_protocols = vec![bench_quic::ALPN.to_vec()];
    // The windows of bench_quic::transport().
    let transport = giong_quic::TransportConfig::default()
        .max_streams(1024, 100)
        .windows(8 << 20, 32 << 20);
    giong_quic::ServerConfig::new(tls)
        .unwrap()
        .transport(transport)
}

async fn serve(worker: usize, addr: SocketAddr, chunk: bool) {
    let ep = giong_quic::Endpoint::server(addr, config()).unwrap();
    if worker == 0 {
        eprintln!(
            "giong-quic listening on {addr} ({:?})",
            giong::driver_choice()
        );
    }
    while let Some(conn) = ep.accept().await {
        giong::spawn(async move {
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                giong::spawn(async move {
                    // The size of the answer, and what an upload sends after it.
                    let (mut left, mut seen) = (0u64, 0);
                    loop {
                        match recv.read().await {
                            Ok(Some(chunk)) => {
                                for b in chunk.iter().take(8 - 8.min(seen)) {
                                    left = left << 8 | u64::from(*b);
                                }
                                seen += chunk.len();
                            }
                            Ok(None) if seen >= 8 => break,
                            _ => return,
                        }
                    }
                    while left > 0 {
                        let n = left.min(ZEROS.len() as u64) as usize;
                        let sent = if chunk {
                            send.write_chunk(Bytes::from_static(&ZEROS[..n])).await
                        } else {
                            send.write_all(&ZEROS[..n]).await
                        };
                        if sent.is_err() {
                            return;
                        }
                        left -= n as u64;
                    }
                    let _ = send.finish();
                });
            }
        });
    }
}
