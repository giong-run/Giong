//! CPU-bound paths of the giong command, built with the release profile at
//! several opt-levels: SHA-256 (src/sha256.rs, `giong image` layers, `giong db`
//! checksums) and giong-json parsing of cargo's JSON messages (what
//! `giong dev`/`giong check` read on every build) and writing.
#[path = "../../../../../../giong-cli/src/sha256.rs"]
#[allow(dead_code)]
mod sha256;
use std::time::Instant;

fn main() {
    let mut a = std::env::args().skip(1);
    let what = a.next().unwrap();
    let file = a.next().unwrap();
    let data = std::fs::read(&file).unwrap();
    let t = Instant::now();
    match what.as_str() {
        "sha" => {
            let mut x = 0u8;
            for _ in 0..5 { x ^= sha256::digest(&data)[0]; }
            std::hint::black_box(x);
            let mb = data.len() as f64 * 5.0 / 1e6;
            println!("sha256 {:.1} MB/s", mb / t.elapsed().as_secs_f64());
        }
        "json" => {
            let text = String::from_utf8(data).unwrap();
            let mut n = 0usize;
            let mut bytes = 0usize;
            for _ in 0..20 {
                for line in text.lines() {
                    if let Ok(v) = giong_json::parse(line) {
                        n += 1;
                        bytes += v.to_string().len();
                    }
                }
            }
            std::hint::black_box((n, bytes));
            let mb = text.len() as f64 * 20.0 / 1e6;
            println!("json parse+write {:.1} MB/s", mb / t.elapsed().as_secs_f64());
        }
        _ => panic!(),
    }
}
