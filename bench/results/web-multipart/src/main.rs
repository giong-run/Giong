// Parse a 100 MiB upload (one text field, one file) fed in 64 KiB pieces:
// giong-web's parser (through its fuzzing entry, which is the same Parser)
// vs multer 3, the parser of axum. Prints MB/s, median of 7 runs.
use std::time::Instant;
const B: &str = "----WebKitFormBoundary7MA4YWxkTrZu0gW";
fn body() -> Vec<u8> {
    let mut out = format!("--{B}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nhello\r\n--{B}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    let mut x = 0x9e3779b97f4a7c15u64;
    for _ in 0..(100 << 20) / 8 { x ^= x << 13; x ^= x >> 7; x ^= x << 17; out.extend_from_slice(&x.to_le_bytes()); }
    out.extend_from_slice(format!("\r\n--{B}--\r\n").as_bytes());
    out
}
fn median(mut v: Vec<f64>) -> f64 { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v[v.len() / 2] }
fn main() {
    let body = body();
    let mb = body.len() as f64 / 1e6;
    let pieces: Vec<&[u8]> = body.chunks(64 * 1024).collect();
    let mut g = vec![]; let mut m = vec![];
    for _ in 0..7 {
        let t = Instant::now();
        let n = giong_web::fuzzing::bench_multipart(B, &pieces);
        g.push(mb / t.elapsed().as_secs_f64());
        assert!(n > 100 << 20);
        let owned: Vec<bytes::Bytes> = pieces.iter().map(|p| bytes::Bytes::copy_from_slice(p)).collect();
        let t = Instant::now();
        let stream = futures_util::stream::iter(owned.into_iter().map(Ok::<_, std::io::Error>));
        let mut mp = multer::Multipart::new(stream, B);
        let total = futures_executor::block_on(async {
            let mut total = 0usize;
            while let Some(mut f) = mp.next_field().await.unwrap() {
                while let Some(c) = f.chunk().await.unwrap() { total += c.len(); }
            }
            total
        });
        m.push(mb / t.elapsed().as_secs_f64());
        assert!(total > 100 << 20);
    }
    println!("giong-web {:.0} MB/s (runs {:?})", median(g.clone()), g.iter().map(|x| x.round()).collect::<Vec<_>>());
    println!("multer    {:.0} MB/s (runs {:?})", median(m.clone()), m.iter().map(|x| x.round()).collect::<Vec<_>>());
}
