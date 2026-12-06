//! `crcb`: CRC-32 (gzip) and Adler-32 (zlib) throughput, giong-flate's
//! `Crc32`/`Adler32` against libdeflate's, over buffers of 64 B to 16 MiB.
//! GB/s, the fastest of RUNS (15) rounds of at least 64 MiB each. The
//! buffers start ALIGN bytes past a 64-byte line (default: wherever the
//! allocator put them).
use std::hint::black_box;
use std::time::{Duration, Instant};

fn best(runs: usize, iters: usize, mut f: impl FnMut()) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..runs {
        let t = Instant::now();
        for _ in 0..iters {
            f();
        }
        best = best.min(t.elapsed());
    }
    best
}

fn main() {
    let runs: usize = std::env::var("RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let data: Vec<u8> = (0..1u32 << 24)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let off = std::env::var("ALIGN")
        .ok()
        .map(|a| {
            let a: usize = a.parse().unwrap();
            (a + 64 - data.as_ptr() as usize % 64) % 64
        })
        .unwrap_or(0);
    eprintln!(
        "buffer start: {} bytes past a 64-byte line",
        (data.as_ptr() as usize + off) % 64
    );
    let data = &data[off..];
    println!("checksum\tsize\tgiong_GBps\tlibdeflate_GBps\tgiong/libdeflate");
    for n in [
        64usize,
        1024,
        2048,
        4096,
        16 << 10,
        1 << 20,
        (16 << 20) - 64,
    ] {
        let buf = &data[..n];
        let iters = ((64 << 20) / n).max(1);
        let gb = |d: Duration| (n * iters) as f64 / d.as_secs_f64() / 1e9;
        let mut c = giong_flate::Crc32::new();
        c.update(buf);
        assert_eq!(c.value(), libdeflater::crc32(buf));
        let ours = best(runs, iters, || {
            let mut c = giong_flate::Crc32::new();
            c.update(black_box(buf));
            black_box(c.value());
        });
        let theirs = best(runs, iters, || {
            black_box(libdeflater::crc32(black_box(buf)));
        });
        println!(
            "crc32\t{n}\t{:.2}\t{:.2}\t{:.2}x",
            gb(ours),
            gb(theirs),
            gb(ours) / gb(theirs)
        );
        let mut a = giong_flate::Adler32::new();
        a.update(buf);
        assert_eq!(a.value(), libdeflater::adler32(buf));
        let ours = best(runs, iters, || {
            let mut a = giong_flate::Adler32::new();
            a.update(black_box(buf));
            black_box(a.value());
        });
        let theirs = best(runs, iters, || {
            black_box(libdeflater::adler32(black_box(buf)));
        });
        println!(
            "adler32\t{n}\t{:.2}\t{:.2}\t{:.2}x",
            gb(ours),
            gb(theirs),
            gb(ours) / gb(theirs)
        );
    }
}
