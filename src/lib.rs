//! # giong
//!
//! A thread-per-core async runtime for Linux, built on **io_uring**, with an
//! epoll driver for the places where io_uring is blocked or too old.
//!
//! Named after Thánh Gióng, the child of Vietnamese legend who lay silent for
//! three years and then rose a giant: giong costs next to nothing while idle
//! and uses every core the moment load arrives.
//!
//! ## Design
//!
//! * **Thread-per-core, shared-nothing.** Every worker thread owns its own
//!   io_uring, task queue, timers and buffer pool. Tasks never migrate, so
//!   futures need not be `Send` and the hot path has no locks and no atomics
//!   beyond a waker flag.
//! * **Completion-based I/O with batching.** Everything a tick produces —
//!   reads, writes, accepts, closes, cancellations — reaches the kernel in a
//!   single `io_uring_enter`, which also returns every completion that is
//!   ready.
//! * **Multishot accept and receive** with kernel-provided buffers: one
//!   submission per listener / connection, no buffer pinned by idle
//!   connections.
//! * **One ring for everything.** TCP, UDP and Unix sockets ([`net`]) and
//!   files ([`fs`]) all go through the worker's io_uring. File I/O needs no
//!   pool of blocking threads.
//! * **An epoll driver when io_uring is not there.** In a container whose
//!   seccomp profile blocks io_uring, under gVisor, or on a kernel older than
//!   6.0, a worker runs on epoll instead, by itself and with the same API.
//!   [`Builder::driver`] or `GIONG_DRIVER` choose explicitly, and
//!   [`driver_choice`] tells which one a worker got and why. Known kernel
//!   bugs that would cost io_uring, such as the one in Ubuntu 24.04's 6.8
//!   kernels, are worked around ([`KernelWorkaround`]).
//! * **A latency dial.** [`Builder::spin_before_park`] lets a worker watch its
//!   ring instead of sleeping, for services where microseconds matter more
//!   than an idle core.
//! * **Cancellation safety.** Dropping an I/O future never frees memory the
//!   kernel may still write to; ownership of the buffer moves to the driver
//!   until the kernel confirms.
//!
//! ## Example
//!
//! ```no_run
//! use giong::net::TcpListener;
//!
//! fn main() -> std::io::Result<()> {
//!     giong::Builder::new().shutdown_on_signals(true).build()?.run(|_worker| async {
//!         let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
//!         while let Some(Ok(stream)) = giong::until_shutdown(listener.accept()).await {
//!             giong::spawn(async move {
//!                 loop {
//!                     let Ok(data) = stream.recv().await else { return };
//!                     if data.is_empty() {
//!                         return; // peer closed
//!                     }
//!                     let reply = data.to_vec();
//!                     drop(data); // give the buffer back to the pool
//!                     if stream.write_all(reply).await.0.is_err() {
//!                         return;
//!                     }
//!                 }
//!             });
//!         }
//!     })
//! }
//! ```
//!
//! ## Requirements
//!
//! Linux. The io_uring driver needs 6.0 or newer (6.1+ recommended); older
//! kernels, tested down to 5.15, run on the epoll driver. giong does not
//! build on other platforms.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/giong-run/Giong/main/assets/giong-icon.svg",
    html_favicon_url = "https://raw.githubusercontent.com/giong-run/Giong/main/assets/giong-icon.svg"
)]
// Every public item is documented, as in giong's other crates.
#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]
// Every `unsafe` block and impl says why it is sound (CI denies warnings).
#![warn(clippy::undocumented_unsafe_blocks)]
// Windows uses less of the shared code than Unix does: its files do not go
// through the path operations of the driver.
#![cfg_attr(windows, allow(dead_code))]

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!(
    "giong supports Linux (io_uring and epoll), Windows (completion ports) and, as a development \
     platform, macOS (kqueue)"
);

mod buf;
mod driver;
mod executor;
mod kbox;
mod notify;
mod op;
mod pool;
mod runtime;
mod slab;
mod sys;
mod taskbox;

// Needs Rust 1.100 (the stable `Allocator` trait), above the crate's
// `rust-version`: Clippy checks the module against that.
#[cfg(feature = "allocator-api")]
#[clippy::msrv = "1.100"]
pub mod arena;
pub mod budget;
#[doc(hidden)]
pub mod companion;
pub mod error;
#[cfg(unix)]
pub mod fs;
#[cfg(windows)]
#[path = "fs/windows.rs"]
pub mod fs;
// What of it is in every build is no promise until grants are stable.
#[cfg_attr(not(feature = "unstable-grants"), doc(hidden))]
pub mod grant;
#[cfg(target_os = "linux")]
pub mod ipc;
pub mod lane;
pub mod metrics;
pub mod net;
pub mod observe;
#[cfg(target_os = "linux")]
pub mod process;
#[cfg(feature = "unstable-record")]
pub mod record;
#[cfg(not(feature = "unstable-record"))]
#[path = "record_off.rs"]
mod record;
pub mod sandbox;
#[doc(hidden)]
pub mod shelf;
#[cfg(unix)]
pub mod signal;
pub mod sync;
pub mod task;
pub mod time;

pub use buf::{IoBuf, IoBufMut, RecvBuf};
pub use driver::{ChosenBy, DriverChoice, DriverKind, IoUringFeature, KernelWorkaround};
pub use executor::{spawn, yield_now, JoinError, JoinHandle, RemoteJoinHandle};
#[doc(hidden)]
pub use executor::{spawn_at_turn_end, yield_to_turn_end};
pub use lane::{spawn_blocking, spawn_compute, try_spawn_compute, BlockingHandle};
#[doc(hidden)]
pub use runtime::release_free_memory;
pub use runtime::{
    block_on, driver_choice, driver_kind, handle, is_shutting_down, shutdown_signal, try_worker_id,
    until_shutdown, worker_id, Builder, Handle, Runtime, ShutdownSignal, UntilShutdown,
};

/// Makes stream sends and connects fail with `ENOBUFS`, as macOS does when its
/// network buffers run out, to test how giong waits for them. Built only with
/// `--cfg giong_inject_enobufs`. Not part of the API.
#[cfg(giong_inject_enobufs)]
#[doc(hidden)]
pub mod inject_enobufs;

/// Entry points for the fuzz targets in `fuzz/`, built only by `cargo fuzz`
/// (`--cfg fuzzing`). Not part of the API.
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    #[cfg(feature = "unstable-grants")]
    pub use crate::grant::text::fuzzing::grant_rules;
    pub use crate::net::dns::fuzzing::{dns_response, resolv_conf};

    /// The control messages of a UDP receive (GRO segment size, ECN, the
    /// address the datagram was sent to): must
    /// never panic or read past the end.
    pub fn udp_control(data: &[u8]) -> (u16, u8, Option<std::net::IpAddr>) {
        crate::net::udp::parse_control(data)
    }
}
