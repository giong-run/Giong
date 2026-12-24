//! What bench/macos.py runs beside the HTTP servers of the other benches:
//!
//!   bench-macos udp-server <giong|tokio> <workers> <port>
//!   bench-macos udp-client <port> <sockets> <seconds>
//!   bench-macos churn <port> <threads> <seconds>
//!   bench-macos files <giong|tokio|std> <what> <tasks> <operations> <dir>
//!
//! <what> is one of: read (4 KiB of an open file), read64k (64 KiB of it), paced (a
//! read, then 200 µs of sleep), open (open, read and close a 4 KiB file).
//!
//! The clients are plain blocking threads, so that they use none of the
//! runtimes they measure, and print one number: how many answers came.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Echo tasks per worker, on the worker's socket.
const ECHO_TASKS: usize = 16;
const BLOCK: usize = 4096;
/// 4 KiB files, and blocks of the big file.
const FILES: usize = 1000;
const BLOCKS: u64 = 16384;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or_else(|| usage());
    let num = |i: usize| arg(i).parse::<usize>().unwrap_or_else(|_| usage());
    match arg(0) {
        "udp-server" => match arg(1) {
            "giong" => giong_udp(num(2), num(3) as u16),
            "tokio" => tokio_udp(num(2), num(3) as u16),
            _ => usage(),
        },
        "udp-client" => udp_client(num(1) as u16, num(2), num(3) as u64),
        "churn" => churn(num(1) as u16, num(2), num(3) as u64),
        "files" => files(arg(1), What::from(arg(2)), num(3), num(4), PathBuf::from(arg(5))),
        _ => usage(),
    }
}

fn usage() -> ! {
    eprintln!("usage: see bench/macos/src/main.rs");
    std::process::exit(2)
}

fn giong_udp(workers: usize, port: u16) {
    let echo = |s: Rc<giong::net::UdpSocket>| async move {
        let mut v = Vec::with_capacity(2048);
        loop {
            let Ok((d, from)) = s.recv_from().await else { continue };
            v.clear();
            v.extend_from_slice(&d);
            drop(d);
            v = s.send_to(v, from).await.1;
        }
    };
    let runtime = giong::Builder::new().workers(workers).build().unwrap();
    let served = runtime.run(move |_| async move {
        let s = Rc::new(giong::net::UdpSocket::bind(("127.0.0.1", port)).unwrap());
        for _ in 1..ECHO_TASKS {
            drop(giong::spawn(echo(s.clone())));
        }
        echo(s).await
    });
    served.unwrap();
}

fn tokio_udp(workers: usize, port: u16) {
    let rt = match workers {
        1 => tokio::runtime::Builder::new_current_thread().enable_io().build(),
        n => tokio::runtime::Builder::new_multi_thread().worker_threads(n).enable_io().build(),
    };
    rt.unwrap().block_on(async {
        let s = Arc::new(tokio::net::UdpSocket::bind(("127.0.0.1", port)).await.unwrap());
        let echoes: Vec<_> = (0..ECHO_TASKS * workers)
            .map(|_| {
                let s = s.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, from)) = s.recv_from(&mut buf).await else { continue };
                        let _ = s.send_to(&buf[..n], from).await;
                    }
                })
            })
            .collect();
        for echo in echoes {
            echo.await.unwrap();
        }
    });
}

/// Runs `one` on `threads` threads until the time is up; the sum of what
/// they count.
fn clients(threads: usize, secs: u64, one: impl Fn(Instant) -> u64 + Send + Sync + 'static) {
    let until = Instant::now() + Duration::from_secs(secs);
    let one = Arc::new(one);
    let threads: Vec<_> = (0..threads)
        .map(|_| {
            let one = one.clone();
            std::thread::spawn(move || one(until))
        })
        .collect();
    let total: u64 = threads.into_iter().map(|t| t.join().unwrap()).sum();
    println!("{total}");
}

/// One datagram of 64 bytes at a time per socket.
fn udp_client(port: u16, sockets: usize, secs: u64) {
    clients(sockets, secs, move |until| {
        let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        s.connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let (mut buf, mut echoes) = ([7u8; 64], 0);
        while Instant::now() < until {
            for _ in 0..16 {
                let _ = s.send(&buf);
                echoes += u64::from(s.recv(&mut buf).is_ok());
            }
        }
        echoes
    });
}

/// A connection for every request. The client resets it once the answer is
/// in (`SO_LINGER` of zero), so that neither side keeps a port in TIME_WAIT
/// and the run can go on for longer than the ports last.
fn churn(port: u16, threads: usize, secs: u64) {
    clients(threads, secs, move |until| {
        let mut answers = 0;
        let mut buf = [0u8; 1024];
        while Instant::now() < until {
            let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else { continue };
            let now = libc::linger { l_onoff: 1, l_linger: 0 };
            // SAFETY: the option's value is a valid `linger` of that size.
            unsafe {
                let size = std::mem::size_of_val(&now) as u32;
                let value = (&now as *const libc::linger).cast();
                libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, value, size);
            }
            if s.write_all(b"GET /json HTTP/1.1\r\nHost: x\r\n\r\n").is_ok() {
                answers += u64::from(matches!(s.read(&mut buf), Ok(n) if n > 0));
            }
        }
        answers
    });
}

fn small(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("f{}", i % FILES))
}

/// A block of the big file, a different one each time.
fn block(i: usize, len: usize) -> u64 {
    let last = BLOCKS - (len / BLOCK) as u64 + 1;
    (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) % last * BLOCK as u64
}

/// What the file bench does over and over.
#[derive(Clone, Copy)]
struct What {
    open: bool,
    /// Bytes a read asks for.
    len: usize,
    /// How long a task sleeps after each.
    pause: Option<Duration>,
}

impl What {
    fn from(name: &str) -> Self {
        let read = What { open: false, len: BLOCK, pause: None };
        match name {
            "read" => read,
            "read64k" => What { len: 16 * BLOCK, ..read },
            "paced" => What { pause: Some(Duration::from_micros(200)), ..read },
            "open" => What { open: true, ..read },
            _ => usage(),
        }
    }
}

fn files(runtime: &str, what: What, tasks: usize, ops: usize, dir: PathBuf) {
    if !dir.join("big").exists() {
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..FILES {
            std::fs::write(small(&dir, i), [1u8; BLOCK]).unwrap();
        }
        std::fs::write(dir.join("big"), vec![1u8; BLOCK * BLOCKS as usize]).unwrap();
    }
    let What { open, len, pause } = what;
    // Into the cache: this measures the runtime, not the disk.
    std::fs::read(dir.join("big")).unwrap();
    let start = Instant::now();
    match runtime {
        "std" => {
            let big = std::fs::File::open(dir.join("big")).unwrap();
            let mut buf = vec![0u8; len];
            for i in 0..ops {
                if open {
                    assert_eq!(std::fs::read(small(&dir, i)).unwrap().len(), BLOCK);
                } else {
                    assert_eq!(big.read_at(&mut buf, block(i, len)).unwrap(), len);
                }
                if let Some(pause) = pause {
                    std::thread::sleep(pause);
                }
            }
        }
        "giong" => giong::block_on(async move {
            let big = Rc::new(giong::fs::File::open(dir.join("big")).await.unwrap());
            let all: Vec<_> = (0..tasks)
                .map(|t| {
                    let (big, dir) = (big.clone(), dir.clone());
                    giong::spawn(async move {
                        let mut buf = Vec::with_capacity(len);
                        for i in 0..ops / tasks {
                            let i = t * 7919 + i;
                            if open {
                                let read = giong::fs::read(small(&dir, i)).await.unwrap();
                                assert_eq!(read.len(), BLOCK);
                            } else {
                                let (res, b) = big.read_at(buf, block(i, len)).await;
                                assert_eq!(res.unwrap(), len);
                                buf = b;
                            }
                            if let Some(pause) = pause {
                                giong::time::sleep(pause).await;
                            }
                        }
                    })
                })
                .collect();
            for task in all {
                task.await.unwrap();
            }
        }),
        "tokio" => {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let big = Arc::new(std::fs::File::open(dir.join("big")).unwrap());
                let all: Vec<_> = (0..tasks)
                    .map(|t| {
                        let (big, dir) = (big.clone(), dir.clone());
                        tokio::task::spawn_local(async move {
                            let mut buf = vec![0u8; len];
                            for i in 0..ops / tasks {
                                let i = t * 7919 + i;
                                if open {
                                    let read = tokio::fs::read(small(&dir, i)).await.unwrap();
                                    assert_eq!(read.len(), BLOCK);
                                } else {
                                    // The usual positional read on Tokio.
                                    let file = big.clone();
                                    let read = tokio::task::spawn_blocking(move || {
                                        assert_eq!(file.read_at(&mut buf, block(i, len)).unwrap(), len);
                                        buf
                                    });
                                    buf = read.await.unwrap();
                                }
                                if let Some(pause) = pause {
                                    tokio::time::sleep(pause).await;
                                }
                            }
                        })
                    })
                    .collect();
                for task in all {
                    task.await.unwrap();
                }
            });
        }
        _ => usage(),
    }
    println!("{:.0}", ops as f64 / start.elapsed().as_secs_f64());
}
