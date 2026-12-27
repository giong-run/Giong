//! UDP: send_to, recv_from (multishot + provided buffers), read_from.

// Some tests and their helpers are Unix-only for now.
#![cfg_attr(windows, allow(dead_code, unused_imports))]

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

mod common;

use giong::net::UdpSocket;
use giong::time::{sleep, timeout};

fn socket() -> (UdpSocket, SocketAddr) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    (socket, addr)
}

/// Lets this process open at least `needed` descriptors, by raising the soft
/// limit (often 1024) towards the hard one.
#[cfg(unix)]
fn allow_open_files(needed: u64) {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain system calls with a valid `rlimit`.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
        if lim.rlim_cur >= needed {
            return;
        }
        assert!(
            lim.rlim_max >= needed,
            "this test needs {needed} open files, and the hard limit is {} (ulimit -Hn)",
            lim.rlim_max
        );
        lim.rlim_cur = needed;
        assert_eq!(
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
    }
}

/// Deterministic pseudo-random payload.
fn payload(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[test]
fn datagrams_roundtrip_with_their_sender() {
    giong::block_on(async {
        let (a, a_addr) = socket();
        let (b, b_addr) = socket();
        for round in 0..200u64 {
            let data = payload((round as usize * 53) % 1400, round);
            let (res, data) = a.send_to(data, b_addr).await;
            assert_eq!(res.unwrap(), data.len());
            let (got, from) = b.recv_from().await.unwrap();
            assert_eq!(from, a_addr);
            assert!(!got.is_truncated());
            assert!(*got == data[..]);
            drop(got);

            // And back, to the address the datagram came from.
            let (res, _) = b.send_to(&b"ack"[..], from).await;
            assert_eq!(res.unwrap(), 3);
            assert_eq!(&*a.recv().await.unwrap(), b"ack");
        }
    });
}

#[test]
fn an_empty_datagram_is_a_datagram() {
    giong::block_on(async {
        let (a, a_addr) = socket();
        let (b, b_addr) = socket();
        a.send_to(Vec::new(), b_addr).await.0.unwrap();
        a.send_to("after", b_addr).await.0.unwrap();
        let (first, from) = b.recv_from().await.unwrap();
        assert_eq!((first.len(), from), (0, a_addr));
        assert_eq!(&*b.recv().await.unwrap(), b"after");
    });
}

#[test]
fn read_from_refuses_a_buffer_with_no_room_and_keeps_the_datagram() {
    // Vec::new() has no capacity: the datagram used to be received into it
    // and lost, with Ok(0) as the only sign.
    giong::block_on(async {
        let (a, a_addr) = socket();
        let (b, b_addr) = socket();
        a.send_to("hello", b_addr).await.0.unwrap();
        sleep(Duration::from_millis(5)).await;
        let (res, _) = b.read_from(Vec::new()).await;
        let err = res.unwrap_err();
        assert_eq!(
            giong::error::code(&err),
            Some(giong::error::Code::EmptyBuffer),
            "{err}"
        );
        let (res, buf) = timeout(Duration::from_secs(5), b.read_from(Vec::with_capacity(64)))
            .await
            .expect("the datagram was lost");
        assert_eq!(res.unwrap(), (5, a_addr));
        assert_eq!(buf, b"hello");
    });
}

#[test]
fn ipv6_works_too() {
    giong::block_on(async {
        let Ok(a) = UdpSocket::bind("[::1]:0") else {
            eprintln!("no IPv6 loopback here; skipped");
            return;
        };
        let b = UdpSocket::bind("[::1]:0").unwrap();
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        assert!(a_addr.is_ipv6());
        a.send_to("six", b_addr).await.0.unwrap();
        let (got, from) = b.recv_from().await.unwrap();
        assert_eq!((&*got, from), (&b"six"[..], a_addr));
    });
}

#[test]
fn connected_sockets_send_and_filter() {
    giong::block_on(async {
        let (a, a_addr) = socket();
        let (b, b_addr) = socket();
        let (stranger, _) = socket();
        a.connect(b_addr).unwrap();
        b.connect(a_addr).unwrap();
        assert_eq!(a.peer_addr().unwrap(), b_addr);

        // A connected socket only hears its peer.
        stranger.send_to("noise", b_addr).await.0.unwrap();
        a.send("signal").await.0.unwrap();
        assert_eq!(&*b.recv().await.unwrap(), b"signal");
        b.send(b"reply".to_vec()).await.0.unwrap();
        assert_eq!(&*a.recv().await.unwrap(), b"reply");
        assert!(timeout(Duration::from_millis(20), b.recv()).await.is_err());

        // Without a peer, `send` has nowhere to go.
        let err = stranger.send("lost").await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(common::errno::NO_PEER));
    });
}

#[test]
fn recv_from_is_cancel_safe_and_loses_no_datagram() {
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        let mut received = Vec::new();
        for round in 0..100u32 {
            // Most of these time out; whatever arrives while no call is
            // waiting must be handed to a later one.
            if round % 3 == 0 {
                a.send_to(round.to_be_bytes().to_vec(), b_addr)
                    .await
                    .0
                    .unwrap();
            }
            if let Ok(got) = timeout(Duration::from_micros(300), b.recv()).await {
                received.push(u32::from_be_bytes(got.unwrap()[..].try_into().unwrap()));
            }
        }
        while received.len() < 34 {
            let got = timeout(Duration::from_secs(5), b.recv()).await.unwrap();
            received.push(u32::from_be_bytes(got.unwrap()[..].try_into().unwrap()));
        }
        let expected: Vec<u32> = (0..100).filter(|r| r % 3 == 0).collect();
        assert_eq!(received, expected);
    });
}

#[test]
fn a_burst_arrives_complete_and_in_order() {
    // More datagrams than the receive backlog holds in pool buffers (an
    // eighth of a pool of 64, so 8), sent before the receiver looks, with the
    // pool running low: the rest wait on the heap or in the kernel.
    giong::Builder::new()
        .recv_buffers(64, 8192)
        .block_on(async {
            let (a, _) = socket();
            let (b, b_addr) = socket();
            // Arm the receive first, so the datagrams reach user space.
            assert!(timeout(Duration::from_millis(1), b.recv()).await.is_err());
            const COUNT: u32 = 64;
            for i in 0..COUNT {
                let mut data = payload(600, u64::from(i));
                data[..4].copy_from_slice(&i.to_be_bytes());
                a.send_to(data, b_addr).await.0.unwrap();
            }
            sleep(Duration::from_millis(30)).await;
            for i in 0..COUNT {
                let got = timeout(Duration::from_secs(5), b.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let mut expected = payload(600, u64::from(i));
                expected[..4].copy_from_slice(&i.to_be_bytes());
                assert!(*got == expected[..], "datagram {i}");
            }
            assert!(timeout(Duration::from_millis(20), b.recv()).await.is_err());
        })
        .unwrap();
}

#[test]
fn long_datagrams_are_truncated_by_recv_from_and_whole_with_read_from() {
    giong::block_on(async {
        let (a, a_addr) = socket();
        let (pooled, pooled_addr) = socket();
        let (owned, owned_addr) = socket();
        let data = payload(20_000, 3);

        // The pool's buffers are 16 KiB by default, 44 bytes of which hold the
        // sender's address.
        a.send_to(data.clone(), pooled_addr).await.0.unwrap();
        let (got, from) = pooled.recv_from().await.unwrap();
        assert!(got.is_truncated());
        assert_eq!((got.len(), from), (16384 - 44, a_addr));
        assert!(*got == data[..got.len()]);
        drop(got);
        // The longest datagram that fits is not truncated.
        a.send_to(data[..16384 - 44].to_vec(), pooled_addr)
            .await
            .0
            .unwrap();
        let got = pooled.recv().await.unwrap();
        assert!(!got.is_truncated() && *got == data[..16384 - 44]);

        // A buffer of one's own takes the whole datagram.
        a.send_to(data.clone(), owned_addr).await.0.unwrap();
        let (res, buf) = owned.read_from(Vec::with_capacity(65_536)).await;
        assert_eq!(res.unwrap(), (20_000, a_addr));
        assert!(buf == data);
        // The buffer is reused; a shorter one cuts the datagram off.
        a.send_to(data.clone(), owned_addr).await.0.unwrap();
        let (res, small) = owned.read_from(Vec::with_capacity(100)).await;
        assert_eq!(res.unwrap().0, 100);
        assert!(small == data[..100]);

        // The two ways of receiving do not mix.
        let (res, _) = pooled.read_from(buf).await;
        assert_eq!(res.unwrap_err().kind(), ErrorKind::InvalidInput);
    });
}

#[test]
fn a_datagram_already_waiting_and_too_long_for_the_buffer_is_cut_safely() {
    // The datagram is there before the receive starts, so the receive ends
    // inside the call, cut off. On Windows that is a warning status, which
    // still reports through the completion port: the receive's record must
    // live until then, while the worker goes on with other I/O.
    giong::block_on(async {
        let (a, a_addr) = socket();
        let (b, b_addr) = socket();
        let data = payload(2000, 7);
        let mut buf = Vec::with_capacity(512);
        for round in 0..200 {
            a.send_to(data.clone(), b_addr).await.0.unwrap();
            // Let the datagram arrive first.
            sleep(Duration::from_millis(1)).await;
            let (res, got) = b.read_from(buf).await;
            assert_eq!(res.unwrap(), (512, a_addr), "round {round}");
            assert!(got == data[..512], "round {round}");
            buf = got;
            // Other I/O on the worker meanwhile, in both directions.
            b.send_to(vec![round as u8; 64], a_addr).await.0.unwrap();
            let (back, from) = a.recv_from().await.unwrap();
            assert_eq!((back.len(), back[0], from), (64, round as u8, b_addr));
        }
    });
}

#[test]
fn a_send_to_a_peer_that_has_gone_does_not_fail_later_receives() {
    // The peer's port is closed, so the system answers the datagram with
    // an ICMP "port unreachable". Unix reports that only on a connected
    // socket; on Windows it would fail the next receive with a reset, and
    // a server's receive loop would end there.
    giong::block_on(async {
        let (server, server_addr) = socket();
        let (client, client_addr) = socket();
        let (second, second_addr) = socket();
        // A port the kernel never hands out for port 0: a closed port-0
        // port would be given to the next socket bound to port 0, in this
        // test or in one running alongside, and the late replies would
        // arrive there (seen here: 10 bytes from the gone address instead of
        // the client's 5; in #997, `an_unread_socket_does_not_pin_the_buffer_pool`
        // got "late reply" instead of its own datagram).
        let gone_addr = port_outside_ephemeral_range([127, 0, 0, 1]);
        for _ in 0..3 {
            server
                .send_to(b"late reply".to_vec(), gone_addr)
                .await
                .0
                .unwrap();
        }
        sleep(Duration::from_millis(50)).await;
        client
            .send_to(b"next".to_vec(), server_addr)
            .await
            .0
            .unwrap();
        let (got, from) = timeout(Duration::from_secs(5), server.recv_from())
            .await
            .expect("the datagram arrives")
            .expect("the receive goes on");
        assert_eq!((&*got, from), (&b"next"[..], client_addr));
        // And with a buffer of one's own.
        let (server, server_addr) = (second, second_addr);
        for _ in 0..3 {
            server
                .send_to(b"late reply".to_vec(), gone_addr)
                .await
                .0
                .unwrap();
        }
        sleep(Duration::from_millis(50)).await;
        client
            .send_to(b"again".to_vec(), server_addr)
            .await
            .0
            .unwrap();
        let (res, buf) = server.read_from(Vec::with_capacity(64)).await;
        assert_eq!(res.unwrap(), (5, client_addr));
        assert_eq!(buf, b"again");
    });
}

/// The sends that do not wait rely on the socket being non-blocking from
/// the start, before the driver has seen it: on Windows, where no send has
/// a flag that says so. (One name on every system, for the simulator's
/// index; the body is Windows'.)
#[test]
fn a_new_socket_is_non_blocking_before_its_first_operation() {
    #[cfg(windows)]
    giong::block_on(async {
        use std::os::windows::io::AsRawSocket;
        let (sock, _) = socket();
        let mut byte = [0u8; 1];
        // A blocking socket would wait here for a datagram that never comes.
        // SAFETY: an open socket and a local buffer of the size given.
        let n = unsafe {
            windows_sys::Win32::Networking::WinSock::recv(
                sock.as_raw_socket() as _,
                byte.as_mut_ptr(),
                1,
                0,
            )
        };
        assert_eq!(n, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(10035), // WSAEWOULDBLOCK
        );
    });
}

#[test]
fn larger_pool_buffers_carry_larger_datagrams() {
    giong::Builder::new()
        .recv_buffers(64, 65_536)
        .block_on(async {
            let (a, _) = socket();
            let (b, b_addr) = socket();
            let data = payload(60_000, 5);
            a.send_to(data.clone(), b_addr).await.0.unwrap();
            let got = b.recv().await.unwrap();
            assert!(!got.is_truncated() && *got == data[..]);
        })
        .unwrap();
}

#[test]
fn works_with_the_standard_library_on_the_other_side() {
    let std_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let std_addr = std_socket.local_addr().unwrap();
    std_socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let giong_addr: SocketAddr = addr_rx.recv().unwrap();
        let mut buf = [0u8; 2048];
        for i in 0..100u32 {
            std_socket.send_to(&i.to_be_bytes(), giong_addr).unwrap();
            let (n, from) = std_socket.recv_from(&mut buf).unwrap();
            assert_eq!((from, &buf[..n]), (giong_addr, &(i + 1).to_be_bytes()[..]));
        }
    });
    giong::block_on(async {
        // A socket made by the standard library, handed to giong.
        let socket = UdpSocket::from_std(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        addr_tx.send(socket.local_addr().unwrap()).unwrap();
        for _ in 0..100 {
            let (got, from) = socket.recv_from().await.unwrap();
            assert_eq!(from, std_addr);
            let n = u32::from_be_bytes(got[..].try_into().unwrap());
            drop(got);
            socket
                .send_to((n + 1).to_be_bytes().to_vec(), from)
                .await
                .0
                .unwrap();
        }
    });
    peer.join().unwrap();
}

#[test]
fn many_tasks_send_on_one_socket() {
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        let a = Rc::new(a);
        const TASKS: u32 = 50;
        let senders: Vec<_> = (0..TASKS)
            .map(|i| {
                let a = a.clone();
                giong::spawn(async move {
                    a.send_to(i.to_be_bytes().to_vec(), b_addr).await.0.unwrap();
                })
            })
            .collect();
        let mut seen = vec![false; TASKS as usize];
        for _ in 0..TASKS {
            let got = timeout(Duration::from_secs(5), b.recv())
                .await
                .unwrap()
                .unwrap();
            let i = u32::from_be_bytes(got[..].try_into().unwrap()) as usize;
            assert!(!std::mem::replace(&mut seen[i], true), "datagram {i} twice");
        }
        for sender in senders {
            sender.await.unwrap();
        }
    });
}

#[test]
fn many_tasks_receive_on_one_socket() {
    // Each datagram wakes a waiting task of its own. Before 0.9 the tasks
    // shared one wake-up slot on io_uring: only the last task to wait was
    // woken, and the others never saw the datagrams queued for them.
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        let b = Rc::new(b);
        const TASKS: u32 = 8;
        let receivers: Vec<_> = (0..TASKS)
            .map(|_| {
                let b = b.clone();
                giong::spawn(async move {
                    let got = timeout(Duration::from_secs(5), b.recv())
                        .await
                        .expect("a waiting task was never woken")
                        .unwrap();
                    u32::from_be_bytes(got[..].try_into().unwrap())
                })
            })
            .collect();
        // Let every task start waiting.
        sleep(Duration::from_millis(20)).await;
        for i in 0..TASKS {
            a.send_to(i.to_be_bytes().to_vec(), b_addr).await.0.unwrap();
        }
        let sent = std::time::Instant::now();
        let mut seen = vec![false; TASKS as usize];
        for r in receivers {
            let i = r.await.unwrap() as usize;
            assert!(!std::mem::replace(&mut seen[i], true), "datagram {i} twice");
        }
        // A task that is not woken still gets its datagram when its timeout
        // polls it at the deadline: check that nobody waited for that.
        let waited = sent.elapsed();
        assert!(
            waited < Duration::from_secs(2),
            "tasks were woken late: {waited:?}"
        );
    });
}

#[test]
fn a_waiting_task_gets_a_datagram_another_receive_took_from_the_socket() {
    // A task waits on a socket; datagrams arrive, and before the event loop
    // looks, another task's receives take them all out of the socket, the
    // last of them in one system call with a datagram more than that task
    // asks for (the epoll driver receives several at once on a busy
    // socket). That datagram must go to the waiting task: the socket is
    // empty by then, so no readiness event would ever wake it.
    giong::block_on(async {
        let (b, b_addr) = socket();
        let b = Rc::new(b);
        let a = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let waiter = {
            let b = b.clone();
            giong::spawn(async move { b.recv().await.unwrap().to_vec() })
        };
        // Let it start waiting.
        sleep(Duration::from_millis(20)).await;
        for i in 0u32..4 {
            a.send_to(&i.to_be_bytes(), b_addr).unwrap();
        }
        // Three receives without a turn of the event loop in between: the
        // receive batch grows from one datagram to two on the third.
        let mut seen = vec![false; 4];
        for _ in 0..3 {
            let got = b.recv().await.unwrap();
            seen[u32::from_be_bytes(got[..].try_into().unwrap()) as usize] = true;
        }
        let got = timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the waiting task was never woken")
            .unwrap();
        seen[u32::from_be_bytes(got[..].try_into().unwrap()) as usize] = true;
        assert!(seen.iter().all(|&s| s), "{seen:?}");
    });
}

#[test]
fn a_receiver_that_gave_up_does_not_take_the_next_datagram() {
    // A task stops waiting (its receive timed out); the next datagram must
    // wake the task that is waiting now, not the one that left.
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        let b = Rc::new(b);
        let b1 = b.clone();
        giong::spawn(async move {
            assert!(timeout(Duration::from_millis(10), b1.recv()).await.is_err());
            // Keep this task alive, so that a wake-up meant for the other
            // one would land here.
            sleep(Duration::from_secs(10)).await;
        });
        sleep(Duration::from_millis(30)).await;
        let b2 = b.clone();
        let waiting = giong::spawn(async move {
            timeout(Duration::from_secs(5), b2.recv())
                .await
                .expect("the waiting task was not woken")
                .unwrap()
                .to_vec()
        });
        sleep(Duration::from_millis(10)).await;
        let sent = std::time::Instant::now();
        a.send_to(&b"next"[..], b_addr).await.0.unwrap();
        assert_eq!(waiting.await.unwrap(), b"next");
        let waited = sent.elapsed();
        assert!(
            waited < Duration::from_secs(2),
            "the task was woken late: {waited:?}"
        );
    });
}

#[test]
fn a_task_that_only_sends_lets_the_others_run() {
    // Sends of datagrams complete at once, so a task that does nothing else
    // never waits; the runtime must still make it give way now and then.
    giong::block_on(async {
        let (a, _) = socket();
        let (_b, b_addr) = socket();
        let ran = Rc::new(std::cell::Cell::new(false));
        let r = ran.clone();
        giong::spawn(async move { r.set(true) });
        let mut first_seen = None;
        for i in 0..5_000u32 {
            a.send_to(&b"x"[..], b_addr).await.0.unwrap();
            if ran.get() {
                first_seen = Some(i);
                break;
            }
        }
        let i = first_seen.expect("the other task never ran during 5000 sends");
        assert!(i < 1_000, "the other task first ran after {i} sends");
    });
}

#[test]
fn every_worker_can_bind_the_same_port() {
    // No other test binds to 127.0.0.2, and the port is one the kernel never
    // hands out for port 0: a socket of a test running at the same time,
    // bound to port 0 of any address (0.0.0.0 included), cannot take it
    // before the workers bind it.
    // macOS has 127.0.0.1 only, unless more are added to the interface.
    const LAST: u8 = if cfg!(target_os = "macos") { 1 } else { 2 };
    const WORKERS: usize = 3;
    let ip = std::net::Ipv4Addr::new(127, 0, 0, LAST);
    let port = port_outside_ephemeral_range(ip.octets()).port();
    let workers: Arc<Vec<EchoWorker>> =
        Arc::new((0..WORKERS).map(|_| EchoWorker::default()).collect());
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
                let socket = UdpSocket::bind((ip, port)).unwrap();
                #[cfg(unix)]
                me.fd.store(
                    std::os::fd::AsRawFd::as_raw_fd(&socket) as usize,
                    Ordering::SeqCst,
                );
                b.fetch_add(1, Ordering::SeqCst);
                // Every way out of the loop is recorded, so that a sender
                // that gets no answer can say what each worker did (#340).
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
    // Many senders: the kernel picks a worker by the sender's address.
    const SENDERS: usize = 40;
    for i in 0..SENDERS {
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let message = format!("sender {i}");
        client.send_to(message.as_bytes(), (ip, port)).unwrap();
        let mut buf = [0u8; 64];
        match client.recv_from(&mut buf) {
            Ok((n, _)) => assert_eq!(&buf[..n], message.as_bytes()),
            Err(e) => panic!(
                "sender {i}: no answer in 10 s ({e}){}",
                echo_report(&workers, &client, (ip, port).into())
            ),
        }
    }
    handle.shutdown();
    server.join().unwrap();
    let ends: Vec<_> = workers
        .iter()
        .map(|w| w.end.lock().unwrap().clone())
        .collect();
    assert!(
        ends.iter().all(|e| e.as_deref() == Some("shut down")),
        "{ends:?}"
    );
    let received: usize = workers
        .iter()
        .map(|w| w.received.load(Ordering::SeqCst))
        .sum();
    assert_eq!(received, SENDERS);
}

/// What one worker's socket of a port shared between workers did.
#[derive(Default)]
struct EchoWorker {
    /// Its socket's descriptor (Unix), to look at what waits in it.
    #[cfg_attr(not(unix), allow(dead_code))]
    fd: AtomicUsize,
    received: AtomicUsize,
    answered: AtomicUsize,
    /// Why its loop ended, once it has.
    end: std::sync::Mutex<Option<String>>,
}

/// After a sender to a port that the workers share got no answer:
/// what each worker did and what waits in its socket, whether the answer
/// still comes, and whether another sender is answered.
fn echo_report(workers: &[EchoWorker], client: &std::net::UdpSocket, server: SocketAddr) -> String {
    let state = |label: &str| {
        let mut out = format!("\n  {label}:");
        for (i, w) in workers.iter().enumerate() {
            out.push_str(&format!(
                " worker {i}: {} received, {} answered, {}",
                w.received.load(Ordering::SeqCst),
                w.answered.load(Ordering::SeqCst),
                w.end.lock().unwrap().as_deref().unwrap_or("running"),
            ));
            // Bytes waiting in the shared socket: a datagram there that no
            // worker takes is a lost wake-up.
            #[cfg(unix)]
            {
                let mut pending: libc::c_int = -1;
                let fd = w.fd.load(Ordering::SeqCst) as libc::c_int;
                // SAFETY: FIONREAD on a descriptor of this process, into a
                // valid `int`.
                unsafe { libc::ioctl(fd, libc::FIONREAD, &mut pending) };
                out.push_str(&format!(", {pending} bytes waiting"));
            }
            out.push(';');
        }
        out
    };
    let mut report = state("at the timeout");
    let mut buf = [0u8; 64];
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    report.push_str(match client.recv_from(&mut buf) {
        Ok(_) => "\n  the answer came within 5 s more",
        Err(_) => "\n  no answer within 5 s more either",
    });
    let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    other
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    other.send_to(b"another sender", server).unwrap();
    report.push_str(match other.recv_from(&mut buf) {
        Ok(_) => "\n  another sender is answered",
        Err(_) => "\n  another sender is not answered either",
    });
    report.push_str(&state("at the end"));
    report
}

#[test]
fn a_shared_port_keeps_each_sender_on_one_socket() {
    // The socket that binds first receives through `recv_from`.
    shared_port_keeps_senders_apart([127, 0, 0, 3], 1);
}

#[test]
fn a_shared_port_keeps_each_sender_on_one_socket_with_read_from() {
    // The socket that binds first receives through `read_from`.
    shared_port_keeps_senders_apart([127, 0, 0, 4], 0);
}

/// Each worker's socket answers with the order in which it was bound, half
/// of them through `recv_from` and half through `read_from` (those whose
/// order has the parity `read_from_parity`). Every datagram of one sender
/// must reach the same socket, and the senders must not all reach one.
/// Afterwards the port is free again.
fn shared_port_keeps_senders_apart(ip: [u8; 4], read_from_parity: usize) {
    // macOS answers only on 127.0.0.1 unless told otherwise, and keeps its
    // port range elsewhere than /proc.
    if cfg!(target_os = "macos") {
        return;
    }
    const WORKERS: usize = 4;
    let addr = port_outside_ephemeral_range(ip);
    let workers: Arc<Vec<EchoWorker>> =
        Arc::new((0..WORKERS).map(|_| EchoWorker::default()).collect());
    let bound = Arc::new(AtomicUsize::new(0));
    let rt = giong::Builder::new().workers(WORKERS).build().unwrap();
    let handle = rt.handle();
    let (w, b) = (workers.clone(), bound.clone());
    let server = std::thread::spawn(move || {
        rt.run(move |_| {
            let (w, b) = (w.clone(), b.clone());
            async move {
                let socket = UdpSocket::bind(addr).unwrap();
                #[cfg(unix)]
                let fd = std::os::fd::AsRawFd::as_raw_fd(&socket) as usize;
                let index = b.fetch_add(1, Ordering::SeqCst);
                let me = &w[index];
                #[cfg(unix)]
                me.fd.store(fd, Ordering::SeqCst);
                // Every way out of the loop is recorded, so that a sender
                // that gets no answer can say what each socket did (#1047).
                let end = loop {
                    let from = if index % 2 != read_from_parity {
                        match giong::until_shutdown(socket.recv_from()).await {
                            None => break "shut down".to_string(),
                            Some(Err(e)) => break format!("recv_from failed: {e}"),
                            Some(Ok((_, from))) => from,
                        }
                    } else {
                        let read = socket.read_from(Vec::with_capacity(64));
                        match giong::until_shutdown(read).await {
                            None => break "shut down".to_string(),
                            Some((Err(e), _)) => break format!("read_from failed: {e}"),
                            Some((Ok((_, from)), _)) => from,
                        }
                    };
                    me.received.fetch_add(1, Ordering::SeqCst);
                    let reply = vec![index as u8];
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
    const SENDERS: usize = 40;
    const DATAGRAMS: usize = 5;
    let mut reached = std::collections::HashSet::new();
    for i in 0..SENDERS {
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut seen = None;
        for nth in 0..DATAGRAMS {
            client.send_to(b"which", addr).unwrap();
            let mut buf = [0u8; 8];
            let n = match client.recv_from(&mut buf) {
                Ok((n, _)) => n,
                Err(e) => panic!(
                    "sender {i}, datagram {nth}, answered by {seen:?} so far: no answer in 10 s \
                     ({e}){}",
                    echo_report(&workers, &client, addr)
                ),
            };
            assert_eq!(n, 1);
            let socket = buf[0];
            assert_eq!(
                *seen.get_or_insert(socket),
                socket,
                "sender {i} reached two sockets"
            );
        }
        reached.extend(seen);
    }
    assert!(
        reached.len() > 1,
        "{SENDERS} senders all reached one socket"
    );
    handle.shutdown();
    server.join().unwrap();
    // A socket that stopped answering before the shutdown would have gone
    // unnoticed if no sender was mapped to it afterwards.
    let ends: Vec<_> = workers
        .iter()
        .map(|w| w.end.lock().unwrap().clone())
        .collect();
    assert!(
        ends.iter().all(|e| e.as_deref() == Some("shut down")),
        "{ends:?}"
    );
    let received: usize = workers
        .iter()
        .map(|w| w.received.load(Ordering::SeqCst))
        .sum();
    assert_eq!(received, SENDERS * DATAGRAMS);
    std::net::UdpSocket::bind(addr).expect("the port is still held");
}

/// A second socket binds an address while the first waits in `read_from`:
/// every datagram is received once, by one of the two. On Windows the first
/// socket's receive is told to end at that moment. One that a datagram had
/// ended in the kernel already, its result not collected yet, must still
/// give that datagram (`early`); one that waited must leave the datagrams
/// sent afterwards to be received.
#[test]
fn a_datagram_around_a_second_sockets_bind_is_received_once() {
    use std::cell::RefCell;
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    // macOS has 127.0.0.1 only, unless more are added to the interface.
    const LAST: u8 = if cfg!(target_os = "macos") { 1 } else { 5 };
    giong::block_on(async {
        for early in [true, false] {
            let addr = port_outside_ephemeral_range([127, 0, 0, LAST]);
            let seen = Rc::new(RefCell::new(Vec::<(&str, Vec<u8>)>::new()));
            let first = UdpSocket::bind(addr).unwrap();
            let s = seen.clone();
            let mut reader = Box::pin(async move {
                loop {
                    let (res, buf) = first.read_from(Vec::with_capacity(64)).await;
                    let Ok((n, _)) = res else { break };
                    s.borrow_mut().push(("first", buf[..n].to_vec()));
                }
            });
            // Polled from here, without giving way to the event loop, so
            // that what the kernel reports is collected only when this task
            // waits further down. The first receive starts.
            let polled = poll_fn(|cx| Poll::Ready(reader.as_mut().poll(cx))).await;
            assert!(polled.is_pending());
            let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut sent: Vec<&[u8]> = Vec::new();
            if early {
                // Ends the receive in the kernel.
                client.send_to(b"early", addr).unwrap();
                sent.push(b"early");
            }
            let second = UdpSocket::bind(addr).unwrap();
            // The first socket's read learns of the second socket.
            let polled = poll_fn(|cx| Poll::Ready(reader.as_mut().poll(cx))).await;
            assert!(polled.is_pending());
            giong::spawn(reader);
            let s = seen.clone();
            giong::spawn(async move {
                while let Ok((datagram, _)) = second.recv_from().await {
                    s.borrow_mut().push(("second", datagram.to_vec()));
                }
            });
            if !early {
                // The read has moved on before anything arrives.
                sleep(Duration::from_millis(20)).await;
            }
            // Several senders, so that both sockets are likely to get one.
            let later: Vec<_> = (0..8)
                .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
                .collect();
            for sender in &later {
                sender.send_to(b"late", addr).unwrap();
                sent.push(b"late");
            }
            let start = std::time::Instant::now();
            while seen.borrow().len() < sent.len() {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "early {early}: sent {}, received {:?}",
                    sent.len(),
                    seen.borrow()
                );
                sleep(Duration::from_millis(1)).await;
            }
            // None twice.
            sleep(Duration::from_millis(50)).await;
            let seen = seen.borrow();
            assert_eq!(seen.len(), sent.len(), "early {early}: {seen:?}");
            let earlies = seen.iter().filter(|(_, d)| d == b"early").count();
            assert_eq!(earlies, usize::from(early), "early {early}: {seen:?}");
        }
    });
}

/// The same, for a `read_from` whose receive has not started when the
/// second socket binds: its task had used up the operations one poll may
/// start, so the driver starts the receive at the task's next poll. Until
/// then the second socket is bound and datagrams arrive; on Windows the
/// thread that spreads them hands the first socket its share meanwhile,
/// and the read must give those, not wait in the kernel for one more.
#[test]
fn a_read_from_that_starts_after_a_second_socket_bound_gets_its_share() {
    use std::cell::RefCell;
    use std::future::{poll_fn, Future};
    use std::pin::Pin;
    use std::task::Poll;
    const LAST: u8 = if cfg!(target_os = "macos") { 1 } else { 5 };
    const SENDERS: usize = 16;
    giong::block_on(async {
        let addr = port_outside_ephemeral_range([127, 0, 0, LAST]);
        let seen = Rc::new(RefCell::new(Vec::<(&str, u8)>::new()));
        let first = UdpSocket::bind(addr).unwrap();
        let s = seen.clone();
        let mut reader = Box::pin(async move {
            loop {
                let (res, buf) = first.read_from(Vec::with_capacity(64)).await;
                let Ok((n, _)) = res else { break };
                assert_eq!(n, 1);
                s.borrow_mut().push(("first", buf[0]));
            }
        });
        // Somewhere to send to, never read: 300 datagrams of one byte.
        let sink = Rc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let unread = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = unread.local_addr().unwrap();
        let senders: Vec<_> = (0..SENDERS)
            .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
            .collect();
        let mut sends: Vec<Pin<Box<dyn Future<Output = ()>>>> = Vec::new();
        let mut second = None;
        poll_fn(|cx| {
            // More operations than one poll may start (128).
            for _ in 0..300 {
                let sink = sink.clone();
                let mut send: Pin<Box<dyn Future<Output = ()>>> = Box::pin(async move {
                    sink.send_to(vec![1u8], to).await.0.unwrap();
                });
                if send.as_mut().poll(cx).is_pending() {
                    sends.push(send);
                }
            }
            // The read sees one socket on the address, and its receive
            // waits for the task's next poll.
            assert!(reader.as_mut().poll(cx).is_pending());
            second = Some(UdpSocket::bind(addr).unwrap());
            for (i, sender) in senders.iter().enumerate() {
                sender.send_to(&[i as u8], addr).unwrap();
            }
            // Time to hand them out before the task is polled again.
            std::thread::sleep(Duration::from_millis(300));
            Poll::Ready(())
        })
        .await;
        let second = second.unwrap();
        giong::spawn(reader);
        let s = seen.clone();
        giong::spawn(async move {
            while let Ok((datagram, _)) = second.recv_from().await {
                s.borrow_mut().push(("second", datagram[0]));
            }
        });
        for send in sends {
            send.await;
        }
        let start = std::time::Instant::now();
        while seen.borrow().len() < SENDERS {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "sent {SENDERS}, received {:?}",
                seen.borrow()
            );
            sleep(Duration::from_millis(1)).await;
        }
        // None twice.
        sleep(Duration::from_millis(50)).await;
        let seen = seen.borrow();
        let mut ids: Vec<u8> = seen.iter().map(|(_, id)| *id).collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..SENDERS as u8).collect::<Vec<_>>(), "{seen:?}");
    });
}

#[cfg(unix)]
#[test]
fn port_zero_gives_every_socket_a_port_of_its_own() {
    // With SO_REUSEPORT set before binding to port 0, Linux picks ports
    // without regard to other sockets of this user that hold them with the
    // same option, and puts the new socket in their group: of 1,000 sockets,
    // some 15 pairs shared a port, and each pair split its datagrams.
    const N: usize = 1_000;
    allow_open_files(N as u64 + 1024);
    giong::block_on(async {
        let sockets: Vec<_> = (0..N).map(|_| socket()).collect();
        let mut ports: Vec<u16> = sockets.iter().map(|(_, addr)| addr.port()).collect();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), N, "two sockets bound to port 0 share a port");

        // Nor can a socket join such a port later.
        let (_, addr) = &sockets[0];
        let err = UdpSocket::bind(addr).expect_err("joined a port-0 socket");
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    });
}

#[test]
fn an_unread_socket_does_not_pin_the_buffer_pool() {
    // Four pool buffers. A socket that nobody reads receives far more
    // datagrams than that; another socket must still get buffers, and the
    // unread datagrams must come out intact afterwards.
    giong::Builder::new()
        .recv_buffers(4, 512)
        .block_on(async {
            let (sender, sender_addr) = socket();
            let (stalled, stalled_addr) = socket();
            let (busy, busy_addr) = socket();
            assert!(timeout(Duration::from_millis(2), stalled.recv())
                .await
                .is_err());
            const COUNT: u32 = 40;
            for i in 0..COUNT {
                let mut data = payload(200, u64::from(i));
                data[..4].copy_from_slice(&i.to_be_bytes());
                sender.send_to(data, stalled_addr).await.0.unwrap();
            }
            sleep(Duration::from_millis(20)).await;

            for round in 0..50u8 {
                sender.send_to(vec![round; 100], busy_addr).await.0.unwrap();
                let (got, from) = timeout(Duration::from_secs(5), busy.recv_from())
                    .await
                    .expect("starved by a socket that is not being read")
                    .unwrap();
                assert!(
                    from == sender_addr && got.len() == 100 && got.iter().all(|&b| b == round),
                    "round {round}: {} bytes from {from} (the sender is {sender_addr}), \
                     starting {:?}",
                    got.len(),
                    String::from_utf8_lossy(&got[..got.len().min(32)]),
                );
            }

            for i in 0..COUNT {
                let (got, from) = timeout(Duration::from_secs(5), stalled.recv_from())
                    .await
                    .unwrap()
                    .unwrap();
                let mut expected = payload(200, u64::from(i));
                expected[..4].copy_from_slice(&i.to_be_bytes());
                assert_eq!(from, sender_addr);
                assert!(*got == expected[..], "datagram {i}");
            }
            sleep(Duration::from_millis(20)).await;
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.free_recv_buffers, 4, "{stats:?}");
        })
        .unwrap();
}

#[test]
fn runtime_teardown_with_datagrams_in_flight() {
    for _ in 0..20 {
        giong::block_on(async {
            let (a, _) = socket();
            let (b, b_addr) = socket();
            let (c, _) = socket();
            // Unread datagrams in the pool, a receive that never completes,
            // a one-off receive in flight, and a send that was never awaited.
            assert!(timeout(Duration::from_millis(1), b.recv()).await.is_err());
            for _ in 0..5 {
                a.send_to(vec![1u8; 300], b_addr).await.0.unwrap();
            }
            giong::spawn(async move {
                let _ = a.recv_from().await;
            });
            giong::spawn(async move {
                let _ = c.read_from(Vec::with_capacity(2048)).await;
            });
            let pending = b.send_to(vec![2u8; 100], b_addr);
            drop(pending);
            sleep(Duration::from_millis(2)).await;
        });
    }
}

/// What names one socket for good: its address and its cookie, a number the
/// kernel never gives another socket. (Descriptor numbers are reused by the
/// tests running in parallel.)
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
struct SocketId {
    addr: std::net::SocketAddrV4,
    cookie: u64,
    inode: u64,
}

#[cfg(target_os = "linux")]
fn socket_id(socket: &UdpSocket) -> SocketId {
    use std::os::fd::AsRawFd;
    const SO_COOKIE: libc::c_int = 57;
    let mut cookie = 0u64;
    let mut len = std::mem::size_of::<u64>() as libc::socklen_t;
    // SAFETY: `cookie` and `len` are valid for the kernel to write.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_COOKIE,
            (&raw mut cookie).cast(),
            &mut len,
        )
    };
    assert_eq!(rc, 0, "SO_COOKIE: {}", std::io::Error::last_os_error());
    let std::net::SocketAddr::V4(addr) = socket.local_addr().unwrap() else {
        panic!("not an IPv4 socket");
    };
    // SAFETY: `socket` keeps the descriptor open while it is borrowed here.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(socket.as_raw_fd()) };
    let file = std::fs::File::from(fd.try_clone_to_owned().unwrap());
    let inode = std::os::unix::fs::MetadataExt::ino(&file.metadata().unwrap());
    SocketId {
        addr,
        cookie,
        inode,
    }
}

/// Whether the socket `id` still exists.
///
/// Not from /proc/self/fd: listing or reading those links holds every open
/// file for a moment, and a socket another test closes in that moment keeps
/// its port until this thread is done (the rebind test then saw AddrInUse
/// for a port nothing held). The kernel is asked by address and cookie
/// instead (sock_diag), in one request. Kernels that cannot answer for UDP
/// (its sock_diag handler is a module, `udp_diag`, which the QEMU guests of
/// CI do not have) fall back to the UDP table; the kernel writes that a page
/// per read, and sockets that come and go in between (the thousand of
/// `port_zero_gives_every_socket_a_port_of_its_own`) can make a live socket
/// fall between two pages, so it counts as open when any of several reads
/// lists it.
#[cfg(target_os = "linux")]
fn is_open(id: SocketId) -> bool {
    static DIAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let diag = *DIAG.get_or_init(|| {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let probe = UdpSocket::from_std(probe);
        found_by_sock_diag(socket_id(&probe))
    });
    if diag {
        return found_by_sock_diag(id);
    }
    let inode = id.inode.to_string();
    (0..20).any(|_| {
        ["/proc/net/udp", "/proc/net/udp6"].iter().any(|table| {
            std::fs::read_to_string(table)
                .unwrap_or_default()
                .lines()
                .skip(1)
                .any(|line| line.split_whitespace().nth(9) == Some(inode.as_str()))
        })
    })
}

/// Whether sock_diag finds the UDP socket bound to `id.addr` with
/// `id.cookie`. Also false when the kernel has no sock_diag for UDP.
#[cfg(target_os = "linux")]
fn found_by_sock_diag(id: SocketId) -> bool {
    #[repr(C)]
    struct Request {
        len: u32,
        kind: u16,
        flags: u16,
        seq: u32,
        pid: u32,
        family: u8,
        protocol: u8,
        ext: u8,
        pad: u8,
        states: u32,
        sport: [u8; 2],
        dport: [u8; 2],
        src: [u8; 16],
        dst: [u8; 16],
        interface: u32,
        cookie: [u32; 2],
    }
    const NETLINK_SOCK_DIAG: libc::c_int = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    let mut src = [0u8; 16];
    src[..4].copy_from_slice(&id.addr.ip().octets());
    // A datagram from 127.0.0.1:1 to the socket's address finds it.
    let mut from = [0u8; 16];
    from[..4].copy_from_slice(&[127, 0, 0, 1]);
    let request = Request {
        len: std::mem::size_of::<Request>() as u32,
        kind: SOCK_DIAG_BY_FAMILY,
        flags: libc::NLM_F_REQUEST as u16,
        seq: 1,
        pid: 0,
        family: libc::AF_INET as u8,
        protocol: libc::IPPROTO_UDP as u8,
        ext: 0,
        pad: 0,
        states: u32::MAX,
        sport: 1u16.to_be_bytes(),
        dport: id.addr.port().to_be_bytes(),
        src: from,
        dst: src,
        interface: 0,
        cookie: [id.cookie as u32, (id.cookie >> 32) as u32],
    };
    // SAFETY: plain system calls on a socket this function owns, with
    // buffers that outlive them.
    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            NETLINK_SOCK_DIAG,
        );
        assert!(fd >= 0, "netlink: {}", std::io::Error::last_os_error());
        let fd = std::os::fd::OwnedFd::from_raw_fd(fd);
        use std::os::fd::{AsRawFd, FromRawFd};
        let sent = libc::send(
            fd.as_raw_fd(),
            (&raw const request).cast(),
            std::mem::size_of::<Request>(),
            0,
        );
        assert_eq!(sent, std::mem::size_of::<Request>() as isize);
        let mut reply = [0u32; 1024];
        let got = libc::recv(fd.as_raw_fd(), reply.as_mut_ptr().cast(), 4096, 0);
        assert!(
            got >= 20,
            "sock_diag reply: {}",
            std::io::Error::last_os_error()
        );
        // The header's type: the socket's description when it was found, an
        // error when it was not: `ENOENT` when no socket has the address,
        // `ESTALE` when another one does (a test running in parallel was
        // given the port once this socket let it go; port-0 sockets do not
        // share ports, so this one is closed).
        let kind = reply[1] as u16;
        if kind == SOCK_DIAG_BY_FAMILY {
            return true;
        }
        assert_eq!(kind, libc::NLMSG_ERROR as u16);
        let errno = -(reply[4] as i32);
        assert!(
            errno == libc::ENOENT || errno == libc::ESTALE,
            "sock_diag: {}",
            std::io::Error::from_raw_os_error(errno)
        );
        false
    }
}

// Linux only: the sockets are found through sock_diag or /proc/net/udp.
#[cfg(target_os = "linux")]
#[test]
fn dropping_a_socket_closes_it() {
    giong::block_on(async {
        // Never received on, received on with `read_from`, and with an armed
        // multishot receive: all three must give their descriptor back.
        let (idle, idle_addr) = socket();
        let (one_off, one_off_addr) = socket();
        let (multishot, multishot_addr) = socket();
        idle.send_to(&b"a"[..], one_off_addr).await.0.unwrap();
        idle.send_to(&b"b"[..], multishot_addr).await.0.unwrap();
        let (res, _) = one_off.read_from(Vec::with_capacity(16)).await;
        assert_eq!(res.unwrap(), (1, idle_addr));
        assert_eq!(&multishot.recv_from().await.unwrap().0[..], b"b");

        let ids = [&idle, &one_off, &multishot].map(socket_id);
        assert!(ids.iter().all(|&id| is_open(id)));
        drop((idle, one_off, multishot));
        sleep(Duration::from_millis(20)).await;
        for id in ids {
            assert!(!is_open(id), "{id:?} is still open");
        }
    });
}

#[test]
fn a_cancelled_read_from_leaves_the_socket_usable() {
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        for _ in 0..50 {
            let read = b.read_from(Vec::with_capacity(512));
            assert!(timeout(Duration::from_micros(300), read).await.is_err());
        }
        sleep(Duration::from_millis(20)).await;
        assert_eq!(
            giong::observe::worker_stats().tracked_ops,
            0,
            "cancelled reads were not cleaned up"
        );

        a.send_to(&b"still here"[..], b_addr).await.0.unwrap();
        let read = b.read_from(Vec::with_capacity(512));
        let (res, buf) = timeout(Duration::from_secs(30), read).await.unwrap();
        assert_eq!(res.unwrap().0, 10);
        assert_eq!(buf, b"still here");
    });
}

/// A `read_from` given up on leaves a cancellation queued for the kernel. A
/// datagram sent right after it, and answered at once, must reach the next
/// `read_from`, not the receive being cancelled: a send made within the call
/// must not overtake the cancellation (seen with Linux 6.0's io_uring, which
/// runs completions before the next submission).
#[test]
fn a_reply_to_a_send_after_a_cancelled_read_from_is_not_lost() {
    reply_after_cancelled_read_from(false);
}

/// The same with another task running, so that the send waits for the end
/// of the turn and goes out with `sendmmsg(2)`.
#[test]
fn a_reply_to_a_batched_send_after_a_cancelled_read_from_is_not_lost() {
    reply_after_cancelled_read_from(true);
}

fn reply_after_cancelled_read_from(busy: bool) {
    let echo = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let echo_addr = echo.local_addr().unwrap();
    // Echoes until it gets an empty datagram.
    let peer = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        loop {
            let (n, from) = echo.recv_from(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            echo.send_to(&buf[..n], from).unwrap();
        }
    });
    giong::block_on(async {
        let running = Rc::new(std::cell::Cell::new(true));
        if busy {
            let running = running.clone();
            giong::spawn(async move {
                while running.get() {
                    giong::yield_now().await;
                }
            });
        }
        let (a, _) = socket();
        for i in 0..200u32 {
            let read = a.read_from(Vec::with_capacity(64));
            assert!(timeout(Duration::from_micros(200), read).await.is_err());
            a.send_to(i.to_be_bytes().to_vec(), echo_addr)
                .await
                .0
                .unwrap();
            let read = a.read_from(Vec::with_capacity(64));
            let (res, buf) = timeout(Duration::from_secs(5), read)
                .await
                .unwrap_or_else(|_| panic!("the reply to datagram {i} was lost"));
            assert_eq!(res.unwrap().0, 4);
            assert_eq!(buf, i.to_be_bytes());
        }
        running.set(false);
        a.send_to(Vec::new(), echo_addr).await.0.unwrap();
    });
    peer.join().unwrap();
}

#[cfg(unix)]
#[test]
fn a_new_socket_with_a_closed_sockets_number_is_left_alone() {
    // A receive that the runtime has queued but not yet handed to the kernel
    // names its socket by number. Once the socket is closed, a new socket can
    // get that number at once; the queued receive must not take its data.
    use std::future::Future;
    use std::os::fd::AsRawFd;
    use std::task::Poll;
    giong::block_on(async {
        let (old, _) = socket();
        let mut recv = Box::pin(old.recv());
        std::future::poll_fn(|cx| {
            assert!(recv.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(recv);
        let number = old.as_raw_fd();
        drop(old);

        // Opened before the runtime turns again, so it gets the lowest free
        // number: usually the old socket's, unless a test running alongside
        // took it first.
        let new = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"mine", new.local_addr().unwrap()).unwrap();
        sleep(Duration::from_millis(20)).await;

        new.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 16];
        let n = new.recv(&mut buf).unwrap_or_else(|e| {
            let reused = new.as_raw_fd() == number;
            panic!("the datagram is gone ({e}); descriptor number reused: {reused}")
        });
        assert_eq!(&buf[..n], b"mine");
    });
}

#[test]
fn one_buffer_echoes_many_datagrams_between_tasks() {
    const N: u32 = 2_000;
    giong::block_on(async {
        let (server, server_addr) = socket();
        let echo = giong::spawn(async move {
            // The buffer goes into each operation by value and comes back.
            let mut buf = Vec::with_capacity(64);
            for _ in 0..N {
                let (res, b) = server.read_from(buf).await;
                let (_, peer) = res.unwrap();
                let (res, b) = server.send_to(b, peer).await;
                res.unwrap();
                buf = b;
            }
        });
        let (client, _) = socket();
        client.connect(server_addr).unwrap();
        for i in 0..N {
            client.send(i.to_le_bytes().to_vec()).await.0.unwrap();
            let read = client.read(Vec::with_capacity(64));
            let (res, buf) = timeout(Duration::from_secs(30), read)
                .await
                .expect("datagram lost on loopback");
            assert_eq!(res.unwrap(), 4);
            assert_eq!(buf, i.to_le_bytes());
        }
        echo.await.unwrap();
    });
}

/// Another process's UDP socket on a port, whatever options it set, keeps
/// giong's sockets off that port: with `SO_REUSEPORT` the kernel would share
/// its datagrams with them, and with `SO_REUSEADDR` on both sides (which
/// giong no longer sets) any user could.
#[cfg(unix)]
#[test]
fn a_port_held_by_another_process_is_refused() {
    giong::block_on(async {
        for (reuse_addr, reuse_port) in [(false, true), (true, false), (true, true), (false, false)]
        {
            let other =
                socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
            other.set_reuse_address(reuse_addr).unwrap();
            other.set_reuse_port(reuse_port).unwrap();
            other
                .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
                .unwrap();
            let addr = other.local_addr().unwrap().as_socket().unwrap();
            let err = UdpSocket::bind(addr).expect_err("joined another process's socket");
            assert_eq!(
                err.kind(),
                ErrorKind::AddrInUse,
                "{reuse_addr} {reuse_port}: {err}"
            );
        }
    });
}

/// A UDP port on `ip` (a loopback address) that is free now and that the
/// kernel never hands out for port 0, so the other tests of this binary,
/// which bind port 0 in parallel, cannot take it while a test has let go of
/// it. Picked at random
/// below the ephemeral range rather than always the highest such port, which
/// is the obvious pick for anything else on the machine doing the same.
fn port_outside_ephemeral_range(ip: [u8; 4]) -> std::net::SocketAddr {
    use std::hash::{BuildHasher, Hasher};
    #[cfg(target_os = "linux")]
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap();
    #[cfg(target_os = "macos")]
    let range = {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "net.inet.ip.portrange.first"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    // Windows hands out ports from 49152 on unless told otherwise.
    #[cfg(windows)]
    let range = String::from("49152");
    let low: u16 = range.split_whitespace().next().unwrap().parse().unwrap();
    assert!(
        low > 2048,
        "ephemeral range starts at {low}: no room below it"
    );
    let mut seed = std::collections::hash_map::RandomState::new().build_hasher();
    seed.write_u32(std::process::id());
    let start = seed.finish();
    let span = u64::from(low - 1024);
    (0..span)
        .map(|i| 1024 + ((start + i) % span) as u16)
        .map(|port| std::net::SocketAddr::from((ip, port)))
        .find(|addr| std::net::UdpSocket::bind(addr).is_ok())
        .expect("no free UDP port below the ephemeral range")
}

/// The process that owns socket `inode`, when /proc lets this process see
/// it (processes of other users hide their descriptors). Only for a report
/// after a failure: reading /proc/*/fd holds sockets that close meanwhile
/// (see `is_open`).
fn socket_owner(inode: &str) -> Option<String> {
    let target = format!("socket:[{inode}]");
    for proc in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = proc.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc.path().join("fd")) else {
            continue;
        };
        let owns = fds
            .flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|link| link.to_string_lossy() == target);
        if owns {
            let cmdline = std::fs::read(proc.path().join("cmdline")).unwrap_or_default();
            let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
            let me = if pid == std::process::id().to_string() {
                " (this process)"
            } else {
                ""
            };
            return Some(format!("pid {pid}{me}: {}", cmdline.trim()));
        }
    }
    None
}

/// Every UDP socket on `port` in the system, by inode: local and remote
/// address, uid, and the owning process when it can be seen.
fn udp_holders(port: u16) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for table in ["/proc/net/udp", "/proc/net/udp6"] {
        let text = std::fs::read_to_string(table).unwrap_or_default();
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            let Some(local) = f.get(1) else { continue };
            let hex_port = local.rsplit(':').next().unwrap_or("");
            if u16::from_str_radix(hex_port, 16).ok() != Some(port) {
                continue;
            }
            let inode = f.get(9).copied().unwrap_or("?");
            let holder = format!(
                "{table}: local {local} remote {} uid {}, {}",
                f.get(2).copied().unwrap_or("?"),
                f.get(7).copied().unwrap_or("?"),
                socket_owner(inode).unwrap_or_else(|| "owner gone or not visible".into())
            );
            out.push((inode.to_string(), holder));
        }
    }
    out
}

/// Which plain binds of `addr` the kernel refuses now: none of the options,
/// `SO_REUSEADDR` only (giong's probe after a release) and `SO_REUSEPORT`
/// only (giong's own sockets).
#[cfg(unix)]
fn refused_binds(addr: std::net::SocketAddr) -> String {
    let try_bind = |reuse_addr: bool, reuse_port: bool| {
        let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
        sock.set_reuse_address(reuse_addr).unwrap();
        sock.set_reuse_port(reuse_port).unwrap();
        match sock.bind(&addr.into()) {
            Ok(()) => "free",
            Err(_) => "refused",
        }
    };
    format!(
        "no options {}, SO_REUSEADDR {}, SO_REUSEPORT {}",
        try_bind(false, false),
        try_bind(true, false),
        try_bind(false, true)
    )
}

/// What a failed bind of `addr` ran into. A socket of another process that
/// lives only for a moment is gone before a single look, so this looks for
/// half a second and reports every socket seen on the port, when it was
/// first seen, and which binds the port refused at each change.
#[cfg(unix)]
fn bind_failure_report(addr: std::net::SocketAddr) -> String {
    let start = std::time::Instant::now();
    let mut seen: Vec<String> = Vec::new();
    let mut seen_inodes: Vec<String> = Vec::new();
    // Which binds the port refuses right after the failure; later it
    // changes hands.
    let mut report = format!("\n  binds now: {}", refused_binds(addr));
    while start.elapsed() < Duration::from_millis(500) {
        let at = start.elapsed();
        for (inode, holder) in udp_holders(addr.port()) {
            if seen_inodes.contains(&inode) {
                continue;
            }
            seen_inodes.push(inode);
            // The same kind of socket again (another process binding the
            // port over and over) is counted, not listed again.
            if !seen.contains(&holder) && seen.len() < 10 {
                report.push_str(&format!("\n  +{at:?} socket {holder}"));
                seen.push(holder);
            }
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    if seen.is_empty() {
        report.push_str("\n  no socket on the port was seen in 500 ms");
    } else {
        report.push_str(&format!(
            "\n  {} sockets on the port in 500 ms",
            seen_inodes.len()
        ));
    }
    report
}

/// Workers of one process share a port; a dropped socket's port can be
/// bound again at once.
#[cfg(unix)]
#[test]
fn sockets_of_this_process_share_a_port_and_rebind_at_once() {
    giong::block_on(async {
        // Not a port from port 0: between the drops and the binds below,
        // another test's socket could be given the same port (seen in CI).
        let addr = port_outside_ephemeral_range([127, 0, 0, 1]);
        let first = UdpSocket::bind(addr).unwrap();
        let second = UdpSocket::bind(addr).unwrap();
        drop(first);
        drop(second);
        for round in 0..20 {
            let again = UdpSocket::bind(addr).unwrap_or_else(|e| {
                panic!(
                    "round {round}: binding {addr} again failed: {e}; on the port since:{}",
                    bind_failure_report(addr)
                )
            });
            let (sender, _) = socket();
            sender.send_to(vec![7; 10], addr).await.0.unwrap();
            let got = timeout(Duration::from_secs(5), again.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&*got, &[7; 10]);
        }
    });
}

#[test]
fn bind_and_connect_refuse_a_host_name() {
    giong::block_on(async {
        let err = UdpSocket::bind("localhost:5353").expect_err("bound a host name");
        assert_eq!(
            giong::error::code(&err),
            Some(giong::error::Code::InvalidAddress),
            "{err}"
        );
        let (s, _) = socket();
        let err = s
            .connect("localhost:53")
            .expect_err("connected to a host name");
        assert_eq!(
            giong::error::code(&err),
            Some(giong::error::Code::InvalidAddress),
            "{err}"
        );
        s.connect("127.0.0.1:53").unwrap();
    });
}

#[test]
fn datagrams_sent_in_one_turn_each_get_their_own_result() {
    // Tasks that send in the same turn of the loop go to the kernel in one
    // batch; each still gets its own answer: the oversized datagram fails
    // alone, the others arrive.
    giong::block_on(async {
        let a = Rc::new(socket().0);
        let (b, b_addr) = socket();
        let senders: Vec<_> = (0..8u32)
            .map(|i| {
                let a = a.clone();
                giong::spawn(async move {
                    let buf = if i == 3 {
                        vec![0u8; 70_000]
                    } else {
                        i.to_be_bytes().to_vec()
                    };
                    let len = buf.len();
                    (i, len, a.send_to(buf, b_addr).await.0)
                })
            })
            .collect();
        for s in senders {
            let (i, len, res) = s.await.unwrap();
            if i == 3 {
                let e = res.expect_err("a 70 000-byte datagram cannot be sent");
                assert_eq!(e.raw_os_error(), Some(common::errno::EMSGSIZE));
            } else {
                assert_eq!(res.unwrap(), len);
            }
        }
        let mut seen = Vec::new();
        for _ in 0..7 {
            let got = timeout(Duration::from_secs(5), b.recv())
                .await
                .unwrap()
                .unwrap();
            seen.push(u32::from_be_bytes(got[..].try_into().unwrap()));
        }
        seen.sort_unstable();
        assert_eq!(seen, [0, 1, 2, 4, 5, 6, 7]);
    });
}

#[test]
fn a_send_dropped_before_the_end_of_the_turn_is_not_sent() {
    // The datagram waits in the worker's queue while another task is
    // runnable; dropping the send takes it out of the queue. macOS has no
    // call that sends several datagrams, so there the send does not wait,
    // and its datagram has gone.
    let waits = !cfg!(target_os = "macos");
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        let busy = giong::spawn(async {
            for _ in 0..4 {
                giong::yield_now().await;
            }
        });
        {
            let mut send = std::pin::pin!(a.send_to(b"dropped".to_vec(), b_addr));
            let polled = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(send.as_mut(), cx).is_pending())
            })
            .await;
            assert_eq!(polled, waits, "with another task runnable the send waits");
        }
        if !waits {
            let got = timeout(Duration::from_secs(5), b.recv()).await;
            assert_eq!(&got.unwrap().unwrap()[..], b"dropped");
        }
        busy.await.unwrap();
        a.send_to(b"kept".to_vec(), b_addr).await.0.unwrap();
        let got = timeout(Duration::from_secs(5), b.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got[..], b"kept");
    });
}

/// The waker of a queued datagram may be the last to own the task that sends
/// another one. Where it goes, that one leaves the queue too, which must not
/// point to its buffer any more. (On macOS a send does not wait in a queue.)
#[test]
#[cfg(not(target_os = "macos"))]
fn a_queued_send_may_take_another_one_out_of_the_queue_with_it() {
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Wake, Waker};

    type Send = Pin<Box<dyn Future<Output = ()>>>;
    thread_local! {
        /// What an `Owner` owns, since a waker has to be `Send`.
        static OWNED: RefCell<Option<Send>> = const { RefCell::new(None) };
    }
    struct Owner;
    impl Wake for Owner {
        fn wake(self: Arc<Self>) {}
    }
    impl Drop for Owner {
        fn drop(&mut self) {
            drop(OWNED.take());
        }
    }
    fn waits(send: &mut Send, waker: &Waker) -> bool {
        let polled = send.as_mut().poll(&mut Context::from_waker(waker));
        polled.is_pending()
    }
    fn owner_of(mut send: Send) -> Waker {
        assert!(waits(&mut send, Waker::noop()));
        OWNED.set(Some(send));
        Waker::from(Arc::new(Owner))
    }
    giong::block_on(async {
        let a = Rc::new(socket().0);
        let (b, b_addr) = socket();
        let send = |text: &'static str| -> Send {
            let a = a.clone();
            Box::pin(async move {
                a.send_to(text.as_bytes().to_vec(), b_addr).await.0.unwrap();
            })
        };
        let busy = giong::spawn(async {
            for _ in 0..4 {
                giong::yield_now().await;
            }
        });
        // Another waker takes the place of the owner.
        let mut kept = send("kept");
        let owner = owner_of(send("owned"));
        assert!(waits(&mut kept, &owner));
        drop(owner);
        assert!(waits(&mut kept, Waker::noop()));
        assert!(OWNED.with_borrow(Option::is_none), "the waker is kept");
        // The owner goes with the datagram that it was kept for.
        let mut given_up = send("given up");
        let owner = owner_of(send("owned"));
        assert!(waits(&mut given_up, &owner));
        drop(owner);
        drop(given_up);
        assert!(OWNED.with_borrow(Option::is_none), "the waker is kept");

        busy.await.unwrap();
        kept.await;
        send("last").await;
        for expected in ["kept", "last"] {
            let got = timeout(Duration::from_secs(5), b.recv()).await;
            assert_eq!(&got.unwrap().unwrap()[..], expected.as_bytes());
        }
    });
}

#[test]
fn one_task_sends_in_order_while_others_run() {
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        let stop = Rc::new(std::cell::Cell::new(false));
        let spin = {
            let stop = stop.clone();
            giong::spawn(async move {
                while !stop.get() {
                    giong::yield_now().await;
                }
            })
        };
        for i in 0..200u32 {
            a.send_to(i.to_be_bytes().to_vec(), b_addr).await.0.unwrap();
        }
        stop.set(true);
        spin.await.unwrap();
        for i in 0..200u32 {
            let got = timeout(Duration::from_secs(5), b.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(u32::from_be_bytes(got[..].try_into().unwrap()), i);
        }
    });
}

#[test]
fn a_busy_socket_that_goes_quiet_still_wakes_its_receiver() {
    // On epoll a socket that has received many datagrams leaves the epoll
    // set; it must come back when a task waits on it again.
    giong::block_on(async {
        let (a, _) = socket();
        let (b, b_addr) = socket();
        for round in 0..3u32 {
            for i in 0..300u32 {
                a.send_to((round * 1000 + i).to_be_bytes().to_vec(), b_addr)
                    .await
                    .0
                    .unwrap();
                if i % 50 == 49 {
                    // Leave room in the socket's receive buffer.
                    for _ in 0..50 {
                        timeout(Duration::from_secs(5), b.recv())
                            .await
                            .unwrap()
                            .unwrap();
                    }
                }
            }
            // Quiet, then one more datagram from another task while the
            // receiver is already waiting.
            let late = giong::spawn({
                async move {
                    sleep(Duration::from_millis(30)).await;
                    let (c, _) = socket();
                    c.send_to(b"late".to_vec(), b_addr).await.0.unwrap();
                }
            });
            let got = timeout(Duration::from_secs(5), b.recv())
                .await
                .expect("a quiet socket did not wake its receiver")
                .unwrap();
            assert_eq!(&got[..], b"late");
            late.await.unwrap();
        }
    });
}

/// A waker that does nothing, whose copies can be counted.
struct Quiet;

impl std::task::Wake for Quiet {
    fn wake(self: Arc<Self>) {}
}

/// Waits (up to 5 s) for the copies of `wakers` held elsewhere to go, and
/// returns how many are left.
async fn copies_left(wakers: &[Arc<Quiet>]) -> usize {
    let held = || -> usize { wakers.iter().map(|w| Arc::strong_count(w) - 1).sum() };
    let start = std::time::Instant::now();
    // A receive under way in the kernel is cancelled there first.
    while held() != 0 && start.elapsed() < Duration::from_secs(5) {
        sleep(Duration::from_millis(1)).await;
    }
    held()
}

#[test]
fn a_receive_given_up_leaves_no_waker_with_the_socket() {
    // A socket that stays silent, and a hundred tasks that each wait on it
    // for a while (an upstream that is down, a request each): what waited
    // must be gone when the wait is, not kept until a datagram comes. The
    // readiness drivers kept every one, each with its task's memory, and
    // compared each newcomer with all of them.
    use std::future::Future;
    use std::task::{Context, Waker};
    giong::block_on(async {
        for pooled in [false, true] {
            let (sock, _) = socket();
            let wakers: Vec<Arc<Quiet>> = (0..100).map(|_| Arc::new(Quiet)).collect();
            for w in &wakers {
                let waker = Waker::from(w.clone());
                let mut cx = Context::from_waker(&waker);
                if pooled {
                    let mut receive = std::pin::pin!(sock.recv_from());
                    assert!(receive.as_mut().poll(&mut cx).is_pending());
                } else {
                    let mut receive = std::pin::pin!(sock.read_from(Vec::with_capacity(64)));
                    assert!(receive.as_mut().poll(&mut cx).is_pending());
                }
            }
            assert_eq!(
                copies_left(&wakers).await,
                0,
                "wakers of receives that were given up (recv_from: {pooled})"
            );
        }
    });
}

#[test]
fn receives_that_come_and_go_on_a_crowded_socket_touch_only_their_own_place() {
    // Sixty-four `read_from` wait on one socket, each polled with a waker
    // of its own. In a scattered order they are dropped, polled again, and
    // replaced by new ones (requests under timeouts of every length, to an
    // upstream that is slow). Each has a place among those the socket
    // wakes: one that goes must take its own out and no other's, and one
    // that is polled again must find its own, also after a datagram has
    // woken them all and only some have come back. Then a datagram comes
    // for each one that still waits, and every one of them is woken for it.
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    struct Counted(AtomicUsize);
    impl std::task::Wake for Counted {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    type Receive<'a> =
        Pin<Box<dyn Future<Output = (std::io::Result<(usize, SocketAddr)>, Vec<u8>)> + 'a>>;

    const RECEIVES: usize = 64;
    /// The datagram that comes in the middle.
    const EARLY: u8 = 255;
    giong::block_on(async {
        let (sock, addr) = socket();
        let (sender, _) = socket();
        let tasks: Vec<Arc<Counted>> = (0..RECEIVES)
            .map(|_| Arc::new(Counted(AtomicUsize::new(0))))
            .collect();
        let wakers: Vec<Waker> = tasks.iter().map(|t| Waker::from(t.clone())).collect();
        // Copies of a task's waker held by others than this test, and the
        // task's wake-ups.
        let held = |i: usize| Arc::strong_count(&tasks[i]) - 2;
        let wakes = |i: usize| tasks[i].0.load(Ordering::Relaxed);
        // Polls a receive; the datagram's first byte if it got one.
        let poll = |i: usize, receive: &mut Receive<'_>| -> Option<u8> {
            let mut cx = Context::from_waker(&wakers[i]);
            match receive.as_mut().poll(&mut cx) {
                Poll::Ready((res, buf)) => {
                    assert_eq!(res.unwrap().0, 1);
                    Some(buf[0])
                }
                Poll::Pending => None,
            }
        };
        let mut waiting: Vec<Option<Receive<'_>>> = (0..RECEIVES).map(|_| None).collect();
        // Polled since the datagram in the middle came.
        let mut polled = [true; RECEIVES];
        let mut early = Vec::new();
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for round in 0..4_000 {
            // A task that has done much at once is told to let the others
            // run before its next operation waits: this one never has.
            if round % 32 == 0 {
                giong::yield_now().await;
            }
            if round == 2_000 {
                for (i, receive) in waiting.iter().enumerate() {
                    let copies = usize::from(receive.is_some());
                    assert_eq!(held(i), copies, "receive {i} before any datagram");
                    assert_eq!(wakes(i), 0, "nothing was sent");
                }
                let (res, _) = sender.send_to(vec![EARLY], addr).await;
                res.unwrap();
                let start = std::time::Instant::now();
                while (0..RECEIVES).all(|i| wakes(i) == 0) {
                    assert!(start.elapsed() < Duration::from_secs(5), "nobody was woken");
                    sleep(Duration::from_millis(1)).await;
                }
                polled = [false; RECEIVES];
            }
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let (step, i) = ((seed >> 61) as u32, (seed >> 32) as usize % RECEIVES);
            let got = match (&mut waiting[i], step) {
                (slot @ Some(_), 0..=2) => {
                    *slot = None;
                    continue;
                }
                (Some(receive), _) => poll(i, receive),
                (slot @ None, _) => {
                    let receive = slot.insert(Box::pin(sock.read_from(Vec::with_capacity(64))));
                    poll(i, receive)
                }
            };
            polled[i] = true;
            if let Some(byte) = got {
                early.push(byte);
                waiting[i] = None;
            }
            // Whatever the others did, each one that waits (again) is
            // there once.
            for (i, receive) in waiting.iter().enumerate() {
                if receive.is_some() && polled[i] {
                    assert_eq!(held(i), 1, "receive {i} in round {round}");
                }
            }
        }
        // A receive under way in the kernel is cancelled there first.
        let start = std::time::Instant::now();
        while (0..RECEIVES).any(|i| waiting[i].is_none() && held(i) != 0)
            && start.elapsed() < Duration::from_secs(5)
        {
            sleep(Duration::from_millis(1)).await;
        }
        for (i, receive) in waiting.iter().enumerate() {
            match receive {
                Some(_) if polled[i] => assert_eq!(held(i), 1, "receive {i} waits again"),
                // Woken by the datagram, or still waiting for one.
                Some(_) => assert!(held(i) <= 1, "receive {i} holds {} wakers", held(i)),
                None => assert_eq!(held(i), 0, "receive {i} was dropped"),
            }
        }
        // The one the datagram went to takes it now, if it has not; a
        // receive dropped with it has lost it.
        for (i, slot) in waiting.iter_mut().enumerate() {
            let Some(receive) = slot else {
                continue;
            };
            if let Some(byte) = poll(i, receive) {
                early.push(byte);
                *slot = None;
            }
        }
        assert!(early.len() <= 1 && early.iter().all(|b| *b == EARLY));
        let left: Vec<usize> = (0..RECEIVES).filter(|&i| waiting[i].is_some()).collect();
        assert!(left.len() > RECEIVES / 4, "{} receives left", left.len());
        assert!(left.iter().all(|&i| held(i) == 1));

        giong::yield_now().await;
        let before: Vec<usize> = (0..RECEIVES).map(wakes).collect();
        for n in 0..left.len() {
            let (res, _) = sender.send_to(vec![n as u8], addr).await;
            res.unwrap();
        }
        // Each receive is polled when it was woken, and only then. One that
        // finds nothing (a receive may be told so once more than is true)
        // goes on waiting, in its place, and is woken again.
        let mut seen = before;
        let mut got = Vec::new();
        let start = std::time::Instant::now();
        while got.len() < left.len() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{} of {} receives got a datagram",
                got.len(),
                left.len()
            );
            for &i in &left {
                let Some(receive) = waiting[i].as_mut() else {
                    continue;
                };
                if wakes(i) == seen[i] {
                    continue;
                }
                seen[i] = wakes(i);
                if let Some(byte) = poll(i, receive) {
                    got.push(byte);
                    waiting[i] = None;
                }
            }
            sleep(Duration::from_millis(1)).await;
        }
        got.sort_unstable();
        assert_eq!(got, (0..left.len() as u8).collect::<Vec<_>>());
        drop(waiting);
        assert!((0..RECEIVES).all(|i| held(i) == 0));
    });
}

#[test]
fn a_receive_given_up_leaves_the_tasks_other_receive_waiting() {
    // One task with two receives on a socket (two answers awaited, each
    // under its own timeout) gives one up. The drivers keep a task once
    // among those the socket wakes: the receive that goes must not take
    // the place the other one still needs. Under io_uring it did, and the
    // datagram that came afterwards woke nobody.
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    giong::block_on(async {
        for pooled in [false, true] {
            let (sock, addr) = socket();
            let sock = Rc::new(sock);
            let receiver = sock.clone();
            let task = giong::spawn(async move {
                let receive = || async {
                    if pooled {
                        receiver.recv_from().await.map(|(d, _)| d.to_vec())
                    } else {
                        let (res, buf) = receiver.read_from(Vec::with_capacity(64)).await;
                        res.map(|_| buf)
                    }
                };
                let mut kept = std::pin::pin!(receive());
                let mut given_up = Some(Box::pin(receive()));
                let mut polls = 0;
                poll_fn(|cx| {
                    polls += 1;
                    // The one that stays is polled first each time; the
                    // other is polled once and dropped the second time.
                    if let Poll::Ready(got) = kept.as_mut().poll(cx) {
                        return Poll::Ready(got);
                    }
                    if let Some(mut other) = given_up.take() {
                        if polls == 1 {
                            assert!(other.as_mut().poll(cx).is_pending());
                            given_up = Some(other);
                            cx.waker().wake_by_ref();
                        }
                    }
                    Poll::Pending
                })
                .await
            });
            sleep(Duration::from_millis(50)).await;
            let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            client.send_to(b"answer", addr).unwrap();
            // The task is not polled from here: only its own wake-up ends it.
            let got = timeout(Duration::from_secs(5), task)
                .await
                .unwrap_or_else(|_| panic!("the receive was not woken (recv_from: {pooled})"));
            assert_eq!(got.unwrap().unwrap(), b"answer");
        }
    });
}

#[test]
fn a_datagram_wakes_the_receive_that_has_waited_longest_and_no_other() {
    // Twenty tasks wait on one socket. A datagram is for the one that came
    // first, and is nobody else's business: the readiness drivers woke all
    // twenty for each one. The receive behind the one that is served looks
    // once more (something else may have come with it), and waits on.
    use std::cell::{Cell, RefCell};
    use std::future::{poll_fn, Future};
    const TASKS: usize = 20;
    giong::block_on(async {
        let (sock, addr) = socket();
        let sock = Rc::new(sock);
        let polls = Rc::new(Cell::new(0usize));
        let served = Rc::new(RefCell::new(Vec::new()));
        let tasks: Vec<_> = (0..TASKS)
            .map(|task| {
                let (sock, polls, served) = (sock.clone(), polls.clone(), served.clone());
                giong::spawn(async move {
                    let mut receive = std::pin::pin!(sock.recv_from());
                    let (datagram, _) = poll_fn(|cx| {
                        polls.set(polls.get() + 1);
                        receive.as_mut().poll(cx)
                    })
                    .await
                    .unwrap();
                    served.borrow_mut().push((task, datagram.to_vec()));
                })
            })
            .collect();
        // All of them wait, in the order they were spawned.
        sleep(Duration::from_millis(50)).await;
        assert_eq!(polls.get(), TASKS);
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client.send_to(&[0], addr).unwrap();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(*served.borrow(), [(0, vec![0])]);
        assert!(
            polls.get() <= TASKS + 2,
            "one datagram: {} polls by {TASKS} waiting receives",
            polls.get() - TASKS
        );
        // The rest at once: each to the next in line.
        for i in 1..TASKS {
            client.send_to(&[i as u8], addr).unwrap();
        }
        for task in tasks {
            timeout(Duration::from_secs(5), task)
                .await
                .expect("a receive was not woken for its datagram")
                .unwrap();
        }
        let expected: Vec<_> = (0..TASKS).map(|i| (i, vec![i as u8])).collect();
        assert_eq!(*served.borrow(), expected);
        assert!(
            polls.get() <= 3 * TASKS,
            "{} polls by {TASKS} receives for a datagram each",
            polls.get()
        );
    });
}

#[test]
fn a_receive_dropped_after_its_wake_up_leaves_the_datagram_to_the_next() {
    // The first in line is woken for a datagram and drops its receive
    // without looking (the other arm of a `select` won): the datagram is
    // then the next one's, which has to be woken for it.
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    giong::block_on(async {
        let (sock, addr) = socket();
        let sock = Rc::new(sock);
        let first = {
            let sock = sock.clone();
            giong::spawn(async move {
                let mut receive = Some(Box::pin(sock.recv_from()));
                let mut polls = 0;
                poll_fn(|cx| {
                    polls += 1;
                    if polls == 1 {
                        let waits = receive.as_mut().unwrap().as_mut().poll(cx).is_pending();
                        assert!(waits);
                        return Poll::Pending;
                    }
                    // Woken: by the datagram, as nothing else has its waker.
                    receive = None;
                    Poll::Ready(())
                })
                .await;
            })
        };
        sleep(Duration::from_millis(20)).await;
        let second = {
            let sock = sock.clone();
            giong::spawn(async move { sock.recv_from().await.map(|(d, _)| d.to_vec()) })
        };
        sleep(Duration::from_millis(20)).await;
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client.send_to(b"for whoever looks", addr).unwrap();
        timeout(Duration::from_secs(5), first)
            .await
            .expect("the first receive was not woken")
            .unwrap();
        let got = timeout(Duration::from_secs(5), second)
            .await
            .expect("the datagram the first one left woke nobody");
        assert_eq!(got.unwrap().unwrap(), b"for whoever looks");
    });
}

#[test]
fn a_receive_kept_and_not_polled_holds_up_nobody_behind_it() {
    // Two tasks each keep a receive they polled once while they do
    // something else (the other arm of a `select` whose body awaits, a
    // sleep): woken for a datagram, they do not look. A third task waits
    // behind them, and the datagram has to reach it. The two get theirs
    // when they poll again, each from the back of the line.
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    giong::block_on(async {
        let (sock, addr) = socket();
        let sock = Rc::new(sock);
        let mut kept = Vec::new();
        let mut go_on = Vec::new();
        for _ in 0..2 {
            let sock = sock.clone();
            let (tx, rx) = giong::sync::oneshot::channel::<()>();
            go_on.push(tx);
            kept.push(giong::spawn(async move {
                let mut receive = std::pin::pin!(sock.recv_from());
                let waits = poll_fn(|cx| Poll::Ready(receive.as_mut().poll(cx).is_pending())).await;
                assert!(waits);
                // Busy with something else: the receive is alive, not polled.
                rx.await.unwrap();
                receive.await.map(|(d, _)| d.to_vec())
            }));
            sleep(Duration::from_millis(20)).await;
        }
        let third = {
            let sock = sock.clone();
            giong::spawn(async move { sock.recv_from().await.map(|(d, _)| d.to_vec()) })
        };
        sleep(Duration::from_millis(20)).await;
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client.send_to(&[1], addr).unwrap();
        let got = timeout(Duration::from_secs(5), third).await.expect(
            "the datagram waited: the third task's receive was not woken while two tasks kept \
             theirs without polling them",
        );
        assert_eq!(got.unwrap().unwrap(), [1]);
        // They poll again, find nothing and wait; then a datagram each.
        for tx in go_on {
            tx.send(()).unwrap();
        }
        sleep(Duration::from_millis(20)).await;
        client.send_to(&[2], addr).unwrap();
        client.send_to(&[3], addr).unwrap();
        let mut got = Vec::new();
        for receive in kept {
            let datagram = timeout(Duration::from_secs(5), receive)
                .await
                .expect("a receive that was kept was not woken once it waited again");
            got.push(datagram.unwrap().unwrap());
        }
        got.sort();
        assert_eq!(got, [[2], [3]]);
    });
}

#[test]
fn a_kept_receive_with_a_waker_of_its_own_holds_up_nobody_on_a_worker_that_spins() {
    // The receive in front is polled by hand with a waker that is not its
    // task's (a combinator's own) and then kept: its wake-up runs no task,
    // so nothing but the wake-up itself tells the worker that there is one
    // to pass on. A worker that spins before it sleeps finds the datagram
    // while it spins, with nothing to run, and must not go to sleep on it:
    // it would sleep until something else woke it.
    use std::future::{poll_fn, Future};
    use std::task::{Context, Poll, Wake, Waker};
    struct Counted(AtomicUsize);
    impl Wake for Counted {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    giong::Builder::new()
        .spin_before_park(Duration::from_secs(1))
        .block_on(async {
            let (sock, addr) = socket();
            let sock = Rc::new(sock);
            let woken = Arc::new(Counted(AtomicUsize::new(0)));
            let (go_on, rx) = giong::sync::oneshot::channel::<()>();
            let kept = {
                let (sock, woken) = (sock.clone(), woken.clone());
                giong::spawn(async move {
                    let mut receive = std::pin::pin!(sock.recv_from());
                    let own = Waker::from(woken);
                    let waits = poll_fn(|_| {
                        let cx = &mut Context::from_waker(&own);
                        Poll::Ready(receive.as_mut().poll(cx).is_pending())
                    })
                    .await;
                    assert!(waits);
                    rx.await.unwrap();
                    receive.await.map(|(d, _)| d.to_vec())
                })
            };
            sleep(Duration::from_millis(20)).await;
            let second = {
                let sock = sock.clone();
                giong::spawn(async move { sock.recv_from().await.map(|(d, _)| d.to_vec()) })
            };
            sleep(Duration::from_millis(20)).await;
            let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let sleeps = || giong::handle().pulse(giong::worker_id()).parks;
            let slept = sleeps();
            client.send_to(&[1], addr).unwrap();
            let got = timeout(Duration::from_secs(5), second).await.expect(
                "the datagram waited: the receive behind the one that was kept was not woken",
            );
            assert_eq!(got.unwrap().unwrap(), [1]);
            assert_eq!(
                sleeps(),
                slept,
                "the worker slept on a wake-up that the receive in front did not look at"
            );
            assert_eq!(
                woken.0.load(Ordering::SeqCst),
                1,
                "the receive in front, once"
            );
            go_on.send(()).unwrap();
            sleep(Duration::from_millis(20)).await;
            client.send_to(&[2], addr).unwrap();
            let got = timeout(Duration::from_secs(5), kept)
                .await
                .expect("the receive that was kept was not woken once it waited again");
            assert_eq!(got.unwrap().unwrap(), [2]);
        })
        .unwrap();
}
