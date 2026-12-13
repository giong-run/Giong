//! Waiting until a stream has something to read without reading it
//! (`TcpStream::readable`, with `TcpStream::recv_now` to read it then, and
//! `PipeReader::readable` for other descriptors): the hidden hooks giong-http
//! builds its rescue of unstarted requests on. What arrives stays in the
//! socket until its holder, or another holder of the same socket, takes it.
#![cfg(target_os = "linux")]

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use giong::net::{TcpListener, TcpStream};
use giong::time::{sleep, timeout};
use giong::DriverKind;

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

/// Runs `test` on each driver, with a stream of the runtime and the
/// blocking peer it is connected to.
fn on_each_driver<F, Fut>(test: F)
where
    F: Fn(TcpStream, std::net::TcpStream) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    for kind in drivers() {
        giong::Builder::new()
            .driver(kind)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr: SocketAddr = listener.local_addr().unwrap();
                let peer = std::thread::spawn(move || std::net::TcpStream::connect(addr).unwrap());
                let stream = listener.accept().await.unwrap();
                // Its accept is an operation the driver tracks.
                drop(listener);
                let peer = peer.join().unwrap();
                peer.set_nodelay(true).unwrap();
                test(stream, peer).await;
                // A wait that was dropped is the driver's until the kernel
                // has confirmed that it is cancelled.
                sleep(Duration::from_millis(20)).await;
                let stats = giong::observe::worker_stats();
                assert_eq!(stats.tracked_ops, 0, "{kind:?}: {stats:?}");
            })
            .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
    }
}

/// How long a wait that must not end is watched.
const QUIET: Duration = Duration::from_millis(60);
/// How long a wait that must end may take on a loaded machine.
const SOON: Duration = Duration::from_secs(10);

/// Receives until `want` bytes are in, waiting with `readable` in between.
async fn take(stream: &TcpStream, want: usize) -> Vec<u8> {
    let mut got = Vec::with_capacity(want + 4096);
    while got.len() < want {
        match stream.recv_now(&mut got) {
            Ok(0) => panic!("the stream ended after {} of {want} bytes", got.len()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                timeout(SOON, stream.readable()).await.unwrap().unwrap();
            }
            Err(e) => panic!("{e}"),
        }
    }
    got
}

#[test]
fn an_empty_stream_is_not_readable_and_a_receive_says_it_would_block() {
    on_each_driver(|stream, peer| async move {
        let mut buf = Vec::with_capacity(16);
        let err = stream.recv_now(&mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(timeout(QUIET, stream.readable()).await.is_err());
        // Asked again after a wait was dropped: still nothing.
        let err = stream.recv_now(&mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(timeout(QUIET, stream.readable()).await.is_err());
        drop(peer);
    });
}

/// A wait dropped before its event (a timeout) reads nothing, leaves
/// nothing with the driver, and the stream goes on working.
#[test]
fn a_dropped_wait_loses_nothing_and_leaves_nothing_behind() {
    on_each_driver(|stream, mut peer| async move {
        for _ in 0..200 {
            assert!(timeout(Duration::from_micros(200), stream.readable())
                .await
                .is_err());
        }
        peer.write_all(b"still alive").unwrap();
        assert_eq!(take(&stream, 11).await, b"still alive");
        for _ in 0..200 {
            assert!(timeout(Duration::from_micros(200), stream.readable())
                .await
                .is_err());
        }
    });
}

#[test]
fn readable_ends_when_data_arrives_and_leaves_it_in_the_socket() {
    on_each_driver(|stream, mut peer| async move {
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            peer.write_all(b"hello").unwrap();
            peer
        });
        timeout(SOON, stream.readable()).await.unwrap().unwrap();
        // Still there, however often it is announced.
        timeout(SOON, stream.readable()).await.unwrap().unwrap();
        let mut buf = Vec::with_capacity(16);
        assert_eq!(stream.recv_now(&mut buf).unwrap(), 5);
        assert_eq!(buf, b"hello");
        drop(writer.join().unwrap());
    });
}

/// After a receive that came back short, the socket is empty: the wait goes
/// on until the next data, and ends with it.
#[test]
fn after_a_short_receive_readable_waits_for_the_next_data() {
    on_each_driver(|stream, mut peer| async move {
        for round in 0..3u8 {
            peer.write_all(&[round; 100]).unwrap();
            assert_eq!(take(&stream, 100).await, [round; 100]);
            assert!(
                timeout(QUIET, stream.readable()).await.is_err(),
                "round {round}: readable with nothing to read"
            );
        }
    });
}

/// Data that arrives after a short receive while nobody waits for it (the
/// task does something else, and the driver sees the event meanwhile) is
/// announced by the wait that follows: the driver's note that the socket is
/// empty does not outlive the event.
#[test]
fn data_that_arrives_before_the_wait_begins_is_announced() {
    on_each_driver(|stream, mut peer| async move {
        for round in 0..3u8 {
            peer.write_all(&[round; 10]).unwrap();
            assert_eq!(take(&stream, 10).await, [round; 10]);
            // The socket is empty now, and known to be.
            let mut buf = Vec::with_capacity(4096);
            if let Ok(n) = stream.recv_now(&mut buf) {
                panic!("round {round}: {n} bytes nobody sent");
            }
            peer.write_all(&[round; 20]).unwrap();
            // Turns of the event loop with nobody waiting for the stream.
            sleep(Duration::from_millis(30)).await;
            timeout(SOON, stream.readable())
                .await
                .unwrap_or_else(|_| panic!("round {round}: the data was not announced"))
                .unwrap();
            assert_eq!(take(&stream, 20).await, [round; 20]);
        }
    });
}

#[test]
fn the_end_of_the_stream_is_readable_and_received_as_zero() {
    on_each_driver(|stream, mut peer| async move {
        peer.write_all(b"last").unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(take(&stream, 4).await, b"last");
        let mut buf = Vec::with_capacity(16);
        // The end may be a moment behind the data.
        let n = loop {
            timeout(SOON, stream.readable()).await.unwrap().unwrap();
            match stream.recv_now(&mut buf) {
                Ok(n) => break n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(n, 0);
        // It stays the end.
        timeout(SOON, stream.readable()).await.unwrap().unwrap();
        assert_eq!(stream.recv_now(&mut buf).unwrap(), 0);
    });
}

/// What `readable` announced can be taken by another holder of the socket
/// (a duplicate of its descriptor, read on another thread): the stream then
/// finds nothing, and waits for what comes next.
#[test]
fn another_holder_of_the_socket_takes_what_was_announced() {
    on_each_driver(|stream, mut peer| async move {
        let other: OwnedFd = stream.as_fd().try_clone_to_owned().unwrap();
        peer.write_all(b"for the other").unwrap();
        timeout(SOON, stream.readable()).await.unwrap().unwrap();
        let taken = std::thread::spawn(move || {
            let mut byte = [0u8; 64];
            // SAFETY: `other` is an open socket, and `byte` is writable.
            let n = unsafe {
                libc::recv(
                    other.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    byte.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            assert!(n > 0, "{}", std::io::Error::last_os_error());
            byte[..n as usize].to_vec()
        })
        .join()
        .unwrap();
        assert_eq!(taken, b"for the other");
        let mut buf = Vec::with_capacity(64);
        let err = stream.recv_now(&mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(timeout(QUIET, stream.readable()).await.is_err());
        peer.write_all(b"for the stream").unwrap();
        assert_eq!(take(&stream, 14).await, b"for the stream");
    });
}

/// The stream still sends through the driver while it receives this way.
#[test]
fn a_stream_read_this_way_still_writes_through_the_driver() {
    on_each_driver(|stream, mut peer| async move {
        let echo = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            for _ in 0..50 {
                peer.read_exact(&mut buf).unwrap();
                peer.write_all(&buf).unwrap();
            }
        });
        for i in 0..50u8 {
            let (res, _) = stream.write_all(vec![i; 5]).await;
            res.unwrap();
            assert_eq!(take(&stream, 5).await, [i; 5]);
        }
        echo.join().unwrap();
    });
}

/// `PipeReader::readable` on a descriptor that is not read like a pipe: an
/// epoll instance, readable while a socket in its set is.
#[test]
fn an_epoll_instance_is_readable_while_a_member_of_its_set_is() {
    on_each_driver(|stream, mut peer| async move {
        // SAFETY: plain system calls; the new descriptor is owned at once.
        let set = unsafe {
            let fd = libc::epoll_create1(libc::EPOLL_CLOEXEC);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            OwnedFd::from_raw_fd(fd)
        };
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: 7,
        };
        // SAFETY: both descriptors are open, and `event` is initialized.
        let added = unsafe {
            libc::epoll_ctl(
                set.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                stream.as_raw_fd(),
                &mut event,
            )
        };
        assert_eq!(added, 0, "{}", std::io::Error::last_os_error());
        let set = giong::process::PipeReader::from_owned_fd(set);
        assert!(timeout(QUIET, set.readable()).await.is_err());
        peer.write_all(b"x").unwrap();
        timeout(SOON, set.readable()).await.unwrap().unwrap();
        // Level-triggered: readable for as long as the byte is not taken.
        timeout(SOON, set.readable()).await.unwrap().unwrap();
        assert_eq!(take(&stream, 1).await, b"x");
        assert!(timeout(QUIET, set.readable()).await.is_err());
        peer.write_all(b"y").unwrap();
        timeout(SOON, set.readable()).await.unwrap().unwrap();
        assert_eq!(take(&stream, 1).await, b"y");
    });
}
