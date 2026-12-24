//! giong against Tokio on Windows.
//!
//!   bench-windows http <out.csv> <rounds> <secs> <cores> <name=port=exe>...
//!   bench-windows local <giong|tokio> <workload> <operations>
//!   bench-windows memory <giong|tokio> <connections> <bytes>
//!
//! `http` starts each server in turn, pinned to the first `cores` CPUs, loads
//! it from the last two, and writes one line for each workload: requests per
//! second, and the CPU cycles and time the server's process used for each.
//! On a shared virtual machine the cycles are the number to compare: they do
//! not move with what the load generator gets done.
//!
//! The load generator is plain threads and blocking sockets, so it uses
//! neither runtime. Each thread writes one request on each of its
//! connections, then reads the answers in the same order.
//!
//! `local` runs one workload inside this process: files and UDP
//! (bench/windows.sh turns its lines into a table). `memory` measures idle
//! connections (see memory.rs).

#[cfg(windows)]
mod http;
#[cfg(windows)]
mod local;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("http") => http::main(&args[2..]),
        Some("local") => local::main(&args[2..]),
        Some("memory") => memory::main(&args[2..]),
        _ => {
            eprintln!(
                "usage: bench-windows http <out.csv> <rounds> <secs> <cores> <name=port=exe>...\n\
                 \x20      bench-windows local <giong|tokio> <workload> <operations>\n\
                 \x20      bench-windows memory <giong|tokio> <connections> <bytes>"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("bench-windows measures Windows only");
    std::process::exit(2);
}
