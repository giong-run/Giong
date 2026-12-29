//! quinn on Tokio (quinn-udp does GSO and GRO). With `--threads 1`, the
//! default, on a current-thread runtime. With more, one endpoint on a
//! multi-thread runtime, quinn's usual setup, or with `--endpoints 1` a
//! current-thread runtime and an endpoint of its own on every thread, all on
//! the same port (`SO_REUSEPORT`), as giong-quic does it.
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;

include!("../args.rs");

static ZEROS: [u8; 65536] = [0; 65536];

fn main() {
    let addr: SocketAddr = arg("addr", "127.0.0.1:4433".parse().unwrap());
    // `--copy 1`: write each answer from a borrowed slice (`write_all`,
    // which copies it into the stream) instead of handing over `Bytes`
    // without a copy: the call giong-quic has.
    let copy: bool = arg("copy", 0u8) == 1;
    let threads: usize = arg("threads", 1);
    let own_endpoints = arg("endpoints", 0u8) == 1;
    if !own_endpoints || threads == 1 {
        let mut rt = if threads == 1 {
            tokio::runtime::Builder::new_current_thread()
        } else {
            tokio::runtime::Builder::new_multi_thread()
        };
        let rt = rt.worker_threads(threads).enable_all().build().unwrap();
        return serve(&rt, addr, copy);
    }
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                serve(&rt, addr, copy);
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
}

fn endpoint(addr: SocketAddr) -> quinn::Endpoint {
    let kind = socket2::Domain::for_address(addr);
    let socket = socket2::Socket::new(kind, socket2::Type::DGRAM, None).unwrap();
    socket.set_reuse_port(true).unwrap();
    // What giong-quic asks for by itself. quinn leaves it to the program;
    // with Linux's default the kernel drops datagrams of 128 connections.
    let _ = socket.set_recv_buffer_size(2 << 20);
    socket.bind(&addr.into()).unwrap();
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(bench_quic::server_config()),
        socket.into(),
        Arc::new(quinn::TokioRuntime),
    )
    .unwrap()
}

fn serve(rt: &tokio::runtime::Runtime, addr: SocketAddr, copy: bool) {
    rt.block_on(async move {
        let ep = endpoint(addr);
        eprintln!("quinn listening on {addr}");
        let body = Bytes::from_static(&ZEROS);
        while let Some(inc) = ep.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let Ok(conn) = inc.await else { return };
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let body = body.clone();
                    tokio::spawn(async move {
                        // The size of the answer, and what an upload sends
                        // after it.
                        let (mut left, mut seen) = (0u64, 0);
                        loop {
                            match recv.read_chunk(usize::MAX, true).await {
                                Ok(Some(chunk)) => {
                                    for b in chunk.bytes.iter().take(8 - 8.min(seen)) {
                                        left = left << 8 | u64::from(*b);
                                    }
                                    seen += chunk.bytes.len();
                                }
                                Ok(None) if seen >= 8 => break,
                                _ => return,
                            }
                        }
                        while left > 0 {
                            let n = left.min(body.len() as u64) as usize;
                            let sent = if copy {
                                send.write_all(&ZEROS[..n]).await.is_ok()
                            } else {
                                send.write_chunk(body.slice(..n)).await.is_ok()
                            };
                            if !sent {
                                return;
                            }
                            left -= n as u64;
                        }
                        let _ = send.finish();
                    });
                }
            });
        }
    });
}
