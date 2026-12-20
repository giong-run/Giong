//! Setting up a connection with as few system calls as the driver allows,
//! without changing what the program sees: the sockets giong makes or
//! accepts on epoll are non-blocking from the start, and a connect under
//! way is checked with one more `connect`. These tests hold the edges of
//! that: sockets that come from elsewhere are still made non-blocking,
//! accepted sockets handed between workers too, and a connect reports what
//! it always reported, however often its task is woken before it ends.
#![cfg(target_os = "linux")]

use std::future::Future;
use std::net::{SocketAddr, TcpListener as StdListener};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::sync::{Arc, Barrier, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use giong::net::{TcpListener, TcpStream, UdpSocket};
use giong::DriverKind;
use socket2::{Domain, Socket, Type};

mod common;

/// Whether `fd` is in non-blocking mode.
fn nonblocking(fd: RawFd) -> bool {
    // SAFETY: a plain system call on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0, "{}", std::io::Error::last_os_error());
    flags & libc::O_NONBLOCK != 0
}

/// The drivers to test: epoll always, io_uring where it works. Where CI
/// says it must (`GIONG_TEST_EXPECT_DRIVER=io_uring`), not working fails.
fn drivers() -> Vec<DriverKind> {
    let mut kinds = vec![DriverKind::Epoll];
    match giong::Builder::new()
        .driver(DriverKind::IoUring)
        .block_on(async {})
    {
        Ok(()) => kinds.push(DriverKind::IoUring),
        Err(e) => assert_ne!(
            std::env::var("GIONG_TEST_EXPECT_DRIVER").as_deref(),
            Ok("io_uring"),
            "io_uring must work here, but: {e}"
        ),
    }
    kinds
}

/// A loopback listener whose queue of connections not yet accepted is full
/// once one connection waits in it (`listen(0)`): the kernel then drops
/// the SYN of the next, whose connect stays under way, its SYN sent again
/// after a second, until the queue has room.
struct FullListener {
    listener: StdListener,
    _queued: std::net::TcpStream,
    /// Bound to the listener's address without listening: holds the port
    /// once the listener is closed (`close`).
    port: Socket,
}

impl FullListener {
    /// `None` where the address family is not available (no IPv6).
    fn new(ip: &str) -> Option<Self> {
        let addr: SocketAddr = format!("{ip}:0").parse().unwrap();
        // Two sockets on one port: the kernel allows it to sockets with
        // `SO_REUSEADDR` of which none listens yet, and never picks such a
        // port for a socket that asks for any (port 0), as the other tests'
        // sockets do.
        let bound = |addr: SocketAddr| {
            let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None).ok()?;
            socket.set_reuse_address(true).unwrap();
            socket.bind(&addr.into()).ok()?;
            Some(socket)
        };
        let port = bound(addr)?;
        let addr = port.local_addr().unwrap().as_socket().unwrap();
        let socket = bound(addr).unwrap();
        socket.listen(0).unwrap();
        let listener = StdListener::from(socket);
        let queued = std::net::TcpStream::connect(addr).unwrap();
        // The connect returned when the client's side was set up. The queue
        // is full once the listener's side is, which the kernel does on the
        // client's last packet of the handshake: wait for its count.
        let start = Instant::now();
        while waiting(&listener) == 0 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{ip}: a connection made is not in the listener's queue"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        Some(Self {
            listener,
            _queued: queued,
            port,
        })
    }

    fn addr(&self) -> SocketAddr {
        self.listener.local_addr().unwrap()
    }

    /// Closes the listener and the connection in its queue. The port stays
    /// bound, by the socket returned, with nothing listening on it: until
    /// that socket is dropped a SYN to it is answered with a reset, and no
    /// other test's listener can get the port and answer instead.
    #[must_use]
    fn close(self) -> Socket {
        self.port
    }

    /// Makes room: takes every connection waiting in the queue, on a
    /// thread that keeps them until the process ends.
    fn make_room(self) -> std::thread::JoinHandle<()> {
        self.listener.set_nonblocking(false).unwrap();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            while let Ok((s, _)) = self.listener.accept() {
                kept.push(s);
            }
        })
    }
}

/// How many connections wait in `listener`'s queue to be accepted: the
/// count the kernel holds against the queue's length when a SYN arrives.
fn waiting(listener: &StdListener) -> u32 {
    // SAFETY: `tcp_info` is plain numbers, for which zero is a value.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes into `info`, which is
    // that long.
    let rc = unsafe {
        libc::getsockopt(
            listener.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            std::ptr::addr_of_mut!(info).cast(),
            &mut len,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    // For a listening socket this field is the length of its accept queue.
    info.tcpi_unacked
}

/// Polls `inner` and, while it is pending, wakes its own task at once: the
/// operation inside is polled again on every turn of the event loop, long
/// before the kernel has anything to report (a wake-up that says nothing,
/// as a `select` or a shared waker gives).
struct Restless<F> {
    inner: Pin<Box<F>>,
    polls: u64,
}

impl<F: Future> Future for Restless<F> {
    type Output = (F::Output, u64);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.polls += 1;
        match self.inner.as_mut().poll(cx) {
            Poll::Ready(v) => Poll::Ready((v, self.polls)),
            Poll::Pending => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
}

fn restless<F: Future>(inner: F) -> Restless<F> {
    Restless {
        inner: Box::pin(inner),
        polls: 0,
    }
}

/// A connect to a closed port fails as it always has, on every driver and
/// both address families: `ConnectionRefused`, errno `ECONNREFUSED`, no
/// giong code, nothing left in the driver.
#[test]
fn a_connect_to_a_closed_port_is_refused_as_before() {
    for kind in drivers() {
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let (_refusing, addr) = common::refusing_addr();
                let err = TcpStream::connect(addr).await.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused, "{kind}");
                assert_eq!(err.raw_os_error(), Some(libc::ECONNREFUSED), "{kind}");
                assert_eq!(giong::error::code(&err), None, "{kind}");
                assert_eq!(giong::observe::worker_stats().tracked_ops, 0, "{kind}");
            })
            .unwrap();
    }
}

/// A connect that is under way when the port closes: the SYN sent again
/// gets a reset, which the connect reports, after its task was woken many
/// times for nothing. The error is the one the kernel gives a blocking
/// connect.
#[test]
fn a_connect_under_way_to_a_port_that_closes_is_refused() {
    for kind in drivers() {
        for ip in ["127.0.0.1", "[::1]"] {
            let Some(full) = FullListener::new(ip) else {
                continue;
            };
            let addr = full.addr();
            giong::Builder::new()
                .driver(kind)
                .block_on(async move {
                    let start = Instant::now();
                    let closing = giong::spawn(async move {
                        giong::time::sleep(Duration::from_millis(100)).await;
                        full.close()
                    });
                    let (res, polls) = restless(TcpStream::connect(addr)).await;
                    // Held until the connect has had its answer.
                    let _port = closing.await.unwrap();
                    let err = res.unwrap_err();
                    assert_eq!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused,
                        "{kind} {ip}: {err}"
                    );
                    assert_eq!(err.raw_os_error(), Some(libc::ECONNREFUSED), "{kind} {ip}");
                    assert_eq!(giong::error::code(&err), None, "{kind} {ip}");
                    // Woken for nothing all the while.
                    assert!(polls > 10, "{kind} {ip}: polled {polls} times");
                    assert!(start.elapsed() >= Duration::from_millis(100));
                    assert_eq!(giong::observe::worker_stats().tracked_ops, 0, "{kind} {ip}");
                })
                .unwrap();
        }
    }
}

/// A connect polled again and again while its handshake waits for room
/// in the listener's queue stays pending, and connects once there is room:
/// every early wake-up is told "still connecting".
#[test]
fn a_connect_woken_before_its_handshake_ends_still_connects() {
    for kind in drivers() {
        for ip in ["127.0.0.1", "[::1]"] {
            let Some(full) = FullListener::new(ip) else {
                continue;
            };
            let addr = full.addr();
            giong::Builder::new()
                .driver(kind)
                .block_on(async move {
                    let mut connect = restless(TcpStream::connect(addr));
                    // Still under way after many polls.
                    let early = giong::time::timeout(Duration::from_millis(150), &mut connect);
                    assert!(
                        early.await.is_err(),
                        "{kind} {ip}: connected with a full queue"
                    );
                    let taker = full.make_room();
                    // The SYN goes again a second after the first.
                    let (res, polls) = giong::time::timeout(Duration::from_secs(10), connect)
                        .await
                        .unwrap_or_else(|_| panic!("{kind} {ip}: never connected"));
                    let stream = res.unwrap();
                    assert!(polls > 10, "{kind} {ip}: polled {polls} times");
                    assert_eq!(stream.peer_addr().unwrap(), addr, "{kind} {ip}");
                    if kind == DriverKind::Epoll {
                        assert!(nonblocking(stream.as_raw_fd()));
                    }
                    // The stream works: what it sends arrives.
                    stream.write_all(&b"ping"[..]).await.0.unwrap();
                    drop(stream);
                    drop(taker);
                })
                .unwrap();
        }
    }
}

/// A client's first receive gets what the server sent, whenever it came:
/// before the client asks (with the end of the stream behind it, or not),
/// or after. On epoll a socket giong connects starts out known to be empty,
/// and only an event says otherwise.
#[test]
fn a_client_receives_what_the_server_sends_first() {
    for kind in drivers() {
        for (server_waits, client_waits, closes) in [
            (false, true, false),
            (false, true, true),
            (true, false, false),
            (false, false, true),
        ] {
            let listener = StdListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                use std::io::Write;
                let (mut s, _) = listener.accept().unwrap();
                if server_waits {
                    std::thread::sleep(Duration::from_millis(50));
                }
                s.write_all(b"hello").unwrap();
                if closes {
                    drop(s);
                } else {
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
            giong::Builder::new()
                .driver(kind)
                .block_on(async move {
                    let what = format!("{kind}: server waits {server_waits}, client waits {client_waits}, closes {closes}");
                    let stream = TcpStream::connect(addr).await.unwrap();
                    if client_waits {
                        // The greeting (and the end) arrive meanwhile.
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let read = async {
                        let mut got = Vec::new();
                        while got.len() < 5 {
                            let buf = stream.recv().await.unwrap();
                            assert!(!buf.is_empty(), "{what}: end after {got:?}");
                            got.extend_from_slice(&buf);
                        }
                        assert_eq!(got, b"hello", "{what}");
                        if closes {
                            assert!(stream.recv().await.unwrap().is_empty(), "{what}");
                        }
                    };
                    giong::time::timeout(Duration::from_secs(5), read)
                        .await
                        .unwrap_or_else(|_| panic!("{what}: stuck"));
                })
                .unwrap();
            server.join().unwrap();
        }
    }
}

/// A connect cut short by a timeout while it is under way leaves nothing
/// behind, and the next connect works.
#[test]
fn a_connect_under_way_ends_at_its_timeout() {
    for kind in drivers() {
        let full = FullListener::new("127.0.0.1").unwrap();
        let addr = full.addr();
        giong::Builder::new()
            .driver(kind)
            .block_on(async move {
                let res = giong::time::timeout(
                    Duration::from_millis(100),
                    restless(TcpStream::connect(addr)),
                )
                .await;
                assert!(res.is_err(), "{kind}: connected with a full queue");
                // io_uring reports the cancelled connect a moment later.
                let start = Instant::now();
                while giong::observe::worker_stats().tracked_ops != 0 {
                    assert!(
                        start.elapsed() < Duration::from_secs(5),
                        "{kind}: left behind"
                    );
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let other = listener.local_addr().unwrap();
                let c = TcpStream::connect(other).await.unwrap();
                let s = listener.accept().await.unwrap();
                c.write_all(&b"x"[..]).await.0.unwrap();
                assert_eq!(&s.recv().await.unwrap()[..], b"x");
                drop(full);
            })
            .unwrap();
    }
}

/// A blocking socket handed in with `from_std` is made non-blocking by the
/// epoll driver at its first operation, as before; also when its number
/// is that of an accepted connection closed unused a moment before, which
/// the driver knew to be non-blocking.
#[test]
fn a_blocking_socket_from_std_is_made_non_blocking_on_epoll() {
    giong::Builder::new()
        .driver(DriverKind::Epoll)
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let std_listener = StdListener::bind("127.0.0.1:0").unwrap();
            let std_addr = std_listener.local_addr().unwrap();
            for round in 0..2 {
                // An accepted connection, closed before any operation.
                let _client = std::net::TcpStream::connect(addr).unwrap();
                let accepted = listener.accept().await.unwrap();
                let reused = accepted.as_raw_fd();
                assert!(nonblocking(reused));
                drop(accepted);
                // A blocking socket, likely on the same number.
                let blocking = std::net::TcpStream::connect(std_addr).unwrap();
                let (mut peer, _) = std_listener.accept().unwrap();
                assert!(!nonblocking(blocking.as_raw_fd()));
                let same = blocking.as_raw_fd() == reused;
                let stream = TcpStream::from_std(blocking);
                stream.write_all(&b"hello"[..]).await.0.unwrap();
                assert!(
                    nonblocking(stream.as_raw_fd()),
                    "round {round}: left blocking (same number as the accepted one: {same})"
                );
                use std::io::Write;
                peer.write_all(b"back").unwrap();
                assert_eq!(&stream.recv().await.unwrap()[..], b"back");
            }
        })
        .unwrap();
}

/// The same for a UDP socket handed in with `from_std` after a UDP socket
/// giong made (non-blocking from the start) was closed unused.
#[test]
fn a_blocking_udp_socket_from_std_is_made_non_blocking_on_epoll() {
    giong::Builder::new()
        .driver(DriverKind::Epoll)
        .block_on(async {
            let made = UdpSocket::bind("127.0.0.1:0").unwrap();
            assert!(nonblocking(made.as_raw_fd()));
            let reused = made.as_raw_fd();
            drop(made);
            let blocking = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            assert!(!nonblocking(blocking.as_raw_fd()));
            let same = blocking.as_raw_fd() == reused;
            let socket = UdpSocket::from_std(blocking);
            peer.send_to(b"x", socket.local_addr().unwrap()).unwrap();
            let (got, _) = socket.recv_from().await.unwrap();
            assert_eq!(&got[..], b"x");
            assert!(
                nonblocking(socket.as_raw_fd()),
                "left blocking (same number as the closed one: {same})"
            );
        })
        .unwrap();
}

/// Connections accepted by one worker's balanced listener and handed to
/// another worker are non-blocking there, and work: two workers on epoll,
/// worker 1 made to look busy, every connection queued on worker 1's
/// listener before worker 0 opens its own, so worker 1 accepts each and
/// hands it to worker 0.
#[test]
fn connections_handed_to_another_worker_are_non_blocking() {
    const CONNECTIONS: usize = 6;
    let rt = giong::Builder::new()
        .workers(2)
        .driver(DriverKind::Epoll)
        .build()
        .unwrap();
    let handle = rt.handle();
    let (_holder, port) = common::shared_port();
    let worker1_listens = Arc::new(Barrier::new(2));
    let queued = Arc::new(Barrier::new(3));
    let worker0_listens = Arc::new(Barrier::new(2));
    let got = Arc::new(Mutex::new(Vec::new()));
    let (l1, q) = (worker1_listens.clone(), queued.clone());
    let client = std::thread::spawn(move || {
        l1.wait();
        let streams: Vec<_> = (0..CONNECTIONS)
            .map(|_| std::net::TcpStream::connect(("127.0.0.1", port)).unwrap())
            .collect();
        q.wait();
        for mut s in streams {
            use std::io::{Read, Write};
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            s.write_all(b"?").unwrap();
            let mut answer = [0; 2];
            s.read_exact(&mut answer).unwrap();
            assert_eq!(&answer, b"ok");
        }
    });
    let g = got.clone();
    rt.run(move |index| {
        let (worker1_listens, queued, worker0_listens, got, handle) = (
            worker1_listens.clone(),
            queued.clone(),
            worker0_listens.clone(),
            g.clone(),
            handle.clone(),
        );
        async move {
            let addr = ("127.0.0.1", port);
            if index == 1 {
                for _ in 0..20 {
                    drop(giong::spawn(giong::shutdown_signal()));
                }
                giong::yield_now().await;
                let listener = TcpListener::bind_balanced(addr).unwrap();
                worker1_listens.wait();
                queued.wait();
                worker0_listens.wait();
                // Each connection goes to worker 0, the less busy.
                let accept = async {
                    loop {
                        let stream = listener.accept().await.unwrap();
                        got.lock()
                            .unwrap()
                            .push((1, nonblocking(stream.as_raw_fd())));
                        drop(giong::spawn(async move {
                            let _keep = stream;
                            giong::shutdown_signal().await;
                        }));
                    }
                };
                giong::until_shutdown(accept).await;
            } else {
                queued.wait();
                let listener = TcpListener::bind_balanced(addr).unwrap();
                worker0_listens.wait();
                let mut served = 0;
                while served < CONNECTIONS {
                    let stream = listener.accept().await.unwrap();
                    got.lock()
                        .unwrap()
                        .push((0, nonblocking(stream.as_raw_fd())));
                    // Works, and is non-blocking once the driver has it.
                    assert_eq!(&stream.recv().await.unwrap()[..], b"?");
                    stream.write_all(&b"ok"[..]).await.0.unwrap();
                    assert!(nonblocking(stream.as_raw_fd()));
                    served += 1;
                }
                handle.shutdown();
            }
        }
    })
    .unwrap();
    client.join().unwrap();
    let got = got.lock().unwrap().clone();
    assert!(got.iter().all(|&(_, nb)| nb), "{got:?}");
    // Worker 0 opened its listener only after every connection was queued
    // on worker 1's: whatever it served was handed over.
    assert_eq!(
        got.iter().filter(|&&(w, _)| w == 0).count(),
        CONNECTIONS,
        "{got:?}"
    );
}
