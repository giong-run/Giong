//! `dbench <level> <file>...`: decompression only, giong-flate against
//! miniz_oxide on miniz's stream, runs alternated, best of each.
use std::time::{Duration, Instant};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let level: u8 = a[1].parse().unwrap();
    let runs: usize = std::env::var("RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let (mut tb, mut to, mut tm) = (0usize, 0f64, 0f64);
    for path in &a[2..] {
        let data = std::fs::read(path).unwrap();
        let p = miniz_oxide::deflate::compress_to_vec(&data, level);
        let (mut ours, mut theirs) = (Duration::MAX, Duration::MAX);
        for _ in 0..runs {
            let t = Instant::now();
            let o = giong_flate::inflate(&p, data.len()).unwrap();
            ours = ours.min(t.elapsed());
            assert!(o.len() == data.len());
            let t = Instant::now();
            let m = miniz_oxide::inflate::decompress_to_vec_with_limit(&p, data.len()).unwrap();
            theirs = theirs.min(t.elapsed());
            assert!(m.len() == data.len());
        }
        let mb = |d: Duration| data.len() as f64 / d.as_secs_f64() / 1e6;
        println!(
            "{}\t{:.0}\t{:.0}\t{:.2}x",
            path.rsplit('/').next().unwrap(),
            mb(ours),
            mb(theirs),
            mb(ours) / mb(theirs)
        );
        tb += data.len();
        to += ours.as_secs_f64();
        tm += theirs.as_secs_f64();
    }
    println!(
        "all\t{:.0}\t{:.0}\t{:.2}x",
        tb as f64 / to / 1e6,
        tb as f64 / tm / 1e6,
        tm / to
    );
}
