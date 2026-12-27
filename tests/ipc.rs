//! Messages between processes over shared memory (`giong::ipc`).

#![cfg(target_os = "linux")]

use std::future::{poll_fn, Future};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::pin::pin;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use giong::budget::{Budget, Limits};
use giong::error::{self, Code};
use giong::ipc::{self, IpcListener};
use giong::net::UnixStream;
use giong::time::{sleep, timeout};

/// A fresh socket path, removed when dropped.
struct SockPath(PathBuf);

impl SockPath {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("giong-ipc-{}-{n}.sock", std::process::id()));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }
}

impl Drop for SockPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn code(r: &io::Error) -> Option<Code> {
    error::code(r)
}

fn msg_for(i: u32, max: usize) -> Vec<u8> {
    let len = (i as usize * 131) % (max + 1);
    (0..len)
        .map(|b| (b as u32).wrapping_mul(31).wrapping_add(i) as u8)
        .collect()
}

/// The descriptors a listener receives in a handshake (the memfd and the
/// eventfds) are close-on-exec, like every other descriptor here, so a
/// program this process starts does not inherit them.
#[test]
fn an_accepted_channel_s_descriptors_are_close_on_exec() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 1 << 16).unwrap();
        let server = giong::spawn(async move { listener.accept().await.unwrap() });
        let client = ipc::connect(&path.0, 4096).await.unwrap();
        let channel = server.await.unwrap();
        // Only memfds and eventfds: other tests of this binary run at the
        // same time, and what the standard library or the C library opens
        // for them is not this test's business. Every memfd and eventfd
        // the tests create themselves is close-on-exec.
        let mut seen = 0;
        for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
            let entry = entry.unwrap();
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            if !target.starts_with("/memfd:") && target != "anon_inode:[eventfd]" {
                continue;
            }
            let fd: RawFd = entry.file_name().to_str().unwrap().parse().unwrap();
            // SAFETY: only reads the flags of a descriptor number.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            // Another test may have closed it since.
            if flags >= 0 {
                seen += 1;
                assert_ne!(
                    flags & libc::FD_CLOEXEC,
                    0,
                    "descriptor {fd} ({target}) is inherited by exec"
                );
            }
        }
        // Both ends of the channel are in this process.
        assert!(seen >= 2, "found {seen} memfds and eventfds");
        drop((client, channel));
    });
}

#[test]
fn messages_of_every_size_arrive_in_order_both_ways() {
    every_size_both_ways(false);
}

#[test]
fn messages_of_every_size_read_in_place_arrive_in_order_both_ways() {
    every_size_both_ways(true);
}

/// The listener echoes what it reads, with `recv_in_place` when `in_place`.
fn every_size_both_ways(in_place: bool) {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 1 << 16).unwrap();
        let server = giong::spawn(async move {
            let (mut tx, mut rx) = listener.accept().await.unwrap();
            loop {
                let m = if in_place {
                    // SAFETY: the peer is this test, sending with giong's
                    // `Sender`, which never writes a message it has sent.
                    unsafe { rx.recv_in_place() }.await.unwrap()
                } else {
                    rx.recv().await.unwrap()
                };
                let Some(m) = m else { break };
                let copy = m.to_vec();
                drop(m);
                tx.send(&copy).await.unwrap();
            }
        });
        // A small ring, so that both directions fill and wrap many times.
        let (mut tx, mut rx) = ipc::connect(&path.0, 4096).await.unwrap();
        let max = tx.max_message();
        assert_eq!(max, 4096 / 4 - 8);
        let reader = giong::spawn(async move {
            for i in 0..20_000u32 {
                let m = rx.recv().await.unwrap().expect("open");
                assert_eq!(&*m, msg_for(i, max).as_slice(), "message {i}");
            }
            assert!(rx.recv().await.unwrap().is_none());
        });
        for i in 0..20_000u32 {
            tx.send(&msg_for(i, max)).await.unwrap();
        }
        drop(tx);
        reader.await.unwrap();
        server.await.unwrap();
    });
}

#[test]
fn a_full_channel_makes_send_wait_and_a_slow_reader_gets_everything() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let server = giong::spawn(async move {
            let (_tx, mut rx) = listener.accept().await.unwrap();
            let mut n = 0u32;
            while let Some(m) = rx.recv().await.unwrap() {
                assert_eq!(&m[..4], &n.to_le_bytes());
                n += 1;
                drop(m);
                if n % 50 == 0 {
                    sleep(Duration::from_millis(1)).await;
                }
            }
            n
        });
        let (mut tx, _rx) = ipc::connect(&path.0, 4096).await.unwrap();
        let mut msg = vec![0u8; 500];
        for i in 0..2_000u32 {
            msg[..4].copy_from_slice(&i.to_le_bytes());
            tx.send(&msg).await.unwrap();
        }
        drop(tx);
        assert_eq!(server.await.unwrap(), 2_000);
    });
}

#[test]
fn dropping_the_receiver_fails_later_sends_with_its_code() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let server = giong::spawn(async move { listener.accept().await.unwrap() });
        let (mut tx, rx) = ipc::connect(&path.0, 4096).await.unwrap();
        let (_peer_tx, peer_rx) = server.await.unwrap();
        drop(peer_rx);
        let err = tx.send(b"x").await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcReceiverClosed), "{err}");
        drop(rx);
    });
}

#[test]
fn a_sender_blocked_on_a_full_channel_wakes_when_the_receiver_is_dropped() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let server = giong::spawn(async move { listener.accept().await.unwrap() });
        let (mut tx, _rx) = ipc::connect(&path.0, 4096).await.unwrap();
        let (_peer_tx, peer_rx) = server.await.unwrap();
        let msg = vec![7u8; tx.max_message()];
        let blocked = giong::spawn(async move {
            loop {
                if let Err(e) = tx.send(&msg).await {
                    return e;
                }
            }
        });
        sleep(Duration::from_millis(20)).await;
        drop(peer_rx);
        let err = timeout(Duration::from_secs(5), blocked)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code(&err), Some(Code::IpcReceiverClosed), "{err}");
    });
}

#[test]
fn limits_are_refused_with_their_codes_and_the_listener_keeps_working() {
    let path = SockPath::new();
    giong::block_on(async {
        let err = IpcListener::bind(&path.0, 1000).unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcCapacity));
        let err = ipc::connect(&path.0, 3 << 12).await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcCapacity));

        let listener = IpcListener::bind(&path.0, 8192).unwrap();
        let server = giong::spawn(async move {
            let first = listener.accept().await.unwrap_err();
            assert_eq!(code(&first), Some(Code::IpcCapacity), "{first}");
            listener.accept().await.unwrap()
        });
        let err = ipc::connect(&path.0, 1 << 20).await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcCapacity), "{err}");
        let (mut tx, _rx) = ipc::connect(&path.0, 8192).await.unwrap();
        let err = tx.send(&vec![0u8; tx.max_message() + 1]).await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcMessageTooLarge), "{err}");
        tx.send(&vec![0u8; tx.max_message()]).await.unwrap();
        let (_ptx, mut prx) = server.await.unwrap();
        assert_eq!(prx.recv().await.unwrap().unwrap().len(), 8192 / 4 - 8);
    });
}

#[test]
fn a_socket_that_is_not_an_ipc_endpoint_fails_the_handshake() {
    let path = SockPath::new();
    giong::block_on(async {
        // A plain Unix server that answers garbage.
        let plain = giong::net::UnixListener::bind(&path.0).unwrap();
        let server = giong::spawn(async move {
            let s = plain.accept().await.unwrap();
            let _ = s.recv().await;
            s.write_all(b"HTTP/1.1 400\r\n\r\n".to_vec())
                .await
                .0
                .unwrap();
            sleep(Duration::from_millis(50)).await;
        });
        let err = ipc::connect(&path.0, 4096).await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcHandshake), "{err}");
        server.await.unwrap();
    });
    let path = SockPath::new();
    giong::block_on(async {
        // A plain client that sends garbage to an IPC listener.
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let p = path.0.clone();
        let client = std::thread::spawn(move || {
            use std::io::Write;
            let mut s = StdUnixStream::connect(p).unwrap();
            s.write_all(b"GET / HTTP/1.1\r\n").unwrap();
            let mut b = [0u8; 1];
            let _ = std::io::Read::read(&mut s, &mut b);
            b[0]
        });
        let err = listener.accept().await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcHandshake), "{err}");
        assert_eq!(client.join().unwrap(), 2);
    });
}

#[test]
fn a_cancelled_recv_loses_no_message() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let server = giong::spawn(async move { listener.accept().await.unwrap() });
        let (mut tx, _rx) = ipc::connect(&path.0, 4096).await.unwrap();
        let (_ptx, mut prx) = server.await.unwrap();
        // Times out while sleeping on the eventfd, then receives.
        assert!(timeout(Duration::from_millis(10), prx.recv())
            .await
            .is_err());
        tx.send(b"after").await.unwrap();
        assert_eq!(&*prx.recv().await.unwrap().unwrap(), b"after");
    });
}

#[test]
fn a_message_is_seen_as_soon_as_its_sender_awaits_something_else() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 1 << 16).unwrap();
        let server = giong::spawn(async move { listener.accept().await.unwrap() });
        let (mut tx, _rx) = ipc::connect(&path.0, 1 << 16).await.unwrap();
        let (_ptx, mut prx) = server.await.unwrap();
        let sender = giong::spawn(async move {
            // Far below the size that publishes at once: held back until
            // this task gives the worker back.
            tx.send(b"early").await.unwrap();
            sleep(Duration::from_secs(5)).await;
            drop(tx);
        });
        let got = timeout(Duration::from_secs(1), prx.recv())
            .await
            .expect("the message waited for its sender's sleep")
            .unwrap()
            .unwrap();
        assert_eq!(&*got, b"early");
        drop(got);
        sender.abort();
    });
}

// ------------------------------------------- workers that spin before parking

/// While the worker spins (`spin_before_park`), a waiting receiver is
/// watched from the spin loop instead of sleeping in the kernel.
fn spinning(spin: Duration) -> giong::Builder {
    giong::Builder::new().spin_before_park(spin)
}

#[test]
fn a_spinning_worker_streams_and_echoes_without_losing_a_wake_up() {
    let path = SockPath::new();
    spinning(Duration::from_micros(50))
        .block_on(async {
            let listener = IpcListener::bind(&path.0, 4096).unwrap();
            let server = giong::spawn(async move {
                let (mut tx, mut rx) = listener.accept().await.unwrap();
                while let Some(m) = rx.recv().await.unwrap() {
                    let copy = m.to_vec();
                    drop(m);
                    tx.send(&copy).await.unwrap();
                }
            });
            let (mut tx, mut rx) = ipc::connect(&path.0, 4096).await.unwrap();
            let max = tx.max_message();
            let reader = giong::spawn(async move {
                for i in 0..50_000u32 {
                    let m = rx.recv().await.unwrap().expect("open");
                    assert_eq!(&*m, msg_for(i, max).as_slice(), "message {i}");
                    // Now and then the reader falls behind long enough for
                    // the worker to stop spinning and block.
                    if i % 5_000 == 0 {
                        sleep(Duration::from_millis(2)).await;
                    }
                }
                assert!(rx.recv().await.unwrap().is_none());
            });
            for i in 0..50_000u32 {
                tx.send(&msg_for(i, max)).await.unwrap();
                if i % 7_000 == 0 {
                    sleep(Duration::from_millis(2)).await;
                }
            }
            drop(tx);
            reader.await.unwrap();
            server.await.unwrap();
        })
        .unwrap();
}

#[test]
fn a_recv_cancelled_while_the_worker_spins_loses_nothing() {
    let path = SockPath::new();
    // Spins far longer than the timeout: the timeout fires while the
    // receiver is watched from the spin loop.
    spinning(Duration::from_millis(50))
        .block_on(async {
            let listener = IpcListener::bind(&path.0, 4096).unwrap();
            let server = giong::spawn(async move { listener.accept().await.unwrap() });
            let (mut tx, _rx) = ipc::connect(&path.0, 4096).await.unwrap();
            let (_ptx, mut prx) = server.await.unwrap();
            for round in 0..20u32 {
                assert!(timeout(Duration::from_millis(1), prx.recv()).await.is_err());
                tx.send(&round.to_le_bytes()).await.unwrap();
                assert_eq!(&*prx.recv().await.unwrap().unwrap(), &round.to_le_bytes());
            }
            // And once the worker has blocked: the producer still wakes it.
            let late = giong::spawn(async move {
                sleep(Duration::from_millis(120)).await;
                tx.send(b"late").await.unwrap();
                tx
            });
            assert_eq!(&*prx.recv().await.unwrap().unwrap(), b"late");
            drop(late.await.unwrap());
        })
        .unwrap();
}

// ------------------------------------------------- a peer in another process

/// The child half of the cross-process tests: an echo server that exits
/// when told to, or never returns until killed.
#[test]
#[ignore = "run by the cross-process tests in a child process"]
fn child_echo() {
    let Ok(path) = std::env::var("GIONG_IPC_TEST_PATH") else {
        return;
    };
    giong::block_on(async move {
        let (mut tx, mut rx) = ipc::connect(&path, 1 << 16).await.unwrap();
        while let Some(m) = rx.recv().await.unwrap() {
            let v = m.to_vec();
            drop(m);
            if v == b"hang" {
                // Waits to be killed, with its halves alive.
                std::future::pending::<()>().await;
            }
            tx.send(&v).await.unwrap();
        }
    });
}

fn spawn_child(path: &SockPath) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_echo",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("GIONG_IPC_TEST_PATH", &path.0)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn another_process_echoes_and_ends_the_channel_cleanly() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 1 << 16).unwrap();
        let mut child = spawn_child(&path);
        let (mut tx, mut rx) = listener.accept().await.unwrap();
        for i in 0..5_000u32 {
            let msg = msg_for(i, tx.max_message());
            tx.send(&msg).await.unwrap();
            assert_eq!(&*rx.recv().await.unwrap().unwrap(), msg.as_slice());
        }
        drop(tx);
        assert!(rx.recv().await.unwrap().is_none());
        assert!(child.wait().unwrap().success());
    });
}

#[test]
fn a_killed_process_is_reported_with_its_code() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 1 << 16).unwrap();
        let mut child = spawn_child(&path);
        let (mut tx, mut rx) = listener.accept().await.unwrap();
        tx.send(b"one").await.unwrap();
        assert_eq!(&*rx.recv().await.unwrap().unwrap(), b"one");
        tx.send(b"hang").await.unwrap();
        sleep(Duration::from_millis(50)).await;
        child.kill().unwrap();
        child.wait().unwrap();
        let err = timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("noticed in time")
            .unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcPeerGone), "{err}");
    });
}

// ------------------------------------------------------- a hostile peer

/// Does the client side of the handshake by hand and returns the socket and
/// the mapping, so that a test can break the rules.
fn raw_client(path: &SockPath, capacity: usize) -> (StdUnixStream, *mut u8, [RawFd; 4]) {
    raw_client_with(path, capacity, libc::EFD_NONBLOCK)
}

/// [`raw_client`] with eventfds made with `flags`.
fn raw_client_with(
    path: &SockPath,
    capacity: usize,
    flags: i32,
) -> (StdUnixStream, *mut u8, [RawFd; 4]) {
    let sock = StdUnixStream::connect(&path.0).unwrap();
    let len = 4096 + 2 * capacity;
    // SAFETY: plain system calls with valid arguments.
    unsafe {
        let mem = libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        assert!(mem >= 0);
        assert_eq!(libc::ftruncate(mem, len as libc::off_t), 0);
        assert_eq!(
            libc::fcntl(
                mem,
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW
            ),
            0
        );
        let base = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            mem,
            0,
        );
        assert_ne!(base, libc::MAP_FAILED);
        let base = base.cast::<u8>();
        let mut data = [0u8; 16];
        data[..8].copy_from_slice(b"GIONGIPC");
        data[8..12].copy_from_slice(&1u32.to_le_bytes());
        data[12..16].copy_from_slice(&(capacity as u32).to_le_bytes());
        std::ptr::copy_nonoverlapping(data.as_ptr(), base, 16);
        let efds = [0; 4].map(|_| libc::eventfd(0, libc::EFD_CLOEXEC | flags));
        let fds = [mem, efds[0], efds[1], efds[2], efds[3]];
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: 16,
        };
        let mut cbuf = [0u64; 8];
        let mut hdr: libc::msghdr = std::mem::zeroed();
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = cbuf.as_mut_ptr().cast();
        hdr.msg_controllen = libc::CMSG_SPACE(20) as _;
        let c = libc::CMSG_FIRSTHDR(&hdr);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(20) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), 5);
        assert_eq!(libc::sendmsg(sock.as_raw_fd(), &hdr, 0), 16);
        libc::close(mem);
        (sock, base, efds)
    }
}

#[test]
fn a_peer_that_breaks_the_ring_is_reported_not_followed() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let p = SockPath(path.0.clone());
        let client = std::thread::spawn(move || {
            let (sock, base, efds) = raw_client(&p, 4096);
            std::mem::forget(p);
            let mut b = [0u8; 1];
            std::io::Read::read_exact(&mut &sock, &mut b).unwrap();
            assert_eq!(b[0], 0);
            // Dir 0 (client to listener) tail is the first word of the line
            // at offset 64: claim far more data than the ring holds.
            // SAFETY: inside the mapping; the listener reads it atomically.
            unsafe {
                (*base.add(64).cast::<AtomicU64>()).store(1 << 40, Ordering::Release);
                libc::write(efds[0], (&1u64 as *const u64).cast(), 8);
            }
            std::thread::sleep(Duration::from_millis(200));
            drop(sock);
        });
        let (_tx, mut rx) = listener.accept().await.unwrap();
        let err = rx.recv().await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcCorrupted), "{err}");
        client.join().unwrap();
    });
}

/// A write to a full eventfd waits unless the eventfd is non-blocking: a
/// client that hands over blocking ones, full, must not stop the worker
/// that wakes it.
#[test]
fn a_peer_with_full_blocking_eventfds_does_not_stop_the_worker() {
    let path = SockPath::new();
    let (done, ended) = std::sync::mpsc::channel();
    let p = SockPath(path.0.clone());
    std::thread::spawn(move || {
        giong::block_on(async {
            let listener = IpcListener::bind(&p.0, 4096).unwrap();
            let client = SockPath(p.0.clone());
            let client = std::thread::spawn(move || {
                let (sock, _base, efds) = raw_client_with(&client, 4096, 0);
                for fd in efds {
                    let full = u64::MAX - 1;
                    // SAFETY: writes 8 bytes from a live u64.
                    let n = unsafe { libc::write(fd, (&full as *const u64).cast(), 8) };
                    assert_eq!(n, 8);
                }
                let mut b = [0u8; 1];
                std::io::Read::read_exact(&mut &sock, &mut b).unwrap();
                (client, sock, efds)
            });
            let (tx, rx) = listener.accept().await.unwrap();
            let held = client.join().unwrap();
            // Each half wakes the other side when it goes.
            drop(tx);
            drop(rx);
            drop(held);
        });
        let _ = done.send(());
    });
    ended
        .recv_timeout(Duration::from_secs(20))
        .expect("the worker waits in a write to the peer's eventfd");
}

#[test]
fn a_peer_that_closes_its_socket_mid_channel_is_gone_after_its_messages() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let p = SockPath(path.0.clone());
        let client = std::thread::spawn(move || {
            let (sock, _base, _efds) = raw_client(&p, 4096);
            std::mem::forget(p);
            let mut b = [0u8; 1];
            std::io::Read::read_exact(&mut &sock, &mut b).unwrap();
            drop(sock);
        });
        let (_tx, mut rx) = listener.accept().await.unwrap();
        client.join().unwrap();
        let err = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcPeerGone), "{err}");
    });
}

#[test]
fn a_client_that_sends_no_handshake_does_not_hold_up_the_next() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let server = giong::spawn(async move {
            let (_tx, mut rx) = listener.accept().await.unwrap();
            let got = rx.recv().await.unwrap().unwrap().to_vec();
            (listener, got)
        });
        // Connected and silent, and staying so.
        let silent: Vec<_> = (0..3)
            .map(|_| StdUnixStream::connect(&path.0).unwrap())
            .collect();
        let (mut tx, _rx) = timeout(Duration::from_secs(2), ipc::connect(&path.0, 4096))
            .await
            .expect("a silent client held up the handshake of the next")
            .unwrap();
        tx.send(b"through").await.unwrap();
        let (listener, got) = server.await.unwrap();
        assert_eq!(got, b"through");
        // The silent clients are given up on, with the handshake code, and
        // their connections closed.
        let started = std::time::Instant::now();
        let err = listener.accept().await.unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcHandshake), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
        // Read without blocking the worker, which closes them.
        for mut s in silent {
            s.set_nonblocking(true).unwrap();
            let mut b = [0u8; 1];
            let closed = async {
                loop {
                    match std::io::Read::read(&mut s, &mut b) {
                        Ok(n) => return n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            sleep(Duration::from_millis(10)).await
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            };
            assert_eq!(timeout(Duration::from_secs(10), closed).await.unwrap(), 0);
        }
    });
}

/// Several tasks may wait in `accept` of one listener. A handshake that is
/// done goes to one that still waits, not to nobody because the task that
/// looked at it last has given up.
#[test]
fn an_accept_given_up_leaves_the_channel_to_the_others() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = std::rc::Rc::new(IpcListener::bind(&path.0, 4096).unwrap());
        let waits = giong::spawn({
            let listener = listener.clone();
            async move { listener.accept().await.map(drop) }
        });
        // A client whose handshake is under way: connected, nothing sent.
        let slow = StdUnixStream::connect(&path.0).unwrap();
        let mut given_up = Box::pin(listener.accept());
        // Until the connection is accepted and its handshake waits.
        for _ in 0..50 {
            sleep(Duration::from_millis(1)).await;
            let polled = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(given_up.as_mut().poll(cx).is_pending())
            });
            assert!(polled.await);
        }
        drop(given_up);
        // Its handshake ends now (it sends nonsense), which ends one accept.
        std::io::Write::write_all(&mut &slow, b"nonsense").unwrap();
        let err = timeout(Duration::from_secs(4), waits)
            .await
            .expect("the handshake ended and nobody was told")
            .unwrap()
            .unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcHandshake), "{err}");
    });
}

/// An accept that is given up leaves nothing with the listener: a server
/// that gives each one a time limit makes a new one every time, and the
/// listener outlives them all.
#[test]
fn an_accept_given_up_leaves_no_waker_behind() {
    struct Nobody;
    impl std::task::Wake for Nobody {
        fn wake(self: std::sync::Arc<Self>) {}
    }
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let task = std::sync::Arc::new(Nobody);
        let waker = std::task::Waker::from(task.clone());
        let mut accepts: Vec<_> = (0..3).map(|_| Box::pin(listener.accept())).collect();
        for accept in &mut accepts {
            let mut cx = std::task::Context::from_waker(&waker);
            assert!(accept.as_mut().poll(&mut cx).is_pending());
        }
        drop((accepts, waker));
        assert_eq!(std::sync::Arc::strong_count(&task), 1);
    });
}

/// Waits until the listener at `path` has taken `n` connections out of its
/// backlog (the kernel shows those as connected, 03, and one that still
/// waits as connecting, 02).
async fn accepted(path: &SockPath, n: usize) {
    let path = path.0.to_str().unwrap();
    let taken = async {
        loop {
            let sockets = std::fs::read_to_string("/proc/net/unix").unwrap();
            let connected = |l: &&str| l.ends_with(path) && l.split(' ').any(|f| f == "03");
            if sockets.lines().filter(connected).count() == n {
                return;
            }
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(Duration::from_secs(4), taken)
        .await
        .expect("the connection was not accepted");
}

/// An accept takes connections while handshakes of others are under way. The
/// one that a new connection wakes is the one that looks for it, whoever
/// took the ones before, and whoever has given up since.
#[test]
fn an_accept_given_up_leaves_the_next_connection_to_the_others() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = std::rc::Rc::new(IpcListener::bind(&path.0, 4096).unwrap());
        let first = giong::spawn({
            let listener = listener.clone();
            async move { listener.accept().await.map(drop) }
        });
        giong::yield_now().await;
        let other = giong::spawn({
            let listener = listener.clone();
            async move { listener.accept().await.map(drop) }
        });
        giong::yield_now().await;
        // Two clients that say nothing: accepted, their handshakes wait.
        let _silent = StdUnixStream::connect(&path.0).unwrap();
        accepted(&path, 1).await;
        let _silent_too = StdUnixStream::connect(&path.0).unwrap();
        accepted(&path, 2).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        // The next one's handshake ends at once (it sends nonsense).
        let next = StdUnixStream::connect(&path.0).unwrap();
        std::io::Write::write_all(&mut &next, b"nonsense").unwrap();
        // Well before the 5 seconds the silent ones are given.
        let err = timeout(Duration::from_secs(4), other)
            .await
            .expect("a client connected and nobody was told")
            .unwrap()
            .unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcHandshake), "{err}");
    });
}

/// While 64 handshakes are under way no accept looks for a connection. Each
/// that was woken for one meanwhile looks again when there is room, not only
/// the first: it may be the one that is left.
#[test]
fn accepts_that_found_no_room_for_a_handshake_look_again() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = std::rc::Rc::new(IpcListener::bind(&path.0, 4096).unwrap());
        let mut accepts = std::collections::VecDeque::new();
        for _ in 0..4 {
            let listener = listener.clone();
            accepts.push_back(giong::spawn(
                async move { listener.accept().await.map(drop) },
            ));
            giong::yield_now().await;
        }
        // Clients that say nothing, as many as there are handshakes at once,
        // and one more: that one waits in the backlog.
        let mut silent = Vec::new();
        for n in 1..=64 {
            silent.push(StdUnixStream::connect(&path.0).unwrap());
            accepted(&path, n).await;
        }
        silent.push(StdUnixStream::connect(&path.0).unwrap());
        sleep(Duration::from_millis(5)).await;
        // One goes, which ends an accept; the one in the backlog takes its
        // place. Then another goes: now there is room.
        for left in [64, 63] {
            drop(silent.remove(0));
            let ended = timeout(Duration::from_secs(4), accepts.pop_front().unwrap()).await;
            assert!(ended.unwrap().unwrap().is_err());
            accepted(&path, left).await;
        }
        for _ in 0..4 {
            giong::yield_now().await;
        }
        let given_up = accepts.pop_front().unwrap();
        given_up.abort();
        assert!(given_up.await.unwrap_err().is_cancelled());
        let next = StdUnixStream::connect(&path.0).unwrap();
        std::io::Write::write_all(&mut &next, b"nonsense").unwrap();
        let err = timeout(Duration::from_secs(4), accepts.pop_front().unwrap())
            .await
            .expect("a client connected and nobody was told")
            .unwrap()
            .unwrap_err();
        assert_eq!(code(&err), Some(Code::IpcHandshake), "{err}");
    });
}

/// The same with two handshakes that end together: each ends one accept.
#[test]
fn handshakes_that_end_together_end_an_accept_each() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = std::rc::Rc::new(IpcListener::bind(&path.0, 4096).unwrap());
        let accepts: Vec<_> = (0..8)
            .map(|_| {
                let listener = listener.clone();
                giong::spawn(async move { listener.accept().await.map(drop) })
            })
            .collect();
        let clients: Vec<_> = (0..8)
            .map(|_| StdUnixStream::connect(&path.0).unwrap())
            .collect();
        sleep(Duration::from_millis(50)).await;
        for mut c in &clients {
            std::io::Write::write_all(&mut c, b"nonsense").unwrap();
        }
        for accept in accepts {
            timeout(Duration::from_secs(4), accept)
                .await
                .expect("a handshake ended and nobody was told")
                .unwrap()
                .unwrap_err();
        }
    });
}

/// Whichever `accept` took the connection, its handshake is there for all of
/// them, and not in the budget of that one's task. With the tenant's one I/O
/// slot taken it could not read, and a client that had sent its part at once
/// was refused after 5 seconds, beside an accept with nothing in its way.
#[test]
fn a_handshake_does_not_wait_for_the_budget_of_the_accept_that_took_it() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = std::rc::Rc::new(IpcListener::bind(&path.0, 4096).unwrap());
        let tenant = Budget::new("tenant", Limits::new().io(1));
        let (full, _unread) = UnixStream::pair().unwrap();
        #[allow(clippy::async_yields_async)]
        let busy = tenant.spawn({
            let listener = listener.clone();
            async move {
                let mut write = pin!(full.write_all(vec![0; 8 << 20]));
                let mut accept = pin!(listener.accept());
                poll_fn(|cx| {
                    assert!(write.as_mut().poll(cx).is_pending());
                    accept.as_mut().poll(cx)
                })
                .await
                .map(drop)
            }
        });
        let busy = busy.await;
        // It waits first, so the first connection is its to take.
        while tenant.stats().io.used == 0 {
            giong::yield_now().await;
        }
        let other = giong::spawn(async move { listener.accept().await.map(drop) });
        giong::yield_now().await;
        for _ in 0..2 {
            ipc::connect(&path.0, 4096).await.unwrap();
        }
        busy.await.unwrap().unwrap();
        other.await.unwrap().unwrap();
        // Nor is it one of the tenant's tasks.
        assert_eq!(tenant.stats().tasks.peak, 1);
    });
}

#[test]
fn dropping_the_listener_ends_the_handshakes_under_way() {
    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 4096).unwrap();
        let mut silent = StdUnixStream::connect(&path.0).unwrap();
        // The handshake starts, and goes on after the accept is given up.
        assert!(timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err());
        drop(listener);
        silent.set_nonblocking(true).unwrap();
        let mut b = [0u8; 1];
        let closed = async {
            loop {
                match std::io::Read::read(&mut silent, &mut b) {
                    Ok(n) => return n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        sleep(Duration::from_millis(10)).await
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        };
        // Well before the 5 seconds a silent client is given.
        assert_eq!(timeout(Duration::from_secs(2), closed).await.unwrap(), 0);
    });
}

// ------------------------------------------------- descriptors and exec

/// The child half of the close-on-exec test: accepts one channel, then
/// fails if a descriptor it opened would be inherited by an exec'd program.
/// In a process of its own, so that no other test's descriptors are in the
/// list.
#[test]
#[ignore = "run by a_new_channel_leaks_no_descriptor_into_exec in a child process"]
fn child_lists_inheritable_descriptors() {
    let Ok(path) = std::env::var("GIONG_IPC_CLOEXEC_PATH") else {
        return;
    };
    // Descriptors this process was started with (a CI runner hands some
    // down) are not the channel's: only the ones opened since count.
    let before = inheritable_descriptors();
    giong::block_on(async move {
        let listener = IpcListener::bind(&path, 4096).unwrap();
        let client = giong::spawn(async move { ipc::connect(&path, 4096).await });
        let accepted = listener.accept().await.unwrap();
        let connected = client.await.unwrap().unwrap();
        let open: Vec<RawFd> = inheritable_descriptors()
            .into_iter()
            .filter(|fd| !before.contains(fd))
            .collect();
        drop((accepted, connected));
        assert!(open.is_empty(), "inherited by exec: {open:?}");
    });
}

/// The descriptors past stdio that an exec'd program would inherit.
fn inheritable_descriptors() -> Vec<RawFd> {
    let mut open = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
        let fd: RawFd = entry
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        // SAFETY: F_GETFD only reads the flags; a closed descriptor (the
        // directory's own) returns -1.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd > 2 && flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            open.push(fd);
        }
    }
    open
}

/// `true` if io_uring works here (it is blocked in a container, for
/// instance). Where CI says it must work (`GIONG_TEST_EXPECT_DRIVER=io_uring`),
/// not working is a failure instead of a reason to test epoll only.
fn io_uring_available() -> bool {
    let res = giong::Builder::new()
        .driver(giong::DriverKind::IoUring)
        .block_on(async {});
    if let Err(e) = &res {
        assert_ne!(
            std::env::var("GIONG_TEST_EXPECT_DRIVER").as_deref(),
            Ok("io_uring"),
            "io_uring must work here, but: {e}"
        );
    }
    res.is_ok()
}

#[test]
fn a_new_channel_leaks_no_descriptor_into_exec() {
    for driver in ["io_uring", "epoll"] {
        if driver == "io_uring" && !io_uring_available() {
            continue;
        }
        let path = SockPath::new();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "child_lists_inheritable_descriptors",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("GIONG_IPC_CLOEXEC_PATH", &path.0)
            .env("GIONG_DRIVER", driver)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{driver}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A receiver whose wait began inside a scope with a deadline keeps working
/// after the scope: the watch on the peer's socket, which the receiver keeps
/// in flight across calls, was linked to that deadline on io_uring, and the
/// kernel cancelling it there read as the peer having gone away.
#[test]
fn a_wait_cut_by_a_scope_deadline_leaves_the_channel_usable() {
    use giong::task::Scope;

    let path = SockPath::new();
    giong::block_on(async {
        let listener = IpcListener::bind(&path.0, 1 << 16).unwrap();
        let server = giong::spawn(async move { listener.accept().await.unwrap() });
        let (_client_tx, mut client_rx) = ipc::connect(&path.0, 4096).await.unwrap();
        let (mut server_tx, _server_rx) = server.await.unwrap();

        // Nothing comes within the deadline.
        let cut = Scope::with_timeout(Duration::from_millis(30))
            .run(async {
                let _ = client_rx.recv().await?;
                Ok(())
            })
            .await;
        assert_eq!(cut.unwrap_err().kind(), io::ErrorKind::TimedOut);

        // One that comes in time, then the old deadline passes.
        let quick = Scope::with_timeout(Duration::from_millis(30));
        let got = quick
            .run(async {
                server_tx.send(b"in time").await?;
                let msg = client_rx.recv().await?.expect("a message");
                Ok(msg.to_vec())
            })
            .await
            .unwrap();
        assert_eq!(got, b"in time");
        // A recv that waits past both deadlines, with nothing coming yet.
        let late = timeout(Duration::from_millis(100), client_rx.recv())
            .await
            .map(|r| r.map(|m| m.map(|m| m.to_vec())));
        assert!(late.is_err(), "nothing was sent: {late:?}");

        server_tx.send(b"later").await.unwrap();
        let msg = timeout(Duration::from_secs(5), client_rx.recv())
            .await
            .expect("the message")
            .expect("the peer is still there")
            .expect("a message");
        assert_eq!(&*msg, b"later");
    });
}

/// How many mappings of an IPC channel this process has.
fn channel_mappings() -> usize {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines().filter(|l| l.contains("giong-ipc")).count()
}

/// The child half of the next test, alone in its process: the limit on open
/// files is the whole process's.
#[test]
#[ignore = "run by a_connect_out_of_descriptors_unmaps_its_memory in a child process"]
fn child_connects_out_of_descriptors() {
    if std::env::var_os("GIONG_IPC_NO_DESCRIPTORS").is_none() {
        return;
    }
    let path = SockPath::new();
    giong::block_on(async {
        let _listener = IpcListener::bind(&path.0, 4096).unwrap();
        // Room for the socket and the memory, and for some of the eventfds.
        for spare in 0..8u64 {
            // SAFETY: opens a descriptor, whose number is the lowest free
            // one, and closes it.
            let next = unsafe {
                let fd = libc::dup(0);
                libc::close(fd);
                fd as u64
            };
            let mut lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: valid pointers to a `rlimit`.
            unsafe {
                assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
                let low = libc::rlimit {
                    rlim_cur: next + spare,
                    ..lim
                };
                assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &low), 0);
            }
            let res = timeout(Duration::from_millis(100), ipc::connect(&path.0, 4096)).await;
            // SAFETY: as above.
            unsafe { assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &lim), 0) };
            println!("{spare} spare descriptors: {res:?}");
            drop(res);
            assert_eq!(channel_mappings(), 0, "with {spare} spare descriptors");
        }
    });
}

#[test]
fn a_connect_out_of_descriptors_unmaps_its_memory() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_connects_out_of_descriptors",
            "--ignored",
            "--nocapture",
        ])
        .env("GIONG_IPC_NO_DESCRIPTORS", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    // The case it is about came up: the eventfds, not the socket, failed.
    assert!(text.contains("code: 24"), "{text}");
}
