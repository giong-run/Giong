//! Sends, connects and new sockets that get `ENOBUFS`, as on macOS when
//! the system's network buffers run out: giong tries them again on a timer
//! for up to 2 s, then fails with GIONG-E0028. UDP sends that get `EAGAIN`
//! while the socket has room, as on macOS, with no "writable" event to
//! wait for: tried again on the same timer until they go. The failures come from
//! the test hook, so this file is built only with
//! `--cfg giong_inject_enobufs`; on Linux it runs on the epoll driver (or on
//! kqueue through libkqueue, with `GIONG_DRIVER=kqueue`).
#![cfg(giong_inject_enobufs)]

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use giong::error::{self, Code};
use giong::inject_enobufs as hook;
use giong::net::{TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream};
use giong::time::{sleep, timeout};

/// The hook's counters are process-wide: one test at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Hooked(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for Hooked {
    fn drop(&mut self) {
        hook::reset();
    }
}

fn hooked() -> Hooked {
    let guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    hook::reset();
    Hooked(guard)
}

/// Runs `fut` on the system's readiness driver, or on the one
/// `GIONG_DRIVER` names.
///
/// With precise timers: the tests count the retries' waits, and macOS adds
/// slack to a wait's time limit otherwise. Each 32 ms wait then ended about
/// 9 ms late on the CI runners, and a write gave up after 49 tries in 2 s,
/// not 67 (#482). The schedule is what the tests check; Linux and Windows
/// ignore the option.
fn run<F: Future>(fut: F) -> F::Output {
    let builder = giong::Builder::new().precise_timers(true);
    #[cfg(target_os = "linux")]
    let builder = if std::env::var_os("GIONG_DRIVER").is_some() {
        builder
    } else {
        builder.driver(giong::DriverKind::Epoll)
    };
    builder
        .block_on(async {
            // io_uring has no such failure, and no retry.
            assert_ne!(giong::driver_kind(), giong::DriverKind::IoUring);
            fut.await
        })
        .unwrap()
}

/// A connected pair: (client, server).
async fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).await.unwrap();
    let server = listener.accept().await.unwrap();
    (client, server)
}

/// Reads `n` bytes.
async fn read_n(stream: &TcpStream, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let buf = stream.recv().await.unwrap();
        assert!(!buf.is_empty(), "EOF after {} of {n} bytes", out.len());
        out.extend_from_slice(&buf);
    }
    out
}

/// Reads to the end.
async fn read_to_end(stream: &TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let buf = stream.recv().await.unwrap();
        if buf.is_empty() {
            return out;
        }
        out.extend_from_slice(&buf);
    }
}

fn assert_exhausted(err: &io::Error) {
    assert_eq!(
        error::code(err),
        Some(Code::NetworkBuffersExhausted),
        "{err}"
    );
    assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
    let source = std::error::Error::source(err.get_ref().unwrap())
        .and_then(|s| s.downcast_ref::<io::Error>())
        .expect("the kernel's error is the source");
    assert_eq!(source.raw_os_error(), Some(libc::ENOBUFS));
}

#[test]
fn a_write_succeeds_once_buffers_come_back() {
    let _h = hooked();
    run(async {
        let (client, server) = pair().await;
        hook::fail_sends(5);
        let start = Instant::now();
        let (res, _) = client.write_all(b"hello, pool".to_vec()).await;
        res.unwrap();
        let waited = start.elapsed();
        assert_eq!(hook::handed_out(), 5);
        // 1 + 2 + 4 + 8 + 16 ms, each at least three quarters of that.
        assert!(waited >= Duration::from_millis(23), "{waited:?}");
        assert_eq!(read_n(&server, 11).await, b"hello, pool");
    });
}

#[test]
fn a_write_fails_with_the_code_after_two_seconds() {
    let _h = hooked();
    run(async {
        let (client, server) = pair().await;
        hook::fail_sends(u32::MAX);
        let start = Instant::now();
        let (res, _) = client.write(b"never".to_vec()).await;
        let waited = start.elapsed();
        assert_exhausted(&res.unwrap_err());
        assert!(
            waited >= Duration::from_millis(1950) && waited < Duration::from_secs(3),
            "{waited:?}"
        );
        // Steps of at most 40 ms after the first few: no spinning.
        let tries = hook::handed_out();
        assert!((50..=100).contains(&tries), "{tries} tries in {waited:?}");
        // The stream is still usable once buffers are back.
        hook::reset();
        let (res, _) = client.write_all(b"after".to_vec()).await;
        res.unwrap();
        assert_eq!(read_n(&server, 5).await, b"after");
    });
}

#[test]
fn a_timeout_ends_a_waiting_write_with_nothing_sent() {
    let _h = hooked();
    run(async {
        let (client, server) = pair().await;
        hook::fail_sends(u32::MAX);
        let start = Instant::now();
        let res = timeout(
            Duration::from_millis(50),
            client.write_all(b"lost".to_vec()),
        )
        .await;
        assert!(res.is_err(), "the timeout fires first");
        assert!(start.elapsed() < Duration::from_millis(500));
        hook::reset();
        client.write_all(b"after".to_vec()).await.0.unwrap();
        drop(client);
        assert_eq!(read_to_end(&server).await, b"after");
    });
}

#[test]
fn a_write_all_dropped_while_waiting_leaves_the_stream_usable() {
    let _h = hooked();
    run(async {
        let (client, server) = pair().await;
        // More than the socket buffers hold: the write waits for the
        // reader, part of it sent.
        let big: Vec<u8> = (0..16 << 20).map(|i: u32| (i % 251) as u8).collect();
        let mut write = Box::pin(client.write_all(big.clone()));
        assert!(timeout(Duration::from_millis(50), &mut write)
            .await
            .is_err());
        // Then the pool runs dry, and the reader starts draining.
        hook::fail_sends(u32::MAX);
        let reader = giong::spawn(async move { read_to_end(&server).await });
        assert!(timeout(Duration::from_millis(300), &mut write)
            .await
            .is_err());
        assert!(hook::handed_out() > 0, "the write never met the shortage");
        drop(write);
        hook::reset();
        client.write_all(b"tail".to_vec()).await.0.unwrap();
        drop(client);
        let got = reader.await.unwrap();
        let (head, tail) = got.split_at(got.len() - 4);
        assert_eq!(tail, b"tail");
        assert!(!head.is_empty() && head.len() < big.len());
        assert!(
            head == &big[..head.len()],
            "the bytes before are delivered in order"
        );
    });
}

/// `n` bytes that never repeat a stretch (xorshift), so that bytes sent
/// twice or out of place show.
fn unrepeated(n: usize) -> Vec<u8> {
    let mut x: u32 = 0x9e37_79b9;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// Where `got` first differs from `want`, for the failure message.
fn first_difference(got: &[u8], want: &[u8]) -> String {
    match got.iter().zip(want).position(|(a, b)| a != b) {
        Some(i) => format!(
            "{} bytes of {}, first difference at byte {i}",
            got.len(),
            want.len()
        ),
        None => format!(
            "{} bytes of {}, the same as far as both go",
            got.len(),
            want.len()
        ),
    }
}

/// macOS can queue the first 64 KiB of a send, then fail the call with
/// `ENOBUFS` when the next chain of mbufs gets no buffer; a send tried again
/// from its start then sent those bytes twice (#945). The hook fails sends
/// that way, and the peer must get every byte once, in order.
#[test]
fn a_write_that_macos_queues_in_part_before_enobufs_is_not_sent_twice() {
    let _h = hooked();
    run(async {
        let (client, server) = pair().await;
        let data = unrepeated(4 << 20);
        let reader = giong::spawn({
            let n = data.len();
            async move { read_n(&server, n).await }
        });
        hook::fail_sends_in_part(20);
        let (res, _) = client.write_all(data.clone()).await;
        res.unwrap();
        assert_eq!(hook::handed_out(), 20, "the write met every failure");
        let got = reader.await.unwrap();
        assert!(got == data, "{}", first_difference(&got, &data));
    });
}

/// The same for a vectored write, whose `sendmsg` covers several buffers.
#[test]
fn a_vectored_write_that_macos_queues_in_part_before_enobufs_is_not_sent_twice() {
    let _h = hooked();
    run(async {
        let (client, server) = pair().await;
        let data = unrepeated(4 << 20);
        let bufs: Vec<Vec<u8>> = data.chunks(100_000).map(<[u8]>::to_vec).collect();
        let reader = giong::spawn({
            let n = data.len();
            async move { read_n(&server, n).await }
        });
        hook::fail_sends_in_part(20);
        let (res, _) = client.write_all_vectored(bufs).await;
        res.unwrap();
        assert_eq!(hook::handed_out(), 20, "the write met every failure");
        let got = reader.await.unwrap();
        assert!(got == data, "{}", first_difference(&got, &data));
    });
}

#[test]
fn other_tasks_run_while_a_write_waits() {
    let _h = hooked();
    run(async {
        let (client, _server) = pair().await;
        let ticks = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let counter = giong::spawn({
            let ticks = ticks.clone();
            async move {
                loop {
                    sleep(Duration::from_millis(1)).await;
                    ticks.set(ticks.get() + 1);
                }
            }
        });
        hook::fail_sends(u32::MAX);
        let res = timeout(Duration::from_millis(200), client.write(b"x".to_vec())).await;
        assert!(res.is_err());
        counter.abort();
        // A worker held by the waiting write would tick once or not at all.
        // A free one ticks every millisecond or so on Linux, but a 1 ms
        // sleep can take 10 ms or more on a busy macOS runner (15 ticks in
        // 200 ms there), so only a handful are required.
        assert!(ticks.get() >= 5, "{} ticks", ticks.get());
        // 1 + 2 + 4 + 8 + 16 + 32 + ... ms: about a dozen tries in 200 ms.
        let tries = hook::handed_out();
        assert!((5..=25).contains(&tries), "{tries} tries");
    });
}

#[test]
fn a_refused_connect_is_made_again() {
    let _h = hooked();
    run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        hook::fail_connects(5);
        let client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(hook::handed_out(), 5);
        let server = listener.accept().await.unwrap();
        client.write_all(b"up".to_vec()).await.0.unwrap();
        assert_eq!(read_n(&server, 2).await, b"up");
    });
}

#[test]
fn a_socket_refused_for_want_of_buffers_is_made_again() {
    let _h = hooked();
    run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        hook::fail_sockets(5);
        let start = Instant::now();
        let client = TcpStream::connect(addr).await.unwrap();
        let waited = start.elapsed();
        assert_eq!(hook::handed_out(), 5);
        // 1 + 2 + 4 + 8 + 16 ms.
        assert!(waited >= Duration::from_millis(31), "{waited:?}");
        let server = listener.accept().await.unwrap();
        client.write_all(b"up".to_vec()).await.0.unwrap();
        assert_eq!(read_n(&server, 2).await, b"up");
    });
}

#[test]
fn a_socket_refused_for_two_seconds_fails_with_the_code() {
    let _h = hooked();
    run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        hook::fail_sockets(u32::MAX);
        let start = Instant::now();
        let err = TcpStream::connect(addr).await.map(drop).unwrap_err();
        let waited = start.elapsed();
        assert_exhausted(&err);
        assert!(
            waited >= Duration::from_millis(1900) && waited < Duration::from_millis(2500),
            "{waited:?}"
        );
        let tries = hook::handed_out();
        assert!((50..=100).contains(&tries), "{tries} tries in {waited:?}");
        // Sockets come back: the next connect is made at once.
        hook::reset();
        let client = TcpStream::connect(addr).await.unwrap();
        let server = listener.accept().await.unwrap();
        client.write_all(b"up".to_vec()).await.0.unwrap();
        assert_eq!(read_n(&server, 2).await, b"up");
    });
}

#[test]
fn a_refused_unix_connect_is_made_again() {
    let _h = hooked();
    let dir = std::env::temp_dir().join(format!("giong-enobufs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sock");
    let _ = std::fs::remove_file(&path);
    run(async {
        let listener = UnixListener::bind(&path).unwrap();
        hook::fail_sockets(2);
        hook::fail_connects(3);
        let client = UnixStream::connect(&path).await.unwrap();
        assert_eq!(hook::handed_out(), 5);
        let server = listener.accept().await.unwrap();
        client.write_all(b"up".to_vec()).await.0.unwrap();
        assert_eq!(&server.recv().await.unwrap()[..], b"up");
    });
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
// The new socket gets the number of the one just closed, and libkqueue
// (Linux's stand-in for kqueue) loses track of a number reused that fast:
// it cannot see a close, and the new socket's connect waits for an event it
// never reports. The kernel's kqueue removes a closed socket's filters.
#[cfg_attr(
    giong_libkqueue,
    ignore = "libkqueue loses events of a reused descriptor"
)]
fn a_connect_broken_after_it_began_starts_over_on_a_new_socket() {
    let _h = hooked();
    run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        hook::fail_connects_late(2);
        let client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(hook::handed_out(), 2);
        let mine = client.local_addr().unwrap();
        // The two broken connections reached the listener first, and were
        // closed; the third is the client's.
        loop {
            let server = listener.accept().await.unwrap();
            if server.peer_addr().unwrap() == mine {
                client.write_all(b"up".to_vec()).await.0.unwrap();
                assert_eq!(read_n(&server, 2).await, b"up");
                break;
            }
            assert!(server.recv().await.map_or(true, |b| b.is_empty()));
        }
    });
}

#[test]
#[cfg_attr(
    giong_libkqueue,
    ignore = "libkqueue loses events of a reused descriptor"
)]
fn a_connect_that_keeps_breaking_fails_with_the_code() {
    let _h = hooked();
    run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        hook::fail_connects_late(u32::MAX);
        let start = Instant::now();
        let err = TcpStream::connect(addr).await.map(drop).unwrap_err();
        let waited = start.elapsed();
        assert_exhausted(&err);
        assert!(
            waited >= Duration::from_millis(1900) && waited < Duration::from_secs(3),
            "{waited:?}"
        );
        let tries = hook::handed_out();
        assert!((50..=100).contains(&tries), "{tries} sockets in {waited:?}");
        drop(listener);
    });
}

#[test]
#[cfg_attr(
    giong_libkqueue,
    ignore = "libkqueue loses events of a reused descriptor"
)]
fn a_connect_waits_two_seconds_in_all() {
    let _h = hooked();
    run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Broken after it began, then refused on every new socket: the
        // driver's wait on the new socket gets what is left of the 2 s, not
        // 2 s of its own.
        hook::fail_connects_late(1);
        hook::fail_connects(u32::MAX);
        let start = Instant::now();
        let err = TcpStream::connect(addr).await.map(drop).unwrap_err();
        let waited = start.elapsed();
        assert_exhausted(&err);
        assert!(
            waited >= Duration::from_millis(1900) && waited < Duration::from_millis(2500),
            "{waited:?}"
        );
        drop(listener);
    });
}

/// Two UDP sockets that have exchanged a datagram, and a pause in which the
/// worker waited for events: the sender's registration is old, and any
/// "writable" edge it had is spent, as for a server's socket on macOS.
async fn udp_pair() -> (UdpSocket, UdpSocket, SocketAddr) {
    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = b.local_addr().unwrap();
    a.send_to(b"warm".to_vec(), to).await.0.unwrap();
    assert_eq!(&*b.recv().await.unwrap(), b"warm");
    sleep(Duration::from_millis(20)).await;
    (a, b, to)
}

/// The reply of merge-group run 47300336575: a datagram refused with
/// `EAGAIN` waited for a "writable" event that macOS never sends for a UDP
/// socket with room, so the send never finished. It goes on the timer.
#[test]
fn a_udp_send_refused_with_eagain_goes_on_the_timer() {
    let _h = hooked();
    run(async {
        let (a, b, to) = udp_pair().await;
        hook::fail_datagram_sends(4);
        let start = Instant::now();
        let res = timeout(Duration::from_secs(2), a.send_to(b"hello".to_vec(), to)).await;
        let waited = start.elapsed();
        let (res, _) = res.expect("the send waited for a writable event that never comes");
        assert_eq!(res.unwrap(), 5);
        assert_eq!(hook::handed_out(), 4);
        // The first try and the operation's own, then 1 + 2 ms (and a 4 ms
        // step before the last), each at least three quarters of that.
        assert!(waited >= Duration::from_millis(2), "{waited:?}");
        assert!(waited < Duration::from_millis(500), "{waited:?}");
        assert_eq!(&*b.recv().await.unwrap(), b"hello");
    });
}

/// Unlike a stream's `ENOBUFS`, a datagram's `EAGAIN` has no time limit:
/// the send waits for the kernel to take it, as on Linux, without spinning,
/// and a timeout ends it with nothing sent.
#[test]
fn a_udp_send_refused_with_eagain_waits_past_two_seconds_without_spinning() {
    let _h = hooked();
    run(async {
        let (a, b, to) = udp_pair().await;
        hook::fail_datagram_sends(u32::MAX);
        let res = timeout(Duration::from_millis(2300), a.send_to(b"lost".to_vec(), to)).await;
        assert!(res.is_err(), "the send failed instead of waiting: {res:?}");
        let tries = hook::handed_out();
        assert!((50..=110).contains(&tries), "{tries} tries in 2.3 s");
        hook::reset();
        a.send_to(b"after".to_vec(), to).await.0.unwrap();
        assert_eq!(&*b.recv().await.unwrap(), b"after");
    });
}
