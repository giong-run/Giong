//! A channel that carries a single value: the usual way to hand a result back
//! to the task that asked for it, on the same worker, on another worker or
//! from a thread outside the runtime.
//!
//! ```
//! use giong::sync::oneshot;
//!
//! giong::block_on(async {
//!     let (tx, rx) = oneshot::channel();
//!     std::thread::spawn(move || {
//!         let _ = tx.send(6 * 7);
//!     });
//!     assert_eq!(rx.await, Ok(42));
//! });
//! ```

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::pin::Pin;
use std::ptr::NonNull;
use std::task::{Context, Poll, Waker};

use super::wait::{self, List, Waiter, WakeList};
use crate::executor::{drop_quietly, quietly, wake_by_ref};

#[cfg(all(loom, test))]
use loom::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex, MutexGuard,
};
#[cfg(not(all(loom, test)))]
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex, MutexGuard,
};

use crate::companion::kept_waker;

// The channel is one block shared by its two ends, with one atomic word of
// state. The bits below say what each end has done; each end owns some of
// the block and touches only that, so neither ever takes a lock on the way
// a value travels. A value that is sent and received costs the two ends
// four or five atomic operations in all, and none when the receiver finds
// the value there at once and the sender is gone: an `Arc<Mutex<_>>` took
// about sixteen (bench/core.sh `oneshot` and `chain`).
//
// Who owns what:
// * `value`: the sender's until it sets `VALUE`, the receiver's from then
//   on (it moves the value out once, when it receives it or is dropped). A
//   sender that finds `RX_CLOSED` set never sets `VALUE` and takes its value
//   back.
// * `rx_waker`: the receiver's while `RX_WAKER` is clear. Once the bit is
//   set the sender may take it and wake it, between setting `TX_CLOSED` and
//   `TX_GONE`, with which it clears the bit; the receiver clears it, and
//   changes the slot again, only in an operation that shows `TX_CLOSED`
//   clear. A waker still there when the block is freed is dropped then.
// * `tx_waiters`: behind a mutex, because `Sender::closed` takes `&self` and
//   a `Sender` is `Sync`. Only that rarely used path and a receiver dropped
//   while it waits ever lock it.
// * the block: freed by the end that sets the second of `RX_GONE` and
//   `TX_GONE`, or that finds the other one set; an end that has to wake
//   the other sets its `_CLOSED` bit first, wakes, and only then its
//   `_GONE` bit, so the block outlives the wake-up.

/// `value` holds the sent value, which now belongs to the receiver.
const VALUE: usize = 1;
/// `rx_waker` holds the waiting receiver's waker.
const RX_WAKER: usize = 1 << 1;
/// `tx_waiters` may hold a waiting `Sender::closed`.
const TX_WAKER: usize = 1 << 2;
/// The receiver was dropped: a value can no longer be sent.
const RX_CLOSED: usize = 1 << 3;
/// The sender sent its value or was dropped.
const TX_CLOSED: usize = 1 << 4;
/// The receiver no longer touches the block.
const RX_GONE: usize = 1 << 5;
/// The sender no longer touches the block.
const TX_GONE: usize = 1 << 6;

/// An `UnsafeCell` with loom's access tracking under the loom models.
#[cfg(not(all(loom, test)))]
struct Cell<T>(std::cell::UnsafeCell<T>);

#[cfg(not(all(loom, test)))]
impl<T> Cell<T> {
    fn new(value: T) -> Self {
        Self(std::cell::UnsafeCell::new(value))
    }

    fn with<R>(&self, f: impl FnOnce(*const T) -> R) -> R {
        f(self.0.get())
    }

    fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        f(self.0.get())
    }
}

#[cfg(all(loom, test))]
#[allow(clippy::unsafe_removed_from_name)]
use loom::cell::UnsafeCell as Cell;

struct Inner<T> {
    state: AtomicUsize,
    value: Cell<MaybeUninit<T>>,
    rx_waker: Cell<MaybeUninit<Waker>>,
    tx_waiters: Mutex<List>,
}

impl<T> Inner<T> {
    fn lock_tx_waiters(&self) -> MutexGuard<'_, List> {
        self.tx_waiters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wakes every task that waits in [`Sender::closed`]: called by the
    /// receiver between setting `RX_CLOSED`, after which nobody starts to
    /// wait, and `RX_GONE`.
    fn wake_closed(&self) {
        let mut wakers = WakeList::new();
        let mut list = self.lock_tx_waiters();
        loop {
            while wakers.has_room() {
                let Some(node) = list.pop_front() else {
                    drop(list);
                    wakers.wake_all();
                    return;
                };
                // SAFETY: just unlinked under our lock.
                unsafe { wait::finish(node, wait::CLOSED, &mut wakers) };
            }
            drop(list);
            wakers.wake_all();
            list = self.lock_tx_waiters();
        }
    }
}

/// Frees the block. Called once, by the second end to leave it, after an
/// acquire of the state that shows the other end gone.
///
/// # Safety
///
/// Both ends are done with the block, and `value` holds nothing that is
/// still owed a drop (the receiver drops a value it did not receive).
unsafe fn free<T>(inner: NonNull<Inner<T>>) {
    {
        // SAFETY: nobody else uses the block now.
        let inner = unsafe { inner.as_ref() };
        if inner.state.load(Ordering::Relaxed) & RX_WAKER != 0 {
            // SAFETY: the bit says the slot holds a waker, and nobody else
            // can reach it any more.
            inner
                .rx_waker
                .with_mut(|w| unsafe { drop_left((*w).as_mut_ptr()) });
        }
    }
    // SAFETY: made by `block::make` in `channel`, and nobody else uses it.
    unsafe { block::unmake(inner) };
}

/// Drops the waker of a receiver that nobody woke: it gave up first, or found
/// the value as it was about to wait. Maybe it is the sender that does. A
/// panic in the waker's destructor is no loss of the sender's, nor of the
/// block.
///
/// # Safety
///
/// `waker` points to a waker that nobody uses any more, nor will again.
#[cold]
#[inline(never)]
unsafe fn drop_left(waker: *mut Waker) {
    // SAFETY: the caller's.
    quietly(|| unsafe { waker.drop_in_place() });
}

/// Wakes whoever waits in [`Sender::closed`], and leaves the block. Out of
/// line with all that is left to do: a receiver is dropped after every value,
/// and small enough to be inlined where that is.
///
/// # Safety
///
/// The caller is the receiver, which has set `RX_CLOSED` and not left yet.
#[cold]
#[inline(never)]
unsafe fn leave_waking<T>(ptr: NonNull<Inner<T>>) {
    // SAFETY: the receiver has not left yet.
    let inner = unsafe { ptr.as_ref() };
    inner.wake_closed();
    if inner.state.fetch_or(RX_GONE, Ordering::AcqRel) & TX_GONE != 0 {
        // SAFETY: the sender left while we woke it, and so do we.
        unsafe { free(ptr) };
    }
}

/// Where a channel's block comes from: this thread's cache of task blocks
/// (see [`crate::taskbox`]), which saves the allocator's slow path when
/// many channels are alive at once (`bench/core.sh chain`: a chain of 1000
/// tasks holds 1000 of them, more than glibc's per-thread cache keeps).
/// `Box` under loom, which tracks its allocations.
#[cfg(not(all(loom, test)))]
mod block {
    use std::alloc::Layout;
    use std::ptr::NonNull;

    /// Gives a block back when dropped, even while a destructor unwinds.
    struct Give(NonNull<u8>, Layout);

    impl Drop for Give {
        fn drop(&mut self) {
            crate::taskbox::give_known(self.0, self.1);
        }
    }

    /// `value` in a block of its own. `T` is never zero-sized (the
    /// channel's state is part of it).
    pub(super) fn make<T>(value: T) -> NonNull<T> {
        let ptr = crate::taskbox::take_shared(Layout::new::<T>()).cast::<T>();
        // SAFETY: the block is valid for writes of a `T` and aligned for it
        // (taken with its layout).
        unsafe { ptr.as_ptr().write(value) };
        ptr
    }

    /// # Safety
    ///
    /// `ptr` came from [`make`] and nobody uses it any more.
    pub(super) unsafe fn unmake<T>(ptr: NonNull<T>) {
        let _give = Give(ptr.cast(), Layout::new::<T>());
        // SAFETY: a `T` written by `make`, dropped once (the caller's
        // promise); `_give` hands the block back after, even on a panic.
        unsafe { std::ptr::drop_in_place(ptr.as_ptr()) };
    }
}

#[cfg(all(loom, test))]
mod block {
    use std::ptr::NonNull;

    pub(super) fn make<T>(value: T) -> NonNull<T> {
        NonNull::from(Box::leak(Box::new(value)))
    }

    pub(super) unsafe fn unmake<T>(ptr: NonNull<T>) {
        // SAFETY: leaked from a `Box` by `make`, given back once.
        drop(unsafe { Box::from_raw(ptr.as_ptr()) });
    }
}

/// Creates a channel for one value.
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let inner = block::make(Inner {
        state: AtomicUsize::new(0),
        value: Cell::new(MaybeUninit::uninit()),
        rx_waker: Cell::new(MaybeUninit::uninit()),
        tx_waiters: Mutex::new(List::new()),
    });
    (
        Sender {
            inner,
            _value: PhantomData,
        },
        Receiver {
            inner,
            received: false,
            _value: PhantomData,
        },
    )
}

/// Sends the value. `Send` and `Sync` when `T` is `Send`.
pub struct Sender<T> {
    inner: NonNull<Inner<T>>,
    _value: PhantomData<T>,
}

/// Receives the value: await it. `Send` and `Sync` when `T` is `Send`.
pub struct Receiver<T> {
    inner: NonNull<Inner<T>>,
    /// The value has been moved out of the block.
    received: bool,
    _value: PhantomData<T>,
}

// SAFETY: the value crosses threads, so `T: Send`. Neither end hands out a
// `&T`, and what `&Sender` and `&Receiver` reach is the atomic state and
// the mutex around the sender's waker (`Receiver` changes anything else
// only through `&mut`), so `Sync` needs no more than `Send` does, as with
// the `Arc<Mutex<_>>` this used to be.
unsafe impl<T: Send> Send for Sender<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for Sender<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Send for Receiver<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for Receiver<T> {}
// Neither end is ever pinned in place (the block is on the heap), and a
// panic leaves the state word consistent: as with the `Arc<Mutex<_>>`.
impl<T> Unpin for Sender<T> {}
impl<T> Unpin for Receiver<T> {}
impl<T> UnwindSafe for Sender<T> {}
impl<T> UnwindSafe for Receiver<T> {}
impl<T> RefUnwindSafe for Sender<T> {}
impl<T> RefUnwindSafe for Receiver<T> {}

/// The sender was dropped without sending a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecvError;

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the sender was dropped without sending a value")
    }
}

impl std::error::Error for RecvError {}

/// Why [`Receiver::try_recv`] returned no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryRecvError {
    /// No value yet; the sender is still alive.
    Empty,
    /// The sender was dropped without sending a value, or the value was
    /// already taken.
    Closed,
}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TryRecvError::Empty => f.write_str("no value has been sent yet"),
            TryRecvError::Closed => f.write_str("the channel is closed"),
        }
    }
}

impl std::error::Error for TryRecvError {}

impl<T> Sender<T> {
    fn inner(&self) -> &Inner<T> {
        // SAFETY: the block lives until both ends have left it, and this
        // one has not.
        unsafe { self.inner.as_ref() }
    }

    /// Sends `value`, waking the receiver. Fails, handing the value back, if
    /// the receiver is gone.
    pub fn send(self, value: T) -> Result<(), T> {
        let this = ManuallyDrop::new(self);
        // SAFETY: the slot is the sender's until it sets `VALUE`.
        this.inner()
            .value
            .with_mut(|slot| unsafe { (*slot).write(value) });
        // SAFETY: called once, as the sender leaves; `ManuallyDrop` keeps
        // `Drop` from leaving a second time.
        match unsafe { leave_tx(this.inner, true) } {
            None => Ok(()),
            Some(value) => Err(value),
        }
    }

    /// `true` once the receiver has been dropped: nobody wants the value any
    /// more, so the work that would produce it can stop.
    pub fn is_closed(&self) -> bool {
        self.inner().state.load(Ordering::Acquire) & RX_CLOSED != 0
    }

    /// Waits until the receiver is dropped. Useful to abandon work whose
    /// result nobody will read, for example with a `select` on both.
    ///
    /// Several tasks may wait at once: each is woken.
    ///
    /// Cancel safe: it changes nothing.
    pub async fn closed(&self) {
        Closed {
            sender: self,
            node: Waiter::new(),
            queued: false,
        }
        .await
    }
}

/// The sender leaves the block, having stored a value in it if `sent`: it
/// publishes the value, wakes a waiting receiver and gives the block up.
/// Returns the value if the receiver is gone, so that `send` can hand it
/// back.
///
/// # Safety
///
/// Called once per channel, by its sender, which does not touch the block
/// again; with `sent`, `value` holds the sender's value.
unsafe fn leave_tx<T>(ptr: NonNull<Inner<T>>, sent: bool) -> Option<T> {
    // SAFETY: the sender has not left yet, so the block is alive.
    let inner = unsafe { ptr.as_ref() };
    let mut state = inner.state.load(Ordering::Acquire);
    loop {
        if state & RX_CLOSED != 0 {
            // Nobody will receive: the value stays the sender's.
            let back = sent.then(|| {
                // SAFETY: `VALUE` was never set, so the slot is still ours,
                // and with `sent` it holds our value.
                inner
                    .value
                    .with(|slot| unsafe { (*slot).assume_init_read() })
            });
            if state & RX_GONE != 0 {
                // SAFETY: the receiver is gone and so are we.
                unsafe { free(ptr) };
            } else if inner.state.fetch_or(TX_CLOSED | TX_GONE, Ordering::AcqRel) & RX_GONE != 0 {
                // SAFETY: as above, the receiver left in the meantime.
                unsafe { free(ptr) };
            }
            return back;
        }
        let closed = if sent { TX_CLOSED | VALUE } else { TX_CLOSED };
        // A receiver that waits must be woken before the sender leaves:
        // its waker lives in the block.
        let wake = state & RX_WAKER != 0;
        let next = if wake {
            state | closed
        } else {
            state | closed | TX_GONE
        };
        match inner
            .state
            .compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
        {
            // The receiver has not left (`RX_CLOSED` was clear), so the
            // block is not ours to free.
            Ok(_) if !wake => return None,
            Ok(_) => break,
            Err(now) => state = now,
        }
    }
    // SAFETY: `RX_WAKER` is set and `TX_CLOSED` now too, so the waker is the
    // sender's: the receiver changes neither the slot nor the bit any more
    // (it may still compare the slot with another waker, which looks at the
    // two pointers alone), and the block stays until `TX_GONE`.
    let waker = inner.rx_waker.with(|w| unsafe { (*w).assume_init_read() });
    // Not `wake`, which takes a waker of giong's more instructions than the two.
    wake_by_ref(&waker);
    drop_quietly(waker);
    // Both at once: the bit is set and the slot empty, which nobody may see
    // who could free the block. The one is clear and the other set, so this
    // turns both over.
    if inner.state.fetch_xor(TX_GONE | RX_WAKER, Ordering::AcqRel) & RX_GONE != 0 {
        // SAFETY: the receiver left while we woke it.
        unsafe { free(ptr) };
    }
    None
}

/// Future of [`Sender::closed`].
struct Closed<'a, T> {
    sender: &'a Sender<T>,
    /// Pinned with the future; in the block's list while `queued`, unless
    /// the receiver took it out.
    node: Waiter,
    queued: bool,
}

impl<T> Future for Closed<'_, T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: nothing is moved out; the node stays pinned while linked
        // (`Drop` unlinks it).
        let this = unsafe { self.get_unchecked_mut() };
        let inner = this.sender.inner();
        if inner.state.load(Ordering::Acquire) & RX_CLOSED != 0 {
            return Poll::Ready(());
        }
        let old = {
            let mut list = inner.lock_tx_waiters();
            if !this.queued {
                this.queued = true;
                // SAFETY: we hold the lock; the node is pinned in this
                // future, and `Drop` unlinks it before it goes.
                unsafe { list.push_back(NonNull::from(&this.node)) };
            }
            // SAFETY: we hold the lock.
            unsafe { this.node.set_waker(cx.waker()) }
        };
        // Outside the lock: the last waker of a task may take what the task
        // owned with it.
        drop(old);
        // A receiver dropped before this finds no bit and wakes nobody, and
        // this sees it closed; one dropped after sees the bit and wakes the
        // waker stored above.
        if inner.state.fetch_or(TX_WAKER, Ordering::AcqRel) & RX_CLOSED != 0 {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl<T> Drop for Closed<'_, T> {
    fn drop(&mut self) {
        if self.queued {
            let mut list = self.sender.inner().lock_tx_waiters();
            // SAFETY: the node is ours, alive, and linked (if at all) in
            // this list; we hold the lock.
            unsafe { list.remove(NonNull::from(&self.node)) };
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        // SAFETY: the sender leaves once, here (`send` skips this).
        unsafe { leave_tx(self.inner, false) };
    }
}

impl<T> Receiver<T> {
    fn inner(&self) -> &Inner<T> {
        // SAFETY: the block lives until both ends have left it, and this
        // one has not.
        unsafe { self.inner.as_ref() }
    }

    /// Moves the value out of the block.
    ///
    /// # Safety
    ///
    /// `VALUE` is set and the value has not been received.
    unsafe fn take(&mut self) -> T {
        self.received = true;
        // SAFETY: `VALUE` makes the slot ours, and it holds a value that
        // nobody moved out yet.
        self.inner()
            .value
            .with(|slot| unsafe { (*slot).assume_init_read() })
    }

    /// Takes the value if it has arrived, without waiting.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        if self.received {
            return Err(TryRecvError::Closed);
        }
        let state = self.inner().state.load(Ordering::Acquire);
        if state & VALUE != 0 {
            // SAFETY: just checked, and not received yet.
            Ok(unsafe { self.take() })
        } else if state & TX_CLOSED != 0 {
            Err(TryRecvError::Closed)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Stores the task's waker for the sender, unless the sender is done.
    /// Returns the state seen last.
    fn register(&mut self, mut state: usize, waker: &Waker) -> usize {
        let inner = self.inner();
        if state & RX_WAKER != 0 {
            // SAFETY: the bit was set, so the slot has held a waker since.
            // The sender may have taken it meanwhile, by a read too: what is
            // compared are the pointers, which are still there. They are not
            // those of a new waker in the place of a freed one, since the old
            // one and `waker` both were there when `state` was read. So not
            // `wakes_same`, which looks into a waker bound to a grant: that
            // may be freed, and is taken back and made anew below.
            #[allow(clippy::disallowed_methods)]
            let same = inner
                .rx_waker
                .with(|w| unsafe { (*w).assume_init_ref() }.will_wake(waker));
            if same {
                return state;
            }
            while let Err(now) = inner.state.compare_exchange_weak(
                state,
                state & !RX_WAKER,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                if now & TX_CLOSED != 0 {
                    // The sender is done, and the old waker and the bit are
                    // its own.
                    return now;
                }
                state = now;
            }
            // SAFETY: the bit is clear and the sender had not closed, so it
            // will not read the slot: it is ours, and holds the old waker.
            inner
                .rx_waker
                .with_mut(|w| unsafe { (*w).assume_init_drop() });
        }
        // SAFETY: `RX_WAKER` is clear, so the slot is ours, and empty.
        inner
            .rx_waker
            .with_mut(|w| unsafe { (*w).write(kept_waker(waker)) });
        // A sender that closes after this sees the bit and wakes the waker;
        // one that closed before shows here.
        inner.state.fetch_or(RX_WAKER, Ordering::AcqRel) | RX_WAKER
    }
}

impl<T> Future for Receiver<T> {
    type Output = Result<T, RecvError>;

    /// Resolves to the value, or to [`RecvError`] if the sender was dropped
    /// without sending one. Cancel safe: a value sent while this future is
    /// dropped is dropped with the receiver.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.received {
            return Poll::Ready(Err(RecvError));
        }
        let mut state = this.inner().state.load(Ordering::Acquire);
        if state & TX_CLOSED == 0 {
            state = this.register(state, cx.waker());
        }
        if state & VALUE != 0 {
            // SAFETY: just checked, and not received yet.
            Poll::Ready(Ok(unsafe { this.take() }))
        } else if state & TX_CLOSED != 0 {
            Poll::Ready(Err(RecvError))
        } else {
            Poll::Pending
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let ptr = self.inner;
        // SAFETY: the receiver has not left yet.
        let inner = unsafe { ptr.as_ref() };
        let mut value = None;
        let mut state = inner.state.load(Ordering::Acquire);
        loop {
            if state & VALUE != 0 && !self.received {
                // A value nobody received: dropped below, outside the block.
                self.received = true;
                // SAFETY: `VALUE` makes the slot ours, and it still holds
                // the value.
                value = Some(
                    inner
                        .value
                        .with(|slot| unsafe { (*slot).assume_init_read() }),
                );
            }
            if state & TX_GONE != 0 {
                // SAFETY: the sender is gone, and so are we.
                unsafe { free(ptr) };
                break;
            }
            // A sender waiting in `closed` must be woken before we leave.
            let wake = state & TX_WAKER != 0 && state & TX_CLOSED == 0;
            let next = if wake {
                state | RX_CLOSED
            } else {
                state | RX_CLOSED | RX_GONE
            };
            match inner.state.compare_exchange_weak(
                state,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                // The sender has not left (`TX_GONE` was clear).
                Ok(_) if !wake => break,
                Ok(_) => {
                    // SAFETY: `RX_CLOSED` is set, and `RX_GONE` not yet.
                    unsafe { leave_waking(ptr) };
                    break;
                }
                Err(now) => state = now,
            }
        }
        // Outside the block: the value's destructor may use this channel's
        // sender (it cannot reach the receiver).
        drop(value);
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("oneshot::Sender")
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("oneshot::Receiver { .. }")
    }
}

/// Every interleaving of the two ends on two threads, and every outcome of
/// their memory orderings that loom explores: no value is lost or dropped
/// twice, no wake-up is lost, and the block is freed once
/// (`RUSTFLAGS="--cfg loom" cargo test --release --lib sync::oneshot`).
#[cfg(all(loom, test))]
mod loom_models {
    use super::*;
    use loom::sync::atomic::AtomicUsize;
    use loom::sync::Arc;
    use loom::thread;
    use std::task::Wake;

    /// Counts its wake-ups.
    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: std::sync::Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &std::sync::Arc<Self>) {
            self.0.fetch_add(1, Ordering::Release);
        }
    }

    fn waker() -> (std::sync::Arc<Count>, Waker) {
        let count = std::sync::Arc::new(Count(AtomicUsize::new(0)));
        (count.clone(), Waker::from(count))
    }

    /// Counts the drops of the values it stands for.
    struct Tracked(Arc<AtomicUsize>);

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Polls `rx` until it is ready, waiting for a wake-up between polls,
    /// as an executor would: a lost wake-up leaves loom with a thread that
    /// spins forever, which it reports.
    fn wait<T>(rx: &mut Receiver<T>) -> Result<T, RecvError> {
        let (count, waker) = waker();
        let mut cx = Context::from_waker(&waker);
        loop {
            let seen = count.0.load(Ordering::Acquire);
            if let Poll::Ready(out) = Pin::new(&mut *rx).poll(&mut cx) {
                return out;
            }
            while count.0.load(Ordering::Acquire) == seen {
                thread::yield_now();
            }
        }
    }

    #[test]
    fn a_value_sent_from_another_thread_arrives() {
        loom::model(|| {
            let (tx, mut rx) = channel();
            let t = thread::spawn(move || tx.send(7).unwrap());
            assert_eq!(wait(&mut rx), Ok(7));
            t.join().unwrap();
        });
    }

    #[test]
    fn a_dropped_sender_wakes_the_receiver() {
        loom::model(|| {
            let (tx, mut rx) = channel::<u32>();
            let t = thread::spawn(move || drop(tx));
            assert_eq!(wait(&mut rx), Err(RecvError));
            t.join().unwrap();
        });
    }

    /// The receiver goes while the value is sent: the value is either
    /// handed back to the sender or dropped by the receiver, once.
    #[test]
    fn a_value_sent_as_the_receiver_goes_is_dropped_once() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let (tx, mut rx) = channel();
            let value = Tracked(drops.clone());
            let t = thread::spawn(move || {
                // Handed back or not, dropped here or by the receiver.
                let _ = tx.send(value);
            });
            // The receiver waits first, so the sender may have a waker to
            // wake while the receiver leaves.
            let (_, waker) = waker();
            let _ = Pin::new(&mut rx).poll(&mut Context::from_waker(&waker));
            drop(rx);
            t.join().unwrap();
            assert_eq!(drops.load(Ordering::Relaxed), 1);
        });
    }

    /// The receiver replaces its waker while the sender sends: the newer
    /// waker, or the poll itself, sees the value. The older one is dropped
    /// once, by whichever end has it then.
    #[test]
    fn a_receiver_that_moves_to_another_waker_still_gets_the_value() {
        loom::model(|| {
            let (tx, mut rx) = channel();
            let (count, first) = waker();
            if let Poll::Ready(v) = Pin::new(&mut rx).poll(&mut Context::from_waker(&first)) {
                // Not sent yet: the sender runs on another thread below.
                panic!("ready before the send: {v:?}");
            }
            let t = thread::spawn(move || tx.send(3).unwrap());
            assert_eq!(wait(&mut rx), Ok(3));
            t.join().unwrap();
            drop((rx, first));
            assert_eq!(std::sync::Arc::strong_count(&count), 1);
        });
    }

    #[test]
    fn closed_wakes_when_the_receiver_goes() {
        loom::model(|| {
            let (tx, rx) = channel::<u32>();
            let t = thread::spawn(move || drop(rx));
            let (count, waker) = waker();
            let mut cx = Context::from_waker(&waker);
            let mut closed = Box::pin(tx.closed());
            loop {
                let seen = count.0.load(Ordering::Acquire);
                if closed.as_mut().poll(&mut cx).is_ready() {
                    break;
                }
                while count.0.load(Ordering::Acquire) == seen {
                    thread::yield_now();
                }
            }
            drop(closed);
            assert!(tx.is_closed());
            t.join().unwrap();
        });
    }

    /// One task gives up waiting in `closed` as the receiver goes, another
    /// goes on: its node leaves the list on one side only, and the one that
    /// stays is woken.
    #[test]
    fn closed_wakes_the_waiter_that_stays_as_another_gives_up() {
        loom::model(|| {
            let (tx, rx) = channel::<u32>();
            let (_, first) = waker();
            let mut gives_up = Box::pin(tx.closed());
            let _ = gives_up.as_mut().poll(&mut Context::from_waker(&first));
            let mut stays = Box::pin(tx.closed());
            let (count, second) = waker();
            let mut cx = Context::from_waker(&second);
            assert!(stays.as_mut().poll(&mut cx).is_pending());
            let t = thread::spawn(move || drop(rx));
            drop(gives_up);
            loop {
                let seen = count.0.load(Ordering::Acquire);
                if stays.as_mut().poll(&mut cx).is_ready() {
                    break;
                }
                while count.0.load(Ordering::Acquire) == seen {
                    thread::yield_now();
                }
            }
            // The block outlives the wake-up, whoever leaves first.
            drop(stays);
            drop(tx);
            t.join().unwrap();
        });
    }
}
