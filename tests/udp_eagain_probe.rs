//! PROBE (not for merge): how macOS UDP sends behave when they get EAGAIN.
#![cfg(target_os = "macos")]

use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn kq_write(fd: i32, clear: bool) -> i32 {
    unsafe {
        let kq = libc::kqueue();
        assert!(kq >= 0);
        let mut ev: libc::kevent = std::mem::zeroed();
        ev.ident = fd as usize;
        ev.filter = libc::EVFILT_WRITE;
        ev.flags = libc::EV_ADD | if clear { libc::EV_CLEAR } else { 0 };
        let r = libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null());
        assert_eq!(r, 0);
        kq
    }
}

/// Events within `ms`: (count, data of the first, flags of the first).
fn kq_wait(kq: i32, ms: u64) -> (i32, isize, u16) {
    unsafe {
        let mut out: [libc::kevent; 4] = std::mem::zeroed();
        let ts = libc::timespec {
            tv_sec: (ms / 1000) as _,
            tv_nsec: ((ms % 1000) * 1_000_000) as _,
        };
        let n = libc::kevent(kq, std::ptr::null(), 0, out.as_mut_ptr(), 4, &ts);
        (n, out[0].data as isize, out[0].flags)
    }
}

fn nwrite(fd: i32) -> i32 {
    let mut v: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            0x1024, // SO_NWRITE
            (&mut v as *mut libc::c_int).cast(),
            &mut len,
        );
    }
    v
}

fn flood_once(size: usize, label: &str, others: usize) {
    let stop = Arc::new(AtomicBool::new(false));
    let mut helpers = Vec::new();
    for _ in 0..others {
        let stop = stop.clone();
        helpers.push(std::thread::spawn(move || {
            let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_nonblocking(true).unwrap();
            let to = sink.local_addr().unwrap();
            let buf = vec![0u8; size];
            while !stop.load(Ordering::Relaxed) {
                let _ = s.send_to(&buf, to);
            }
        }));
    }
    let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_nonblocking(true).unwrap();
    let fd = s.as_raw_fd();
    let to = sink.local_addr().unwrap();
    let kq = kq_write(fd, true);
    let first = kq_wait(kq, 0);
    let buf = vec![0u8; size];
    let (mut ok, mut again, mut nobufs, mut other) = (0u64, 0u64, 0u64, 0u64);
    let start = Instant::now();
    let mut report = String::new();
    while start.elapsed() < Duration::from_secs(2) && report.is_empty() {
        match s.send_to(&buf, to) {
            Ok(_) => ok += 1,
            Err(e) => match e.raw_os_error() {
                Some(libc::EAGAIN) => {
                    again += 1;
                    let nw = nwrite(fd);
                    let lvl = kq_write(fd, false);
                    let level = kq_wait(lvl, 0);
                    unsafe { libc::close(lvl) };
                    let t = Instant::now();
                    let edge = kq_wait(kq, 2000);
                    let edge_ms = t.elapsed().as_secs_f64() * 1e3;
                    let again_now = s.send_to(&buf, to).err().and_then(|e| e.raw_os_error());
                    let t = Instant::now();
                    let mut tries = 0;
                    let retry = loop {
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(1));
                        match s.send_to(&buf, to) {
                            Ok(_) => break format!("ok after {tries} tries"),
                            Err(e) if t.elapsed() > Duration::from_secs(3) => {
                                break format!("still {e} after 3 s")
                            }
                            Err(_) => {}
                        }
                    };
                    report = format!(
                        "EAGAIN after {ok} sends: SO_NWRITE {nw}; level-triggered write filter: \
                         {level:?}; EV_CLEAR write event within 2 s: {edge:?} after {edge_ms:.1} ms; \
                         immediate resend: {again_now:?}; 1 ms retry: {retry} ({:.1} ms)",
                        t.elapsed().as_secs_f64() * 1e3
                    );
                }
                Some(libc::ENOBUFS) => nobufs += 1,
                _ => other += 1,
            },
        }
    }
    stop.store(true, Ordering::Relaxed);
    for h in helpers {
        h.join().unwrap();
    }
    unsafe { libc::close(kq) };
    eprintln!(
        "PROBE {label} size {size} others {others}: initial write event {first:?}; ok {ok}, \
         EAGAIN {again}, ENOBUFS {nobufs}, other {other} in {:?}; {report}",
        start.elapsed()
    );
}

#[test]
#[ignore]
fn probe_1_flood_eagain() {
    for &(size, others) in &[(2, 0), (1200, 0), (60_000, 0), (2, 3), (1200, 3), (60_000, 3)] {
        for round in 0..3 {
            flood_once(size, &format!("round {round}"), others);
        }
    }
}

/// The shared-port echo of tests/udp_offload.rs while other sockets flood
/// loopback: how many replies never come.
#[test]
#[ignore]
fn probe_2_shared_port_echo_under_flood() {
    use giong::net::UdpSocket as GUdp;
    for flooders in [0usize, 3] {
        let stop = Arc::new(AtomicBool::new(false));
        let mut helpers = Vec::new();
        for _ in 0..flooders {
            let stop = stop.clone();
            helpers.push(std::thread::spawn(move || {
                let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
                let s = UdpSocket::bind("127.0.0.1:0").unwrap();
                s.set_nonblocking(true).unwrap();
                let to = sink.local_addr().unwrap();
                let buf = vec![0u8; 60_000];
                while !stop.load(Ordering::Relaxed) {
                    let _ = s.send_to(&buf, to);
                }
            }));
        }
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let received = Arc::new(AtomicUsize::new(0));
        let replied = Arc::new(AtomicUsize::new(0));
        let bound = Arc::new(AtomicUsize::new(0));
        let rt = giong::Builder::new().workers(3).build().unwrap();
        let handle = rt.handle();
        let (rx, tx, b) = (received.clone(), replied.clone(), bound.clone());
        let server = std::thread::spawn(move || {
            rt.run(move |_| {
                let (rx, tx, b) = (rx.clone(), tx.clone(), b.clone());
                async move {
                    let socket = GUdp::bind(addr).unwrap();
                    b.fetch_add(1, Ordering::SeqCst);
                    while let Some(Ok((_dg, from))) =
                        giong::until_shutdown(socket.recv_from()).await
                    {
                        rx.fetch_add(1, Ordering::SeqCst);
                        socket.send_to(vec![1u8, 2], from).await.0.unwrap();
                        tx.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
            .unwrap();
        });
        while bound.load(Ordering::SeqCst) < 3 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (mut ok, mut lost) = (0, 0);
        let mut stuck = Vec::new();
        let start = Instant::now();
        for i in 0..3000 {
            client.send_to(b"x", addr).unwrap();
            let mut buf = [0u8; 4];
            match client.recv_from(&mut buf) {
                Ok(_) => ok += 1,
                Err(_) => {
                    lost += 1;
                    stuck.push((
                        i,
                        received.load(Ordering::SeqCst),
                        replied.load(Ordering::SeqCst),
                    ));
                    if lost >= 3 {
                        break;
                    }
                }
            }
            if start.elapsed() > Duration::from_secs(40) {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for h in helpers {
            h.join().unwrap();
        }
        eprintln!(
            "PROBE echo flooders {flooders}: {ok} replies, {lost} missing in {:?}; \
             (exchange, received, answered) at each miss: {stuck:?}",
            start.elapsed()
        );
        handle.shutdown();
        drop(server);
    }
}
