//! `small`: many small bodies (JSON of 1, 8 and 64 KiB), compressed with a
//! reused compressor, as a web server does: giong-flate against
//! miniz_oxide (its raw deflate core, reused the same way) and libdeflate
//! (one reused compressor, one call per body, as giong-web's `fast-gzip`
//! does), µs per body.
use miniz_oxide::deflate::core::{
    compress_to_output, create_comp_flags_from_zip_params, CompressorOxide, TDEFLFlush,
};
use std::time::Instant;
fn body(n: usize) -> Vec<u8> {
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
    for level in [1u8, 6] {
        for n in [1024usize, 8192, 65536] {
            let data = body(n);
            let iters = (50_000_000 / n).max(200);
            let mut best_ours = f64::MAX;
            let mut best_theirs = f64::MAX;
            let mut c = giong_flate::Deflate::new(level);
            let mut out = Vec::with_capacity(n);
            let mut m = Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(
                i32::from(level),
                -15,
                0,
            )));
            let mut best_ld = f64::MAX;
            let mut ld = libdeflater::Compressor::new(
                libdeflater::CompressionLvl::new(i32::from(level)).unwrap(),
            );
            let mut ld_out = vec![0u8; ld.deflate_compress_bound(n)];
            let (mut so, mut sm, mut sl) = (0, 0, 0);
            for _ in 0..5 {
                let t = Instant::now();
                for _ in 0..iters {
                    out.clear();
                    c.reset();
                    c.compress(&data, true, &mut out);
                }
                so = out.len();
                best_ours = best_ours.min(t.elapsed().as_secs_f64() / iters as f64 * 1e6);
                let t = Instant::now();
                for _ in 0..iters {
                    out.clear();
                    m.reset();
                    let (_, _) = compress_to_output(&mut m, &data, TDEFLFlush::Finish, |b| {
                        out.extend_from_slice(b);
                        true
                    });
                }
                sm = out.len();
                best_theirs = best_theirs.min(t.elapsed().as_secs_f64() / iters as f64 * 1e6);
                let t = Instant::now();
                for _ in 0..iters {
                    sl = ld.deflate_compress(&data, &mut ld_out).unwrap();
                }
                best_ld = best_ld.min(t.elapsed().as_secs_f64() / iters as f64 * 1e6);
            }
            println!("level {level} {n} B: giong-flate {best_ours:.2} µs ({so} B), miniz_oxide {best_theirs:.2} µs ({sm} B), libdeflate {best_ld:.2} µs ({sl} B)");
        }
    }
}
