//! Downloads, small requests and answers of 1 MB over a real interface: the
//! program of the measurements in this directory (see README.md). It is an
//! example of giong-quic there: copied to giong-quic/examples/full_socket.rs.
//!
//! full_socket server CERT ADDR
//! full_socket client CERT ADDR bulk|small|mid SECS
//!
//! WORKERS in the environment is how many workers the server has, 1 if unset;
//! BUSY, for how many microseconds of each pass a worker does something else.
use giong_quic::{ClientConfig, Connection, Endpoint, ServerConfig};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const BULK: usize = 1 << 30;
const MID: usize = 1_000_000;
const SMALL: usize = 100;

/// Answers each stream with as many bytes as it asks for, and says at the end
/// what it sent and took for lost.
async fn serve(c: Connection, no: usize) {
    let c = std::rc::Rc::new(c);
    let bulk = std::rc::Rc::new(std::cell::Cell::new(false));
    while let Ok((mut tx, mut rx)) = c.accept_bi().await {
        let bulk = bulk.clone();
        giong::spawn(async move {
            let Ok(asked) = rx.read_to_end(20).await else {
                return;
            };
            let n: usize = String::from_utf8(asked).unwrap().parse().unwrap();
            bulk.set(bulk.get() | (n == BULK));
            let piece = bytes::Bytes::from(vec![7; 1 << 20]);
            let mut left = n;
            while left > 0 {
                let len = left.min(piece.len());
                if tx.write_chunk(piece.slice(..len)).await.is_err() {
                    return;
                }
                left -= len;
            }
            let _ = tx.finish();
        });
    }
    let s = c.stats();
    println!(
        "server conn={no} bulk={} sent_bytes={} sent_packets={} lost_packets={}",
        bulk.get(),
        s.sent_bytes,
        s.sent_packets,
        s.lost_packets
    );
}

async fn get(c: &Connection, n: usize, got: &std::cell::Cell<usize>) -> io::Result<()> {
    let (mut tx, mut rx) = c.open_bi().await?;
    tx.write_all(n.to_string().as_bytes()).await?;
    tx.finish()?;
    while let Some(piece) = rx.read().await? {
        got.set(got.get() + piece.len());
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (role, cert) = (args[0].as_str(), args[1].as_str());
    let addr: std::net::SocketAddr = args[2].parse().unwrap();
    let workers = std::env::var("WORKERS").map_or(1, |n| n.parse().unwrap());
    let rt = giong::Builder::new()
        .workers(if role == "server" { workers } else { 1 })
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER);
    if role == "server" {
        let k = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let (pem, key) = (k.cert.pem(), k.key_pair.serialize_pem());
        let cfg = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
        let cfg = cfg.alpn(&[b"x"]);
        let cert = cert.to_string();
        rt.build()
            .unwrap()
            .run(move |_| {
                let (cfg, cert, pem) = (cfg.clone(), cert.clone(), pem.clone());
                async move {
                    if let Ok(us) = std::env::var("BUSY") {
                        let busy = Duration::from_micros(us.parse().unwrap());
                        giong::spawn(async move {
                            loop {
                                std::thread::sleep(busy);
                                giong::yield_now().await;
                            }
                        });
                    }
                    let ep = Endpoint::server(addr, cfg).unwrap();
                    std::fs::write(cert, pem).unwrap();
                    while let Some(c) = ep.accept().await {
                        static NO: AtomicUsize = AtomicUsize::new(1);
                        giong::spawn(serve(c, NO.fetch_add(1, Ordering::Relaxed)));
                    }
                }
            })
            .unwrap();
        return;
    }
    let (kind, secs) = (
        args[3].as_str(),
        Duration::from_secs(args[4].parse().unwrap()),
    );
    let cfg = ClientConfig::with_root_pem(&std::fs::read(cert).unwrap()).unwrap();
    let cfg = cfg.alpn(&[b"x"]);
    rt.block_on(async move {
        let ep = Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
        // A client's time runs from here: a connection may take long, too.
        let start = Instant::now();
        let ms = |since: Instant| since.elapsed().as_secs_f64() * 1e3;
        let c = ep.connect(addr, "localhost", &cfg).await.unwrap();
        println!("{kind} connect_ms={:.1}", ms(start));
        let got = std::cell::Cell::new(0);
        match kind {
            "bulk" => {
                let left = secs.saturating_sub(start.elapsed());
                let _ = giong::time::timeout(left, get(&c, BULK, &got)).await;
                println!("bulk bytes={} ms={:.1}", got.get(), ms(start));
            }
            "mid" => {
                let t = Instant::now();
                let r = giong::time::timeout(secs, get(&c, MID, &got)).await;
                println!("mid ms={:.1} ok={}", ms(t), matches!(r, Ok(Ok(()))));
            }
            _ => {
                while start.elapsed() < secs {
                    let t = Instant::now();
                    let r = get(&c, SMALL, &got).await;
                    println!("small ms={:.1} ok={}", ms(t), r.is_ok());
                    giong::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        c.close(0, b"");
        giong::time::sleep(Duration::from_millis(200)).await;
    })
    .unwrap();
}
