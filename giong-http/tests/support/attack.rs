//! What an attack costs the side under attack: the most heap its thread
//! held and the CPU time it used. Included with `#[path]` by the attack
//! suites of every crate (`tests/attacks*`), so that there is one copy;
//! `docs/ATTACKS.md` lists the attacks and the bounds.
//!
//! The test binary installs [`Counting`] as its global allocator. A thread
//! that runs the code under attack (a server's worker, a client's runtime)
//! attaches a [`Meter`]; from then on every allocation and free made on
//! that thread moves the meter's count of live bytes, and its peak. The
//! peak is what the attack made the thread hold: a server that queues work
//! for an attacker without bound shows it there, whatever the attacker
//! does with the connection afterwards. Memory allocated on the thread and
//! freed on another stays counted (an over-estimate, which errs on the
//! safe side for an upper bound).
//!
//! CPU time is the thread's own, read from `/proc/self/task/<tid>/schedstat`
//! (nanoseconds on the CPU), so another test running in parallel does not
//! count. Bounds are given for an optimised build; [`Meter::cpu_within`]
//! scales them for a debug build and skips them under ThreadSanitizer,
//! where every instruction costs several times more.

#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The global allocator of an attack suite: the system's, counted for the
/// threads that attached a [`Meter`].
pub struct Counting;

thread_local! {
    static METER: Cell<*const Meter> = const { Cell::new(std::ptr::null()) };
}

fn note(delta: i64) {
    // `try_with`: allocations made while the thread is being torn down.
    let _ = METER.try_with(|meter| {
        let meter = meter.get();
        if !meter.is_null() {
            // SAFETY: the pointer is set by `Meter::attach` from an `Arc`
            // that the returned guard keeps alive, and cleared by the
            // guard's drop on the same thread before the `Arc` goes.
            unsafe { &*meter }.add(delta);
        }
    });
}

// SAFETY: every method passes the call on to `System` unchanged, and only
// counts what it did.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            note(layout.size() as i64);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is passed on unchanged.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            note(layout.size() as i64);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed on unchanged.
        unsafe { System.dealloc(ptr, layout) };
        note(-(layout.size() as i64));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract is passed on unchanged.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            note(new_size as i64 - layout.size() as i64);
        }
        new
    }
}

/// The heap and CPU time of the threads attached to it.
#[derive(Default)]
pub struct Meter {
    live: AtomicI64,
    peak: AtomicI64,
    /// The thread's id (`gettid`), for its CPU time; 0 until attached.
    tid: AtomicU64,
}

/// Keeps a thread attached to its [`Meter`]; dropping it detaches.
pub struct Attached {
    meter: Arc<Meter>,
    previous: *const Meter,
}

impl Drop for Attached {
    fn drop(&mut self) {
        METER.with(|m| m.set(self.previous));
        let _ = &self.meter;
    }
}

impl Meter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn add(&self, delta: i64) {
        let live = self.live.fetch_add(delta, Ordering::Relaxed) + delta;
        self.peak.fetch_max(live, Ordering::Relaxed);
    }

    /// Counts the calling thread's allocations from now on, and its CPU
    /// time, until the guard is dropped.
    pub fn attach(self: &Arc<Self>) -> Attached {
        self.tid.store(thread_id(), Ordering::Relaxed);
        let previous = METER.with(|m| m.replace(Arc::as_ptr(self)));
        Attached {
            meter: self.clone(),
            previous,
        }
    }

    /// Starts a measurement: the peak goes back to what the thread holds
    /// now, and the CPU time counts from now.
    pub fn start(&self) -> Mark {
        self.peak
            .store(self.live.load(Ordering::Relaxed), Ordering::Relaxed);
        Mark {
            live: self.live.load(Ordering::Relaxed),
            cpu: self.cpu_now(),
        }
    }

    /// The most the thread held above `mark` since then, in bytes.
    pub fn peak_since(&self, mark: &Mark) -> u64 {
        (self.peak.load(Ordering::Relaxed) - mark.live).max(0) as u64
    }

    /// What the thread holds now above `mark`, in bytes (negative when it
    /// has freed more than it allocated since): what an attack left behind
    /// once it is over.
    pub fn held_since(&self, mark: &Mark) -> i64 {
        self.live.load(Ordering::Relaxed) - mark.live
    }

    /// The thread's CPU time since `mark`; `None` where it cannot be read.
    pub fn cpu_since(&self, mark: &Mark) -> Option<Duration> {
        Some(self.cpu_now()?.saturating_sub(mark.cpu?))
    }

    fn cpu_now(&self) -> Option<Duration> {
        let tid = self.tid.load(Ordering::Relaxed);
        if tid == 0 {
            return None;
        }
        let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/schedstat")).ok()?;
        let ns = stat.split_whitespace().next()?.parse().ok()?;
        Some(Duration::from_nanos(ns))
    }

    /// How many threads of the kernel's work for one io_uring ring now, at
    /// most: they count among the threads of the process, and all of one ring
    /// have one name. That is `iou-wrk-` and the id of the ring's thread, but
    /// in a container not the id seen there, so this may be the ring of
    /// another test.
    pub fn kernel_threads() -> usize {
        let mut of_ring = HashMap::new();
        for task in std::fs::read_dir("/proc/self/task").unwrap() {
            // A thread may end meanwhile.
            let comm = task.and_then(|t| std::fs::read_to_string(t.path().join("comm")));
            if let Some(ring) = comm
                .ok()
                .as_deref()
                .and_then(|c| c.strip_prefix("iou-wrk-"))
            {
                *of_ring.entry(ring.to_owned()).or_insert(0) += 1;
            }
        }
        of_ring.into_values().max().unwrap_or(0)
    }

    /// Asserts that the thread held at most `bytes` above `mark`.
    pub fn heap_within(&self, mark: &Mark, bytes: u64, what: &str) -> u64 {
        let peak = self.peak_since(mark);
        eprintln!("attack cost: {what}: heap {peak} B (bound {bytes})");
        assert!(
            peak <= bytes,
            "{what}: the side under attack held {peak} bytes at most, more than the bound of {bytes}"
        );
        peak
    }

    /// Asserts that the thread used at most `optimised` of CPU time since
    /// `mark`, eight times that in a debug build; not checked under
    /// ThreadSanitizer or AddressSanitizer, nor where the time cannot be read.
    pub fn cpu_within(&self, mark: &Mark, optimised: Duration, what: &str) -> Option<Duration> {
        let used = self.cpu_since(mark)?;
        eprintln!("attack cost: {what}: cpu {used:?} (bound {optimised:?} optimised)");
        if cfg!(any(giong_tsan, giong_asan)) {
            return Some(used);
        }
        let bound = if cfg!(debug_assertions) {
            optimised * 8
        } else {
            optimised
        };
        assert!(
            used <= bound,
            "{what}: the side under attack used {used:?} of CPU time, more than the bound of {bound:?}"
        );
        Some(used)
    }
}

/// Where a measurement started (see [`Meter::start`]).
pub struct Mark {
    live: i64,
    cpu: Option<Duration>,
}

fn thread_id() -> u64 {
    // `/proc/thread-self` links to `<pid>/task/<tid>`.
    std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|path| path.file_name()?.to_str()?.parse().ok())
        .unwrap_or(0)
}

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * 1024;
