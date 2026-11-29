//! Spawn bursts: `burst` tasks spawned one after another, then all awaited,
//! `rounds` times, on one worker, with the system allocator (glibc's malloc on
//! Linux; no global allocator of the benchmark's own, unlike bench/instr).
//!
//!     bench-spawn-burst <rounds> <burst>
//!
//! Each task's future holds 128 bytes, about what a small handler or a
//! fan-out of requests keeps, and returns at once. A burst larger than the
//! allocator's per-thread cache (seven blocks of a size in glibc) is where a
//! spawn used to fall to malloc's slow path; bench/spawn-burst.sh measures
//! bursts of 1, 8, 64 and 1024.

fn main() {
    let mut args = std::env::args().skip(1);
    let rounds: usize = args.next().map_or(2000, |s| s.parse().expect("rounds"));
    let burst: usize = args.next().map_or(64, |s| s.parse().expect("burst"));
    let sum = giong::Builder::new()
        .workers(1)
        .block_on(async move {
            let mut handles = Vec::with_capacity(burst);
            let mut sum = 0u64;
            for r in 0..rounds {
                for i in 0..burst {
                    let pad = [r as u8; 128];
                    handles.push(giong::spawn(async move { pad[i % 128] as u64 + i as u64 }));
                }
                for h in handles.drain(..) {
                    sum += h.await.expect("the task returned");
                }
            }
            sum
        })
        .expect("runtime");
    println!("{sum}");
}
