//! The atomics, mutex and cell the waiting primitives of `giong::sync` use:
//! the standard library's, or loom's under the loom models
//! (`RUSTFLAGS="--cfg loom" cargo test --release --lib sync::`).

#[cfg(all(loom, test))]
pub(crate) use loom::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex, MutexGuard,
};
#[cfg(not(all(loom, test)))]
pub(crate) use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex, MutexGuard,
};

/// Locks `mutex`, ignoring poisoning: nothing these primitives do while
/// they hold a lock can leave its data half changed.
#[inline]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// `atomic` as the standard library's, for the wait guard's thread, which
/// loom does not model.
#[cfg(not(all(loom, test)))]
pub(crate) fn plain(atomic: &AtomicUsize) -> Option<&std::sync::atomic::AtomicUsize> {
    Some(atomic)
}

#[cfg(all(loom, test))]
pub(crate) fn plain(_: &AtomicUsize) -> Option<&std::sync::atomic::AtomicUsize> {
    None
}

/// An `UnsafeCell` with loom's access tracking under the loom models.
#[cfg(not(all(loom, test)))]
pub(crate) struct Cell<T>(std::cell::UnsafeCell<T>);

#[cfg(not(all(loom, test)))]
impl<T> Cell<T> {
    #[inline]
    pub(crate) const fn new(value: T) -> Self {
        Self(std::cell::UnsafeCell::new(value))
    }

    #[inline]
    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        f(self.0.get())
    }
}

#[cfg(all(loom, test))]
pub(crate) struct Cell<T>(loom::cell::UnsafeCell<T>);

#[cfg(all(loom, test))]
impl<T> Cell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(loom::cell::UnsafeCell::new(value))
    }

    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        self.0.with_mut(f)
    }
}

/// Declares a `const fn` that loom cannot make `const` (its atomics and
/// mutex have no `const` constructors): `const` normally, plain under the
/// loom models.
macro_rules! const_unless_loom {
    ($(#[$meta:meta])* $vis:vis fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block) => {
        #[cfg(not(all(loom, test)))]
        $(#[$meta])*
        $vis const fn $name($($arg: $ty),*) -> $ret $body

        #[cfg(all(loom, test))]
        $(#[$meta])*
        $vis fn $name($($arg: $ty),*) -> $ret $body
    };
}
pub(crate) use const_unless_loom;
