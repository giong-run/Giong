//! Temporary probe for #504 (not to merge): can loopback connect churn make
//! Windows fail a connect with WSAENOBUFS (10055), and is it transient?
#![cfg(windows)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use socket2::{Domain, Socket, Type};

fn states() -> String {
    let out = std::process::Command::new("netstat")
        .args(["-an", "-p", "TCP"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut m = BTreeMap::<String, usize>::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() == 4 && f[0] == "TCP" {
            *m.entry(f[3].to_string()).or_default() += 1;
        }
    }
    format!("{m:?}")
}

#[derive(Clone, Copy, Debug)]
enum Connect {
    /// std: implicit bind in connect.
    Implicit,
    /// giong's way: bind 0.0.0.0:0, then connect.
    ExplicitAny,
}

fn connect(how: Connect, addr: SocketAddr) -> std::io::Result<TcpStream> {
    match how {
        Connect::Implicit => TcpStream::connect(addr),
        Connect::ExplicitAny => {
            let s = Socket::new(Domain::IPV4, Type::STREAM, None)?;
            s.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
            s.connect(&addr.into())?;
            Ok(s.into())
        }
    }
}

fn round(how: Connect, server_closes_first: bool, threads: usize, secs: u64) {
    let listeners: Vec<TcpListener> = (0..4)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let addrs: Vec<SocketAddr> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
    let stop = Arc::new(AtomicBool::new(false));
    for l in listeners {
        let stop = stop.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(mut s) = s else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 8];
                    let _ = s.read(&mut b);
                    if server_closes_first {
                        drop(s);
                    } else {
                        let _ = s.read(&mut b); // until the client closes
                    }
                });
            }
        });
    }
    let ok = Arc::new(AtomicU64::new(0));
    let errs = Arc::new(Mutex::new(BTreeMap::<i32, u64>::new()));
    let nobufs_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let end = Instant::now() + Duration::from_secs(secs);
    let start = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let (ok, errs, log, addrs) =
                (ok.clone(), errs.clone(), nobufs_log.clone(), addrs.clone());
            std::thread::spawn(move || {
                let mut i = t;
                while Instant::now() < end {
                    i += 1;
                    let addr = addrs[i % addrs.len()];
                    match connect(how, addr) {
                        Ok(mut s) => {
                            ok.fetch_add(1, Ordering::Relaxed);
                            let _ = s.write_all(b"x");
                            if server_closes_first {
                                let mut b = [0u8; 1];
                                let _ = s.read(&mut b);
                            }
                            drop(s);
                        }
                        Err(e) => {
                            let code = e.raw_os_error().unwrap_or(-1);
                            *errs.lock().unwrap().entry(code).or_default() += 1;
                            if code == 10055 {
                                let at = start.elapsed();
                                let first = Instant::now();
                                let mut tries = 0;
                                let again = loop {
                                    tries += 1;
                                    match connect(how, addr) {
                                        Ok(_) => {
                                            break format!(
                                                "ok after {tries} tries, {:?}",
                                                first.elapsed()
                                            )
                                        }
                                        Err(e) if first.elapsed() < Duration::from_secs(5) => {
                                            if tries == 1 || e.raw_os_error() != Some(10055) {
                                                // keep the first different error
                                            }
                                            std::thread::sleep(Duration::from_millis(1));
                                        }
                                        Err(e) => break format!("still failing after 5 s: {e}"),
                                    }
                                };
                                let mut log = log.lock().unwrap();
                                if log.len() < 5 {
                                    log.push(format!(
                                        "at {at:?}: 10055; retry: {again}; states then: {}",
                                        states()
                                    ));
                                }
                            }
                        }
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for a in &addrs {
        let _ = TcpStream::connect(a);
    }
    println!(
        "PROBE {how:?} server_closes_first={server_closes_first} threads={threads} {secs}s: {} connects, errors {:?}, states after {}",
        ok.load(Ordering::Relaxed),
        errs.lock().unwrap(),
        states()
    );
    for line in nobufs_log.lock().unwrap().iter() {
        println!("PROBE   {line}");
    }
}

#[test]
#[ignore]
fn probe_504() {
    println!("PROBE start states {}", states());
    for (how, first) in [
        (Connect::ExplicitAny, false),
        (Connect::Implicit, false),
        (Connect::ExplicitAny, true),
        (Connect::Implicit, true),
    ] {
        round(how, first, 32, 25);
    }
    println!("PROBE end states {}", states());
}
