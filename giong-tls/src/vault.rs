//! The key vault: TLS traffic keys in memory that an ordinary read cannot
//! reach.
//!
//! A bug that reads past a buffer (Heartbleed) or reads freed memory sees
//! whatever the process holds. With the vault on, the keys of [`Records`]
//! (the expanded AEAD keys, the key bytes and IVs, and a server's traffic
//! secrets) live in pages that:
//!
//! - carry a memory protection key (Intel/AMD PKU, `pkey_mprotect`) that
//!   the thread's PKRU register denies, except inside a [`Gate`]: while
//!   records are sealed or opened. Any other read or write of a key, by
//!   any code on any thread, faults (`SIGSEGV`, `SEGV_PKUERR`).
//! - come from `memfd_secret` where the kernel allows it: out of the
//!   kernel's direct map, so `/proc/pid/mem`, `ptrace` and kernel bugs
//!   that read physical memory through the direct map do not see them,
//!   never swapped and never in a core dump.
//! - are sealed (`mseal`): nothing can unmap, remap or re-protect them
//!   (which also means they are never given back; freed slots are zeroed
//!   and reused).
//!
//! Each thread has its own arena and its own protection key (while the
//! CPU's 15 last; then threads share one). A vaulted key holds an `Rc` of
//! its arena, so the records that own it cannot move to another thread.
//!
//! Where a part is missing the rest still applies: no PKU (arm64 today, a
//! hypervisor that hides it, Valgrind) leaves `memfd_secret` and the
//! sealing; no `memfd_secret` (an older kernel, or `RLIMIT_MEMLOCK`
//! reached) leaves PKU on ordinary pages. [`status`] says what this
//! process got.
//!
//! What the vault does not do: stop code that an attacker already runs
//! (it can open the gate itself), or protect what rustls holds during the
//! handshake, a client's next-key secrets (rustls' `KernelConnection`
//! keeps them) or copies a cipher leaves in registers and on the stack
//! while it runs. Building a key scrubs the stack it used.
//!
//! Off by default: [`KeyVault`] on an acceptor or connector turns it on,
//! and `GIONG_TLS_VAULT=on` turns it on for every one left at
//! [`KeyVault::Off`].
//!
//! [`Records`]: crate::records::Records

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

/// Where the keys of a connection's TLS 1.3 records are kept once the
/// handshake is over: with the rest of the connection, or in the key vault.
///
/// The key vault keeps them where a memory-read bug cannot reach them:
/// per-thread pages from `memfd_secret` (out of the kernel's direct map,
/// never swapped or in a core dump), tagged with a memory protection key of
/// the thread's own (Intel and AMD PKU) and sealed with `mseal`. The thread
/// may touch them only while it encrypts or decrypts records; a buffer
/// over-read or a use-after-free anywhere else in the process faults
/// (`SIGSEGV`) instead of reading a key. It costs about 24 ns per read and
/// per write of records (two `WRPKRU` instructions), and a resting
/// connection keeps about 200 bytes in the vault, memory that is locked
/// (`RLIMIT_MEMLOCK`) and kept for reuse once freed. It does not stop code
/// an attacker already runs, and covers what giong-tls holds after a TLS
/// 1.3 handshake: not rustls' state during the handshake, nor a client's
/// next keys, which rustls derives. The crate README has the measurements.
///
/// Set with [`TlsAcceptor::key_vault`](crate::TlsAcceptor::key_vault) and
/// [`TlsConnector::key_vault`](crate::TlsConnector::key_vault).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyVault {
    /// The keys stay with the rest of the connection, on the heap. The
    /// default. The environment variable `GIONG_TLS_VAULT=on` makes this
    /// [`Preferred`](Self::Preferred), so that operators can turn the vault
    /// on without a rebuild.
    #[default]
    Off,
    /// The keys go into the vault with what this machine offers: without
    /// PKU (arm64, Valgrind) `memfd_secret` and sealing only; past
    /// `RLIMIT_MEMLOCK`, ordinary pages behind the protection key. A
    /// connection whose keys cannot go there (TLS 1.2, see
    /// [`Required`](Self::Required)) keeps them on the heap.
    Preferred,
    /// The keys go into the vault behind a memory protection key, or the
    /// connection fails: `key_vault` fails with `GIONG-E2014` on a machine
    /// without PKU, and a handshake whose keys cannot go into the vault
    /// (TLS 1.2, a FIPS cipher suite, a `from_rustls` configuration without
    /// secret extraction) fails with `GIONG-E2015`. A connection kernel TLS
    /// takes is not refused: its keys are in the kernel.
    Required,
}

impl KeyVault {
    /// Whether connections keep their keys in the vault, the environment
    /// variable counted.
    pub(crate) fn wanted(self) -> bool {
        match self {
            KeyVault::Off => env_on(),
            _ => true,
        }
    }
}

/// Whether this machine can lock the vault behind a memory protection key:
/// a key can be allocated and the CPU runs `WRPKRU`. Probed once.
pub(crate) fn protection_keys() -> bool {
    static PROBED: OnceLock<bool> = OnceLock::new();
    *PROBED.get_or_init(sys::probe_pkey)
}

/// Whether `GIONG_TLS_VAULT=on` is set (read once per process).
pub(crate) fn env_on() -> bool {
    #[cfg(test)]
    if let Some(forced) = testing::FORCED.with(Cell::get) {
        return forced;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("GIONG_TLS_VAULT").is_ok_and(|v| matches!(v.as_str(), "on" | "1"))
    })
}

thread_local! {
    /// The thread's arena, made by the first connection that uses it.
    static ARENA: RefCell<Option<Rc<Arena>>> = const { RefCell::new(None) };
    /// What a gate needs, in a thread-local without a destructor, so that
    /// gates still open while the thread's other thread-locals are being
    /// destroyed (a connection dropped then zeroes its keys).
    static GATE: GateState = const {
        GateState {
            pkey: Cell::new(NO_KEY),
            depth: Cell::new(0),
        }
    };
}

struct GateState {
    /// The protection key of the thread's arena, or [`NO_KEY`].
    pkey: Cell<u32>,
    /// Gates open on this thread: only the outermost one writes PKRU.
    depth: Cell<u32>,
}

const NO_KEY: u32 = u32::MAX;

/// Whether a connection made now on this thread can keep its keys in the
/// vault: the thread has an arena (made here if it has none yet).
pub(crate) fn use_vault() -> bool {
    ARENA
        .try_with(|a| {
            let mut a = a.borrow_mut();
            // A child made by fork() inherits the thread's arena but not
            // its chunks (MADV_DONTFORK): it starts again.
            if a.as_ref().is_some_and(|a| a.forked()) {
                std::mem::forget(a.take());
            }
            if a.is_none() {
                let arena = Arena::new();
                GATE.with(|g| g.pkey.set(arena.pkey.unwrap_or(NO_KEY)));
                *a = Some(Rc::new(arena));
            }
        })
        .is_ok()
}

/// The thread's arena, if it has one and it is this process's.
fn with_arena<R>(f: impl FnOnce(&Arena) -> R) -> Option<R> {
    ARENA
        .try_with(|a| a.borrow().as_deref().filter(|a| !a.forked()).map(f))
        .ok()
        .flatten()
}

/// What the vault got in this process so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    /// Threads whose arena has a protection key.
    pub(crate) protected_threads: usize,
    /// Threads whose arena has none (no PKU).
    pub(crate) unprotected_threads: usize,
    /// Chunks from `memfd_secret`.
    pub(crate) secret_chunks: usize,
    /// Chunks of ordinary anonymous memory (no `memfd_secret`, or
    /// `RLIMIT_MEMLOCK` reached).
    pub(crate) plain_chunks: usize,
    /// Chunks `mseal` sealed.
    pub(crate) sealed_chunks: usize,
}

static PROTECTED_THREADS: AtomicUsize = AtomicUsize::new(0);
static UNPROTECTED_THREADS: AtomicUsize = AtomicUsize::new(0);
static SECRET_CHUNKS: AtomicUsize = AtomicUsize::new(0);
static PLAIN_CHUNKS: AtomicUsize = AtomicUsize::new(0);
static SEALED_CHUNKS: AtomicUsize = AtomicUsize::new(0);

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn status() -> Status {
    Status {
        protected_threads: PROTECTED_THREADS.load(Ordering::Relaxed),
        unprotected_threads: UNPROTECTED_THREADS.load(Ordering::Relaxed),
        secret_chunks: SECRET_CHUNKS.load(Ordering::Relaxed),
        plain_chunks: PLAIN_CHUNKS.load(Ordering::Relaxed),
        sealed_chunks: SEALED_CHUNKS.load(Ordering::Relaxed),
    }
}

/// Bytes mapped at once for one slot size.
const CHUNK: usize = 16 * 1024;
/// Slots are multiples of this, and aligned to it.
const SLOT_ALIGN: usize = 16;

/// One thread's vault memory: a protection key and slots of a few sizes.
struct Arena {
    /// `None`: no PKU; gates do nothing.
    pkey: Option<u32>,
    classes: RefCell<Vec<Class>>,
    /// Every chunk mapped, as (start, end) addresses: a slot is given back
    /// only to the arena whose chunk holds it.
    chunks: RefCell<Vec<(usize, usize)>>,
    /// [`FORKS`] when the arena was made: the process its chunks belong
    /// to.
    generation: u32,
    /// Not `Send`: the arena's key means something only on its thread.
    _thread: PhantomData<*const ()>,
}

/// Free slots of one size (addresses only: nothing secret).
struct Class {
    size: usize,
    free: Vec<usize>,
}

/// An arena's parts, kept for the next thread when its thread ends: a
/// protection key cannot be given back while pages carry it, and sealed
/// pages cannot be unmapped.
struct Parts {
    pkey: Option<u32>,
    classes: Vec<Class>,
    chunks: Vec<(usize, usize)>,
    /// [`FORKS`] when the parts were made.
    generation: u32,
}

static POOL: Mutex<Vec<Parts>> = Mutex::new(Vec::new());
/// Every protection key the vault allocated, for threads that find none
/// left.
static PKEYS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static NEXT_SHARED: AtomicUsize = AtomicUsize::new(0);
/// fork() children counted down the line: a child's handler adds one.
/// Arenas and pooled parts of an earlier count belong to the parent, whose
/// chunks the child does not have.
static FORKS: AtomicU32 = AtomicU32::new(0);

impl Arena {
    fn new() -> Arena {
        sys::watch_forks();
        let generation = FORKS.load(Ordering::Relaxed);
        let parts = {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            // A parent's parts, in a fork() child: forgotten.
            pool.retain(|p| p.generation == generation);
            pool.pop()
        }
        .unwrap_or_else(|| Parts {
            pkey: sys::pkey(),
            classes: Vec::new(),
            chunks: Vec::new(),
            generation,
        });
        if let Some(pkey) = parts.pkey {
            // Closed from the start on this thread: `pkey_alloc` leaves a
            // new key open on the thread that made it, and a thread starts
            // with its parent's PKRU.
            sys::wrpkru(sys::rdpkru() | (0b11 << (2 * pkey)));
            PROTECTED_THREADS.fetch_add(1, Ordering::Relaxed);
        } else {
            UNPROTECTED_THREADS.fetch_add(1, Ordering::Relaxed);
        }
        Arena {
            pkey: parts.pkey,
            classes: RefCell::new(parts.classes),
            chunks: RefCell::new(parts.chunks),
            generation,
            _thread: PhantomData,
        }
    }

    /// A free slot of `size` bytes (a multiple of [`SLOT_ALIGN`]), its
    /// memory zero. `None` if no memory could be mapped.
    fn take(&self, size: usize) -> Option<NonNull<u8>> {
        let mut classes = self.classes.borrow_mut();
        let i = match classes.iter().position(|c| c.size == size) {
            Some(i) => i,
            None => {
                classes.push(Class {
                    size,
                    free: Vec::new(),
                });
                classes.len() - 1
            }
        };
        let class = &mut classes[i];
        if class.free.is_empty() {
            let base = sys::chunk(CHUNK, self.pkey)?.as_ptr() as usize;
            self.chunks.borrow_mut().push((base, base + CHUNK));
            // Last slot first, so that slots are handed out in order.
            class
                .free
                .extend((0..CHUNK / size).rev().map(|n| base + n * size));
        }
        class.free.pop().and_then(|a| NonNull::new(a as *mut u8))
    }

    /// Whether `slot` is in one of this arena's chunks.
    fn holds(&self, slot: NonNull<u8>) -> bool {
        let a = slot.as_ptr() as usize;
        self.chunks
            .borrow()
            .iter()
            .any(|&(s, e)| (s..e).contains(&a))
    }

    /// Gives a slot back. Its memory must be zero again.
    fn give(&self, slot: NonNull<u8>, size: usize) {
        let mut classes = self.classes.borrow_mut();
        if let Some(class) = classes.iter_mut().find(|c| c.size == size) {
            class.free.push(slot.as_ptr() as usize);
        }
    }

    /// Whether this process is a fork() child of the one that made the
    /// arena: its chunks are not mapped here.
    #[inline]
    fn forked(&self) -> bool {
        FORKS.load(Ordering::Relaxed) != self.generation
    }
}

/// Whether the calling thread's vault slots carry a protection key.
pub(crate) fn protected() -> bool {
    GATE.with(|g| g.pkey.get()) != NO_KEY
}

impl Drop for Arena {
    fn drop(&mut self) {
        if self.forked() {
            return;
        }
        let parts = Parts {
            pkey: self.pkey,
            classes: std::mem::take(&mut *self.classes.borrow_mut()),
            chunks: std::mem::take(&mut *self.chunks.borrow_mut()),
            generation: self.generation,
        };
        if parts.pkey.is_some() {
            PROTECTED_THREADS.fetch_sub(1, Ordering::Relaxed);
        } else {
            UNPROTECTED_THREADS.fetch_sub(1, Ordering::Relaxed);
        }
        POOL.lock().unwrap_or_else(|e| e.into_inner()).push(parts);
    }
}

/// While a `Gate` lives, this thread may read and write its vault slots.
/// References into the vault borrow the gate ([`Slot::get_mut`]), so none
/// outlives it.
///
/// Opening writes the thread's PKRU register (`WRPKRU`) so that the
/// thread's protection key allows access; dropping the gate writes back
/// what was there. Gates nest: only the outermost writes PKRU. The register
/// write is also a compiler barrier: the asm block may read and write any
/// memory, so no access to the vault is moved above it or below the
/// closing one. That holds only for memory reached through raw pointers; a
/// Rust reference into the vault made before the gate would let the
/// compiler read through it early (and fault), which is why only a gate
/// hands out references.
pub(crate) struct Gate {
    /// The PKRU value to restore, if this gate wrote it.
    restore: Option<u32>,
    /// Whether this gate counted itself in the thread's depth.
    counted: bool,
    _thread: PhantomData<*const ()>,
}

impl Gate {
    /// Opens this thread's vault slots for a connection whose keys are in
    /// the vault (`vaulted`); does nothing for one whose keys are not, or
    /// on a thread without a protection key.
    #[inline]
    pub(crate) fn open(vaulted: bool) -> Gate {
        let mut gate = Gate {
            restore: None,
            counted: false,
            _thread: PhantomData,
        };
        if vaulted {
            GATE.with(|g| {
                let pkey = g.pkey.get();
                if pkey == NO_KEY {
                    return;
                }
                gate.counted = true;
                let depth = g.depth.get();
                g.depth.set(depth + 1);
                if depth == 0 {
                    let pkru = sys::rdpkru();
                    sys::wrpkru(pkru & !(0b11 << (2 * pkey)));
                    gate.restore = Some(pkru);
                }
            });
        }
        gate
    }
}

impl Drop for Gate {
    #[inline]
    fn drop(&mut self) {
        if self.counted {
            if let Some(pkru) = self.restore {
                sys::wrpkru(pkru);
            }
            GATE.with(|g| g.depth.set(g.depth.get() - 1));
        }
    }
}

/// A `T` in a slot of the calling thread's vault, as a `Box` is on the
/// heap. Dropping it drops the value, zeroes the slot and gives it back to
/// the thread's arena.
pub(crate) struct Slot<T> {
    ptr: NonNull<T>,
    /// Not `Send`: the slot is in its thread's arena.
    _thread: PhantomData<*const T>,
}

impl<T> Slot<T> {
    const SIZE: usize = {
        assert!(std::mem::align_of::<T>() <= SLOT_ALIGN);
        let size = std::mem::size_of::<T>();
        let size = if size == 0 { 1 } else { size };
        size.div_ceil(SLOT_ALIGN) * SLOT_ALIGN
    };

    /// Moves `value` into a slot of the thread's arena, which `gate` has
    /// opened. Gives `value` back if the thread has no arena or no memory
    /// could be mapped.
    ///
    /// `value` passes through the stack on its way; a caller that built
    /// it there scrubs the stack after ([`scrub_stack`]).
    pub(crate) fn new(gate: &Gate, value: T) -> Result<Self, T> {
        let _ = gate;
        let Some(slot) = with_arena(|a| a.take(Self::SIZE)).flatten() else {
            return Err(value);
        };
        let ptr = slot.cast::<T>();
        // SAFETY: `ptr` is a free slot of at least `size_of::<T>()` bytes,
        // aligned to SLOT_ALIGN >= align_of::<T>(), that nothing else
        // uses; the gate is open, so this thread may write it.
        unsafe { ptr.as_ptr().write(value) };
        Ok(Slot {
            ptr,
            _thread: PhantomData,
        })
    }

    /// The value, while `gate` is open.
    #[inline]
    pub(crate) fn get<'a>(&'a self, gate: &'a Gate) -> &'a T {
        let _ = gate;
        // SAFETY: the slot holds a `T` that this `Slot` owns; the
        // reference is made now, after the gate opened, and lives no
        // longer than the gate.
        unsafe { self.ptr.as_ref() }
    }

    /// The value, while `gate` is open.
    #[inline]
    pub(crate) fn get_mut<'a>(&'a mut self, gate: &'a Gate) -> &'a mut T {
        let _ = gate;
        // SAFETY: as in `get`; `&mut self` makes this the only reference.
        unsafe { self.ptr.as_mut() }
    }

    /// The slot, which the caller now owns: [`from_raw`](Self::from_raw)
    /// gives it back.
    pub(crate) fn into_raw(self) -> NonNull<T> {
        std::mem::ManuallyDrop::new(self).ptr
    }

    /// The `Slot` that `into_raw` returned `ptr` from.
    ///
    /// # Safety
    ///
    /// `ptr` comes from [`into_raw`](Self::into_raw) on this thread, and
    /// only this `Slot` uses it from now on.
    pub(crate) unsafe fn from_raw(ptr: NonNull<T>) -> Self {
        Slot {
            ptr,
            _thread: PhantomData,
        }
    }

    /// The slot's address, for tests that read it without a gate.
    #[cfg(test)]
    pub(crate) fn address(&self) -> *const u8 {
        self.ptr.as_ptr().cast()
    }

    #[cfg(test)]
    pub(crate) fn free(self) {
        drop(self);
    }
}

impl<T> Drop for Slot<T> {
    /// In a fork() child, which does not have the parent's slots, or once
    /// the thread's arena is gone (the thread is ending), the slot is left
    /// as it is.
    fn drop(&mut self) {
        let slot = self.ptr.cast::<u8>();
        if with_arena(|a| a.holds(slot)) != Some(true) {
            // Not this thread's arena's (a fork() child, or the thread's
            // arena is already gone): the slot is left as it is.
            return;
        }
        let gate = Gate::open(true);
        // SAFETY: the slot holds a `T` this `Slot` owns and nothing uses
        // after this (it is being dropped); it is mapped (checked above);
        // the gate is open. Zeroing it (volatile, so that it is not left
        // out as a dead store) leaves the slot as `take` hands slots out.
        unsafe {
            std::ptr::drop_in_place(self.ptr.as_ptr());
            let words = slot.as_ptr().cast::<u64>();
            for i in 0..Self::SIZE / 8 {
                std::ptr::write_volatile(words.add(i), 0);
            }
        }
        drop(gate);
        with_arena(|a| a.give(slot, Self::SIZE));
    }
}

/// Overwrites 8 KiB of the stack below the caller with zeros: what the
/// calls it made to build keys left there (`ring` expands an AES key on the
/// stack, and a key passes through the stack on its way into the vault).
/// Called by the function whose callees built a key, once they returned.
/// Best effort: it cannot reach copies in the caller's own frame.
#[inline(never)]
pub(crate) fn scrub_stack() {
    let mut buf = [0u64; 1024];
    for w in &mut buf {
        // SAFETY: a write to a local word; volatile so that it happens.
        unsafe { std::ptr::write_volatile(w, 0) };
    }
    std::hint::black_box(&buf);
}

/// The system calls and instructions under the vault.
mod sys {
    use std::ptr::NonNull;
    use std::sync::atomic::Ordering;

    use super::{NEXT_SHARED, PKEYS, PLAIN_CHUNKS, SEALED_CHUNKS, SECRET_CHUNKS};

    /// Registers, once, a fork() handler for the child: see [`FORKS`].
    #[cfg(unix)]
    pub(super) fn watch_forks() {
        extern "C" fn child() {
            super::FORKS.fetch_add(1, Ordering::Relaxed);
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        // SAFETY: registers a handler that only adds to an atomic; never
        // unregistered.
        ONCE.call_once(|| unsafe {
            libc::pthread_atfork(None, None, Some(child));
        });
    }

    #[cfg(not(unix))]
    pub(super) fn watch_forks() {}

    #[cfg(target_os = "linux")]
    const SYS_MEMFD_SECRET: libc::c_long = 447;
    #[cfg(target_os = "linux")]
    const SYS_MSEAL: libc::c_long = 462;

    /// Whether this CPU and kernel run `RDPKRU`/`WRPKRU`: CPUID leaf 7,
    /// ECX bit 4 (OSPKE, the OS has turned PKU on). Valgrind's CPUID
    /// clears it (it cannot run these instructions), and the vault then
    /// goes without a key.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // CPUID is a safe function from Rust 1.94; unsafe before (MSRV 1.80).
    #[allow(unused_unsafe)]
    fn ospke() -> bool {
        // SAFETY: CPUID is available on every x86_64 CPU.
        let max = unsafe { std::arch::x86_64::__cpuid(0) }.eax;
        if max < 7 {
            return false;
        }
        // SAFETY: as above; leaf 7 exists (checked).
        let leaf7 = unsafe { std::arch::x86_64::__cpuid_count(7, 0) };
        leaf7.ecx & (1 << 4) != 0
    }

    /// A protection key for a new arena: a new one, or one already in use
    /// when the CPU's are all taken. `None` without PKU.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn pkey() -> Option<u32> {
        if !ospke() {
            return None;
        }
        // SAFETY: pkey_alloc(0, 0) takes no pointers.
        let key = unsafe { libc::syscall(libc::SYS_pkey_alloc, 0, 0) };
        let mut pkeys = PKEYS.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(key) = u32::try_from(key) {
            if (1..16).contains(&key) {
                pkeys.push(key);
                return Some(key);
            }
        }
        // None left (ENOSPC): share one.
        if pkeys.is_empty() {
            return None;
        }
        let n = NEXT_SHARED.fetch_add(1, Ordering::Relaxed);
        Some(pkeys[n % pkeys.len()])
    }

    /// Whether a protection key can be allocated and used here; the key
    /// is given back (nothing carries it).
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn probe_pkey() -> bool {
        if !ospke() {
            return false;
        }
        // SAFETY: pkey_alloc(0, 0) takes no pointers; pkey_free takes the
        // key just allocated, which no page carries.
        unsafe {
            let key = libc::syscall(libc::SYS_pkey_alloc, 0, 0);
            if key < 0 {
                return false;
            }
            libc::syscall(libc::SYS_pkey_free, key);
        }
        true
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(super) fn probe_pkey() -> bool {
        false
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(super) fn pkey() -> Option<u32> {
        let _ = (&PKEYS, &NEXT_SHARED);
        None
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[inline(always)]
    pub(super) fn rdpkru() -> u32 {
        let pkru: u32;
        // SAFETY: RDPKRU reads the thread's PKRU register; only called
        // with a protection key, which needs OSPKE (checked in `pkey`).
        unsafe {
            std::arch::asm!(
                "rdpkru",
                in("ecx") 0u32,
                out("eax") pkru,
                out("edx") _,
                options(nomem, nostack, preserves_flags),
            );
        }
        pkru
    }

    /// Writes PKRU. No `nomem`: the asm block counts as reading and
    /// writing memory, so the compiler moves no memory access across it.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[inline(always)]
    pub(super) fn wrpkru(pkru: u32) {
        // SAFETY: WRPKRU sets the access rights of this thread's
        // protection keys; ECX and EDX must be zero. Only called with a
        // protection key (OSPKE checked).
        unsafe {
            std::arch::asm!(
                "wrpkru",
                in("eax") pkru,
                in("ecx") 0u32,
                in("edx") 0u32,
                options(nostack, preserves_flags),
            );
        }
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(super) fn rdpkru() -> u32 {
        0
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(super) fn wrpkru(_: u32) {}

    /// Maps `len` bytes of zeroed vault memory: `memfd_secret` if the
    /// kernel gives it, else anonymous memory; tagged with `pkey`, kept out
    /// of children and core dumps, then sealed.
    #[cfg(target_os = "linux")]
    pub(super) fn chunk(len: usize, pkey: Option<u32>) -> Option<NonNull<u8>> {
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let mut secret = true;
        let mut base = secret_map(len);
        if base.is_none() {
            secret = false;
            // SAFETY: a new private anonymous mapping; no existing memory.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    rw,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            base = (p != libc::MAP_FAILED).then_some(p);
        }
        let base = base?;
        // SAFETY: `base` is a mapping of `len` bytes this function just
        // made and nothing else uses yet; these calls change only its
        // attributes. Failures leave the pages usable, with less
        // protection, except a failed pkey_mprotect, which unmaps them.
        unsafe {
            if !secret {
                libc::madvise(base, len, libc::MADV_DONTDUMP);
                // Not locked: best effort, as `memfd_secret` failed.
                libc::mlock(base, len);
            }
            libc::madvise(base, len, libc::MADV_DONTFORK);
            if let Some(pkey) = pkey {
                if libc::syscall(libc::SYS_pkey_mprotect, base, len, rw, pkey) != 0 {
                    libc::munmap(base, len);
                    return None;
                }
            }
            if libc::syscall(SYS_MSEAL, base, len, 0) == 0 {
                SEALED_CHUNKS.fetch_add(1, Ordering::Relaxed);
            }
        }
        if secret {
            SECRET_CHUNKS.fetch_add(1, Ordering::Relaxed);
        } else {
            PLAIN_CHUNKS.fetch_add(1, Ordering::Relaxed);
        }
        NonNull::new(base.cast())
    }

    /// `len` bytes of `memfd_secret` memory, if the kernel allows it (it is
    /// counted against `RLIMIT_MEMLOCK`).
    #[cfg(target_os = "linux")]
    fn secret_map(len: usize) -> Option<*mut libc::c_void> {
        // SAFETY: memfd_secret(O_CLOEXEC) takes no pointers.
        let fd = unsafe { libc::syscall(SYS_MEMFD_SECRET, libc::O_CLOEXEC) };
        let fd = libc::c_int::try_from(fd).ok().filter(|&fd| fd >= 0)?;
        // SAFETY: `fd` is the descriptor just made, closed below; the
        // mapping keeps the memory once it is closed.
        unsafe {
            let mut p = libc::MAP_FAILED;
            if libc::ftruncate(fd, len as libc::off_t) == 0 {
                p = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
            }
            libc::close(fd);
            if p == libc::MAP_FAILED {
                return None;
            }
            // Pages of `memfd_secret` are allocated when first touched; one
            // that cannot be (RLIMIT_MEMLOCK) raises SIGBUS then. Touch
            // them now, where a failure is a check, not a crash.
            if libc::mlock(p, len) != 0 {
                libc::munmap(p, len);
                return None;
            }
            Some(p)
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn chunk(len: usize, pkey: Option<u32>) -> Option<NonNull<u8>> {
        let _ = (pkey, &SECRET_CHUNKS, &SEALED_CHUNKS);
        let layout = std::alloc::Layout::from_size_align(len, super::SLOT_ALIGN).ok()?;
        // SAFETY: `layout` has a non-zero size.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        PLAIN_CHUNKS.fetch_add(1, Ordering::Relaxed);
        NonNull::new(p)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::cell::Cell;

    thread_local! {
        pub(super) static FORCED: Cell<Option<bool>> = const { Cell::new(None) };
    }

    /// Turns the vault on or off for connections this thread makes from
    /// now on, whatever `GIONG_TLS_VAULT` says.
    pub(crate) fn force(on: bool) {
        FORCED.with(|f| f.set(Some(on)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_goes_in_and_comes_back_and_its_slot_is_reused_zeroed() {
        testing::force(true);
        assert!(use_vault());
        let gate = Gate::open(true);
        let mut slot = Slot::new(&gate, [7u8; 48]).ok().unwrap();
        assert_eq!(slot.get(&gate), &[7u8; 48]);
        slot.get_mut(&gate)[0] = 9;
        assert_eq!(slot.get(&gate)[0], 9);
        let first = slot.address();
        slot.free();
        let again = Slot::new(&gate, [0u8; 40]).ok().unwrap();
        assert_eq!(again.address(), first, "the freed slot comes back first");
        // SAFETY: the gate is open; the slot is 48 bytes.
        let bytes = unsafe { std::slice::from_raw_parts(again.address(), 48) };
        assert!(bytes.iter().all(|&b| b == 0));
        again.free();
        let status = status();
        assert!(status.secret_chunks + status.plain_chunks > 0);
        assert!(status.protected_threads + status.unprotected_threads > 0);
        // Sealing needs Linux 6.10 (mseal); CI kernels may be older.
        eprintln!("{status:?}");
    }

    #[test]
    fn gates_nest_and_the_outermost_restores_pkru() {
        testing::force(true);
        assert!(use_vault());
        if !protected() {
            eprintln!("no PKU here: nothing to check");
            return;
        }
        let before = sys::rdpkru();
        {
            let _outer = Gate::open(true);
            let open = sys::rdpkru();
            assert_ne!(open, before);
            {
                let _inner = Gate::open(true);
                assert_eq!(sys::rdpkru(), open);
            }
            assert_eq!(sys::rdpkru(), open, "the inner gate leaves it open");
        }
        assert_eq!(sys::rdpkru(), before);
        let _closed = Gate::open(false);
        assert_eq!(sys::rdpkru(), before, "a gate for keys not in the vault");
    }

    #[test]
    fn slots_of_several_chunks() {
        testing::force(true);
        assert!(use_vault());
        let gate = Gate::open(true);
        let many: Vec<_> = (0..3 * CHUNK / 544)
            .map(|i| Slot::new(&gate, [i as u8; 544]).ok().unwrap())
            .collect();
        for (i, s) in many.iter().enumerate() {
            assert_eq!(s.get(&gate)[543], i as u8);
        }
        for s in many {
            s.free();
        }
    }

    #[test]
    fn a_thread_without_an_arena_gets_its_value_back() {
        std::thread::spawn(|| {
            let gate = Gate::open(true);
            assert!(Slot::new(&gate, 5u64).is_err());
        })
        .join()
        .unwrap();
    }
}
