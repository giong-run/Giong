//! The workloads that run inside this process: files and UDP echo, on one
//! giong worker and on Tokio's current-thread runtime. Prints
//! `local,<workload>,<runtime>,<operations per second>,<cycles>,<kernel ns>,<user ns>,,`
//! with the CPU for each operation. For files that is the whole process,
//! blocking threads included; for UDP the runtime's thread alone, since the
//! client runs in the process too (cycles only).

use std::net::{SocketAddr, UdpSocket as StdUdp};
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::GetCurrentThread;
use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;

use crate::win::Cpu;

const BLOCK: usize = 4096;
const CHUNK: usize = 65_536;
const BIG: u64 = 64 << 20;
const FILES: usize = 500;
/// Datagrams the client keeps in flight.
const WINDOW: usize = 32;

fn thread_cycles() -> u64 {
    let mut cycles = 0;
    // SAFETY: a pseudo handle; the count is a local.
    unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
    cycles
}

fn small(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("small-{}", i % FILES))
}

fn offset(rng: &mut u64) -> u64 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    (*rng % (BIG / BLOCK as u64)) * BLOCK as u64
}

fn prepare(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let big = dir.join("big");
    if std::fs::metadata(&big).map_or(0, |m| m.len()) != BIG {
        std::fs::write(&big, vec![7u8; BIG as usize]).unwrap();
    }
    for i in 0..FILES {
        if !small(dir, i).exists() {
            std::fs::write(small(dir, i), vec![i as u8; BLOCK]).unwrap();
        }
    }
    // Into the cache.
    std::fs::read(&big).unwrap();
    for i in 0..FILES {
        std::fs::read(small(dir, i)).unwrap();
    }
}

async fn giong_files(work: String, tasks: usize, ops: usize, dir: PathBuf) {
    let big = Rc::new(
        giong::fs::File::options()
            .read(true)
            .write(true)
            .open(dir.join("big"))
            .await
            .unwrap(),
    );
    let handles: Vec<_> = (0..tasks)
        .map(|t| {
            let (work, dir, big) = (work.clone(), dir.clone(), big.clone());
            giong::spawn(async move {
                let mut rng = 42 + t as u64;
                let mut buf = Vec::with_capacity(BLOCK);
                let grown = dir.join(format!("grown-{t}"));
                let file = match work.as_str() {
                    "append" => Some(giong::fs::File::create(&grown).await.unwrap()),
                    _ => None,
                };
                let mut chunk = vec![1u8; CHUNK];
                for i in 0..ops / tasks {
                    match work.as_str() {
                        "read-small" => {
                            let data = giong::fs::read(small(&dir, t * 7919 + i)).await.unwrap();
                            assert_eq!(data.len(), BLOCK);
                        }
                        "write-small" => {
                            let path = dir.join(format!("out-{t}-{}", i % 32));
                            giong::fs::write(path, vec![i as u8; BLOCK]).await.unwrap();
                        }
                        "stat" => {
                            let meta = giong::fs::metadata(small(&dir, t * 7919 + i))
                                .await
                                .unwrap();
                            assert_eq!(meta.len(), BLOCK as u64);
                        }
                        "read-at" => {
                            let (res, b) = big.read_at(buf, offset(&mut rng)).await;
                            assert_eq!(res.unwrap(), BLOCK);
                            buf = b;
                        }
                        "write-at" => {
                            buf.resize(BLOCK, 9);
                            let (res, b) = big.write_all_at(buf, offset(&mut rng)).await;
                            res.unwrap();
                            buf = b;
                        }
                        "append" => {
                            let at = (i * CHUNK) as u64;
                            let (res, b) = file.as_ref().unwrap().write_all_at(chunk, at).await;
                            res.unwrap();
                            chunk = b;
                        }
                        w => panic!("unknown workload {w}"),
                    }
                }
                if let Some(file) = file {
                    file.close().await.unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.await.unwrap();
    }
}

async fn tokio_files(work: String, tasks: usize, ops: usize, dir: PathBuf) {
    use tokio::task::{spawn_blocking, spawn_local};
    let big = Arc::new(
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(dir.join("big"))
            .unwrap(),
    );
    let handles: Vec<_> = (0..tasks)
        .map(|t| {
            let (work, dir, big) = (work.clone(), dir.clone(), big.clone());
            spawn_local(async move {
                let mut rng = 42 + t as u64;
                let mut buf = vec![9u8; BLOCK];
                let grown = dir.join(format!("grown-{t}"));
                let file = match work.as_str() {
                    "append" => Some(Arc::new(
                        tokio::fs::File::create(&grown)
                            .await
                            .unwrap()
                            .into_std()
                            .await,
                    )),
                    _ => None,
                };
                let mut chunk = vec![1u8; CHUNK];
                for i in 0..ops / tasks {
                    match work.as_str() {
                        "read-small" => {
                            let data = tokio::fs::read(small(&dir, t * 7919 + i)).await.unwrap();
                            assert_eq!(data.len(), BLOCK);
                        }
                        "write-small" => {
                            let path = dir.join(format!("out-{t}-{}", i % 32));
                            tokio::fs::write(path, vec![i as u8; BLOCK]).await.unwrap();
                        }
                        "stat" => {
                            let meta = tokio::fs::metadata(small(&dir, t * 7919 + i))
                                .await
                                .unwrap();
                            assert_eq!(meta.len(), BLOCK as u64);
                        }
                        // Tokio has no read or write at an offset: this is how
                        // it is done there.
                        "read-at" => {
                            let (file, at) = (big.clone(), offset(&mut rng));
                            buf = spawn_blocking(move || {
                                assert_eq!(file.seek_read(&mut buf, at).unwrap(), BLOCK);
                                buf
                            })
                            .await
                            .unwrap();
                        }
                        "write-at" => {
                            let (file, at) = (big.clone(), offset(&mut rng));
                            buf = spawn_blocking(move || {
                                assert_eq!(file.seek_write(&buf, at).unwrap(), BLOCK);
                                buf
                            })
                            .await
                            .unwrap();
                        }
                        "append" => {
                            let (file, at) = (file.clone().unwrap(), (i * CHUNK) as u64);
                            chunk = spawn_blocking(move || {
                                assert_eq!(file.seek_write(&chunk, at).unwrap(), CHUNK);
                                chunk
                            })
                            .await
                            .unwrap();
                        }
                        w => panic!("unknown workload {w}"),
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.await.unwrap();
    }
}

/// Sends `ops` datagrams and takes their echoes, [`WINDOW`] at a time.
fn udp_client(to: SocketAddr, ops: usize) -> Duration {
    let socket = StdUdp::bind("127.0.0.1:0").unwrap();
    socket.connect(to).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut buf = [0u8; 2048];
    let began = Instant::now();
    for _ in 0..ops / WINDOW {
        for _ in 0..WINDOW {
            socket.send(&[5; 64]).unwrap();
        }
        for _ in 0..WINDOW {
            // A datagram may be lost: the round then ends short.
            if socket.recv(&mut buf).is_err() {
                break;
            }
        }
    }
    let took = began.elapsed();
    // Ends the server.
    for _ in 0..3 {
        socket.send(b"end").unwrap();
    }
    took
}

/// The time the client took and the cycles the runtime's thread used.
fn udp(runtime: &str, ops: usize) -> (Duration, u64) {
    match runtime {
        "giong" => giong::Builder::new()
            .workers(1)
            .block_on(async move {
                let socket = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let to = socket.local_addr().unwrap();
                let client = std::thread::spawn(move || udp_client(to, ops));
                let before = thread_cycles();
                let mut reply = Vec::with_capacity(2048);
                loop {
                    let (data, from) = socket.recv_from().await.unwrap();
                    if &data[..] == b"end" {
                        break;
                    }
                    reply.clear();
                    reply.extend_from_slice(&data);
                    let (sent, back) = socket.send_to(reply, from).await;
                    sent.unwrap();
                    reply = back;
                }
                (client.join().unwrap(), thread_cycles() - before)
            })
            .unwrap(),
        _ => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let to = socket.local_addr().unwrap();
                let client = std::thread::spawn(move || udp_client(to, ops));
                let before = thread_cycles();
                let mut buf = vec![0u8; 2048];
                loop {
                    let (n, from) = socket.recv_from(&mut buf).await.unwrap();
                    if &buf[..n] == b"end" {
                        break;
                    }
                    socket.send_to(&buf[..n], from).await.unwrap();
                }
                (client.join().unwrap(), thread_cycles() - before)
            }),
    }
}

pub fn main(args: &[String]) {
    let [runtime, name, ops] = args else {
        panic!("too few arguments")
    };
    let ops: usize = ops.parse().expect("operations");
    let (took, cpu) = if name == "udp-echo" {
        let (took, cycles) = udp(runtime, ops);
        (
            took,
            Cpu {
                cycles,
                ..Cpu::default()
            },
        )
    } else {
        // `read-at-16`: 16 tasks at once.
        let (work, tasks) = name.rsplit_once('-').expect("<workload>-<tasks>");
        let (work, tasks) = (work.to_string(), tasks.parse().expect("tasks"));
        let dir = std::env::temp_dir().join("giong-bench-windows");
        prepare(&dir);
        let (before, began) = (Cpu::own(), Instant::now());
        match runtime.as_str() {
            "giong" => giong::Builder::new()
                .workers(1)
                .block_on(giong_files(work, tasks, ops, dir))
                .unwrap(),
            _ => tokio::task::LocalSet::new().block_on(
                &tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap(),
                tokio_files(work, tasks, ops, dir),
            ),
        }
        (began.elapsed(), Cpu::own().since(before))
    };
    let each = |n: u64| n as f64 / ops as f64;
    println!(
        "local,{name},{},{:.0},{:.0},{:.0},{:.0},,",
        std::env::var("NAME").unwrap_or(runtime.clone()),
        ops as f64 / took.as_secs_f64(),
        each(cpu.cycles),
        each(cpu.kernel),
        each(cpu.user),
    );
}
