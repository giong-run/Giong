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
use crate::companion::{kept_waker, wakes_same};
use crate::executor::quietly;
use crate::observe::waits;

struct State<T> {
    queue: VecDeque<T>,
    capacity: usize,
    rx_waker: Option<Waker>,
    senders: usize,
    rx_alive: bool,
    /// Senders waiting for room, oldest first, each with its place in
    /// `places`. One that is no longer there, or not waiting, gave up: it is
    /// skipped when it comes up.
    order: VecDeque<u64>,
    places: HashMap<u64, Place>,
    /// Places that are `Waiting`, and places that are `Granted`.
    waiting: usize,
    granted: usize,
    next_id: u64,
}

/// A sender's place in the line for room.
enum Place {
    /// Waiting, with the waker to call when room comes.
    Waiting(Waker),
    /// Given a free slot it has not used yet; the slot counts as taken.
    Granted,
}

impl<T> State<T> {
    /// Free slots that nobody has a claim on.
    fn room(&self) -> bool {
        self.queue.len() + self.granted < self.capacity
    }

    /// Gives free slots to the senders that have waited longest. Returns the
    /// wakers to call once the lock is released.
    #[inline]
    fn grant(&mut self, wake: &mut Vec<Waker>, channel: *const ()) {
        // Nobody waiting, the common case: nothing to do, without a call.
        if self.waiting != 0 {
            self.grant_waiting(wake, channel);
        }
    }

    fn grant_waiting(&mut self, wake: &mut Vec<Waker>, channel: *const ()) {
        while self.room() {
            let Some(id) = self.order.pop_front() else {
                return;
            };
            let Some(place) = self.places.get_mut(&id) else {
                continue;
            };
            if let Place::Waiting(waker) = std::mem::replace(place, Place::Granted) {
                self.waiting -= 1;
                self.granted += 1;
                if waits::on() {
                    waits::send_granted(channel, id);
                }
                wake.push(waker);
            }
        }
    }

    /// Keeps `order` from filling up with sends that gave up, which only a
    /// grant would otherwise pop, at an amortised constant cost: a search
    /// for each one that leaves would hold the lock for as long as the line
    /// is, and a crowd of them for the square of that.
    fn drop_stale(&mut self) {
        if self.waiting == 0 {
            // Granted places have left the line.
            self.order.clear();
        } else if self.order.len() > 2 * self.waiting + 32 {
            let places = &self.places;
            self.order.retain(|id| places.contains_key(id));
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
        crate::executor::wake(waker);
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
            places: HashMap::new(),
            waiting: 0,
            granted: 0,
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
        // Its waker, if it was still in line, goes after the lock.
        let _place = {
            let mut state = self.shared.lock();
            let place = state.places.remove(&id);
            match place {
                Some(Place::Waiting(_)) => {
                    state.waiting -= 1;
                    state.drop_stale();
                }
                Some(Place::Granted) => {
                    // Granted a slot it will not use: pass it on.
                    state.granted -= 1;
                    state.grant(&mut wake, self.shared.address());
                }
                // The receiver went, and the line with it.
                None => {}
            }
            place
        };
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
            // Declared first, so dropped after the lock.
            let _old;
            let mut state = self.shared.lock();
            if !state.rx_alive {
                let value = value.take().expect("polled after completion");
                return Poll::Ready(Err(SendError(value)));
            }
            let admitted = match waiting.id {
                // First poll: go ahead only if nobody is waiting already.
                None => state.waiting == 0 && state.room(),
                Some(id) => match state.places.get(&id) {
                    Some(Place::Granted) => {
                        state.places.remove(&id);
                        state.granted -= 1;
                        if waits::on() {
                            waits::send_left(self.shared.address(), id);
                        }
                        true
                    }
                    _ => false,
                },
            };
            if admitted {
                // A first poll that finds room sends at once, and counts
                // against the task's budget, so that a sender whose receiver
                // on another thread keeps up still yields. A sender that
                // waited for its slot has yielded already.
                if waiting.id.is_none() && !crate::driver::spend_budget() {
                    drop(state);
                    return crate::driver::yield_to_others(cx);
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
            match state.places.get_mut(&id) {
                Some(Place::Waiting(w)) if wakes_same(w, cx.waker()) => {}
                Some(place) => {
                    _old = std::mem::replace(place, Place::Waiting(kept_waker(cx.waker())));
                    if waits::on() {
                        waits::send_moved(self.shared.address(), id);
                    }
                }
                None => {
                    // Counted after the clone, which may panic.
                    let place = Place::Waiting(kept_waker(cx.waker()));
                    state.places.insert(id, place);
                    state.waiting += 1;
                }
            }
            Poll::Pending
        })
        .await?;
        if let Some(waker) = waker {
            crate::executor::wake(waker);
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
            if state.waiting != 0 || !state.room() {
                return Err(TrySendError::Full(value));
            }
            state.queue.push_back(value);
            take_waker(&mut state.rx_waker, &self.shared.armed)
        };
        if let Some(waker) = waker {
            crate::executor::wake(waker);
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
            crate::executor::wake(waker);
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
            // Declared first, so dropped after the lock.
            let _old;
            let mut state = self.shared.lock();
            if !state.queue.is_empty() {
                // A value that is ready at once counts against the task's
                // budget, as in the unbounded channel.
                if !crate::driver::spend_budget() {
                    drop(state);
                    return crate::driver::yield_to_others(cx);
                }
                let value = state.queue.pop_front();
                state.grant(&mut wake, self.shared.address());
                // The last value: store the waker already, so that the next
                // receive can wait without the lock. Its clone may panic,
                // which is no reason to lose the value and the wake-ups: the
                // next receive that has to wait stores it then.
                if state.queue.is_empty() && state.senders > 0 {
                    _old = quietly(|| {
                        arm(
                            &mut state.rx_waker,
                            &self.shared.armed,
                            &mut self.stored,
                            cx.waker(),
                        )
                    })
                    .flatten();
                }
                return Poll::Ready(value);
            }
            if state.senders == 0 {
                return Poll::Ready(None);
            }
            _old = arm(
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
        let (rx_waker, leftover, wake) = {
            let mut state = self.shared.lock();
            state.rx_alive = false;
            let rx_waker = state.rx_waker.take();
            if waits::on() {
                // Their waits are over: they fail once they are polled.
                for &id in state.places.keys() {
                    waits::send_left(self.shared.address(), id);
                }
            }
            state.order.clear();
            state.waiting = 0;
            state.granted = 0;
            let wake: Vec<Waker> = state
                .places
                .drain()
                .filter_map(|(_, place)| match place {
                    Place::Waiting(waker) => Some(waker),
                    Place::Granted => None,
                })
                .collect();
            (rx_waker, std::mem::take(&mut state.queue), wake)
        };
        // Outside the lock: destructors may send on this channel, and the
        // waiting senders find the channel closed and get their values back.
        // They are woken first: a destructor may panic.
        wake_all(wake);
        drop(rx_waker);
        drop(leftover);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Context;

    type Sending<'a> = Pin<Box<dyn Future<Output = Result<(), SendError<usize>>> + 'a>>;

    /// `n` sends waiting in line behind a full channel of one.
    fn line(tx: &Sender<usize>, n: usize) -> Vec<Sending<'_>> {
        let mut cx = Context::from_waker(Waker::noop());
        (0..n)
            .map(|i| {
                let mut send: Sending<'_> = Box::pin(tx.send(i));
                assert!(send.as_mut().poll(&mut cx).is_pending());
                send
            })
            .collect()
    }

    /// Sends that give up leave the line within a constant factor of those
    /// still in it, whoever leaves, and the others keep their order.
    #[test]
    fn sends_that_give_up_leave_no_trail_and_no_hole() {
        let (tx, mut rx) = bounded::<usize>(1);
        tx.try_send(usize::MAX).unwrap();
        for _ in 0..1_000 {
            drop(line(&tx, 1));
        }
        assert_eq!(tx.shared.lock().order.len(), 0);

        let mut sends: Vec<_> = line(&tx, 1_000).into_iter().map(Some).collect();
        // Every tenth stays; the rest leaves from the back.
        for i in (0..1_000).rev().filter(|i| i % 10 != 0) {
            sends[i] = None;
            let state = tx.shared.lock();
            assert_eq!(state.places.len(), state.waiting);
            assert!(state.order.len() <= 2 * state.waiting + 32);
        }
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(rx.try_recv(), Ok(usize::MAX));
        for i in (0..1_000).step_by(10) {
            // The slot is this sender's: nobody else gets in.
            assert!(tx.try_send(0).is_err());
            if i % 100 == 50 {
                // Gives up the slot it was granted: the next one's.
                sends[i] = None;
                continue;
            }
            let mut send = sends[i].take().unwrap();
            assert!(send.as_mut().poll(&mut cx).is_ready());
            assert_eq!(rx.try_recv(), Ok(i));
        }
        let state = tx.shared.lock();
        assert_eq!((state.waiting, state.granted), (0, 0));
        assert_eq!((state.places.len(), state.order.len()), (0, 0));
    }

    /// The CPU time of this thread, which a pause of the machine is not in.
    #[cfg(all(unix, not(miri)))]
    fn cpu_time() -> std::time::Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: writes the timespec it is given.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    /// Giving up in line, and using a granted slot, cost the same however
    /// long the line is: sixteen times the senders cost sixteen times the
    /// work, not 256 times.
    #[test]
    #[cfg(all(unix, not(miri)))]
    fn a_long_line_costs_no_search() {
        // The least of a few tries: the least disturbed one.
        let cost = |n: usize| {
            (0..5)
                .map(|_| {
                    let (tx, mut rx) = bounded::<usize>(n);
                    for i in 0..n {
                        tx.try_send(i).unwrap();
                    }
                    let mut cx = Context::from_waker(Waker::noop());
                    let mut sends = line(&tx, 2 * n);
                    let start = cpu_time();
                    // The newer half gives up, the newest first.
                    while sends.len() > n {
                        sends.pop();
                    }
                    // The older half is granted its slots all at once.
                    while rx.try_recv().is_ok() {}
                    for send in sends.iter_mut().rev() {
                        assert!(send.as_mut().poll(&mut cx).is_ready());
                    }
                    cpu_time() - start
                })
                .min()
                .unwrap()
        };
        let (short, long) = (cost(1_000), cost(16_000));
        // Where the clock counts in steps of 10 ms (gVisor), the short line may
        // take no time at all and the long one a few steps. With a search
        // through the line it takes two seconds (in a debug build).
        let ticks = std::time::Duration::from_millis(80);
        assert!(
            long < short * 64 + ticks,
            "1,000 senders: {short:?}, 16,000: {long:?}"
        );
    }
}
