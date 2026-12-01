//! A worker under load that hands CPU-heavy jobs (hashing, image resizing,
//! compression) to `spawn_blocking`, the way a service does, with workers
//! pinned (the default).
//!
//! One worker runs a busy task (fixed slices of work, yielding between
//! slices) while JOBS blocking jobs of fixed work run one after another.
//! Reported: how long the jobs took, and how many slices the worker got
//! through in that time. Before giong started its own threads on every CPU,
//! the blocking threads stayed on the pinned worker's CPU and took turns
//! with it (bench/helper-cpus.sh).
use std::cell::Cell;
use std::hint::black_box;
use std::rc::Rc;
use std::time::Instant;

/// A slice of work: about 20 µs.
fn slice(seed: u64) -> u64 {
    let mut x = seed;
    for _ in 0..20_000 {
        x = black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407));
    }
    x
}

const JOBS: u32 = 20;
/// Slices in one blocking job: about 50 ms.
const JOB: u64 = 2_500;

fn main() {
    giong::Builder::new()
        .workers(1)
        .build()
        .unwrap()
        .run(|_| async {
            let done = Rc::new(Cell::new(false));
            let slices = Rc::new(Cell::new(0u64));
            let busy = {
                let (done, slices) = (done.clone(), slices.clone());
                giong::spawn(async move {
                    let mut x = 1;
                    while !done.get() {
                        x = slice(x);
                        slices.set(slices.get() + 1);
                        giong::yield_now().await;
                    }
                    black_box(x);
                })
            };
            // Warm up: start the blocking thread.
            giong::spawn_blocking(|| slice(1)).await.unwrap();
            let start = Instant::now();
            let before = slices.get();
            for i in 0..JOBS {
                giong::spawn_blocking(move || (0..JOB).fold(u64::from(i), |x, _| slice(x)))
                    .await
                    .unwrap();
            }
            let took = start.elapsed();
            let worker = slices.get() - before;
            done.set(true);
            let _ = busy.await;
            // The worker alone would get through `took` / 20 µs slices.
            let alone = {
                let t = Instant::now();
                let mut x = 1;
                for _ in 0..2_000 {
                    x = slice(x);
                }
                black_box(x);
                t.elapsed() / 2_000
            };
            let possible = took.as_secs_f64() / alone.as_secs_f64();
            println!(
                "RESULT {JOBS} jobs of {:.0} ms each took {:.0} ms ({:.0} ms alone); worker got through {:.0}% of its slices",
                alone.as_secs_f64() * JOB as f64 * 1e3,
                took.as_secs_f64() * 1e3,
                alone.as_secs_f64() * (JOB * u64::from(JOBS)) as f64 * 1e3,
                100.0 * worker as f64 / possible,
            );
        })
        .unwrap();
}
