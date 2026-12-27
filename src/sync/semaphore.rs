//! A counting semaphore for tasks: [`Semaphore`], and the core it shares with
//! [`Mutex`](super::Mutex) and [`RwLock`](super::RwLock).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::shim::{const_unless_loom, lock, AtomicUsize, Mutex, MutexGuard, Ordering};
use super::wait::{self, List, Waiter, WakeList};
use crate::executor::KeptWaker;
use crate::observe::waits;

// The state word: the number of free permits, shifted left by two, and two
// flags.
//
// * `QUEUED`: the list of waiters is not empty. While it is set, permits
//   are not taken without the lock: a waiter is first in line, and a
//   `try_acquire` that finds permits free behind its back fails rather than
//   jumping the queue. Only the holder of the list's lock sets or clears it,
//   and while it is set only that holder changes the permits.
// * `CLOSED`: `close` was called. Set once, never cleared.
//
// Without waiters, acquiring and releasing are one compare-and-swap on this
// word each, and never touch the lock.
const QUEUED: usize = 1;
const CLOSED: usize = 2;
const SHIFT: usize = 2;

const TOO_MANY: &str = "a semaphore holds at most Semaphore::MAX_PERMITS permits";

/// The semaphore core: the permits and the waiters.
pub(crate) struct Sem {
    state: AtomicUsize,
    waiters: Mutex<List>,
}

impl Sem {
    /// The most permits a semaphore holds.
    pub(crate) const MAX_PERMITS: usize = usize::MAX >> 3;

    const_unless_loom! {
        pub(crate) fn new(permits: usize) -> Self {
            assert!(
                permits <= Self::MAX_PERMITS,
                "a semaphore holds at most Semaphore::MAX_PERMITS permits"
            );
            Self {
                state: AtomicUsize::new(permits << SHIFT),
                waiters: Mutex::new(List::new()),
            }
        }
    }

    /// What names this semaphore to the wait guard.
    pub(crate) fn address(&self) -> *const () {
        (self as *const Self).cast()
    }

    pub(crate) fn available_permits(&self) -> usize {
        self.state.load(Ordering::Acquire) >> SHIFT
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) & CLOSED != 0
    }

    /// Takes `n` permits if they are free and nobody waits.
    #[inline]
    pub(crate) fn try_acquire(&self, n: usize) -> Result<(), TryAcquireError> {
        let need = n << SHIFT;
        let mut state = self.state.load(Ordering::Relaxed);
        loop {
            if state & CLOSED != 0 {
                return Err(TryAcquireError::Closed);
            }
            if state & QUEUED != 0 || state < need {
                return Err(TryAcquireError::NoPermits);
            }
            match self.state.compare_exchange_weak(
                state,
                state - need,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => state = now,
            }
        }
    }

    /// Takes the one permit of a semaphore made with one (a mutex) in a
    /// single compare-and-swap. `false` if it is held, or anyone waits.
    #[inline]
    pub(crate) fn try_acquire_only(&self) -> bool {
        self.state
            .compare_exchange(1 << SHIFT, 0, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// For a semaphore made with one permit whose holder runs on another
    /// thread: watches the word for a short while, and takes the permit if
    /// it comes free before anyone queues. `false` once someone waits (the
    /// permit will be handed to them: spinning on cannot get it, and must not
    /// jump the queue) or after `spins` looks.
    #[inline]
    pub(crate) fn spin_acquire_only(&self, spins: u32) -> bool {
        for _ in 0..spins {
            std::hint::spin_loop();
            let state = self.state.load(Ordering::Relaxed);
            if state & QUEUED != 0 {
                return false;
            }
            if state == 1 << SHIFT && self.try_acquire_only() {
                return true;
            }
        }
        false
    }

    /// Gives back the one permit of a semaphore made with one, handing it to
    /// the first waiter if there is one.
    #[inline]
    pub(crate) fn release_only(&self) {
        if self
            .state
            .compare_exchange(0, 1 << SHIFT, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            self.release(1);
        }
    }

    /// Adds `n` permits, handing them to waiters in order while the first
    /// one's need is met.
    pub(crate) fn release(&self, n: usize) {
        if n == 0 {
            return;
        }
        let mut state = self.state.load(Ordering::Relaxed);
        while state & QUEUED == 0 {
            let next = add_permits(state, n);
            match self.state.compare_exchange_weak(
                state,
                next,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(now) => state = now,
            }
        }
        self.hand_out(lock(&self.waiters), n);
    }

    /// With the lock held: adds `n` permits and gives what the queue's head
    /// needs to it, then to the next, and so on, in order. Stores what is
    /// left, clears `QUEUED` once the list is empty, releases the lock and
    /// wakes the waiters it served. When more wakers than fit in one
    /// [`WakeList`] are due, it wakes a batch outside the lock and goes on.
    fn hand_out<'a>(&'a self, mut list: MutexGuard<'a, List>, n: usize) {
        let mut wakers = WakeList::new();
        let mut extra = n;
        loop {
            let state = self.state.load(Ordering::Acquire);
            if state & QUEUED == 0 {
                // The list emptied between our caller seeing `QUEUED` and
                // taking the lock (`QUEUED` is set exactly while the list
                // holds a node, and only under the lock): permits move
                // without the lock again, so add ours with a CAS loop. The
                // lock stays held: nobody can set `QUEUED` meanwhile.
                debug_assert!(list.is_empty());
                let mut now = state;
                while extra != 0 {
                    // `extra` is 0 only on the rounds after a full batch
                    // of wakers, which add nothing.
                    match self.state.compare_exchange_weak(
                        now,
                        add_permits(now, extra),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => extra = 0,
                        Err(seen) => now = seen,
                    }
                }
                drop(list);
                wakers.wake_all();
                return;
            }
            let mut permits = (state >> SHIFT)
                .checked_add(extra)
                .filter(|p| *p <= Self::MAX_PERMITS)
                .expect(TOO_MANY);
            extra = 0;
            let mut full = false;
            while let Some(node) = list.front() {
                // SAFETY: a linked node is alive and we hold the lock.
                let need = unsafe { node.as_ref().links().tag };
                if need > permits {
                    break;
                }
                if !wakers.has_room() {
                    full = true;
                    break;
                }
                permits -= need;
                list.pop_front();
                // SAFETY: just unlinked under our lock.
                unsafe { wait::finish(node, wait::DONE, &mut wakers) };
            }
            let queued = if list.is_empty() { 0 } else { QUEUED };
            // While `QUEUED` is set nobody else changes the permits; only
            // `close` may set `CLOSED` meanwhile, so keep that bit as it is.
            let mut now = state;
            loop {
                let next = (permits << SHIFT) | queued | (now & CLOSED);
                match self.state.compare_exchange_weak(
                    now,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(seen) => now = seen,
                }
            }
            drop(list);
            wakers.wake_all();
            if !full {
                return;
            }
            list = lock(&self.waiters);
        }
    }

    /// Wakes every waiter with an error and makes later acquires fail.
    pub(crate) fn close(&self) {
        if self.state.fetch_or(CLOSED, Ordering::AcqRel) & CLOSED != 0 {
            return;
        }
        let mut wakers = WakeList::new();
        let mut list = lock(&self.waiters);
        loop {
            while wakers.has_room() {
                let Some(node) = list.pop_front() else {
                    self.state.fetch_and(!QUEUED, Ordering::AcqRel);
                    drop(list);
                    wakers.wake_all();
                    return;
                };
                // SAFETY: just unlinked under our lock.
                unsafe { wait::finish(node, wait::CLOSED, &mut wakers) };
            }
            drop(list);
            wakers.wake_all();
            list = lock(&self.waiters);
        }
    }

    /// Waits for `n` permits.
    pub(crate) fn acquire(&self, n: usize) -> Acquire<'_, false> {
        Acquire {
            sem: self,
            node: Waiter::new(),
            need: n,
            queued: false,
            watched: false,
        }
    }

    /// [`acquire`](Self::acquire) for a lock that has just found `n` (not 0)
    /// permits taken: it goes to the queue at once. `watched` if the lock
    /// has [labelled](waits::label) the wait; the caller polls it next.
    pub(crate) fn wait(&self, n: usize, watched: bool) -> Acquire<'_, true> {
        Acquire {
            sem: self,
            node: Waiter::new(),
            need: n,
            queued: false,
            watched,
        }
    }
}

fn add_permits(state: usize, n: usize) -> usize {
    match (state >> SHIFT).checked_add(n) {
        Some(p) if p <= Sem::MAX_PERMITS => state + (n << SHIFT),
        _ => panic!("{}", TOO_MANY),
    }
}

/// The future of [`Sem::acquire`]: `Ok` once the permits are the caller's,
/// `Err` if the semaphore closed first. Dropped while queued, it leaves the
/// queue; dropped after it was given its permits but before it saw them, it
/// gives them back.
///
/// `TRIED` when the caller has tried to take the permits itself
/// ([`Sem::wait`]).
pub(crate) struct Acquire<'a, const TRIED: bool> {
    sem: &'a Sem,
    node: Waiter,
    need: usize,
    /// The node was queued and has not been seen finished yet.
    queued: bool,
    /// The wait guard hears of this wait: while `queued`, it is in the
    /// guard's registry.
    watched: bool,
}

impl<const TRIED: bool> Acquire<'_, TRIED> {
    fn node_ptr(&self) -> NonNull<Waiter> {
        NonNull::from(&self.node)
    }

    /// The node has left the queue for good, in the state `state`.
    #[inline]
    fn leave(&mut self, state: usize) {
        self.queued = false;
        if self.watched {
            waits::left(self.node_ptr().as_ptr() as *const (), state == wait::DONE);
        }
    }
}

impl<const TRIED: bool> Future for Acquire<'_, TRIED> {
    type Output = Result<(), AcquireError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: the node is never moved out; the future stays pinned while
        // the node is linked (`Drop` unlinks it).
        let this = unsafe { self.get_unchecked_mut() };
        let sem = this.sem;
        if this.queued {
            match this.node.state.load(Ordering::Acquire) {
                wait::DONE => {
                    this.leave(wait::DONE);
                    return Poll::Ready(Ok(()));
                }
                wait::CLOSED => {
                    this.leave(wait::CLOSED);
                    return Poll::Ready(Err(AcquireError(())));
                }
                _ => {}
            }
            let list = lock(&sem.waiters);
            // Finished between the load and the lock: the lock orders us
            // after the side that finished it.
            // `leave` comes after the lock: it may drop a waker of the task's,
            // the last one, which may run arbitrary code.
            let old = match this.node.state.load(Ordering::Acquire) {
                wait::DONE => {
                    drop(list);
                    this.leave(wait::DONE);
                    return Poll::Ready(Ok(()));
                }
                wait::CLOSED => {
                    drop(list);
                    this.leave(wait::CLOSED);
                    return Poll::Ready(Err(AcquireError(())));
                }
                // SAFETY: still linked, and we hold the lock.
                _ => unsafe { this.node.set_waker(cx.waker()) },
            };
            drop(list);
            if this.watched && (old.is_some() || TRIED) {
                // SAFETY: this is the node's future, being polled.
                unsafe {
                    waits::polled(this.node_ptr().as_ptr() as *const (), old.is_some());
                }
            }
            drop(old);
            return Poll::Pending;
        }
        if !TRIED {
            if this.need == 0 {
                // Nothing to wait for, so no place in the queue to wait in
                // (`acquire_many(0)` succeeds at once, unless closed).
                return if sem.is_closed() {
                    Poll::Ready(Err(AcquireError(())))
                } else {
                    Poll::Ready(Ok(()))
                };
            }
            match sem.try_acquire(this.need) {
                Ok(()) => return Poll::Ready(Ok(())),
                Err(TryAcquireError::Closed) => return Poll::Ready(Err(AcquireError(()))),
                Err(TryAcquireError::NoPermits) => {}
            }
        }
        // Cloned before `QUEUED` is set: the clone may panic, and nobody
        // would be in the list then.
        let waker = KeptWaker::new(cx.waker());
        let mut list = lock(&sem.waiters);
        let need = this.need << SHIFT;
        let mut state = sem.state.load(Ordering::Acquire);
        loop {
            if state & CLOSED != 0 {
                return Poll::Ready(Err(AcquireError(())));
            }
            let (next, take) = if state & QUEUED == 0 && state >= need {
                (state - need, true)
            } else {
                (state | QUEUED, false)
            };
            match sem
                .state
                .compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) if take => return Poll::Ready(Ok(())),
                Ok(_) => break,
                Err(now) => state = now,
            }
        }
        // SAFETY: we hold the lock; the node is pinned in this future and
        // `Drop` unlinks it before it goes.
        unsafe {
            let links = this.node.links();
            links.tag = this.need;
            links.waker = Some(waker.into_inner());
            list.push_back(this.node_ptr());
        }
        this.queued = true;
        drop(list);
        if !TRIED {
            this.watched = waits::on();
        }
        if this.watched {
            this.node.watch(sem.address(), TRIED, cx.waker());
        }
        Poll::Pending
    }
}

impl<const TRIED: bool> Drop for Acquire<'_, TRIED> {
    fn drop(&mut self) {
        if !self.queued {
            return;
        }
        let state = self.node.state.load(Ordering::Acquire);
        self.leave(state);
        let sem = self.sem;
        if state == wait::DONE {
            // Given the permits, but the caller never saw them.
            sem.release(self.need);
            return;
        }
        let mut list = lock(&sem.waiters);
        let node = self.node_ptr();
        // SAFETY: the node is alive (it is ours) and linked, if at all, in
        // this list; we hold the lock.
        if unsafe { list.remove(node) } {
            // The head may have been holding back smaller requests behind
            // it: hand out what is free now. This also clears `QUEUED` if
            // the list emptied.
            sem.hand_out(list, 0);
            return;
        }
        drop(list);
        if self.node.state.load(Ordering::Acquire) == wait::DONE {
            sem.release(self.need);
        }
    }
}

/// A counting semaphore: a number of permits that tasks take and give back,
/// waiting while none are free. The usual way to limit how many tasks do
/// something at once (open connections to a service, run a heavy query,
/// hold buffers), on one worker or across all of them.
///
/// Waiters are served in the order they started to wait: a large
/// [`acquire_many`](Self::acquire_many) at the head of the queue holds back
/// smaller requests behind it until enough permits are free, so nobody
/// starves. Taking and giving back permits with nobody waiting is one atomic
/// compare-and-swap each.
///
/// `Send` and `Sync`: share it with an `Arc`, or in a `static` (`new` is a
/// `const fn`).
///
/// ```
/// use std::sync::Arc;
/// use giong::sync::Semaphore;
///
/// giong::block_on(async {
///     // At most two tasks inside at once.
///     let limit = Arc::new(Semaphore::new(2));
///     let mut tasks = Vec::new();
///     for i in 0..8 {
///         let permit = limit.clone().acquire_owned().await.unwrap();
///         tasks.push(giong::spawn(async move {
///             let _permit = permit; // given back when the task ends
///             i * 2
///         }));
///     }
///     let mut sum = 0;
///     for t in tasks {
///         sum += t.await.unwrap();
///     }
///     assert_eq!(sum, 56);
/// });
/// ```
pub struct Semaphore {
    sem: Sem,
}

impl Semaphore {
    /// The most permits a semaphore holds: `usize::MAX >> 3`.
    pub const MAX_PERMITS: usize = Sem::MAX_PERMITS;

    const_unless_loom! {
        /// Creates a semaphore with `permits` free permits.
        ///
        /// # Panics
        ///
        /// If `permits` is more than [`MAX_PERMITS`](Self::MAX_PERMITS).
        pub fn new(permits: usize) -> Self {
            Self {
                sem: Sem::new(permits),
            }
        }
    }

    /// Waits for one permit; it is given back when the [`Permit`] is dropped.
    /// Fails only if the semaphore is [closed](Self::close).
    ///
    /// Cancel safe: a dropped call leaves the queue, and gives back a permit
    /// it had been handed but not returned yet, so nothing is lost; it does
    /// lose its place in the queue.
    pub async fn acquire(&self) -> Result<Permit<'_>, AcquireError> {
        self.acquire_many(1).await
    }

    /// Waits for `n` permits at once, given back together when the
    /// [`Permit`] is dropped. `n == 0` succeeds at once (unless closed).
    ///
    /// Cancel safe, as [`acquire`](Self::acquire).
    ///
    /// # Panics
    ///
    /// If `n` is more than [`MAX_PERMITS`](Self::MAX_PERMITS) (possible on
    /// 32-bit targets only): the call could never be served.
    pub async fn acquire_many(&self, n: u32) -> Result<Permit<'_>, AcquireError> {
        let n = n as usize;
        assert!(n <= Self::MAX_PERMITS, "{}", TOO_MANY);
        self.sem.acquire(n).await?;
        Ok(Permit { sem: self, n })
    }

    /// [`acquire`](Self::acquire) for a permit that holds its semaphore
    /// through the `Arc`, so it can move into a spawned task or a struct.
    ///
    /// Cancel safe, as [`acquire`](Self::acquire).
    pub async fn acquire_owned(self: Arc<Self>) -> Result<OwnedPermit, AcquireError> {
        self.sem.acquire(1).await?;
        Ok(OwnedPermit { sem: self, n: 1 })
    }

    /// Takes one permit if one is free and nobody is waiting, without
    /// waiting. Fails with [`TryAcquireError::NoPermits`] otherwise, or
    /// [`TryAcquireError::Closed`] once [closed](Self::close).
    pub fn try_acquire(&self) -> Result<Permit<'_>, TryAcquireError> {
        self.sem.try_acquire(1)?;
        Ok(Permit { sem: self, n: 1 })
    }

    /// Adds `n` permits, waking waiters they serve.
    ///
    /// # Panics
    ///
    /// If the semaphore would hold more than
    /// [`MAX_PERMITS`](Self::MAX_PERMITS).
    pub fn add_permits(&self, n: usize) {
        self.sem.release(n);
    }

    /// The number of free permits now. Another thread may change it at once.
    pub fn available_permits(&self) -> usize {
        self.sem.available_permits()
    }

    /// Closes the semaphore: every waiting and later acquire fails with
    /// [`AcquireError`]. Permits already held stay valid and are given back
    /// as usual. Use it to stop a pool of workers that wait for permits.
    pub fn close(&self) {
        self.sem.close();
    }

    /// Whether [`close`](Self::close) was called.
    pub fn is_closed(&self) -> bool {
        self.sem.is_closed()
    }
}

impl fmt::Debug for Semaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Semaphore")
            .field("available_permits", &self.available_permits())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// Permits taken from a [`Semaphore`], given back when dropped.
#[must_use = "the permit is given back at once if not held"]
pub struct Permit<'a> {
    sem: &'a Semaphore,
    n: usize,
}

impl Permit<'_> {
    /// Keeps the permits taken for good: they are not given back, and the
    /// semaphore has that many fewer. [`Semaphore::add_permits`] adds
    /// permits back.
    pub fn forget(self) {
        std::mem::forget(self);
    }

    /// How many permits this holds.
    pub fn num_permits(&self) -> usize {
        self.n
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.sem.sem.release(self.n);
    }
}

impl fmt::Debug for Permit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Permit").field("n", &self.n).finish()
    }
}

/// A permit of [`Semaphore::acquire_owned`]: holds the semaphore through
/// its `Arc`, and gives the permit back when dropped.
#[must_use = "the permit is given back at once if not held"]
pub struct OwnedPermit {
    sem: Arc<Semaphore>,
    n: usize,
}

impl OwnedPermit {
    /// Keeps the permit for good, as [`Permit::forget`].
    pub fn forget(self) {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: read once from a `ManuallyDrop` that is never used again,
        // so the `Arc` is dropped exactly once, here.
        drop(unsafe { std::ptr::read(&this.sem) });
    }

    /// How many permits this holds.
    pub fn num_permits(&self) -> usize {
        self.n
    }

    /// The semaphore this permit came from.
    pub fn semaphore(&self) -> &Arc<Semaphore> {
        &self.sem
    }
}

impl Drop for OwnedPermit {
    fn drop(&mut self) {
        self.sem.sem.release(self.n);
    }
}

impl fmt::Debug for OwnedPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedPermit").field("n", &self.n).finish()
    }
}

/// [`Semaphore::acquire`] failed: the semaphore was closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcquireError(());

impl fmt::Display for AcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the semaphore is closed")
    }
}

impl std::error::Error for AcquireError {}

/// Why [`Semaphore::try_acquire`] took no permit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryAcquireError {
    /// No permit is free, or other tasks wait for one first.
    NoPermits,
    /// The semaphore was closed.
    Closed,
}

impl fmt::Display for TryAcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TryAcquireError::NoPermits => f.write_str("no permit is free"),
            TryAcquireError::Closed => f.write_str("the semaphore is closed"),
        }
    }
}

impl std::error::Error for TryAcquireError {}
