//! Tasks that give up waiting on a socket nobody sends to: an upstream that
//! is down, and one task for each request that waits for its answer on a
//! shared UDP socket, under a timeout. Or a listener nobody connects to,
//! with `accept` in place of the receive.
//!
//! Each wave starts `TASKS` tasks that wait `WAIT_MS` and give up, and ends
//! when all have. Prints the process's resident memory and the time after
//! each wave: both must stay level, since nothing is left of a wave when
//! it is over. The last line, `end`, is printed when the runtime has shut
//! down: the time between it and the last wave is what the worker took to
//! end. One worker; the driver is the runtime's choice (`GIONG_DRIVER=epoll`
//! for the other one on Linux).
//!
//! ```sh
//! cd bench/silent-socket && cargo run --release -- recv_from
//! cd bench/silent-socket && GIONG_DRIVER=epoll cargo run --release -- read_from
//! ```
//!
//! Arguments: `recv_from` (default), `read_from` or `accept`, then the
//! waves (default 10) and the tasks of a wave (default 20000).
//!
//! `served` is the other side of the same list, a socket that is not
//! silent: `tasks` tasks receive from one socket in a loop, and each wave
//! sends them 1,000 bursts of 64 datagrams, the next burst when the last
//! one was received. What a datagram costs with that many tasks waiting
//! for it.
//!
//! Results: bench/results/waits-given-up/.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::net::{TcpListener, UdpSocket};
use giong::time::timeout;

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
    let waves: usize = args.next().map_or(10, |v| v.parse().expect("waves"));
    let tasks: usize = args.next().map_or(20_000, |v| v.parse().expect("tasks"));
    assert!(
        matches!(
            what.as_str(),
            "recv_from" | "read_from" | "accept" | "served"
        ),
        "the first argument is recv_from, read_from, accept or served"
    );
    let start = Instant::now();
    if what == "served" {
        giong::block_on(served(waves, tasks, start));
        println!("end,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
        return;
    }
    giong::block_on(async move {
        let socket = Rc::new(UdpSocket::bind("127.0.0.1:0").expect("bind"));
        let listener = Rc::new(TcpListener::bind("127.0.0.1:0").expect("bind"));
        let wait = Duration::from_millis(WAIT_MS);
        println!("wave,rss_kib,seconds");
        println!("0,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
        for wave in 1..=waves {
            let waiting: Vec<_> = (0..tasks)
                .map(|_| {
                    let (socket, listener, what) = (socket.clone(), listener.clone(), what.clone());
                    giong::spawn(async move {
                        // What a request holds while it waits for its answer.
                        let request = [0u8; 512];
                        let gave_up = match what.as_str() {
                            "recv_from" => timeout(wait, socket.recv_from()).await.is_err(),
                            "read_from" => {
                                let buf = Vec::with_capacity(512);
                                timeout(wait, socket.read_from(buf)).await.is_err()
                            }
                            _ => timeout(wait, listener.accept()).await.is_err(),
                        };
                        std::hint::black_box(&request);
                        gave_up
                    })
                })
                .collect();
            for task in waiting {
                assert!(task.await.expect("task"), "nothing is sent");
            }
            println!("{wave},{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
        }
    });
    println!("end,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
}

/// Datagrams of one burst: fewer than a socket's receive buffer holds.
const BURST: usize = 64;
const BURSTS: usize = 1_000;

/// `receivers` tasks take what is sent to one socket.
async fn served(waves: usize, receivers: usize, start: Instant) {
    let socket = Rc::new(UdpSocket::bind("127.0.0.1:0").expect("bind"));
    let addr = socket.local_addr().expect("address");
    let received = Rc::new(Cell::new(0usize));
    for _ in 0..receivers {
        let (socket, received) = (socket.clone(), received.clone());
        giong::spawn(async move {
            loop {
                socket.recv_from().await.expect("receive");
                received.set(received.get() + 1);
            }
        });
    }
    // Sent with plain system calls, so that only receiving is the runtime's.
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    println!("wave,rss_kib,seconds");
    println!("0,{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
    for wave in 1..=waves {
        for _ in 0..BURSTS {
            let all = received.get() + BURST;
            for _ in 0..BURST {
                sender.send_to(&[0; 64], addr).expect("send");
            }
            while received.get() < all {
                giong::yield_now().await;
            }
        }
        println!("{wave},{},{:.3}", rss_kib(), start.elapsed().as_secs_f64());
    }
}
