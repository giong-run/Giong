//! The system calls giong makes outside its I/O drivers, one module per
//! operating system.
//!
//! Everything here has the same shape on every system: the runtime, the
//! readiness driver and the `fs` and `net` modules call `sys::…` and never
//! name an OS-specific function themselves. On Linux each function is the
//! call giong has always made (through `libc`, so the simulated kernel in
//! `sim/` keeps seeing the same symbols); on macOS it is the closest
//! equivalent, and where none exists the difference is written next to it.
//!
//! See `docs/design/portability.md` for the boundary and what is still
//! missing for Windows.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

/// giong's own sockets: creation, options and addresses on every system.
pub(crate) mod socket;

/// giong's own io_uring binding (the ring, its entries, its registers).
#[cfg(target_os = "linux")]
pub(crate) mod uring;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

/// Asks the CPU to start loading the cache line at `p` (a hint: it reads
/// nothing, faults on nothing and may be ignored), so that a later read
/// there finds it in the cache. `p` may point anywhere, even at freed or
/// unmapped memory.
#[inline(always)]
pub(crate) fn prefetch<T>(p: *const T) {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    // SAFETY: a prefetch is a hint; it does not access memory and cannot
    // fault, whatever the address.
    unsafe {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        _mm_prefetch::<_MM_HINT_T0>(p.cast::<i8>());
    }
    #[cfg(all(target_arch = "aarch64", not(miri)))]
    // SAFETY: as above; `prfm` neither reads nor faults.
    unsafe {
        std::arch::asm!("prfm pldl1keep, [{0}]", in(reg) p, options(nostack, readonly, preserves_flags));
    }
    #[cfg(any(miri, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
    let _ = p;
}
