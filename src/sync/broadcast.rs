//! A channel where every receiver gets every value: events, chat rooms,
//! invalidations fanned out to many tasks.
//!
//! The channel keeps the last `capacity` values. A receiver that falls
//! further behind than that loses the oldest ones and is told how many with
//! [`RecvError::Lagged`], then carries on from the oldest value still held;
//! a slow receiver never makes the sender wait or the memory grow.
//!
//! Each receiver gets its own clone of each value (the last receiver to
//! take a value gets the original, without a clone). For large values send
//! an `Arc`.
//!
//! ```
//! use giong::sync::broadcast;
//!
//! giong::block_on(async {
//!     let (tx, mut a) = broadcast::channel(16);
//!     let mut b = tx.subscribe();
//!     tx.send("hello").unwrap();
//!     assert_eq!(a.recv().await, Ok("hello"));
//!     assert_eq!(b.recv().await, Ok("hello"));
//!     drop(tx);
//!     assert_eq!(a.recv().await, Err(broadcast::RecvError::Closed));
//! });
//! ```

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::shim::{lock, AtomicUsize, Mutex, MutexGuard, Ordering};
use super::wait::{self, List, Waiter, WakeList};
use crate::companion::kept_waker;

struct Shared<T> {
    slots: Box<[Mutex<Slot<T>>]>,
    /// `slots.len() - 1`; the length is a power of two.
    mask: u64,
    tail: Mutex<Tail>,
    senders: AtomicUsize,
}

struct Tail {
    /// The position the next value is written at.
    pos: u64,
    receivers: usize,
    closed: bool,
    /// Receivers waiting for the value at `pos`.
    waiters: List,
}

struct Slot<T> {
    /// The position of the value held, or of a value never written yet (a
    /// position one lap before the first that lands here).
    pos: u64,
    /// Receivers that have not taken this value yet.
    remaining: usize,
    value: Option<T>,
}

impl<T> Shared<T> {
    fn capacity(&self) -> u64 {
        self.mask + 1
    }

    fn slot(&self, pos: u64) -> &Mutex<Slot<T>> {
        &self.slots[(pos & self.mask) as usize]
    }
}

/// Creates a channel that keeps the last `capacity` values, rounded up to a
/// power of two.
///
/// # Panics
///
/// If `capacity` is 0, or more than `usize::MAX / 2`.
pub fn channel<T: Clone>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    assert!(
        capacity > 0,
        "a broadcast channel needs a capacity of at least 1"
    );
    assert!(
        capacity <= usize::MAX / 2,
        "a broadcast channel holds at most usize::MAX / 2 values"
    );
    let len = capacity.next_power_of_two();
    let slots = (0..len)
        .map(|i| {
            Mutex::new(Slot {
                pos: (i as u64).wrapping_sub(len as u64),
                remaining: 0,
                value: None,
            })
        })
        .collect();
    let shared = Arc::new(Shared {
        slots,
        mask: len as u64 - 1,
        tail: Mutex::new(Tail {
            pos: 0,
            receivers: 1,
            closed: false,
            waiters: List::new(),
        }),
        senders: AtomicUsize::new(1),
    });
    (
        Sender {
            shared: shared.clone(),
        },
        Receiver { shared, next: 0 },
    )
}

/// The sending half. Cheap to clone; the channel closes when every `Sender`
/// is gone. `Send` and `Sync` when `T` is `Send`.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// The receiving half: receives every value sent after it was made. `Send`
/// and `Sync` when `T` is `Send`.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    /// The position of the next value to receive.
    next: u64,
}

/// [`Sender::send`] found no receiver; the value is handed back.
pub struct SendError<T>(pub T);

impl<T> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SendError(..)")
    }
}

impl<T> fmt::Display for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no receiver is subscribed to the channel")
    }
}

impl<T> std::error::Error for SendError<T> {}

/// Why [`Receiver::recv`] returned no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvError {
    /// Every sender is gone and every value has been received.
    Closed,
    /// The receiver fell behind and this many values were dropped before
    /// it got to them. The next call returns the oldest value still held.
    Lagged(u64),
}

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecvError::Closed => f.write_str("the channel is closed"),
            RecvError::Lagged(n) => write!(f, "the receiver lagged behind and missed {n} values"),
        }
    }
}

impl std::error::Error for RecvError {}

/// Why [`Receiver::try_recv`] returned no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryRecvError {
    /// No value is waiting; a sender is still alive.
    Empty,
    /// Every sender is gone and every value has been received.
    Closed,
    /// As [`RecvError::Lagged`].
    Lagged(u64),
}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TryRecvError::Empty => f.write_str("no value is waiting"),
            TryRecvError::Closed => f.write_str("the channel is closed"),
            TryRecvError::Lagged(n) => {
                write!(f, "the receiver lagged behind and missed {n} values")
            }
        }
    }
}

impl std::error::Error for TryRecvError {}

impl<T: Clone> Sender<T> {
    /// Sends `value` to every receiver alive now, and returns how many that
    /// is. Never waits: when the channel is full the oldest value is dropped
    /// (receivers that had not taken it are told they lagged). Fails,
    /// handing the value back, if no receiver is alive.
    pub fn send(&self, value: T) -> Result<usize, SendError<T>> {
        let shared = &*self.shared;
        let mut tail = lock(&shared.tail);
        if tail.receivers == 0 {
            return Err(SendError(value));
        }
        let pos = tail.pos;
        tail.pos += 1;
        let receivers = tail.receivers;
        let old = {
            let mut slot = lock(shared.slot(pos));
            slot.pos = pos;
            slot.remaining = receivers;
            slot.value.replace(value)
        };
        if tail.waiters.is_empty() {
            drop(tail);
        } else {
            wake_all(&shared.tail, tail, wait::DONE, pos + 1);
        }
        // Dropped outside the locks: its destructor may use this channel.
        drop(old);
        Ok(receivers)
    }

    /// A new receiver, which gets every value sent from now on.
    pub fn subscribe(&self) -> Receiver<T> {
        subscribe(&self.shared)
    }

    /// How many receivers are alive.
    pub fn receiver_count(&self) -> usize {
        lock(&self.shared.tail).receivers
    }
}

fn subscribe<T>(shared: &Arc<Shared<T>>) -> Receiver<T> {
    let mut tail = lock(&shared.tail);
    tail.receivers += 1;
    let next = tail.pos;
    drop(tail);
    Receiver {
        shared: shared.clone(),
        next,
    }
}

/// Unlinks every waiter, marks it `state` and wakes it, with the tail's
/// lock held (and released to wake each batch of wakers). A waiter for a
/// position from `end` on queued while the lock was released, having taken
/// what there was: it is left to wait. Woken too, it could come back before
/// the next batch, and this call would go on for as long as enough of them
/// did.
fn wake_all<'a>(mutex: &'a Mutex<Tail>, mut tail: MutexGuard<'a, Tail>, state: usize, end: u64) {
    let mut wakers = WakeList::new();
    loop {
        let mut full = false;
        while let Some(node) = tail.waiters.front() {
            // SAFETY: a linked node is alive and we hold the tail's lock.
            let waits_for = unsafe { node.as_ref().links().tag };
            // Positions only grow, so the list is in their order.
            if (waits_for.wrapping_sub(end as usize) as isize) >= 0 {
                break;
            }
            if !wakers.has_room() {
                full = true;
                break;
            }
            tail.waiters.pop_front();
            // SAFETY: just unlinked under the tail's lock.
            unsafe { wait::finish(node, state, &mut wakers) };
        }
        drop(tail);
        wakers.wake_all();
        if !full {
            return;
        }
        tail = lock(mutex);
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
            let mut tail = lock(&self.shared.tail);
            tail.closed = true;
            // Nobody queues from here on.
            let end = tail.pos + 1;
            wake_all(&self.shared.tail, tail, wait::CLOSED, end);
        }
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").finish_non_exhaustive()
    }
}

/// What a receiver found at its position.
enum Found<T> {
    Value(T),
    /// Nothing yet: the value at this position has not been sent.
    Empty,
    /// The value was overwritten: the receiver lagged.
    Lagged,
}

/// Takes the value at `*next` from its slot, if it is there.
fn take<T: Clone>(slot: &mut Slot<T>, next: &mut u64, capacity: u64) -> Found<T> {
    if slot.pos == *next {
        *next += 1;
        slot.remaining -= 1;
        let value = if slot.remaining == 0 {
            slot.value.take()
        } else {
            slot.value.clone()
        };
        // A value at our position was written while we were subscribed,
        // and we have not taken it: `remaining` counted us, so it is still
        // there.
        return Found::Value(value.expect("a broadcast slot lost its value"));
    }
    if slot.pos.wrapping_add(capacity) == *next {
        Found::Empty
    } else {
        Found::Lagged
    }
}

impl<T: Clone> Receiver<T> {
    /// One attempt to receive. On `Empty` with `node`, queues the node
    /// (under the same lock that saw the channel empty) and returns `None`.
    fn attempt(
        &mut self,
        node: Option<(&Waiter, &Context<'_>)>,
    ) -> Option<Result<T, TryRecvError>> {
        let shared = &*self.shared;
        let next = &mut self.next;
        let capacity = shared.capacity();
        {
            let mut slot = lock(shared.slot(*next));
            if let Found::Value(v) = take(&mut slot, next, capacity) {
                return Some(Ok(v));
            }
        }
        // Not there: look again with the tail locked, which stops sends.
        let mut tail = lock(&shared.tail);
        let found = {
            let mut slot = lock(shared.slot(*next));
            take(&mut slot, next, capacity)
        };
        match found {
            Found::Value(v) => Some(Ok(v)),
            Found::Lagged => {
                let oldest = tail.pos - capacity;
                let missed = oldest - *next;
                *next = oldest;
                Some(Err(TryRecvError::Lagged(missed)))
            }
            Found::Empty if tail.closed => Some(Err(TryRecvError::Closed)),
            Found::Empty => {
                let (node, cx) = node?;
                // SAFETY: we hold the tail's lock; the node is pinned in the
                // `Recv` future, whose `Drop` unlinks it before it goes.
                unsafe {
                    let links = node.links();
                    links.waker = Some(kept_waker(cx.waker()));
                    // An empty channel: the position we wait for is the
                    // next one written.
                    links.tag = *next as usize;
                    tail.waiters.push_back(NonNull::from(node));
                }
                None
            }
        }
    }

    /// Waits for the next value. Fails with [`RecvError::Lagged`] after the
    /// receiver fell more than the capacity behind (the call after it
    /// returns the oldest value held), and with [`RecvError::Closed`] once
    /// every sender is gone and every value has been received.
    ///
    /// A value that is ready at once costs the task one unit of its budget
    /// (128 per turn), as [`mpsc`](super::mpsc) receives do: after that,
    /// `recv` yields to the worker's other tasks first.
    ///
    /// Cancel safe: a dropped call receives nothing; the next call returns
    /// the same value.
    pub async fn recv(&mut self) -> Result<T, RecvError> {
        Recv {
            rx: self,
            node: Waiter::new(),
            queued: false,
        }
        .await
    }

    /// Takes the next value if one is waiting, without waiting.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        self.attempt(None).unwrap_or(Err(TryRecvError::Empty))
    }

    /// A new receiver on the same channel, which gets every value sent from
    /// now on (not the values this one has not taken yet).
    pub fn resubscribe(&self) -> Self {
        subscribe(&self.shared)
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        // Take ourselves off the values we did not receive, so that the last
        // receiver of each drops it; drop them outside the locks.
        let shared = &*self.shared;
        let mut done = Vec::new();
        {
            let mut tail = lock(&shared.tail);
            tail.receivers -= 1;
            let start = self.next.max(tail.pos.saturating_sub(shared.capacity()));
            for pos in start..tail.pos {
                let mut slot = lock(shared.slot(pos));
                if slot.pos == pos {
                    slot.remaining -= 1;
                    if slot.remaining == 0 {
                        if let Some(v) = slot.value.take() {
                            done.push(v);
                        }
                    }
                }
            }
        }
        drop(done);
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver").finish_non_exhaustive()
    }
}

/// The future of [`Receiver::recv`].
struct Recv<'a, T> {
    rx: &'a mut Receiver<T>,
    node: Waiter,
    queued: bool,
}

impl<T: Clone> Future for Recv<'_, T> {
    type Output = Result<T, RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: nothing is moved out; the node stays pinned while linked
        // (`Drop` unlinks it).
        let this = unsafe { self.get_unchecked_mut() };
        if this.queued {
            if this.node.state.load(Ordering::Acquire) == wait::WAITING {
                let tail = lock(&this.rx.shared.tail);
                if this.node.state.load(Ordering::Acquire) == wait::WAITING {
                    // SAFETY: still linked, and we hold the tail's lock.
                    let old = unsafe { this.node.set_waker(cx.waker()) };
                    drop(tail);
                    drop(old);
                    return Poll::Pending;
                }
            }
            // Woken: unlinked by the waker. Ready to queue again.
            this.queued = false;
            this.node.state.store(wait::WAITING, Ordering::Relaxed);
        } else if !crate::driver::spend_or_yield(cx) {
            // A value that may be ready at once counts against the task's
            // budget, as `mpsc` does: a receiver that a sender on another
            // thread keeps fed must still let the worker's other tasks run.
            return Poll::Pending;
        }
        match this.rx.attempt(Some((&this.node, cx))) {
            Some(Ok(v)) => Poll::Ready(Ok(v)),
            Some(Err(TryRecvError::Closed)) => Poll::Ready(Err(RecvError::Closed)),
            Some(Err(TryRecvError::Lagged(n))) => Poll::Ready(Err(RecvError::Lagged(n))),
            Some(Err(TryRecvError::Empty)) => unreachable!("an empty channel queues the waiter"),
            None => {
                this.queued = true;
                Poll::Pending
            }
        }
    }
}

impl<T> Drop for Recv<'_, T> {
    fn drop(&mut self) {
        if !self.queued || self.node.state.load(Ordering::Acquire) != wait::WAITING {
            return;
        }
        let mut tail = lock(&self.rx.shared.tail);
        // SAFETY: the node is ours, alive, and linked (if at all) in this
        // list; we hold its lock.
        unsafe { tail.waiters.remove(NonNull::from(&self.node)) };
    }
}
