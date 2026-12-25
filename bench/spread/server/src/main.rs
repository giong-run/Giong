//! The service of bench/spread.sh: each worker with a database of its own
//! that has a slow spell, or with a handler that computes.
//!
//!   bench-spread-server <port> <workers> <spread: 0 or 1> <slow from> <slow to>
//!
//! `/db`: takes one of the worker's 4 places, for which it waits 300 ms at
//! most (`503` then), and holds it for 10 ms: what a pool of 4 connections
//! and a query of 10 ms are. `/cpu`: computes for 2 ms. Between the two
//! given seconds after the first request they take longer: 30 ms, which each
//! worker's places then cannot keep up with, and 3.2 ms, which both workers
//! together cannot.
//! Once a second it says on stdout how many requests each worker answered
//! and how many connections `Server::spread_connections` closed.

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong::sync::Semaphore;
use giong_http::{Request, Response, Server};

/// The seconds after the first request between which everything is slow.
static SLOW: OnceLock<(u64, u64)> = OnceLock::new();
static FIRST: OnceLock<Instant> = OnceLock::new();
static ANSWERED: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static CLOSED: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn now(usual: Duration, slow: Duration) -> Duration {
    let second = FIRST.get_or_init(Instant::now).elapsed().as_secs();
    let (from, to) = *SLOW.get().expect("set in main");
    if (from..to).contains(&second) {
        slow
    } else {
        usual
    }
}

async fn answer(req: Request, places: Rc<Semaphore>) -> Response {
    match req.path() {
        "/db" => {
            let wait = Duration::from_millis(300);
            let Ok(place) = giong::time::timeout(wait, places.acquire()).await else {
                return Response::new(503);
            };
            giong::time::sleep(now(Duration::from_millis(10), Duration::from_millis(30))).await;
            drop(place);
        }
        "/cpu" => {
            let long = now(Duration::from_micros(2_000), Duration::from_micros(3_200));
            let from = Instant::now();
            while from.elapsed() < long {
                std::hint::spin_loop();
            }
        }
        _ => return Response::new(404),
    }
    ANSWERED[giong::worker_id()].fetch_add(1, Relaxed);
    Response::text("done")
}

/// Keeps this worker's count of closed connections where the report reads it.
async fn watch() {
    loop {
        giong::time::sleep(Duration::from_millis(250)).await;
        let snapshot = giong::observe::snapshot();
        let closed = snapshot
            .sources
            .iter()
            .filter(|s| s.kind == "giong-http connection spreading")
            .flat_map(|s| &s.stats)
            .filter(|(name, _)| *name == "connections_closed")
            .map(|(_, n)| n)
            .sum();
        CLOSED[giong::worker_id()].store(closed, Relaxed);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args[1].parse().expect("a port");
    let workers: usize = args[2].parse().expect("a number of workers");
    let spread = args[3] == "1";
    let slow = (args[4].parse(), args[5].parse());
    SLOW.set((slow.0.expect("a second"), slow.1.expect("a second")))
        .expect("set once");
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        let all = |of: &[AtomicU64], take: bool| -> Vec<String> {
            let of = of[..workers].iter();
            of.map(|n| {
                if take {
                    n.swap(0, Relaxed)
                } else {
                    n.load(Relaxed)
                }
            })
            .map(|n| n.to_string())
            .collect()
        };
        println!(
            "{},{}",
            all(&ANSWERED, true).join(" "),
            all(&CLOSED, false).join(" ")
        );
    });
    giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .build()
        .expect("runtime")
        .run(move |_| async move {
            giong::spawn(watch());
            let places = Rc::new(Semaphore::new(4));
            let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind");
            Server::new()
                .spread_connections(spread)
                .serve(listener, move |req: Request| answer(req, places.clone()))
                .await;
        })
        .expect("run");
}
