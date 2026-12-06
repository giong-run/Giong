//! `dbench <level> <file>...`: decompression only of one stream (miniz_oxide's at
//! `level`, or libdeflate's with SOURCE=libdeflate): giong-flate, miniz_oxide and
//! libdeflate, runs alternated, the fastest of RUNS (15) of each. Every decoder
//! allocates its output, as a caller without the size would (libdeflate is told the
//! size, which it needs).
use std::time::{Duration, Instant};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let level: u8 = a[1].parse().unwrap();
    let runs: usize = std::env::var("RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let source = std::env::var("SOURCE").unwrap_or_else(|_| "miniz_oxide".into());
    let mut ld = libdeflater::Decompressor::new();
    let (mut tb, mut to, mut tm, mut tl) = (0usize, 0f64, 0f64, 0f64);
    println!("file\tgiong_MBps\tminiz_MBps\tlibdeflate_MBps\tgiong/miniz\tgiong/libdeflate");
    for path in &a[2..] {
        let data = std::fs::read(path).unwrap();
        let p = if source == "libdeflate" {
            let mut c = libdeflater::Compressor::new(
                libdeflater::CompressionLvl::new(level.into()).unwrap(),
            );
            let mut out = vec![0; c.deflate_compress_bound(data.len())];
            let n = c.deflate_compress(&data, &mut out).unwrap();
            out.truncate(n);
            out
        } else {
            miniz_oxide::deflate::compress_to_vec(&data, level)
        };
        let (mut ours, mut theirs, mut lib) = (Duration::MAX, Duration::MAX, Duration::MAX);
        for _ in 0..runs {
            let t = Instant::now();
            let o = giong_flate::inflate(&p, data.len()).unwrap();
            ours = ours.min(t.elapsed());
            assert!(o == data);
            drop(o);
            let t = Instant::now();
            let m = miniz_oxide::inflate::decompress_to_vec_with_limit(&p, data.len()).unwrap();
            theirs = theirs.min(t.elapsed());
            assert!(m.len() == data.len());
            drop(m);
            let t = Instant::now();
            let mut l = vec![0u8; data.len()];
            let n = ld.deflate_decompress(&p, &mut l).unwrap();
            lib = lib.min(t.elapsed());
            assert!(n == data.len());
        }
        let mb = |d: Duration| data.len() as f64 / d.as_secs_f64() / 1e6;
        println!(
            "{}\t{:.0}\t{:.0}\t{:.0}\t{:.2}x\t{:.2}x",
            path.rsplit('/').next().unwrap(),
            mb(ours),
            mb(theirs),
            mb(lib),
            mb(ours) / mb(theirs),
            mb(ours) / mb(lib)
        );
        tb += data.len();
        to += ours.as_secs_f64();
        tm += theirs.as_secs_f64();
        tl += lib.as_secs_f64();
    }
    println!(
        "all\t{:.0}\t{:.0}\t{:.0}\t{:.2}x\t{:.2}x",
        tb as f64 / to / 1e6,
        tb as f64 / tm / 1e6,
        tb as f64 / tl / 1e6,
        tm / to,
        tl / to
    );
}
