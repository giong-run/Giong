//! crate::sha256 before (old.rs, from ef4b8f70) and after (the checkout's)
//! the change that hashes in place: speed and peak RSS on one file.
//!
//!     shabench old|new <file>
#[allow(dead_code)]
mod old;
#[allow(dead_code)]
#[path = "../../../../../../giong-cli/src/sha256.rs"]
mod new;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[2]).unwrap();
    let t = std::time::Instant::now();
    let h = if a[1] == "old" { old::hex(&data) } else { new::hex(&data) };
    let s = t.elapsed().as_secs_f64();
    let st = std::fs::read_to_string("/proc/self/status").unwrap();
    let hwm = st.lines().find(|l| l.starts_with("VmHWM")).unwrap().split_whitespace().nth(1).unwrap().to_string();
    println!("{} {} {:.1}MB/s hwm_kb={}", a[1], &h[..12], data.len() as f64 / 1e6 / s, hwm);
}
