//! A channel that holds one value, the latest: receivers see changes, not
//! every value. For configuration, state, "shutting down" flags.
//!
//! ```
//! use giong::sync::watch;
//!
//! giong::block_on(async {
//!     let (tx, mut rx) = watch::channel("starting");
//!     let task = giong::spawn(async move {
//!         while rx.changed().await.is_ok() {
//!             if *rx.borrow() == "ready" {
//!                 return true;
//!             }
//!         }
//!         false
//!     });
//!     tx.send("loading");
//!     tx.send("ready");
//!     assert!(task.await.unwrap());
//! });
//! ```
//!
//! Differences from Tokio's `watch`, on purpose:
//!
//! * The value is held as an `Arc<T>`, and [`borrow`](Receiver::borrow)
//!   returns that `Arc`: a snapshot, not a read guard. A receiver can keep
//!   it as long as it likes, across awaits too, and never holds up a sender
//!   on another worker.
//! * [`Sender::send`] always stores the value, even when no receiver is
//!   alive, so a receiver made later by [`Sender::subscribe`] sees it.

use std::fmt;
use std::sync::Arc;

use super::notify::Notify;
use super::shim::{lock, AtomicUsize, Mutex, Ordering};

/// The version word: the number of values sent, shifted left by one, and
/// whether every sender is gone.
const CLOSED: usize = 1;
const STEP: usize = 2;

struct Shared<T> {
    value: Mutex<Arc<T>>,
    /// Changed only with `value`'s lock held, so a value read under the
    /// lock and the version read with it belong together.
    version: AtomicUsize,
    changed: Notify,
    senders: AtomicUsize,
    receivers: AtomicUsize,
    receivers_gone: Notify,
}

impl<T> Shared<T> {
    fn borrow(&self) -> Arc<T> {
        lock(&self.value).clone()
    }
}

/// Creates a channel holding `init`. The receiver counts `init` as seen.
pub fn channel<T>(init: T) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        value: Mutex::new(Arc::new(init)),
        version: AtomicUsize::new(0),
        changed: Notify::new(),
        senders: AtomicUsize::new(1),
        receivers: AtomicUsize::new(1),
        receivers_gone: Notify::new(),
    });
    (
        Sender {
            shared: shared.clone(),
        },
        Receiver { shared, seen: 0 },
    )
}

/// The sending half. Cheap to clone; the channel closes when every
/// `Sender` is gone. `Send` and `Sync` when `T` is `Send + Sync`.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// The receiving half. Cheap to clone: each clone keeps its own record of
/// what it has seen. `Send` and `Sync` when `T` is `Send + Sync`.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    /// The version this receiver has seen, without the `CLOSED` bit.
    seen: usize,
}

/// Every [`Sender`] was dropped, and the latest value has been seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecvError(());

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("every sender was dropped")
    }
}

impl std::error::Error for RecvError {}

impl<T> Sender<T> {
    /// Replaces the value and wakes the receivers waiting in
    /// [`Receiver::changed`]. The value is stored whether or not a receiver
    /// is alive. The old value is dropped once no receiver holds it.
    pub fn send(&self, value: T) {
        let value = Arc::new(value);
        let old = {
            let mut slot = lock(&self.shared.value);
            self.shared.version.fetch_add(STEP, Ordering::Release);
            std::mem::replace(&mut *slot, value)
        };
        self.shared.changed.notify_waiters();
        // Outside the lock: its destructor may use this channel. After the
        // wake-ups: it may panic.
        drop(old);
    }

    /// Changes the value in place and wakes the receivers. The value is
    /// cloned first only if a receiver still holds the current one (from
    /// [`borrow`](Receiver::borrow)). Senders on other threads wait while
    /// `modify` runs: keep it short, and do not use this channel inside it
    /// (that deadlocks). If `modify` panics, the receivers are not woken and
    /// the value stays as `modify` left it.
    pub fn send_modify(&self, modify: impl FnOnce(&mut T))
    where
        T: Clone,
    {
        {
            let mut slot = lock(&self.shared.value);
            modify(Arc::make_mut(&mut slot));
            self.shared.version.fetch_add(STEP, Ordering::Release);
        }
        self.shared.changed.notify_waiters();
    }

    /// The current value.
    pub fn borrow(&self) -> Arc<T> {
        self.shared.borrow()
    }

    /// A new receiver, which counts the current value as seen.
    pub fn subscribe(&self) -> Receiver<T> {
        self.shared.receivers.fetch_add(1, Ordering::Relaxed);
        // Read after the count went up, so a value sent before now is
        // counted as seen and a later one wakes it.
        let seen = self.shared.version.load(Ordering::Acquire) & !CLOSED;
        Receiver {
            shared: self.shared.clone(),
            seen,
        }
    }

    /// How many receivers are alive.
    pub fn receiver_count(&self) -> usize {
        self.shared.receivers.load(Ordering::Acquire)
    }

    /// Waits until every receiver is dropped.
    ///
    /// Cancel safe: it changes nothing.
    pub async fn closed(&self) {
        loop {
            let gone = self.shared.receivers_gone.notified();
            if self.shared.receivers.load(Ordering::Acquire) == 0 {
                return;
            }
            gone.await;
        }
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.version.fetch_or(CLOSED, Ordering::Release);
            self.shared.changed.notify_waiters();
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender")
            .field("value", &self.borrow())
            .finish()
    }
}

impl<T> Receiver<T> {
    /// The current value, a snapshot that the receiver may keep. Does not
    /// mark it as seen; [`borrow_and_update`](Self::borrow_and_update) does.
    pub fn borrow(&self) -> Arc<T> {
        self.shared.borrow()
    }

    /// The current value, marked as seen: [`changed`](Self::changed) waits
    /// for the next one.
    pub fn borrow_and_update(&mut self) -> Arc<T> {
        let slot = lock(&self.shared.value);
        self.seen = self.shared.version.load(Ordering::Acquire) & !CLOSED;
        slot.clone()
    }

    /// Whether a value this receiver has not seen is waiting. Fails once
    /// every sender is gone and the latest value has been seen.
    pub fn has_changed(&self) -> Result<bool, RecvError> {
        let version = self.shared.version.load(Ordering::Acquire);
        if version & !CLOSED != self.seen {
            Ok(true)
        } else if version & CLOSED != 0 {
            Err(RecvError(()))
        } else {
            Ok(false)
        }
    }

    /// Waits for a value this receiver has not seen, and marks it as seen;
    /// read it with [`borrow`](Self::borrow). Returns at once if one is
    /// already waiting. Fails once every sender is gone and the latest value
    /// has been seen. Several sends while the receiver was busy count as one
    /// change.
    ///
    /// A change that is there at once costs the task one unit of its budget
    /// (128 per turn), as a channel receive does.
    ///
    /// Cancel safe: a dropped call marks nothing as seen.
    pub async fn changed(&mut self) -> Result<(), RecvError> {
        loop {
            // Made before the check, so a send between the two wakes it.
            let changed = self.shared.changed.notified();
            let version = self.shared.version.load(Ordering::Acquire);
            if version & !CLOSED != self.seen {
                // Ready at once: counts against the task's budget, as a
                // channel receive does, so a sender on another thread that
                // keeps changing the value cannot hold the worker.
                if !budget_spent().await {
                    continue;
                }
                self.seen = version & !CLOSED;
                return Ok(());
            }
            if version & CLOSED != 0 {
                return Err(RecvError(()));
            }
            changed.await;
        }
    }
}

/// Takes one unit of the task's budget: `true` at once if there was one,
/// or `false` after yielding to the worker's other tasks once.
async fn budget_spent() -> bool {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            return std::task::Poll::Ready(false);
        }
        if crate::driver::spend_or_yield(cx) {
            return std::task::Poll::Ready(true);
        }
        yielded = true;
        std::task::Poll::Pending
    })
    .await
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        self.shared.receivers.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: self.shared.clone(),
            seen: self.seen,
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        if self.shared.receivers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.receivers_gone.notify_waiters();
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver")
            .field("value", &self.borrow())
            .finish()
    }
}
