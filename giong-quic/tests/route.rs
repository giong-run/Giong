//! Servers with more than one endpoint. With one per worker, and a client
//! whose address changes, the kernel hands its packets to whichever worker
//! the new address hashes to, and that worker passes them on to the one that
//! owns the connection. Two on one worker, the new one bound before the old
//! one is dropped, do the same for each other. Two at different addresses
//! know nothing of each other's connections, and give nothing away.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong_quic::{ClientConfig, Endpoint, ServerConfig};

const WORKERS: usize = 4;
/// Addresses the client is seen at, one after another. With four workers,
/// the chance that they all hash to the worker of the first is 4^-11.
const ADDRESSES: usize = 12;

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls() -> (rustls::ServerConfig, rustls::ClientConfig) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    server.alpn_protocols = vec![b"echo".to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"echo".to_vec()];
    (server, client)
}

/// The first server endpoint of a port that others can share (one bound as
/// port 0 is not shared), and its address. A port found free is let go
/// before the endpoint can have it, and the socket of another test may get
/// it in between: then it is the next one. One call at a time, or two tests
/// find the same port, and as their endpoints are of one process they share
/// it, and each other's clients.
fn on_a_free_port(config: &ServerConfig) -> (Endpoint, SocketAddr) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap();
    for _ in 0..100 {
        let free = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        match Endpoint::server(addr, config.clone()) {
            Err(e) if e.kind() == ErrorKind::AddrInUse => {}
            endpoint => return (endpoint.unwrap(), addr),
        }
    }
    panic!("100 ports in a row were taken");
}

/// What a NAT that forgets its bindings does: datagrams sent to `inside`
/// leave for `server` from the socket `current` names, and what comes back
/// on any of the sockets goes to the client.
struct Nat {
    inside: SocketAddr,
    current: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Nat {
    fn start(server: SocketAddr) -> Nat {
        let listen = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let inside = listen.local_addr().unwrap();
        let current = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let client = Arc::new(Mutex::new(None::<SocketAddr>));
        let outside: Vec<Arc<UdpSocket>> = (0..ADDRESSES)
            .map(|_| Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()))
            .collect();
        let mut threads = Vec::new();
        let wait = Some(Duration::from_millis(20));
        listen.set_read_timeout(wait).unwrap();
        {
            let (listen, outside, current, stop, client) = (
                listen.clone(),
                outside.clone(),
                current.clone(),
                stop.clone(),
                client.clone(),
            );
            threads.push(std::thread::spawn(move || {
                let mut buf = vec![0; 65_536];
                while !stop.load(Ordering::Relaxed) {
                    if let Ok((n, from)) = listen.recv_from(&mut buf) {
                        *client.lock().unwrap() = Some(from);
                        let out = &outside[current.load(Ordering::Relaxed)];
                        let _ = out.send_to(&buf[..n], server);
                    }
                }
            }));
        }
        for out in outside {
            out.set_read_timeout(wait).unwrap();
            let (listen, stop, client) = (listen.clone(), stop.clone(), client.clone());
            threads.push(std::thread::spawn(move || {
                let mut buf = vec![0; 65_536];
                while !stop.load(Ordering::Relaxed) {
                    if let Ok((n, _)) = out.recv_from(&mut buf) {
                        if let Some(client) = *client.lock().unwrap() {
                            let _ = listen.send_to(&buf[..n], client);
                        }
                    }
                }
            }));
        }
        Nat {
            inside,
            current,
            stop,
            threads,
        }
    }
}

impl Drop for Nat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}

#[test]
fn a_client_that_changes_address_keeps_its_connection() {
    let (server_tls, client_tls) = tls();
    // The address of every worker's endpoint, from the first that has one.
    let shared = Arc::new(Mutex::new(None::<SocketAddr>));
    // Each worker, once its endpoint is bound.
    let (bound, all_bound) = std::sync::mpsc::channel();
    // The workers that served a stream.
    let served = Arc::new(Mutex::new(std::collections::HashSet::new()));

    let rt = giong::Builder::new()
        .workers(WORKERS)
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .build()
        .unwrap();
    let handle = rt.handle();
    let s = served.clone();
    let server = std::thread::spawn(move || {
        rt.run(move |_| {
            let (shared, bound) = (shared.clone(), bound.clone());
            let (served, tls) = (s.clone(), server_tls.clone());
            async move {
                let config = ServerConfig::new(tls).unwrap();
                let endpoint = {
                    let mut shared = shared.lock().unwrap();
                    match *shared {
                        Some(addr) => Endpoint::server(addr, config).unwrap(),
                        None => {
                            let (first, addr) = on_a_free_port(&config);
                            *shared = Some(addr);
                            first
                        }
                    }
                };
                bound.send(endpoint.local_addr().unwrap()).unwrap();
                drop(bound);
                while let Some(Some(conn)) = giong::until_shutdown(endpoint.accept()).await {
                    let served = served.clone();
                    giong::spawn(async move {
                        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            let Ok(mut req) = recv.read_to_end(4 << 20).await else {
                                return;
                            };
                            served.lock().unwrap().insert(giong::worker_id());
                            req.reverse();
                            if send.write_all(&req).await.is_err() {
                                return;
                            }
                            let _ = send.finish();
                        }
                    });
                }
            }
        })
        .unwrap();
    });
    let mut addrs = std::collections::HashSet::new();
    for _ in 0..WORKERS {
        match all_bound.recv() {
            Ok(addr) => addrs.insert(addr),
            // Every sender is gone: the server ended, and this says why.
            Err(_) => panic!("the server did not start: {:?}", server.join()),
        };
    }
    assert_eq!(addrs.len(), 1, "{addrs:?}");

    let nat = Nat::start(addrs.into_iter().next().unwrap());
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls).unwrap();
            let conn = client.connect(nat.inside, "localhost", &cfg).await.unwrap();
            for address in 0..ADDRESSES {
                // From here on the server sees the client somewhere else.
                nat.current.store(address, Ordering::Relaxed);
                for n in [10usize, 30_000] {
                    let exchange = async {
                        let (mut send, mut recv) = conn.open_bi().await?;
                        let data = payload(n + address);
                        send.write_all(&data).await?;
                        send.finish()?;
                        let got = recv.read_to_end(4 << 20).await?;
                        std::io::Result::Ok((data, got))
                    };
                    let (mut want, got) = giong::time::timeout(Duration::from_secs(20), exchange)
                        .await
                        .unwrap_or_else(|_| panic!("address {address}: no answer"))
                        .unwrap_or_else(|e| panic!("address {address}: {e}"));
                    want.reverse();
                    assert!(got == want, "address {address}, {n} bytes");
                }
            }
            conn.close(0, b"");
        })
        .unwrap();
    drop(nat);
    handle.shutdown();
    server.join().unwrap();
    // One connection: one worker had it from the first packet to the last.
    assert_eq!(served.lock().unwrap().len(), 1);
}

/// Longer than any answer over loopback takes.
const LONG: Duration = Duration::from_secs(10);

fn configs() -> (ServerConfig, ClientConfig) {
    let (server, client) = tls();
    (
        ServerConfig::new(server).unwrap(),
        ClientConfig::new(client).unwrap(),
    )
}

/// A service binds its new endpoint before it lets go of the old one, on the
/// same worker and address. The kernel spreads the datagrams over both
/// sockets from then on: the old one's clients stay connected, and new ones
/// reach the new endpoint, also while the old one drains.
#[cfg(target_os = "linux")]
#[test]
fn a_second_endpoint_on_the_worker_leaves_the_firsts_connections_alone() {
    async fn asks(conn: &giong_quic::Connection) -> std::io::Result<()> {
        let exchange = async {
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(b"hello").await?;
            send.finish()?;
            assert_eq!(recv.read_to_end(64).await?, b"hello");
            Ok(())
        };
        let answer = giong::time::timeout(LONG, exchange).await;
        answer.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
    }
    async fn echo(server: Endpoint) {
        while let Some(conn) = server.accept().await {
            giong::spawn(async move {
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let asked = recv.read_to_end(64).await.unwrap();
                    let _ = send.write_all(&asked).await;
                    let _ = send.finish();
                }
            });
        }
    }
    giong::Builder::new()
        .workers(1)
        .block_on(async {
            let (server, client) = configs();
            let (old, addr) = on_a_free_port(&server);
            // Each client is an address of its own, for the kernel to hash.
            let connect = || async {
                let endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
                let conn = endpoint.connect(addr, "localhost", &client).await?;
                asks(&conn).await?;
                std::io::Result::Ok((endpoint, conn))
            };
            let serving = giong::spawn(echo(old));
            let mut clients = Vec::new();
            for _ in 0..12 {
                clients.push(connect().await.unwrap());
            }
            let new = Endpoint::server(addr, server).unwrap();
            giong::spawn(echo(new));
            for when in ["beside the new one", "closed"] {
                for (i, (_, conn)) in clients.iter().enumerate() {
                    asks(conn)
                        .await
                        .unwrap_or_else(|e| panic!("client {i} of the old endpoint, {when}: {e}"));
                }
                // The service lets go of the old endpoint. Its connections
                // go on.
                serving.abort();
            }
            for i in 0..12 {
                if let Err(e) = connect().await {
                    panic!("new client {i}, while the old endpoint drains: {e}");
                }
            }
        })
        .unwrap();
}

/// Two endpoints of one configuration (0.0.0.0:443 and [::]:443, or two
/// ports). Who sees a client's packets, and cannot hold them back, asks one
/// about a connection of the other's: the stateless reset it may get does
/// not end the connection (RFC 9000, 21.11).
#[test]
fn an_endpoint_resets_no_connection_of_another_one() {
    let (server, client) = configs();
    giong::block_on(async {
        let any = "127.0.0.1:0".parse().unwrap();
        let mine = Endpoint::server(any, server.clone()).unwrap();
        let other = Endpoint::server(any, server).unwrap();
        let (at, other_at) = (mine.local_addr().unwrap(), other.local_addr().unwrap());
        // The path: it passes everything on, and once the client sends a
        // short packet asks `other` about its connection ID and gives the
        // client the answer.
        let wire = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = wire.local_addr().unwrap();
        // The client has the answer; the exchange is over.
        let (told, over) = <(Arc<AtomicBool>, Arc<AtomicBool>)>::default();
        let (tell, end) = (told.clone(), over.clone());
        let path = std::thread::spawn(move || {
            let (mut buf, mut client) = (vec![0; 65_536], None);
            let mut answer = None;
            let turn = Some(Duration::from_millis(50));
            wire.set_read_timeout(turn).unwrap();
            while !end.load(Ordering::SeqCst) {
                let Ok((n, from)) = wire.recv_from(&mut buf) else {
                    continue;
                };
                if from == at {
                    wire.send_to(&buf[..n], client.unwrap()).unwrap();
                    continue;
                }
                client = Some(from);
                wire.send_to(&buf[..n], at).unwrap();
                if buf[0] & 0x80 == 0 && answer.is_none() {
                    let mut ask = [0x5a; 60];
                    ask[1..9].copy_from_slice(&buf[1..9]);
                    let me = UdpSocket::bind("127.0.0.1:0").unwrap();
                    me.set_read_timeout(Some(LONG)).unwrap();
                    me.send_to(&ask, other_at).unwrap();
                    let n = me.recv(&mut buf).unwrap_or(0);
                    wire.send_to(&buf[..n], from).unwrap();
                    answer = Some(n);
                    tell.store(true, Ordering::SeqCst);
                }
            }
            answer
        });
        let endpoint = Endpoint::client(any).unwrap();
        let conn = endpoint.connect(to, "localhost", &client).await.unwrap();
        let served = mine.accept().await.unwrap();
        while !told.load(Ordering::SeqCst) && !path.is_finished() {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        // Time for a client that is told so to end its connection.
        giong::time::sleep(Duration::from_millis(50)).await;
        let sent = async {
            let mut send = conn.open_uni().await?;
            send.write_all(b"still here").await?;
            served.accept_uni().await?.read().await
        };
        let r = giong::time::timeout(LONG, sent).await;
        over.store(true, Ordering::SeqCst);
        while !path.is_finished() {
            giong::time::sleep(Duration::from_millis(20)).await;
        }
        let answer = path.join().unwrap();
        // It answers as for any connection it does not know: with nothing,
        // this would prove nothing.
        assert!(answer.is_some_and(|n| n > 0), "{answer:?}");
        assert!(
            matches!(&r, Ok(Ok(Some(b))) if &b[..] == b"still here"),
            "the other endpoint answered with {answer:?} bytes: {r:?}"
        );
    });
}

/// Clients get a Retry from an endpoint that is closed when they come back.
/// The connection ID they were given names that one, and still the new one
/// has them, whichever socket the kernel gives their packets to.
#[cfg(target_os = "linux")]
#[test]
fn clients_sent_back_by_an_endpoint_that_closed_reach_the_new_one() {
    /// Between a client and `addr`: whether it has seen a Retry, after which
    /// it keeps what the client sends until `go`.
    struct Gate {
        inside: SocketAddr,
        retried: Arc<AtomicBool>,
    }
    fn gate(addr: SocketAddr, go: Arc<AtomicBool>, over: Arc<AtomicBool>) -> Gate {
        let (near, far) = [(); 2]
            .map(|()| UdpSocket::bind("127.0.0.1:0").unwrap())
            .into();
        let gate = Gate {
            inside: near.local_addr().unwrap(),
            retried: Arc::default(),
        };
        let retried = gate.retried.clone();
        near.set_nonblocking(true).unwrap();
        let turn = Some(Duration::from_millis(1));
        far.set_read_timeout(turn).unwrap();
        std::thread::spawn(move || {
            let (mut buf, mut client) = (vec![0; 65_536], None);
            while !over.load(Ordering::SeqCst) {
                let held = retried.load(Ordering::SeqCst) && !go.load(Ordering::SeqCst);
                while let Some((n, from)) = (!held).then(|| near.recv_from(&mut buf).ok()).flatten()
                {
                    client = Some(from);
                    far.send_to(&buf[..n], addr).unwrap();
                }
                if let (Ok(n), Some(client)) = (far.recv(&mut buf), client) {
                    // A long header of the type Retry (RFC 9000, 17.2.5).
                    if buf[0] & 0xb0 == 0xb0 {
                        retried.store(true, Ordering::SeqCst);
                    }
                    near.send_to(&buf[..n], client).unwrap();
                }
            }
        });
        gate
    }
    giong::block_on(async {
        let (server, client) = configs();
        let (old, addr) = on_a_free_port(&server);
        let (go, over) = <(Arc<AtomicBool>, Arc<AtomicBool>)>::default();
        // As many handshakes as an endpoint has before it asks clients to
        // prove their address: nothing it answers reaches these.
        let any = "127.0.0.1:0".parse().unwrap();
        let busy = std::rc::Rc::new(Endpoint::client(any).unwrap());
        let void = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = void.local_addr().unwrap();
        for _ in 0..64 {
            let (busy, client) = (busy.clone(), client.clone());
            giong::spawn(async move {
                let _ = busy.connect(to, "localhost", &client).await;
            });
        }
        let out = UdpSocket::bind("127.0.0.1:0").unwrap();
        void.set_nonblocking(true).unwrap();
        let mut buf = vec![0; 65_536];
        let mut passed = 0;
        while passed < 64 {
            giong::time::sleep(Duration::from_millis(1)).await;
            while let Ok(n) = void.recv(&mut buf) {
                out.send_to(&buf[..n], addr).unwrap();
                passed += 1;
            }
        }
        // These come next, one address each.
        let mut clients = Vec::new();
        for _ in 0..8 {
            let gate = gate(addr, go.clone(), over.clone());
            let (inside, client) = (gate.inside, client.clone());
            let connected = giong::spawn(async move {
                let endpoint = Endpoint::client(any).unwrap();
                endpoint.connect(inside, "localhost", &client).await
            });
            clients.push((gate, connected));
        }
        while !clients
            .iter()
            .all(|(g, _)| g.retried.load(Ordering::SeqCst))
        {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        let _new = Endpoint::server(addr, server).unwrap();
        drop(old);
        go.store(true, Ordering::SeqCst);
        for (i, (_, connected)) in clients.into_iter().enumerate() {
            let connected = giong::time::timeout(LONG, connected).await;
            let connected = connected.expect("no answer").unwrap();
            if let Err(e) = connected {
                panic!("client {i}: {e}");
            }
        }
        over.store(true, Ordering::SeqCst);
    });
}
