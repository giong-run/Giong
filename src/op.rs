//! A single-shot I/O operation as a future, on either driver.

use std::any::Any;
use std::future::{poll_fn, Future};
use std::marker::PhantomData;
use std::mem;
use std::pin::Pin;
use std::task::{Context, Poll};
#[cfg(target_os = "linux")]
use std::time::Duration;

use crate::budget;
use crate::companion::Kept;
use crate::driver::{Driver, Io, Start, ZeroCopyHold};
#[cfg(target_os = "linux")]
use crate::driver::{ENDS_WAIT_FOR_ROOM, F_ROOM};
use crate::runtime;
#[cfg(unix)]
use crate::sys::RawSock;

/// One operation → one result.
///
/// `T` are the resources the operation points at (typically the buffer).
/// They are owned by the future while the operation is in flight and
/// returned together with the result. If the future is dropped first,
/// ownership moves to the driver until nothing can use them any more (see
/// the `driver` module docs).
pub(crate) struct Op<T: 'static> {
    io: Option<Io>,
    /// Driver key while in flight (32 bits, so that an operation, which
    /// every I/O future holds, stays small), with [`CHARGED`] set when it
    /// holds an I/O slot of a budget.
    key: Option<u32>,
    data: Option<T>,
    /// What a zero-copy send leaves with the driver when it returns at its
    /// result (a [`ZeroCopyHold`](crate::driver::ZeroCopyHold)).
    hold: Option<Box<ZeroCopyHold>>,
    /// The worker whose driver owns `key`.
    worker_uid: usize,
    /// Operations are tied to one worker thread.
    _not_send: PhantomData<*const ()>,
}

/// Waits until socket `fd` can take more, for a caller that writes to it
/// itself and got `EAGAIN`. Returns a non-negative value when the caller
/// should try again.
#[cfg(unix)]
pub(crate) async fn writable(fd: RawSock) -> i32 {
    // SAFETY: the operation has no pointers.
    let (res, _, ()) = unsafe { Op::new(Io::Writable { fd }, ()) }.await;
    // Not room, but a peer that has closed its sending side, as a client may
    // that has asked for all it wants: the ring reports that whether asked or
    // not, and would each time.
    #[cfg(target_os = "linux")]
    if res > 0 && res & ENDS_WAIT_FOR_ROOM == 0 {
        return room(fd).await;
    }
    res
}

/// [`writable`] once it is known that the peer has closed its sending side
/// ([`Driver::start_room`]).
#[cfg(target_os = "linux")]
async fn room(fd: RawSock) -> i32 {
    // SAFETY: the operation has no pointers.
    let mut op = unsafe { Op::new(Io::Writable { fd }, ()) };
    poll_fn(|cx| {
        if op.key.is_some() {
            return Pin::new(&mut op).poll(cx).map(|(res, _, ())| res);
        }
        runtime::with_worker(|w| {
            match start_room(w, &mut w.driver.borrow_mut(), fd, false, cx.waker()) {
                Charged::Done(res, _) => Poll::Ready(res),
                Charged::Submitted(key) => {
                    op.key = Some(key);
                    op.worker_uid = w.shared.uid;
                    Poll::Pending
                }
                Charged::Waiting => Poll::Pending,
            }
        })
    })
    .await
}

/// [`Driver::start_room`] under the budget of the task being polled, if any.
#[cfg(target_os = "linux")]
#[cold]
#[inline(never)]
fn start_room(
    w: &runtime::Worker,
    driver: &mut Driver,
    fd: RawSock,
    for_send: bool,
    waker: &std::task::Waker,
) -> Charged {
    let budget = w.budget.get();
    let start = |driver: &mut Driver| driver.start_room(fd, for_send, waker);
    if !budget.is_null() {
        return start_charged(w, driver, waker, budget, start);
    }
    match start(driver) {
        Start::Done(res, flags) => Charged::Done(res, flags),
        Start::Submitted(key) => Charged::Submitted(op_key(key)),
    }
}

/// Set in `Op::key` when the operation holds an I/O slot of the budget its
/// task runs in ([`crate::budget`]): the worker keeps the slot by key until
/// the kernel completes the operation.
const CHARGED: u32 = 1 << 31;

// `Op` never hands out a pinned reference to `T`; it only moves it in and out.
impl<T: 'static> Unpin for Op<T> {}

impl<T: 'static> Op<T> {
    /// # Safety
    ///
    /// Every pointer in `io` must point into memory owned by `data` (or into
    /// `'static` memory) at an address that does not change when `data` moves,
    /// and stays valid when `data` moves: heap memory reached through a raw
    /// pointer or a `Vec`, an [`IoBuf`](crate::buf::IoBuf), or a
    /// [`KernelBox`](crate::kbox::KernelBox), never a pointer taken from a
    /// `Box` that then moves.
    pub(crate) unsafe fn new(io: Io, data: T) -> Self {
        Self {
            io: Some(io),
            key: None,
            data: Some(data),
            hold: None,
            worker_uid: 0,
            _not_send: PhantomData,
        }
    }

    /// A zero-copy send that completes once it has its result, rather than
    /// once the kernel stops reading its buffers: `hold` keeps what the
    /// kernel may still read alive, with the driver, until then.
    ///
    /// # Safety
    ///
    /// As for [`new`](Self::new), and what the kernel still reads after the
    /// result must be owned by `hold`.
    pub(crate) unsafe fn with_hold(io: Io, data: T, hold: Option<Box<ZeroCopyHold>>) -> Self {
        // SAFETY: the caller upholds `new`'s contract.
        let mut op = unsafe { Self::new(io, data) };
        op.hold = hold;
        op
    }
}

#[cfg(windows)]
impl<T: 'static> Op<T> {
    /// Ends the operation early while this future keeps waiting for it: its
    /// result is then an abort (`ERROR_OPERATION_ABORTED`), unless the
    /// operation had finished, and the resources come back with it as
    /// always. `false` if the driver does not have the operation (never
    /// polled, or waiting for one of a budget's I/O slots): nothing of it
    /// is in the kernel, and [`take_unstarted`](Self::take_unstarted) gives
    /// the resources back.
    pub(crate) fn abort(&mut self) -> bool {
        let Some(key) = self.key else {
            return false;
        };
        runtime::with_worker(|w| {
            if self.worker_uid != w.shared.uid {
                wrong_worker();
            }
            w.driver.borrow_mut().abort_op((key & !CHARGED) as usize);
        });
        true
    }

    /// The resources of an operation that the driver does not have, which
    /// must not be polled again. `None` once it is with the driver or done.
    pub(crate) fn take_unstarted(&mut self) -> Option<T> {
        if self.key.is_some() {
            return None;
        }
        self.io = None;
        self.data.take()
    }
}

/// Whether `fd`, the socket of an operation, is one of UDP.
#[cfg(target_os = "linux")]
fn is_udp(fd: RawSock) -> bool {
    // SAFETY: whoever started the operation keeps its socket open until it is
    // done.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    let udp = crate::sys::socket::SockRef::from(&fd).is_udp();
    #[cfg(feature = "unstable-record")]
    let udp = crate::record::flag(crate::record::FLAG_UDP, udp);
    udp
}

#[cfg(target_os = "linux")]
impl<T: 'static> Op<T> {
    /// After `EAGAIN` with `flags`: sees to it that this is woken when it is
    /// to go again, if it is a send. `false` if it is to go again at once.
    ///
    /// A socket can be writable and refuse all the same: Linux judges the
    /// first by the socket's own buffer, but at its limit for the memory of
    /// all TCP sockets it takes nothing more for one whose buffer has a fixed
    /// size (`SO_SNDBUF`). From the third refusal in a row on, a pause goes by
    /// between the news of room and the next try: 1 ms, and twice as long each
    /// time up to 32 ms, much as the kernel itself pauses in a send that
    /// blocks. Not so for UDP, which takes a datagram whenever it says that
    /// there is room: one of many sends on a socket is refused there because
    /// others were first, and would fall behind those that come later.
    #[cold]
    #[inline(never)]
    fn waits_for_room(
        &mut self,
        w: &runtime::Worker,
        driver: &mut Driver,
        flags: u32,
        waker: &std::task::Waker,
    ) -> bool {
        let Some(io) = &mut self.io else {
            return false;
        };
        let Some(fd) = io.sends_when_ready() else {
            return false;
        };
        if flags & F_ROOM != 0 {
            let Some(paused) = io.refusals().checked_sub(3) else {
                return false;
            };
            // Nothing is with the driver meanwhile: whoever polls this next
            // sends.
            crate::time::wake_after(w, Duration::from_millis(1 << paused.min(5)), waker);
            return true;
        }
        match start_room(w, driver, fd, true, waker) {
            Charged::Submitted(key) => {
                if io.refusals() < 2 || !is_udp(fd) {
                    io.count_refusal();
                }
                self.key = Some(key);
                self.worker_uid = w.shared.uid;
                true
            }
            Charged::Waiting => true,
            Charged::Done(..) => false,
        }
    }
}

impl<T: 'static> Future for Op<T> {
    /// `(result, completion flags, resources)`.
    type Output = (i32, u32, T);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        runtime::with_worker(|w| {
            let mut driver = w.driver.borrow_mut();
            loop {
                let (res, flags) = match this.key {
                    None => {
                        let io = this.io.expect("giong: operation polled after completion");
                        let budget = w.budget.get();
                        if !budget.is_null() {
                            // Inside a budget: out of line, so that code
                            // without budgets pays one test here.
                            let start = |driver: &mut Driver| driver.start(&io, cx.waker());
                            match start_charged(w, &mut driver, cx.waker(), budget, start) {
                                Charged::Done(res, flags) => (res, flags),
                                Charged::Submitted(key) => {
                                    this.key = Some(key);
                                    this.worker_uid = w.shared.uid;
                                    return Poll::Pending;
                                }
                                Charged::Waiting => return Poll::Pending,
                            }
                        } else {
                            match driver.start(&io, cx.waker()) {
                                Start::Done(res, flags) => (res, flags),
                                Start::Submitted(key) => {
                                    this.key = Some(op_key(key));
                                    this.worker_uid = w.shared.uid;
                                    return Poll::Pending;
                                }
                            }
                        }
                    }
                    Some(key) => {
                        if this.worker_uid != w.shared.uid {
                            drop(driver);
                            wrong_worker();
                        }
                        let slot = key & !CHARGED;
                        match driver.poll_op(slot as usize, cx.waker(), &mut this.hold) {
                            Poll::Ready(done) => {
                                this.key = None;
                                if key & CHARGED != 0 {
                                    // The kernel is done: the slot goes back.
                                    drop(budget::release_io(w, slot));
                                }
                                done
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                };
                if res == -crate::sys::errno::EAGAIN
                    && this.io.is_some_and(|io| io.waits_when_not_ready())
                {
                    // Nothing was transferred. A receive: io_uring gave up
                    // waiting on a non-blocking socket (Linux 6.0 and 6.1 do
                    // after a second `EAGAIN`), and submitting it again waits
                    // afresh.
                    //
                    // A send: there is no room. It never waits in the ring
                    // (see `send_flags` in `driver::uring`), but here, and
                    // goes again once there is.
                    #[cfg(target_os = "linux")]
                    if this.waits_for_room(w, &mut driver, flags, cx.waker()) {
                        return Poll::Pending;
                    }
                    continue;
                }
                #[cfg(target_os = "linux")]
                if res == -libc::ECANCELED
                    && this.io.is_some_and(|io| io.restarts_when_cut())
                    && crate::task::restart_after_cut()
                {
                    // Cut by a deadline linked to it on io_uring, yet polled
                    // again: by code outside the scope that started it (an
                    // operation that outlives its future's poll, such as the
                    // watch an ipc endpoint keeps), since a scope never
                    // polls its body after its deadline. Nothing was
                    // transferred; it waits afresh, under the deadline in
                    // force now, if any.
                    continue;
                }
                if res == -crate::sys::errno::EOPNOTSUPP {
                    if let Some(copying) = this.io.and_then(|io| io.copying()) {
                        // A zero-copy send the socket refuses (kernel TLS):
                        // nothing was sent, so the same bytes go again with
                        // a copy. The hold stays here, still keeping alive
                        // what the send points at, and its report turns
                        // zero-copy off for the socket's later sends.
                        if let Some(hold) = &this.hold {
                            hold.copied.set(true);
                        }
                        this.io = Some(copying);
                        continue;
                    }
                }
                this.io = None;
                let data = this.data.take().expect("operation resources");
                return Poll::Ready((res, flags, data));
            }
        })
    }
}

impl<T: 'static> Drop for Op<T> {
    fn drop(&mut self) {
        // Never submitted, or already completed: nothing is in flight.
        let Some(charged_key) = self.key.take() else {
            return;
        };
        let key = charged_key & !CHARGED;
        let mut data = self.data.take().map(|data| (data, self.hold.take()));
        let result_is_fd = self.io.is_some_and(|io| io.result_is_fd());
        let finish = self.io.is_some_and(|io| io.finishes_when_dropped());
        let handed_over = runtime::try_with_worker(|w| {
            if w.shared.uid != self.worker_uid {
                return false;
            }
            // A budget's I/O slot travels with the resources, so that it is
            // given back when the kernel completes the operation, not now.
            let charge = if charged_key & CHARGED != 0 {
                budget::release_io(w, key)
            } else {
                None
            };
            let charged = charge.is_some();
            let data = data
                .take()
                .map(|(d, hold)| Box::new(Kept::new((d, hold, charge))) as Box<dyn Any>);
            match w.driver.try_borrow_mut() {
                Ok(mut driver) => {
                    driver.cancel_op(key as usize, data, result_is_fd, finish);
                    if charged {
                        // Resources the kernel is done with already: drop
                        // them now, outside the driver, so that the slot
                        // goes back (and wakes a task waiting for one)
                        // before the worker next sleeps.
                        let graveyard = driver.take_graveyard();
                        drop(driver);
                        graveyard
                            .into_iter()
                            .for_each(crate::executor::drop_quietly);
                    } else if driver.has_graveyard() {
                        w.empty_graveyard_before_sleep();
                    }
                }
                // Dropped by code the driver runs (a waker's `wake` or
                // `drop`): cancelled at the next turn, still on this worker
                // (which drops what that frees before it sleeps).
                Err(_) => w.defer_cancel(key as usize, data, result_is_fd, finish),
            }
            true
        })
        .unwrap_or(false);
        if !handed_over {
            // The driver is unreachable, so we cannot know when the kernel is
            // done with this memory. Leaking it is the only safe option.
            mem::forget(data);
        }
    }
}

/// Closes the descriptor that `owner` closes when it is dropped, with `io`,
/// and returns the result. `owner` keeps it until the driver has the
/// operation: one that waits for an I/O slot of a budget may be given up, and
/// one that starts clones the waker, which may panic.
pub(crate) async fn close<T>(io: Io, owner: T) -> i32 {
    let mut owner = Some(owner);
    // SAFETY: a close has no pointers.
    let mut op = unsafe { Op::new(io, ()) };
    poll_fn(|cx| {
        let polled = Pin::new(&mut op).poll(cx);
        if polled.is_ready() || op.key.is_some() {
            mem::forget(owner.take());
        }
        polled.map(|(res, _, ())| res)
    })
    .await
}

/// How [`start_charged`] went.
enum Charged {
    /// Waiting for one of the budget's I/O slots.
    Waiting,
    /// In flight, holding a slot: the key, with [`CHARGED`] set.
    Submitted(u32),
    /// Done at once; the slot went back.
    Done(i32, u32),
}

/// Runs `start`, which starts an operation, holding one of the I/O slots of
/// `budget`, the budget of the task being polled.
#[cold]
#[inline(never)]
fn start_charged(
    w: &runtime::Worker,
    driver: &mut Driver,
    waker: &std::task::Waker,
    budget: *const budget::Inner,
    start: impl FnOnce(&mut Driver) -> Start,
) -> Charged {
    if !budget::take_io(budget, waker) {
        return Charged::Waiting;
    }
    // Given back unless the operation takes it over: also when the start
    // unwinds, as it does when it wakes a waker of the application's (the
    // task's share of this turn is used up) and that panics.
    struct Slot(*const budget::Inner);
    impl Drop for Slot {
        fn drop(&mut self) {
            budget::give_io(self.0);
        }
    }
    let slot = Slot(budget);
    match start(driver) {
        Start::Done(res, flags) => Charged::Done(res, flags),
        Start::Submitted(key) => {
            let key = op_key(key);
            mem::forget(slot);
            budget::hold_io(w, key, budget);
            Charged::Submitted(key | CHARGED)
        }
    }
}

/// A driver key as `Op` keeps it: below [`CHARGED`].
#[inline(always)]
fn op_key(key: usize) -> u32 {
    if key >= CHARGED as usize {
        too_many_ops();
    }
    key as u32
}

#[cold]
#[inline(never)]
fn too_many_ops() -> ! {
    panic!("giong: 2^31 operations in flight")
}

#[cold]
#[inline(never)]
fn wrong_worker() -> ! {
    panic!(
        "{}",
        crate::error::Error::new(
            crate::error::Code::WrongWorker,
            "a future that started an I/O operation on one giong worker was polled on another \
             worker or runtime",
            "await a giong future on the worker that first polled it. Send data, not futures, \
             between workers and threads: Handle::spawn_on builds the future on the worker that \
             runs it.",
        )
    )
}
