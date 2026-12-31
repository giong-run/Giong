//! [`Notify`]: wake one task or all of them, without data.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::task::{Context, Poll};

use super::shim::{const_unless_loom, lock, AtomicUsize, Mutex, MutexGuard, Ordering};
use super::wait::{self, List, Waiter, WakeList};
use crate::companion::kept_waker;

// The state word: the generation of `notify_waiters` above two flags.
//
// * `PERMIT`: a `notify_one` found nobody waiting and left a permit for the
//   next `notified()` to consume. Set only while `WAITING` is clear.
// * `WAITING`: the list of waiters is not empty. Set and cleared only under
//   the list's lock.
// * The generation goes up by one on every `notify_waiters`. A `Notified`
//   remembers the generation it was made in: once the word shows another,
//   it is complete, whether or not it had been polled.
const PERMIT: usize = 1;
const WAITING: usize = 2;
const GEN_ONE: usize = 4;

/// Wakes tasks waiting for something to happen, without passing a value:
/// "the config changed", "there is work", "shut down".
///
/// * [`notify_one`](Self::notify_one) wakes the task that has waited
///   longest; if none waits, it stores one permit, and the next
///   [`notified`](Self::notified) completes at once (permits do not add up:
///   there is at most one).
/// * [`notify_waiters`](Self::notify_waiters) wakes every
///   [`Notified`] made before the call, polled yet or not, and stores
///   nothing.
///
/// Make the `Notified` first, then check the condition, then await it: a
/// notification sent in between is not lost.
///
/// `Send` and `Sync`; `new` is a `const fn`. Waking with nobody waiting is
/// one atomic operation.
///
/// ```
/// use std::sync::Arc;
/// use giong::sync::Notify;
///
/// giong::block_on(async {
///     let ready = Arc::new(Notify::new());
///     let waiter = {
///         let ready = ready.clone();
///         giong::spawn(async move {
///             ready.notified().await;
///             "woken"
///         })
///     };
///     ready.notify_one();
///     assert_eq!(waiter.await.unwrap(), "woken");
/// });
/// ```
pub struct Notify {
    state: AtomicUsize,
    waiters: Mutex<List>,
}

impl Notify {
    const_unless_loom! {
        /// Creates a `Notify` with no permit stored.
        pub fn new() -> Self {
            Self {
                state: AtomicUsize::new(0),
                waiters: Mutex::new(List::new()),
            }
        }
    }

    /// Waits for a notification. The returned future takes part from the
    /// moment it is made: a [`notify_waiters`](Self::notify_waiters) after
    /// that completes it even if it was not polled yet.
    pub fn notified(&self) -> Notified<'_> {
        Notified {
            notify: self,
            generation: self.state.load(Ordering::Acquire) & !(PERMIT | WAITING),
            node: Waiter::new(),
            queued: false,
        }
    }

    /// Wakes the task that has waited longest, or stores a permit for the
    /// next one if none waits.
    pub fn notify_one(&self) {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            if state & WAITING != 0 {
                break;
            }
            if state & PERMIT != 0 {
                // Already stored. The swap keeps this call ordered after the
                // writes before it for whoever consumes the permit.
                match self.state.compare_exchange_weak(
                    state,
                    state,
                    Ordering::Release,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(now) => state = now,
                }
                continue;
            }
            match self.state.compare_exchange_weak(
                state,
                state | PERMIT,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(now) => state = now,
            }
        }
        let list = lock(&self.waiters);
        self.notify_one_locked(list);
    }

    /// `notify_one` with the lock held: wakes the first waiter, or stores a
    /// permit if the list is empty after all. Releases the lock.
    fn notify_one_locked<'a>(&'a self, mut list: MutexGuard<'a, List>) {
        let mut wakers = WakeList::new();
        loop {
            let Some(node) = list.front() else {
                // `WAITING` is clear (it is cleared with the last node), and
                // nobody sets it without the lock we hold.
                self.state.fetch_or(PERMIT, Ordering::AcqRel);
                break;
            };
            // A node made in an earlier generation than the word shows now
            // was notified by a `notify_waiters` that counted its generation
            // but has not taken the lock yet (nodes are queued only in the
            // generation they were made in): it is complete already, and
            // this notification is not its. Such nodes are at the front
            // (the list is in generation order): finish them as that call
            // would, and give ours to the first node after them.
            let current = self.state.load(Ordering::Acquire) & !(PERMIT | WAITING);
            // SAFETY: linked, and we hold the lock.
            let stale = unsafe { node.as_ref().links().tag } != current;
            if stale && !wakers.has_room() {
                drop(list);
                wakers.wake_all();
                list = lock(&self.waiters);
                continue;
            }
            list.pop_front();
            if list.is_empty() {
                self.state.fetch_and(!WAITING, Ordering::AcqRel);
            }
            let state = if stale { wait::DONE_ALL } else { wait::DONE };
            // SAFETY: just unlinked under our lock.
            unsafe { wait::finish(node, state, &mut wakers) };
            if !stale {
                break;
            }
        }
        drop(list);
        wakers.wake_all();
    }

    /// Wakes every [`Notified`] made before this call, and stores no permit.
    pub fn notify_waiters(&self) {
        let before = self.state.fetch_add(GEN_ONE, Ordering::AcqRel);
        if before & WAITING == 0 {
            return;
        }
        let ours = (before & !(PERMIT | WAITING)).wrapping_add(GEN_ONE);
        let mut wakers = WakeList::new();
        let mut list = lock(&self.waiters);
        loop {
            let mut full = false;
            while let Some(node) = list.front() {
                // SAFETY: linked, and we hold the lock.
                let generation = unsafe { node.as_ref().links().tag };
                // Nodes are queued in the generation they were made in,
                // which only grows, so the list is in generation order. One
                // made in our generation or later came after our increment:
                // not ours to wake. One made earlier is, even if it predates
                // another `notify_waiters` still waiting for the lock.
                if (ours.wrapping_sub(generation) as isize) <= 0 {
                    break;
                }
                if !wakers.has_room() {
                    full = true;
                    break;
                }
                list.pop_front();
                // SAFETY: just unlinked under our lock.
                unsafe { wait::finish(node, wait::DONE_ALL, &mut wakers) };
            }
            if list.is_empty() {
                self.state.fetch_and(!WAITING, Ordering::AcqRel);
            }
            drop(list);
            wakers.wake_all();
            if !full {
                return;
            }
            list = lock(&self.waiters);
        }
    }
}

impl Default for Notify {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Notify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.load(Ordering::Relaxed);
        f.debug_struct("Notify")
            .field("permit", &(state & PERMIT != 0))
            .field("waiting", &(state & WAITING != 0))
            .finish()
    }
}

/// The future of [`Notify::notified`].
///
/// Cancel safe, and dropping it loses nothing: a `notify_one` it was woken
/// by but did not report goes on to the next waiter (or back to a permit).
#[must_use = "futures do nothing unless awaited"]
pub struct Notified<'a> {
    notify: &'a Notify,
    /// The generation of `notify_waiters` when this was made.
    generation: usize,
    node: Waiter,
    queued: bool,
}

impl Notified<'_> {
    fn check(&self, state: usize) -> bool {
        state & !(PERMIT | WAITING) != self.generation
    }
}

impl Future for Notified<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: nothing is moved out; the node stays pinned while linked
        // (`Drop` unlinks it).
        let this = unsafe { self.get_unchecked_mut() };
        let notify = this.notify;
        if this.queued {
            if this.node.state.load(Ordering::Acquire) != wait::WAITING {
                this.queued = false;
                return Poll::Ready(());
            }
            let list = lock(&notify.waiters);
            if this.node.state.load(Ordering::Acquire) != wait::WAITING {
                this.queued = false;
                return Poll::Ready(());
            }
            // SAFETY: still linked, and we hold the lock.
            let old = unsafe { this.node.set_waker(cx.waker()) };
            drop(list);
            drop(old);
            return Poll::Pending;
        }
        // Fast paths: a `notify_waiters` since this was made, or a permit.
        let mut state = notify.state.load(Ordering::Acquire);
        loop {
            if this.check(state) {
                return Poll::Ready(());
            }
            if state & PERMIT == 0 {
                break;
            }
            match notify.state.compare_exchange_weak(
                state,
                state & !PERMIT,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Poll::Ready(()),
                Err(now) => state = now,
            }
        }
        let mut list = lock(&notify.waiters);
        let mut state = notify.state.load(Ordering::Acquire);
        loop {
            if this.check(state) {
                return Poll::Ready(());
            }
            let (next, ready) = if state & PERMIT != 0 {
                (state & !PERMIT, true)
            } else {
                (state | WAITING, false)
            };
            match notify.state.compare_exchange_weak(
                state,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) if ready => return Poll::Ready(()),
                Ok(_) => break,
                Err(now) => state = now,
            }
        }
        // SAFETY: we hold the lock; the node is pinned in this future and
        // `Drop` unlinks it before it goes.
        unsafe {
            let links = this.node.links();
            links.tag = this.generation;
            links.waker = Some(kept_waker(cx.waker()));
            list.push_back(NonNull::from(&this.node));
        }
        this.queued = true;
        drop(list);
        Poll::Pending
    }
}

impl Drop for Notified<'_> {
    fn drop(&mut self) {
        if !self.queued {
            return;
        }
        let notify = self.notify;
        let mut list = lock(&notify.waiters);
        // SAFETY: the node is ours, alive, and linked (if at all) in this
        // list; we hold the lock.
        if unsafe { list.remove(NonNull::from(&self.node)) } {
            if list.is_empty() {
                notify.state.fetch_and(!WAITING, Ordering::AcqRel);
            }
            return;
        }
        // Woken but never reported: a `notify_one` goes on to the next.
        if self.node.state.load(Ordering::Acquire) == wait::DONE {
            notify.notify_one_locked(list);
        }
    }
}
