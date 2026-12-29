//! Known attacks on TLS servers' handshakes, against giong-tls' acceptor:
//! clients that start a handshake and stall (slowloris on TLS), a
//! ClientHello cut into records of one byte (the fragmented ClientHello
//! that made rustls' `Acceptor` panic, RUSTSEC-2024-0399), and bytes that
//! are not TLS at all. Each with a bound on the heap the server's worker
//! held and the CPU time it spent; `docs/ATTACKS.md` lists them. The
//! record layer after the handshake has its own attacks, in
//! `src/records/tests/attacks.rs`.

#![cfg(target_os = "linux")]

#[path = "../../giong-http/tests/support/attack.rs"]
mod attack;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_tls::rustls::pki_types::{CertificateDer, ServerName};
use giong_tls::rustls::{self, ClientConfig, ClientConnection, RootCertStore};
use giong_tls::{Certificates, TlsAcceptor};

use attack::{Counting, Meter, KIB, MIB};

#[global_allocator]
static ALLOC: Counting = Counting;

/// The acceptor's handshake timeout where a handshake must end before it:
/// far above what one takes on a crowded machine, or under ThreadSanitizer,
/// which makes every step several times slower.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The acceptor's handshake timeout where it is what ends the handshake:
/// shorter than the clients go on sending.
const STALL_TIMEOUT: Duration = if cfg!(giong_tsan) {
    Duration::from_secs(3)
} else {
    Duration::from_millis(300)
};

/// A TLS server on a worker of its own, whose heap and CPU time `meter`
/// counts; each handshake's outcome and how long it took go to `outcomes`.
struct Target {
    addr: SocketAddr,
    meter: Arc<Meter>,
    outcomes: Arc<Mutex<Vec<(bool, Duration)>>>,
    client: Arc<ClientConfig>,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
}

impl Target {
    #[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
    fn start(timeout: Duration) -> Self {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let (cert_pem, key_pem) = (key.cert.pem(), key.key_pair.serialize_pem());
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(key.cert.der().to_vec()))
            .unwrap();
        let client =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let meter = Meter::new();
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let rt = giong::Builder::new()
            .workers(1)
            .shutdown_grace(Duration::from_secs(5))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        let (worker_meter, worker_outcomes) = (meter.clone(), outcomes.clone());
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, meter, outcomes) =
                    (tx.clone(), worker_meter.clone(), worker_outcomes.clone());
                let (cert_pem, key_pem) = (cert_pem.clone(), key_pem.clone());
                async move {
                    let _attached = meter.attach();
                    let certs =
                        Certificates::from_pem(cert_pem.as_bytes(), key_pem.as_bytes()).unwrap();
                    let acceptor = TlsAcceptor::with_certificates(&certs)
                        .unwrap()
                        .handshake_timeout(timeout);
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    tx.send(listener.local_addr().unwrap()).unwrap();
                    while let Some(Ok(tcp)) = giong::until_shutdown(listener.accept()).await {
                        let (acceptor, outcomes) = (acceptor.clone(), outcomes.clone());
                        giong::spawn(async move {
                            let start = Instant::now();
                            let tls = acceptor.accept(tcp).await;
                            outcomes
                                .lock()
                                .unwrap()
                                .push((tls.is_ok(), start.elapsed()));
                            if let Ok(tls) = tls {
                                let _ = tls.write_all(b"ok".to_vec()).await;
                                let _ = tls.shutdown().await;
                            }
                        });
                    }
                }
            })
            .unwrap();
        });
        let target = Self {
            addr: rx.recv().unwrap(),
            meter,
            outcomes,
            client: Arc::new(client),
            handle,
            thread: Some(thread),
        };
        target.warm_up();
        target
    }

    /// One whole handshake before any test measures. The first handshake
    /// of a process pays its cryptography's one-time setup on the worker
    /// (aws-lc-rs, with the `post-quantum` feature: 22 ms of CPU, then
    /// 0.25 ms a handshake), which is not what any attack costs. On a
    /// crowded machine it can take longer than `STALL_TIMEOUT`: then another
    /// one follows.
    fn warm_up(&self) {
        let until = Instant::now() + Duration::from_secs(10);
        for tried in 1.. {
            let name = ServerName::try_from("localhost").unwrap();
            let mut conn = ClientConnection::new(self.client.clone(), name).unwrap();
            let mut tcp = self.connect();
            let mut answer = Vec::new();
            let _ = rustls::Stream::new(&mut conn, &mut tcp).read_to_end(&mut answer);
            self.outcomes(tried);
            if answer == b"ok" {
                break;
            }
            assert!(Instant::now() < until, "the warm-up handshakes failed");
        }
        self.outcomes.lock().unwrap().clear();
    }

    fn connect(&self) -> TcpStream {
        let tcp = TcpStream::connect(self.addr).unwrap();
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        tcp
    }

    /// Waits for `n` outcomes, for ten seconds at most.
    fn outcomes(&self, n: usize) -> Vec<(bool, Duration)> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let got = self.outcomes.lock().unwrap().clone();
            if got.len() >= n {
                return got;
            }
            assert!(
                Instant::now() < until,
                "{} of {n} handshakes ended",
                got.len()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The first records of a real client's handshake (its ClientHello).
    fn client_hello(&self) -> (ClientConnection, Vec<u8>) {
        let name = ServerName::try_from("localhost").unwrap();
        let mut conn = ClientConnection::new(self.client.clone(), name).unwrap();
        let mut hello = Vec::new();
        conn.write_tls(&mut hello).unwrap();
        (conn, hello)
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether the server closed `tcp` (end of stream or reset) within `within`.
fn closed(tcp: &mut TcpStream, within: Duration) -> bool {
    tcp.set_read_timeout(Some(within)).unwrap();
    let mut buf = [0; 4096];
    loop {
        match tcp.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return true,
            Err(_) => return false,
        }
    }
}

/// Plaintext handshake records cut into records of one byte each; any
/// other record as it was.
fn one_byte_records(wire: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 5 <= wire.len() {
        let len = usize::from(u16::from_be_bytes([wire[at + 3], wire[at + 4]]));
        let (header, body) = (&wire[at..at + 5], &wire[at + 5..at + 5 + len]);
        if header[0] == 22 {
            for &b in body {
                out.extend_from_slice(&[header[0], header[1], header[2], 0, 1, b]);
            }
        } else {
            out.extend_from_slice(&wire[at..at + 5 + len]);
        }
        at += 5 + len;
    }
    out
}

/// Clients that open a connection and send nothing, or the start of a
/// ClientHello and then a byte every 100 ms: each is closed by the
/// handshake timeout, and while they wait the server holds little for each.
#[test]
fn handshakes_that_stall_slowloris() {
    let target = Target::start(STALL_TIMEOUT);
    let (_, hello) = target.client_hello();
    let m = target.meter.start();
    let mut silent: Vec<TcpStream> = (0..100).map(|_| target.connect()).collect();
    let mut slow: Vec<TcpStream> = (0..100).map(|_| target.connect()).collect();
    for round in 0..10 {
        for tcp in &mut slow {
            let _ = tcp.write_all(&hello[round..round + 1]);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let outcomes = target.outcomes(200);
    assert!(outcomes.iter().all(|(ok, _)| !ok));
    let longest = outcomes.iter().map(|(_, t)| *t).max().unwrap();
    assert!(
        longest < STALL_TIMEOUT * 4,
        "a stalled handshake lasted {longest:?}"
    );
    for tcp in silent.iter_mut().chain(&mut slow) {
        assert!(closed(tcp, Duration::from_secs(2)));
    }
    target
        .meter
        .heap_within(&m, 4 * MIB, "200 stalled handshakes");
    target
        .meter
        .cpu_within(&m, Duration::from_millis(100), "200 stalled handshakes");
}

/// RUSTSEC-2024-0399 (rustls, 2024): a ClientHello spread over records
/// made rustls' `Acceptor::accept` panic. Here a real client's whole
/// handshake goes in records of one byte, and completes.
#[test]
fn a_client_hello_a_byte_a_record() {
    let target = Target::start(TIMEOUT);
    let m = target.meter.start();
    let (mut conn, hello) = target.client_hello();
    let mut tcp = target.connect();
    tcp.write_all(&one_byte_records(&hello)).unwrap();
    while conn.is_handshaking() {
        if conn.wants_write() {
            let mut wire = Vec::new();
            conn.write_tls(&mut wire).unwrap();
            tcp.write_all(&one_byte_records(&wire)).unwrap();
            continue;
        }
        if conn.read_tls(&mut tcp).unwrap() == 0 {
            panic!("the server closed during the handshake");
        }
        conn.process_new_packets().unwrap();
    }
    let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert_eq!(answer, b"ok");
    assert!(target.outcomes(1)[0].0, "the handshake failed");
    target
        .meter
        .heap_within(&m, 256 * KIB, "a ClientHello a byte a record");
    target.meter.cpu_within(
        &m,
        Duration::from_millis(50),
        "a ClientHello a byte a record",
    );
}

/// Bytes that are not a TLS handshake: an HTTP request, a record longer
/// than TLS allows, a handshake record of garbage, an alert, records of
/// no length. Each closes the connection at once, never after the timeout.
#[test]
fn bytes_that_are_not_a_handshake() {
    let target = Target::start(TIMEOUT);
    let m = target.meter.start();
    let cases: [(&str, Vec<u8>); 5] = [
        (
            "an HTTP request",
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
        ),
        ("a record of 2^14 + 1 bytes", {
            let mut r = vec![22, 3, 1, 0x40, 0x01];
            r.resize(5 + 0x4001, 1);
            r
        }),
        ("a handshake record of garbage", {
            let mut r = vec![22, 3, 1, 0x10, 0x00];
            r.extend((0..0x1000u32).map(|i| (i * 131) as u8));
            r
        }),
        ("a fatal alert", vec![21, 3, 1, 0, 2, 2, 40]),
        (
            "handshake records of no length",
            [22, 3, 1, 0, 0].repeat(1000),
        ),
    ];
    for (what, bytes) in &cases {
        let mut tcp = target.connect();
        let start = Instant::now();
        let _ = tcp.write_all(bytes);
        assert!(
            closed(&mut tcp, Duration::from_secs(2)),
            "{what}: still open"
        );
        assert!(
            start.elapsed() < TIMEOUT,
            "{what}: closed after {:?}",
            start.elapsed()
        );
    }
    let outcomes = target.outcomes(cases.len());
    assert!(outcomes.iter().all(|(ok, _)| !ok));
    target
        .meter
        .heap_within(&m, 256 * KIB, "bytes that are not a handshake");
    target.meter.cpu_within(
        &m,
        Duration::from_millis(20),
        "bytes that are not a handshake",
    );
}
