//! How long after its deadline a timer fires, in microseconds: the lateness
//! of `sleep` in a loop for a few durations, and of a 3 ms `timeout` while 64
//! other tasks keep the worker busy with 50 µs sleeps. One worker. Prints the
//! median, p99, p99.9 and maximum of each, and how many fired early (never
//! more than zero: a timer never fires before its deadline).
//!
//! ```sh
//! cd bench/timer-lateness && cargo run --release
//! ```
//!
//! Results: bench/results/turn-clock/.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Microseconds since `deadline`, negative if it has not come.
fn late(deadline: Instant) -> f64 {
    let now = Instant::now();
    if now >= deadline {
        (now - deadline).as_secs_f64() * 1e6
    } else {
        -((deadline - now).as_secs_f64() * 1e6)
    }
}

fn report(name: &str, mut v: Vec<f64>) {
    v.sort_by(|a, b| a.total_cmp(b));
    let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    let early = v.iter().filter(|x| **x < 0.0).count();
    println!(
        "{name:<28} n={:<6} p50={:8.1} p99={:8.1} p99.9={:8.1} max={:8.1} early={early}",
        v.len(),
        at(0.5),
        at(0.99),
        at(0.999),
        v[v.len() - 1]
    );
}

fn main() {
    giong::Builder::new()
        .workers(1)
        .block_on(async {
            let loops = [
                (Duration::from_micros(100), 5000),
                (Duration::from_millis(1), 3000),
                (Duration::from_micros(2500), 1500),
                (Duration::from_millis(20), 200),
            ];
            for (d, n) in loops {
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    let s = giong::time::sleep(d);
                    let deadline = s.deadline();
                    s.await;
                    v.push(late(deadline));
                }
                report(&format!("sleep {d:?}"), v);
            }
            let stop = Rc::new(Cell::new(false));
            let busy: Vec<_> = (0..64)
                .map(|_| {
                    let stop = stop.clone();
                    giong::spawn(async move {
                        while !stop.get() {
                            giong::time::sleep(Duration::from_micros(50)).await;
                        }
                    })
                })
                .collect();
            let mut v = Vec::new();
            for _ in 0..600 {
                let t =
                    giong::time::timeout(Duration::from_millis(3), std::future::pending::<()>());
                let deadline = t.deadline();
                let _ = t.await;
                v.push(late(deadline));
            }
            stop.set(true);
            for task in busy {
                let _ = task.await;
            }
            report("timeout 3ms, 64 busy tasks", v);
        })
        .expect("a runtime");
}
