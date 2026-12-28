//! A server that comes back on the other engine, the switch and the way back
//! alike: what its clients hold from before (a connection, a ticket, an
//! address token) must not cost them more than any restart does. A server
//! that restarts makes new keys for tickets and tokens, so the next one
//! takes neither; it must go on without them.
//!
//! One test, in a program of its own: it sets `GIONG_QUIC_ENGINE`, which each
//! endpoint reads when it is bound.

#![cfg(feature = "unstable-native-quic")]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong_quic::{ClientConfig, Connection, Endpoint, ServerConfig};

const ENGINES: [&str; 2] = ["quinn", "native"];

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// Whether `d` is a client's Initial packet with an address token (RFC 9000,
/// 17.2.2): the token's length follows the two connection IDs.
fn shows_token(d: &[u8]) -> bool {
    let after_id = |at: usize| Some(at + 1 + usize::from(*d.get(at)?));
    let length = after_id(5).and_then(after_id).and_then(|at| d.get(at));
    d[0] & 0xf0 == 0xc0 && length.is_some_and(|&n| n != 0)
}

/// An address whose datagrams go on to whichever server is `target` now.
/// `token` is set when a client shows an address token.
fn relay(target: Arc<Mutex<SocketAddr>>, token: Arc<AtomicBool>) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind(any()).unwrap());
    let back = Arc::new(UdpSocket::bind(any()).unwrap());
    let addr = front.local_addr().unwrap();
    let client = Arc::new(Mutex::new(None));
    let (f, b, c) = (front.clone(), back.clone(), client.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, from)) = f.recv_from(&mut buf) {
            *c.lock().unwrap() = Some(from);
            token.fetch_or(shows_token(&buf[..n]), Ordering::SeqCst);
            let to = *target.lock().unwrap();
            let _ = b.send_to(&buf[..n], to);
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, _)) = back.recv_from(&mut buf) {
            if let Some(to) = *client.lock().unwrap() {
                let _ = front.send_to(&buf[..n], to);
            }
        }
    });
    addr
}

fn serve(server: Endpoint) {
    giong::spawn(async move {
        while let Some(conn) = server.accept().await {
            giong::spawn(async move {
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    if let Ok(body) = recv.read_to_end(1024).await {
                        let _ = send.write_all(&body).await;
                        let _ = send.finish();
                    }
                }
            });
        }
    });
}

async fn echo(conn: &Connection) -> std::io::Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(b"abc").await?;
    send.finish()?;
    assert_eq!(recv.read_to_end(1024).await?, b"abc");
    Ok(())
}

#[test]
fn a_server_that_restarts_on_the_other_engine_keeps_its_clients() {
    for before in ENGINES {
        for client in ENGINES {
            // Nothing says when the ticket and the token have come: again,
            // if the client did not have them yet.
            let held = (0..20).any(|_| restart(before, client));
            assert!(held, "a {client} client of a {before} server gets nothing");
        }
    }
}

/// `false` if the client had no ticket, or no token where it gets one, when
/// the server went.
fn restart(before: &'static str, client: &'static str) -> bool {
    let after = ENGINES[usize::from(before == ENGINES[0])];
    let what = format!("a {client} client, a server on {before} and then {after}");
    let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (cert, key) = (made.cert.pem(), made.key_pair.serialize_pem());
    // Made anew each time, as a new process does: only what the operator
    // gives it is the same.
    let bind = |engine: &str| {
        std::env::set_var("GIONG_QUIC_ENGINE", engine);
        let config = ServerConfig::from_pem(cert.as_bytes(), key.as_bytes())
            .unwrap()
            .alpn(&[b"x"])
            .early_data(true)
            .stateless_reset_key([9; 32]);
        Endpoint::server(any(), config).unwrap()
    };
    let cfg = ClientConfig::with_root_pem(cert.as_bytes())
        .unwrap()
        .alpn(&[b"x"])
        .early_data(true);
    giong::block_on(async {
        let old = bind(before);
        let target = Arc::new(Mutex::new(old.local_addr().unwrap()));
        let token = Arc::new(AtomicBool::new(false));
        let to = relay(target.clone(), token.clone());
        serve(old);
        std::env::set_var("GIONG_QUIC_ENGINE", client);
        let ep = Endpoint::client(any()).unwrap();
        let conn = ep.connect(to, "localhost", &cfg).await.unwrap();
        echo(&conn).await.unwrap();
        // The ticket and the address token come after the handshake.
        giong::time::sleep(Duration::from_millis(100)).await;

        let new = bind(after);
        *target.lock().unwrap() = new.local_addr().unwrap();
        serve(new);
        // The connection ends at once (a stateless reset made with the same
        // key), not at the idle timeout, 30 seconds.
        let ended = giong::time::timeout(Duration::from_secs(5), echo(&conn)).await;
        let e = ended.unwrap_or_else(|_| panic!("{what}: no reset")).err();
        let code = e.as_ref().and_then(giong::error::code);
        assert_eq!(
            code,
            Some(giong::error::Code::QuicConnectionLost),
            "{what}: {e:?}"
        );
        // The next one shows the ticket and the token of the server before,
        // which this one cannot read: it refuses the early data, passes over
        // the token, and the handshake goes on.
        assert!(!token.load(Ordering::SeqCst), "{what}: a token too soon");
        let conn = giong::time::timeout(
            Duration::from_secs(5),
            ep.connect_early(to, "localhost", &cfg),
        );
        let conn = conn.await.unwrap_or_else(|_| panic!("{what}: no answer"));
        let conn = conn.unwrap_or_else(|e| panic!("{what}: {e}"));
        let early = giong::time::timeout(Duration::from_secs(5), echo(&conn)).await;
        let e = early.unwrap_or_else(|_| panic!("{what}: early data hangs"));
        // Without a ticket there is no early data to refuse.
        let Err(e) = e else { return false };
        assert_eq!(
            giong::error::code(&e),
            Some(giong::error::Code::QuicEarlyDataRejected),
            "{what}: {e}"
        );
        echo(&conn).await.unwrap_or_else(|e| panic!("{what}: {e}"));
        // quinn-proto as giong-quic builds it gives no tokens out.
        let shown = token.load(Ordering::SeqCst);
        assert!(!shown || before == "native", "{what}: whose token?");
        shown || before == "quinn"
    })
}
