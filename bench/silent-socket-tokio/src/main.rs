//! bench/silent-socket on Tokio, for comparison: tasks that give up waiting
//! on a socket nobody sends to (`recv_from`) or a listener nobody connects
//! to (`accept`), in waves. One thread (`current_thread` and a `LocalSet`),
//! as giong's one worker.
//!
//! ```sh
//! cd bench/silent-socket-tokio && cargo run --release -- recv_from
//! ```
//!
//! Arguments and output as bench/silent-socket: `recv_from` (default),
//! `accept` or `served`, then the waves (default 10) and the tasks of a
//! wave (default 20000); a line of `wave,rss_kib,seconds` after each wave
//! and `end` when the runtime has shut down.
//!
//! Results: bench/results/waits-given-up/.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, UdpSocket};
use tokio::time::timeout;

const WAIT_MS: u64 = 5;

/// Resident memory in KiB (Linux; 0 elsewhere).
fn rss_kib() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
            line.split_whitespace().nth(1)?.parse().ok()
        })
        .unwrap_or(0)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let what = args.next().unwrap_or_else(|| "recv_from".into());
    assert!(
        matches!(what.as_str(), "recv_from" | "accept" | "served"),
        "usage: bench-silent-socket-tokio [recv_from|accept|served] [waves] [tasks]"
    );
    let accept = what == "accept";
    let waves: usize = args.next().map_or(10, |v| v.parse().expect("waves"));
    let tasks: usize = args.next().map_or(20_000, |v| v.parse().expect("tasks"));
    let start = Instant::now();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        if what == "served" {
            return served(waves, tasks, start).await;
        }
        let socket = Rc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let listener = Rc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let wait = Duration::from_millis(WAIT_MS);
        println!("wave,rss_kib,seconds");
        println!("0,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
        for wave in 1..=waves {
            let waiting: Vec<_> = (0..tasks)
                .map(|_| {
                    let (socket, listener) = (socket.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        // What a request holds while it waits for its answer.
                        let request = [0u8; 512];
                        let gave_up = if accept {
                            timeout(wait, listener.accept()).await.is_err()
                        } else {
                            let mut answer = vec![0u8; 512];
                            timeout(wait, socket.recv_from(&mut answer)).await.is_err()
                        };
                        std::hint::black_box(&request);
                        gave_up
                    })
                })
                .collect();
            for task in waiting {
                assert!(task.await.unwrap(), "nobody sends: every wait is given up");
            }
            println!("{wave},{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
        }
    });
    drop(rt);
    println!("end,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
}

/// Datagrams of one burst: fewer than a socket's receive buffer holds.
const BURST: usize = 64;
const BURSTS: usize = 1_000;

/// `receivers` tasks take what is sent to one socket.
async fn served(waves: usize, receivers: usize, start: Instant) {
    let socket = Rc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = socket.local_addr().unwrap();
    let received = Rc::new(Cell::new(0usize));
    for _ in 0..receivers {
        let (socket, received) = (socket.clone(), received.clone());
        tokio::task::spawn_local(async move {
            let mut datagram = [0u8; 2048];
            loop {
                socket.recv_from(&mut datagram).await.unwrap();
                received.set(received.get() + 1);
            }
        });
    }
    // Sent with plain system calls, so that only receiving is the runtime's.
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    println!("wave,rss_kib,seconds");
    println!("0,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
    for wave in 1..=waves {
        for _ in 0..BURSTS {
            let all = received.get() + BURST;
            for _ in 0..BURST {
                sender.send_to(&[0; 64], addr).unwrap();
            }
            while received.get() < all {
                tokio::task::yield_now().await;
            }
        }
        println!("{wave},{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
    }
}
