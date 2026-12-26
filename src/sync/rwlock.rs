//! [`RwLock`]: many readers or one writer, waiting as a task.

use std::cell::UnsafeCell;
use std::fmt;
use std::ops::{Deref, DerefMut};

use super::mutex::TryLockError;
use super::semaphore::Sem;
use super::shim::const_unless_loom;
use crate::observe::waits::{self, WaitKind};

/// The most readers that hold an [`RwLock`] at once; a writer takes them all.
const MAX_READS: usize = (u32::MAX >> 3) as usize;

/// A reader-writer lock for data shared between tasks: any number of
/// readers at once, or one writer, and waiting never blocks the worker
/// thread.
///
/// Fair: tasks get the lock in the order they asked for it, so a waiting
/// writer holds back readers that come after it, and a stream of readers
/// cannot starve a writer. At most 536,870,911 readers hold it at once
/// (later ones wait). Taking and releasing it with nobody waiting is one
/// atomic compare-and-swap each. `Send` when `T` is `Send`, `Sync` when `T`
/// is `Send + Sync`.
///
/// ```
/// use giong::sync::RwLock;
///
/// giong::block_on(async {
///     let config = RwLock::new(String::from("v1"));
///     {
///         let a = config.read().await;
///         let b = config.read().await; // readers share the lock
///         assert_eq!(*a, *b);
///     }
///     config.write().await.push_str("-patched");
///     assert_eq!(*config.read().await, "v1-patched");
/// });
/// ```
pub struct RwLock<T: ?Sized> {
    sem: Sem,
    value: UnsafeCell<T>,
}

// SAFETY: the semaphore gives either readers shared access or one writer
// exclusive access: readers on several threads share `&T` (needs `Sync`),
// a writer may move or drop it from another thread (needs `Send`).
unsafe impl<T: ?Sized + Send> Send for RwLock<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send + Sync> Sync for RwLock<T> {}

impl<T> RwLock<T> {
    const_unless_loom! {
        /// Creates an unlocked lock holding `value`. A `const fn`, so a lock
        /// can live in a `static`.
        pub fn new(value: T) -> Self {
            Self {
                sem: Sem::new(MAX_READS),
                value: UnsafeCell::new(value),
            }
        }
    }

    /// Takes the value out of the lock.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T: ?Sized> RwLock<T> {
    /// Waits for shared access, released when the guard is dropped.
    ///
    /// Cancel safe: a dropped call leaves the queue (giving back what it was
    /// handed); it loses its place in the queue.
    pub async fn read(&self) -> RwLockReadGuard<'_, T> {
        if self.sem.try_acquire(1).is_err() {
            // The lock is never closed, so the wait cannot fail.
            let _ = self.sem.wait(1, self.watch(WaitKind::RwLockRead)).await;
        }
        RwLockReadGuard { lock: self }
    }

    /// Waits for exclusive access, released when the guard is dropped.
    ///
    /// Cancel safe, as [`read`](Self::read).
    pub async fn write(&self) -> RwLockWriteGuard<'_, T> {
        if self.sem.try_acquire(MAX_READS).is_err() {
            let _ = self
                .sem
                .wait(MAX_READS, self.watch(WaitKind::RwLockWrite))
                .await;
        }
        RwLockWriteGuard { lock: self }
    }

    /// Whether a wait guard is to hear of the wait that begins now; tells it
    /// what the wait is for.
    #[inline]
    fn watch(&self, kind: WaitKind) -> bool {
        waits::on() && {
            waits::label(kind, std::any::type_name::<T>(), None);
            true
        }
    }

    /// Takes shared access if no writer holds the lock and nobody waits,
    /// without waiting.
    pub fn try_read(&self) -> Result<RwLockReadGuard<'_, T>, TryLockError> {
        match self.sem.try_acquire(1) {
            Ok(()) => Ok(RwLockReadGuard { lock: self }),
            Err(_) => Err(TryLockError(())),
        }
    }

    /// Takes exclusive access if nobody holds the lock or waits for it,
    /// without waiting.
    pub fn try_write(&self) -> Result<RwLockWriteGuard<'_, T>, TryLockError> {
        match self.sem.try_acquire(MAX_READS) {
            Ok(()) => Ok(RwLockWriteGuard { lock: self }),
            Err(_) => Err(TryLockError(())),
        }
    }

    /// The value, through a mutable borrow of the lock: no locking is
    /// needed, since nobody else can hold it.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

impl<T: Default> Default for RwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for RwLock<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("RwLock");
        match self.try_read() {
            Ok(guard) => d.field("value", &&*guard),
            Err(_) => d.field("value", &format_args!("<locked>")),
        };
        d.finish()
    }
}

/// Shared access to an [`RwLock`]'s value, released when dropped.
#[must_use = "the lock is released at once if the guard is not held"]
pub struct RwLockReadGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
}

// SAFETY: the guard hands out `&T` only.
unsafe impl<T: ?Sized + Sync> Sync for RwLockReadGuard<'_, T> {}
// SAFETY: dropping it on another thread releases a permit, which any thread
// may do; it gives that thread `&T`, which needs `T: Sync`.
unsafe impl<T: ?Sized + Sync> Send for RwLockReadGuard<'_, T> {}

impl<T: ?Sized> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: a reader's permit: no writer holds the lock.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.sem.release(1);
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwLockReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// Exclusive access to an [`RwLock`]'s value, released when dropped.
#[must_use = "the lock is released at once if the guard is not held"]
pub struct RwLockWriteGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
}

// SAFETY: the guard hands out `&T` to whoever shares it.
unsafe impl<T: ?Sized + Send + Sync> Sync for RwLockWriteGuard<'_, T> {}
// SAFETY: it hands out `&mut T` on the thread that holds it, like moving
// the value there.
unsafe impl<T: ?Sized + Send + Sync> Send for RwLockWriteGuard<'_, T> {}

impl<T: ?Sized> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: every permit is held by this guard.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and `&mut self` makes this the only borrow.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.sem.release(MAX_READS);
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwLockWriteGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}
