//! `flate-bench <file>...`: for each file, each library and level, the
//! compressed size and the compression and decompression speed (MB/s of
//! uncompressed data, the best of several runs).

use std::time::{Duration, Instant};

/// Runs `f` until it has run at least `min` times and for `budget`, and
/// gives the fastest run.
fn best<T>(budget: Duration, min: usize, mut f: impl FnMut() -> T) -> (Duration, T) {
    let start = Instant::now();
    let mut fastest = Duration::MAX;
    let mut runs = 0;
    let mut last = None;
    while runs < min || start.elapsed() < budget {
        let t = Instant::now();
        let v = f();
        fastest = fastest.min(t.elapsed());
        last = Some(v);
        runs += 1;
    }
    (fastest, last.expect("ran once"))
}

fn mbs(bytes: usize, d: Duration) -> f64 {
    bytes as f64 / d.as_secs_f64() / 1e6
}

fn main() {
    let budget = Duration::from_millis(
        std::env::var("BUDGET_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1500),
    );
    // LEVELS="1 6": only those levels; LIBS="giong-flate miniz_oxide": only those.
    let levels: Vec<u8> = std::env::var("LEVELS")
        .map(|s| {
            s.split_whitespace()
                .map(|l| l.parse().expect("a level"))
                .collect()
        })
        .unwrap_or_else(|_| vec![1, 6, 9]);
    let libs =
        std::env::var("LIBS").unwrap_or_else(|_| "giong-flate miniz_oxide libdeflate".into());
    let on = |lib: &str| libs.split_whitespace().any(|l| l == lib);
    println!("file\tbytes\tlib\tlevel\tcompressed\tratio\tcompress_MBps\tdecompress_MBps");
    for path in std::env::args().skip(1) {
        let data = std::fs::read(&path).expect("read the file");
        let name = std::path::Path::new(&path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for &level in &levels {
            // giong-flate
            if on("giong-flate") {
                let (ct, packed) = best(budget, 3, || giong_flate::deflate(&data, level));
                let (dt, back) = best(budget, 3, || {
                    giong_flate::inflate(&packed, data.len()).unwrap()
                });
                assert!(back == data, "giong-flate round trip");
                let miniz_reads = miniz_oxide::inflate::decompress_to_vec(&packed).unwrap();
                assert!(miniz_reads == data, "miniz reads giong-flate's stream");
                row(
                    &name,
                    data.len(),
                    "giong-flate",
                    level,
                    packed.len(),
                    ct,
                    dt,
                );
            }

            // miniz_oxide
            if on("miniz_oxide") {
                let (ct, packed) = best(budget, 3, || {
                    miniz_oxide::deflate::compress_to_vec(&data, level)
                });
                let (dt, back) = best(budget, 3, || {
                    miniz_oxide::inflate::decompress_to_vec_with_limit(&packed, data.len()).unwrap()
                });
                assert!(back == data);
                let ours = giong_flate::inflate(&packed, data.len()).unwrap();
                assert!(ours == data, "giong-flate reads miniz's stream");
                row(
                    &name,
                    data.len(),
                    "miniz_oxide",
                    level,
                    packed.len(),
                    ct,
                    dt,
                );
            }

            // libdeflate
            if on("libdeflate") {
                let mut c = libdeflater::Compressor::new(
                    libdeflater::CompressionLvl::new(i32::from(level)).unwrap(),
                );
                let mut buf = vec![0u8; c.deflate_compress_bound(data.len())];
                let (ct, n) = best(budget, 3, || c.deflate_compress(&data, &mut buf).unwrap());
                let packed = buf[..n].to_vec();
                let mut d = libdeflater::Decompressor::new();
                let mut out = vec![0u8; data.len()];
                let (dt, _) = best(budget, 3, || {
                    d.deflate_decompress(&packed, &mut out).unwrap()
                });
                assert!(out == data);
                row(&name, data.len(), "libdeflate", level, packed.len(), ct, dt);
            }
        }
    }
}

fn row(name: &str, len: usize, lib: &str, level: u8, packed: usize, ct: Duration, dt: Duration) {
    println!(
        "{name}\t{len}\t{lib}\t{level}\t{packed}\t{:.4}\t{:.1}\t{:.1}",
        packed as f64 / len as f64,
        mbs(len, ct),
        mbs(len, dt)
    );
}
