//! What an application sees must not depend on the engine: every test
//! here passes on quinn-proto; run them with `GIONG_QUIC_ENGINE=native`
//! for the native one.

use std::cell::RefCell;
use std::future::Future;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::{Duration, Instant};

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
    #[cfg_attr(not(feature = "unstable-native-quic"), allow(dead_code))]
    ca: rustls::pki_types::CertificateDer<'static>,
}

fn ends(server: TransportConfig, client: TransportConfig) -> Ends {
    ends_at(any(), server, client).unwrap()
}

fn ends_at(
    at: SocketAddr,
    server: TransportConfig,
    client: TransportConfig,
) -> std::io::Result<Ends> {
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
    let server = Endpoint::server(at, sc)?;
    let addr = server.local_addr().unwrap();
    Ok(Ends {
        server,
        client: Endpoint::client(any()).unwrap(),
        cfg,
        addr,
        ca: cert.cert.der().clone(),
    })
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
    let (start, most) = (Instant::now(), Duration::from_secs(secs));
    let r = giong::time::timeout(most, f).await;
    // `timeout` asks once more when the time is up: what is ready only then
    // was never woken.
    let r = r.ok().filter(|_| start.elapsed() < most);
    r.unwrap_or_else(|| panic!("{what}"))
}

fn few_streams() -> TransportConfig {
    TransportConfig::default().max_streams(4, 4)
}

#[test]
fn streams_ended_by_a_late_fin_give_their_credit_back() {
    giong::block_on(async {
        let e = ends(few_streams(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let seen = Rc::new(RefCell::new(0));
        let at = seen.clone();
        giong::spawn(async move {
            while let Ok(mut r) = s.accept_uni().await {
                while let Some(b) = r.read().await.unwrap() {
                    *at.borrow_mut() += b.len();
                }
            }
        });
        for n in 0..20 {
            let what = format!("no credit for stream {n}");
            let mut send = within(3, &what, c.open_uni()).await.unwrap();
            send.write_all(b"body").await.unwrap();
            while *seen.borrow() < 4 * (n + 1) {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            send.finish().unwrap();
        }
    });
}

#[test]
fn streams_reset_before_they_are_taken_are_bounded() {
    giong::block_on(async {
        let e = ends(few_streams(), TransportConfig::default());
        let (c, s) = e.pair().await;
        // The application takes bidirectional streams only.
        giong::spawn(async move { while s.accept_bi().await.is_ok() {} });
        let start = Instant::now();
        let mut opened = 0;
        while start.elapsed() < Duration::from_millis(500) {
            let open = giong::time::timeout(Duration::from_millis(100), c.open_uni());
            let Ok(send) = open.await else { break };
            let mut send = send.unwrap();
            send.write_all(b"x").await.unwrap();
            send.reset(1);
            opened += 1;
        }
        assert!(opened <= 8, "{opened} streams, and the limit is 4");
    });
}

/// One small packet from another port of a client 40 ms away (a NAT that
/// rebound it): the server's worker goes on with everything else while the
/// new path is validated.
#[cfg(feature = "unstable-native-quic")]
#[test]
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn a_client_that_moves_does_not_stop_the_worker() {
    use giong_quic::native::conn::Config;
    use giong_quic::native::endpoint;
    use giong_quic::native::stream::Dir;
    use std::net::UdpSocket;

    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (to, server) = (e.addr, e.server);
        giong::spawn(async move {
            while let Some(conn) = server.accept().await {
                giong::spawn(async move { while conn.accept_uni().await.is_ok() {} });
            }
        });
        // Any other task of the worker: the longest it had to wait.
        let longest = Rc::new(RefCell::new(Duration::ZERO));
        let gap = longest.clone();
        giong::spawn(async move {
            loop {
                let before = Instant::now();
                giong::time::sleep(Duration::from_millis(5)).await;
                let now = before.elapsed().max(*gap.borrow());
                *gap.borrow_mut() = now;
            }
        });
        let mut roots = rustls::RootCertStore::empty();
        roots.add(e.ca).unwrap();
        let ring = rustls::crypto::ring::default_provider();
        let mut tls = rustls::ClientConfig::builder_with_provider(ring.into())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        // The client, driven by hand on a thread of its own.
        let client = std::thread::spawn(move || {
            let config = endpoint::EndpointConfig::new(Config::default(), None, 2);
            let mut ep = endpoint::Endpoint::new(config);
            let name = "localhost".try_into().unwrap();
            let c = ep.connect(Instant::now(), tls.into(), name, to).unwrap();
            let (mut buf, mut out) = (vec![0; 2048], vec![0; 2048]);
            let mut pump = |sock: &UdpSocket, far: Duration, time: Duration| {
                let start = Instant::now();
                sock.set_read_timeout(Some(Duration::from_millis(5)))
                    .unwrap();
                while start.elapsed() < time {
                    while let Some(t) = ep.poll_transmit(c, Instant::now(), &mut out) {
                        sock.send_to(&out[..t.len], to).unwrap();
                    }
                    if let Ok(n) = sock.recv(&mut buf) {
                        std::thread::sleep(far);
                        ep.handle(Instant::now(), to, &mut buf[..n], None, &mut out);
                    }
                    let conn = ep.conn(c);
                    if conn.next_timeout().is_some_and(|t| t <= Instant::now()) {
                        conn.on_timeout(Instant::now());
                    }
                }
                let conn = ep.conn(c);
                assert!(conn.is_established());
                let id = conn.open(Dir::Uni).unwrap();
                conn.write(id, bytes::Bytes::from_static(b"hi"));
            };
            let home = UdpSocket::bind("127.0.0.1:0").unwrap();
            pump(&home, Duration::ZERO, Duration::from_millis(500));
            let moved = UdpSocket::bind("127.0.0.1:0").unwrap();
            pump(&moved, Duration::from_millis(40), Duration::from_secs(3));
        });
        while !client.is_finished() {
            giong::time::sleep(Duration::from_millis(20)).await;
        }
        client.join().unwrap();
        let longest = *longest.borrow();
        assert!(
            longest < Duration::from_millis(500),
            "the worker stood still for {longest:?}"
        );
    });
}

/// The peer cancels each request as soon as it sent it (HTTP/2's Rapid
/// Reset, CVE-2023-44487): the handlers that run at once stay within
/// `max_streams`.
#[test]
fn cancelled_requests_do_not_run_past_the_stream_limit() {
    giong::block_on(async {
        let e = ends(few_streams(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let running = Rc::new(RefCell::new((0, 0)));
        let count = running.clone();
        giong::spawn(async move {
            while let Ok(stream) = s.accept_bi().await {
                let count = count.clone();
                giong::spawn(async move {
                    let (_send, mut recv) = stream;
                    let _ = recv.read().await;
                    let now = count.borrow().0 + 1;
                    let most = count.borrow().1.max(now);
                    *count.borrow_mut() = (now, most);
                    // The handler's work.
                    giong::time::sleep(Duration::from_millis(300)).await;
                    count.borrow_mut().0 -= 1;
                });
            }
        });
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            let (mut send, mut recv) = within(10, "no credit", c.open_bi()).await.unwrap();
            send.write_all(b"GET").await.unwrap();
            send.reset(1);
            recv.stop(1);
        }
        let most = running.borrow().1;
        assert!(most <= 4, "{most} handlers at once, and the limit is 4");
    });
}

#[test]
fn a_huge_idle_timeout_is_refused_with_its_code() {
    giong::block_on(async {
        let e = ends(
            TransportConfig::default(),
            TransportConfig::default().idle_timeout(Duration::MAX),
        );
        let r = e.client.connect(e.addr, "localhost", &e.cfg).await;
        let e = r.err().expect("refused");
        assert!(e.to_string().contains("E3601"), "{e}");
    });
}

#[test]
fn connecting_to_no_address_fails_at_once() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        for to in ["0.0.0.0:4433", "127.0.0.1:0"] {
            let to = to.parse().unwrap();
            let what = format!("no answer to a connect to {to}");
            let r = within(3, &what, e.client.connect(to, "localhost", &e.cfg)).await;
            assert!(r.is_err());
        }
    });
}

#[test]
fn a_read_after_stop_ends() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let mut send = c.open_uni().await.unwrap();
        send.write_all(b"some").await.unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        assert_eq!(recv.read().await.unwrap().as_deref(), Some(&b"some"[..]));
        recv.stop(1);
        let r = within(3, "the read never ends", recv.read()).await;
        assert!(matches!(r, Ok(None)), "{r:?}");
    });
}

#[test]
fn a_reset_is_acknowledged_though_the_peer_had_stopped_the_stream() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        // Asked before the acknowledgement is here, and after.
        for later in [0, 100] {
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"some").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            recv.stop(1);
            assert_eq!(send.stopped().await.unwrap(), 1);
            send.reset(2);
            giong::time::sleep(Duration::from_millis(later)).await;
            let r = within(3, "no answer", send.acknowledged()).await;
            assert!(r.is_ok(), "{later} ms after the reset: {}", r.unwrap_err());
        }
    });
}

#[test]
fn a_local_close_reads_the_same() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, _s) = e.pair().await;
        let mut send = c.open_uni().await.unwrap();
        c.close(1, b"");
        let r = send.write_all(b"").await;
        assert!(r.is_ok(), "nothing to write: {}", r.unwrap_err());
        let e = send.write_all(b"x").await.unwrap_err().to_string();
        assert!(e.contains("lost: closed"), "{e}");
        assert!(!e.contains("by this side"), "{e}");
    });
}

#[test]
fn two_tasks_may_wait_in_accept() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let server = Rc::new(e.server);
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let server = server.clone();
                giong::spawn(async move { server.accept().await.is_some() })
            })
            .collect();
        giong::time::sleep(Duration::from_millis(20)).await;
        let _a = e.client.connect(e.addr, "localhost", &e.cfg).await.unwrap();
        let _b = e.client.connect(e.addr, "localhost", &e.cfg).await.unwrap();
        for t in tasks {
            assert!(within(3, "a task was never woken", t).await.unwrap());
        }
    });
}

/// 8 MiB down where the interface carries less than 1,480 bytes. Run it
/// with the loopback of a network namespace of its own at an MTU of 1,400:
/// `unshare -n sh -c 'ip link set lo mtu 1400 up; <this test> --ignored'`.
#[test]
#[ignore = "needs an interface with a small MTU"]
fn a_transfer_over_a_narrow_interface_goes_on() {
    const SIZE: usize = 8 << 20;
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let s = Rc::new(s);
        let sending = s.clone();
        giong::spawn(async move {
            let mut send = sending.open_uni().await.unwrap();
            let _ = send.write_all(&vec![7; SIZE]).await;
            let _ = send.finish();
            sending.flushed().await;
        });
        let start = Instant::now();
        let mut recv = c.accept_uni().await.unwrap();
        let mut got = 0;
        while got < SIZE && start.elapsed() < Duration::from_secs(20) {
            if let Ok(r) = giong::time::timeout(Duration::from_secs(1), recv.read()).await {
                got += r.unwrap().map_or(0, |b| b.len());
            }
        }
        let stats = s.stats();
        assert_eq!(got, SIZE, "after {:?}: {stats:?}", start.elapsed());
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    });
}

/// A client's datagrams with an Initial in them are 1,200 bytes or more
/// (RFC 9000, 14.1): a server drops shorter ones. Here with early data
/// written before the first one goes, as an HTTP/3 client does.
#[test]
fn a_resuming_client_fills_its_first_datagrams() {
    giong::block_on(async {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = cert.cert.pem();
        let sc = ServerConfig::from_pem(pem.as_bytes(), cert.key_pair.serialize_pem().as_bytes())
            .unwrap()
            .alpn(&[ALPN])
            .early_data(true);
        let cfg = ClientConfig::with_root_pem(pem.as_bytes())
            .unwrap()
            .alpn(&[ALPN])
            .early_data(true);
        let server = Endpoint::server(any(), sc).unwrap();
        let client = Endpoint::client(any()).unwrap();
        let addr = server.local_addr().unwrap();
        let first = client.connect_early(addr, "localhost", &cfg).await.unwrap();
        let s = server.accept().await.unwrap();
        let mut hello = s.open_uni().await.unwrap();
        hello.write_all(b"x").await.unwrap();
        // The ticket is with the client by now.
        first.accept_uni().await.unwrap().read().await.unwrap();
        drop(first);

        // The same server name somewhere the datagrams can be seen.
        let wire = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        wire.set_nonblocking(true).unwrap();
        let to = wire.local_addr().unwrap();
        let conn = client.connect_early(to, "localhost", &cfg).await.unwrap();
        let (mut send, recv) = conn.open_bi().await.unwrap();
        assert!(recv.is_early());
        send.write_all(b"early").await.unwrap();
        giong::time::sleep(Duration::from_millis(100)).await;
        let mut buf = [0; 65536];
        let mut sizes = Vec::new();
        while let Ok(n) = wire.recv(&mut buf) {
            // A long header of type Initial, the QUIC bit set or not.
            if buf[0] & 0xb0 == 0x80 {
                sizes.push(n);
            }
        }
        assert!(
            !sizes.is_empty() && sizes.iter().all(|&n| n >= 1200),
            "{sizes:?}"
        );
    });
}

/// A ticket reminds the client of the limits it came with, and its early
/// data keeps within them: a server that has lowered one since takes none,
/// or the client ends the connection over it (RFC 9000, 7.4.1).
#[test]
fn a_server_that_lowered_a_limit_refuses_early_data() {
    giong::block_on(async {
        let limits = |streams, stream, connection| {
            TransportConfig::default()
                .max_streams(streams, streams)
                .windows(stream, connection)
        };
        let uni = |n| limits(50, 1 << 18, 1 << 20).max_streams(50, n);
        for (now, takes) in [
            (limits(50, 1 << 18, 1 << 20), true),
            (limits(60, 1 << 19, 1 << 21), true),
            (limits(49, 1 << 18, 1 << 20), false),
            (limits(50, 1 << 17, 1 << 20), false),
            (limits(50, 1 << 18, 1 << 19), false),
            (uni(49), false),
        ] {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let pem = cert.cert.pem();
            let key = cert.key_pair.serialize_pem();
            let sc = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes())
                .unwrap()
                .alpn(&[ALPN])
                .early_data(true);
            let cfg = ClientConfig::with_root_pem(pem.as_bytes())
                .unwrap()
                .alpn(&[ALPN])
                .early_data(true);
            // Both have the session cache of the one configuration.
            let first = sc.clone().transport(limits(50, 1 << 18, 1 << 20));
            let first = Endpoint::server(any(), first).unwrap();
            let second = Endpoint::server(any(), sc.transport(now.clone())).unwrap();
            let client = Endpoint::client(any()).unwrap();
            let to = first.local_addr().unwrap();
            let c = client.connect_early(to, "localhost", &cfg).await.unwrap();
            let s = first.accept().await.unwrap();
            let mut hello = s.open_uni().await.unwrap();
            hello.write_all(b"x").await.unwrap();
            // The ticket is with the client by now.
            c.accept_uni().await.unwrap().read().await.unwrap();

            let to = second.local_addr().unwrap();
            let c = client.connect_early(to, "localhost", &cfg).await.unwrap();
            assert!(c.open_bi().await.unwrap().0.is_early());
            let took = within(5, "the handshake", c.handshake()).await;
            assert_eq!(took.expect("the connection holds"), takes, "{now:?}");
            let (mut send, _recv) = c.open_bi().await.unwrap();
            send.write_all(b"x").await.unwrap();
        }
    });
}

/// `idle_timeout(0)` is no idle timeout (RFC 9000, 18.2): the other
/// side's holds, if it has one. (quinn-proto takes a timeout of zero for
/// "over at once": it is told of none.)
#[test]
fn a_side_without_an_idle_timeout_stays_connected() {
    let off = || TransportConfig::default().idle_timeout(Duration::ZERO);
    for (server, client) in [
        (off(), TransportConfig::default()),
        (TransportConfig::default(), off()),
        (off(), off()),
    ] {
        giong::block_on(async {
            let e = ends(server, client);
            let (c, s) = within(5, "the server answers no one", e.pair()).await;
            giong::time::sleep(Duration::from_millis(1500)).await;
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"still here").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            let got = recv.read().await.unwrap();
            assert_eq!(got.as_deref(), Some(&b"still here"[..]));
        });
    }
}

/// The words of an error, without its code's name and the fix.
fn words(e: std::io::Error) -> String {
    let all = e.to_string();
    let end = all.find(". Fix: ").unwrap_or(all.len());
    all[..end].to_string()
}

/// `f`, or "waits" when it is still not done after a while.
async fn or_waits<T>(f: impl Future<Output = std::io::Result<T>>) -> String {
    match giong::time::timeout(Duration::from_millis(300), f).await {
        Ok(Ok(_)) => "ok".into(),
        Ok(Err(e)) => words(e),
        Err(_) => "waits".into(),
    }
}

async fn a_while() {
    giong::time::sleep(Duration::from_millis(50)).await;
}

/// Of the stream, not of its connection, which goes on.
const OVER: &str = "GIONG-E3603: the stream is closed: it was finished or reset";

/// Before its end is acknowledged and after.
#[test]
fn a_finished_stream_takes_nothing_more() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, _s) = e.pair().await;
        // The receiving half stays open.
        let (mut send, _recv) = c.open_bi().await.unwrap();
        send.write_all(b"some").await.unwrap();
        assert!(c.set_priority(send.id(), 1));
        send.finish().unwrap();
        for acknowledged in [false, true] {
            if acknowledged {
                send.acknowledged().await.unwrap();
                assert!(!c.set_priority(send.id(), 2), "its sending side is over");
                assert_eq!(or_waits(send.stopped()).await, OVER);
            }
            let again = send.finish().expect_err("finished twice");
            assert_eq!(words(again), OVER, "{acknowledged}");
            assert_eq!(or_waits(send.write_all(b"x")).await, OVER);
            assert_eq!(or_waits(send.write_all(b"")).await, "ok");
        }
    });
}

#[test]
fn a_reset_stream_takes_nothing_more() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, _s) = e.pair().await;
        let (mut send, _recv) = c.open_bi().await.unwrap();
        send.write_all(b"some").await.unwrap();
        send.reset(1);
        assert_eq!(or_waits(send.write_all(b"x")).await, OVER);
        assert_eq!(words(send.finish().unwrap_err()), OVER);
        send.acknowledged().await.unwrap();
        assert!(!c.set_priority(send.id(), 2), "its sending side is over");
        assert_eq!(or_waits(send.write_all(b"x")).await, OVER);
    });
}

/// The peer answers a stop with a reset: whoever stopped the stream reads
/// its end before that and after.
#[test]
fn a_reader_that_stopped_does_not_see_the_reset_that_answers() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        for reset_first in [false, true] {
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"some").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            if reset_first {
                send.reset(9);
                a_while().await;
            }
            recv.stop(1);
            for _ in 0..2 {
                let r = within(3, "the read never ends", recv.read()).await;
                assert!(matches!(r, Ok(None)), "{reset_first}: {r:?}");
                send.reset(9);
                a_while().await;
            }
        }
    });
}

/// Never "the end": that would make a stream cut short a whole one.
#[test]
fn a_stream_the_peer_reset_says_so_each_time_it_is_read() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let mut send = c.open_uni().await.unwrap();
        send.write_all(b"some").await.unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        recv.read().await.unwrap();
        send.reset(9);
        for time in ["first", "second", "third"] {
            let r = within(3, "the read never ends", recv.read()).await;
            let code = r.as_ref().err().and_then(giong_quic::reset_code);
            assert_eq!(code, Some(9), "{time}: {r:?}");
        }
        assert!(recv.read_to_end(10).await.is_err());
    });
}

/// Whatever is asked of a stream whose early data the server refused.
#[test]
fn every_use_of_a_refused_early_stream_fails() {
    giong::block_on(async {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = cert.cert.pem();
        // Each with a session cache of its own.
        let server = || {
            let key = cert.key_pair.serialize_pem();
            let sc = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
            Endpoint::server(any(), sc.alpn(&[ALPN]).early_data(true)).unwrap()
        };
        let (first, second) = (server(), server());
        let cfg = ClientConfig::with_root_pem(pem.as_bytes())
            .unwrap()
            .alpn(&[ALPN])
            .early_data(true);
        let client = Endpoint::client(any()).unwrap();
        let to = first.local_addr().unwrap();
        let c = client.connect_early(to, "localhost", &cfg).await.unwrap();
        assert!(!c.handshake().await.unwrap(), "no ticket yet");
        let s = first.accept().await.unwrap();
        let mut hello = s.open_uni().await.unwrap();
        hello.write_all(b"x").await.unwrap();
        // The ticket is with the client by now.
        c.accept_uni().await.unwrap().read().await.unwrap();

        let to = second.local_addr().unwrap();
        let c = client.connect_early(to, "localhost", &cfg).await.unwrap();
        let (mut send, mut recv) = c.open_bi().await.unwrap();
        assert!(send.is_early() && recv.is_early());
        send.write_all(b"early").await.unwrap();
        assert!(!c.handshake().await.unwrap());
        let refused = |r: std::io::Result<()>, what: &str| {
            let e = r.expect_err(what).to_string();
            assert!(e.contains("GIONG-E3605"), "{what}: {e}");
        };
        refused(send.write_all(b"x").await, "write_all");
        refused(send.write_all(b"").await, "write_all of nothing");
        refused(send.write_chunk(bytes::Bytes::new()).await, "write_chunk");
        refused(send.stopped().await.map(drop), "stopped");
        refused(send.finish(), "finish");
        refused(send.acknowledged().await, "acknowledged");
        send.reset(1);
        refused(send.acknowledged().await, "acknowledged after a reset");
        refused(recv.read().await.map(drop), "read");
        recv.stop(1);
        refused(recv.read().await.map(drop), "read after a stop");
        assert!(!c.set_priority(send.id(), 1));
        within(3, "nothing to flush", c.flushed()).await;
        // The numbers start again.
        let (send, _recv) = c.open_bi().await.unwrap();
        assert_eq!((send.id(), send.is_early()), (0, false));
    });
}

/// The words are for people, and a log that is searched for them does not
/// care which engine wrote them.
#[test]
fn a_connect_that_fails_says_the_same() {
    const CONNECT: &str = "GIONG-E3602: the QUIC connection could not be set up: ";
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let other = ends(TransportConfig::default(), TransportConfig::default());
        let failed = async |to: SocketAddr, name: &str, cfg: &ClientConfig| {
            let r = within(10, "no answer", e.client.connect(to, name, cfg)).await;
            let words = words(r.err().expect("refused"));
            words.strip_prefix(CONNECT).expect(&words).to_string()
        };
        for name in ["", "bad name", "[::1]", "a..b"] {
            let want = format!("invalid server name: {name}");
            assert_eq!(failed(e.addr, name, &e.cfg).await, want);
        }
        let to = "0.0.0.0:4433".parse().unwrap();
        let want = "invalid remote address: 0.0.0.0:4433";
        assert_eq!(failed(to, "localhost", &e.cfg).await, want);
        assert_eq!(
            failed(e.addr, "localhost", &other.cfg).await,
            "the cryptographic handshake failed: error 51: invalid peer certificate: BadSignature"
        );
        let wrong = failed(e.addr, "example.com", &e.cfg).await;
        let want = "the cryptographic handshake failed: error 42: invalid peer certificate: \
                    certificate not valid for name \"example.com\"";
        assert!(wrong.starts_with(want), "{wrong}");
        assert_eq!(
            failed(e.addr, "localhost", &e.cfg.clone().alpn(&[b"other"])).await,
            "aborted by peer: the cryptographic handshake failed: error 120: peer doesn't \
             support any known protocol"
        );
        // An endpoint that is closed and still has a connection.
        let (_c, _s) = e.pair().await;
        drop(e.server);
        assert_eq!(
            {
                let r = e.client.connect(e.addr, "localhost", &e.cfg);
                words(within(10, "no answer", r).await.err().expect("refused"))
            },
            format!("{CONNECT}aborted by peer: the server refused to accept a new connection")
        );
    });
}

/// What came before the connection ended is still there to read; then the
/// reason it ended, and everything else says that at once.
#[test]
fn a_connection_that_is_over_says_why_wherever_it_is_asked() {
    const LOST: &str = "GIONG-E3603: the QUIC connection was lost: ";
    for (code, reason, peer_reads) in [
        (7, &b"bye"[..], "closed by peer: bye (code 7)"),
        (u32::MAX, b"", "closed by peer: 4294967295"),
        (3, b"a\xffb", "closed by peer: a\u{fffd}b (code 3)"),
    ] {
        giong::block_on(async {
            let e = ends(TransportConfig::default(), TransportConfig::default());
            let (c, s) = e.pair().await;
            let mut sides = Vec::new();
            for (me, other) in [(&c, &s), (&s, &c)] {
                let mut theirs = other.open_uni().await.unwrap();
                theirs.write_all(b"one").await.unwrap();
                sides.push((me, me.accept_uni().await.unwrap(), theirs));
            }
            let mut streams = Vec::new();
            for (me, recv, theirs) in sides {
                let mut one = me.open_uni().await.unwrap();
                let mut two = me.open_uni().await.unwrap();
                one.write_all(b"x").await.unwrap();
                two.write_all(b"x").await.unwrap();
                streams.push((recv, one, two, theirs));
            }
            a_while().await;
            s.close(code, reason);
            s.close(code ^ 1, b"the second one");
            a_while().await;
            let mut streams = streams.into_iter();
            for (conn, why) in [(&c, peer_reads), (&s, "closed")] {
                let want = format!("{LOST}{why}");
                let (mut recv, mut one, mut two, _theirs) = streams.next().unwrap();
                assert_eq!(or_waits(conn.accept_bi()).await, want);
                // The two the other side opened before the end; who closes
                // the connection wants none.
                for _ in 0..if why == "closed" { 0 } else { 2 } {
                    assert_eq!(or_waits(conn.accept_uni()).await, "ok");
                }
                assert_eq!(or_waits(conn.accept_uni()).await, want);
                assert_eq!(or_waits(conn.open_bi()).await, want);
                assert_eq!(or_waits(conn.open_uni()).await, want);
                assert!(!conn.handshake().await.unwrap());
                within(3, "nothing is flushed any more", conn.flushed()).await;
                assert_eq!(or_waits(one.write_all(b"")).await, "ok");
                assert_eq!(or_waits(one.write_all(b"x")).await, want);
                assert_eq!(or_waits(one.stopped()).await, want);
                assert_eq!(or_waits(one.acknowledged()).await, want);
                assert!(one.finish().is_ok());
                assert_eq!(or_waits(one.write_all(b"x")).await, want);
                assert_eq!(or_waits(one.acknowledged()).await, want);
                two.reset(1);
                assert_eq!(or_waits(two.acknowledged()).await, want);
                assert_eq!(recv.read().await.unwrap().as_deref(), Some(&b"one"[..]));
                assert_eq!(or_waits(recv.read()).await, want);
                assert_eq!(or_waits(recv.read()).await, want);
                assert_ne!(conn.remote_addr().port(), 0);
                assert!(conn.stats().received_datagrams > 0);
            }
        });
    }
}

/// `accept`, `accept_uni`, `read`, `open_uni`, `acknowledged` and `stopped`
/// dropped while they waited, then asked again; a write dropped half way
/// leaves a first part of its bytes.
#[test]
fn a_future_dropped_while_it_waits_loses_nothing() {
    giong::block_on(async {
        let narrow = TransportConfig::default()
            .max_streams(2, 2)
            .windows(1000, 4000);
        let e = ends(narrow, TransportConfig::default());
        assert!(
            giong::time::timeout(Duration::from_millis(20), e.server.accept())
                .await
                .is_err()
        );
        let (c, s) = e.pair().await;
        assert_eq!(or_waits(s.accept_uni()).await, "waits");
        let mut send = c.open_uni().await.unwrap();
        send.write_all(b"one").await.unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        assert_eq!(recv.read().await.unwrap().as_deref(), Some(&b"one"[..]));
        assert_eq!(or_waits(recv.read()).await, "waits");
        assert_eq!(or_waits(send.stopped()).await, "waits");
        assert_eq!(or_waits(send.acknowledged()).await, "waits");
        let data: Vec<u8> = (0..3000).map(|i| i as u8).collect();
        assert_eq!(or_waits(send.write_all(&data)).await, "waits");
        send.finish().unwrap();
        let got = recv.read_to_end(4000).await.unwrap();
        assert!(!got.is_empty() && data.starts_with(&got), "{}", got.len());
        within(3, "never acknowledged", send.acknowledged())
            .await
            .unwrap();

        let one = within(3, "no credit", c.open_uni()).await.unwrap();
        let two = within(3, "no credit", c.open_uni()).await.unwrap();
        assert_eq!(or_waits(c.open_uni()).await, "waits");
        // Its number was not used up by the future that was dropped.
        drop(one);
        let next = within(3, "no credit", async {
            loop {
                let open = giong::time::timeout(Duration::from_millis(50), c.open_uni());
                if let Ok(r) = open.await {
                    return r;
                }
                while let Ok(Ok(mut r)) =
                    giong::time::timeout(Duration::from_millis(5), s.accept_uni()).await
                {
                    let _ = r.read().await;
                }
            }
        });
        assert_eq!(next.await.unwrap().id(), two.id() + 4);

        // A connect given up is a connection given up: the server's end of
        // it goes too, and the client can connect again.
        let attempt = e.client.connect(e.addr, "localhost", &e.cfg);
        let _ = giong::time::timeout(Duration::from_micros(1), attempt).await;
        let again = e.client.connect(e.addr, "localhost", &e.cfg);
        within(10, "no second connection", again).await.unwrap();
    });
}

/// Streams are taken in the order of their numbers, and one brings those
/// below it.
#[test]
fn streams_come_in_the_order_of_their_numbers() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let (first, _r1) = c.open_bi().await.unwrap();
        let (mut second, _r2) = c.open_bi().await.unwrap();
        assert_eq!((first.id(), second.id()), (0, 4));
        assert_eq!(s.open_bi().await.unwrap().0.id(), 1);
        assert_eq!(c.open_uni().await.unwrap().id(), 2);
        assert_eq!(s.open_uni().await.unwrap().id(), 3);
        // Nothing was written: nobody knows of them.
        assert_eq!(or_waits(s.accept_bi()).await, "waits");
        second.write_all(b"x").await.unwrap();
        let (mut a, _ra) = within(3, "no stream", s.accept_bi()).await.unwrap();
        let (b, _rb) = within(3, "no stream", s.accept_bi()).await.unwrap();
        assert_eq!((a.id(), b.id()), (0, 4));
        // The server may answer on one the client has not written on.
        a.write_all(b"y").await.unwrap();
    });
}

/// No credit is something to wait for, not an error.
#[test]
fn limits_of_zero_make_the_peer_wait() {
    giong::block_on(async {
        let none = TransportConfig::default().max_streams(0, 0);
        let e = ends(none, TransportConfig::default());
        let (c, _s) = e.pair().await;
        assert_eq!(or_waits(c.open_bi()).await, "waits");
        assert_eq!(or_waits(c.open_uni()).await, "waits");
        let none = TransportConfig::default().windows(0, 0);
        let e = ends(none, TransportConfig::default());
        let (c, _s) = e.pair().await;
        let mut send = c.open_uni().await.unwrap();
        assert_eq!(or_waits(send.write_all(b"x")).await, "waits");
        c.close(1, b"");
        let want = "GIONG-E3603: the QUIC connection was lost: closed";
        assert_eq!(or_waits(send.write_all(b"x")).await, want);
    });
}

/// An interval longer than the clock can count to is one that never comes.
#[test]
fn a_keep_alive_that_never_comes_is_none() {
    giong::block_on(async {
        let long = TransportConfig::default().keep_alive(Some(Duration::MAX));
        let e = ends(long.clone(), long);
        let (c, s) = within(5, "no connection", e.pair()).await;
        let mut send = c.open_uni().await.unwrap();
        send.write_all(b"x").await.unwrap();
        s.accept_uni().await.unwrap().read().await.unwrap();
    });
}

/// The counters of both ends of a connection with no loss add up.
#[test]
fn the_counters_of_two_ends_agree() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        assert_eq!(c.stats().congestion_window, 12_000);
        let mut send = c.open_uni().await.unwrap();
        send.write_all(&[7; 5000]).await.unwrap();
        send.finish().unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        assert_eq!(recv.read_to_end(5000).await.unwrap().len(), 5000);
        send.acknowledged().await.unwrap();
        // Until nothing is on its way any more.
        within(10, "the ends never agree", async {
            loop {
                let (a, b) = (c.stats(), s.stats());
                // quinn-proto's server leaves out the client's first one.
                let first = a.sent_datagrams - b.received_datagrams <= 1
                    && a.sent_bytes - b.received_bytes <= 1200;
                let back = (b.sent_datagrams, b.sent_bytes);
                // A datagram the machine dropped is counted as lost.
                let lost = a.lost_packets + b.lost_packets > 0;
                if (first && back == (a.received_datagrams, a.received_bytes)) || lost {
                    assert!(a.sent_bytes > 5000 && a.sent_packets >= a.sent_datagrams);
                    assert!((1200..=1452).contains(&a.mtu), "{a:?}");
                    assert!(a.rtt > Duration::ZERO && b.rtt > Duration::ZERO);
                    return;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    });
}

/// A NAT gives the client another port, or someone sends its packet on from
/// an address of their choice: the connection's address is the new one once
/// the peer has shown that it is there, not before (RFC 9000, 9.3).
#[test]
fn an_address_nobody_has_answered_from_is_not_the_peers() {
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        // Between the two: the client's datagrams reach the server from
        // `home`, later from `other`.
        let front = Arc::new(UdpSocket::bind(any()).unwrap());
        let home = Arc::new(UdpSocket::bind(any()).unwrap());
        let other = Arc::new(UdpSocket::bind(any()).unwrap());
        let (at, to) = (front.local_addr().unwrap(), e.addr);
        let (first, second) = (home.local_addr().unwrap(), other.local_addr().unwrap());
        let moved = Arc::new(AtomicBool::new(false));
        let answers = Arc::new(AtomicBool::new(false));
        // The threads end with the test. A port they kept would be missed by
        // a test that waits for its own to be free, if it was that one.
        let over = Arc::new(AtomicBool::new(false));
        let next = {
            let over = over.clone();
            move |socket: &UdpSocket, buf: &mut [u8]| loop {
                use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
                match socket.recv_from(buf) {
                    _ if over.load(Ordering::SeqCst) => return None,
                    Err(e) if matches!(e.kind(), Interrupted | TimedOut | WouldBlock) => {}
                    got => return got.ok(),
                }
            }
        };
        for socket in [&front, &home, &other] {
            let look = Duration::from_millis(50);
            socket.set_read_timeout(Some(look)).unwrap();
        }
        let client = Arc::new(Mutex::new(None));
        let back = |from: Arc<UdpSocket>, open: Arc<AtomicBool>| {
            let (front, client, next) = (front.clone(), client.clone(), next.clone());
            std::thread::spawn(move || {
                let mut buf = [0; 65536];
                while let Some((n, _)) = next(&from, &mut buf) {
                    let client = *client.lock().unwrap();
                    if let Some(client) = client.filter(|_| open.load(Ordering::SeqCst)) {
                        let _ = front.send_to(&buf[..n], client);
                    }
                }
            })
        };
        let there = back(home.clone(), Arc::new(AtomicBool::new(true)));
        let elsewhere = back(other.clone(), answers.clone());
        let on = moved.clone();
        let forth = std::thread::spawn(move || {
            let mut buf = [0; 65536];
            while let Some((n, from)) = next(&front, &mut buf) {
                *client.lock().unwrap() = Some(from);
                let by = [&home, &other][usize::from(on.load(Ordering::SeqCst))];
                let _ = by.send_to(&buf[..n], to);
            }
        });
        let c = e.client.connect(at, "localhost", &e.cfg).await.unwrap();
        let s = e.server.accept().await.unwrap();
        let mut send = c.open_uni().await.unwrap();
        send.write_all(b"at home").await.unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        recv.read().await.unwrap();
        assert_eq!(s.remote_addr(), first);
        moved.store(true, Ordering::SeqCst);
        send.write_all(b"from elsewhere").await.unwrap();
        recv.read().await.unwrap();
        assert_eq!(s.remote_addr(), first, "nobody has answered from {second}");
        answers.store(true, Ordering::SeqCst);
        within(20, "never at its new address", async {
            while s.remote_addr() != second {
                assert_eq!(s.remote_addr(), first);
                send.write_all(b"more").await.unwrap();
                recv.read().await.unwrap();
                giong::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        over.store(true, Ordering::SeqCst);
        for thread in [there, elsewhere, forth] {
            thread.join().unwrap();
        }
    });
}

/// What `bind` makes of `[::]` at a port that no IPv4 socket has. For port 0
/// macOS looks only at IPv6 sockets: another test's server on `127.0.0.1`
/// can have the port it gives, and gets what is sent there (#1316). A port
/// asked for by number is refused then, there and on Linux; also when
/// another test took it a moment ago, and then the next one is tried.
fn on_both<T>(bind: impl Fn(SocketAddr) -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        // Not one of giong's, which io_uring closes a little later.
        let free = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        tries += 1;
        match bind(SocketAddr::new("::".parse().unwrap(), port)) {
            Err(e) if e.kind() == ErrorKind::AddrInUse && tries < 50 => {}
            done => return done,
        }
    }
}

/// The two address families, through sockets of both: a server at `[::]`
/// has IPv4 clients too (it sees their addresses mapped into IPv6) and
/// answers each from the address it wrote to, and a client endpoint at
/// `[::]` reaches a server by its IPv4 address. Skipped where there is no
/// IPv6, or its sockets take no IPv4 (Windows); without `::1` where only
/// that is missing (a container with `disable_ipv6`).
#[test]
fn ipv4_and_ipv6_meet_on_sockets_of_both() {
    // On Linux all of 127.0.0.0/8 is this machine, and the route back to
    // the client leaves from 127.0.0.1.
    let v4 = if cfg!(target_os = "linux") {
        "127.0.0.2"
    } else {
        "127.0.0.1"
    };
    giong::block_on(async {
        let probe = match on_both(giong::net::UdpSocket::bind) {
            Ok(probe) => probe,
            Err(e) if e.kind() == ErrorKind::AddrInUse => panic!("{e}"),
            Err(_) => {
                eprintln!("no IPv6 here; skipped");
                return;
            }
        };
        let to = SocketAddr::new(v4.parse().unwrap(), probe.local_addr().unwrap().port());
        let from = giong::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        from.send_to(b"x".to_vec(), to).await.0.unwrap();
        let got = giong::time::timeout(Duration::from_secs(2), probe.recv_from()).await;
        if got.is_err() {
            eprintln!("IPv6 sockets take no IPv4 here; skipped");
            return;
        }
        for (client, host) in [("0.0.0.0", v4), ("::", v4), ("::", "::1")] {
            if giong::net::UdpSocket::bind(SocketAddr::new(host.parse().unwrap(), 0)).is_err() {
                eprintln!("no {host} here; skipped");
                continue;
            }
            let what = format!("a client at {client} to {host}");
            let limits = TransportConfig::default;
            let mut e = on_both(|at| ends_at(at, limits(), limits())).unwrap();
            e.client = match client {
                "::" => on_both(Endpoint::client),
                _ => Endpoint::client(SocketAddr::new(client.parse().unwrap(), 0)),
            }
            .unwrap();
            e.addr = SocketAddr::new(host.parse().unwrap(), e.addr.port());
            let (c, s) = within(10, &what, e.pair()).await;
            assert_eq!(c.remote_addr().ip().to_canonical(), e.addr.ip(), "{what}");
            assert_eq!(
                s.remote_addr().ip().to_canonical().is_ipv4(),
                e.addr.is_ipv4(),
                "{what}"
            );
            let (mut send, mut recv) = c.open_bi().await.unwrap();
            send.write_all(&[7; 100_000]).await.unwrap();
            send.finish().unwrap();
            let (mut back, mut got) = s.accept_bi().await.unwrap();
            let got = within(10, &what, got.read_to_end(1 << 20)).await.unwrap();
            back.write_all(&got).await.unwrap();
            back.finish().unwrap();
            let echo = within(10, &what, recv.read_to_end(1 << 20)).await;
            assert_eq!(echo.unwrap().len(), 100_000, "{what}");
        }
    });
}

/// A client whose socket cannot send to the server's kind of address is
/// told so by `connect`, not by the handshake's timeout.
#[test]
fn a_server_of_the_other_address_family_is_refused_at_once() {
    for (client, server) in [("127.0.0.1:0", "[::1]:443"), ("[::1]:0", "127.0.0.1:443")] {
        giong::block_on(async {
            let e = ends(TransportConfig::default(), TransportConfig::default());
            let Ok(client) = Endpoint::client(client.parse().unwrap()) else {
                eprintln!("no {client} here; skipped");
                return;
            };
            let what = format!("no answer to connect to {server}");
            let to = server.parse().unwrap();
            let e = match within(5, &what, client.connect(to, "localhost", &e.cfg)).await {
                Ok(_) => panic!("connected to {server}"),
                Err(e) => e,
            };
            assert_eq!(
                giong::error::code(&e),
                Some(giong::error::Code::QuicConnect),
                "{e}"
            );
            assert!(e.to_string().contains("cannot reach"), "{e}");
        });
    }
}

/// It would come without a pause: thousands of packets in this half second.
#[test]
fn a_keep_alive_of_zero_is_none() {
    giong::block_on(async {
        let zero = TransportConfig::default().keep_alive(Some(Duration::ZERO));
        let e = ends(TransportConfig::default(), zero);
        let (c, _s) = e.pair().await;
        giong::time::sleep(Duration::from_millis(200)).await;
        let before = c.stats().sent_packets;
        giong::time::sleep(Duration::from_millis(500)).await;
        let sent = c.stats().sent_packets - before;
        assert!(sent < 100, "{sent} packets of an idle connection");
    });
}

/// The peer is told it in whole milliseconds, where none is zero.
#[test]
fn an_idle_timeout_under_a_millisecond_is_one() {
    giong::block_on(async {
        let short = TransportConfig::default().idle_timeout(Duration::from_micros(999));
        let e = ends(short, TransportConfig::default());
        let connect = e.client.connect(e.addr, "localhost", &e.cfg);
        let c = within(5, "the server answers no one", connect).await;
        let c = c.unwrap();
        let end = within(5, "it never times out", c.accept_uni()).await;
        assert!(end.is_err());
    });
}

/// What was acknowledged stays so when the connection ends.
#[test]
fn an_acknowledged_stream_is_so_after_the_connection_too() {
    giong::block_on(async {
        for by_reset in [false, true] {
            let e = ends(TransportConfig::default(), TransportConfig::default());
            let (c, s) = e.pair().await;
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"some").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            recv.read().await.unwrap();
            if by_reset {
                send.reset(2);
            } else {
                send.finish().unwrap();
            }
            while let Ok(Some(_)) = recv.read().await {}
            within(3, "never flushed", c.flushed()).await;
            s.close(0, b"thanks");
            let end = within(3, "not told of the end", c.accept_uni()).await;
            assert!(end.is_err());
            let r = send.acknowledged().await;
            assert!(r.is_ok(), "{by_reset}: {}", r.unwrap_err());
        }
    });
}

/// `finish` is refused once the peer has stopped the stream, and the reset
/// owed for it goes out all the same: without it the peer never opens
/// another in its place, and nothing is ever flushed.
#[test]
fn a_stream_the_peer_stopped_is_over_once_finish_is_refused() {
    giong::block_on(async {
        let one = TransportConfig::default().max_streams(1, 1);
        let e = ends(one, TransportConfig::default());
        let (c, s) = e.pair().await;
        for held in [true, false] {
            let next = within(3, "no place for another stream", c.open_uni()).await;
            let mut send = next.unwrap();
            send.write_all(b"some").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            recv.stop(7);
            assert_eq!(send.stopped().await.unwrap(), 7);
            let code = |r: std::io::Result<()>| r.as_ref().err().and_then(giong_quic::reset_code);
            assert_eq!(code(send.finish()), Some(7));
            let held = held.then_some(send);
            within(3, "never flushed", c.flushed()).await;
            if let Some(mut send) = held {
                // The reset is acknowledged: the peer's code is still what
                // became of the stream.
                assert_eq!(code(send.finish()), Some(7));
                assert_eq!(code(send.write_all(b"x").await), Some(7));
                assert_eq!(code(send.acknowledged().await), Some(7));
                assert_eq!(send.stopped().await.unwrap(), 7);
            }
        }
    });
}

/// The program resets a stream the peer has stopped, after `finish` was
/// refused for that or without: `acknowledged` waits for the reset, as ever,
/// and the peer's code is what became of the stream, also once it is over.
#[test]
fn a_reset_of_a_stopped_stream_keeps_the_peers_code() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let code = |r: std::io::Result<()>| r.as_ref().err().and_then(giong_quic::reset_code);
        // Asked before the acknowledgement is here, and after.
        for (refused, later) in [(true, 0), (true, 100), (false, 0), (false, 100)] {
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"some").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            recv.stop(7);
            assert_eq!(send.stopped().await.unwrap(), 7);
            if refused {
                assert_eq!(code(send.finish()), Some(7));
            }
            send.reset(2);
            giong::time::sleep(Duration::from_millis(later)).await;
            let r = within(3, "never acknowledged", send.acknowledged()).await;
            assert!(r.is_ok(), "{later} ms after the reset: {}", r.unwrap_err());
            let stopped = send.stopped().await.map_err(|e| e.to_string());
            assert_eq!(stopped, Ok(7), "finish refused: {refused}");
            assert_eq!(code(send.write_all(b"x").await), Some(7));
            assert_eq!(code(send.finish()), Some(7));
        }
    });
}

/// Who waits for the peer to stop a stream hears that it is over, too: once
/// all of it, or its reset, is acknowledged, no stop can come any more. No
/// other packet comes that would have the waiter look again.
#[test]
fn a_wait_for_a_stop_ends_with_the_stream() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        for reset in [false, true] {
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"some").await.unwrap();
            let mut recv = s.accept_uni().await.unwrap();
            assert_eq!(recv.read().await.unwrap().as_deref(), Some(&b"some"[..]));
            if reset {
                send.reset(1);
            } else {
                send.finish().unwrap();
            }
            let what = format!("the stream is over and stopped() waits, reset: {reset}");
            let r = within(3, &what, send.stopped()).await;
            let e = r.expect_err("nobody stopped it").to_string();
            assert!(e.contains("the stream is closed"), "{e}");
        }
    });
}

/// A writer that waits for room in the connection's window, which data of
/// another stream takes up, hears that the peer has stopped its stream: no
/// room may come for long. So does one that writes after the connection
/// ended.
#[test]
fn a_writer_without_room_hears_that_its_stream_was_stopped() {
    giong::block_on(async {
        const WINDOW: u32 = 1 << 20;
        let small = TransportConfig::default().windows(WINDOW, WINDOW);
        let e = ends(small, TransportConfig::default());
        let (c, s) = e.pair().await;
        let mut held = c.open_uni().await.unwrap();
        held.write_all(&vec![0; WINDOW as usize - 1]).await.unwrap();
        let mut send = c.open_uni().await.unwrap();
        send.write_all(b"x").await.unwrap();
        let _held = s.accept_uni().await.unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        // More than an engine takes to send later.
        let more = vec![0; 16 << 20];
        let writer = giong::spawn(async move {
            let r = within(3, "still waits for room", send.write_all(&more)).await;
            (r, send)
        });
        a_while().await;
        recv.stop(9);
        let (r, mut send) = writer.await.unwrap();
        let code = |r: std::io::Result<()>| r.as_ref().err().and_then(giong_quic::reset_code);
        assert_eq!(code(r), Some(9));
        c.close(0, b"");
        assert_eq!(code(send.write_all(b"x").await), Some(9), "after the end");
    });
}

/// A sending half that is over leaves the connection as it was, and the
/// error says which of the two is closed.
#[test]
fn a_stream_that_is_over_is_not_called_a_closed_connection() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, _s) = e.pair().await;
        let mut finished = c.open_uni().await.unwrap();
        finished.write_all(b"some").await.unwrap();
        finished.finish().unwrap();
        let mut reset = c.open_uni().await.unwrap();
        reset.write_all(b"some").await.unwrap();
        reset.reset(1);
        for mut send in [finished, reset] {
            for e in [send.write_all(b"x").await, send.finish()] {
                let e = e.expect_err("taken by a stream that is over");
                let e = e.to_string();
                assert!(e.contains("the stream is closed"), "{e}");
                assert!(!e.contains("connection was lost"), "{e}");
            }
        }
        c.open_uni().await.unwrap();
    });
}

/// Nor does a write to it wait for room in the connection's window, which
/// another stream has used up: there is nothing it could ever send.
#[test]
fn a_stream_that_is_over_does_not_wait_for_room() {
    giong::block_on(async {
        const WINDOW: u32 = 1 << 16;
        let small = TransportConfig::default().windows(WINDOW, WINDOW);
        let e = ends(small, TransportConfig::default());
        let (c, _s) = e.pair().await;
        let mut reset = c.open_uni().await.unwrap();
        reset.reset(1);
        let mut finished = c.open_uni().await.unwrap();
        finished.finish().unwrap();
        let mut full = c.open_uni().await.unwrap();
        full.write_all(&[0; WINDOW as usize]).await.unwrap();
        // Before the peer has acknowledged either end.
        for mut send in [reset, finished] {
            let r = within(3, "waits for room", send.write_all(b"x")).await;
            let e = r.expect_err("taken by a stream that is over").to_string();
            assert!(e.contains("the stream is closed"), "{e}");
        }
    });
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

/// With a limit of eight or more quinn-proto keeps up to an eighth of the
/// places for itself: a peer that holds all the others waits for good.
#[test]
fn a_place_comes_back_though_the_others_are_held() {
    giong::block_on(async {
        for max in [7, 8, 100] {
            let few = TransportConfig::default().max_streams(max, max);
            let e = ends(few, TransportConfig::default());
            let (c, s) = e.pair().await;
            let mut held = Vec::new();
            for _ in 1..max {
                let mut send = c.open_uni().await.unwrap();
                send.write_all(b"held").await.unwrap();
                held.push((send, s.accept_uni().await.unwrap()));
            }
            for n in 0..20 {
                let what = format!("limit {max}: no place for one more ({n})");
                let mut send = within(3, &what, c.open_uni()).await.unwrap();
                send.write_all(b"some").await.unwrap();
                let mut recv = s.accept_uni().await.unwrap();
                if n % 2 == 0 {
                    send.finish().unwrap();
                    recv.read_to_end(9).await.unwrap();
                } else {
                    send.reset(1);
                    send.acknowledged().await.unwrap();
                }
            }
        }
    });
}

/// What the peer acknowledged reaches the application, though the
/// connection ended before it asked. Not after a close of its own.
#[test]
fn a_stream_that_came_before_the_end_is_handed_over() {
    giong::block_on(async {
        for own in [false, true] {
            let e = ends(TransportConfig::default(), TransportConfig::default());
            let (c, s) = e.pair().await;
            let (mut two, _answer) = c.open_bi().await.unwrap();
            for send in [&mut c.open_uni().await.unwrap(), &mut two] {
                send.write_all(b"last words").await.unwrap();
                send.finish().unwrap();
                send.acknowledged().await.unwrap();
            }
            if own {
                s.close(0, b"done");
                assert!(s.accept_uni().await.is_err());
                assert!(s.accept_bi().await.is_err());
                continue;
            }
            c.close(0, b"done");
            while s.open_uni().await.is_ok() {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            let uni = s.accept_uni().await.map_err(|e| format!("uni: {e}"));
            let bi = s.accept_bi().await.map_err(|e| format!("bi: {e}"));
            for mut recv in [uni.unwrap(), bi.unwrap().1] {
                assert_eq!(recv.read_to_end(99).await.unwrap(), b"last words");
            }
            assert!(within(3, "no end", s.accept_uni()).await.is_err());
        }
    });
}

/// Why an application on the other side finds the connection over when the
/// last handle here went without a word.
const DROPPED: &str = "GIONG-E3603: the QUIC connection was lost: closed by peer: 0";

/// Until none of the endpoint's connections is left.
async fn forgotten(ep: &Endpoint, what: &str) {
    let none = async {
        while ep.connections() > 0 {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within(10, what, none).await;
}

/// Until nothing holds the UDP port at `addr` any more.
async fn free(addr: SocketAddr, what: &str) {
    let unbound = async {
        while std::net::UdpSocket::bind(addr).is_err() {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within(10, &format!("{what}: {addr} is still taken"), unbound).await;
}

/// A connection outlives its endpoint; one nobody accepted does not. The
/// socket goes with the last of them.
#[test]
fn a_dropped_endpoint_leaves_its_connections_and_then_its_socket() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let unaccepted = e.client.connect(e.addr, "localhost", &e.cfg).await;
        let unaccepted = unaccepted.unwrap();
        let from = e.client.local_addr().unwrap();
        a_while().await;
        drop(e.server);
        let r = within(5, "nobody will accept it", unaccepted.accept_uni()).await;
        assert_eq!(words(r.err().unwrap()), DROPPED);
        drop(e.client);
        for (c, s) in [(&c, &s), (&s, &c)] {
            let mut to = c.open_uni().await.unwrap();
            to.write_all(b"still here").await.unwrap();
            to.finish().unwrap();
            let mut from = within(5, "a stream", s.accept_uni()).await.unwrap();
            assert_eq!(from.read_to_end(100).await.unwrap(), b"still here");
        }
        drop(s);
        let r = within(5, "the server's end is gone", c.accept_uni()).await;
        assert_eq!(words(r.err().unwrap()), DROPPED);
        free(e.addr, "the server's socket").await;
        drop((c, unaccepted));
        free(from, "the client's socket").await;
    });
}

/// A task that owns a connection and is aborted while it waits, wherever
/// that is: the peer hears of it, and neither end keeps anything.
#[test]
fn a_connection_dropped_while_it_waits_is_closed() {
    giong::block_on(async {
        let few = || TransportConfig::default().windows(4096, 4096);
        for wait in [
            "accept_bi",
            "accept_uni",
            "open_bi",
            "open_uni",
            "read",
            "write",
            "stopped",
            "acknowledged",
            "flushed",
            "handshake",
        ] {
            let e = ends(few().max_streams(1, 1), few());
            let (c, s) = e.pair().await;
            let task = giong::spawn(async move {
                let (mut send, mut recv) = c.open_bi().await.unwrap();
                let mut uni = c.open_uni().await.unwrap();
                uni.write_all(b"x").await.unwrap();
                send.write_all(b"x").await.unwrap();
                match wait {
                    "accept_bi" => drop(c.accept_bi().await),
                    "accept_uni" => drop(c.accept_uni().await),
                    "open_bi" => drop(c.open_bi().await),
                    "open_uni" => drop(c.open_uni().await),
                    "read" => drop(recv.read().await),
                    "write" => drop(send.write_all(&[0; 100_000]).await),
                    "stopped" => drop(send.stopped().await),
                    // Not finished, so it never is.
                    "acknowledged" => drop(send.acknowledged().await),
                    "flushed" => {
                        let _ = giong::time::timeout(PAUSE, send.write_all(&[0; 100_000])).await;
                        c.flushed().await;
                    }
                    _ => drop(c.handshake().await),
                }
                std::future::pending::<()>().await;
            });
            let _taken = within(5, wait, s.accept_bi()).await.unwrap();
            giong::time::sleep(2 * PAUSE).await;
            assert_eq!((e.client.connections(), e.server.connections()), (1, 1));
            task.abort();
            let mut uni = within(5, wait, s.accept_uni()).await.unwrap();
            let r = within(5, wait, async {
                while uni.read().await?.is_some() {}
                Ok::<_, std::io::Error>(())
            })
            .await;
            assert_eq!(words(r.unwrap_err()), DROPPED, "{wait}");
            let r = within(5, wait, s.accept_bi()).await;
            assert_eq!(words(r.err().unwrap()), DROPPED, "{wait}");
            drop((s, _taken, uni));
            forgotten(&e.server, wait).await;
            forgotten(&e.client, wait).await;
        }
    });
}

const PAUSE: Duration = Duration::from_millis(20);

/// An accept loop that was cancelled, by its task or by a `select!`, takes
/// no connection with it: the next one gets them all.
#[test]
fn a_cancelled_accept_loses_no_connection() {
    giong::block_on(async {
        let e = Rc::new(ends(TransportConfig::default(), TransportConfig::default()));
        let mut open = Vec::new();
        for n in 0..6 {
            let at = e.clone();
            let accepting = giong::spawn(async move { at.server.accept().await });
            let at = e.clone();
            let other = giong::spawn(async move { at.server.accept().await });
            let short = giong::time::timeout(Duration::from_millis(1), e.server.accept()).await;
            assert!(short.is_err());
            // Before anything came, or with a connection at the door.
            if n % 2 == 0 {
                accepting.abort();
                other.abort();
            }
            let c = e.client.connect(e.addr, "localhost", &e.cfg).await.unwrap();
            accepting.abort();
            other.abort();
            let mut taken = None;
            for task in [accepting, other] {
                if let Ok(Some(s)) = task.await {
                    assert!(taken.replace(s).is_none(), "one connection, taken twice");
                }
            }
            if taken.is_none() {
                taken = within(5, "a cancelled accept took it along", e.server.accept()).await;
            }
            open.push((c, taken.unwrap()));
        }
        assert_eq!((e.client.connections(), e.server.connections()), (6, 6));
    });
}

/// A server on a runtime of its own that ends, by `how`, with a connection
/// open; and what its client hears, and after how long.
fn a_runtime_ends(how: &'static str) -> (String, Duration) {
    giong::block_on(async move {
        let (told, addr) = std::sync::mpsc::channel();
        let runtime = std::thread::spawn(move || {
            let grace = Duration::from_secs(if how == "given time" { 5 } else { 0 });
            let runtime = giong::Builder::new().shutdown_grace(grace);
            let kept = runtime.block_on(async move {
                let idle = TransportConfig::default().idle_timeout(Duration::from_millis(1500));
                let e = ends(TransportConfig::default(), idle);
                told.send((e.addr, e.cfg.clone())).unwrap();
                let s = e.server.accept().await.unwrap();
                let (mut send, recv) = s.accept_bi().await.unwrap();
                send.write_all(b"x").await.unwrap();
                if how == "kept" {
                    return Some((e, s, send, recv));
                }
                if how != "dropped" {
                    s.close(7, b"bye");
                }
                drop((s, send, recv));
                if how == "waited for" {
                    forgotten(&e.server, "the last connection to end").await;
                }
                None
            });
            // Handles that outlive their runtime.
            drop(kept.unwrap());
        });
        let (addr, cfg) = addr.recv().unwrap();
        let client = Endpoint::client(any()).unwrap();
        let c = client.connect(addr, "localhost", &cfg).await.unwrap();
        let (mut send, mut recv) = c.open_bi().await.unwrap();
        send.write_all(b"x").await.unwrap();
        let start = Instant::now();
        let _ = recv.read().await;
        // Not the idle timeout alone: a connection waits three times its
        // probe timeout at least (RFC 9000, 10.1). Where the machine stood
        // still for most of a second in the handshake that is over 10 s.
        let r = within(60, how, c.accept_bi()).await;
        let after = start.elapsed();
        runtime.join().unwrap();
        free(addr, how).await;
        (words(r.err().unwrap()), after)
    })
}

/// Nobody is told of a connection still open when its runtime ends: the
/// task that would send the CONNECTION_CLOSE ends too, and the peer waits
/// out its idle timeout. With a `shutdown_grace`, or once `connections` is
/// 0, all were told.
#[test]
fn a_runtime_that_ends_frees_the_socket_and_tells_only_whom_it_waited_for() {
    const LOST: &str = "GIONG-E3603: the QUIC connection was lost: ";
    for how in ["dropped", "kept", "closed"] {
        let (heard, after) = a_runtime_ends(how);
        assert_eq!(heard, format!("{LOST}timed out"), "{how}, {after:?}");
    }
    for how in ["given time", "waited for"] {
        let (heard, after) = a_runtime_ends(how);
        assert_eq!(
            heard,
            format!("{LOST}closed by peer: bye (code 7)"),
            "{how}"
        );
        assert!(after < Duration::from_secs(1), "{how}, {after:?}");
    }
}
