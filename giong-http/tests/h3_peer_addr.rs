//! What an HTTP/3 server takes for a client's address when the client moves,
//! and when one of its packets only says that it comes from somewhere else.
#![cfg(all(feature = "client", feature = "http3"))]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use giong_http::client::Client;
use giong_http::{Handler, Request, Response, Server};
use giong_quic::{ClientConfig, Endpoint, ServerConfig};

struct App(Mutex<mpsc::Sender<(String, SocketAddr)>>);

impl Handler for App {
    async fn call(&self, req: Request) -> Response {
        let seen = (req.path().to_string(), req.peer_addr().unwrap());
        self.0.lock().unwrap().send(seen).unwrap();
        Response::new(200)
    }
}

/// A server and a client of it, with a relay between them: what the client
/// sends goes to the server from one of the relay's sockets.
struct Relayed {
    client: Client,
    /// The relay's address for the client.
    front: SocketAddr,
    /// Which of `sockets` the client's packets leave from.
    from: Arc<AtomicUsize>,
    sockets: Vec<Arc<UdpSocket>>,
    /// The path and the peer's address of each request.
    seen: mpsc::Receiver<(String, SocketAddr)>,
}

impl Relayed {
    /// What the server sends to a socket reaches the client; to a socket of
    /// `forged`, nobody. None without all these addresses on this machine.
    fn new(own: &[&str], forged: &[&str]) -> Option<Relayed> {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
        let sc = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
        let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), sc.alpn(&[b"h3"])).unwrap();
        let to = server.local_addr().unwrap();
        let (tx, seen) = mpsc::channel();
        giong::spawn(async move {
            Server::new().serve_h3(server, App(Mutex::new(tx))).await;
        });
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let client_at: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
        let mut sockets = Vec::new();
        for ip in own.iter().chain(forged) {
            let Ok(socket) = UdpSocket::bind((*ip, 0)) else {
                eprintln!("no {ip} here; skipped");
                return None;
            };
            sockets.push(Arc::new(socket));
        }
        for own in &sockets[..own.len()] {
            let (own, front, client_at) = (own.clone(), front.clone(), client_at.clone());
            std::thread::spawn(move || {
                let mut buf = [0; 65536];
                while let Ok((n, _)) = own.recv_from(&mut buf) {
                    let client = client_at.lock().unwrap().unwrap();
                    front.send_to(&buf[..n], client).unwrap();
                }
            });
        }
        let from = Arc::<AtomicUsize>::default();
        let at = front.local_addr().unwrap();
        std::thread::spawn({
            let (from, sockets) = (from.clone(), sockets.clone());
            move || {
                let mut buf = [0; 65536];
                while let Ok((n, client)) = front.recv_from(&mut buf) {
                    *client_at.lock().unwrap() = Some(client);
                    let socket = &sockets[from.load(Ordering::SeqCst)];
                    socket.send_to(&buf[..n], to).unwrap();
                }
            }
        });
        let cc = ClientConfig::with_root_pem(pem.as_bytes())
            .unwrap()
            .alpn(&[b"h3"]);
        Some(Relayed {
            client: Client::builder().http3_prior_knowledge(cc).build(),
            front: at,
            from,
            sockets,
            seen,
        })
    }

    /// The client's packets leave from this socket from now on. What it
    /// got before is acknowledged by then: quinn-proto has a debug assertion
    /// that does not hold when the timer of a connection that moved with
    /// data in flight goes off.
    async fn moves(&self, to: usize) {
        giong::time::sleep(Duration::from_millis(60)).await;
        self.from.store(to, Ordering::SeqCst);
    }

    /// The address the handler sees for a request for `path`, and its
    /// response as a task.
    async fn asks(&self, path: &str) -> (SocketAddr, giong::JoinHandle<()>) {
        let url = format!("https://{}{path}", self.front);
        let client = self.client.clone();
        let response = giong::spawn(async move {
            client.get(&url).send().await.unwrap();
        });
        let start = Instant::now();
        loop {
            if let Ok((seen, from)) = self.seen.try_recv() {
                assert_eq!(seen, path);
                return (from, response);
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no {path}");
            giong::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// As [`Relayed::asks`], for a request whose response arrives.
    async fn gets(&self, path: &str) -> SocketAddr {
        let (from, response) = self.asks(path).await;
        response.await.unwrap();
        from
    }

    fn addr(&self, socket: usize) -> SocketAddr {
        self.sockets[socket].local_addr().unwrap()
    }
}

/// A client with a connection of its own sends its next request from an
/// address that is not its: the handler must not see that address, since
/// nobody has answered from it (RFC 9000, 9.3).
#[test]
fn a_forged_source_address_is_not_a_requests_peer_addr() {
    giong::block_on(async {
        // Another IP address, and the client's own with another port.
        for forged in ["127.0.0.2", "127.0.0.1"] {
            let Some(relayed) = Relayed::new(&["127.0.0.1"], &[forged]) else {
                return;
            };
            let own = relayed.addr(0);
            assert_eq!(relayed.gets("/own").await, own);
            relayed.moves(1).await;
            assert_eq!(relayed.asks("/forged").await.0, own);
        }
    });
}

/// A client that did move, to another network or behind a NAT that gave it
/// another port, is seen at its new address soon after, at its old one
/// until then.
#[test]
fn a_client_that_moves_is_seen_at_its_new_address() {
    giong::block_on(async {
        for to in ["127.0.0.2", "127.0.0.1"] {
            let Some(relayed) = Relayed::new(&["127.0.0.1", to], &[]) else {
                return;
            };
            let (old, new) = (relayed.addr(0), relayed.addr(1));
            assert_eq!(relayed.gets("/old").await, old);
            relayed.moves(1).await;
            let start = Instant::now();
            while relayed.gets("/moved").await == old {
                assert!(start.elapsed() < Duration::from_secs(10), "still at {old}");
            }
            println!("to {to}: seen there after {:?}", start.elapsed());
            assert_eq!(relayed.gets("/new").await, new);
        }
    });
}
