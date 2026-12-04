//! Answers on a port the workers share, to senders that send at the same
//! time. A file of its own: its 4,500 exchanges in a fraction of a second
//! load loopback, and on macOS a port closed meanwhile by a test running
//! alongside can then stay taken for a moment, which made
//! `tests/udp.rs`'s rebind test fail (see the pull request that added this).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use giong::net::UdpSocket;

/// What one worker did.
#[derive(Default)]
struct Worker {
    received: AtomicUsize,
    answered: AtomicUsize,
    /// Why its loop ended, once it has.
    end: std::sync::Mutex<Option<String>>,
}

fn report(workers: &[Worker]) -> String {
    workers
        .iter()
        .enumerate()
        .map(|(i, w)| {
            format!(
                "\n  worker {i}: {} received, {} answered, {}",
                w.received.load(Ordering::SeqCst),
                w.answered.load(Ordering::SeqCst),
                w.end.lock().unwrap().as_deref().unwrap_or("running"),
            )
        })
        .collect()
}

/// Senders that send at the same time to a port the workers share, so that
/// workers answer at the same moment. On macOS the workers' sockets are one
/// socket, and a send that met another worker's send holding its send-buffer
/// lock got `EAGAIN` with room in the socket, then waited for a "writable"
/// event that never came: the answer was never sent (merge-group run
/// 47300336575). Before the fix this failed in 40 of 40 runs on macOS 15
/// and 26.
#[test]
fn workers_of_a_shared_port_answer_senders_at_once() {
    const WORKERS: usize = 3;
    const SENDERS: usize = 3;
    const EXCHANGES: usize = 1500;
    // A port below the ephemeral range, free now, so that no client socket
    // of another test takes it in the meantime (as `tests/udp_offload.rs`
    // does, in another range). Free on the wildcard address too, whose
    // socket could take the datagrams sent here.
    let free = |p: u16| {
        std::net::UdpSocket::bind(("0.0.0.0", p)).is_ok()
            && std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok()
    };
    let port = (10_000u16..20_000)
        .map(|p| 10_000 + (p - 10_000 + (std::process::id() % 10_000) as u16) % 10_000)
        .find(|&p| free(p))
        .expect("a free port");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let workers: Arc<Vec<Worker>> = Arc::new((0..WORKERS).map(|_| Worker::default()).collect());
    let next = Arc::new(AtomicUsize::new(0));
    let bound = Arc::new(AtomicUsize::new(0));
    let rt = giong::Builder::new().workers(WORKERS).build().unwrap();
    let handle = rt.handle();
    let (w, n, b) = (workers.clone(), next.clone(), bound.clone());
    let server = std::thread::spawn(move || {
        rt.run(move |_| {
            let (w, n, b) = (w.clone(), n.clone(), b.clone());
            async move {
                let me = &w[n.fetch_add(1, Ordering::SeqCst)];
                let socket = UdpSocket::bind(addr).unwrap();
                b.fetch_add(1, Ordering::SeqCst);
                let end = loop {
                    let (got, from) = match giong::until_shutdown(socket.recv_from()).await {
                        None => break "shut down".to_string(),
                        Some(Err(e)) => break format!("recv_from failed: {e}"),
                        Some(Ok(received)) => received,
                    };
                    me.received.fetch_add(1, Ordering::SeqCst);
                    let reply = got.to_vec();
                    drop(got);
                    if let Err(e) = socket.send_to(reply, from).await.0 {
                        break format!("send_to {from} failed: {e}");
                    }
                    me.answered.fetch_add(1, Ordering::SeqCst);
                };
                *me.end.lock().unwrap() = Some(end);
            }
        })
        .unwrap();
    });
    while bound.load(Ordering::SeqCst) < WORKERS {
        std::thread::sleep(Duration::from_millis(1));
    }
    let senders: Vec<_> = (0..SENDERS)
        .map(|s| {
            let workers = workers.clone();
            std::thread::spawn(move || {
                let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                for i in 0..EXCHANGES {
                    let message = format!("sender {s} exchange {i}");
                    client.send_to(message.as_bytes(), addr).unwrap();
                    let mut buf = [0u8; 64];
                    match client.recv_from(&mut buf) {
                        Ok((n, _)) => assert_eq!(&buf[..n], message.as_bytes()),
                        Err(e) => panic!(
                            "sender {s}, exchange {i}: no answer in 10 s ({e}):{}",
                            report(&workers)
                        ),
                    }
                }
            })
        })
        .collect();
    for sender in senders {
        sender.join().unwrap();
    }
    handle.shutdown();
    server.join().unwrap();
    let answered: usize = workers
        .iter()
        .map(|w| w.answered.load(Ordering::SeqCst))
        .sum();
    assert_eq!(answered, SENDERS * EXCHANGES, "{}", report(&workers));
}
