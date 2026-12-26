//! [`Mutex`]: a lock whose `lock` waits as a task, not as a thread.

use std::cell::UnsafeCell;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use super::semaphore::Sem;
use super::shim::{const_unless_loom, AtomicUsize, Ordering};
use crate::observe::waits::{self, elsewhere, may_move, tag, WaitKind};

/// How many times a `lock` looks at a mutex held on another thread before it
/// queues and its task waits: about a microsecond. A lock held for a few
/// instructions on another worker comes free within it, and taking it then
/// saves both threads a sleep and a wake-up in the kernel (tens of
/// microseconds on a virtual machine), which a strictly ordered queue
/// otherwise pays on every turn once two threads take turns.
const SPINS: u32 = if cfg!(all(loom, test)) { 0 } else { 64 };

/// A mutual-exclusion lock for data shared between tasks, whose
/// [`lock`](Self::lock) waits without blocking the worker thread.
///
/// Use it when a task must hold the lock across an `.await` (a connection
/// handed out to one caller at a time, a file being written in order). For
/// data that is only touched between awaits, `std::sync::Mutex` is
/// cheaper and fine: giong's tasks never move between threads while they
/// hold it, and nothing waits long.
///
/// Waiters get the lock in the order they asked for it; the lock is handed
/// straight to the next one when it is released, so no task waits forever.
/// Locking and unlocking with nobody waiting is one atomic compare-and-swap
/// each. A `lock` that finds the mutex held on another thread, with nobody
/// queued, watches it for about a microsecond before it queues: a lock held
/// briefly on another worker is then taken without either thread sleeping. `Send` and `Sync` when `T` is `Send`; works across workers and
/// from plain threads through any executor.
///
/// ```
/// use std::sync::Arc;
/// use giong::sync::Mutex;
///
/// giong::block_on(async {
///     let log = Arc::new(Mutex::new(Vec::new()));
///     let mut tasks = Vec::new();
///     for i in 0..4 {
///         let log = log.clone();
///         tasks.push(giong::spawn(async move {
///             let mut log = log.lock().await;
///             giong::yield_now().await; // still held across the await
///             log.push(i);
///         }));
///     }
///     for t in tasks {
///         t.await.unwrap();
///     }
///     assert_eq!(log.lock().await.len(), 4);
/// });
/// ```
pub struct Mutex<T: ?Sized> {
    sem: Sem,
    /// Who took the lock last ([`tag`]), a hint: `lock` does not spin for a
    /// lock held on its own thread, which cannot come free while it spins,
    /// and the wait guard names the task that holds it.
    owner: AtomicUsize,
    value: UnsafeCell<T>,
}

// SAFETY: the semaphore's single permit gives one guard at a time access to
// the value, so sharing the mutex moves `T` between threads, never shares it.
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    const_unless_loom! {
        /// Creates an unlocked mutex holding `value`. A `const fn`, so a
        /// mutex can live in a `static`.
        pub fn new(value: T) -> Self {
            Self {
                sem: Sem::new(1),
                owner: AtomicUsize::new(0),
                value: UnsafeCell::new(value),
            }
        }
    }

    /// Takes the value out of the mutex.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Waits for the lock, which is released when the guard is dropped.
    ///
    /// Cancel safe: a dropped call leaves the queue, and hands the lock on
    /// if it had already been given it; it loses its place in the queue.
    pub async fn lock(&self) -> MutexGuard<'_, T> {
        if !self.try_take::<false>() {
            // A mutex is never closed, so the wait cannot fail.
            let watched = self.watch();
            let _ = self.sem.wait(1, watched).await;
            self.waited(tag());
        }
        MutexGuard { lock: self }
    }

    /// Takes the lock without queueing: at once if it is free, or, while it
    /// is held on another thread and nobody waits, if it comes free within
    /// [`SPINS`] looks. `OWNED` for a guard that can go to another task.
    #[inline]
    fn try_take<const OWNED: bool>(&self) -> bool {
        let me = tag();
        if self.sem.try_acquire_only()
            || (elsewhere(self.owner.load(Ordering::Relaxed), me)
                && self.sem.spin_acquire_only(SPINS))
        {
            let me = if OWNED { may_move(me) } else { me };
            self.owner.store(me, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Notes who took the lock after waiting for it. A call, which keeps
    /// [`lock`](Self::lock)'s own registers few enough to need no stack: 2
    /// instructions less for a lock that is free.
    #[inline(never)]
    fn waited(&self, me: usize) {
        self.owner.store(me, Ordering::Relaxed);
        if waits::on() {
            waits::taken(self.sem.address(), me);
        }
    }

    /// Whether a wait guard is to hear of the wait that begins now; tells it
    /// what the wait is for.
    #[inline]
    fn watch(&self) -> bool {
        waits::on() && {
            waits::label(
                WaitKind::Mutex,
                std::any::type_name::<T>(),
                super::shim::plain(&self.owner),
            );
            true
        }
    }

    /// [`lock`](Self::lock) for a guard that holds the mutex through the
    /// `Arc`, so it can move into a spawned task or a struct.
    ///
    /// Cancel safe, as [`lock`](Self::lock).
    pub async fn lock_owned(self: Arc<Self>) -> OwnedMutexGuard<T> {
        if !self.try_take::<true>() {
            let watched = self.watch();
            let _ = self.sem.wait(1, watched).await;
            self.waited(may_move(tag()));
        }
        OwnedMutexGuard { lock: self }
    }

    /// Takes the lock if it is free and nobody is waiting for it, without
    /// waiting.
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, TryLockError> {
        if self.sem.try_acquire_only() {
            self.owner.store(tag(), Ordering::Relaxed);
            Ok(MutexGuard { lock: self })
        } else {
            Err(TryLockError(()))
        }
    }

    /// The value, through a mutable borrow of the mutex: no lock is needed,
    /// since nobody else can hold it.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Mutex<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("Mutex");
        match self.try_lock() {
            Ok(guard) => d.field("value", &&*guard),
            Err(_) => d.field("value", &format_args!("<locked>")),
        };
        d.finish()
    }
}

/// Access to a [`Mutex`]'s value; the lock is released when it is dropped.
#[must_use = "the lock is released at once if the guard is not held"]
pub struct MutexGuard<'a, T: ?Sized> {
    lock: &'a Mutex<T>,
}

// SAFETY: the guard hands out `&T` and `&mut T`; sharing it between threads
// shares `&T`, which needs `T: Sync`.
unsafe impl<T: ?Sized + Send + Sync> Sync for MutexGuard<'_, T> {}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard holds the mutex's only permit.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and `&mut self` makes this the only borrow.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.sem.release_only();
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for MutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + fmt::Display> fmt::Display for MutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

/// A guard of [`Mutex::lock_owned`]: holds the mutex through its `Arc`, and
/// releases the lock when dropped.
#[must_use = "the lock is released at once if the guard is not held"]
pub struct OwnedMutexGuard<T: ?Sized> {
    lock: Arc<Mutex<T>>,
}

// SAFETY: as for `MutexGuard`.
unsafe impl<T: ?Sized + Send + Sync> Sync for OwnedMutexGuard<T> {}

impl<T: ?Sized> OwnedMutexGuard<T> {
    /// The mutex this guard holds.
    pub fn mutex(&self) -> &Arc<Mutex<T>> {
        &self.lock
    }
}

impl<T: ?Sized> Deref for OwnedMutexGuard<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard holds the mutex's only permit.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> DerefMut for OwnedMutexGuard<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and `&mut self` makes this the only borrow.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for OwnedMutexGuard<T> {
    fn drop(&mut self) {
        self.lock.sem.release_only();
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for OwnedMutexGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// [`Mutex::try_lock`], [`RwLock::try_read`](super::RwLock::try_read) or
/// [`RwLock::try_write`](super::RwLock::try_write) found the lock held, or
/// other tasks waiting for it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TryLockError(pub(crate) ());

impl fmt::Display for TryLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the lock is held")
    }
}

impl std::error::Error for TryLockError {}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A task gives the mutex back and queues for it again. Another thread
    /// took it in between, and was stopped before it wrote its tag: the task
    /// reads its own. The wait guard reads it again before it says why the
    /// wait does not end.
    #[test]
    fn a_tag_written_late_is_read_again() {
        let after = Duration::from_millis(100);
        let rt = crate::Builder::new()
            .workers(1)
            .wait_guard(after)
            .build()
            .unwrap();
        let handle = rt.handle();
        let seen = handle.clone();
        rt.run(move |_| {
            let handle = handle.clone();
            async move {
                let lock = Arc::new(Mutex::new(0));
                let theirs = lock.clone();
                let holder = crate::spawn(async move {
                    let _guard = theirs.lock().await;
                    std::future::pending::<()>().await;
                });
                crate::yield_now().await;
                let late = lock.owner.load(Ordering::Relaxed);
                let mine = lock.clone();
                let waiter = crate::spawn(async move {
                    mine.owner.store(tag(), Ordering::Relaxed);
                    drop(mine.lock().await);
                });
                crate::yield_now().await;
                lock.owner.store(late, Ordering::Relaxed);
                // The first report may come before the second read, and then
                // names nobody.
                for _ in 0..1000 {
                    if handle.stuck_waits().iter().any(|w| w.holder.is_some()) {
                        break;
                    }
                    crate::time::sleep(after / 10).await;
                }
                holder.abort();
                waiter.await.unwrap();
                handle.shutdown();
            }
        })
        .unwrap();
        let waits = seen.stuck_waits();
        assert_eq!(waits.len(), 1, "{waits:#?}");
        assert_eq!(waits[0].cause, crate::observe::WaitCause::Held);
        assert!(!waits[0].holder.as_ref().unwrap().same_task, "{waits:#?}");
    }

    /// The mutex went to the next in the queue, whose thread was stopped
    /// before it wrote its tag. The task that had it before waits for it
    /// again and reads its own: it does not wait for itself.
    #[test]
    fn a_mutex_on_its_way_to_the_next_is_not_the_last_ones() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let after = Duration::from_millis(100);
        let rt = crate::Builder::new()
            .workers(1)
            .wait_guard(after)
            .build()
            .unwrap();
        let handle = rt.handle();
        rt.run(move |_| {
            let handle = handle.clone();
            async move {
                let lock = Mutex::new(0);
                let guard = lock.lock().await;
                let mut next = Box::pin(lock.sem.wait(1, lock.watch()));
                let mut again = Box::pin(lock.lock());
                poll_fn(|cx| {
                    assert!(next.as_mut().poll(cx).is_pending());
                    assert!(again.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                drop(guard);
                next.await.unwrap();
                // Until the guard has said why, and then time to say more.
                let mut more = 20;
                for _ in 0..1000 {
                    if !handle.stuck_waits().is_empty() {
                        more -= 1;
                    }
                    if more == 0 {
                        break;
                    }
                    crate::time::sleep(after / 10).await;
                    poll_fn(|cx| {
                        assert!(again.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                }
                // Read before the tag is written: from then on this task does
                // wait for itself, until the guard is gone a moment later,
                // and on a slow machine the wait guard looks in between.
                let waits = handle.stuck_waits();
                assert_eq!(waits.len(), 1, "{waits:#?}");
                assert_eq!(waits[0].cause, crate::observe::WaitCause::Held);
                assert!(waits[0].holder.is_none(), "{waits:#?}");
                lock.waited(tag());
                drop(MutexGuard { lock: &lock });
                drop(again.await);
                handle.shutdown();
            }
        })
        .unwrap();
    }
}
