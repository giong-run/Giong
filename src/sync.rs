//! Message passing and waiting between tasks — on the same worker, across
//! workers, or from threads outside the runtime.
//!
//! Workers share nothing by default; when they do need to talk, they send
//! messages. giong's wakers are thread-safe, so the receiving task is woken
//! correctly no matter which thread the message comes from.
//!
//! * Channels: [`mpsc`] (many senders, one receiver), [`oneshot`] (one
//!   value), [`broadcast`] (every receiver gets every value) and [`watch`]
//!   (the latest value).
//! * Waiting for each other: [`Mutex`] and [`RwLock`] for data a task holds
//!   across an `.await`, [`Semaphore`] to limit how many tasks do something
//!   at once, and [`Notify`] to wake tasks without passing data.
//!
//! The types here are `Send` and `Sync` and serve tasks of every worker:
//! waiters are queued in order, inside their own futures (waiting
//! allocates nothing), and taking or giving back a lock or a permit with
//! nobody waiting is a single atomic compare-and-swap. Each `async fn` says
//! whether it is cancel safe.

mod bounded;
pub mod broadcast;
#[cfg(feature = "unstable-local-sync")]
pub mod local;
#[cfg(all(loom, test))]
mod loom_models;
mod mutex;
mod notify;
pub mod oneshot;
mod rwlock;
mod semaphore;
mod shim;
mod wait;
pub mod watch;

pub(crate) use wait::{CLOSED, DONE as GRANTED};

pub use mutex::{Mutex, MutexGuard, OwnedMutexGuard, TryLockError};
pub use notify::{Notified, Notify};
pub use rwlock::{RwLock, RwLockReadGuard, RwLockWriteGuard};
pub use semaphore::{AcquireError, OwnedPermit, Permit, Semaphore, TryAcquireError};

pub mod mpsc {
    //! Multi-producer, single-consumer channels: [`unbounded`] takes every
    //! value it is sent, [`bounded`] holds a fixed number of values and makes
    //! senders wait.
    //!
    //! Tokio's `mpsc::channel(n)` is [`bounded`]`(n)` here, and its
    //! `unbounded_channel()` is [`unbounded`]`()`.
    //!
    //! The halves of the bounded channel are [`Sender`] and [`Receiver`], as in
    //! Tokio, so the short name is the channel that holds its memory to a
    //! bound; the unbounded ones are [`UnboundedSender`] and
    //! [`UnboundedReceiver`].

    pub use super::bounded::{bounded, Receiver, Sender, TrySendError};

    use std::collections::VecDeque;
    use std::fmt;
    use std::future::poll_fn;
    use std::sync::Arc;
    use std::task::{Poll, Waker};

    use super::shim::{AtomicUsize, Mutex, MutexGuard, Ordering};
    use crate::executor::store_waker;
    pub(super) use armed::Armed;

    struct State<T> {
        queue: VecDeque<T>,
        rx_waker: Option<Waker>,
        senders: usize,
        rx_alive: bool,
    }

    struct Shared<T> {
        state: Mutex<State<T>>,
        /// Whether a receive may wait without the lock (see [`Armed`]).
        armed: Armed,
    }

    impl<T> Shared<T> {
        fn lock(&self) -> MutexGuard<'_, State<T>> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    mod armed {
        use std::mem::ManuallyDrop;
        use std::task::Waker;

        use super::{AtomicUsize, Ordering};

        /// Lets a receiver that finds its channel empty wait without taking
        /// the channel's lock, when the waker it stored last is still there.
        ///
        /// The flag is written only with the channel's lock held: set by the
        /// receiver when it stores its waker in the channel and the queue is
        /// empty (also right after it took every queued value), cleared by
        /// every sender that takes that waker (a send, the last sender
        /// gone). A receiver that reads it set without the lock therefore
        /// knows that its waker is in the channel and that no sender has
        /// taken it yet: the next value or the last sender's drop takes it
        /// and wakes it, so it can wait at once. A receiver that reads it
        /// clear takes the lock, as it always did. The read is one load
        /// where the lock was a compare-and-swap and a swap.
        ///
        /// The receiver keeps a copy of the waker it stored, without a
        /// reference count, only to tell with `will_wake` whether the task
        /// polling it now is the one that waker wakes; the copy is never
        /// woken, cloned or dropped. While the flag is set the channel
        /// holds the waker itself, unchanged, so the copy names a live
        /// waker whenever it is compared.
        pub(crate) struct Armed(AtomicUsize);

        impl Armed {
            pub(crate) fn new() -> Self {
                Self(AtomicUsize::new(0))
            }

            /// With the lock held, after storing the waker and seeing the
            /// queue empty.
            pub(crate) fn set(&self) {
                self.0.store(1, Ordering::Relaxed);
            }

            /// With the lock held, when a sender takes the stored waker.
            pub(crate) fn clear(&self) {
                self.0.store(0, Ordering::Relaxed);
            }

            /// Without the lock: whether the channel still holds the waker
            /// `stored` copies and nothing has arrived since it was stored.
            /// Every sender that clears the flag also wakes that waker,
            /// and a receiver polled because of that wake-up reads it
            /// after the clear (the wake-up orders the two), so the load
            /// needs no ordering of its own.
            #[allow(clippy::disallowed_methods)] // one bound to a grant takes the lock
            pub(crate) fn still(&self, stored: &Copied, waker: &Waker) -> bool {
                self.0.load(Ordering::Acquire) != 0
                    && stored.0.as_ref().is_some_and(|w| w.will_wake(waker))
            }
        }

        /// A copy of a stored waker, without its own reference count: for
        /// `will_wake` only (see [`Armed`]).
        pub(crate) struct Copied(Option<ManuallyDrop<Waker>>);

        // SAFETY: the copy is only ever compared (two pointers), never
        // woken, cloned or dropped, so sharing or moving it reaches nothing
        // behind its pointers.
        unsafe impl Send for Copied {}
        // SAFETY: as above.
        unsafe impl Sync for Copied {}

        impl Copied {
            pub(crate) fn none() -> Self {
                Self(None)
            }

            /// Remembers `waker`, just stored in the channel.
            pub(crate) fn note(&mut self, waker: &Waker) {
                // SAFETY: a bitwise copy of the waker, never dropped
                // (`ManuallyDrop`), woken or cloned: its reference count
                // stays the stored waker's own.
                self.0 = Some(ManuallyDrop::new(unsafe { std::ptr::read(waker) }));
            }
        }
    }

    /// Stores `cx`'s waker as the receiver's (cloned only when it changed),
    /// remembers it in `stored`, and arms the channel: called with the lock
    /// held and the queue empty. Returns the waker it replaces, to be
    /// dropped after the lock is released: dropping the last waker of a task
    /// may run arbitrary code.
    #[inline]
    pub(super) fn arm(
        slot: &mut Option<Waker>,
        armed: &Armed,
        stored: &mut armed::Copied,
        waker: &Waker,
    ) -> Option<Waker> {
        let old = store_waker(slot, waker);
        if let Some(w) = slot {
            stored.note(w);
        }
        armed.set();
        old
    }

    pub(super) use armed::Copied;

    /// Takes the receiver's waker for a sender, with the lock held, and
    /// disarms the channel if it was armed: a set flag always has its
    /// waker in the slot, so a slot found empty needs no store.
    #[inline]
    pub(super) fn take_waker(slot: &mut Option<Waker>, armed: &Armed) -> Option<Waker> {
        let waker = slot.take();
        if waker.is_some() {
            armed.clear();
        }
        waker
    }

    /// Creates an unbounded channel: [`UnboundedSender::send`] never waits, and
    /// values queue up until the receiver takes them. Use [`bounded`] when
    /// the senders can outrun the receiver.
    pub fn unbounded<T>() -> (UnboundedSender<T>, UnboundedReceiver<T>) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                rx_waker: None,
                senders: 1,
                rx_alive: true,
            }),
            armed: Armed::new(),
        });
        (
            UnboundedSender {
                shared: shared.clone(),
            },
            UnboundedReceiver {
                shared,
                taken: std::sync::Mutex::new(VecDeque::new()),
                stored: Copied::none(),
            },
        )
    }

    /// The sending half. Cheap to clone; `Send` when `T` is.
    pub struct UnboundedSender<T> {
        shared: Arc<Shared<T>>,
    }

    /// The receiving half.
    pub struct UnboundedReceiver<T> {
        shared: Arc<Shared<T>>,
        /// Values already taken from the shared queue, oldest first. The
        /// receiver empties the shared queue in one go when this runs dry,
        /// so it takes the lock once per batch rather than once per value,
        /// and senders on other threads rarely find the lock held. A
        /// `Mutex` only for its auto traits: it is reached through
        /// `&mut self` with `get_mut`, which never locks.
        taken: std::sync::Mutex<VecDeque<T>>,
        /// The waker last stored in the channel (see [`Armed`]).
        stored: Copied,
    }

    /// Returned by [`UnboundedSender::send`] and [`Sender::send`] when the receiver
    /// is gone; holds the value.
    pub struct SendError<T>(pub T);

    impl<T> fmt::Debug for SendError<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("SendError(..)")
        }
    }

    impl<T> fmt::Display for SendError<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("sending on a closed channel")
        }
    }

    impl<T> std::error::Error for SendError<T> {}

    /// Why [`UnboundedReceiver::try_recv`] or [`Receiver::try_recv`] returned
    /// no value.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TryRecvError {
        /// No value is waiting; a sender is still alive.
        Empty,
        /// Every sender is gone and every value has been received: no value
        /// will ever come.
        Closed,
    }

    impl fmt::Display for TryRecvError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                TryRecvError::Empty => f.write_str("no value is waiting"),
                TryRecvError::Closed => f.write_str("the channel is closed"),
            }
        }
    }

    impl std::error::Error for TryRecvError {}

    impl<T> UnboundedSender<T> {
        /// Sends a value without blocking. Fails if the receiver was dropped.
        pub fn send(&self, value: T) -> Result<(), SendError<T>> {
            let waker = {
                let mut state = self.shared.lock();
                if !state.rx_alive {
                    return Err(SendError(value));
                }
                state.queue.push_back(value);
                take_waker(&mut state.rx_waker, &self.shared.armed)
            };
            // Woken outside the lock.
            if let Some(waker) = waker {
                crate::executor::wake(waker);
            }
            Ok(())
        }
    }

    impl<T> Clone for UnboundedSender<T> {
        fn clone(&self) -> Self {
            self.shared.lock().senders += 1;
            Self {
                shared: self.shared.clone(),
            }
        }
    }

    impl<T> Drop for UnboundedSender<T> {
        fn drop(&mut self) {
            let waker = {
                let mut state = self.shared.lock();
                state.senders -= 1;
                if state.senders == 0 {
                    take_waker(&mut state.rx_waker, &self.shared.armed)
                } else {
                    None
                }
            };
            if let Some(waker) = waker {
                crate::executor::wake(waker);
            }
        }
    }

    impl<T> UnboundedReceiver<T> {
        /// Receives the next value, or `None` once every sender is gone and
        /// the channel is empty.
        ///
        /// A value that is ready at once costs the task one unit of its
        /// budget (128 per turn), as socket operations do: after that `recv`
        /// yields to the worker's other tasks first, so a channel kept full
        /// cannot starve them. To drain what is queued without yielding, use
        /// [`try_recv`](Self::try_recv). Do not poll it from another executor
        /// inside a giong task: once the budget is spent, that executor would
        /// poll it forever.
        ///
        /// Cancel safe: if the future is dropped, no value is lost; the next
        /// call returns it.
        pub async fn recv(&mut self) -> Option<T> {
            poll_fn(|cx| {
                let taken = self.taken.get_mut().unwrap_or_else(|e| e.into_inner());
                if taken.is_empty() {
                    // Nothing came since this task last stored its waker:
                    // wait, without the lock.
                    if self.shared.armed.still(&self.stored, cx.waker()) {
                        return Poll::Pending;
                    }
                    // Declared first, so dropped after the lock.
                    let _old;
                    let mut state = self.shared.lock();
                    if state.queue.is_empty() {
                        if state.senders == 0 {
                            return Poll::Ready(None);
                        }
                        _old = arm(
                            &mut state.rx_waker,
                            &self.shared.armed,
                            &mut self.stored,
                            cx.waker(),
                        );
                        return Poll::Pending;
                    }
                    std::mem::swap(&mut state.queue, taken);
                    // The queue is empty now: store the waker already, so
                    // that the receive after the last of these values can
                    // wait without the lock. A value sent meanwhile wakes
                    // the task once, while it still has values to take.
                    if state.senders > 0 {
                        _old = arm(
                            &mut state.rx_waker,
                            &self.shared.armed,
                            &mut self.stored,
                            cx.waker(),
                        );
                    }
                }
                // A value that is ready at once counts against the task's
                // budget: a receiver that other threads keep fed must still
                // let the worker's other tasks and its event loop run.
                if !crate::driver::spend_or_yield(cx) {
                    return Poll::Pending;
                }
                Poll::Ready(taken.pop_front())
            })
            .await
        }

        /// Takes a value if one is waiting, without waiting for one. Fails
        /// with [`TryRecvError::Empty`] if none is, and with
        /// [`TryRecvError::Closed`] once every sender is gone and the channel
        /// is empty, when [`recv`](Self::recv) would return `None`.
        pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
            let taken = self.taken.get_mut().unwrap_or_else(|e| e.into_inner());
            if let Some(value) = taken.pop_front() {
                return Ok(value);
            }
            let mut state = self.shared.lock();
            std::mem::swap(&mut state.queue, taken);
            match taken.pop_front() {
                Some(value) => Ok(value),
                None if state.senders == 0 => Err(TryRecvError::Closed),
                None => Err(TryRecvError::Empty),
            }
        }
    }

    impl<T> Drop for UnboundedReceiver<T> {
        fn drop(&mut self) {
            let leftover = {
                let mut state = self.shared.lock();
                state.rx_alive = false;
                (state.rx_waker.take(), std::mem::take(&mut state.queue))
            };
            // Dropped outside the lock: destructors may send on this channel,
            // and so may what goes with the last waker of a task.
            drop(leftover);
        }
    }
}
