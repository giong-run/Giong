//! `splice_to`: bytes moved from one stream to another, inside the kernel
//! on Linux (both drivers) and through one buffer elsewhere.

use std::net::{Shutdown, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use giong::net::{TcpListener, TcpStream, UnixStream};
use giong::time::{sleep, timeout};

fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    (l, addr)
}

/// A connected pair of TCP streams on this worker.
async fn tcp_pair() -> (TcpStream, TcpStream) {
    let (l, addr) = listener();
    let connect = giong::spawn(async move { TcpStream::connect(addr).await.unwrap() });
    let b = l.accept().await.unwrap();
    (connect.await.unwrap(), b)
}

/// Deterministic payload.
fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            (i as u32)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(seed as u32) as u8
        })
        .collect()
}

async fn read_to_end(s: &TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let (r, buf) = s.read(Vec::with_capacity(64 * 1024)).await;
        if r.unwrap() == 0 {
            return out;
        }
        out.extend_from_slice(&buf);
    }
}

fn assert_idle() {
    let stats = giong::observe::worker_stats();
    assert_eq!(stats.tracked_ops, 0, "{stats:?}");
    assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
}

/// Eight MiB through a splicing proxy arrive intact and in order, and the
/// call returns the count when the source ends.
#[test]
fn a_spliced_transfer_is_intact() {
    const LEN: usize = 8 * 1024 * 1024;
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        let writer = giong::spawn(async move {
            client.write_all(payload(LEN, 1)).await.0.unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            client
        });
        let reader = giong::spawn(async move { read_to_end(&sink).await });
        let moved = proxy_in.splice_to(&proxy_out, u64::MAX).await.unwrap();
        assert_eq!(moved, LEN as u64);
        proxy_out.shutdown(Shutdown::Write).unwrap();
        let got = reader.await.unwrap();
        assert!(got == payload(LEN, 1), "spliced bytes differ");
        drop(writer.await.unwrap());
        drop((proxy_in, proxy_out));
        sleep(Duration::from_millis(20)).await;
        assert_idle();
    });
}

/// With a limit, exactly that many bytes move; the rest stay readable on
/// the source.
#[test]
fn a_splice_stops_at_its_limit() {
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        client.write_all(payload(1000, 2)).await.0.unwrap();
        let moved = proxy_in.splice_to(&proxy_out, 100).await.unwrap();
        assert_eq!(moved, 100);
        proxy_out.shutdown(Shutdown::Write).unwrap();
        assert_eq!(read_to_end(&sink).await, payload(1000, 2)[..100]);
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(read_to_end(&proxy_in).await, payload(1000, 2)[100..]);
        assert_eq!(proxy_in.splice_to(&proxy_out, 0).await.unwrap(), 0);
    });
}

/// TCP to a Unix stream and back: either kind can be either end.
#[test]
fn a_splice_works_between_tcp_and_unix_streams() {
    const LEN: usize = 1024 * 1024;
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (unix_a, unix_b) = UnixStream::pair().unwrap();
        let (proxy_out, sink) = tcp_pair().await;
        let writer = giong::spawn(async move {
            client.write_all(payload(LEN, 3)).await.0.unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            client
        });
        let hop = giong::spawn(async move {
            let n = proxy_in.splice_to(&unix_a, u64::MAX).await.unwrap();
            unix_a.shutdown(Shutdown::Write).unwrap();
            n
        });
        let reader = giong::spawn(async move { read_to_end(&sink).await });
        assert_eq!(
            unix_b.splice_to(&proxy_out, u64::MAX).await.unwrap(),
            LEN as u64
        );
        proxy_out.shutdown(Shutdown::Write).unwrap();
        assert_eq!(hop.await.unwrap(), LEN as u64);
        assert!(reader.await.unwrap() == payload(LEN, 3));
        drop(writer.await.unwrap());
    });
}

async fn recv_exactly(s: &TcpStream, len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < len {
        let got = s.recv().await.unwrap();
        assert!(
            !got.is_empty(),
            "the stream ended after {} bytes",
            out.len()
        );
        out.extend_from_slice(&got);
    }
    out
}

/// After `recv` has read from a stream, `splice_to` first forwards what the
/// pooled receive took in ahead, in order, then splices the rest.
#[test]
fn a_splice_after_recv_forwards_what_recv_took_in() {
    const LEN: usize = 2 * 1024 * 1024;
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        client.write_all(&b"head"[..]).await.0.unwrap();
        assert_eq!(&proxy_in.recv().await.unwrap()[..], b"head");
        // The pooled receive stays armed: it takes in part of the body
        // while nobody asks for it.
        let writer = giong::spawn(async move {
            client.write_all(payload(LEN, 4)).await.0.unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            client
        });
        sleep(Duration::from_millis(20)).await;
        let reader = giong::spawn(async move { read_to_end(&sink).await });
        let moved = proxy_in.splice_to(&proxy_out, u64::MAX).await.unwrap();
        assert_eq!(moved, LEN as u64);
        proxy_out.shutdown(Shutdown::Write).unwrap();
        assert!(
            reader.await.unwrap() == payload(LEN, 4),
            "forwarded bytes differ"
        );
        drop(writer.await.unwrap());
        drop((proxy_in, proxy_out));
        sleep(Duration::from_millis(20)).await;
        assert_idle();
    });
}

/// A limit that falls inside what the pooled receive took in moves exactly
/// that many bytes; the rest comes out of the next `recv`.
#[test]
fn a_limit_inside_received_data_leaves_the_rest_for_recv() {
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        client.write_all(&b"x"[..]).await.0.unwrap();
        assert_eq!(&proxy_in.recv().await.unwrap()[..], b"x");
        client.write_all(payload(1000, 5)).await.0.unwrap();
        sleep(Duration::from_millis(20)).await;
        assert_eq!(proxy_in.splice_to(&proxy_out, 100).await.unwrap(), 100);
        proxy_out.shutdown(Shutdown::Write).unwrap();
        assert_eq!(read_to_end(&sink).await, payload(1000, 5)[..100]);
        assert_eq!(recv_exactly(&proxy_in, 900).await, payload(1000, 5)[100..]);
        // And the stream goes on as before.
        client.write_all(&b"more"[..]).await.0.unwrap();
        assert_eq!(recv_exactly(&proxy_in, 4).await, b"more");
    });
}

/// A Unix stream that has received descriptors refuses to splice, with the
/// code `recv` uses for the same reason.
#[cfg(target_os = "linux")]
#[test]
fn a_unix_stream_that_received_descriptors_refuses_to_splice() {
    use std::os::fd::AsFd;
    giong::block_on(async {
        let (a, b) = UnixStream::pair().unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        a.send_with_fds(&b"fd"[..], &[file.as_fd()])
            .await
            .0
            .unwrap();
        let (res, _) = b.recv_with_fds(Vec::with_capacity(16)).await;
        res.unwrap();
        let (proxy_out, _sink) = tcp_pair().await;
        let err = b.splice_to(&proxy_out, u64::MAX).await.unwrap_err();
        assert_eq!(
            giong::error::code(&err),
            Some(giong::error::Code::MixedReads),
            "{err}"
        );
    });
}

/// Dropping a splice that waits for data leaves no operation behind, and
/// the streams still work.
#[test]
fn dropping_a_waiting_splice_leaves_nothing_behind() {
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        let (proxy_in, proxy_out) = (Rc::new(proxy_in), Rc::new(proxy_out));
        for _ in 0..20 {
            let res = timeout(
                Duration::from_micros(300),
                proxy_in.splice_to(&*proxy_out, u64::MAX),
            )
            .await;
            assert!(res.is_err(), "nothing was sent, so it waits");
        }
        sleep(Duration::from_millis(20)).await;
        assert_idle();
        client.write_all(&b"after"[..]).await.0.unwrap();
        assert_eq!(proxy_in.splice_to(&*proxy_out, 5).await.unwrap(), 5);
        proxy_out.shutdown(Shutdown::Write).unwrap();
        assert_eq!(read_to_end(&sink).await, b"after");
    });
}

/// A splice dropped while its pipe still holds bytes (the destination is
/// full) closes that pipe: the next call, to another destination, must not
/// deliver them there.
#[test]
fn a_dropped_splice_never_leaks_its_bytes_into_the_next_call() {
    const LEN: usize = 16 * 1024 * 1024;
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, stalled_sink) = tcp_pair().await;
        let writer = giong::spawn(async move {
            // Fails once the proxy's side is closed; that is expected.
            let _ = client.write_all(payload(LEN, 6)).await.0;
            client
        });
        // Nobody reads `stalled_sink`: the splice fills its socket, then
        // waits with bytes in the pipe.
        let res = timeout(
            Duration::from_millis(300),
            proxy_in.splice_to(&proxy_out, u64::MAX),
        )
        .await;
        assert!(res.is_err(), "the sink reads nothing, so it waits");
        drop((proxy_in, proxy_out, stalled_sink));
        drop(writer.await.unwrap());

        // Another transfer on the same worker, through a pipe from the cache.
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        let writer = giong::spawn(async move {
            client.write_all(payload(256 * 1024, 7)).await.0.unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            client
        });
        let reader = giong::spawn(async move { read_to_end(&sink).await });
        let moved = proxy_in.splice_to(&proxy_out, u64::MAX).await.unwrap();
        assert_eq!(moved, 256 * 1024);
        proxy_out.shutdown(Shutdown::Write).unwrap();
        assert!(
            reader.await.unwrap() == payload(256 * 1024, 7),
            "stale bytes arrived"
        );
        drop(writer.await.unwrap());
    });
}

/// Many calls one after another reuse the worker's pipes: the process ends
/// up with no more open descriptors than a few kept pipes.
#[cfg(target_os = "linux")]
#[test]
fn repeated_calls_reuse_pipes() {
    fn open_fds() -> usize {
        std::fs::read_dir("/proc/self/fd").unwrap().count()
    }
    giong::block_on(async {
        let (client, proxy_in) = tcp_pair().await;
        let (proxy_out, sink) = tcp_pair().await;
        let (client, sink) = (Rc::new(client), Rc::new(sink));
        let mut before = None;
        for i in 0..200 {
            let c = client.clone();
            let writer = giong::spawn(async move {
                c.write_all(payload(64 * 1024, i as u8)).await.0.unwrap();
            });
            assert_eq!(
                proxy_in.splice_to(&proxy_out, 64 * 1024).await.unwrap(),
                64 * 1024
            );
            writer.await.unwrap();
            let mut got = 0;
            while got < 64 * 1024 {
                let (r, _) = sink.read(Vec::with_capacity(64 * 1024)).await;
                got += r.unwrap();
            }
            if i == 0 {
                before = Some(open_fds());
            }
        }
        // The other tests of this file have descriptors of their own meanwhile.
        let start = std::time::Instant::now();
        while open_fds() > before.unwrap() + 2 {
            let waited = start.elapsed();
            assert!(waited < Duration::from_secs(20), "pipes were not reused");
            sleep(Duration::from_millis(10)).await;
        }
    });
}

/// CPU time of this thread.
#[cfg(target_os = "linux")]
fn cpu_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes the timespec it is given.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// A peer that has closed its sending side, as a client that has asked for
/// all it wants, and does not read: the file or the stream sent to it waits
/// without keeping a CPU busy, and arrives whole once the peer reads. So does
/// what follows a file, which leaves the socket non-blocking: the ring's own
/// sends then give up as well.
#[test]
#[cfg(target_os = "linux")]
fn a_full_peer_that_has_closed_its_side_costs_no_cpu_time() {
    const LEN: usize = 16 << 20;
    let data = payload(LEN, 9);
    let path =
        std::env::temp_dir().join(format!("giong-splice-{}-half-closed", std::process::id()));
    std::fs::write(&path, &data).unwrap();
    let on_disk = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    giong::block_on(async {
        for how in [
            "send_file",
            "write_all_vectored after send_file",
            "splice_to",
            "splice_to a Unix stream",
        ] {
            let (to, peer) = tcp_pair().await;
            peer.shutdown(Shutdown::Write).unwrap();
            let (unix, unix_peer) = UnixStream::pair().unwrap();
            unix_peer.shutdown(Shutdown::Write).unwrap();
            let (source, from) = tcp_pair().await;
            let file = giong::fs::File::from_std(on_disk.try_clone().unwrap());

            let whole = LEN as u64;
            let feed = how.starts_with("splice_to").then(|| {
                let data = data.clone();
                giong::spawn(async move { source.write_all(data).await.0 })
            });
            let rest = vec![data[1000..5000].to_vec(), data[5000..].to_vec()];
            let sending = giong::spawn(async move {
                match how {
                    "send_file" => to.send_file(&file, 0, whole).await.map(|()| whole),
                    "write_all_vectored after send_file" => {
                        to.send_file(&file, 0, 1000).await?;
                        to.write_all_vectored(rest).await.0.map(|()| whole)
                    }
                    "splice_to" => from.splice_to(&to, whole).await,
                    _ => from.splice_to(&unix, whole).await,
                }
            });
            // Until the sockets hold all they take.
            sleep(Duration::from_millis(100)).await;
            let before = cpu_time();
            sleep(Duration::from_millis(200)).await;
            let used = cpu_time() - before;
            assert!(!sending.is_finished(), "{how}: it had not to wait");
            assert!(
                used < Duration::from_millis(100),
                "{how}: {used:?} of CPU time in a wait of 200 ms"
            );

            let mut got = Vec::with_capacity(LEN);
            while got.len() < LEN {
                let buf = Vec::with_capacity(64 * 1024);
                let (n, buf) = match how {
                    "splice_to a Unix stream" => unix_peer.read(buf).await,
                    _ => peer.read(buf).await,
                };
                assert_ne!(n.unwrap(), 0, "{how}: cut after {} bytes", got.len());
                got.extend_from_slice(&buf);
            }
            assert!(got == data, "{how}");
            assert_eq!(sending.await.unwrap().unwrap(), whole);
            if let Some(feed) = feed {
                feed.await.unwrap().unwrap();
            }
        }
    });
}
