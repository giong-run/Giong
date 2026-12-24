//! The bounded multi-producer, single-consumer channel: [`mpsc::bounded`].
//!
//! [`mpsc::bounded`]: super::mpsc::bounded

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::{Poll, Waker};

use super::mpsc::{arm, take_waker, Armed, Copied, SendError, TryRecvError};
use super::shim::{Mutex, MutexGuard};
use crate::observe::waits;

struct State<T> {
    queue: VecDeque<T>,
    capacity: usize,
    rx_waker: Option<Waker>,
    senders: usize,
    rx_alive: bool,
    /// Senders waiting for room, oldest first, each with its waker in
    /// `wakers`.
    order: VecDeque<u64>,
    wakers: HashMap<u64, Waker>,
    /// Waiting senders that have been given a free slot but have not used it
    /// yet. Their slots count as taken.
    granted: Vec<u64>,
    next_id: u64,
}

impl<T> State<T> {
    /// Free slots that nobody has a claim on.
    fn room(&self) -> bool {
        self.queue.len() + self.granted.len() < self.capacity
    }

    /// Gives free slots to the senders that have waited longest. Returns the
    /// wakers to call once the lock is released.
    #[inline]
    fn grant(&mut self, wake: &mut Vec<Waker>, channel: *const ()) {
        // Nobody waiting, the common case: nothing to do, without a call.
        if !self.order.is_empty() {
            self.grant_waiting(wake, channel);
        }
    }

    fn grant_waiting(&mut self, wake: &mut Vec<Waker>, channel: *const ()) {
        while self.room() {
            let Some(id) = self.order.pop_front() else {
                return;
            };
            if let Some(waker) = self.wakers.remove(&id) {
                self.granted.push(id);
                if waits::on() {
                    waits::send_granted(channel, id);
                }
                wake.push(waker);
            }
        }
    }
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

    /// What names this channel to the wait guard.
    fn address(&self) -> *const () {
        (self as *const Self).cast()
    }
}

#[inline]
fn wake_all(wakers: Vec<Waker>) {
    // Usually empty: then there is nothing to free or call either.
    if !wakers.is_empty() {
        wake_each(wakers);
    }
}

fn wake_each(wakers: Vec<Waker>) {
    for waker in wakers {
        waker.wake();
    }
}

/// Creates a channel that holds at most `capacity` values. When it is full,
/// [`Sender::send`] waits for room, so a fast producer is slowed down
/// to the pace of the consumer instead of filling memory.
///
/// Waiting senders get room in the order they started waiting. Senders and
/// the receiver may live on any worker or thread.
///
/// # Panics
///
/// Panics if `capacity` is 0.
///
/// ```
/// use giong::sync::mpsc;
///
/// giong::block_on(async {
///     let (tx, mut rx) = mpsc::bounded(2);
///     giong::spawn(async move {
///         for i in 0..10 {
///             // Waits whenever two values are already queued.
///             tx.send(i).await.unwrap();
///         }
///     });
///     let mut sum = 0;
///     while let Some(i) = rx.recv().await {
///         sum += i;
///     }
///     assert_eq!(sum, 45);
/// });
/// ```
pub fn bounded<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    assert!(
        capacity > 0,
        "a bounded channel needs a capacity of at least 1"
    );
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            queue: VecDeque::with_capacity(capacity.min(1024)),
            capacity,
            rx_waker: None,
            senders: 1,
            rx_alive: true,
            order: VecDeque::new(),
            wakers: HashMap::new(),
            granted: Vec::new(),
            next_id: 0,
        }),
        armed: Armed::new(),
    });
    (
        Sender {
            shared: shared.clone(),
        },
        Receiver {
            shared,
            stored: Copied::none(),
        },
    )
}

/// The sending half of a [`bounded`] channel. Cheap to clone; `Send` and
/// `Sync` when `T` is `Send`.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// The receiving half of a [`bounded`] channel.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    /// The waker last stored in the channel (see [`Armed`]).
    stored: Copied,
}

/// Why [`Sender::try_send`] did not send; holds the value.
pub enum TrySendError<T> {
    /// The channel is full, or other senders are already waiting for room.
    Full(T),
    /// The receiver is gone.
    Closed(T),
}

impl<T> TrySendError<T> {
    /// The value that was not sent.
    pub fn into_inner(self) -> T {
        match self {
            TrySendError::Full(value) | TrySendError::Closed(value) => value,
        }
    }
}

impl<T> fmt::Debug for TrySendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrySendError::Full(_) => f.write_str("Full(..)"),
            TrySendError::Closed(_) => f.write_str("Closed(..)"),
        }
    }
}

impl<T> fmt::Display for TrySendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrySendError::Full(_) => f.write_str("the channel is full"),
            TrySendError::Closed(_) => f.write_str("sending on a closed channel"),
        }
    }
}

impl<T> std::error::Error for TrySendError<T> {}

/// A send that is waiting for room. Dropping it gives up its place in line,
/// and a slot it was already granted goes to the next sender in line.
struct Waiting<'a, T> {
    shared: &'a Shared<T>,
    id: Option<u64>,
}

impl<T> Drop for Waiting<'_, T> {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        if waits::on() {
            waits::send_left(self.shared.address(), id);
        }
        let mut wake = Vec::new();
        {
            let mut state = self.shared.lock();
            if state.wakers.remove(&id).is_some() {
                // Still in line: leave it.
                if let Some(i) = state.order.iter().position(|&o| o == id) {
                    state.order.remove(i);
                }
            } else if let Some(i) = state.granted.iter().position(|&g| g == id) {
                // Granted a slot it will not use: pass it on.
                state.granted.swap_remove(i);
                state.grant(&mut wake, self.shared.address());
            }
        }
        wake_all(wake);
    }
}

impl<T> Sender<T> {
    /// Sends `value`, waiting while the channel is full. Fails, handing the
    /// value back, if the receiver is gone.
    ///
    /// A send that finds room at once costs the task one unit of its budget,
    /// as [`Receiver::recv`] does, and yields to the worker's other tasks
    /// once the budget is spent; [`try_send`](Self::try_send) never yields.
    ///
    /// Cancel safe: if the future is dropped, the value is dropped with it and
    /// nothing was sent; a slot it had been promised goes to the next sender.
    pub async fn send(&self, value: T) -> Result<(), SendError<T>> {
        let mut value = Some(value);
        let mut waiting = Waiting {
            shared: &self.shared,
            id: None,
        };
        let waker = poll_fn(|cx| {
            let mut state = self.shared.lock();
            if !state.rx_alive {
                let value = value.take().expect("polled after completion");
                return Poll::Ready(Err(SendError(value)));
            }
            let admitted = match waiting.id {
                // First poll: go ahead only if nobody is waiting already.
                None => state.order.is_empty() && state.room(),
                Some(id) => match state.granted.iter().position(|&g| g == id) {
                    Some(i) => {
                        state.granted.swap_remove(i);
                        if waits::on() {
                            waits::send_left(self.shared.address(), id);
                        }
                        true
                    }
                    None => false,
                },
            };
            if admitted {
                // A first poll that finds room sends at once, and counts
                // against the task's budget, so that a sender whose receiver
                // on another thread keeps up still yields. A sender that
                // waited for its slot has yielded already.
                if waiting.id.is_none() && !crate::driver::spend_or_yield(cx) {
                    return Poll::Pending;
                }
                waiting.id = None;
                state
                    .queue
                    .push_back(value.take().expect("polled after completion"));
                return Poll::Ready(Ok(take_waker(&mut state.rx_waker, &self.shared.armed)));
            }
            let id = *waiting.id.get_or_insert_with(|| {
                let id = state.next_id;
                state.next_id += 1;
                state.order.push_back(id);
                if waits::on() {
                    waits::send_queued(self.shared.address(), id);
                }
                id
            });
            match state.wakers.get_mut(&id) {
                Some(w) if w.will_wake(cx.waker()) => {}
                Some(w) => {
                    *w = cx.waker().clone();
                    if waits::on() {
                        waits::send_moved(self.shared.address(), id);
                    }
                }
                None => {
                    state.wakers.insert(id, cx.waker().clone());
                }
            }
            Poll::Pending
        })
        .await?;
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// Sends `value` if there is room right now and no other sender is
    /// waiting for it.
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        let waker = {
            let mut state = self.shared.lock();
            if !state.rx_alive {
                return Err(TrySendError::Closed(value));
            }
            if !state.order.is_empty() || !state.room() {
                return Err(TrySendError::Full(value));
            }
            state.queue.push_back(value);
            take_waker(&mut state.rx_waker, &self.shared.armed)
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// `true` once the receiver has been dropped.
    pub fn is_closed(&self) -> bool {
        !self.shared.lock().rx_alive
    }

    /// The most values the channel holds.
    pub fn capacity(&self) -> usize {
        self.shared.lock().capacity
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.lock().senders += 1;
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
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
            waker.wake();
        }
    }
}

impl<T> Receiver<T> {
    /// Receives the next value, or `None` once every sender is gone and the
    /// channel is empty.
    ///
    /// A value that is ready at once costs the task one unit of its budget
    /// (128 per turn), as socket operations do: after that `recv` yields to
    /// the worker's other tasks first, so a channel kept full cannot starve
    /// them. To drain what is queued without yielding, use
    /// [`try_recv`](Self::try_recv). Do not poll it from another executor
    /// inside a giong task: once the budget is spent, that executor would
    /// poll it forever.
    ///
    /// Cancel safe: if the future is dropped, no value is lost; the next call
    /// returns it.
    pub async fn recv(&mut self) -> Option<T> {
        let mut wake = Vec::new();
        let value = poll_fn(|cx| {
            // Nothing came since this task last stored its waker: wait,
            // without the lock.
            if self.shared.armed.still(&self.stored, cx.waker()) {
                return Poll::Pending;
            }
            let mut state = self.shared.lock();
            if !state.queue.is_empty() {
                // A value that is ready at once counts against the task's
                // budget, as in the unbounded channel.
                if !crate::driver::spend_or_yield(cx) {
                    return Poll::Pending;
                }
                let value = state.queue.pop_front();
                state.grant(&mut wake, self.shared.address());
                // The last value: store the waker already, so that the next
                // receive can wait without the lock.
                if state.queue.is_empty() && state.senders > 0 {
                    arm(
                        &mut state.rx_waker,
                        &self.shared.armed,
                        &mut self.stored,
                        cx.waker(),
                    );
                }
                return Poll::Ready(value);
            }
            if state.senders == 0 {
                return Poll::Ready(None);
            }
            arm(
                &mut state.rx_waker,
                &self.shared.armed,
                &mut self.stored,
                cx.waker(),
            );
            Poll::Pending
        })
        .await;
        wake_all(wake);
        value
    }

    /// Takes a value if one is queued, without waiting for one. Fails with
    /// [`TryRecvError::Empty`] if none is, and with [`TryRecvError::Closed`]
    /// once every sender is gone and the channel is empty, when
    /// [`recv`](Self::recv) would return `None`.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let mut wake = Vec::new();
        let value = {
            let mut state = self.shared.lock();
            match state.queue.pop_front() {
                Some(value) => {
                    state.grant(&mut wake, self.shared.address());
                    Ok(value)
                }
                None if state.senders == 0 => Err(TryRecvError::Closed),
                None => Err(TryRecvError::Empty),
            }
        };
        wake_all(wake);
        value
    }

    /// The number of values waiting to be received.
    pub fn len(&self) -> usize {
        self.shared.lock().queue.len()
    }

    /// `true` if no value is waiting to be received.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let (leftover, wake) = {
            let mut state = self.shared.lock();
            state.rx_alive = false;
            state.rx_waker = None;
            if waits::on() {
                // Their waits are over: they fail once they are polled.
                for &id in &state.order {
                    waits::send_left(self.shared.address(), id);
                }
            }
            state.order.clear();
            let wake: Vec<Waker> = state.wakers.drain().map(|(_, w)| w).collect();
            (std::mem::take(&mut state.queue), wake)
        };
        // Outside the lock: destructors may send on this channel, and the
        // waiting senders find the channel closed and get their values back.
        drop(leftover);
        wake_all(wake);
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender")
            .field("capacity", &self.capacity())
            .finish()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver")
            .field("len", &self.len())
            .finish()
    }
}
