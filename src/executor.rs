//! The single-threaded task executor that runs on every worker.
//!
//! Tasks are `!Send`: they are created, polled and dropped on one worker thread,
//! so they can freely use `Rc`/`RefCell`. Wakers, however, must be `Send + Sync`
//! by contract, so a waker never owns its task. It points to the head of the
//! task's block (see [`crate::taskbox`]), which keeps the task's slot index,
//! its run-queue flag and a pointer to the worker's shared state, and holds a
//! count that keeps the block's memory (not the task) alive: waking from the
//! owning thread pushes onto the local run queue; waking from any other
//! thread goes through the worker's injector and its eventfd.
//!
//! The run queue holds pointers to the tasks' blocks ([`Entry`]), each with
//! a count of its own in the block's head: a wake-up and the poll after it
//! read and write the block and nothing else. The worker's table of tasks
//! ([`TaskSlot`]) owns each task, and is touched when a task is spawned,
//! when it ends, and by what looks for a task by its number: an abort, a
//! wake-up from another thread (the injector carries the slot's index, not
//! a pointer), a replay.

use std::any::Any;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::fmt;
use std::future::{poll_fn, Future};
use std::mem::ManuallyDrop;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Wake, Waker};
use std::time::Instant;

use crate::companion::{kept_waker, wakes_same, Untaken};
use crate::notify::RunFlag;
use crate::observe::Location;
use crate::runtime::{self, lock, Inject, Worker, WorkerShared};
use crate::taskbox::{Block, Head, Runnable, TaskBox};

/// A task in the worker's table: the executor's reference to it, and what
/// only the paths that look a task up by its slot need. A poll does not
/// come here: the run queue points to the task's block, whose head has
/// what a poll reads.
pub(crate) struct TaskSlot {
    /// The task's block, whose head its wakers and its run-queue entries
    /// point to: lent to each poll as a waker without a reference count of
    /// its own (see [`Worker::run_batch`]), so a spawn and a finished task
    /// touch no atomic counter unless the future keeps a waker.
    task: TaskRef,
    /// Unique per spawned task; guards [`JoinHandle::abort`] against slot reuse.
    uid: u64,
    /// With [`Builder::short_polls_first`](crate::Builder::short_polls_first):
    /// the task's recent poll time, in the driver's ticks, halved at each
    /// poll (see `Worker::run_short_first`).
    service: u32,
}

impl TaskSlot {
    /// Where the task was spawned (see [`crate::observe`]).
    fn location(&self) -> Location {
        self.task.0.head().location
    }
}

/// An entry of a run queue: the head of a task's block, or [`MAIN`] for the
/// worker's main future.
///
/// An entry holds a count of its block ([`Head::add_entry`]), given back by
/// whoever takes the entry out of its queue: the poll it leads to, or
/// [`drop_entry`] for an entry that is dropped unpolled. So the block an
/// entry points to is allocated for as long as the entry exists, whatever
/// became of the task: an entry whose task the executor has let go of
/// ([`Head::is_gone`]) is stale, and skipped.
pub(crate) type Entry = *const Head;

/// The [`Entry`] of the worker's main future, which lives on the stack of
/// `Worker::run` rather than in a block.
pub(crate) const MAIN: Entry = std::ptr::null();

/// Lets go of an entry taken out of a run queue without a poll.
///
/// # Safety
///
/// `entry` came out of one of this thread's run queues, and is not used
/// after.
#[inline(always)]
pub(crate) unsafe fn drop_entry(entry: Entry) {
    if let Some(head) = NonNull::new(entry.cast_mut()) {
        // SAFETY: the entry's own count, given back once.
        unsafe { Head::drop_entry(head) };
    }
}

/// The executor's reference to a task. The task's memory is shared with its
/// [`JoinHandle`] (one block per spawn, from the worker's cache: see
/// [`crate::taskbox`]), but its future belongs to the executor: dropping
/// this drops the future, even while the handle lives on.
struct TaskRef(TaskBox<dyn Runnable>);

impl TaskRef {
    /// A run-queue entry for the task, with its count.
    #[inline(always)]
    fn entry(&self) -> Entry {
        self.0.head().add_entry();
        self.0.head_ptr().as_ptr().cast_const()
    }
}

impl Drop for TaskRef {
    fn drop(&mut self) {
        let head = self.0.head();
        // The task will not be polled again: an entry of a run queue that
        // still points to it is stale from here on.
        head.set_done();
        self.0.cancel();
        if head.has_wakers() {
            // Wakers still held by a timer, a channel or another thread
            // find it queued and do nothing, rather than put a finished
            // task in the run queue (or, from another thread, wake
            // whatever task takes its slot next).
            let _ = head.queued.try_enqueue();
        }
    }
}

/// The waker of a spawned task: a pointer to its block's [`Head`], which
/// counts the wakers (see [`crate::taskbox`]).
pub(crate) static TASK_WAKER: RawWakerVTable =
    RawWakerVTable::new(waker_clone, waker_wake, waker_wake_by_ref, waker_drop);

/// # Safety (all four)
///
/// `p` is the head of a task's block, kept alive by this waker's count, or,
/// for the waker lent to a poll, by the executor's reference.
unsafe fn waker_clone(p: *const ()) -> RawWaker {
    // SAFETY: see above; the first clone of a task's waker is a clone of the
    // waker lent to a poll, made during that poll (no other waker exists).
    unsafe { (*p.cast::<Head>()).clone_waker() };
    RawWaker::new(p, &TASK_WAKER)
}

unsafe fn waker_wake(p: *const ()) {
    // SAFETY: see `waker_clone`; `wake` consumes the waker's count.
    unsafe {
        waker_wake_by_ref(p);
        waker_drop(p);
    }
}

unsafe fn waker_wake_by_ref(p: *const ()) {
    // SAFETY: see `waker_clone`.
    let head = unsafe { &*p.cast::<Head>() };
    // SAFETY: alive while the task is polled (the borrowed waker is used
    // only then), and held by the block once any waker was cloned
    // (`Head::clone_waker`). A waker of a task that cannot be polled any
    // more finds it queued (`TaskRef`'s drop) on either path below.
    let shared = unsafe { &*head.shared };
    if runtime::current_uid() == shared.uid {
        // Same thread: straight onto the local run queue, and the flag set
        // without a read-modify-write (`RunFlag::try_enqueue_here`). The
        // entry is the waker's own pointer, which has the provenance of the
        // whole block, and takes a count of the block with it.
        if head.queued.try_enqueue_here() {
            runtime::try_with_worker(|w| {
                head.add_entry();
                w.queue.borrow_mut().push_back(p.cast::<Head>());
            });
        }
    } else if head.queued.try_enqueue() {
        shared.inject(Inject::Wake(head.id()));
    }
}

unsafe fn waker_drop(p: *const ()) {
    // SAFETY: see `waker_clone`; the waker's count is given back once.
    unsafe { Head::drop_waker(NonNull::new_unchecked(p.cast::<Head>().cast_mut())) };
}

/// Called right before a spawned task is polled: [`RunFlag::begin_poll`],
/// without a read-modify-write when it can.
///
/// When no waker of the task exists (the waker lent to each poll has no
/// count of its own), no other thread can wake it while it is polled: the
/// flag is cleared with a plain store ([`RunFlag::begin_poll_unshared`]).
/// That is every first poll of a spawned task and every poll after a
/// wake-up through the borrowed waker (`yield_now`), and saves an atomic
/// swap on each (`bench/core.sh`: spawn -8%, yield -21%).
#[inline(always)]
fn start_poll(head: &Head) {
    if !head.has_wakers() {
        // Pairs with the release decrement of the last waker dropped: a
        // wake-up made through it happens before the store.
        std::sync::atomic::fence(Ordering::Acquire);
        head.queued.begin_poll_unshared();
    } else {
        head.queued.begin_poll();
    }
}

/// The waker state of the worker's main future, which lives on the stack
/// of `Worker::run` rather than in a task's block.
pub(crate) struct TaskWaker {
    shared: Arc<WorkerShared>,
    /// [`MAIN_TASK`].
    id: AtomicUsize,
    /// Set while the task sits in a run queue, so each wake enqueues it once.
    queued: RunFlag,
}

/// The number of the worker's main future, which lives on the stack of
/// `Worker::run` rather than in the task table: what the injector and a
/// recording call it (in a run queue it is [`MAIN`]).
pub(crate) const MAIN_TASK: usize = usize::MAX;

/// How far ahead in the run queue (counted from the task after the one
/// being polled) [`Worker::prefetch_ahead`] starts loading a task's block.
/// Tuned on 16k to 1M tasks (bench/results/prefetch, and
/// bench/results/run-queue for the queue of block pointers): nearer leaves
/// part of each miss exposed, as a short poll takes less time than a miss.
const PREFETCH_TASK_AHEAD: usize = 3;

/// A batch of tasks prefetches ([`Worker::prefetch_ahead`]) when it has at
/// least this many tasks to poll, and the worker at least
/// [`runtime::MANY_TASKS_SLOTS`] live tasks: below that, the tasks are likely
/// in the cache already, and a short batch has little to look ahead at.
const PREFETCH_MIN_BATCH: usize = 4;

/// `run_batch`'s `SHORT`: the first pass of a turn with
/// [`Builder::short_polls_first`](crate::Builder::short_polls_first), which
/// leaves tasks with long recent polls to the second, [`HEAVY_PASS`].
const SHORT_PASS: u8 = 1;
/// `run_batch`'s `SHORT`: the second pass, over those tasks.
const HEAVY_PASS: u8 = 2;

/// With [`Builder::lifo_slot`](crate::Builder::lifo_slot): how many polls
/// in a row may come from the slot after a task taken from the front of the
/// run queue (Tokio's `MAX_LIFO_POLLS_PER_TICK`). Two tasks that keep waking
/// each other are then polled at most four times per entry they take from
/// the queue, and the rest of the queue, the timers and I/O still come round.
const LIFO_POLLS: u32 = 3;

impl TaskWaker {
    /// The waker state of the main future (enqueued by the caller).
    pub(crate) fn main(shared: Arc<WorkerShared>) -> Arc<Self> {
        Arc::new(Self {
            shared,
            id: AtomicUsize::new(MAIN_TASK),
            queued: RunFlag::new(true),
        })
    }

    /// A waker for the polls of the main future that borrows the worker's
    /// reference, as [`Worker::run_batch`] lends one to each task: no count
    /// of its own, so that [`start_poll`](Self::start_poll) finds the
    /// worker's reference alone whenever the future keeps no waker, and
    /// clears the flag without a read-modify-write.
    pub(crate) fn lend(self: &Arc<Self>) -> ManuallyDrop<Waker> {
        // SAFETY: made from the `Arc`'s own pointer without a count of its
        // own, and never dropped (`ManuallyDrop`), so the count stays
        // balanced; its clones count as usual. The caller keeps `self`
        // alive for as long as it uses the waker.
        ManuallyDrop::new(Waker::from(unsafe { Arc::from_raw(Arc::as_ptr(self)) }))
    }

    /// Called right before the main future is polled: clears the run-queue
    /// flag ([`RunFlag::begin_poll`]) without a read-modify-write when it
    /// can, as [`start_poll`] does for a spawned task.
    ///
    /// When the worker's reference is the only one, no waker of the main
    /// future exists anywhere else (the waker lent to its polls has no count
    /// of its own, and these states are never downgraded to `Weak`), so no
    /// other thread can wake it while it is polled: the flag is cleared with
    /// a plain store ([`RunFlag::begin_poll_unshared`]).
    pub(crate) fn start_poll(self: &Arc<Self>) {
        if Arc::strong_count(self) == 1 {
            // Pairs with the release decrement of the last other reference
            // dropped: a wake-up made through it happens before the store.
            std::sync::atomic::fence(Ordering::Acquire);
            self.queued.begin_poll_unshared();
        } else {
            self.queued.begin_poll();
        }
    }
}

impl TaskWaker {
    fn id(&self) -> usize {
        // Set before the state was shared with anyone (see `id`).
        self.id.load(Ordering::Relaxed)
    }
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if runtime::current_uid() == self.shared.uid {
            // Same thread: straight onto the local run queue, and the flag
            // set without a read-modify-write.
            if self.queued.try_enqueue_here() {
                runtime::try_with_worker(|w| w.queue.borrow_mut().push_back(MAIN));
            }
        } else if self.queued.try_enqueue() {
            self.shared.inject(Inject::Wake(self.id()));
        }
    }
}

/// Why a task did not produce a value.
///
/// More reasons may be added, so a `match` needs a `_` arm; the
/// [`is_cancelled`](Self::is_cancelled) and [`is_panic`](Self::is_panic)
/// checks keep working.
#[non_exhaustive]
pub enum JoinError {
    /// The task was aborted, or the runtime shut down before it finished.
    Cancelled,
    /// The task panicked; the payload is the panic value.
    Panic(Box<dyn Any + Send + 'static>),
    /// The task was started in a [`TaskGroup`](crate::task::TaskGroup)
    /// under a [deadline](crate::task#deadlines), which passed before it
    /// finished. [`is_cancelled`](Self::is_cancelled) is `true` for it too.
    DeadlineExceeded,
}

impl JoinError {
    /// `true` if the task panicked.
    pub fn is_panic(&self) -> bool {
        matches!(self, JoinError::Panic(_))
    }

    /// `true` if the task was cancelled, by an abort, a shutdown or its
    /// deadline.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, JoinError::Cancelled | JoinError::DeadlineExceeded)
    }

    /// `true` if the task's deadline passed (see
    /// [`JoinError::DeadlineExceeded`]).
    pub fn is_deadline_exceeded(&self) -> bool {
        matches!(self, JoinError::DeadlineExceeded)
    }

    /// Returns the panic payload, or `self` if the task did not panic.
    pub fn try_into_panic(self) -> Result<Box<dyn Any + Send + 'static>, JoinError> {
        match self {
            JoinError::Panic(payload) => Ok(payload),
            other => Err(other),
        }
    }
}

impl fmt::Debug for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JoinError::Cancelled => f.write_str("JoinError::Cancelled"),
            JoinError::Panic(_) => f.write_str("JoinError::Panic(..)"),
            JoinError::DeadlineExceeded => f.write_str("JoinError::DeadlineExceeded"),
        }
    }
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JoinError::Cancelled => f.write_str("task was cancelled"),
            JoinError::Panic(_) => f.write_str("task panicked"),
            JoinError::DeadlineExceeded => f.write_str("task's deadline passed"),
        }
    }
}

impl std::error::Error for JoinError {}

/// A task's result as its [`JoinHandle`] will see it, with whether the
/// task has finished and whether the result was taken folded into the same
/// tag: for a task without output, one word and its tag (16 bytes) where an
/// `Option<Result<(), JoinError>>` and a flag took 32. Every idle connection
/// of a server is such a task.
///
/// The tags are ordered so that each test is one comparison: finished
/// (not 0), nothing to take (below 2), something to drop (from 3).
#[repr(u8)]
enum Outcome<T> {
    /// The task has not finished.
    Running = 0,
    /// The handle took the result.
    Taken = 1,
    /// The usual error (an abort, a shutdown), kept without an allocation.
    Cancelled = 2,
    Value(T) = 3,
    /// Any other error, boxed: a panic's payload is a wide pointer, and
    /// `JoinError` may grow variants.
    Failed(Box<JoinError>) = 4,
}

struct JoinState<T> {
    /// Written once by [`complete`](Self::complete), moved out once by
    /// [`take`](Self::take): plain cells, not `RefCell`s, as the task and its
    /// handle live on one thread and neither method calls out while it
    /// holds a reference into them. `ManuallyDrop` so that the usual drop,
    /// of a result already taken and no waker, is two tests inlined into
    /// the task's drop (see `Drop`).
    outcome: ManuallyDrop<UnsafeCell<Outcome<T>>>,
    waker: ManuallyDrop<Cell<Option<Waker>>>,
}

impl<T> JoinState<T> {
    fn new() -> Self {
        Self {
            outcome: ManuallyDrop::new(UnsafeCell::new(Outcome::Running)),
            waker: ManuallyDrop::new(Cell::new(None)),
        }
    }

    #[inline(always)]
    fn complete(&self, result: Result<T, JoinError>) {
        if self.is_finished() {
            return;
        }
        let outcome = match result {
            Ok(value) => Outcome::Value(value),
            Err(error) => Self::failed(error),
        };
        // SAFETY: the task was running, so the cell holds `Running`, which
        // owns nothing (the write drops nothing), and no reference into the
        // cell is alive (`take` and `is_finished` keep none).
        unsafe { std::ptr::write(self.outcome.get(), outcome) };
        if let Some(waker) = self.waker.take() {
            wake(waker);
        }
    }

    /// The outcome for an error: out of line, so that `complete` stays
    /// small enough to be inlined into the task's poll.
    #[cold]
    #[inline(never)]
    fn failed(error: JoinError) -> Outcome<T> {
        match error {
            JoinError::Cancelled => Outcome::Cancelled,
            error => Outcome::Failed(Box::new(error)),
        }
    }

    #[inline(always)]
    fn is_finished(&self) -> bool {
        // SAFETY: as in `complete`: one thread, no reference kept.
        !matches!(unsafe { &*self.outcome.get() }, Outcome::Running)
    }

    /// Marks a task that had not finished as cancelled (the executor let
    /// go of it): `complete` with the usual error, without its call.
    #[inline(always)]
    fn cancel(&self) {
        if self.is_finished() {
            return;
        }
        // SAFETY: as in `complete`.
        unsafe { std::ptr::write(self.outcome.get(), Outcome::Cancelled) };
        if let Some(waker) = self.waker.take() {
            wake(waker);
        }
    }

    #[inline(always)]
    fn take(&self) -> Option<Result<T, JoinError>> {
        // SAFETY: as in `complete`: one thread, no reference kept.
        let outcome = unsafe { &mut *self.outcome.get() };
        match outcome {
            Outcome::Value(_) => match std::mem::replace(outcome, Outcome::Taken) {
                Outcome::Value(value) => Some(Ok(value)),
                // SAFETY: matched just above.
                _ => unsafe { std::hint::unreachable_unchecked() },
            },
            Outcome::Running | Outcome::Taken => None,
            _ => Some(Err(Self::take_error(outcome))),
        }
    }

    /// [`take`](Self::take) of an error, out of line.
    #[cold]
    #[inline(never)]
    fn take_error(outcome: &mut Outcome<T>) -> JoinError {
        match std::mem::replace(outcome, Outcome::Taken) {
            Outcome::Cancelled => JoinError::Cancelled,
            Outcome::Failed(error) => *error,
            _ => unreachable!("take_error without an error"),
        }
    }
}

impl<T> Drop for JoinState<T> {
    #[inline(always)]
    fn drop(&mut self) {
        // A handle that awaited its task took the result, and a finished
        // task's handle holds no waker: nothing to drop, and no call.
        let owns = matches!(
            self.outcome.get_mut(),
            Outcome::Value(_) | Outcome::Failed(_)
        );
        if owns || self.waker.get_mut().is_some() {
            self.drop_slowly();
        }
    }
}

impl<T> JoinState<T> {
    #[cold]
    #[inline(never)]
    fn drop_slowly(&mut self) {
        // SAFETY: called once, from `drop`; the fields are not used after.
        unsafe {
            ManuallyDrop::drop(&mut self.outcome);
            ManuallyDrop::drop(&mut self.waker);
        }
    }
}

/// A handle to a spawned task. Awaiting it yields the task's output.
///
/// Dropping the handle detaches the task: it keeps running in the background.
pub struct JoinHandle<T> {
    task: TaskBox<dyn Joinable<T>>,
    /// The task's slot in its worker's table.
    slot: u32,
    /// Where in the task's block its result slot is, from the block's
    /// start: after the future (`LocalTask::JOIN_AT`). Kept here rather
    /// than in the block: a poll of the handle then reads the result slot
    /// alone, not the block's head as well.
    join_at: u32,
    uid: u64,
    worker_uid: usize,
    /// The capability grants the task runs under: see `Drop`.
    #[cfg(feature = "unstable-grants")]
    grants: Option<std::sync::Arc<crate::grant::Node>>,
}

// A result nobody took is the task's own to drop: under its grants,
// wherever the handle is. (Without a handle, or before the task is done,
// `Granted` drops it.)
#[cfg(feature = "unstable-grants")]
impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        if self.grants.is_some() {
            if let Some(result) = self.state().take() {
                crate::grant::drop_under(self.grants.as_ref(), || drop(result));
            }
        }
    }
}

impl<T> JoinHandle<T> {
    /// The task's slot in its worker's table.
    #[inline(always)]
    fn slot(&self) -> usize {
        self.slot as usize
    }

    #[inline(always)]
    fn state(&self) -> &JoinState<T> {
        let at = self.join_at as usize;
        // SAFETY: every `Joinable<T>` is a `LocalTask<F>` with
        // `F::Output = T` (the trait is private and has that one impl), in a
        // block whose `JoinState<T>` is at `join_at`, which `spawn_wrapped`
        // took from that `LocalTask<F>` (`LocalTask::JOIN_AT`). Read this
        // way rather than through the trait object's vtable, which cost an
        // indirect call on every poll of the handle.
        unsafe { &*self.task.as_ptr().add(at).cast::<JoinState<T>>() }
    }

    /// Cancels the task: its future is dropped at the next opportunity and the
    /// handle resolves to [`JoinError::Cancelled`]. No-op if already finished.
    pub fn abort(&self) {
        if self.state().is_finished() {
            return;
        }
        let task = runtime::try_with_worker(|w| {
            if w.shared.uid != self.worker_uid {
                return None;
            }
            let mut tasks = w.tasks.borrow_mut();
            let slot = self.slot();
            match tasks.get(slot) {
                // The task is aborting itself (or is aborted from inside
                // its own poll); the executor drops it as soon as the
                // current poll returns.
                Some(task) if task.uid == self.uid && task.task.0.head().abort_in_poll() => None,
                Some(task) if task.uid == self.uid => tasks.remove(slot).map(|task| task.task),
                _ => None,
            }
        })
        .flatten();
        if task.is_some() {
            // Dropped outside of the task table borrow: destructors may spawn.
            drop_quietly(task);
            // A task that is done, as one that ended by itself.
            runtime::try_with_worker(|w| w.note_done());
        }
    }

    /// `true` once the task has completed, panicked or been cancelled.
    pub fn is_finished(&self) -> bool {
        self.state().is_finished()
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let state = self.state();
        if state.is_finished() {
            let result = state.take();
            let result = result.expect("JoinHandle polled after completion");
            #[cfg(feature = "unstable-grants")]
            let result = crate::grant::handed_out(result, self.grants.as_ref());
            return Poll::Ready(result);
        }
        let old = state.waker.take();
        let new = match old {
            Some(w) if wakes_same(&w, cx.waker()) => w,
            _ => kept_waker(cx.waker()),
        };
        state.waker.set(Some(new));
        Poll::Pending
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle")
            .field("finished", &self.is_finished())
            .finish()
    }
}

// -------------------------------------------------------------- remote tasks

/// What a [`RemoteJoinHandle`] shares with its task on another worker.
struct RemoteState<T> {
    /// Set by [`RemoteJoinHandle::abort`] (under `inner`'s lock); the task
    /// reads it before every poll.
    aborted: AtomicBool,
    inner: Mutex<RemoteInner<T>>,
}

struct RemoteInner<T> {
    /// Until the handle takes it. Of the task: when nobody does, it is
    /// dropped as that would have dropped it.
    result: Option<Untaken<Result<T, JoinError>>>,
    finished: bool,
    /// Wakes whoever awaits the handle.
    join_waker: Option<Waker>,
    /// Wakes the task, so that it sees an abort.
    task_waker: Option<Waker>,
}

impl<T> RemoteState<T> {
    fn complete(&self, result: Result<T, JoinError>) {
        let waker = {
            let _own;
            let mut inner = lock(&self.inner);
            if inner.finished {
                return;
            }
            inner.finished = true;
            inner.result = Some(Untaken::new(result));
            _own = inner.task_waker.take();
            inner.join_waker.take()
        };
        if let Some(waker) = waker {
            wake(waker);
        }
    }

    /// Records the task's waker. Returns `true` if the task is aborted: the
    /// check runs under the same lock as [`RemoteJoinHandle::abort`], so an
    /// abort either sees this waker or is seen here.
    fn register(&self, waker: &Waker) -> bool {
        let _old;
        let mut inner = lock(&self.inner);
        _old = store_waker(&mut inner.task_waker, waker);
        self.aborted.load(Ordering::Acquire)
    }
}

/// Completes the remote state as cancelled if it is dropped unfinished: the
/// worker refused the job or stopped before running it, or the task was
/// dropped (aborted, or the worker shut down).
struct RemoteGuard<T>(Arc<RemoteState<T>>);

impl<T> Drop for RemoteGuard<T> {
    fn drop(&mut self) {
        self.0.complete(Err(JoinError::Cancelled));
    }
}

/// A handle to a task started on another worker with
/// [`Handle::spawn_on`](crate::Handle::spawn_on). Awaiting it yields the
/// task's output.
///
/// Unlike [`JoinHandle`], it is `Send` and `Sync` (when the output is): await
/// it on any worker, or on a thread outside the runtime. The task itself never
/// leaves the worker it was started on.
///
/// Dropping the handle detaches the task: it keeps running in the background.
pub struct RemoteJoinHandle<T> {
    state: Arc<RemoteState<T>>,
}

impl<T: Send + 'static> RemoteJoinHandle<T> {
    /// The handle, and the job that the target worker runs to start the task.
    pub(crate) fn new<F, Fut>(f: F, location: Location) -> (Self, Box<dyn FnOnce() + Send>)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + 'static,
    {
        let state = Arc::new(RemoteState {
            aborted: AtomicBool::new(false),
            inner: Mutex::new(RemoteInner {
                result: None,
                finished: false,
                join_waker: None,
                task_waker: None,
            }),
        });
        let guard = RemoteGuard(state.clone());
        // The task runs under the capability grant of the work that started
        // it, on whichever worker it lands; so does the closure's
        // destructor, if it never runs.
        #[cfg(feature = "unstable-grants")]
        let f = crate::grant::Untaken::new(f);
        let job = Box::new(move || {
            let guard = guard;
            if guard.0.aborted.load(Ordering::Acquire) {
                return;
            }
            #[cfg(feature = "unstable-grants")]
            let (f, grant) = f.take();
            // Under that grant alone: the worker's thread may be under one of
            // its own, when granted work runs the runtime.
            #[cfg(feature = "unstable-grants")]
            let _grant = crate::grant::enter_only(grant.as_ref());
            if crate::observe::waits::on() {
                crate::observe::waits::no_task();
            }
            match panic::catch_unwind(AssertUnwindSafe(f)) {
                Ok(fut) => drop(runtime::with_worker(|w| {
                    w.spawn_local(RemoteTask::new(fut, guard), location)
                })),
                Err(payload) => guard.0.complete(Err(JoinError::Panic(payload))),
            }
        });
        (Self { state }, job)
    }
}

impl<T> RemoteJoinHandle<T> {
    /// Cancels the task: its future is dropped on its own worker at the next
    /// opportunity, and the handle resolves to [`JoinError::Cancelled`]. Works
    /// from any thread. No-op if the task has already finished.
    pub fn abort(&self) {
        let waker = {
            let mut inner = lock(&self.state.inner);
            if inner.finished {
                return;
            }
            self.state.aborted.store(true, Ordering::Release);
            inner.task_waker.take()
        };
        if let Some(waker) = waker {
            wake(waker);
        }
    }

    /// `true` once the task has completed, panicked or been cancelled.
    pub fn is_finished(&self) -> bool {
        lock(&self.state.inner).finished
    }
}

impl<T> Future for RemoteJoinHandle<T> {
    type Output = Result<T, JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let _old;
        let mut inner = lock(&self.state.inner);
        if let Some(result) = inner.result.take() {
            drop(inner);
            return Poll::Ready(result.into_result());
        }
        assert!(!inner.finished, "RemoteJoinHandle polled after completion");
        _old = store_waker(&mut inner.join_waker, cx.waker());
        Poll::Pending
    }
}

impl<T> fmt::Debug for RemoteJoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteJoinHandle")
            .field("finished", &self.is_finished())
            .finish()
    }
}

/// A spawned task: the user's future and the slot its result goes to, in
/// one block shared by the executor ([`TaskRef`]) and the
/// [`JoinHandle`].
///
/// The future is held directly, not wrapped in an `async` block: the block
/// would keep the future it captured and the copy it pins for the `.await`
/// side by side, and every task would take twice the memory its future
/// needs. A server holds one task per connection, so that was most of what
/// an idle connection cost.
#[repr(C)]
struct LocalTask<F: Future> {
    /// Pinned in the `TaskBox`: never moved out, dropped in place (set to `None`)
    /// as soon as it finishes or the executor lets go of the task. First, so
    /// that a poll finds its start in the block's first cache line, beside
    /// the head.
    fut: RefCell<Option<F>>,
    /// Touched once the task finishes, and by its handle: after the future
    /// (see [`JoinHandle::state`]).
    join: JoinState<F::Output>,
}

impl<F: Future> LocalTask<F> {
    /// Where `join` is in the task's block, from its start
    /// ([`JoinHandle::join_at`]).
    const JOIN_AT: u32 = {
        let at = std::mem::offset_of!(Block<LocalTask<F>>, value)
            + std::mem::offset_of!(LocalTask<F>, join);
        assert!(
            at <= u32::MAX as usize,
            "a task's future is larger than 4 GiB"
        );
        at as u32
    };
}

impl<F: Future> Runnable for LocalTask<F> {
    // Into the block's own poll function (`taskbox::poll_block`), which
    // the executor calls through the block's head, or a jump from it: one
    // call per poll, as when the executor called this through the trait
    // object. (Not `inline(always)`: the future's poll then stays out of
    // line, behind `catch_unwind`'s call, +23 instructions per poll.)
    #[inline]
    fn run(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut slot = self.fut.borrow_mut();
        let Some(fut) = slot.as_mut() else {
            return Poll::Ready(());
        };
        // SAFETY: the future lives inside a `TaskBox` block that never
        // moves, and it is only ever dropped in place (`*slot = None`), never
        // moved out: it is pinned for its whole life.
        let fut = unsafe { Pin::new_unchecked(fut) };
        let result = match panic::catch_unwind(AssertUnwindSafe(|| fut.poll(cx))) {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(value)) => Ok(value),
            Err(payload) => Err(JoinError::Panic(payload)),
        };
        // The future's own drop runs before the handle learns the result,
        // as it did when the task was freed right after completing. A panic
        // in it is the task's panic.
        let dropped = panic::catch_unwind(AssertUnwindSafe(|| *slot = None));
        drop(slot);
        let result = match dropped {
            // The usual case, without moving the result through a call.
            Ok(()) => result,
            Err(payload) => panicked_in_drop(result, Err(payload)),
        };
        self.join.complete(result);
        Poll::Ready(())
    }

    fn cancel(&self) {
        // A finished task (every task the executor lets go of after its last
        // poll) has dropped its future and told its handle already.
        if self.join.is_finished() {
            return;
        }
        // Dropped in place, never moved out (see `run`): an `async` block
        // that holds a borrow of its own locals across an `.await` would
        // otherwise run its destructors against the copy it was moved from.
        // The handle reaches only `join`, so no destructor of the future can
        // come back to this cell while it is borrowed here. A panic in the
        // future's destructor is the task's panic, as in `run`, and the
        // handle still learns how the task ended: otherwise it would wait
        // for good.
        let dropped = panic::catch_unwind(AssertUnwindSafe(|| *self.fut.borrow_mut() = None));
        match dropped {
            Ok(()) => self.join.cancel(),
            Err(payload) => self.join.complete(Err(JoinError::Panic(payload))),
        }
    }
}

/// The [`JoinHandle`]'s view of a task: its result slot, whatever the
/// future. Implemented by [`LocalTask`] only, whose `JoinState` the handle
/// finds at the start of the value (see [`JoinHandle::state`]); the trait
/// object carries the task's size and destructor, for the handle that
/// drops the last reference.
trait Joinable<T> {}

impl<F: Future> Joinable<F::Output> for LocalTask<F> {}

/// The task behind a [`RemoteJoinHandle`], on its own worker. Written out by
/// hand for the same reason as [`LocalTask`].
struct RemoteTask<Fut: Future> {
    /// Pinned with the task. Dropped in place as soon as it finishes, on its
    /// worker, before the handle learns the result.
    fut: ManuallyDrop<Fut>,
    /// `None` once the result has been delivered and `fut` dropped.
    guard: Option<RemoteGuard<Fut::Output>>,
    /// The waker last registered with the shared state.
    registered: Option<Waker>,
}

impl<Fut: Future> RemoteTask<Fut> {
    fn new(fut: Fut, guard: RemoteGuard<Fut::Output>) -> Self {
        Self {
            fut: ManuallyDrop::new(fut),
            guard: Some(guard),
            registered: None,
        }
    }
}

impl<Fut: Future> Future for RemoteTask<Fut> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: as in `LocalTask`: `fut` is structurally pinned and only
        // dropped in place, the other fields are not pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let Some(guard) = &this.guard else {
            return Poll::Ready(());
        };
        let aborted = match &this.registered {
            Some(w) if wakes_same(w, cx.waker()) => guard.0.aborted.load(Ordering::Acquire),
            _ => {
                this.registered = Some(kept_waker(cx.waker()));
                guard.0.register(cx.waker())
            }
        };
        let result = if aborted {
            Err(JoinError::Cancelled)
        } else {
            // SAFETY: `fut` is structurally pinned and not yet dropped (the
            // guard is still here).
            let fut = unsafe { Pin::new_unchecked(&mut *this.fut) };
            match panic::catch_unwind(AssertUnwindSafe(|| fut.poll(cx))) {
                Ok(Poll::Pending) => return Poll::Pending,
                Ok(Poll::Ready(value)) => Ok(value),
                Err(payload) => Err(JoinError::Panic(payload)),
            }
        };
        let guard = this.guard.take().expect("checked above");
        let dropped = panic::catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: dropped in place exactly once: `guard` is `None` from
            // now on, which is what `Drop` checks.
            unsafe { ManuallyDrop::drop(&mut this.fut) }
        }));
        guard.0.complete(panicked_in_drop(result, dropped));
        Poll::Ready(())
    }
}

impl<Fut: Future> Drop for RemoteTask<Fut> {
    fn drop(&mut self) {
        if self.guard.is_some() {
            // SAFETY: not dropped yet (see `poll`); dropping in place keeps
            // the pinning promise.
            unsafe { ManuallyDrop::drop(&mut self.fut) };
        }
    }
}

/// The result of a task whose future was dropped after it finished, with
/// `dropped` what dropping it did: a panic there replaces the value, as a
/// panic while polling would have. (The handle used to report the task as
/// cancelled.)
fn panicked_in_drop<T>(
    result: Result<T, JoinError>,
    dropped: std::thread::Result<()>,
) -> Result<T, JoinError> {
    match (result, dropped) {
        (Ok(value), Err(payload)) => {
            drop_quietly(value);
            Err(JoinError::Panic(payload))
        }
        // The first panic is the one reported; a payload's own destructor
        // may panic too.
        (result, Err(payload)) => {
            drop_quietly(payload);
            result
        }
        (result, Ok(())) => result,
    }
}

/// Runs `f`, a short call into the application's code (a waker's, a
/// destructor's), and swallows a panic in it, so that one broken task cannot
/// take the whole worker thread down.
#[inline(always)]
pub(crate) fn quietly<T>(f: impl FnOnce() -> T) -> Option<T> {
    // Kani does not unwind: it has no model of `catch_unwind`, and a panic
    // fails the proof wherever it is.
    #[cfg(kani)]
    return Some(f());
    #[cfg(not(kani))]
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(payload) => {
            drop_payload(payload);
            None
        }
    }
}

/// Drops what a panic carried. It is the application's as well, so it may
/// panic when it is dropped. What that second panic carries is leaked, for
/// this has to end somewhere.
#[cold]
#[inline(never)]
pub(crate) fn drop_payload(payload: Box<dyn Any + Send>) {
    if let Err(last) = panic::catch_unwind(AssertUnwindSafe(move || drop(payload))) {
        std::mem::forget(last);
    }
}

/// Drops a value, whatever its destructor does.
pub(crate) fn drop_quietly<T>(value: T) {
    quietly(move || drop(value));
}

/// Wakes whoever `waker` stands for. All of giong's code that wakes a task
/// other than its own goes through here: the event loop when an operation, a
/// timer or an awaited task is done, a runtime when it stops, and whoever
/// sends, gives up a place or drops the end of a channel, maybe because it
/// panicked itself. (Only a send or a receive on `sync::local` does not: the
/// catch shows there.) giong's own wakers do not panic. One that an
/// application wrote may, and its panic ends here, once the panic hook has
/// reported it: what it was to wake misses that, and everything else goes on,
/// as after a panic in a task.
///
/// Elsewhere the catch costs nothing that shows while nothing panics (counted
/// with `scripts/instr.py`).
#[inline(always)]
pub(crate) fn wake(waker: Waker) {
    quietly(move || waker.wake());
}

/// [`wake`] without taking the waker.
#[inline(always)]
pub(crate) fn wake_by_ref(waker: &Waker) {
    quietly(|| waker.wake_by_ref());
}

/// Puts `waker` in `slot`, with the capability grants in force (see
/// [`kept_waker`]), cloned only when it changed, and returns the one it
/// replaces. Whoever calls this with a lock held or a borrow under way drops
/// that one after: it may be the last to own what it wakes, and with it the
/// other end of the very channel whose lock is held.
#[inline]
#[must_use]
pub(crate) fn store_waker(slot: &mut Option<Waker>, waker: &Waker) -> Option<Waker> {
    match slot {
        Some(old) if wakes_same(old, waker) => None,
        _ => slot.replace(kept_waker(waker)),
    }
}

/// The waker of a task that waits, as the drivers and the worker's own lists
/// keep it. It is the application's, and so is what its destructor does: a
/// panic there would come out of the event loop, or leave half done whatever
/// the driver was at (an operation that is never cancelled, whose buffer the
/// kernel then writes to when it is long freed). So a kept waker has no
/// destructor that panics, wherever it is dropped. And it is called and
/// dropped under the capability grants it was kept under (see [`kept_waker`]).
pub(crate) struct KeptWaker(ManuallyDrop<Waker>);

impl KeptWaker {
    /// Keeps a clone of `waker`, with the grants in force.
    #[inline(always)]
    pub(crate) fn new(waker: &Waker) -> Self {
        Self(ManuallyDrop::new(kept_waker(waker)))
    }

    /// Whether this is what [`new`](Self::new) would keep for `waker` now.
    #[inline(always)]
    pub(crate) fn wakes_same(&self, waker: &Waker) -> bool {
        wakes_same(&self.0, waker)
    }

    /// The waker itself, for whoever keeps it from now on.
    #[inline(always)]
    pub(crate) fn into_inner(self) -> Waker {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is not dropped, so the waker is taken once.
        unsafe { ManuallyDrop::take(&mut this.0) }
    }

    /// As [`wake`].
    #[inline(always)]
    pub(crate) fn wake(self) {
        wake(self.into_inner());
    }

    /// As [`wake_by_ref`], for a zero-copy send that is not over yet.
    #[cfg(target_os = "linux")]
    #[inline(always)]
    pub(crate) fn wake_by_ref(&self) {
        wake_by_ref(&self.0);
    }
}

impl Drop for KeptWaker {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: dropped once, and not used after.
        drop_quietly(unsafe { ManuallyDrop::take(&mut self.0) });
    }
}

/// A task of a budget: polled in it, and holding its charge until the
/// executor lets go of the task (see [`crate::budget`]).
struct Charged {
    task: TaskBox<dyn Runnable>,
    charge: crate::budget::TaskCharge,
}

impl Runnable for Charged {
    fn run(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.charge.run(|| self.task.run(cx))
    }

    fn cancel(&self) {
        self.task.cancel();
    }
}

/// `task` (of `size` bytes) as a task of the budget at `budget`, the
/// budget of the task that spawns it.
#[cold]
#[inline(never)]
fn inherit(
    budget: *const crate::budget::Inner,
    task: TaskBox<dyn Runnable>,
    size: usize,
) -> TaskBox<dyn Runnable> {
    let charge = crate::budget::TaskCharge::inherit(budget, size);
    charged(task, charge)
}

/// `task` wrapped so that its polls are charged to `charge`'s budget.
fn charged(
    task: TaskBox<dyn Runnable>,
    charge: crate::budget::TaskCharge,
) -> TaskBox<dyn Runnable> {
    let head = task.head();
    let (id, shared, location) = (head.id(), head.shared, head.location);
    // SAFETY: the cast only unsizes.
    unsafe {
        TaskBox::task(id, shared, location, || Charged { task, charge })
            .unsize(|p| p as *mut Block<dyn Runnable>)
    }
}

/// A task spawned under a capability grant: polled with the grant chain of
/// the task that spawned it in force (see [`crate::grant`]). Or one spawned
/// under none by a worker that is under a grant itself
/// ([`Worker::under_grant`]).
#[cfg(feature = "unstable-grants")]
struct Granted {
    /// Dropped by `Drop`, under the grants: with it goes the result, when
    /// there is no handle any more.
    task: ManuallyDrop<TaskBox<dyn Runnable>>,
    node: Option<std::sync::Arc<crate::grant::Node>>,
}

#[cfg(feature = "unstable-grants")]
impl Granted {
    /// `f`, which drops something of the task, under its grants.
    fn drop_under(&self, f: impl FnOnce()) {
        if self.node.is_some() {
            crate::grant::drop_under(self.node.as_ref(), f);
        } else {
            let _none = crate::grant::suspend();
            f();
        }
    }
}

#[cfg(feature = "unstable-grants")]
impl Drop for Granted {
    fn drop(&mut self) {
        // SAFETY: taken here only, and not used after.
        let task = unsafe { ManuallyDrop::take(&mut self.task) };
        self.drop_under(|| drop(task));
    }
}

#[cfg(feature = "unstable-grants")]
impl Runnable for Granted {
    fn run(&self, cx: &mut Context<'_>) -> Poll<()> {
        let _in = crate::grant::enter_only(self.node.as_ref());
        self.task.run(cx)
    }

    fn cancel(&self) {
        // The future's destructors are the task's code too.
        self.drop_under(|| self.task.cancel());
    }
}

/// `task` wrapped so that its polls run under the grant chain in force, or
/// under none if there is none.
#[cfg(feature = "unstable-grants")]
#[cold]
#[inline(never)]
fn granted(task: TaskBox<dyn Runnable>) -> TaskBox<dyn Runnable> {
    let node = crate::grant::current_node();
    // SAFETY: the cast only unsizes.
    unsafe {
        let head = task.head();
        let (id, shared, location) = (head.id(), head.shared, head.location);
        let task = ManuallyDrop::new(task);
        TaskBox::task(id, shared, location, || Granted { task, node })
            .unsize(|p| p as *mut Block<dyn Runnable>)
    }
}

/// The poll of `entry`, taken from a run queue: [`Worker::run_batch`]'s and
/// [`Worker::run_lifo`]'s, written once and expanded into each, so that
/// `run_batch`, which the event loop inlines, is the same code it was
/// before the slot had a batch of its own. `$skip` leaves the entry: an
/// entry whose task is gone (a stale wake-up) or that the short pass leaves
/// for the heavy one. `$ended` is set when the entry's task will not be
/// polled again (it finished, was aborted, or was gone already).
///
/// The entry's count of its block is held through the poll and given back
/// after it, so the block (and the waker lent to the poll, which points to
/// it) outlives the poll whatever the poll does to the task.
macro_rules! poll_entry {
    (
        $w:ident, $entry:ident, $counters:ident, $poll_main:ident, $measuring:ident,
        $heavy_from:ident, $marks:ident, $ended:ident, $($skip:tt)+
    ) => {
        if $entry.is_null() {
            let location = $w.main_location();
            $counters.polling(location);
            let start = if TIMED {
                $w.timing(MAIN_TASK, $measuring)
            } else {
                None
            };
            $poll_main();
            if let Some(start) = start {
                $w.timed(location, start, $measuring);
            }
            #[cfg(target_os = "linux")]
            if FLUSH {
                $w.submit_after_long_poll(&mut $marks);
            }
            $($skip)+;
        }
        // SAFETY: an entry of a run queue points to a block that its count
        // keeps allocated; the head is only shared (cells and atomics).
        let head = unsafe { &*$entry };
        if head.is_gone() {
            // A stale wake-up: the task ended (or was aborted) with this
            // entry in the queue.
            $ended = true;
            // SAFETY: the entry was taken out of its queue; not used again.
            unsafe { drop_entry($entry) };
            $($skip)+;
        }
        if SHORT == SHORT_PASS && $w.served(head.id()) >= $heavy_from {
            // Long recent polls: after the short ones (`run_short_first`).
            $w.heavy.borrow_mut().push_back($entry);
            $($skip)+;
        }
        #[cfg(target_os = "linux")]
        let polled_at = if SHORT != 0 {
            crate::driver::ticks()
        } else {
            0
        };

        start_poll(head);
        head.begin_poll();
        let location = head.location;
        $counters.polling(location);
        let start = if TIMED {
            $w.timing(head.id(), $measuring)
        } else {
            None
        };
        let finished = {
            // SAFETY: a waker that borrows the entry's count of the task's
            // block: no count of its own, and never dropped
            // (`ManuallyDrop`), so the count stays balanced. Its clones
            // count as usual. The entry's count is given back after the
            // poll.
            let waker = ManuallyDrop::new(unsafe {
                Waker::from_raw(RawWaker::new($entry.cast::<()>(), &TASK_WAKER))
            });
            let mut cx = Context::from_waker(&waker);
            // The task wrapper already catches panics from the user's future;
            // this guards the wrapper's own cleanup (destructors).
            // SAFETY: the entry's pointer came from `TaskBox::head_ptr`
            // (through `TaskRef::entry` or a waker), on this thread; the
            // task is not gone, so the worker's table holds a reference to
            // its block, which nothing takes away during a poll (an abort
            // of a task that is being polled only marks it).
            let poll = || unsafe { Head::poll(NonNull::new_unchecked($entry.cast_mut()), &mut cx) };
            match panic::catch_unwind(AssertUnwindSafe(poll)) {
                Ok(Poll::Pending) => false,
                Ok(Poll::Ready(())) => true,
                Err(payload) => {
                    drop_payload(payload);
                    true
                }
            }
        };
        if let Some(start) = start {
            $w.timed(location, start, $measuring);
        }
        #[cfg(target_os = "linux")]
        let took = if SHORT != 0 {
            crate::driver::ticks().wrapping_sub(polled_at)
        } else {
            0
        };
        #[cfg(not(target_os = "linux"))]
        let took = 0u32;

        if finished || head.aborted_in_poll() {
            $ended = true;
            $w.retire($entry);
        } else {
            head.end_poll();
            if SHORT != 0 {
                $w.serve(head.id(), took);
            }
        }
        #[cfg(target_os = "linux")]
        if FLUSH {
            $w.submit_after_long_poll(&mut $marks);
        }
    };
}

impl Worker {
    pub(crate) fn spawn_local<F>(&self, fut: F, location: Location) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
    {
        // Inside a budgeted task the new task is charged to the same
        // budget. Tested once the future is in its allocation, and handled
        // out of line without the future's type, so that a spawn outside
        // budgets pays one test and no copy.
        self.spawn_wrapped(fut, location, |task| {
            // A task started under a capability grant runs under it too: a
            // grant a plain spawn could leave would hold nothing. Wrapped
            // the same way as a budget's task, without the future's type.
            #[cfg(feature = "unstable-grants")]
            let task = if crate::grant::active() || self.under_grant.get() {
                granted(task)
            } else {
                task
            };
            let budget = self.budget.get();
            if budget.is_null() {
                task
            } else {
                inherit(budget, task, std::mem::size_of::<F>())
            }
        })
    }

    /// [`spawn_local`](Self::spawn_local), with the task's first poll at the
    /// end of the batch of tasks running now, before the turn's I/O goes to
    /// the kernel, instead of in the next batch. Outside a batch (or while
    /// recording), a plain spawn.
    pub(crate) fn spawn_at_turn_end<F>(&self, fut: F, location: Location) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
    {
        let handle = self.spawn_local(fut, location);
        if self.can_defer() {
            let mut queue = self.queue.borrow_mut();
            // SAFETY: an entry in the queue points to a block that its
            // count keeps allocated.
            let spawned = queue
                .back()
                .is_some_and(|&last| !last.is_null() && unsafe { (*last).id() } == handle.slot());
            if spawned {
                let entry = queue.pop_back().expect("looked at just above");
                self.defer(entry);
            }
        }
        handle
    }

    /// Whether a task may be left for the end of the running batch: a batch
    /// is running, and it is not that end already.
    pub(crate) fn can_defer(&self) -> bool {
        #[cfg(feature = "unstable-record")]
        if crate::record::on() {
            return false;
        }
        self.shared.counters.in_batch() && !self.late_running.get()
    }

    /// Leaves a runnable task, by its entry, for the end of the running
    /// batch.
    pub(crate) fn defer(&self, entry: Entry) {
        self.late.borrow_mut().push_back(entry);
        self.turn_end
            .set(self.turn_end.get() | runtime::LATE_WAITING);
    }

    /// The end of a batch (from the event loop, which saw `LATE_WAITING`):
    /// polls the tasks left for it, in the order they were left. Tasks they
    /// spawn or wake wait for the next batch.
    #[cold]
    pub(crate) fn run_late(&self, poll_main: &mut dyn FnMut()) {
        let n = self.late.borrow().len();
        self.late_running.set(true);
        // Without `SENDS_EARLY`, which these tasks do not use: a turn's end
        // does not need it.
        let measuring = self.rt.measuring() & !runtime::SENDS_EARLY;
        if measuring != 0 {
            self.run_batch::<true, true, false, false, 0>(poll_main, measuring, n);
        } else {
            self.run_batch::<false, true, false, false, 0>(poll_main, 0, n);
        }
        self.late_running.set(false);
        self.shared.counters.between_polls();
    }

    /// [`spawn_local`](Self::spawn_local) for a task of a budget. The
    /// future is polled by the same code as outside budgets (a wrapper
    /// around the future would compile each spawned future's poll twice, and
    /// keep it from being inlined where it was).
    pub(crate) fn spawn_charged<F>(
        &self,
        fut: F,
        location: Location,
        charge: crate::budget::TaskCharge,
    ) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
    {
        self.spawn_wrapped(fut, location, move |task| {
            // Under the grant of the code that spawns it, as in
            // `spawn_local`: a budget is not a way out of one.
            #[cfg(feature = "unstable-grants")]
            let task = if crate::grant::active() || self.under_grant.get() {
                granted(task)
            } else {
                task
            };
            charged(task, charge)
        })
    }

    #[inline(always)]
    fn spawn_wrapped<F, W>(&self, fut: F, location: Location, wrap: W) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        W: FnOnce(TaskBox<dyn Runnable>) -> TaskBox<dyn Runnable>,
    {
        // First, before anything else is called: the future then goes into
        // its block in one copy (built after the table's borrow and
        // `vacant_key`, it was copied twice, +270 instructions per spawn of
        // a 2 KiB future in the `h2-streams` case).
        let mut task = TaskBox::task(0, Arc::as_ptr(&self.shared), location, || LocalTask {
            fut: RefCell::new(Some(fut)),
            join: JoinState::new(),
        });

        let uid = self.next_task_uid.get();
        self.next_task_uid.set(uid + 1);

        let mut tasks = self.tasks.borrow_mut();
        // The slot is known before the task is stored, so that the task is
        // written into it once, and its wakers know it.
        let slot = tasks.vacant_key();
        // SAFETY: the task was just made: no other reference to its block.
        unsafe { task.set_id(slot) };
        // SAFETY: both casts only unsize.
        let handle_task = unsafe {
            task.clone()
                .unsize(|p| p as *mut Block<dyn Joinable<F::Output>>)
        };
        // SAFETY: as above.
        let task = unsafe { task.unsize(|p| p as *mut Block<dyn Runnable>) };
        let task = TaskRef(wrap(task));
        // The task starts out queued: its entry, with a count of the block
        // the executor polls (the wrapper's, for a task of a budget).
        let entry = task.entry();
        // Built where it is stored: a `TaskSlot` made first and then moved
        // into the table was copied through the stack, with loads wider than
        // the stores that wrote it (a stalled store forward on every spawn).
        tasks.fill_vacant(move || TaskSlot {
            task,
            uid,
            service: 0,
        });
        drop(tasks);
        self.queue.borrow_mut().push_back(entry);
        self.shared.counters.spawned();

        JoinHandle {
            task: handle_task,
            // Fits: `set_id` checked it.
            slot: slot as u32,
            join_at: LocalTask::<F>::JOIN_AT,
            uid,
            worker_uid: self.shared.uid,
            #[cfg(feature = "unstable-grants")]
            grants: crate::grant::current_node(),
        }
    }

    /// Lets go of the task that was just polled through `entry` (it
    /// finished, or was aborted during the poll), and of the entry.
    fn retire(&self, entry: Entry) {
        // SAFETY: the entry's count, still held, keeps the block.
        let id = unsafe { (*entry).id() };
        let slot = self.tasks.borrow_mut().remove(id);
        debug_assert!(slot
            .as_ref()
            .is_some_and(|slot| std::ptr::eq(slot.task.0.head(), entry)));
        // Dropped outside of the task table borrow: destructors may spawn.
        drop_quietly(slot.map(|slot| slot.task));
        // SAFETY: the entry was taken out of its queue and polled; it is
        // not used after this.
        unsafe { drop_entry(entry) };
        self.note_done();
    }

    /// Puts task `id` (its slot, or [`MAIN_TASK`]) at the back of the run
    /// queue: a wake-up that came through the injector, or a replay's next
    /// poll. Nothing for a slot that is empty (the task has ended).
    pub(crate) fn enqueue(&self, id: usize) {
        let entry = if id == MAIN_TASK {
            MAIN
        } else {
            match self.tasks.borrow().get(id) {
                Some(slot) => slot.task.entry(),
                None => return,
            }
        };
        self.queue.borrow_mut().push_back(entry);
    }

    /// Empties a run queue, giving back the counts its entries hold.
    pub(crate) fn clear_queue(queue: &RefCell<VecDeque<Entry>>) {
        // Taken out first: giving a block back does not come back here,
        // but nothing is held across it either way.
        let mut entries = std::mem::take(&mut *queue.borrow_mut());
        for entry in entries.drain(..) {
            // SAFETY: taken out of the queue above, not used again.
            unsafe { drop_entry(entry) };
        }
        // The queue keeps its buffer (unless something was queued meanwhile).
        let mut queue = queue.borrow_mut();
        if queue.is_empty() {
            *queue = entries;
        }
    }

    /// With [`Builder::short_polls_first`](crate::Builder::short_polls_first):
    /// the recent poll time of task `id` (see [`TaskSlot`]).
    #[inline(always)]
    fn served(&self, id: usize) -> u32 {
        self.tasks.borrow().get(id).map_or(0, |slot| slot.service)
    }

    /// With [`Builder::short_polls_first`](crate::Builder::short_polls_first):
    /// adds a poll that `took` that many ticks to the recent poll time of
    /// task `id`, halved first.
    #[inline(always)]
    fn serve(&self, id: usize, took: u32) {
        if let Some(slot) = self.tasks.borrow_mut().get_mut(id) {
            slot.service = slot.service / 2 + took / 2;
        }
    }

    /// Polls every task that was runnable when the call started. Tasks woken in
    /// the meantime wait for the next tick, so I/O is polled in between.
    // One copy in the event loop, as without the replay loop that also
    // calls it: an outlined call costs every batch.
    #[cfg_attr(feature = "unstable-record", inline(always))]
    pub(crate) fn run_tasks(&self, poll_main: &mut dyn FnMut()) {
        // Read once per batch, and two copies of the loop, so that profiling
        // and request tracing turned off cost no clock reads and no branches
        // per poll.
        let mode = self.shared.mode.load(Ordering::Relaxed);
        let budget = self.queue.borrow().len();
        if mode != 0 {
            self.run_long_or_measured(poll_main, mode, budget);
        } else {
            // Request tracing, if it was on, is turned off by the next
            // request (see `RequestTrace::start`).
            self.run_batch::<false, false, false, false, 0>(poll_main, 0, budget);
        }
        self.shared.counters.between_polls();
    }

    /// A turn while the runtime measures, records, or sends early
    /// ([`runtime::SENDS_EARLY`]), or on a worker with many tasks
    /// ([`runtime::MANY_TASKS`]): out of line, so that the usual turn pays one
    /// test for all of them.
    #[inline(never)]
    fn run_long_or_measured(&self, poll_main: &mut dyn FnMut(), mode: u8, budget: usize) {
        // The slot, or a wait guard, and nothing else: no other mode to look
        // at. The calls are tail calls, so that these tests are all a turn
        // pays here.
        if mode == runtime::LIFO_SLOT {
            self.run_lifo_turn(poll_main, budget);
        } else if mode == runtime::WATCHING {
            self.run_watched_turn(poll_main, budget);
        } else {
            self.run_modes(poll_main, mode, budget);
        }
    }

    /// [`run_lifo`](Self::run_lifo) for a turn with the slot and no other
    /// mode, in a function of its own: the turns of the other modes stay out
    /// of its way (registers, stack), and it of theirs.
    #[inline(never)]
    fn run_lifo_turn(&self, poll_main: &mut dyn FnMut(), budget: usize) {
        self.run_lifo::<false, false, false>(poll_main, 0, budget);
    }

    /// [`run_batch`](Self::run_batch) for a turn with a wait guard and no
    /// other mode.
    #[inline(never)]
    fn run_watched_turn(&self, poll_main: &mut dyn FnMut(), budget: usize) {
        self.run_batch::<true, false, false, false, 0>(poll_main, runtime::WATCHING, budget);
    }

    /// [`run_long_or_measured`](Self::run_long_or_measured) for every mode
    /// but the slot or a wait guard alone.
    #[inline(never)]
    fn run_modes(&self, poll_main: &mut dyn FnMut(), mode: u8, budget: usize) {
        // With `Builder::max_send_delay`, in a turn of several tasks a long
        // poll may hand what the turn queued to the kernel at once (see
        // `submit_after_long_poll`); a turn of one or two has little to gain.
        let flush = budget > 2 && self.send_delay_ticks.is_some();
        let timed = mode
            & !(runtime::SENDS_EARLY
                | runtime::MANY_TASKS
                | runtime::SHORT_FIRST
                | runtime::LIFO_SLOT);
        // `short_polls_first` orders each turn itself: the slot is left out.
        let lifo = mode & (runtime::LIFO_SLOT | runtime::SHORT_FIRST) == runtime::LIFO_SLOT;
        if timed == runtime::WATCHING && self.run_watched(poll_main, mode, budget, flush) {
            return;
        }
        if timed != 0 {
            self.set_tracing(timed & runtime::TRACING != 0);
            // A recording (and its replay) polls without the slot: a replay
            // polls exactly the tasks the recording names, one at a time.
            #[cfg(feature = "unstable-record")]
            let lifo = lifo && timed & runtime::RECORDING == 0;
            if lifo {
                if flush {
                    self.run_lifo::<true, true, false>(poll_main, timed, budget);
                } else {
                    self.run_lifo::<true, false, false>(poll_main, timed, budget);
                }
                return;
            }
            if flush {
                self.run_batch::<true, false, true, false, 0>(poll_main, timed, budget);
            } else {
                self.run_batch::<true, false, false, false, 0>(poll_main, timed, budget);
            }
            return;
        }
        if mode & runtime::SHORT_FIRST != 0 {
            self.run_short_first::<false>(poll_main, budget, flush);
            return;
        }
        // Many runnable tasks among many live ones: each is likely cold in
        // the cache (see `prefetch_ahead`).
        let prefetch = mode & runtime::MANY_TASKS != 0
            && budget >= PREFETCH_MIN_BATCH
            && self.tasks.borrow().len() >= runtime::MANY_TASKS_SLOTS;
        if lifo {
            match (flush, prefetch) {
                (true, true) => self.run_lifo::<false, true, true>(poll_main, 0, budget),
                (true, false) => self.run_lifo::<false, true, false>(poll_main, 0, budget),
                (false, true) => self.run_lifo::<false, false, true>(poll_main, 0, budget),
                (false, false) => self.run_lifo::<false, false, false>(poll_main, 0, budget),
            }
            return;
        }
        match (flush, prefetch) {
            (true, true) => self.run_batch::<false, false, true, true, 0>(poll_main, 0, budget),
            (true, false) => self.run_batch::<false, false, true, false, 0>(poll_main, 0, budget),
            (false, true) => self.run_batch::<false, false, false, true, 0>(poll_main, 0, budget),
            (false, false) => self.run_batch::<false, false, false, false, 0>(poll_main, 0, budget),
        }
    }

    /// A turn with a wait guard ([`runtime::WATCHING`]) and nothing else to
    /// measure, in the modes that measuring leaves out: the guard is meant
    /// to stay on, so they work beside it. `false` if none is on.
    #[inline(never)]
    fn run_watched(
        &self,
        poll_main: &mut dyn FnMut(),
        mode: u8,
        budget: usize,
        flush: bool,
    ) -> bool {
        if mode & runtime::SHORT_FIRST != 0 {
            self.run_short_first::<true>(poll_main, budget, flush);
            return true;
        }
        let prefetch = mode & (runtime::MANY_TASKS | runtime::LIFO_SLOT) == runtime::MANY_TASKS
            && budget >= PREFETCH_MIN_BATCH
            && self.tasks.borrow().len() >= runtime::MANY_TASKS_SLOTS;
        if prefetch && !flush {
            self.run_batch::<true, false, false, true, 0>(poll_main, runtime::WATCHING, budget);
            return true;
        }
        false
    }

    /// A turn with [`Builder::lifo_slot`](crate::Builder::lifo_slot):
    /// [`run_batch`](Self::run_batch) over the run queue, where after each
    /// poll the task it woke or spawned, if it is the only one, is polled
    /// at once (see [`lifo_next`](Self::lifo_next)). A copy of its own, so
    /// that a runtime without the slot runs the code it ran before.
    ///
    /// One borrow of the run queue per poll: the look at what the poll
    /// queued and the next entry, from the back (the slot) or the front.
    #[inline(always)]
    fn run_lifo<const TIMED: bool, const FLUSH: bool, const PREFETCH: bool>(
        &self,
        poll_main: &mut dyn FnMut(),
        measuring: u8,
        budget: usize,
    ) {
        // `poll_entry!`'s, for the run queue's batch.
        const SHORT: u8 = 0;
        let heavy_from = u32::MAX;
        let counters = &self.shared.counters;
        #[cfg(target_os = "linux")]
        let mut marks = if FLUSH {
            LongPolls::new(self.send_delay_ticks.unwrap_or(0))
        } else {
            LongPolls::default()
        };
        if budget == 0 {
            return;
        }
        let mut left = budget;
        let mut fanned = self.fanned.get();
        // The entry to poll, and the length of the queue without it: what
        // a poll queued is what the queue holds past that.
        let (mut entry, mut queued) = {
            let mut queue = self.queue.borrow_mut();
            let Some(entry) = queue.pop_front() else {
                return;
            };
            (entry, queue.len())
        };
        fanned = fanned.saturating_sub(1);
        if PREFETCH {
            Self::prefetch_ahead(&self.queue);
        }
        let mut lifo_polls = 0;
        loop {
            crate::driver::refill_budget();
            // Whether this poll was the task's last (or found it gone).
            let mut ended = false;
            'entry: {
                poll_entry!(
                    self,
                    entry,
                    counters,
                    poll_main,
                    measuring,
                    heavy_from,
                    marks,
                    ended,
                    break 'entry
                );
            }
            let mut queue = self.queue.borrow_mut();
            if let Some(next) =
                Self::lifo_next(&mut queue, entry, ended, queued, lifo_polls, &mut fanned)
            {
                lifo_polls += 1;
                entry = next;
                queued = queue.len();
                continue;
            }
            // The next entry from the front: one more of the turn's budget.
            left -= 1;
            if left == 0 {
                break;
            }
            let Some(next) = queue.pop_front() else {
                break;
            };
            entry = next;
            queued = queue.len();
            drop(queue);
            fanned = fanned.saturating_sub(1);
            lifo_polls = 0;
            if PREFETCH {
                Self::prefetch_ahead(&self.queue);
            }
        }
        self.fanned.set(fanned);
    }

    /// With [`Builder::lifo_slot`](crate::Builder::lifo_slot), after the
    /// poll of the task of entry `polled`, which found `queued` entries in
    /// the run queue: the task to poll at once, taken from the back of the
    /// run queue. That is the task the poll woke or spawned if it was the
    /// only one besides the polled task itself, that task did not finish
    /// (`ended`), fewer than [`LIFO_POLLS`] polls in a row came from the
    /// slot (`lifo_polls`), and no task of a fan-out is still waiting
    /// (`fanned`).
    ///
    /// `polled` is only compared, never read through: its count was given
    /// back after the poll. An entry queued during the poll that equals it
    /// is the task's own wake-up (the block was not free to be any other
    /// task's while the poll ran).
    ///
    /// One task woken: a hand-over (a request sent over a channel, its
    /// answer, a pool's connection), whose next step is that task's poll.
    /// Several: a fan-out (an HTTP/2 connection waking its streams, a loop
    /// spawning a batch), whose tasks run in the order they were woken, as
    /// without the slot. They often all feed one task, which gathers their
    /// work (a connection's writer, a group commit), so until the last of
    /// them has been polled (`fanned` counts the entries the queue's front
    /// gives until then) what they wake waits at the back too, and finds
    /// all of their work in one poll (`bench/instr` on epoll: ten HTTP/2
    /// requests at once on one connection, 8.7% more instructions than
    /// without the slot when each stream's wake took it, 0.4% with this
    /// rule).
    ///
    /// A task that finished hands the slot to no one, unlike Tokio's: the
    /// task it woke is most often one that joins it, and may be waiting for
    /// several more (a loop over `JoinHandle`s). Polled at once, such a task
    /// would be polled once per task that finishes, where at the back of
    /// the queue it finds them all done in one poll (a spawn and its join
    /// gain 5% instead of 17% in `bench/instr`).
    ///
    /// The task's own wake-up (`yield_now`) is never taken and does not
    /// count: a task that wakes one other and itself hands that one the
    /// slot. Past the cap, the entry stays where it is, at the back of the
    /// queue. Wake-ups from other threads, I/O and timers are queued between
    /// batches (`drain_injected`, the driver, `fire_timers`), never during a
    /// poll, so they never come here.
    #[inline(always)]
    fn lifo_next(
        queue: &mut VecDeque<Entry>,
        polled: Entry,
        ended: bool,
        queued: usize,
        lifo_polls: u32,
        fanned: &mut usize,
    ) -> Option<Entry> {
        let len = queue.len();
        let pushed = len.wrapping_sub(queued);
        if pushed != 1 {
            if pushed == 0 || pushed > len {
                return None;
            }
            return Self::lifo_after_several(queue, polled, ended, pushed, lifo_polls, fanned);
        }
        let last = *queue.back()?;
        if last == polled || *fanned != 0 || lifo_polls == LIFO_POLLS || ended {
            return None;
        }
        // The entry moves from the queue to the caller, with its count.
        queue.truncate(len - 1);
        Some(last)
    }

    /// [`lifo_next`](Self::lifo_next) after a poll that queued `pushed`
    /// entries, two or more: the task's own wake-up and one other task, or
    /// a fan-out. Out of line: most polls queue none or one.
    #[cold]
    #[inline(never)]
    fn lifo_after_several(
        queue: &mut VecDeque<Entry>,
        polled: Entry,
        ended: bool,
        pushed: usize,
        lifo_polls: u32,
        fanned: &mut usize,
    ) -> Option<Entry> {
        let len = queue.len();
        let at = if pushed == 2 && queue[len - 1] == polled {
            len - 2
        } else if pushed == 2 && queue[len - 2] == polled {
            len - 1
        } else {
            // A fan-out: its last task is the queue's last entry.
            *fanned = len;
            return None;
        };
        // A poll that was the task's last hands the slot to no one: what
        // it woke, most often a task joining it and maybe others, then
        // waits at the back, where it finds more of them done when its
        // turn comes.
        if *fanned != 0 || lifo_polls == LIFO_POLLS || ended {
            return None;
        }
        queue.remove(at)
    }

    /// A turn with [`Builder::short_polls_first`](crate::Builder::short_polls_first):
    /// the tasks whose recent polls were short, in the order they were
    /// woken, then the others (`heavy`), one at a time. Each poll is timed,
    /// and a task's recent poll time halves at each poll before that poll's
    /// time is added, so a task that turns short again counts as short
    /// after a few polls (least attained service, with an ageing of the
    /// service a task attained long ago).
    ///
    /// After each long task the worker exchanges work with the kernel and
    /// polls the short tasks that woke meanwhile (new requests), before the
    /// next long task: a short request waits for one long poll at most, not
    /// for the rest of the turn. Long tasks woken meanwhile wait for the
    /// next turn, so each long task is polled once per turn and none
    /// starves.
    ///
    /// `WATCHED` with a wait guard, which wants to know which task is polled.
    #[inline(never)]
    fn run_short_first<const WATCHED: bool>(
        &self,
        poll_main: &mut dyn FnMut(),
        budget: usize,
        flush: bool,
    ) {
        let measuring = if WATCHED { runtime::WATCHING } else { 0 };
        if flush {
            self.run_batch::<WATCHED, false, true, false, SHORT_PASS>(poll_main, measuring, budget);
        } else {
            self.run_batch::<WATCHED, false, false, false, SHORT_PASS>(
                poll_main, measuring, budget,
            );
        }
        let mut heavy = self.heavy.borrow().len();
        while heavy > 0 {
            heavy -= 1;
            self.run_batch::<WATCHED, false, false, false, HEAVY_PASS>(poll_main, measuring, 1);
            self.exchange_io();
            let woken = self.queue.borrow().len();
            if woken > 0 {
                // Long tasks among them go to `heavy`, behind this turn's.
                self.run_batch::<WATCHED, false, false, false, SHORT_PASS>(
                    poll_main, measuring, woken,
                );
            }
        }
        // Long tasks woken during the long ones: the next turn's.
        let mut left = self.heavy.borrow_mut();
        if !left.is_empty() {
            self.queue.borrow_mut().extend(left.drain(..));
        }
    }

    /// Tells request tracing on this thread whether it is on.
    #[cold]
    fn set_tracing(&self, on: bool) {
        if self.tracing.get() != on {
            self.tracing.set(on);
            crate::observe::set_request_tracing_here(on);
        }
    }

    /// A timed poll of task `id` starts: when it is profiled or traced, the
    /// time it starts at. A recording notes the poll here, so the batch
    /// that is not timed has no branch for it.
    #[inline(always)]
    fn timing(&self, id: usize, measuring: u8) -> Option<Instant> {
        #[cfg(feature = "unstable-record")]
        if measuring & runtime::RECORDING != 0 {
            crate::record::poll_task(id);
        }
        if measuring & runtime::WATCHING != 0 {
            crate::observe::waits::set_task(self.number_of(id));
            if measuring == runtime::WATCHING {
                return None;
            }
        }
        crate::observe::clear_entered();
        (measuring & (runtime::PROFILING | runtime::TRACING) != 0).then(Instant::now)
    }

    /// The number of the task in slot `id`, unlike the slot never used
    /// again; 0 for the main future.
    #[inline]
    fn number_of(&self, id: usize) -> u64 {
        self.tasks.borrow().get(id).map_or(0, |slot| slot.uid)
    }

    /// Where the task that `tag` names was spawned, if it is still there
    /// (see [`crate::observe::waits`]).
    pub(crate) fn task_named(&self, tag: usize) -> Option<Location> {
        if crate::observe::waits::names(tag, 0) {
            return Some(self.main_location());
        }
        self.tasks
            .borrow()
            .iter()
            .find(|slot| crate::observe::waits::names(tag, slot.uid))
            .map(|slot| slot.location())
    }

    /// One timed poll is over: adds it to the profile, and notes it for
    /// request tracing if it was long.
    #[cold]
    fn timed(&self, location: Location, start: Instant, measuring: u8) {
        let took = start.elapsed();
        if measuring & runtime::PROFILING != 0 {
            self.observe.record(location, took);
        }
        if measuring & runtime::TRACING != 0 && took >= crate::observe::LONG_POLL {
            if let Ok(mut requests) = self.observe.requests.try_borrow_mut() {
                requests.long_poll(location, start, took);
            }
        }
    }

    // Inlined into each caller: the event loop's usual turn and each copy
    // in `run_long_or_measured` are then one function each, as the usual
    // turn was before `run_long_or_measured` had a copy of it too.
    #[inline(always)]
    fn run_batch<
        const TIMED: bool,
        const LATE: bool,
        const FLUSH: bool,
        const PREFETCH: bool,
        const SHORT: u8,
    >(
        &self,
        poll_main: &mut dyn FnMut(),
        measuring: u8,
        budget: usize,
    ) {
        let counters = &self.shared.counters;
        // The run queue, or the tasks left for the batch's end (which never
        // enter the run queue ahead of the tasks waiting there).
        let source = if LATE {
            &self.late
        } else if SHORT == HEAVY_PASS {
            &self.heavy
        } else {
            &self.queue
        };
        let heavy_from = if SHORT != 0 {
            self.short_first_ticks.unwrap_or(u32::MAX)
        } else {
            u32::MAX
        };
        #[cfg(target_os = "linux")]
        let mut marks = if FLUSH {
            LongPolls::new(self.send_delay_ticks.unwrap_or(0))
        } else {
            LongPolls::default()
        };
        // `poll_entry!`'s, for the slot's batch: nothing reads it here.
        let mut _ended = false;
        for _ in 0..budget {
            let Some(entry) = source.borrow_mut().pop_front() else {
                break;
            };
            crate::driver::refill_budget();
            if PREFETCH {
                Self::prefetch_ahead(source);
            }
            poll_entry!(
                self, entry, counters, poll_main, measuring, heavy_from, marks, _ended, continue
            );
        }
    }

    /// After a poll in a turn of several tasks, with
    /// [`Builder::max_send_delay`](crate::Builder::max_send_delay): if the
    /// poll was long ([`long_poll_ticks`](crate::driver::long_poll_ticks))
    /// and the turn's queued work last went to the kernel at least that
    /// delay ago, hands it over now instead of at the turn's end. Turns of
    /// short polls still reach the kernel together at their end: their
    /// responses then leave in step, which keeps their latency even.
    #[cfg(target_os = "linux")]
    #[inline(always)]
    fn submit_after_long_poll(&self, marks: &mut LongPolls) {
        let now = crate::driver::ticks();
        if now.wrapping_sub(marks.polled_at) >= marks.long_poll
            && now.wrapping_sub(marks.submitted_at) >= marks.gap
        {
            self.submit_queued_now();
            marks.submitted_at = now;
        }
        marks.polled_at = now;
    }

    #[cfg(target_os = "linux")]
    #[inline(never)]
    fn submit_queued_now(&self) {
        if let Ok(mut driver) = self.driver.try_borrow_mut() {
            if driver.has_queued_submissions() {
                driver.submit_queued();
            }
        }
    }

    /// Hides the cache misses of the tasks polled next, for a worker with
    /// many live tasks woken in the order their I/O completes, which finds
    /// each one cold in the cache otherwise: starts loading the head and
    /// the first two cache lines of the block of the task
    /// [`PREFETCH_TASK_AHEAD`] places ahead in the queue. The queue holds
    /// the blocks' addresses, so there is no pointer to chase first: the
    /// misses of several tasks overlap instead of coming one at a time
    /// (software pipelining, as in group prefetching for hash joins, Chen
    /// et al., ICDE 2004, and interleaved coroutines, CoroBase, VLDB 2021).
    #[inline(always)]
    fn prefetch_ahead(source: &RefCell<VecDeque<Entry>>) {
        if let Some(&next) = source.borrow().get(PREFETCH_TASK_AHEAD) {
            // The main future's entry is null: a prefetch of it does nothing.
            let block = next.cast::<u8>();
            crate::sys::prefetch(block);
            crate::sys::prefetch(block.wrapping_add(64));
        }
    }

    /// Where each live task was spawned, for [`crate::observe::snapshot`].
    pub(crate) fn task_locations(&self) -> Vec<Location> {
        self.tasks
            .borrow()
            .iter()
            .map(|slot| slot.location())
            .collect()
    }

    /// Drops every task. Destructors may spawn new tasks; those are dropped too.
    pub(crate) fn drop_all_tasks(&self) {
        loop {
            let slots = self.tasks.borrow_mut().take_all();
            if slots.is_empty() {
                break;
            }
            for slot in slots {
                drop_quietly(slot.task);
            }
        }
        Self::clear_queue(&self.queue);
        Self::clear_queue(&self.late);
        Self::clear_queue(&self.heavy);
        self.turn_end
            .set(self.turn_end.get() & !runtime::LATE_WAITING);
    }
}

/// Spawns a task onto the current worker thread.
///
/// The future does not need to be `Send`: it never leaves this thread.
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
#[track_caller]
pub fn spawn<F>(fut: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
{
    let location = std::panic::Location::caller();
    runtime::with_worker(|w| w.spawn_local(fut, location))
}

/// Spawns a task on the current worker whose first poll comes at the end of
/// the batch of tasks running now, before the turn's I/O is handed to the
/// kernel: an operation it starts then goes out in this turn, not the next.
/// Called outside a running task, a plain [`spawn`].
///
/// Hidden from the documentation and outside the semver promise: it exists
/// for `giong-http`'s WebSocket writer, which a broadcast starts while the
/// publishing task runs.
///
/// # Panics
///
/// Outside a giong runtime, as [`spawn`].
#[doc(hidden)]
#[track_caller]
pub fn spawn_at_turn_end<F>(fut: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
{
    let location = std::panic::Location::caller();
    runtime::with_worker(|w| w.spawn_at_turn_end(fut, location))
}

/// Called while the worker runs a batch of tasks, waits for the end of that
/// batch: the task is polled again after the batch's other tasks, before
/// the turn's I/O is handed to the kernel. Anywhere else (at the end of a
/// batch already, or outside a task), returns at once.
///
/// Hidden from the documentation and outside the semver promise: it exists
/// for `giong-http`'s WebSocket writer, which waits there for the frames
/// that the batch's other tasks queue, to write them all at once.
#[doc(hidden)]
pub async fn yield_to_turn_end() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        let deferred = runtime::try_with_worker(|w| {
            if !w.can_defer() {
                return false;
            }
            let before = w.queue.borrow().len();
            cx.waker().wake_by_ref();
            let moved = {
                let mut queue = w.queue.borrow_mut();
                (queue.len() == before + 1).then(|| queue.pop_back().expect("just queued"))
            };
            // Our own wake-up, just queued: moved to the batch's end.
            if let Some(entry) = moved {
                w.defer(entry);
            }
            true
        })
        .unwrap_or(false);
        if !deferred {
            return Poll::Ready(());
        }
        yielded = true;
        Poll::Pending
    })
    .await
}

/// Yields to the executor, letting other tasks and pending I/O make progress.
///
/// Cancel safe: it changes nothing.
pub async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// What [`Worker::submit_after_long_poll`] keeps through a turn, in
/// [`ticks`](crate::driver::ticks): when the last poll ended, and when the
/// turn's queued work last went to the kernel.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct LongPolls {
    long_poll: u32,
    gap: u32,
    polled_at: u32,
    submitted_at: u32,
}

#[cfg(target_os = "linux")]
impl LongPolls {
    #[inline(always)]
    fn new(gap: u32) -> Self {
        let now = crate::driver::ticks();
        Self {
            long_poll: crate::driver::long_poll_ticks(),
            gap,
            polled_at: now,
            submitted_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Ready;
    use std::mem;

    type Big = Ready<[u8; 4096]>;

    /// A task is as large as its future plus its result slot: the
    /// wrappers do not keep a second copy of the future (an `async` block
    /// around it did, and every connection of a server paid twice).
    #[test]
    fn task_wrappers_add_no_copy_of_the_future() {
        let future = mem::size_of::<Big>();
        // The task also holds the result slot (the output is 4 KiB too), but
        // only one copy of the future.
        let result = mem::size_of::<JoinState<[u8; 4096]>>();
        assert!(mem::size_of::<LocalTask<Big>>() <= future + result + 16);
        assert!(mem::size_of::<RemoteTask<Big>>() <= future + 32);
    }

    /// The result slot of a task without output is two words and a waker:
    /// every idle connection's task has one.
    #[test]
    fn a_unit_task_keeps_its_result_in_two_words_and_a_waker() {
        assert_eq!(mem::size_of::<Outcome<()>>(), 16);
        assert_eq!(mem::size_of::<JoinState<()>>(), 32);
        assert!(mem::size_of::<JoinState<std::io::Result<()>>>() <= 32);
    }
}
