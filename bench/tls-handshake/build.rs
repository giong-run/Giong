//! Sets `giong_avx512` where the compiler can compile code for AVX-512
//! (Rust 1.89 and later), as giong-tls' build script does for the files
//! of its `src/pq`, which this benchmark compiles in: Keccak on four
//! states then has a copy for processors with AVX-512VL. With
//! `BENCH_NO_AVX512` set it does not, so that the code processors with
//! AVX2 alone run can be measured on one that has AVX-512.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");
    println!("cargo:rerun-if-env-changed=BENCH_NO_AVX512");
    if std::env::var_os("BENCH_NO_AVX512").is_some() {
        return;
    }
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    // "rustc 1.97.0 (2d8144b78 2026-07-07)"
    let version = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok());
    let number = version
        .as_deref()
        .and_then(|v| v.split_whitespace().nth(1))
        .map(|n| {
            n.split(['.', '-'])
                .map(|part| part.parse::<u32>().unwrap_or(0))
        });
    if let Some(mut number) = number {
        let (major, minor) = (number.next().unwrap_or(0), number.next().unwrap_or(0));
        if (major, minor) >= (1, 89) {
            println!("cargo:rustc-cfg=giong_avx512");
        }
    }
}
