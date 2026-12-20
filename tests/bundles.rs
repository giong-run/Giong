//! Receive bundles (`Builder::recv_bundles`, `IoUringFeature::RecvBundles`):
//! a stream receive that takes several packed buffers in one completion.
//! Every test also passes where the kernel has no bundles (the option is
//! then ignored), so the suite runs everywhere; on Linux 6.18 and newer with
//! io_uring, they run with bundles in use.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::net::{Shutdown, SocketAddr};
use std::time::Duration;

use giong::net::{TcpListener, TcpStream};
use giong::time::sleep;
use giong::{DriverKind, IoUringFeature};

fn kernel_version() -> (u32, u32) {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut parts = release.trim().split(|c: char| !c.is_ascii_digit());
    let major = parts.next().unwrap().parse().unwrap();
    let minor = parts.next().unwrap().parse().unwrap();
    (major, minor)
}

fn runtime() -> giong::Builder {
    giong::Builder::new().recv_bundles(true)
}

fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    (l, addr)
}

/// Deterministic payload, different per stream.
fn payload(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) ^ seed.wrapping_mul(40_503)) as u8)
        .collect()
}

/// Reads with `recv` until the end of the stream.
async fn recv_all(s: &TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let got = s.recv().await.unwrap();
        if got.is_empty() {
            return out;
        }
        out.extend_from_slice(&got);
    }
}

fn bundles_expected() -> bool {
    kernel_version() >= (6, 18)
        && std::env::var_os("GIONG_IO_URING_OFF").is_none()
        && std::env::var("GIONG_DRIVER").as_deref() != Ok("epoll")
        && std::env::var_os("GIONG_RING_TIER").is_none()
}

/// The feature is listed where it is in use: asked for, on io_uring with
/// packed buffers, Linux 6.18 or newer. Never without asking.
#[test]
fn bundles_are_used_only_when_asked_for() {
    let plain = giong::Builder::new()
        .block_on(async { giong::driver_choice() })
        .unwrap();
    if std::env::var_os("GIONG_IO_URING_ON").is_none() {
        assert!(
            !plain
                .io_uring_features
                .contains(&IoUringFeature::RecvBundles),
            "{plain}"
        );
    }
    let asked = runtime()
        .block_on(async { giong::driver_choice() })
        .unwrap();
    let on = asked
        .io_uring_features
        .contains(&IoUringFeature::RecvBundles);
    if asked.kind != DriverKind::IoUring {
        assert!(!on, "{asked}");
        return;
    }
    if !asked
        .io_uring_features
        .contains(&IoUringFeature::PackedBuffers)
    {
        assert!(!on, "{asked}");
    }
    if bundles_expected() {
        assert!(on, "{asked}");
        assert!(asked.to_string().contains("recv-bundles"), "{asked}");
    }
}

/// Eight streams of 8 MiB, written in pieces of every size from 1 byte to
/// 256 KiB, arrive intact and in order through `recv`.
#[test]
fn bundled_streams_arrive_intact() {
    const STREAMS: u32 = 8;
    const LEN: usize = 8 * 1024 * 1024;
    let (l, addr) = listener();
    let writers: Vec<_> = (0..STREAMS)
        .map(|seed| {
            std::thread::spawn(move || {
                let mut s = std::net::TcpStream::connect(addr).unwrap();
                let data = payload(LEN, seed);
                let mut at = 0;
                let mut step = 1;
                while at < LEN {
                    let end = (at + step).min(LEN);
                    s.write_all(&data[at..end]).unwrap();
                    at = end;
                    step = if step >= 256 * 1024 { 1 } else { step * 3 + 1 };
                }
                s.shutdown(Shutdown::Write).unwrap();
                // Say which stream this is: the first byte back.
                s
            })
        })
        .collect();
    runtime()
        .block_on(async move {
            let mut tasks = Vec::new();
            for _ in 0..STREAMS {
                let s = l.accept().await.unwrap();
                tasks.push(giong::spawn(async move { recv_all(&s).await }));
            }
            let mut seen = Vec::new();
            for t in tasks {
                let got = t.await.unwrap();
                assert_eq!(got.len(), LEN);
                let seed = (0..STREAMS)
                    .find(|&seed| got[..64] == payload(64, seed)[..])
                    .expect("a stream's first bytes match one of the writers");
                assert!(got == payload(LEN, seed), "stream {seed} differs");
                seen.push(seed);
            }
            seen.sort();
            assert_eq!(seen, (0..STREAMS).collect::<Vec<_>>());
            sleep(Duration::from_millis(20)).await;
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
        })
        .unwrap();
    for w in writers {
        drop(w.join().unwrap());
    }
}

/// With a small pool, a reader that falls behind while another stream keeps
/// the pool busy still gets every byte in order: pieces of a bundle it did
/// not read in time move to the heap, as single receives' pieces do.
#[test]
fn a_slow_reader_of_bundles_gets_every_byte_with_a_small_pool() {
    const LEN: usize = 4 * 1024 * 1024;
    let (l, addr) = listener();
    let writers: Vec<_> = (0..2u32)
        .map(|seed| {
            std::thread::spawn(move || {
                let mut s = std::net::TcpStream::connect(addr).unwrap();
                s.write_all(&payload(LEN, 100 + seed)).unwrap();
                s.shutdown(Shutdown::Write).unwrap();
                s
            })
        })
        .collect();
    giong::Builder::new()
        .recv_bundles(true)
        .recv_buffers(16, 4096)
        .block_on(async move {
            let a = l.accept().await.unwrap();
            let b = l.accept().await.unwrap();
            let fast = giong::spawn(async move { recv_all(&a).await });
            let slow = giong::spawn(async move {
                let mut out = Vec::new();
                loop {
                    let got = b.recv().await.unwrap();
                    if got.is_empty() {
                        return out;
                    }
                    out.extend_from_slice(&got);
                    drop(got);
                    // Falls behind: a turn of the event loop between pieces.
                    giong::yield_now().await;
                    giong::yield_now().await;
                }
            });
            let x = fast.await.unwrap();
            let y = slow.await.unwrap();
            for got in [x, y] {
                assert_eq!(got.len(), LEN);
                assert!(
                    got == payload(LEN, 100) || got == payload(LEN, 101),
                    "a stream differs"
                );
            }
            sleep(Duration::from_millis(20)).await;
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
        })
        .unwrap();
    for w in writers {
        drop(w.join().unwrap());
    }
}

/// A stream dropped with bundled pieces still queued gives every buffer
/// back to the pool.
#[test]
fn dropping_a_stream_with_queued_bundles_frees_its_buffers() {
    let (l, addr) = listener();
    let writer = std::thread::spawn(move || {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        // Until the reader goes away.
        let chunk = payload(256 * 1024, 7);
        while s.write_all(&chunk).is_ok() {}
    });
    runtime()
        .block_on(async move {
            let s = l.accept().await.unwrap();
            // Start the multishot receive, then let data pile up unread.
            assert!(!s.recv().await.unwrap().is_empty());
            sleep(Duration::from_millis(50)).await;
            drop((s, l));
            sleep(Duration::from_millis(50)).await;
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.tracked_ops, 0, "{stats:?}");
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
        })
        .unwrap();
    writer.join().unwrap();
}

/// A stream that takes each message's head with `recv` and its large body
/// with `recv_into`, as an HTTP server does with uploads, gets every byte in
/// order: `recv_into` stops the bundle, hands out what it had taken first,
/// then reads the rest of the body itself; the next `recv` starts again.
#[test]
fn recv_into_after_bundles_keeps_every_byte_in_order() {
    const MESSAGES: u32 = 200;
    const HEAD: usize = 16;
    const BODY: usize = 64 * 1024;
    let (l, addr) = listener();
    let writer = std::thread::spawn(move || {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        let mut ack = [0u8; 1];
        for seed in 0..MESSAGES {
            let mut msg = payload(HEAD, seed);
            msg.extend_from_slice(&payload(BODY, seed + 1_000));
            // One write: head and body reach the socket together, so a
            // bundle can take all of it before the reader asks for the body.
            s.write_all(&msg).unwrap();
            std::io::Read::read_exact(&mut s, &mut ack).unwrap();
            assert_eq!(ack[0], seed as u8);
        }
        s.shutdown(Shutdown::Write).unwrap();
    });
    runtime()
        .block_on(async move {
            let s = l.accept().await.unwrap();
            let mut pending: Vec<u8> = Vec::new();
            for seed in 0..MESSAGES {
                while pending.len() < HEAD {
                    let got = s.recv().await.unwrap();
                    assert!(!got.is_empty(), "message {seed}: the stream ended early");
                    pending.extend_from_slice(&got);
                }
                while pending.len() < HEAD + BODY {
                    pending.reserve(HEAD + BODY - pending.len());
                    let (res, buf) = s.recv_into(std::mem::take(&mut pending)).await;
                    pending = buf;
                    assert!(res.unwrap() > 0, "message {seed}: the stream ended early");
                }
                let rest = pending.split_off(HEAD + BODY);
                assert!(
                    pending[..HEAD] == payload(HEAD, seed)[..],
                    "message {seed}: head"
                );
                assert!(
                    pending[HEAD..] == payload(BODY, seed + 1_000)[..],
                    "message {seed}: body"
                );
                pending = rest;
                let (res, _) = s.write_all(vec![seed as u8]).await;
                res.unwrap();
            }
            assert!(pending.is_empty());
            assert!(s.recv().await.unwrap().is_empty());
            sleep(Duration::from_millis(20)).await;
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
        })
        .unwrap();
    writer.join().unwrap();
}

/// CVE-2026-99264 (Linux, fixed in 6.12.115, 6.18.60 and 7.2.14): a receive
/// retried inside the kernel on a buffer group shared with other receives.
/// Only a stream receive with `MSG_WAITALL` is retried there (`io_net_retry`
/// in `io_uring/net.c`), and giong sets that flag nowhere: its receives
/// that select a buffer pass no flags at all. The version gate on bundles
/// (`has_recv_bundles`) counts on it, so the flag must not come into this
/// crate's code without a gate of its own.
#[test]
fn no_receive_asks_the_kernel_to_wait_for_all() {
    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    if !src.is_dir() {
        // The kernel jobs run the built test in a VM without the sources.
        return;
    }
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 20, "{} source files found", files.len());
    let mut found = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for (i, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if code.contains("WAITALL") {
                found.push(format!("{}:{}: {}", file.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "MSG_WAITALL in the runtime's code: a receive with it is retried in the \
         kernel, the path of CVE-2026-99264; see `has_recv_bundles` in \
         src/driver/uring.rs before adding it:\n{}",
        found.join("\n")
    );
}
