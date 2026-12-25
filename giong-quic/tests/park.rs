//! A silent connection put away with its streams (`Connection::park`), as
//! giong-http does with an idle HTTP/3 connection: what wakes it, and that
//! nothing is lost meanwhile. Gióng's own engine only, which a process
//! chooses: the tests do nothing but in the one that `on_the_native_engine`
//! starts.
#![cfg(feature = "unstable-native-quic")]

use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use giong_quic::{
    ClientConfig, Connection, Endpoint, Parked, RecvStream, SendStream, ServerConfig,
    TransportConfig,
};

/// Counts its wake-ups, and passes them on to the test's task.
struct Bell {
    rang: AtomicUsize,
    test: Waker,
}

impl Wake for Bell {
    fn wake(self: Arc<Self>) {
        self.rang.fetch_add(1, Ordering::Relaxed);
        self.test.wake_by_ref();
    }
}

impl Bell {
    fn rang(&self) -> usize {
        self.rang.load(Ordering::Relaxed)
    }

    async fn rings(&self) {
        let rings = poll_fn(|_| match self.rang() {
            0 => Poll::Pending,
            _ => Poll::Ready(()),
        });
        let waited = giong::time::timeout(Duration::from_secs(20), rings).await;
        waited.expect("a wake-up");
    }
}

/// A server connection put away, and the client at the other end.
struct Pair {
    parked: Parked,
    bell: Arc<Bell>,
    /// The stream the server sends on, and the client's that it reads.
    ids: (u64, u64),
    client: Rc<Connection>,
    /// The other ends of those.
    down: RecvStream,
    up: SendStream,
    _endpoints: (Endpoint, Endpoint),
}

async fn pair(idle_timeout: Duration) -> Pair {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
    let transport = || TransportConfig::default().idle_timeout(idle_timeout);
    let config = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
    let config = config.alpn(&[b"park"]).transport(transport());
    let at = "127.0.0.1:0".parse().unwrap();
    let server = Endpoint::server(at, config).unwrap();
    let addr = server.local_addr().unwrap();
    let accepted = giong::spawn(async move {
        let conn = server.accept().await.unwrap();
        (conn, server)
    });
    let endpoint = Endpoint::client(at).unwrap();
    let config = ClientConfig::with_root_pem(pem.as_bytes()).unwrap();
    // The server's timeout is the one that ends a silent connection.
    let config = config.alpn(&[b"park"]);
    let client = endpoint.connect(addr, "localhost", &config).await.unwrap();
    let (conn, server) = accepted.await.unwrap();

    let mut up = client.open_uni().await.unwrap();
    up.write_all(b"up").await.unwrap();
    let mut send = conn.open_uni().await.unwrap();
    send.write_all(b"down").await.unwrap();
    let mut recv = conn.accept_uni().await.unwrap();
    let mut down = client.accept_uni().await.unwrap();
    assert_eq!(&recv.read().await.unwrap().unwrap()[..], b"up");
    assert_eq!(&down.read().await.unwrap().unwrap()[..], b"down");

    // A request, answered, its streams gone.
    let (mut ask, mut answer) = client.open_bi().await.unwrap();
    ask.write_all(b"?").await.unwrap();
    ask.finish().unwrap();
    let (mut reply, mut asked) = conn.accept_bi().await.unwrap();
    assert_eq!(asked.read_to_end(9).await.unwrap(), b"?");
    reply.write_all(b"!").await.unwrap();
    reply.finish().unwrap();
    assert_eq!(answer.read_to_end(9).await.unwrap(), b"!");
    drop((reply, asked));

    let bell = Arc::new(Bell {
        rang: AtomicUsize::new(0),
        test: poll_fn(|cx| Poll::Ready(cx.waker().clone())).await,
    });
    let ids = (send.id(), recv.id());
    let parked = put_away(conn, send, recv, &bell);
    Pair {
        parked,
        bell,
        ids,
        client: Rc::new(client),
        down,
        up,
        _endpoints: (endpoint, server),
    }
}

fn put_away(conn: Connection, send: SendStream, mut recv: RecvStream, bell: &Arc<Bell>) -> Parked {
    let waker = Waker::from(bell.clone());
    let cx = &mut Context::from_waker(&waker);
    assert!(pin!(conn.accept_bi()).poll(cx).is_pending());
    assert!(pin!(conn.accept_uni()).poll(cx).is_pending());
    assert!(pin!(recv.read()).poll(cx).is_pending());
    conn.park(send, [recv], &waker)
}

const ENGINE: &str = "GIONG_QUIC_ENGINE";

fn native() -> bool {
    std::env::var_os(ENGINE).is_some_and(|engine| engine == "native")
}

fn run<F: Future<Output = ()>>(test: impl FnOnce() -> F) {
    if native() {
        giong::Builder::new()
            .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
            .block_on(test())
            .unwrap();
    }
}

const LONG: Duration = Duration::from_secs(30);

#[test]
fn on_the_native_engine() {
    if !native() {
        let mut all = std::process::Command::new(std::env::current_exe().unwrap());
        assert!(all.env(ENGINE, "native").status().unwrap().success());
    }
}

#[test]
fn what_the_peer_sends_on_a_stream_wakes_a_connection_put_away() {
    run(|| async {
        let mut p = pair(LONG).await;
        for round in 0..3u8 {
            p.up.write_all(&[round; 9]).await.unwrap();
            p.bell.rings().await;
            let (conn, mut send, recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
            assert_eq!((send.id(), recv[0].id()), p.ids);
            let [mut recv] = <[RecvStream; 1]>::try_from(recv).ok().unwrap();
            assert_eq!(&recv.read().await.unwrap().unwrap()[..], [round; 9]);
            // The other direction goes on as well, and so do new streams.
            send.write_all(&[round; 3]).await.unwrap();
            assert_eq!(&p.down.read().await.unwrap().unwrap()[..], [round; 3]);
            let (mut ask, _answer) = p.client.open_bi().await.unwrap();
            ask.write_all(b"?").await.unwrap();
            ask.finish().unwrap();
            let (_reply, mut asked) = conn.accept_bi().await.unwrap();
            assert_eq!(asked.read_to_end(9).await.unwrap(), b"?");
            assert_eq!(p.bell.rang(), 1, "once");
            p.bell.rang.store(0, Ordering::Relaxed);
            p.parked = put_away(conn, send, recv, &p.bell);
        }
    });
}

#[test]
fn taken_up_again_without_a_wake_up_it_wakes_nobody_later() {
    run(|| async {
        let mut p = pair(LONG).await;
        let (conn, _send, mut recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
        p.up.write_all(b"more").await.unwrap();
        assert_eq!(&recv[0].read().await.unwrap().unwrap()[..], b"more");
        let (mut ask, _answer) = p.client.open_bi().await.unwrap();
        ask.write_all(b"?").await.unwrap();
        conn.accept_bi().await.unwrap();
        assert_eq!(p.bell.rang(), 0);
    });
}

#[test]
fn a_new_stream_wakes_it_and_all_that_came_is_there() {
    run(|| async {
        for uni_first in [true, false] {
            let p = pair(LONG).await;
            let (client, mut up) = (p.client.clone(), p.up);
            let uni = || async {
                let mut uni = client.open_uni().await.unwrap();
                uni.write_all(b"uni").await.unwrap();
                uni.finish().unwrap();
            };
            if uni_first {
                uni().await;
            }
            // Open until the connection is over.
            let mut answers = Vec::new();
            for n in 0..3u8 {
                let (mut ask, answer) = client.open_bi().await.unwrap();
                ask.write_all(&[n]).await.unwrap();
                ask.finish().unwrap();
                answers.push(answer);
            }
            if !uni_first {
                uni().await;
            }
            up.write_all(b"more").await.unwrap();
            up.finish().unwrap();
            client.flushed().await;
            p.bell.rings().await;
            assert_eq!(p.bell.rang(), 1, "once");
            let (conn, _send, mut recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
            for n in 0..3u8 {
                let (_reply, mut asked) = conn.accept_bi().await.unwrap();
                assert_eq!(asked.read_to_end(9).await.unwrap(), [n]);
            }
            let mut uni = conn.accept_uni().await.unwrap();
            assert_eq!(uni.read_to_end(9).await.unwrap(), b"uni");
            assert_eq!(recv[0].read_to_end(9).await.unwrap(), b"more");
        }
    });
}

#[test]
fn the_end_of_a_stream_or_of_the_connection_wakes_it() {
    run(|| async {
        // Reset by the peer.
        let mut p = pair(LONG).await;
        p.up.reset(7);
        p.bell.rings().await;
        let (_conn, _send, mut recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
        recv[0].read().await.expect_err("a reset");
        // Ended.
        let mut p = pair(LONG).await;
        p.up.finish().unwrap();
        p.bell.rings().await;
        let (_conn, _send, mut recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
        assert!(recv[0].read().await.unwrap().is_none());
        // Refused: no use to send on it.
        let p = pair(LONG).await;
        let mut down = p.down;
        down.stop(9);
        p.bell.rings().await;
        let (_conn, mut send, _recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
        send.write_all(b"x").await.expect_err("stopped");
        // Closed by the peer.
        let p = pair(LONG).await;
        p.client.close(5, b"bye");
        p.bell.rings().await;
        let (conn, _send, mut recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
        conn.accept_bi().await.map(drop).expect_err("closed");
        recv[0].read().await.expect_err("closed");
        // Closed for its silence.
        let p = pair(Duration::from_millis(300)).await;
        p.bell.rings().await;
        let (conn, _send, _recv) = p.parked.unpark(p.ids.0, &[p.ids.1]);
        conn.accept_bi().await.map(drop).expect_err("timed out");
    });
}

#[test]
fn dropped_while_it_is_put_away_a_connection_closes() {
    run(|| async {
        let p = pair(LONG).await;
        let asked = Instant::now();
        drop(p.parked);
        let mut down = p.down;
        down.read().await.expect_err("closed");
        p.client.accept_bi().await.map(drop).expect_err("closed");
        assert!(asked.elapsed() < LONG, "by its idle timeout");
        assert_eq!(p.bell.rang(), 0);
    });
}
