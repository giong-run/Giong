//! `prof <giong|serde> <file> <n>`: parse the file n times with one library,
//! for a profiler.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let text = std::fs::read_to_string(&a[2]).unwrap();
    let n: usize = a[3].parse().unwrap();
    for _ in 0..n {
        if a[1] == "giong" {
            std::hint::black_box(giong_json::parse(std::hint::black_box(&text)).unwrap());
        } else {
            std::hint::black_box(
                serde_json::from_str::<serde_json::Value>(std::hint::black_box(&text)).unwrap(),
            );
        }
    }
}
