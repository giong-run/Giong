//! What an application sees must not depend on the engine: every test
//! here passes on quinn-proto; run them with `GIONG_QUIC_ENGINE=native`
//! for the native one.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use giong_quic::{ClientConfig, Connection, Endpoint, ServerConfig, TransportConfig};

const ALPN: &[u8] = b"giong-test";

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

struct Ends {
    server: Endpoint,
    client: Endpoint,
    cfg: ClientConfig,
    addr: SocketAddr,
}

fn ends(server: TransportConfig, client: TransportConfig) -> Ends {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let pem = cert.cert.pem();
    let sc = ServerConfig::from_pem(pem.as_bytes(), cert.key_pair.serialize_pem().as_bytes())
        .unwrap()
        .alpn(&[ALPN])
        .transport(server);
    let cfg = ClientConfig::with_root_pem(pem.as_bytes())
        .unwrap()
        .alpn(&[ALPN])
        .transport(client);
    let server = Endpoint::server(any(), sc).unwrap();
    let addr = server.local_addr().unwrap();
    Ends {
        server,
        client: Endpoint::client(any()).unwrap(),
        cfg,
        addr,
    }
}

impl Ends {
    async fn pair(&self) -> (Connection, Connection) {
        let c = self
            .client
            .connect(self.addr, "localhost", &self.cfg)
            .await
            .unwrap();
        (c, self.server.accept().await.unwrap())
    }
}

async fn within<T>(secs: u64, what: &str, f: impl Future<Output = T>) -> T {
    giong::time::timeout(Duration::from_secs(secs), f)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

/// The peer may open another stream once one is over, and the application
/// need not have read it: it hears of it though nothing else is sent. The
/// peer has to be told, for it has nothing to send before.
#[test]
fn a_stream_nobody_reads_gives_its_place_back() {
    giong::block_on(async {
        for reset in [false, true] {
            let one = TransportConfig::default().max_streams(1, 1);
            let e = ends(one, TransportConfig::default());
            let (c, s) = e.pair().await;
            for n in 0..5 {
                let what = format!("no place for stream {n}, reset: {reset}");
                let mut send = within(3, &what, c.open_uni()).await.unwrap();
                send.write_all(b"some").await.unwrap();
                let recv = s.accept_uni().await.unwrap();
                if reset {
                    send.reset(1);
                } else {
                    send.finish().unwrap();
                }
                send.acknowledged().await.unwrap();
                // Until the last of the acknowledgements is there too.
                giong::time::sleep(Duration::from_millis(60)).await;
                drop(recv);
            }
        }
    });
}

/// What a peer sends and nobody reads stays within the connection's
/// window, however many streams it had reset before: the bytes of one that
/// was reset and then dropped unread count as read once, not twice.
#[test]
fn streams_that_were_reset_do_not_widen_the_connection_window() {
    const STREAM: usize = 16 << 10;
    giong::block_on(async {
        let narrow = TransportConfig::default().windows(STREAM as u32, 4 * STREAM as u32);
        let e = ends(narrow, TransportConfig::default());
        let (c, s) = e.pair().await;
        for n in 0..20 {
            let what = format!("no window for stream {n}");
            let mut send = c.open_uni().await.unwrap();
            within(3, &what, send.write_all(&[1; STREAM]))
                .await
                .unwrap();
            let recv = s.accept_uni().await.unwrap();
            giong::time::sleep(Duration::from_millis(5)).await;
            send.reset(1);
            send.acknowledged().await.unwrap();
            drop(recv);
        }
        let (before, mut sends) = (s.stats().received_bytes, Vec::new());
        for _ in 0..20 {
            let mut send = c.open_uni().await.unwrap();
            let body = [1; STREAM];
            // It waits for good where the window has no room for it.
            let _ = giong::time::timeout(Duration::from_millis(50), send.write_all(&body)).await;
            sends.push(send);
        }
        let came = || (s.stats().received_bytes - before) as usize / STREAM;
        within(10, "not even the window came", async {
            while came() < 3 {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        giong::time::sleep(Duration::from_millis(200)).await;
        // With room for headers and for what loopback loses.
        assert!(came() < 8, "{} times 16 KiB came, not 4", came());
    });
}
