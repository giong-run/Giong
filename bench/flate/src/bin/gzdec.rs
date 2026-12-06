//! `gzdec [corpus dir]`: gzip bodies decompressed whole, as an HTTP client
//! or server takes a request or response body: giong-flate's
//! `gzip::decompress` against libdeflate's `gzip_decompress` (told the size
//! from the gzip trailer, which it needs). Bodies of 1, 8 and 64 KiB and
//! 1 MiB: JSON, and slices of four Silesia files, made by libdeflate at
//! level 6. µs per body, the fastest of 5 rounds.
use std::time::Instant;
fn json(n: usize) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0u64;
    while v.len() < n {
        v.extend_from_slice(format!("{{\"id\":{i},\"name\":\"user{}\",\"email\":\"u{}@example.com\",\"active\":{},\"score\":{}}},", i * 7919 % 1000, i * 31 % 977, i % 3 == 0, i * 13 % 101).as_bytes());
        i += 1;
    }
    v.truncate(n);
    v
}
fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "silesia".into());
    let mut corpora: Vec<(String, Vec<u8>)> = vec![("json".into(), json(1 << 20))];
    for f in ["dickens", "mozilla", "x-ray", "xml"] {
        if let Ok(d) = std::fs::read(format!("{dir}/{f}")) {
            corpora.push((f.into(), d[d.len() / 3..].to_vec()));
        }
    }
    println!("corpus\tsize\tgzip_bytes\tgiong_us\tlibdeflate_us\tgiong/libdeflate");
    let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
    let mut d = libdeflater::Decompressor::new();
    for (name, all) in &corpora {
        for n in [1024usize, 8192, 65536, 1 << 20] {
            let data = &all[..n];
            let mut gz = vec![0; c.gzip_compress_bound(n)];
            let k = c.gzip_compress(data, &mut gz).unwrap();
            gz.truncate(k);
            let iters = (100_000_000 / n).clamp(20, 100_000);
            let (mut ours, mut theirs) = (f64::MAX, f64::MAX);
            for _ in 0..5 {
                let t = Instant::now();
                for _ in 0..iters {
                    let o = giong_flate::gzip::decompress(&gz, 1 << 30).unwrap();
                    assert_eq!(o.len(), n);
                }
                ours = ours.min(t.elapsed().as_secs_f64() / iters as f64 * 1e6);
                let t = Instant::now();
                for _ in 0..iters {
                    let size = u32::from_le_bytes(gz[gz.len() - 4..].try_into().unwrap()) as usize;
                    let mut o = vec![0u8; size];
                    let m = d.gzip_decompress(&gz, &mut o).unwrap();
                    assert_eq!(m, n);
                }
                theirs = theirs.min(t.elapsed().as_secs_f64() / iters as f64 * 1e6);
            }
            println!(
                "{name}\t{n}\t{k}\t{ours:.2}\t{theirs:.2}\t{:.2}x",
                ours / theirs
            );
        }
    }
}
