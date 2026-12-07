//! Accept rate and connect-to-first-byte latency of a listening socket,
//! for `bench/shared-accept/run.sh`.
//!
//! `shared_accept_rate MODE WORKERS SECS CLIENTS BLOCK_MS`
//! - MODE `bind`: each worker binds the port itself (its own SO_REUSEPORT
//!   socket); `shared`: every worker accepts from `from_std` duplicates of
//!   one socket (`GIONG_SHARED_ACCEPT=poll` picks the readiness path).
//! - BLOCK_MS > 0: worker 1 blocks its thread for BLOCK_MS every
//!   2 x BLOCK_MS (a handler calling `std::thread::sleep`).
//!
//! Prints one JSON line.

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args[1].clone();
    let workers: usize = args[2].parse().unwrap();
    let secs: u64 = args[3].parse().unwrap();
    let clients: usize = args[4].parse().unwrap();
    let block_ms: u64 = args[5].parse().unwrap();

    let std_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_l.local_addr().unwrap();
    let copies: Vec<Option<std::net::TcpListener>> = if mode == "shared" {
        (0..workers)
            .map(|_| Some(std_l.try_clone().unwrap()))
            .collect()
    } else {
        drop(std_l);
        (0..workers).map(|_| None).collect()
    };
    let copies = Arc::new(Mutex::new(copies));
    let up = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let up2 = up.clone();
    std::thread::spawn(move || {
        giong::Builder::new()
            .workers(workers)
            .build()
            .unwrap()
            .run(move |worker| {
                let copy = copies.lock().unwrap()[worker].take();
                let up = up2.clone();
                async move {
                    let l = match copy {
                        Some(c) => giong::net::TcpListener::from_std(c),
                        None => giong::net::TcpListener::bind(addr).unwrap(),
                    };
                    up.fetch_add(1, Ordering::SeqCst);
                    let accepting = giong::spawn(async move {
                        loop {
                            let s = l.accept().await.unwrap();
                            drop(s.write_all(vec![b'x']).await);
                        }
                    });
                    if worker == 1 && block_ms > 0 {
                        loop {
                            giong::time::sleep(Duration::from_millis(block_ms)).await;
                            std::thread::sleep(Duration::from_millis(block_ms));
                        }
                    }
                    drop(accepting.await);
                }
            })
            .unwrap();
    });
    while up.load(Ordering::SeqCst) < workers {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(200));

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..clients {
        let stop = stop.clone();
        handles.push(std::thread::spawn(move || client(addr, &stop)));
    }
    std::thread::sleep(Duration::from_secs(secs));
    stop.store(true, Ordering::SeqCst);
    let mut lat: Vec<u32> = Vec::new();
    let mut failed = 0u64;
    for h in handles {
        let (l, f) = h.join().unwrap();
        lat.extend(l);
        failed += f;
    }
    lat.sort_unstable();
    let q = |p: f64| {
        if lat.is_empty() {
            0
        } else {
            lat[((lat.len() as f64 - 1.0) * p) as usize]
        }
    };
    println!(
        "{{\"mode\":\"{mode}\",\"poll\":{},\"driver\":\"{}\",\"workers\":{workers},\"clients\":{clients},\"block_ms\":{block_ms},\"conns_per_s\":{:.0},\"p50_us\":{},\"p99_us\":{},\"p999_us\":{},\"max_us\":{},\"failed\":{failed}}}",
        std::env::var("GIONG_SHARED_ACCEPT").is_ok_and(|v| v == "poll"),
        std::env::var("GIONG_DRIVER").unwrap_or_else(|_| "io_uring".into()),
        lat.len() as f64 / secs as f64,
        q(0.5),
        q(0.99),
        q(0.999),
        lat.last().copied().unwrap_or(0),
    );
    std::process::exit(0);
}

fn client(addr: SocketAddr, stop: &AtomicBool) -> (Vec<u32>, u64) {
    let mut lat = Vec::new();
    let mut failed = 0;
    while !stop.load(Ordering::Relaxed) {
        let t = Instant::now();
        let Ok(mut c) = TcpStream::connect(addr) else {
            failed += 1;
            continue;
        };
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = [0u8; 1];
        match c.read(&mut b) {
            Ok(1) => lat.push(t.elapsed().as_micros() as u32),
            _ => failed += 1,
        }
        // No TIME_WAIT on either side: a reset instead of a close.
        let _ = socket2::SockRef::from(&c).set_linger(Some(Duration::ZERO));
    }
    (lat, failed)
}
