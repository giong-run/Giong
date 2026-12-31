//! Channels between tasks of one worker thread: [`unbounded`] and
//! [`bounded`], the same API as [`mpsc`](super::mpsc) without `Send`.
//!
//! Every task giong spawns stays on the thread that spawned it, so tasks of
//! one worker often talk only to each other. The channels here are for that
//! case: their halves are not `Send`, so the compiler keeps them on one
//! thread, and in exchange a send and a receive take no lock and no atomic
//! operation. Use [`mpsc`](super::mpsc) when a value crosses workers or
//! threads.
//!
//! Needs the `unstable-local-sync` feature. Not part of the 1.0 API: it may
//! change until it is stabilised.
//!
//! ```
//! use giong::sync::local;
//!
//! giong::block_on(async {
//!     let (tx, mut rx) = local::bounded(2);
//!     giong::spawn(async move {
//!         for i in 0..10 {
//!             // Waits whenever two values are already queued.
//!             tx.send(i).await.unwrap();
//!         }
//!     });
//!     let mut sum = 0;
//!     while let Some(i) = rx.recv().await {
//!         sum += i;
//!     }
//!     assert_eq!(sum, 45);
//! });
//! ```
//!
//! The halves cannot leave their thread:
//!
//! ```compile_fail
//! fn needs_send<T: Send>(_: T) {}
//! let (tx, _rx) = giong::sync::local::unbounded::<u8>();
//! needs_send(tx);
//! ```

use std::cell::{Cell, RefCell, RefMut};
use std::collections::VecDeque;
use std::fmt;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};

use crate::companion::{kept_waker, wakes_same};

pub use super::mpsc::{SendError, TryRecvError, TrySendError};
use crate::executor::store_waker;

/// Wakes the other end from a send or a receive. A panic of an application's
/// own waker comes out of the call: caught, as by [`crate::executor::wake`],
/// it would cost a send up to a tenth more instructions. What a drop calls is
/// caught, since the drop may be part of a panic already.
#[inline]
fn wake(waker: Option<Waker>) {
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// [`wake`] from a drop.
fn wake_in_drop(waker: Option<Waker>) {
    if let Some(waker) = waker {
        crate::executor::wake(waker);
    }
}

// ---------------------------------------------------------------- unbounded

struct State<T> {
    queue: VecDeque<T>,
    rx_waker: Option<Waker>,
    rx_alive: bool,
}

struct Shared<T> {
    state: RefCell<State<T>>,
    senders: Cell<usize>,
}

impl<T> Shared<T> {
    #[inline]
    fn state(&self) -> RefMut<'_, State<T>> {
        // Never borrowed across a call that can come back here: wakers are
        // called and values dropped only after the borrow ends.
        self.state.borrow_mut()
    }
}

/// Creates an unbounded channel between tasks of one thread:
/// [`UnboundedSender::send`] never waits, and values queue up until the
/// receiver takes them. Use [`bounded`] when the senders can outrun the
/// receiver.
pub fn unbounded<T>() -> (UnboundedSender<T>, UnboundedReceiver<T>) {
    let shared = Rc::new(Shared {
        state: RefCell::new(State {
            queue: VecDeque::new(),
            rx_waker: None,
            rx_alive: true,
        }),
        senders: Cell::new(1),
    });
    (
        UnboundedSender {
            shared: shared.clone(),
        },
        UnboundedReceiver { shared },
    )
}

/// The sending half of an [`unbounded`] channel. Cheap to clone; not `Send`.
pub struct UnboundedSender<T> {
    shared: Rc<Shared<T>>,
}

/// The receiving half of an [`unbounded`] channel. Not `Send`.
pub struct UnboundedReceiver<T> {
    shared: Rc<Shared<T>>,
}

impl<T> UnboundedSender<T> {
    /// Sends a value without waiting. Fails if the receiver was dropped.
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        let waker = {
            let mut state = self.shared.state();
            if !state.rx_alive {
                drop(state);
                return Err(SendError(value));
            }
            state.queue.push_back(value);
            state.rx_waker.take()
        };
        wake(waker);
        Ok(())
    }

    /// `true` once the receiver has been dropped.
    pub fn is_closed(&self) -> bool {
        !self.shared.state().rx_alive
    }
}

impl<T> Clone for UnboundedSender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.set(self.shared.senders.get() + 1);
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for UnboundedSender<T> {
    fn drop(&mut self) {
        let senders = self.shared.senders.get() - 1;
        self.shared.senders.set(senders);
        if senders == 0 {
            let waker = self.shared.state().rx_waker.take();
            wake_in_drop(waker);
        }
    }
}

impl<T> UnboundedReceiver<T> {
    /// Receives the next value, or `None` once every sender is gone and the
    /// channel is empty.
    ///
    /// A value that is ready at once costs the task one unit of its budget,
    /// as in [`mpsc::UnboundedReceiver::recv`](super::mpsc::UnboundedReceiver::recv):
    /// a channel kept full cannot starve the worker's other tasks. To drain
    /// what is queued without yielding, use [`try_recv`](Self::try_recv).
    ///
    /// Cancel safe: if the future is dropped, no value is lost; the next
    /// call returns it.
    pub async fn recv(&mut self) -> Option<T> {
        poll_fn(|cx| {
            // Declared first, so dropped after the borrow.
            let _old;
            let mut state = self.shared.state();
            if state.queue.is_empty() {
                if self.shared.senders.get() == 0 {
                    return Poll::Ready(None);
                }
                _old = store_waker(&mut state.rx_waker, cx.waker());
                return Poll::Pending;
            }
            if !crate::driver::spend_budget() {
                drop(state);
                return crate::driver::yield_to_others(cx);
            }
            Poll::Ready(state.queue.pop_front())
        })
        .await
    }

    /// Takes a value if one is waiting, without waiting for one. Fails
    /// with [`TryRecvError::Empty`] if none is, and with
    /// [`TryRecvError::Closed`] once every sender is gone and the channel
    /// is empty, when [`recv`](Self::recv) would return `None`.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        match self.shared.state().queue.pop_front() {
            Some(value) => Ok(value),
            None if self.shared.senders.get() == 0 => Err(TryRecvError::Closed),
            None => Err(TryRecvError::Empty),
        }
    }

    /// The number of values waiting to be received.
    pub fn len(&self) -> usize {
        self.shared.state().queue.len()
    }

    /// `true` if no value is waiting to be received.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> Drop for UnboundedReceiver<T> {
    fn drop(&mut self) {
        let leftover = {
            let mut state = self.shared.state();
            state.rx_alive = false;
            (state.rx_waker.take(), std::mem::take(&mut state.queue))
        };
        // Dropped after the borrow: destructors may use this channel, and so
        // may what goes with the last waker of a task.
        drop(leftover);
    }
}

impl<T> fmt::Debug for UnboundedSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnboundedSender")
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl<T> fmt::Debug for UnboundedReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnboundedReceiver")
            .field("len", &self.len())
            .finish()
    }
}

// ------------------------------------------------------------------ bounded

/// A place in the line of senders waiting for room.
enum Place {
    /// Waiting for room, with the waker to call when it comes.
    Waiting(Waker),
    /// Given a free slot it has not used yet; the slot counts as taken.
    Granted,
    /// Not in use: the sender sent, or gave up.
    Free,
}

struct BoundedState<T> {
    queue: VecDeque<T>,
    capacity: usize,
    rx_waker: Option<Waker>,
    rx_alive: bool,
    /// The places of waiting senders, by index, each with the generation it
    /// was taken in, so that an index reused by a later sender is told apart.
    places: Vec<(u64, Place)>,
    /// Indexes of `places` that are free.
    free: Vec<usize>,
    /// Waiting senders, oldest first, as (index, generation). An entry whose
    /// place has since been freed or reused is skipped when it comes up.
    line: VecDeque<(usize, u64)>,
    /// Places that are `Waiting`, and places that are `Granted`.
    waiting: usize,
    granted: usize,
    generation: u64,
}

impl<T> BoundedState<T> {
    /// Free slots that nobody has a claim on.
    #[inline]
    fn room(&self) -> bool {
        self.queue.len() + self.granted < self.capacity
    }

    /// Gives a free slot to the sender that has waited longest; returns the
    /// waker to call once the borrow ends.
    #[inline]
    fn grant(&mut self) -> Option<Waker> {
        // Nobody waiting, the common case: nothing to do, without a call.
        if self.waiting == 0 {
            return None;
        }
        self.grant_waiting()
    }

    fn grant_waiting(&mut self) -> Option<Waker> {
        if !self.room() {
            return None;
        }
        while let Some((index, generation)) = self.line.pop_front() {
            let (g, place) = &mut self.places[index];
            if *g != generation || !matches!(place, Place::Waiting(_)) {
                continue;
            }
            let Place::Waiting(waker) = std::mem::replace(place, Place::Granted) else {
                unreachable!()
            };
            self.waiting -= 1;
            self.granted += 1;
            if self.waiting == 0 {
                // What is left can only be stale.
                self.line.clear();
            }
            return Some(waker);
        }
        None
    }

    fn take_place(&mut self, waker: Waker) -> (usize, u64) {
        let generation = self.generation;
        self.generation += 1;
        let index = match self.free.pop() {
            Some(index) => {
                self.places[index] = (generation, Place::Waiting(waker));
                index
            }
            None => {
                self.places.push((generation, Place::Waiting(waker)));
                self.places.len() - 1
            }
        };
        self.waiting += 1;
        self.line.push_back((index, generation));
        (index, generation)
    }

    /// Keeps the line from filling up with the entries of sends that gave up
    /// while waiting, which only a grant would otherwise pop: with nobody
    /// waiting every entry is stale, and past twice the live ones plus a
    /// margin the stale ones go, so the line stays within a constant factor
    /// of the waiting senders at an amortised constant cost.
    fn drop_stale_entries(&mut self) {
        if self.waiting == 0 {
            self.line.clear();
        } else if self.line.len() > 2 * self.waiting + 32 {
            let places = &self.places;
            self.line.retain(|&(index, generation)| {
                matches!(places[index], (g, Place::Waiting(_)) if g == generation)
            });
        }
    }

    /// Frees a place; returns what it held, to be dropped after the borrow.
    fn free_place(&mut self, index: usize) -> Place {
        self.free.push(index);
        std::mem::replace(&mut self.places[index].1, Place::Free)
    }
}

struct BoundedShared<T> {
    state: RefCell<BoundedState<T>>,
    senders: Cell<usize>,
}

impl<T> BoundedShared<T> {
    #[inline]
    fn state(&self) -> RefMut<'_, BoundedState<T>> {
        // Never borrowed across a call that can come back here, as in the
        // unbounded channel.
        self.state.borrow_mut()
    }
}

/// Creates a channel between tasks of one thread that holds at most
/// `capacity` values. When it is full, [`Sender::send`] waits for room.
///
/// Waiting senders get room in the order they started waiting, as in
/// [`mpsc::bounded`](super::mpsc::bounded).
///
/// # Panics
///
/// Panics if `capacity` is 0.
pub fn bounded<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    assert!(
        capacity > 0,
        "a bounded channel needs a capacity of at least 1"
    );
    let shared = Rc::new(BoundedShared {
        state: RefCell::new(BoundedState {
            queue: VecDeque::with_capacity(capacity.min(1024)),
            capacity,
            rx_waker: None,
            rx_alive: true,
            places: Vec::new(),
            free: Vec::new(),
            line: VecDeque::new(),
            waiting: 0,
            granted: 0,
            generation: 0,
        }),
        senders: Cell::new(1),
    });
    (
        Sender {
            shared: shared.clone(),
        },
        Receiver { shared },
    )
}

/// The sending half of a [`bounded`] channel. Cheap to clone; not `Send`.
pub struct Sender<T> {
    shared: Rc<BoundedShared<T>>,
}

/// The receiving half of a [`bounded`] channel. Not `Send`.
pub struct Receiver<T> {
    shared: Rc<BoundedShared<T>>,
}

/// A send that is waiting for room. Dropping it gives up its place in line,
/// and a slot it was already granted goes to the next sender in line.
struct InLine<'a, T> {
    shared: &'a BoundedShared<T>,
    place: Option<(usize, u64)>,
}

impl<T> Drop for InLine<'_, T> {
    fn drop(&mut self) {
        let Some((index, generation)) = self.place else {
            return;
        };
        let (place, waker) = {
            let mut state = self.shared.state();
            match state.places.get(index) {
                // The place is still ours, unless the receiver went and
                // cleared the line.
                Some((g, Place::Waiting(_))) if *g == generation => {
                    state.waiting -= 1;
                    let place = state.free_place(index);
                    state.drop_stale_entries();
                    (Some(place), None)
                }
                Some((g, Place::Granted)) if *g == generation => {
                    // Granted a slot it will not use: pass it on.
                    state.granted -= 1;
                    let place = state.free_place(index);
                    (Some(place), state.grant())
                }
                _ => (None, None),
            }
        };
        // The waker the place held, if any, is dropped after the borrow.
        drop(place);
        wake_in_drop(waker);
    }
}

impl<T> Sender<T> {
    /// Sends `value`, waiting while the channel is full. Fails, handing the
    /// value back, if the receiver is gone.
    ///
    /// A send that finds room at once costs the task one unit of its budget,
    /// as [`Receiver::recv`] does; [`try_send`](Self::try_send) never yields.
    ///
    /// Cancel safe: if the future is dropped, the value is dropped with it and
    /// nothing was sent; a slot it had been promised goes to the next sender.
    pub async fn send(&self, value: T) -> Result<(), SendError<T>> {
        let mut value = Some(value);
        let mut in_line = InLine {
            shared: &self.shared,
            place: None,
        };
        let waker = poll_fn(|cx| {
            // Declared first, so dropped after the borrow.
            let _old;
            let mut state = self.shared.state();
            if !state.rx_alive {
                drop(state);
                let value = value.take().expect("polled after completion");
                return Poll::Ready(Err(SendError(value)));
            }
            match in_line.place {
                None => {
                    // First poll: go ahead only if nobody is waiting already.
                    if state.waiting == 0 && state.room() {
                        if !crate::driver::spend_budget() {
                            drop(state);
                            return crate::driver::yield_to_others(cx);
                        }
                        state
                            .queue
                            .push_back(value.take().expect("polled after completion"));
                        return Poll::Ready(Ok(state.rx_waker.take()));
                    }
                    in_line.place = Some(state.take_place(kept_waker(cx.waker())));
                    Poll::Pending
                }
                Some((index, _)) => match &mut state.places[index].1 {
                    Place::Granted => {
                        state.granted -= 1;
                        state.free_place(index);
                        in_line.place = None;
                        state
                            .queue
                            .push_back(value.take().expect("polled after completion"));
                        Poll::Ready(Ok(state.rx_waker.take()))
                    }
                    Place::Waiting(w) => {
                        if !wakes_same(w, cx.waker()) {
                            _old = std::mem::replace(w, kept_waker(cx.waker()));
                        }
                        Poll::Pending
                    }
                    Place::Free => unreachable!("a waiting send lost its place"),
                },
            }
        })
        .await?;
        wake(waker);
        Ok(())
    }

    /// Sends `value` if there is room right now and no other sender is
    /// waiting for it.
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        let waker = {
            let mut state = self.shared.state();
            if !state.rx_alive {
                drop(state);
                return Err(TrySendError::Closed(value));
            }
            if state.waiting != 0 || !state.room() {
                drop(state);
                return Err(TrySendError::Full(value));
            }
            state.queue.push_back(value);
            state.rx_waker.take()
        };
        wake(waker);
        Ok(())
    }

    /// `true` once the receiver has been dropped.
    pub fn is_closed(&self) -> bool {
        !self.shared.state().rx_alive
    }

    /// The most values the channel holds.
    pub fn capacity(&self) -> usize {
        self.shared.state().capacity
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.set(self.shared.senders.get() + 1);
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let senders = self.shared.senders.get() - 1;
        self.shared.senders.set(senders);
        if senders == 0 {
            let waker = self.shared.state().rx_waker.take();
            wake_in_drop(waker);
        }
    }
}

impl<T> Receiver<T> {
    /// Receives the next value, or `None` once every sender is gone and the
    /// channel is empty.
    ///
    /// A value that is ready at once costs the task one unit of its budget,
    /// as in [`mpsc::Receiver::recv`](super::mpsc::Receiver::recv). To drain
    /// what is queued without yielding, use [`try_recv`](Self::try_recv).
    ///
    /// Cancel safe: if the future is dropped, no value is lost; the next call
    /// returns it.
    pub async fn recv(&mut self) -> Option<T> {
        let mut granted = None;
        let value = poll_fn(|cx| {
            // Declared first, so dropped after the borrow.
            let _old;
            let mut state = self.shared.state();
            if !state.queue.is_empty() {
                if !crate::driver::spend_budget() {
                    drop(state);
                    return crate::driver::yield_to_others(cx);
                }
                let value = state.queue.pop_front();
                granted = state.grant();
                return Poll::Ready(value);
            }
            if self.shared.senders.get() == 0 {
                return Poll::Ready(None);
            }
            _old = store_waker(&mut state.rx_waker, cx.waker());
            Poll::Pending
        })
        .await;
        wake(granted);
        value
    }

    /// Takes a value if one is queued, without waiting for one. Fails with
    /// [`TryRecvError::Empty`] if none is, and with [`TryRecvError::Closed`]
    /// once every sender is gone and the channel is empty, when
    /// [`recv`](Self::recv) would return `None`.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let (value, granted) = {
            let mut state = self.shared.state();
            match state.queue.pop_front() {
                Some(value) => (Ok(value), state.grant()),
                None if self.shared.senders.get() == 0 => (Err(TryRecvError::Closed), None),
                None => (Err(TryRecvError::Empty), None),
            }
        };
        wake(granted);
        value
    }

    /// The number of values waiting to be received.
    pub fn len(&self) -> usize {
        self.shared.state().queue.len()
    }

    /// `true` if no value is waiting to be received.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let (rx_waker, leftover, places) = {
            let mut state = self.shared.state();
            state.rx_alive = false;
            let rx_waker = state.rx_waker.take();
            state.line.clear();
            state.free.clear();
            state.waiting = 0;
            state.granted = 0;
            // Every place goes: a send still in line finds its generation
            // gone and the channel closed.
            (
                rx_waker,
                std::mem::take(&mut state.queue),
                std::mem::take(&mut state.places),
            )
        };
        // After the borrow: destructors may use this channel, and the waiting
        // senders find it closed and get their values back. They are woken
        // first: a destructor may panic.
        for (_, place) in places {
            if let Place::Waiting(waker) = place {
                crate::executor::wake(waker);
            }
        }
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
    use std::pin::pin;
    use std::task::Context;

    /// Polls a send once, so that it takes a place in line, then drops it.
    fn give_up_in_line(tx: &Sender<u32>) {
        let mut cx = Context::from_waker(Waker::noop());
        let send = pin!(tx.send(1));
        assert!(send.poll(&mut cx).is_pending());
    }

    #[test]
    fn sends_that_give_up_in_line_leave_no_trail() {
        let (tx, mut rx) = bounded::<u32>(1);
        tx.try_send(0).unwrap();
        // Nobody else waiting: the line empties with the last one.
        for _ in 0..1_000 {
            give_up_in_line(&tx);
        }
        assert_eq!(tx.shared.state().line.len(), 0);

        // One sender stays in line while the others give up: the line stays
        // within a constant factor of it.
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = Box::pin(tx.send(2));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        for _ in 0..1_000 {
            give_up_in_line(&tx);
            assert!(tx.shared.state().line.len() <= 2 + 32);
        }
        // The one still in line keeps its place and gets the next slot.
        assert_eq!(rx.try_recv(), Ok(0));
        assert!(waiting.as_mut().poll(&mut cx).is_ready());
        assert_eq!(rx.try_recv(), Ok(2));
        let state = tx.shared.state();
        assert_eq!(state.line.len(), 0);
        // Every place is free again.
        assert_eq!(state.places.len(), state.free.len());
    }
}
