//! `cbench <levels> <file>...`: compression alone, giong-flate against
//! libdeflate at the same level (comma-separated levels), runs alternated,
//! the fastest of RUNS (5): size and MB/s per file, then the totals (bytes
//! out over bytes in, and bytes in over the summed time). Every stream of
//! giong-flate is decoded back.
use std::time::{Duration, Instant};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let levels: Vec<u8> = a[1].split(',').map(|l| l.parse().unwrap()).collect();
    let runs: usize = std::env::var("RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    println!(
        "level\tfile\tgiong_ratio\tlibdeflate_ratio\tgiong_MBps\tlibdeflate_MBps\tgiong/libdeflate"
    );
    for &level in &levels {
        let (mut tb, mut tg, mut tl, mut sg, mut sl) = (0usize, 0f64, 0f64, 0usize, 0usize);
        for path in &a[2..] {
            let data = std::fs::read(path).unwrap();
            let mut c = libdeflater::Compressor::new(
                libdeflater::CompressionLvl::new(level.into()).unwrap(),
            );
            let mut lout = vec![0; c.deflate_compress_bound(data.len())];
            let (mut ours, mut theirs) = (Duration::MAX, Duration::MAX);
            let (mut gn, mut ln) = (0, 0);
            for _ in 0..runs {
                let t = Instant::now();
                let g = giong_flate::deflate(&data, level);
                ours = ours.min(t.elapsed());
                gn = g.len();
                let t = Instant::now();
                ln = c.deflate_compress(&data, &mut lout).unwrap();
                theirs = theirs.min(t.elapsed());
            }
            let back =
                giong_flate::inflate(&giong_flate::deflate(&data, level), data.len()).unwrap();
            assert!(back == data);
            let mb = |d: Duration| data.len() as f64 / d.as_secs_f64() / 1e6;
            let name = path.rsplit('/').next().unwrap();
            println!(
                "{level}\t{name}\t{:.4}\t{:.4}\t{:.1}\t{:.1}\t{:.2}x",
                gn as f64 / data.len() as f64,
                ln as f64 / data.len() as f64,
                mb(ours),
                mb(theirs),
                mb(ours) / mb(theirs)
            );
            tb += data.len();
            tg += ours.as_secs_f64();
            tl += theirs.as_secs_f64();
            sg += gn;
            sl += ln;
        }
        println!(
            "{level}\tall\t{:.4}\t{:.4}\t{:.1}\t{:.1}\t{:.2}x",
            sg as f64 / tb as f64,
            sl as f64 / tb as f64,
            tb as f64 / tg / 1e6,
            tb as f64 / tl / 1e6,
            tl / tg
        );
    }
}
