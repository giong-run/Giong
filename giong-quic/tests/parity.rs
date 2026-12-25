//! What an application sees must not depend on the engine: every test
//! here passes on quinn-proto, the default one. `GIONG_QUIC_ENGINE=native`
//! runs them on the native engine, which still fails some.

use std::future::Future;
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
}

fn ends(server: TransportConfig, client: TransportConfig) -> Ends {
    ends_at(any(), server, client)
}

fn ends_at(at: SocketAddr, server: TransportConfig, client: TransportConfig) -> Ends {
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
    let server = Endpoint::server(at, sc).unwrap();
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

async fn a_while() {
    giong::time::sleep(Duration::from_millis(50)).await;
}

async fn within<T>(secs: u64, what: &str, f: impl Future<Output = T>) -> T {
    let (start, most) = (Instant::now(), Duration::from_secs(secs));
    let r = giong::time::timeout(most, f).await;
    // `timeout` asks once more when the time is up: what is ready only then
    // was never woken.
    let r = r.ok().filter(|_| start.elapsed() < most);
    r.unwrap_or_else(|| panic!("{what}"))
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
        let both: SocketAddr = "[::]:0".parse().unwrap();
        let Ok(probe) = giong::net::UdpSocket::bind(both) else {
            eprintln!("no IPv6 here; skipped");
            return;
        };
        let to = SocketAddr::new(v4.parse().unwrap(), probe.local_addr().unwrap().port());
        let from = giong::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        from.send_to(b"x".to_vec(), to).await.0.unwrap();
        let got = giong::time::timeout(Duration::from_secs(2), probe.recv_from()).await;
        if got.is_err() {
            eprintln!("IPv6 sockets take no IPv4 here; skipped");
            return;
        }
        for (client, host) in [("0.0.0.0:0", v4), ("[::]:0", v4), ("[::]:0", "::1")] {
            if giong::net::UdpSocket::bind(SocketAddr::new(host.parse().unwrap(), 0)).is_err() {
                eprintln!("no {host} here; skipped");
                continue;
            }
            let what = format!("a client at {client} to {host}");
            let mut e = ends_at(both, TransportConfig::default(), TransportConfig::default());
            e.client = Endpoint::client(client.parse().unwrap()).unwrap();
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

/// The program resets a stream the peer has stopped, after `finish` was
/// refused for that or without: `acknowledged` waits for the reset, as ever,
/// and the peer's code is what became of the stream, also once it is over.
#[test]
fn a_reset_of_a_stopped_stream_keeps_the_peers_code() {
    giong::block_on(async {
        let e = ends(TransportConfig::default(), TransportConfig::default());
        let (c, s) = e.pair().await;
        let code = |r: std::io::Result<()>| r.as_ref().err().and_then(giong_quic::reset_code);
        for how in ["stopped", "refused"] {
            // Asked before the acknowledgement is here, and after.
            for later in [0, 100] {
                let mut send = c.open_uni().await.unwrap();
                send.write_all(b"some").await.unwrap();
                let mut recv = s.accept_uni().await.unwrap();
                recv.stop(7);
                assert_eq!(send.stopped().await.unwrap(), 7);
                if how == "refused" {
                    assert_eq!(code(send.finish()), Some(7));
                }
                send.reset(2);
                giong::time::sleep(Duration::from_millis(later)).await;
                let r = within(3, "never acknowledged", send.acknowledged()).await;
                assert!(r.is_ok(), "{how}, {later} ms: {}", r.unwrap_err());
                let stopped = send.stopped().await.map_err(|e| e.to_string());
                assert_eq!(stopped, Ok(7), "{how}, {later} ms");
                assert_eq!(code(send.write_all(b"x").await), Some(7), "{how}");
                assert_eq!(code(send.finish()), Some(7), "{how}");
            }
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
