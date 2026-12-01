//! One worker serves `/` and `/panic` (a handler that panics). A client loops
//! on `/` over one keep-alive connection and notes its slowest request in a
//! window around each panic; another client asks for `/panic` 5 times.
//! HOOK=1 installs giong::observe::install_panic_hook; run it with
//! RUST_BACKTRACE=1. See bench/panic-hook.sh.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_http::{Request, Response, Server};

async fn handle(req: Request) -> Response {
    match req.path() {
        "/panic" => deep(20),
        _ => Response::text("ok\n"),
    }
}

#[inline(never)]
fn deep(n: u32) -> Response {
    if n == 0 {
        panic!("handler panicked");
    }
    let r = deep(n - 1);
    std::hint::black_box(&r);
    r
}

fn get(s: &mut TcpStream, path: &str) -> Duration {
    let t = Instant::now();
    write!(s, "GET {path} HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
    let mut buf = [0u8; 4096];
    let mut got = Vec::new();
    loop {
        let n = s.read(&mut buf).unwrap();
        assert!(n > 0, "closed");
        got.extend_from_slice(&buf[..n]);
        if let Some(h) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&got[..h]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse().unwrap())
                .unwrap_or(0);
            if got.len() >= h + 4 + len {
                break;
            }
        }
    }
    t.elapsed()
}

fn main() {
    if std::env::var_os("HOOK").is_some() {
        giong::observe::install_panic_hook();
    }
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    std::thread::spawn(move || {
        giong::Builder::new()
            .workers(1)
            .build()
            .unwrap()
            .run(move |_| async move {
                let l = TcpListener::bind(addr).unwrap();
                Server::new().serve(l, handle).await;
            })
            .unwrap();
    });
    std::thread::sleep(Duration::from_millis(300));
    let stop = Arc::new(AtomicBool::new(false));
    let worst = Arc::new(AtomicU64::new(0));
    let looper = {
        let (stop, worst) = (stop.clone(), worst.clone());
        std::thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_nodelay(true).unwrap();
            while !stop.load(Ordering::Relaxed) {
                let d = get(&mut s, "/").as_micros() as u64;
                worst.fetch_max(d, Ordering::Relaxed);
            }
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    worst.store(0, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(250));
    eprintln!("RESULT no panic: worst request {:.2} ms", worst.load(Ordering::Relaxed) as f64 / 1e3);
    for i in 0..5 {
        worst.store(0, Ordering::Relaxed);
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        let d = get(&mut s, "/panic");
        std::thread::sleep(Duration::from_millis(150));
        let w = worst.load(Ordering::Relaxed);
        eprintln!("RESULT panic {i}: 500 after {:.2} ms, worst other request {:.2} ms", d.as_secs_f64() * 1e3, w as f64 / 1e3);
        std::thread::sleep(Duration::from_millis(100));
    }
    stop.store(true, Ordering::Relaxed);
    looper.join().unwrap();
}
