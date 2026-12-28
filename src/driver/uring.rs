//! The io_uring driver: one ring per worker thread.
//!
//! Every submitted operation is tracked in a slab; the slab key travels to the
//! kernel as the SQE's `user_data` and comes back on the CQE.
//!
//! ## Cancellation safety
//!
//! io_uring is completion based. Once an SQE is submitted, the kernel may use
//! the buffers it points at until the matching CQE is produced — no matter
//! what happens to the Rust future that started it. So when an operation's
//! future is dropped early we:
//!
//! 1. move the operation's resources (its buffer) into the slab entry
//!    ([`Lifecycle::Ignored`]) so they stay alive,
//! 2. ask the kernel to cancel the operation, and
//! 3. free the resources only when the final CQE arrives.
//!
//! Multishot operations (accept, recv) own no user buffers; when their owner
//! goes away they are marked `orphan` and anything they still produce (accepted
//! sockets, provided buffers) is released by the driver itself.

use std::any::Any;
use std::collections::VecDeque;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, RawFd};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::sys::uring::{self, sqe_flags, Ring, Sqe};

use super::{
    Io, IoUringFeature, KernelWorkaround, MultiIo, MultiKind, MultiPoll, Park, ProbeKind, RecvKind,
    ZeroCopyHold, ENDS_WAIT_FOR_ROOM, F_BUF_MORE, F_ROOM, REFUSALS, ZC_COPIED,
};
use crate::buf::{BufPool, Received, RecvBuf, RingId};
use crate::error::{Code, Error};
use crate::executor::KeptWaker;
use crate::sandbox::{self, LayerReport, Sandbox};
use crate::slab::Slab;

/// `user_data` of operations whose completion nobody waits for, such as cancels.
const UD_IGNORE: u64 = u64::MAX;
/// `user_data` of the eventfd read used for cross-thread wake-ups.
const UD_WAKE: u64 = u64::MAX - 1;
/// `user_data` of batched closes, which must finish before shutdown cancels I/O.
const UD_CLOSE: u64 = u64::MAX - 2;
/// `user_data` of the `IORING_OP_LINK_TIMEOUT` that carries a scope's
/// deadline next to an operation (see [`Uring::submit_op_linked`]). It is
/// submitted with `IOSQE_CQE_SKIP_SUCCESS`, so no completion comes for it
/// unless it fires; one that comes is ignored, and the timeout is not
/// counted in flight: the kernel keeps nothing of ours for it (it copies
/// the timespec when it reads the SQE).
const UD_LINK: u64 = u64::MAX - 3;
/// Marks the `user_data` of an operation submitted with a linked timeout
/// ([`Uring::submit_op_linked`]): `LINKED | generation << 32 | key`.
///
/// When a linked timeout fires, the kernel cancels its operation later, in
/// task work, by `user_data` alone (`io_req_task_link_timeout` in Linux
/// 6.18). Under `DEFER_TASKRUN` that task work can run after the operation
/// has completed by itself, its completion was reaped, and its slab key went
/// to a new operation: with plain keys as `user_data`, the stale cancel hit
/// the new one, and a receive nobody cancelled failed with `ECANCELED`
/// (#724). A linked operation's `user_data` is never a plain key and carries
/// a generation of its own, so such a cancel finds nothing.
const LINKED: u64 = 1 << 62;
/// Marks the `user_data` of the poll request that stands in for the receive
/// of a stream at rest (see [`Uring::rest_multi`]): `WATCH | key`. The keys
/// stay far below the `UD_*` values.
const WATCH: u64 = 1 << 63;

/// In `Uring::after_batch`: a receive ran out of pool buffers during the
/// current batch.
const STARVED: u8 = 1;
/// In `Uring::after_batch`: wakers wait in `Uring::inline_wakes`.
const KEPT_BACK: u8 = 2;

/// The fewest operations in flight for which the slots of a batch of
/// completions are prefetched (see `Uring::prefetch_ops`).
const OPS_PREFETCH_MIN: usize = 256;
/// The most slots of one batch of completions prefetched at once: about as
/// many cache misses as a core keeps in flight.
const OPS_PREFETCH_MAX: usize = 16;
/// Bits of the generation in a [`LINKED`] `user_data`: bits 32 to 61, so
/// that it stays clear of [`LINKED`] and of the `UD_*` values (bit 63).
const LINK_GEN_MASK: u32 = (1 << 30) - 1;
/// In the generation of a wait for room ([`Uring::submit_room`]), above the
/// number.
const ROOM: u32 = 1 << 29;
/// Beside [`ROOM`]: the wait stands in for a send.
const FOR_SEND: u32 = 1 << 28;

/// The `user_data` of a linked operation (see [`LINKED`]); `generation` is
/// not zero.
#[inline]
fn linked_user_data(key: usize, generation: u32) -> u64 {
    debug_assert!(key <= u32::MAX as usize && generation & !LINK_GEN_MASK == 0);
    LINKED | u64::from(generation) << 32 | key as u64
}

/// The `user_data` the operation in slab slot `key` was submitted with:
/// `generation` is that of a linked operation or of a wait for room, zero for
/// any other.
#[inline]
fn op_user_data(key: usize, generation: u32) -> u64 {
    if generation == 0 {
        key as u64
    } else {
        linked_user_data(key, generation)
    }
}

/// Backpressure for multishot receive. Once a stream has this many
/// completions its reader has not taken yet:
///
/// * its multishot receive is paused (cancelled; re-armed when the queue has
///   been drained), which pushes back on the peer through TCP flow control,
///   and
/// * while the pool runs low (under a quarter of its buffers free), what
///   still arrives for it is copied to the heap so that its pool buffer can
///   be recycled at once.
///
/// The limit is an eighth of the pool, and at least 8: a busy stream fills
/// dozens of buffers between two turns of the event loop, and a reader that
/// keeps up should get them all without copies or pauses. (A limit of 8 for
/// every pool copied most of a bulk transfer out of the pool.) Together with
/// [`Uring::evacuate`] this guarantees that slow or stalled connections
/// cannot pin the shared buffer pool.
fn recv_backlog_limit(pool: &BufPool) -> usize {
    (pool.count() as usize / 8).max(8)
}

/// The saturation score of [`Uring::recv_once`]: a turn that found work
/// waiting adds one, any other takes `BUSY_QUIET` away, so the score only
/// climbs while more than 8 turns in 9 are busy. The worker counts as
/// saturated once the score reaches the threshold (`BUSY_ON` at first), and
/// stops two quiet turns below it.
const BUSY_ON: u16 = 24;
const BUSY_QUIET: u16 = 8;
/// The most the threshold backs off to (see [`Saturation::note`]).
const BUSY_ON_MAX: u16 = 1536;
/// Stream receive completions a park must bring for its turn to count as
/// busy (see [`Uring::note_busy`]).
const BUSY_BATCH: u32 = 16;

/// Completions a park must bring before [`Uring::drain_deferred`] looks for
/// more: the deferred task work Linux 6.13 and newer run in one pass
/// (`IO_LOCAL_TW_DEFAULT_MAX`), so every park that stopped at that limit
/// looks. A park that brought fewer did not stop there, and what the kernel
/// flags then arrived during the enter: it is the next park's, as it always
/// was. Completions of any kind count, a busy turn's sends too: such a
/// park looks as well, and the receives that arrived meanwhile join its
/// turn (see `drain_deferred` for what that measured).
const DRAIN_MIN: u32 = 20;
/// The most extra enters [`Uring::drain_deferred`] makes in one park.
const DRAIN_ENTERS_MAX: u32 = 16;

/// Whether a worker is saturated (see [`Uring::recv_once`]): the score of
/// [`BUSY_ON`], with its hysteresis and back-off.
#[derive(Debug)]
struct Saturation {
    score: u16,
    on: bool,
    /// The score at which it switches on.
    threshold: u16,
    /// Since it switched on, single-shot receives have shown that they pay
    /// off (see [`Uring::note_busy_now`]).
    confirmed: bool,
}

impl Default for Saturation {
    fn default() -> Self {
        Saturation {
            score: 0,
            on: false,
            threshold: BUSY_ON,
            confirmed: false,
        }
    }
}

impl Saturation {
    /// One turn: `busy` if it found work waiting; `confirmed` if, besides,
    /// single-shot receives completed as they were submitted.
    ///
    /// A saturated spell that ends without one confirmed turn was a
    /// mistake: the work waiting was not data for readers (sends completing
    /// on a worker that writes large answers, say), and single-shot
    /// receives only added a turn to each. The next spell then needs twice
    /// as long a run of busy turns, up to [`BUSY_ON_MAX`], so that a worker
    /// that looks busy that way stays multishot nearly all the time; a
    /// confirmed spell brings the threshold back to [`BUSY_ON`].
    #[inline]
    fn note(&mut self, busy: bool, confirmed: bool) {
        self.score = if busy {
            (self.score + 1).min(self.threshold + BUSY_QUIET)
        } else {
            self.score.saturating_sub(BUSY_QUIET)
        };
        if !self.on {
            if self.score >= self.threshold {
                self.on = true;
                self.confirmed = false;
            }
        } else {
            self.confirmed |= confirmed;
            if self.score + 2 * BUSY_QUIET <= self.threshold {
                self.on = false;
                self.threshold = if self.confirmed {
                    BUSY_ON
                } else {
                    (self.threshold * 2).min(BUSY_ON_MAX)
                };
                self.score = 0;
            }
        }
    }
}

/// How stream receives are armed (see [`Uring::recv_once`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RecvMode {
    /// Multishot while the worker keeps up, single-shot while it is
    /// saturated: the default.
    Adaptive,
    /// Always multishot (`GIONG_RECV_MODE=multishot`).
    Multishot,
    /// Always single-shot (`GIONG_RECV_MODE=single`), so that a test run
    /// takes the saturated path everywhere.
    Single,
}

impl RecvMode {
    /// Test and benchmark hook: `GIONG_RECV_MODE=adaptive|multishot|single`.
    fn from_env() -> Self {
        match std::env::var("GIONG_RECV_MODE").as_deref() {
            Ok("multishot") => RecvMode::Multishot,
            Ok("single") => RecvMode::Single,
            _ => RecvMode::Adaptive,
        }
    }
}

/// A multishot accept is paused once this many accepted connections are
/// waiting for the application; further connections then wait in the
/// kernel's listen backlog instead of piling up as open descriptors.
const ACCEPT_BACKLOG_LIMIT: usize = 1024;

/// What a dropped single-shot operation leaves with the driver until the
/// kernel is done: the operation's resources, or a zero-copy send's
/// [`ZeroCopyHold`]. The driver keeps a `Box<dyn Any>`; the Kani proofs
/// use a concrete type, whose drop code the model checker can follow.
trait Leftover: 'static {
    fn from_hold(hold: Box<ZeroCopyHold>) -> Self;
    fn as_hold(&self) -> Option<&ZeroCopyHold>;
}

impl Leftover for Box<dyn Any> {
    fn from_hold(hold: Box<ZeroCopyHold>) -> Self {
        hold
    }
    fn as_hold(&self) -> Option<&ZeroCopyHold> {
        self.downcast_ref::<ZeroCopyHold>()
    }
}

enum Lifecycle<D = Box<dyn Any>> {
    /// In flight; the waker of the task awaiting it.
    Waiting(KeptWaker),
    /// A zero-copy send has its result, but the kernel may still read the
    /// buffer until its notification arrives. Its future gets the result
    /// now if it leaves a [`ZeroCopyHold`], else at the notification.
    Sent(KeptWaker, i32, u32),
    /// Finished; the result has not been collected yet.
    Done(i32, u32),
    /// The future was dropped while in flight. Holds the operation's resources
    /// until the kernel is done with them. With `closes_result`, a result
    /// that is not negative is a descriptor nobody owns (an open), which the
    /// driver closes.
    Ignored {
        data: Option<D>,
        closes_result: bool,
    },
}

/// A multishot completion waiting to be consumed.
enum Queued {
    /// The result as the kernel reported it, for completions without data:
    /// an accepted descriptor, the end of a stream, an error.
    Raw(i32),
    /// Received data in a pool buffer, held as one piece (see
    /// [`BufPool::received`]), and the event loop turn it arrived in.
    Piece {
        bid: u16,
        off: u32,
        len: u32,
        turn: u32,
    },
    /// Received data that was moved out of the pool.
    Heap(Vec<u8>),
}

struct Multi {
    kind: MultiKind,
    /// The buffer ring a receive takes its buffers from.
    ring: RingId,
    /// Completions not yet consumed.
    queue: VecDeque<Queued>,
    /// Who waits for a completion: the latest poll's waker replaces the
    /// one before. A stream has one reader, and a stale waker must not
    /// take its wake-up; a listener or a datagram socket that several
    /// tasks wait on is polled with the one waker of its wait list (see
    /// `net::Waiting`), which knows who waits and in what order.
    waker: Option<KeptWaker>,
    /// A datagram socket's receive, not a stream's.
    datagrams: bool,
    /// An SQE is in flight and may still produce completions.
    armed: bool,
    /// We asked the kernel to stop (backpressure); the terminal CQE is pending.
    pausing: bool,
    /// Armed as a multishot stream receive, which takes data for as long as
    /// the pool has buffers (not a single-buffer one).
    multishot: bool,
    /// Armed as a multishot stream receive that takes buffer bundles
    /// ([`IoUringFeature::RecvBundles`]).
    bundle: bool,
    /// The owner is gone; release whatever still arrives.
    orphan: bool,
    /// Armed, but not submitted yet: a single-shot stream receive that
    /// waits in [`Uring::starved_recvs`] for a whole pool buffer. Nothing of
    /// it is in the kernel.
    deferred: bool,
    /// Whether the stream is at rest (see [`Uring::rest_multi`]).
    rest: Rest,
    /// How long the receive has brought nothing (see
    /// [`Uring::rest_long_waits`]).
    quiet: Quiet,
    /// The socket of the stream receive armed last.
    fd: RawFd,
    /// The turn of the park that submits the receive, for a single-shot
    /// stream receive (see [`Uring::note_busy`]). While the receive is
    /// `deferred`, its sequence number in [`Uring::starved_recvs`] instead
    /// (see [`Starved`]).
    armed_turn: u32,
}

/// What the searches for the receives of streams that go to rest may cost
/// (see [`Uring::rest_multi`]). The kernel keeps the requests that wait in a
/// fixed number of lists, the newest first, and looks through one of them
/// for a request to cancel: the more wait, the longer each search. So each
/// stream that would rest brings [`EARNED`](Self::EARNED) steps, a search
/// takes as many as a list has entries, and a stream whose search is not
/// paid for keeps its receive. However many wait, a stream that would rest
/// costs `EARNED` steps on average at most, and all of them rest as long as
/// the lists are no longer than that.
struct Searches {
    /// The kernel's lists.
    lists: usize,
    /// Steps not used yet.
    left: usize,
}

impl Searches {
    /// 16,384 waiting requests in the 128 lists of a ring of the default
    /// size. A step takes 35 to 80 ns (bench/results/idle-rest).
    const EARNED: usize = 128;
    /// Not kept for more searches than this at once.
    const KEPT: usize = 128 * Self::EARNED;

    /// For a ring that holds `cq_entries` completions: `io_ring_ctx_alloc`
    /// makes one list per 32 of them, 2 to 256.
    fn new(cq_entries: u32) -> Searches {
        Searches {
            lists: (cq_entries as usize / 32).clamp(2, 256),
            left: 0,
        }
    }

    /// Whether one more stream may rest while `waiting` requests wait; if
    /// so, its search is paid for. (The driver counts all its operations:
    /// accepts and sends that wait are in the lists as well, and what is
    /// not makes the estimate too high, never too low.)
    fn pay(&mut self, waiting: usize) -> bool {
        let steps = waiting / self.lists;
        self.left = (self.left + Self::EARNED).min(Self::KEPT);
        if steps > self.left {
            return false;
        }
        self.left -= steps;
        true
    }
}

/// How a stream waits for its next bytes when that is not a receive in the
/// kernel (see [`Uring::rest_multi`]).
// Every connection asks `polls` a few times: in this order it is one
// comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd)]
enum Rest {
    /// With a receive.
    No,
    /// `Watching`'s poll request completed: the next arming reads the
    /// socket itself.
    Woken,
    /// `Resting`'s poll request completed: so does this one's.
    Rested,
    /// The last wait was long, so the next one is expected to be: it
    /// starts as a poll request.
    Expected,
    /// With a poll request, as [`Expected`](Self::Expected) said.
    Watching,
    /// With a poll request, and the wait has been long. Its receive may
    /// still be in flight, being cancelled ([`Multi::armed`]).
    Resting,
}

impl Rest {
    /// A poll request is in the kernel.
    fn polls(self) -> bool {
        self >= Rest::Watching
    }

    /// The next arming is not simply a receive.
    fn pending(self) -> bool {
        matches!(self, Rest::Woken | Rest::Rested | Rest::Expected)
    }
}

/// What [`Uring::rest_long_waits`] knows of a receive's wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quiet {
    /// Data came, or the receive was armed, since the last look.
    No,
    /// Nothing came between the last look and now.
    Seen,
    /// It has waited for long and keeps its receive: too many wait (see
    /// [`Searches`]). Not asked again before something comes.
    Kept,
}

/// The looks for receives that have waited for long (see
/// [`Uring::rest_long_waits`]).
struct Looks {
    /// When the next one is due, on `observe::clock_ns`; 0 when none is.
    due: u64,
    /// The keys below this are still to be looked at: it takes several
    /// sleeps. 0 between two looks.
    ///
    /// From the last key down: the kernel finds the request to cancel
    /// sooner the later it was armed (see [`Searches`]), and connections
    /// that came in a row have theirs in that order.
    below: usize,
    /// It found a receive that the next one may put at rest.
    again: bool,
    /// The submission queue's tail when it began, moved on by what it
    /// submitted itself. With no look due, a different tail says that
    /// something was submitted since.
    tail: u32,
}

impl Looks {
    /// From one look to the next: a receive that brings nothing for this
    /// long, and for twice as long at most, goes to rest.
    #[cfg(not(test))]
    const EVERY: u64 = 15_000_000_000;
    #[cfg(test)]
    const EVERY: u64 = 50_000_000;
    /// Between two parts of one look.
    const PAUSE: u64 = 1_000_000;
    /// Receives put at rest in a part, at 4 to 7 us each, and operations
    /// looked at.
    const RESTS: usize = 16;
    const LOOKS: usize = 1024;
    /// A driver that never had this many operations at once does not look:
    /// all their receives together hold less than 80 KiB.
    const FROM: usize = 128;
}

/// A single-shot stream receive that waits for a whole pool buffer: the
/// key of its operation, or [`Starved::GONE`], and its socket.
#[derive(Clone, Copy)]
struct StarvedRecv {
    key: usize,
    fd: RawFd,
}

/// The single-shot stream receives that wait for a whole pool buffer,
/// longest first (see [`Uring::defer_recv`]).
///
/// A receive that leaves the queue early (its stream was dropped, or
/// `recv_into` stops it) is found through its sequence number, which its
/// operation keeps: the entry at the front has number `base`, the next
/// `base + 1`, and so on. Its entry stays as a gap until it reaches the
/// front, or until gaps outnumber the receives that wait.
#[derive(Default)]
struct Starved {
    queue: VecDeque<StarvedRecv>,
    /// The sequence number of the entry at the front (wraps).
    base: u32,
    /// Entries that are not gaps.
    live: usize,
}

impl Starved {
    /// The key of an entry whose receive left the queue.
    const GONE: usize = usize::MAX;

    /// Adds a receive at the back; returns its sequence number.
    fn push(&mut self, key: usize, fd: RawFd) -> u32 {
        let seq = self.base.wrapping_add(self.queue.len() as u32);
        self.queue.push_back(StarvedRecv { key, fd });
        self.live += 1;
        seq
    }

    /// Takes the receive that has waited longest.
    fn pop(&mut self) -> Option<StarvedRecv> {
        loop {
            let next = self.queue.pop_front()?;
            self.base = self.base.wrapping_add(1);
            if next.key != Self::GONE {
                self.live -= 1;
                return Some(next);
            }
        }
    }

    /// Takes the receive with sequence number `seq` out of the queue.
    /// Returns `true` when the gaps it leaves are worth closing
    /// ([`Uring::close_gaps`]).
    fn remove(&mut self, seq: u32, key: usize) -> bool {
        let at = seq.wrapping_sub(self.base) as usize;
        match self.queue.get_mut(at) {
            Some(entry) if entry.key == key => entry.key = Self::GONE,
            _ => {
                debug_assert!(false, "giong: a waiting receive is not in the queue");
                return false;
            }
        }
        self.live -= 1;
        while matches!(self.queue.front(), Some(e) if e.key == Self::GONE) {
            self.queue.pop_front();
            self.base = self.base.wrapping_add(1);
        }
        self.queue.len() > 2 * self.live + 64
    }
}

enum OpState {
    /// A single-shot operation, the generation in its `user_data` when
    /// it was submitted with a linked timeout or waits for room (zero
    /// otherwise; see [`LINKED`] and [`ROOM`]), and the submission queue's
    /// tail right after its SQE was pushed, by which [`Uring::cancel_op`]
    /// finds an SQE the kernel has not taken yet. (A wait for room has its
    /// descriptor there: its cancel goes out behind its request.)
    Single(Lifecycle, u32, u32),
    Multi(Multi),
}

pub(crate) struct Uring {
    ring: Ring,
    /// Kernel bugs worked around while setting the ring up.
    workarounds: Vec<KernelWorkaround>,
    ops: Slab<OpState>,
    /// SQEs pushed whose final CQE has not been seen yet.
    inflight: usize,
    /// Batched closes whose CQE has not been seen yet.
    pending_closes: usize,
    pool: Rc<BufPool>,
    /// Multishot receives to pause once the current batch is dispatched.
    to_pause: Vec<usize>,
    /// What the current batch of completions leaves to do once it is
    /// through: [`STARVED`], [`KEPT_BACK`].
    after_batch: u8,
    /// Single-shot stream receives that wait for a whole pool buffer (see
    /// [`Uring::defer_recv`]).
    starved_recvs: Starved,
    /// The turn in which a receive last found the ring of whole buffers
    /// empty.
    whole_dry: u64,
    /// Tests: single-shot stream receives that came back without a buffer,
    /// that waited in `starved_recvs`, and that were submitted from there.
    #[cfg(test)]
    starved_counts: [u64; 3],
    /// Whether the worker is saturated (see [`Uring::recv_once`]).
    saturation: Saturation,
    /// The worker may be getting busy: the saturation score is above zero,
    /// or the last park brought a batch of completions. Only then does a
    /// park look for waiting work (see [`Uring::note_busy`]).
    watch: bool,
    /// Stream receives are armed single-shot (see [`Uring::recv_once`]):
    /// saturated, or `GIONG_RECV_MODE=single`.
    once_now: bool,
    recv_mode: RecvMode,
    /// Single-shot stream receives completed since the saturation score was
    /// last updated, and how many of them in the park that submitted them
    /// (see [`Uring::note_busy`]).
    once_done: u32,
    once_inline: u32,
    /// The wakers of the receives of this batch that found their data when
    /// they were submitted, kept back until the batch is through
    /// ([`KEPT_BACK`]).
    inline_wakes: Vec<KeptWaker>,
    /// Operations submitted with a linked timeout for the park of turn
    /// `links_turn`: what `drain_deferred` allows for.
    links_sent: u32,
    links_turn: u64,
    /// The submission tail when the last batch of completions was through:
    /// a single operation with a later mark was submitted since, by the
    /// visit to the kernel that brought the next batch.
    entered_from: u32,
    /// Receive completions that brought data since the last park (see
    /// [`Uring::note_busy`]).
    recv_reaped: u32,
    /// Tests: holds the saturation on or off whatever the load.
    #[cfg(test)]
    force_saturation: Option<bool>,
    /// Tests: stream receives armed multishot, armed single-shot, and
    /// multishot ones ended to switch (`settle_recv`).
    #[cfg(test)]
    recv_counts: [u64; 3],
    /// Queued receive completions that hold a piece of a pool buffer.
    pooled_queued: usize,
    /// [`recv_backlog_limit`] of the pool.
    recv_limit: usize,
    /// Received bytes moved out of the pool to the heap.
    recv_copied: u64,
    /// Bytes of received data that wait on the heap for their readers
    /// (`Queued::Heap`).
    heap_queued: usize,
    /// While set, stream receives take one buffer per arm: see
    /// [`Uring::check_heap`].
    heap_pressure: bool,
    /// Counts the event loop's turns (calls to `park`). Tasks run between
    /// two turns, so data that arrived in an earlier turn than the current
    /// one has been in front of its reader at least once. What is stamped
    /// with a turn ([`Queued::Piece`], [`Multi::armed_turn`]) keeps its low
    /// 32 bits.
    turn: u64,
    /// The turn of the last scan [`evacuate`](Self::evacuate) made.
    evacuated: u64,
    /// Tests: how often [`evacuate`](Self::evacuate) was asked to scan,
    /// and how often it did.
    #[cfg(test)]
    evacuations: [u64; 2],
    /// io_uring features this ring uses.
    features: Vec<IoUringFeature>,
    /// The ring's index in this thread's registered ring table, with
    /// [`IoUringFeature::RegisteredRing`].
    registered_ring: Option<u32>,
    /// The flags of an enter that asks for completions (see
    /// [`getevents_flags`]).
    getevents: u32,
    /// The ring runs an operation's task work whenever the kernel likes
    /// (no `IORING_SETUP_DEFER_TASKRUN`: Linux 6.0), not only inside an
    /// `io_uring_enter` that has first taken the queued SQEs. A cancel that
    /// waits in the queue then comes too late for what arrives meanwhile,
    /// so [`cancel_op`](Self::cancel_op) hands it to the kernel at once.
    cancels_at_once: bool,
    /// Streams that wait a long time rest (see [`Uring::rest_multi`]): not
    /// on a kernel that can lose a poll request.
    rests: bool,
    /// What it may cost to put them at rest.
    searches: Searches,
    /// When to look for them.
    looks: Looks,
    /// Streams whose next arming is not simply a receive
    /// ([`Rest::pending`]).
    rested: usize,
    /// The smallest send that goes out without a copy, with
    /// [`IoUringFeature::ZeroCopySend`].
    zero_copy_min: Option<usize>,
    /// The kernel takes a destination address with `IORING_OP_SEND`
    /// (Linux 6.1), so datagrams to an address need no message header.
    send_to: bool,
    /// Resources of cancelled operations, handed to the event loop to drop
    /// outside of the driver borrow.
    graveyard: Vec<Box<dyn Any>>,
    /// The timespecs of linked timeouts, used in turn (`link_next`),
    /// allocated on the first linked timeout. The kernel copies a timespec
    /// while it takes the SQE, inside an `io_uring_enter`; a slot is reused
    /// only once that has happened for certain (see `submit_op_linked`).
    /// `ring`, declared first, is dropped before them.
    link_ts: Box<[uring::Timespec]>,
    /// The slot of `link_ts` the next linked timeout takes.
    link_next: usize,
    /// The generation of the last linked operation (see [`LINKED`]).
    link_gen: u32,
    /// [`IoUringFeature::LinkedDeadlines`] is in use.
    link_deadlines: bool,
    /// The kernel can take stream receives as bundles the way giong reads
    /// them (see [`has_recv_bundles`]).
    bundles_supported: bool,
    /// [`IoUringFeature::RecvBundles`] is in use: asked for, and supported.
    recv_bundles: bool,
    wake_fd: RawFd,
    /// Owns `wake_fd`; other threads ring it through [`Uring::waker`].
    wake: std::sync::Arc<crate::sys::Bell>,
    wake_buf: Box<u64>,
    wake_armed: bool,
    closing: bool,
    /// [`Ring::sq_pushed`] after the last SQE that a send made at once must
    /// not overtake: anything but a receive (see [`submits_later`]).
    ordered_mark: u32,
    /// Busy polls that left queued receives for the next `io_uring_enter`
    /// since the last one (see [`Uring::defer_receives`]).
    poll_deferred: u32,
}

/// The most busy polls in a row that leave queued receives for the next
/// `io_uring_enter` (see `Uring::defer_receives`): a request that a task
/// hands to another (a client's command to its writer task, a reply to its
/// caller) takes a batch of tasks per hop, and a worker whose run queue
/// never empties still arms its receives every few batches.
const DEFER_POLLS_MAX: u32 = 4;

/// `true` for the operations a busy poll may leave in the submission queue
/// for the next `io_uring_enter`, and that a send made at once may overtake:
/// receives, single-shot and multishot. Data that arrives meanwhile waits in
/// the socket, and the receive takes it when the kernel takes the SQE. Every
/// other operation (sends, cancels, closes, connects, file I/O) keeps its
/// place: a cancel of a receive on the socket a datagram goes out on must
/// reach the kernel before the datagram (see `Driver::try_send_to`).
#[inline(always)]
fn submits_later(opcode: u8) -> bool {
    matches!(opcode, uring::op::RECV | uring::op::RECVMSG)
}

/// `true` if stream receives can take buffer bundles from the packed ring
/// the way giong reads them: the kernel has `IORING_RECVSEND_BUNDLE` (6.10)
/// and commits a packed ring's buffers on every path of a bundle, retries
/// included, which it does from Linux 6.18 ("io_uring/net: commit partial
/// buffers on retry"; earlier kernels could leave the ring and giong's count
/// of it apart). A probe cannot see the second, hence the version.
///
/// No receive may ever carry `MSG_WAITALL` without a gate on the kernel
/// version of its own. With that flag a stream receive that got part of
/// what it asked for is retried inside the kernel (`io_net_retry` in
/// `io_uring/net.c`), and the retry of a receive that took its buffer
/// from a provided ring is the path of CVE-2026-99264 (a receive retried
/// on a buffer group shared with others; fixed in Linux 6.12.115, 6.18.60
/// and 7.2.14), so "6.18 and newer" here would no longer be enough. Giong
/// passes no flags on any receive that selects a buffer, and the kernel
/// refuses `MSG_WAITALL` on a multishot one; `tests/bundles.rs` fails if
/// the flag appears in this crate's code.
fn has_recv_bundles(ring: &Ring) -> bool {
    ring.params().features() & uring::feat::RECVSEND_BUNDLE != 0
        && kernel_version(&kernel_release()).is_some_and(|v| v >= (6, 18))
}

/// The io_uring setup tiers, best first. `build_ring` starts at the first tier
/// the kernel accepts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum RingTier {
    /// Kernel >= 6.1: `SINGLE_ISSUER` + `DEFER_TASKRUN`.
    Defer,
    /// Kernel 5.19 / 6.0: `COOP_TASKRUN`.
    Coop,
    /// No task-run flags at all.
    Basic,
}

/// Test hook: `GIONG_RING_TIER=coop|basic` skips the better tiers, so the
/// fallback paths meant for older kernels can be exercised on a new one
/// (`scripts/check.sh fallback`). Unset or unrecognised means "best available".
fn first_tier() -> RingTier {
    match std::env::var("GIONG_RING_TIER").as_deref() {
        Ok("coop") => RingTier::Coop,
        Ok("basic") => RingTier::Basic,
        _ => RingTier::Defer,
    }
}

/// Whether a kernel runs a linked timeout that fired while the worker was
/// away before a wake-up that came after it, on a ring with
/// `IORING_SETUP_DEFER_TASKRUN` (the worker's ring from Linux 6.1 on), where
/// both wait as task work until the worker next enters the kernel. Linux
/// 6.1 runs them the other way round: a read whose deadline passed while
/// the worker was busy then takes data that arrived after it (and its
/// timeout reports `ENOENT`), which is what linking the deadline is there
/// to prevent (`bench/results/task-scopes/linux-6.1`). Ubuntu's 6.8, 6.12
/// and 6.18 were seen to keep the order; 6.2 to 6.7 were not tested, so
/// they go without, as 6.1 does. Decided by version rather than by a
/// probe, which would cost every process's start.
fn defer_keeps_link_order(version: (u32, u32)) -> bool {
    version >= (6, 8)
}

/// The timespec slots for linked timeouts, for a submission queue of
/// `sq_capacity` entries.
///
/// Each linked operation pushes two SQEs (the operation and its timeout)
/// after `make_room(2)`, and the kernel consumes SQEs in order, copying a
/// timespec as it takes it (no SQPOLL here: only inside `io_uring_enter`).
/// When slot `i` comes round again, `k - 1` linked operations, that is
/// `2k - 2` SQEs, were pushed after the timeout that last used it, and at
/// most `sq_capacity - 2` SQEs are unconsumed. Were that timeout still in
/// the queue, so would be the `2k - 2` after it: `2k - 1` in all, which is
/// more than `sq_capacity - 2` with `k = sq_capacity / 2 + 1` slots. So
/// the kernel has read it. (A `Vec` refilled when the queue was seen empty
/// grew for ever in a busy worker, where it rarely is.)
fn link_slots(sq_capacity: usize) -> Box<[uring::Timespec]> {
    vec![uring::Timespec::default(); sq_capacity / 2 + 1].into_boxed_slice()
}

fn build_ring(entries: u32, disabled: bool) -> io::Result<Ring> {
    build_ring_from(entries, first_tier(), disabled)
        .map_err(explain_setup_error)
        .map_err(|e| explain_out_of_memory(e, "rings"))
}

/// Builds the worker's ring under `sandbox` (see [`crate::sandbox`]): an
/// enforcing sandbox gets a ring created disabled, restricted, then
/// enabled. Returns the ring and the sandbox's report lines for it.
fn build_sandboxed_ring(
    entries: u32,
    sandbox: Option<&Sandbox>,
) -> io::Result<(Ring, Vec<LayerReport>)> {
    let restrict = sandbox.filter(|s| s.mode() != sandbox::Mode::Audit);
    let ring = build_ring(entries, restrict.is_some())?;
    let lines = match (sandbox, restrict) {
        (_, Some(s)) => sandbox::linux::restrict_ring(ring.as_raw_fd(), s.file_access())?,
        (Some(s), None) => vec![sandbox::no_ring(s)],
        (None, None) => Vec::new(),
    };
    Ok((ring, lines))
}

/// `io_uring_setup` fails with `EPERM` when a seccomp profile blocks it (as
/// Docker's default profile does) or the `kernel.io_uring_disabled` sysctl
/// forbids it, with `ENOSYS` where the kernel or a sandbox such as gVisor
/// does not provide it, and with `EINVAL` where a sandbox provides only part
/// of it. The bare errno says none of that, so say it here.
fn explain_setup_error(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        // The kernel's kind (PermissionDenied or Unsupported) is kept.
        Some(libc::EPERM | libc::EACCES | libc::ENOSYS) => io::Error::new(
            e.kind(),
            Error::new(
                Code::IoUringUnavailable,
                format!("giong needs io_uring, which is not available here ({e})"),
                "allow io_uring for this process, or let giong use its epoll driver by not \
                 asking for io_uring (Builder::driver, GIONG_DRIVER). Docker's default seccomp \
                 profile blocks io_uring, sandboxes such as gVisor do not have it, and the \
                 kernel.io_uring_disabled sysctl turns it off; docs/DEPLOYMENT.md shows how to \
                 allow it in Docker and Kubernetes.",
            )
            .with_source(e),
        ),
        // Linux takes the flags and sizes of the last attempt from 5.6 on, so
        // `EINVAL` comes from an io_uring that only imitates Linux's, such as
        // gVisor's (`runsc --iouring`), which takes no setup flags at all.
        Some(libc::EINVAL) => io::Error::new(
            e.kind(),
            Error::new(
                Code::IoUringUnavailable,
                format!(
                    "giong needs io_uring, and the io_uring here refused to set up a ring \
                     ({e}): it is not Linux's, or only part of it, as in gVisor"
                ),
                "let giong use its epoll driver by not asking for io_uring (Builder::driver, \
                 GIONG_DRIVER), or run on Linux 6.0 or newer outside such a sandbox; \
                 docs/DEPLOYMENT.md lists the places without a full io_uring.",
            )
            .with_source(e),
        ),
        _ => e,
    }
}

/// Linux 6.14 to 7.2 count the memory of every io_uring ring (the
/// submission and completion queues, and each buffer ring) against the
/// locked-memory limit, `RLIMIT_MEMLOCK`, summed over all of the user's
/// processes, unless the process has `CAP_IPC_LOCK`; 7.3 stopped, and so
/// did 6.18 from 6.18.58. Once the limit is used up, setting up a ring
/// fails with a bare `ENOMEM`, which reads as "out of memory" on a machine
/// with plenty of it; with a default limit of 8 MiB that happens at about
/// fifty workers. Say what it is here.
///
/// `what` names the memory: "rings" or "buffer ring". Other errors, and an
/// `ENOMEM` where no such limit applies, pass through.
fn explain_out_of_memory(e: io::Error, what: &str) -> io::Error {
    if e.raw_os_error() != Some(libc::ENOMEM) {
        return e;
    }
    match locked_memory_limit() {
        Some(limit) => locked_memory_error(e, what, limit),
        None => e,
    }
}

/// The locked-memory limit that io_uring's memory counts against, in bytes:
/// the soft `RLIMIT_MEMLOCK`, unless it is unlimited or this thread has
/// `CAP_IPC_LOCK`, which lifts it.
fn locked_memory_limit() -> Option<u64> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` fills the struct it is given, which is of its type.
    if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut lim) } != 0
        || lim.rlim_cur == libc::RLIM_INFINITY
        || may_lock_any_memory()
    {
        return None;
    }
    Some(lim.rlim_cur)
}

/// `true` if this thread has `CAP_IPC_LOCK` in the initial user namespace,
/// which is where the kernel looks: root in a user namespace of its own (a
/// rootless container) has it only there, and is held to the limit.
fn may_lock_any_memory() -> bool {
    const CAP_IPC_LOCK: u32 = 14;
    let initial_namespace = std::fs::read_to_string("/proc/self/uid_map")
        .is_ok_and(|m| m.split_whitespace().eq(["0", "0", "4294967295"]));
    let capable = std::fs::read_to_string("/proc/thread-self/status").is_ok_and(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("CapEff:"))
            .and_then(|caps| u64::from_str_radix(caps.trim(), 16).ok())
            .is_some_and(|caps| caps & (1 << CAP_IPC_LOCK) != 0)
    });
    initial_namespace && capable
}

/// The error for an `ENOMEM` that the locked-memory limit, `limit` bytes,
/// is the likely cause of.
fn locked_memory_error(e: io::Error, what: &str, limit: u64) -> io::Error {
    io::Error::new(
        e.kind(),
        Error::new(
            Code::LockedMemoryLimit,
            format!(
                "io_uring could not lock memory for its {what}, because the locked-memory \
                 limit (RLIMIT_MEMLOCK, {}) is used up ({e})",
                bytes(limit)
            ),
            "raise the limit for this service: LimitMEMLOCK=infinity in its systemd unit, \
             --ulimit memlock=-1 with docker run, ulimit -l unlimited in a shell, or give it \
             CAP_IPC_LOCK, which lifts the limit. Linux 6.14 to 7.2 count every io_uring \
             against it, summed over all processes of the same user: a giong worker locks \
             about 150 KiB with the default settings, more with a larger \
             Builder::ring_entries or Builder::recv_buffers. Without \
             .driver(DriverKind::IoUring) or GIONG_DRIVER=io_uring, giong runs such a worker \
             on its epoll driver instead; docs/DEPLOYMENT.md shows how to raise the limit.",
        )
        .with_source(e),
    )
}

/// `n` bytes as people write them: `8 MiB`, `64 KiB`, `1000 bytes`.
fn bytes(n: u64) -> String {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    match n {
        0 => "0 bytes".into(),
        n if n % GIB == 0 => format!("{} GiB", n / GIB),
        n if n % MIB == 0 => format!("{} MiB", n / MIB),
        n if n % KIB == 0 => format!("{} KiB", n / KIB),
        n => format!("{n} bytes"),
    }
}

/// `disabled`: create the ring with `IORING_SETUP_R_DISABLED`, for the
/// sandbox to restrict before it enables it.
fn build_ring_from(entries: u32, first: RingTier, disabled: bool) -> io::Result<Ring> {
    use uring::setup;
    let cq = entries.saturating_mul(4);
    let common = setup::CQSIZE | setup::CLAMP | if disabled { setup::R_DISABLED } else { 0 };

    // Preferred (kernel >= 6.1): completions are only processed when *we* enter
    // the kernel, on this thread — no IPIs, no surprise task work, best batching.
    if first <= RingTier::Defer {
        let flags = setup::SINGLE_ISSUER
            | setup::DEFER_TASKRUN
            | setup::TASKRUN_FLAG
            | setup::SUBMIT_ALL
            | common;
        if let Ok(ring) = Ring::new(entries, flags, cq) {
            return Ok(ring);
        }
    }

    // Kernel 5.19 / 6.0.
    if first <= RingTier::Coop {
        let flags = setup::COOP_TASKRUN | setup::TASKRUN_FLAG | setup::SUBMIT_ALL | common;
        if let Ok(ring) = Ring::new(entries, flags, cq) {
            return Ok(ring);
        }
    }

    Ring::new(entries, common, cq)
}

/// `IORING_CQE_F_MORE`: more completions of this operation follow.
const F_MORE: u32 = 1 << 1;
/// `IORING_CQE_F_NOTIF`: the notification of a zero-copy send, which says
/// the kernel no longer reads its buffer.
const F_NOTIF: u32 = 1 << 3;
/// `IORING_SEND_ZC_REPORT_USAGE`: the notification says whether the kernel
/// copied the data after all, in [`NOTIF_COPIED`] (Linux 6.2).
const SEND_ZC_REPORT_USAGE: u16 = 1 << 3;
/// `IORING_NOTIF_USAGE_ZC_COPIED`, in the result of a notification.
const NOTIF_COPIED: u32 = 1 << 31;

/// The single-shot operation in a slab entry, if it holds one. The driver's
/// slab holds [`OpState`]s; the Kani proofs use a slab of bare
/// [`Lifecycle`]s, whose drop code the model checker can follow (an
/// `OpState`'s includes a multishot queue's, which it cannot bound).
trait SingleSlot {
    type Left: Leftover;
    fn lifecycle(&mut self) -> Option<&mut Lifecycle<Self::Left>>;
}

impl SingleSlot for OpState {
    type Left = Box<dyn Any>;
    fn lifecycle(&mut self) -> Option<&mut Lifecycle> {
        match self {
            OpState::Single(lc, ..) => Some(lc),
            OpState::Multi(_) => None,
        }
    }
}

#[cfg(kani)]
impl<D: Leftover> SingleSlot for Lifecycle<D> {
    type Left = D;
    fn lifecycle(&mut self) -> Option<&mut Lifecycle<D>> {
        Some(self)
    }
}

/// [`Uring::poll_op`], on the slab alone (so that the Kani proofs can run
/// it without a ring).
fn poll_single<S: SingleSlot>(
    ops: &mut Slab<S>,
    key: usize,
    waker: &Waker,
    hold: &mut Option<Box<ZeroCopyHold>>,
) -> Poll<(i32, u32)> {
    match ops.get_mut(key).and_then(S::lifecycle) {
        Some(Lifecycle::Done(res, flags)) => {
            let out = (*res, *flags);
            ops.remove(key);
            Poll::Ready(out)
        }
        // A failed send waits for its notification, which comes at once
        // (the kernel has nothing to read), so that the caller keeps its
        // hold and can send the same bytes again (see `Op`).
        Some(lc @ Lifecycle::Sent(..))
            if hold.is_some() && matches!(*lc, Lifecycle::Sent(_, res, _) if res >= 0) =>
        {
            let Lifecycle::Sent(_, res, flags) = *lc else {
                unreachable!()
            };
            *lc = Lifecycle::Ignored {
                data: hold.take().map(S::Left::from_hold),
                closes_result: false,
            };
            Poll::Ready((res, flags))
        }
        Some(Lifecycle::Waiting(w) | Lifecycle::Sent(w, ..)) => {
            if !w.wakes_same(waker) {
                *w = KeptWaker::new(waker);
            }
            Poll::Pending
        }
        _ => panic!("giong: operation polled in an invalid state"),
    }
}

/// What [`Uring::cancel_op`] still has to submit.
#[derive(Debug, PartialEq, Eq)]
enum AfterCancel {
    /// The operation is in flight: ask the kernel to cancel it.
    Cancel,
    /// An open that finished before its future was dropped: close the
    /// descriptor nobody will take.
    Close(RawFd),
    Nothing,
}

/// [`Uring::cancel_op`], on the slab alone (so that the Kani proofs can run
/// it without a ring).
fn cancel_single<S: SingleSlot>(
    ops: &mut Slab<S>,
    key: usize,
    data: Option<S::Left>,
    closes_result: bool,
    graveyard: &mut Vec<S::Left>,
) -> AfterCancel {
    match ops.get_mut(key).and_then(S::lifecycle) {
        Some(lc @ Lifecycle::Waiting(_)) => {
            *lc = Lifecycle::Ignored {
                data,
                closes_result,
            };
            AfterCancel::Cancel
        }
        Some(lc @ Lifecycle::Sent(..)) => {
            // Sent: nothing to cancel, but the kernel may still read the
            // buffer until the notification.
            *lc = Lifecycle::Ignored {
                data,
                closes_result: false,
            };
            AfterCancel::Nothing
        }
        Some(&mut Lifecycle::Done(res, _)) => {
            ops.remove(key);
            // Completed: the kernel no longer references the resources.
            if let Some(data) = data {
                graveyard.push(data);
            }
            // An open that finished before its future was dropped.
            if closes_result && res >= 0 {
                AfterCancel::Close(res)
            } else {
                AfterCancel::Nothing
            }
        }
        _ => {
            // Unknown state: never free memory the kernel might still use.
            mem::forget(data);
            AfterCancel::Nothing
        }
    }
}

/// The flags to submit a send with `flags` with: always `MSG_DONTWAIT`.
///
/// Without it the ring polls the socket by itself, and for a peer that has
/// closed its sending side that ends at once each time ([`Uring::submit_room`]).
/// After 128 times the send goes to a kernel thread, which it keeps until
/// there is room: one thread for each such connection, and they count among
/// the process's threads. So a send that finds no room comes back, and
/// [`Op`](crate::op::Op) waits before it goes again.
///
/// Not for [`Io::SendTo`]: a UDP socket has no peer that closes its side, so
/// the ring's own wait is right for it.
#[inline(always)]
fn send_flags(flags: u32) -> u32 {
    flags & !REFUSALS | libc::MSG_DONTWAIT as u32
}

/// The SQE for a single-shot operation. `zero_copy` says whether the ring
/// uses [`IoUringFeature::ZeroCopySend`].
fn sqe_for(io: &Io, zero_copy: bool) -> Sqe {
    let cwd = libc::AT_FDCWD;
    match *io {
        Io::Connect { fd, addr, len, .. } => Sqe::connect(fd, addr, len),
        Io::Recv { fd, buf, len, .. } => Sqe::recv(fd, buf, len),
        Io::Send {
            fd,
            buf,
            len,
            flags,
            zero_copy: true,
        } if zero_copy => Sqe::send_zc(
            fd,
            buf,
            len,
            send_flags(flags as u32) as i32,
            SEND_ZC_REPORT_USAGE,
        ),
        Io::Send {
            fd,
            buf,
            len,
            flags,
            ..
        } => Sqe::send(fd, buf, len, send_flags(flags as u32) as i32),
        Io::Writable { fd } => Sqe::poll_add(fd, libc::POLLOUT as u32),
        Io::SendMsg {
            fd,
            msg,
            flags,
            zero_copy: true,
        } if zero_copy => Sqe::sendmsg_zc(fd, msg, send_flags(flags), SEND_ZC_REPORT_USAGE),
        Io::SendMsg { fd, msg, flags, .. } => Sqe::sendmsg(fd, msg, send_flags(flags)),
        Io::SendTo {
            fd,
            buf,
            len,
            addr,
            addr_len,
        } => Sqe::send(fd, buf, len, libc::MSG_NOSIGNAL).dest(addr, addr_len),
        Io::RecvMsg { fd, msg, flags } => Sqe::recvmsg(fd, msg, flags as u32),
        Io::Readable { fd, .. } => Sqe::poll_add(fd, libc::POLLIN as u32),
        Io::ReadReady { fd, buf, len } => Sqe::read(fd, buf, len, 0),
        Io::Read {
            fd,
            buf,
            len,
            offset,
        } => Sqe::read(fd, buf, len, offset),
        Io::Write {
            fd,
            buf,
            len,
            offset,
        } => Sqe::write(fd, buf, len, offset),
        Io::OpenAt { path, flags, mode } => Sqe::openat(cwd, path, flags, mode),
        Io::Probe {
            kind,
            path,
            flags,
            in_worker,
        } => {
            let sqe = match kind {
                ProbeKind::Open => Sqe::openat(cwd, path, flags, 0),
                ProbeKind::Socket => {
                    Sqe::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
                }
            };
            if in_worker {
                sqe.flags(sqe_flags::ASYNC)
            } else {
                sqe
            }
        }
        #[cfg(giong_libkqueue)]
        Io::Blocking { .. } => unreachable!("only the kqueue driver runs jobs"),
        // `sys::OpenHow` is the kernel's `open_how`: three `u64`s.
        Io::OpenBeneath { dir, path, how } => Sqe::openat2(dir, path, how.cast()),
        #[cfg(test)]
        Io::Close { fd } if tests::CLOSE_ASYNC.load(std::sync::atomic::Ordering::Relaxed) => {
            // Handed to a kernel worker thread, as some filesystems do,
            // where a cancellation can still catch it.
            Sqe::close(fd).flags(sqe_flags::ASYNC)
        }
        Io::Close { fd } => Sqe::close(fd),
        Io::Statx {
            dir,
            path,
            flags,
            mask,
            out,
        } => Sqe::statx(dir, path, flags, mask, out.cast()),
        Io::Fsync { fd, datasync } => Sqe::fsync(fd, datasync),
        Io::Fallocate { fd, offset, len } => Sqe::fallocate(fd, offset, len),
        Io::UnlinkAt { dir, path, flags } => Sqe::unlinkat(dir, path, flags),
        Io::MkDirAt { dir, path, mode } => Sqe::mkdirat(dir, path, mode),
        Io::RenameAt {
            from_dir,
            from,
            to_dir,
            to,
        } => Sqe::renameat(from_dir, from, to_dir, to),
    }
}

/// `IORING_REGISTER_PBUF_RING` and `IORING_UNREGISTER_PBUF_RING`.
const REGISTER_PBUF_RING: libc::c_uint = 22;
const UNREGISTER_PBUF_RING: libc::c_uint = 23;

/// `struct io_uring_buf_reg`, the argument of both. The `io-uring` crate
/// always zeroes `resv`, which the kernels in [`registers_with_reserved_bits`]
/// refuse, so giong fills it in itself.
#[repr(C)]
#[derive(Default)]
struct BufReg {
    ring_addr: u64,
    ring_entries: u32,
    bgid: u16,
    flags: u16,
    resv: [u64; 3],
}

const _: () = assert!(mem::size_of::<BufReg>() == 40);

/// `io_uring_register(2)` with a [`BufReg`].
fn register_pbuf(ring_fd: RawFd, opcode: libc::c_uint, reg: &BufReg) -> io::Result<()> {
    // SAFETY: `reg` is a valid `io_uring_buf_reg`, which the kernel copies
    // before the call returns; one argument, as both opcodes require.
    let res = unsafe {
        libc::syscall(
            libc::SYS_io_uring_register,
            ring_fd,
            opcode,
            reg as *const BufReg,
            1,
        )
    };
    if res < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `true` if this kernel refuses buffer-ring requests whose reserved fields
/// are zero and accepts them when they are not: the inverse of what every
/// correct kernel does (see [`KernelWorkaround::BufferRingReservedCheck`]).
///
/// It asks the kernel to unregister a buffer group that does not exist,
/// once with zeroed reserved fields and once with one set. A correct kernel
/// answers `ENOENT` to the first (nothing to unregister), and kernels without
/// buffer rings answer `EINVAL` to both. Only a kernel with the inverted
/// check answers `EINVAL`, then `ENOENT`. Neither call changes anything.
fn registers_with_reserved_bits(ring_fd: RawFd) -> bool {
    let probe = |resv: u64| {
        let reg = BufReg {
            // Not registered: giong uses groups 0 and 1 only, and
            // registering group 0 has just failed.
            bgid: u16::MAX,
            resv: [resv, 0, 0],
            ..BufReg::default()
        };
        register_pbuf(ring_fd, UNREGISTER_PBUF_RING, &reg)
            .err()
            .and_then(|e| e.raw_os_error())
    };
    probe(0) == Some(libc::EINVAL) && probe(1) == Some(libc::ENOENT)
}

/// Registers the pool's whole-buffer ring as buffer group 0, working around
/// the kernel bugs that stand in the way. Returns the workarounds it needed.
///
/// # Safety
///
/// The pool's ring memory must stay alive, at the same address, for as long
/// as `ring`: the kernel keeps it pinned and reads it.
unsafe fn register_buf_ring(ring: &Ring, pool: &BufPool) -> io::Result<Vec<KernelWorkaround>> {
    let fd = ring.as_raw_fd();
    let mut reg = BufReg {
        ring_addr: pool.ring_addr(RingId::Whole),
        ring_entries: u32::from(pool.count()),
        bgid: RingId::Whole.group(),
        ..BufReg::default()
    };
    let err = match register_pbuf(fd, REGISTER_PBUF_RING, &reg) {
        Ok(()) => return Ok(Vec::new()),
        Err(e) => e,
    };
    if err.raw_os_error() == Some(libc::EINVAL) && registers_with_reserved_bits(fd) {
        // The reserved fields mean nothing to these kernels beyond the
        // inverted check; any non-zero value gets past it.
        reg.resv[0] = 1;
        if register_pbuf(fd, REGISTER_PBUF_RING, &reg).is_ok() {
            return Ok(vec![KernelWorkaround::BufferRingReservedCheck]);
        }
    }
    let err = explain_out_of_memory(err, "buffer ring");
    if crate::error::code(&err).is_some() {
        return Err(err);
    }
    Err(buffer_ring_error(&kernel_release(), err))
}

/// `IOU_PBUF_RING_INC`: the kernel fills ring buffers piece by piece
/// (Linux 6.12).
const PBUF_RING_INC: u16 = 2;

/// Registers the pool's packed ring as buffer group 1 if the kernel can fill
/// buffers piece by piece (Linux 6.12 and newer). `false` if it cannot, and
/// streams then share the whole-buffer ring with datagrams.
///
/// # Safety
///
/// As for [`register_buf_ring`].
unsafe fn register_packed_ring(
    ring: &Ring,
    pool: &BufPool,
    workarounds: &[KernelWorkaround],
) -> bool {
    let mut reg = BufReg {
        ring_addr: pool.ring_addr(RingId::Packed),
        ring_entries: u32::from(pool.count()),
        bgid: RingId::Packed.group(),
        flags: PBUF_RING_INC,
        ..BufReg::default()
    };
    if workarounds.contains(&KernelWorkaround::BufferRingReservedCheck) {
        reg.resv[0] = 1;
    }
    // Older kernels refuse the flag with EINVAL.
    register_pbuf(ring.as_raw_fd(), REGISTER_PBUF_RING, &reg).is_ok()
}

/// `true` if the kernel sends without a copy the way giong asks it to: with
/// `IORING_OP_SEND_ZC` and `IORING_OP_SENDMSG_ZC`, whose notifications say
/// whether the data was copied after all (`IORING_SEND_ZC_REPORT_USAGE`,
/// Linux 6.2; a probe cannot see flags, hence the version).
fn has_zero_copy_send(ring: &Ring) -> bool {
    kernel_version(&kernel_release()).is_some_and(|v| v >= (6, 2))
        && ring.supports(&[uring::op::SEND_ZC, uring::op::SENDMSG_ZC])
}

/// `IORING_REGISTER_RING_FDS` and `IORING_UNREGISTER_RING_FDS`.
const REGISTER_RING_FDS: libc::c_uint = 20;
const UNREGISTER_RING_FDS: libc::c_uint = 21;
/// `IORING_ENTER_GETEVENTS`, `IORING_ENTER_EXT_ARG`,
/// `IORING_ENTER_REGISTERED_RING` and `IORING_ENTER_NO_IOWAIT`.
const ENTER_GETEVENTS: u32 = 1 << 0;
const ENTER_EXT_ARG: u32 = 1 << 3;
const ENTER_REGISTERED_RING: u32 = 1 << 4;
const ENTER_NO_IOWAIT: u32 = 1 << 7;

/// The flags of an `io_uring_enter` that asks for completions.
///
/// A thread that sleeps in `io_uring_enter` with requests pending is counted
/// as waiting for I/O, and a worker always has requests pending (its wake-up
/// read, its accepts and receives): the kernel then reports every idle
/// worker's CPU as 100% `iowait` and 0% idle, in `/proc/stat` and in every
/// tool that reads it, and keeps that CPU's frequency raised for I/O that is
/// not coming. A worker waiting for a client is idle, not waiting for a
/// disk: where the kernel can be told so (Linux 6.15,
/// `IORING_FEAT_NO_IOWAIT`), giong tells it.
///
/// Test and benchmark hook: `GIONG_IOWAIT=on` leaves the kernel's default,
/// to compare the two on one machine.
fn getevents_flags(features: u32) -> u32 {
    let kept = matches!(std::env::var("GIONG_IOWAIT").as_deref(), Ok("on"));
    if features & uring::feat::NO_IOWAIT != 0 && !kept {
        ENTER_GETEVENTS | ENTER_NO_IOWAIT
    } else {
        ENTER_GETEVENTS
    }
}

/// `struct io_uring_rsrc_update`, the argument of both.
#[repr(C)]
struct RsrcUpdate {
    offset: u32,
    resv: u32,
    data: u64,
}

/// `struct io_uring_getevents_arg`, for a wait with a timeout.
#[repr(C)]
struct GeteventsArg {
    sigmask: u64,
    sigmask_sz: u32,
    min_wait_usec: u32,
    ts: u64,
}

/// `struct __kernel_timespec`.
#[repr(C)]
struct KernelTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

/// Puts `ring` in this thread's registered ring table, returning its index
/// there, or `None` where the kernel cannot (before 5.18, or the table is
/// full: it holds 16 rings per thread).
///
/// The table belongs to the thread, so the ring must be entered from this
/// thread only (which `SINGLE_ISSUER` asks anyway) and taken out of it on
/// this thread ([`unregister_ring_fd`]).
fn register_ring_fd(ring: &Ring) -> Option<u32> {
    let mut up = RsrcUpdate {
        // Any free index.
        offset: u32::MAX,
        resv: 0,
        data: ring.as_raw_fd() as u64,
    };
    // SAFETY: the argument is one `io_uring_rsrc_update`, as the count says.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_io_uring_register,
            ring.as_raw_fd(),
            REGISTER_RING_FDS,
            &mut up as *mut RsrcUpdate,
            1u32,
        )
    };
    (ret == 1).then_some(up.offset)
}

/// Takes the ring at `index` out of this thread's registered ring table.
fn unregister_ring_fd(ring: &Ring, index: u32) {
    let mut up = RsrcUpdate {
        offset: index,
        resv: 0,
        data: 0,
    };
    // SAFETY: as in `register_ring_fd`.
    unsafe {
        libc::syscall(
            libc::SYS_io_uring_register,
            ring.as_raw_fd(),
            UNREGISTER_RING_FDS,
            &mut up as *mut RsrcUpdate,
            1u32,
        )
    };
}

/// The running kernel's release (`uname -r`), or `"unknown"`.
fn kernel_release() -> String {
    // SAFETY: `utsname` is plain data, for which all zeroes is a valid value.
    let mut u: libc::utsname = unsafe { mem::zeroed() };
    // SAFETY: `uname` fills the struct it is given, which is of its type.
    if unsafe { libc::uname(&mut u) } != 0 {
        return "unknown".into();
    }
    // SAFETY: `release` is a NUL-terminated string inside `u`.
    unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

/// `(major, minor)` of a kernel release such as `6.8.0-147-generic`.
fn kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// `uname`'s version string, which says when and by whom the kernel was
/// built: `#1 SMP PREEMPT_DYNAMIC Debian 6.1.76-1 (2024-02-01)`.
fn kernel_build() -> String {
    // SAFETY: `utsname` is plain data, for which all zeroes is a valid value.
    let mut u: libc::utsname = unsafe { mem::zeroed() };
    // SAFETY: `uname` fills the struct it is given, which is of its type.
    if unsafe { libc::uname(&mut u) } != 0 {
        return String::new();
    }
    // SAFETY: `version` is a NUL-terminated string inside `u`.
    unsafe { std::ffi::CStr::from_ptr(u.version.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

/// The highest `n` of the `6.1.n` versions named in `text`, zero if there
/// are none.
fn patch_of_6_1(text: &str) -> u32 {
    let mut highest = 0;
    for (at, _) in text.match_indices("6.1.") {
        if text[..at].ends_with(|c: char| c.is_ascii_digit() || c == '.') {
            continue;
        }
        let rest = &text[at + 4..];
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        highest = highest.max(rest[..digits].parse().unwrap_or(0));
    }
    highest
}

/// Whether a kernel keeps track of every `IORING_OP_POLL_ADD` it is given.
/// Linux 6.0, and 6.1 before 6.1.7, can lose one: armed on a descriptor
/// that is ready at that moment, while a wake-up for it runs on another
/// CPU, the request is left out of the table a cancel looks in; and if
/// another thread has taken what made the descriptor ready by the time the
/// request looks again, it finds nothing to report and is in no wait queue
/// any more. It then never completes and cannot be cancelled (the cancel
/// answers `ENOENT`). Fixed by "io_uring/poll: add hash if ready poll
/// request can't complete inline" (CVE-2023-52914) and "io_uring/poll:
/// attempt request issue after racy poll wakeup", both in 6.1.7 and 6.2;
/// kernels before 6.0 arm a poll request without that race.
///
/// Only a descriptor that several threads read from gets there: nobody
/// takes away what its only reader was woken for. Decided by version, like
/// [`defer_keeps_link_order`]: a race cannot be probed.
///
/// The version is the upstream one, and a distribution can carry a newer
/// io_uring under an older number. Red Hat Enterprise Linux 9 does, as
/// 5.14.0: its kernels up to 9.2 arm a poll request the way 5.x does, and
/// those from 9.3 on have the 6.x code with both fixes (read in CentOS
/// Stream 9's sources at each minor release's kernel), so the answer for
/// 5.14 is right for them.
///
/// `release` and `build` are `uname`'s. Debian's release names an ABI
/// (`6.1.0-18-amd64`) and its build string the version
/// (`Debian 6.1.76-1`), so both are read. Where they do not tell, the
/// answer is the safe one, that the kernel loses them: for a 6.1 kernel
/// that says in neither that it is 6.1.7 or newer, and for a release that
/// cannot be read at all. Wrongly `false` costs what the caller would have
/// gained from sharing a descriptor; wrongly `true` costs a wake-up.
fn tracks_polls(release: &str, build: &str) -> bool {
    match kernel_version(release) {
        Some((6, 0)) | None => false,
        Some((6, 1)) => patch_of_6_1(release).max(patch_of_6_1(build)) >= 7,
        Some(_) => true,
    }
}

/// [`tracks_polls`] for the kernel this process runs on.
pub(crate) fn tracks_every_poll() -> bool {
    tracks_polls(&kernel_release(), &kernel_build())
}

/// The error for a kernel that would not register a buffer ring, even with
/// the workarounds: too old if it is older than 6.0, refused otherwise.
fn buffer_ring_error(release: &str, e: io::Error) -> io::Error {
    let kind = e.kind();
    let old = kernel_version(release).is_some_and(|v| v < (6, 0));
    let err = if old {
        Error::new(
            Code::KernelTooOld,
            format!(
                "giong's io_uring driver needs buffer rings, from Linux 6.0, and this kernel \
                 is {release} ({e})"
            ),
            "run on Linux 6.0 or newer (6.1 or newer is faster), or let giong use its epoll \
             driver by not asking for io_uring (Builder::driver, GIONG_DRIVER).",
        )
    } else {
        Error::new(
            Code::BufferRingRefused,
            format!("this kernel ({release}) refused to register an io_uring buffer ring ({e})"),
            "let giong use its epoll driver by not asking for io_uring (Builder::driver, \
             GIONG_DRIVER). A kernel from 6.0 on should accept the ring, so this may be a \
             kernel bug giong does not know yet: please report it with the output of uname -r \
             at https://github.com/giong-run/Giong/issues.",
        )
    };
    io::Error::new(kind, err.with_source(e))
}

/// With [`Builder::max_send_delay`](crate::Builder::max_send_delay), a poll
/// at least this long may hand what the tasks of the turn queued to the
/// kernel at once instead of at the turn's end
/// (`Worker::submit_after_long_poll`): longer than a request that does
/// little but I/O (a few microseconds to tens), shorter than a CPU-bound
/// one.
const LONG_POLL_US: u64 = 50;

/// A cheap counter for that limit, its low 32 bits: the time-stamp counter
/// on x86-64, the virtual counter on AArch64, else (and under Miri, which
/// runs no inline assembly) the monotonic clock in nanoseconds. Only wrapping differences of it are used, against
/// [`long_poll_ticks`]; they wrap after a second or more, when a poll that
/// long is caught at the turn's end instead.
#[inline(always)]
pub(crate) fn ticks() -> u32 {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        let lo: u32;
        // SAFETY: `rdtsc` reads the time-stamp counter into edx:eax and
        // touches no memory.
        unsafe {
            std::arch::asm!(
                "rdtsc",
                out("eax") lo,
                out("edx") _,
                options(nomem, nostack, preserves_flags)
            );
        }
        lo
    }
    #[cfg(all(target_arch = "aarch64", not(miri)))]
    {
        let t: u64;
        // SAFETY: Linux lets user space read the virtual counter
        // (CNTKCTL_EL1.EL0VCTEN); the read touches no memory.
        unsafe {
            std::arch::asm!(
                "mrs {}, cntvct_el0",
                out(reg) t,
                options(nomem, nostack, preserves_flags)
            );
        }
        t as u32
    }
    #[cfg(any(miri, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        crate::sys::instant_ns() as u32
    }
}

/// [`LONG_POLL_US`] in [`ticks`]. The time-stamp counter's rate is not
/// known without measuring it: this counts it at 2.1 GHz, which makes the
/// limit 35-53 us at 3-2 GHz; it needs no precision.
#[inline(always)]
pub(crate) fn long_poll_ticks() -> u32 {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        (LONG_POLL_US * 2_100) as u32
    }
    #[cfg(all(target_arch = "aarch64", not(miri)))]
    {
        let freq: u64;
        // SAFETY: Linux lets user space read the counter's frequency; the
        // read touches no memory.
        unsafe {
            std::arch::asm!(
                "mrs {}, cntfrq_el0",
                out(reg) freq,
                options(nomem, nostack, preserves_flags)
            );
        }
        (freq * LONG_POLL_US / 1_000_000).clamp(1, u64::from(u32::MAX)) as u32
    }
    #[cfg(any(miri, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        (LONG_POLL_US * 1000) as u32
    }
}

/// `delay` in [`ticks`], from [`long_poll_ticks`]: at most a second (the
/// caller's limit), which fits in 32 bits of every counter here.
pub(crate) fn delay_ticks(delay: std::time::Duration) -> u32 {
    let per_us = u64::from(long_poll_ticks()) / LONG_POLL_US;
    let us = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
    us.saturating_mul(per_us.max(1)).min(u64::from(u32::MAX)) as u32
}

impl Uring {
    pub(crate) fn waker(&self) -> super::WakeHandle {
        super::WakeHandle::Bell(self.wake.clone())
    }

    /// A worker's ring, with what `sandbox` got for it (see
    /// [`crate::sandbox::report`]; empty without a sandbox).
    pub(crate) fn new(
        entries: u32,
        pool: Rc<BufPool>,
        sandbox: Option<&Sandbox>,
    ) -> io::Result<(Self, Vec<LayerReport>)> {
        let (ring, sandbox_lines) = build_sandboxed_ring(entries, sandbox)?;
        // The worker's wake-up: an eventfd the ring reads.
        let wake = std::sync::Arc::new(crate::sys::Bell::new_worker()?);
        // SAFETY: the ring memory is page aligned, holds `count` entries and is
        // kept alive by `pool`, which outlives the ring (see `Worker` teardown).
        let workarounds = unsafe { register_buf_ring(&ring, &pool)? };
        pool.set_registered(RingId::Whole);
        let mut features = Vec::new();
        // One buffer cannot be shared between two rings: every receive then
        // takes it from the first.
        if super::feature_enabled(IoUringFeature::PackedBuffers)
            && pool.count() > 1
            // SAFETY: as above, for the pool's second ring.
            && unsafe { register_packed_ring(&ring, &pool, &workarounds) }
        {
            pool.set_registered(RingId::Packed);
            features.push(IoUringFeature::PackedBuffers);
        }
        let registered_ring = super::feature_enabled(IoUringFeature::RegisteredRing)
            .then(|| register_ring_fd(&ring))
            .flatten();
        if registered_ring.is_some() {
            features.push(IoUringFeature::RegisteredRing);
        }
        let zero_copy_min = (super::feature_enabled(IoUringFeature::ZeroCopySend)
            && has_zero_copy_send(&ring))
        .then(super::zero_copy_min);
        if zero_copy_min.is_some() {
            features.push(IoUringFeature::ZeroCopySend);
        }
        // Linked timeouts (5.5) and `IOSQE_CQE_SKIP_SUCCESS` (5.17) are in
        // every kernel giong runs io_uring on (6.0 and newer), but some run
        // them out of order with deferred task work (see the probe).
        let link_deadlines = super::feature_enabled(IoUringFeature::LinkedDeadlines)
            && (ring.params().flags() & uring::setup::SINGLE_ISSUER == 0
                || kernel_version(&kernel_release()).is_some_and(defer_keeps_link_order));
        if link_deadlines {
            features.push(IoUringFeature::LinkedDeadlines);
        }
        let bundles_supported = features.contains(&IoUringFeature::PackedBuffers)
            && super::feature_enabled(IoUringFeature::RecvBundles)
            && has_recv_bundles(&ring);
        let recv_limit = recv_backlog_limit(&pool);
        let recv_mode = RecvMode::from_env();
        // Linux 6.0 refuses a destination address on `IORING_OP_SEND` with
        // `EINVAL`, which cannot be told from a bad address: go by version.
        let send_to = kernel_version(&kernel_release()).is_some_and(|v| v >= (6, 1));
        let ordered_mark = ring.sq_pushed();
        let uring = Self {
            workarounds,
            features,
            registered_ring,
            getevents: getevents_flags(ring.params().features()),
            rested: 0,
            rests: tracks_every_poll(),
            searches: Searches::new(ring.params().cq_entries()),
            looks: Looks {
                due: 0,
                below: 0,
                again: false,
                tail: ring.sq_pushed(),
            },
            cancels_at_once: ring.params().flags() & uring::setup::DEFER_TASKRUN == 0,
            zero_copy_min,
            send_to,
            ring,
            ops: Slab::new(),
            inflight: 0,
            pending_closes: 0,
            pool,
            to_pause: Vec::new(),
            after_batch: 0,
            starved_recvs: Starved::default(),
            whole_dry: u64::MAX,
            #[cfg(test)]
            starved_counts: [0; 3],
            saturation: Saturation::default(),
            watch: false,
            recv_mode,
            once_now: recv_mode == RecvMode::Single,
            once_done: 0,
            once_inline: 0,
            inline_wakes: Vec::new(),
            links_sent: 0,
            links_turn: 0,
            entered_from: 0,
            recv_reaped: 0,
            #[cfg(test)]
            force_saturation: None,
            #[cfg(test)]
            recv_counts: [0; 3],
            pooled_queued: 0,
            recv_limit,
            recv_copied: 0,
            heap_queued: 0,
            heap_pressure: false,
            turn: 0,
            evacuated: u64::MAX,
            #[cfg(test)]
            evacuations: [0; 2],
            graveyard: Vec::new(),
            link_ts: Box::new([]),
            link_next: 0,
            link_gen: 0,
            link_deadlines,
            bundles_supported,
            recv_bundles: false,
            wake_fd: wake.read_fd(),
            wake,
            wake_buf: Box::new(0),
            wake_armed: false,
            closing: false,
            ordered_mark,
            poll_deferred: 0,
        };
        Ok((uring, sandbox_lines))
    }

    // ---------------------------------------------------------------- submit

    /// Queues an SQE. The kernel sees it at the next `park`.
    fn push(&mut self, sqe: Sqe) {
        let mut attempts = 0u32;
        loop {
            // SAFETY: callers guarantee that everything the SQE points at stays
            // valid until its completion (see the module docs).
            if unsafe { self.ring.push(&sqe) } {
                if !submits_later(sqe.opcode) {
                    self.ordered_mark = self.ring.sq_pushed();
                }
                break;
            }
            // Submission queue full: hand what we have to the kernel.
            match self.enter(0, None) {
                Ok(()) => {}
                Err(e) => match e.raw_os_error() {
                    Some(libc::EINTR) => {}
                    // Completion queue backed up: make room, then retry.
                    Some(libc::EBUSY) | Some(libc::EAGAIN) => self.reap(),
                    _ => super::event_loop_failed("io_uring submit", e),
                },
            }
            attempts += 1;
            assert!(
                attempts < 100_000,
                "giong: unable to make progress submitting to io_uring"
            );
        }
        self.inflight += 1;
    }

    /// Submits a single-shot operation; `waker` is woken on completion.
    pub(crate) fn submit_op(&mut self, io: &Io, waker: &Waker) -> usize {
        // Room first, so that the push below is the next entry.
        self.make_room(1);
        let mark = self.ring.sq_pushed().wrapping_add(1);
        let key = self.ops.insert(OpState::Single(
            Lifecycle::Waiting(KeptWaker::new(waker)),
            0,
            mark,
        ));
        let sqe = sqe_for(io, self.zero_copy_min.is_some());
        self.push(sqe.user_data(key as u64));
        key
    }

    /// Submits a wait for room
    /// ([`Driver::start_room`](super::Driver::start_room)), which goes on as a
    /// single-shot operation does: a multishot poll request, whose first
    /// completion may only say that the peer has closed its sending side. It is
    /// done with the first one that says more, and cancelled then. Like a linked
    /// operation it has a `user_data` of its own, since the kernel may still
    /// complete it once its slot has gone to another operation.
    ///
    /// A send does not know yet whether its peer has closed its side, and few
    /// have: its wait begins as a single-shot request, which leaves nothing to
    /// cancel.
    #[cold]
    #[inline(never)]
    pub(super) fn submit_room(&mut self, fd: RawFd, for_send: bool, waker: &Waker) -> usize {
        self.make_room(1);
        let kind = if for_send { ROOM | FOR_SEND } else { ROOM };
        let generation = kind | self.next_generation();
        let key = self.ops.insert(OpState::Single(
            Lifecycle::Waiting(KeptWaker::new(waker)),
            generation,
            fd as u32,
        ));
        let sqe = if for_send {
            Sqe::poll_add(fd, libc::POLLOUT as u32)
        } else {
            Sqe::poll_add_multi(fd, libc::POLLOUT as u32)
        };
        self.push(sqe.user_data(linked_user_data(key, generation)));
        key
    }

    /// The next number of a linked operation or a wait for room. Never zero,
    /// which marks an operation that is neither.
    #[inline]
    fn next_generation(&mut self) -> u32 {
        self.link_gen = self.link_gen % (FOR_SEND - 1) + 1;
        self.link_gen
    }

    /// Submits a single-shot operation followed by an
    /// `IORING_OP_LINK_TIMEOUT` at `deadline` (an absolute `CLOCK_MONOTONIC`
    /// time, see [`crate::task`]): if the operation is still waiting then,
    /// the kernel cancels it by itself and it completes with `-ECANCELED`.
    /// No timer wake-up and no cancel request from the worker are needed.
    #[inline(never)]
    pub(crate) fn submit_op_linked(
        &mut self,
        io: &Io,
        waker: &Waker,
        deadline: (u64, u32),
    ) -> usize {
        // The pair must reach the kernel together: a chain cut by a
        // submission in between would leave the timeout without its target.
        self.make_room(2);
        if self.link_ts.is_empty() {
            self.link_ts = link_slots(self.ring.sq_capacity());
        }
        let generation = self.next_generation();
        let mark = self.ring.sq_pushed().wrapping_add(1);
        let key = self.ops.insert(OpState::Single(
            Lifecycle::Waiting(KeptWaker::new(waker)),
            generation,
            mark,
        ));
        let slot = self.link_next;
        self.link_next = (slot + 1) % self.link_ts.len();
        self.link_ts[slot] = uring::Timespec {
            tv_sec: deadline.0 as i64,
            tv_nsec: i64::from(deadline.1),
        };
        let ts_ptr: *const uring::Timespec = &self.link_ts[slot];
        let sqe = sqe_for(io, self.zero_copy_min.is_some())
            .flags(sqe_flags::IO_LINK)
            .user_data(linked_user_data(key, generation));
        let link = Sqe::link_timeout(ts_ptr, uring::TIMEOUT_ABS)
            .flags(sqe_flags::CQE_SKIP_SUCCESS)
            .user_data(UD_LINK);
        // SAFETY: as in `push` for the operation; the timespec is not
        // written again before the kernel has taken this SQE and read it
        // (`link_slots`), and `link_ts` is never reallocated once made.
        unsafe {
            assert!(self.ring.push(&sqe), "room made above");
            assert!(self.ring.push(&link), "room made above");
        }
        // The timeout goes with its operation.
        if !submits_later(sqe.opcode) {
            self.ordered_mark = self.ring.sq_pushed();
        }
        // The timeout is not counted (see `UD_LINK`).
        self.inflight += 1;
        // For `drain_deferred`, in the park that submits this.
        let turn = self.turn.wrapping_add(1);
        if self.links_turn != turn {
            self.links_turn = turn;
            self.links_sent = 0;
        }
        self.links_sent += 1;
        key
    }

    /// `true` with [`IoUringFeature::LinkedDeadlines`].
    #[inline]
    pub(crate) fn links_deadlines(&self) -> bool {
        self.link_deadlines
    }

    /// Makes sure the submission queue has room for `n` more entries.
    #[inline]
    fn make_room(&mut self, n: usize) {
        if self.ring.sq_capacity() - self.ring.sq_len() < n {
            self.hand_over_for_room(n);
        }
    }

    /// Hands queued SQEs to the kernel until the submission queue has room
    /// for `n` more. Rare, and kept out of the callers: they are inlined
    /// into code every driver runs.
    #[cold]
    #[inline(never)]
    fn hand_over_for_room(&mut self, n: usize) {
        let mut attempts = 0u32;
        loop {
            if self.ring.sq_capacity() - self.ring.sq_len() >= n {
                return;
            }
            match self.enter(0, None) {
                Ok(()) => {}
                Err(e) => match e.raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::EBUSY) | Some(libc::EAGAIN) => self.reap(),
                    _ => super::event_loop_failed("io_uring submit", e),
                },
            }
            attempts += 1;
            assert!(
                attempts < 100_000,
                "giong: unable to make progress submitting to io_uring"
            );
        }
    }

    /// Polls a single-shot operation, consuming its entry when it is done.
    /// A zero-copy send that has sent something is done if the caller leaves
    /// its `hold`: the entry keeps that until the notification.
    pub(crate) fn poll_op(
        &mut self,
        key: usize,
        waker: &Waker,
        hold: &mut Option<Box<ZeroCopyHold>>,
    ) -> Poll<(i32, u32)> {
        poll_single(&mut self.ops, key, waker, hold)
    }

    /// Called when the future of a single-shot operation is dropped before its
    /// result was collected. `data` are the resources the kernel may still use.
    pub(crate) fn cancel_op(
        &mut self,
        key: usize,
        data: Option<Box<dyn Any>>,
        closes_result: bool,
        finish: bool,
    ) {
        let user_data = match self.ops.get(key) {
            Some(&OpState::Single(Lifecycle::Waiting(_), generation, mark)) if !finish => {
                let user_data = op_user_data(key, generation);
                // Dropped before the kernel has seen it: it never will. Were
                // the SQE left in the queue with a cancel behind it, a
                // receive would take what is in the socket by then, into a
                // buffer nobody reads. A no-op takes its place (and keeps
                // its link, for the timeout queued behind it).
                if let Some(sqe) = self.ring.queued_sqe(mark) {
                    if sqe.user_data == user_data {
                        *sqe = Sqe::nop()
                            .flags(sqe.flags & sqe_flags::IO_LINK)
                            .user_data(UD_IGNORE);
                        self.ops.remove(key);
                        if let Some(data) = data {
                            self.graveyard.push(data);
                        }
                        return;
                    }
                }
                user_data
            }
            Some(OpState::Single(_, generation, _)) => op_user_data(key, *generation),
            _ => key as u64,
        };
        match cancel_single(&mut self.ops, key, data, closes_result, &mut self.graveyard) {
            // Left to run to the end (a close): its completion finds the
            // operation ignored and frees it.
            AfterCancel::Cancel if finish => {}
            AfterCancel::Cancel => {
                self.push(Sqe::async_cancel(user_data).user_data(UD_IGNORE));
                // The future is gone: a receive must take nothing that
                // arrives from now on. With deferred task work the next
                // enter takes the cancel before it lets the receive run.
                // Without, the receive runs as soon as its data is there,
                // into a buffer nobody reads, so the cancel cannot wait.
                if self.cancels_at_once {
                    self.submit_queued();
                }
            }
            AfterCancel::Close(fd) => self.close_fd(fd),
            AfterCancel::Nothing => {}
        }
    }

    // ------------------------------------------------------------- multishot

    /// Turns [`IoUringFeature::RecvBundles`] on where the kernel supports
    /// it: asked for with `enable` (`Builder::recv_bundles`) or by
    /// `GIONG_IO_URING_ON`. Called once, before the first receive; `true` if
    /// bundles are now in use.
    pub(crate) fn set_recv_bundles(&mut self, enable: bool) -> bool {
        let on = self.bundles_supported
            && (enable || super::feature_forced_on(IoUringFeature::RecvBundles));
        if on && !self.recv_bundles {
            self.features.push(IoUringFeature::RecvBundles);
        }
        self.recv_bundles = on;
        on
    }

    pub(crate) fn new_multi(&mut self, kind: MultiKind) -> usize {
        self.ops.insert(OpState::Multi(Multi {
            kind,
            ring: RingId::Whole,
            queue: VecDeque::new(),
            waker: None,
            datagrams: false,
            armed: false,
            pausing: false,
            multishot: false,
            bundle: false,
            orphan: false,
            deferred: false,
            rest: Rest::No,
            quiet: Quiet::No,
            fd: -1,
            armed_turn: 0,
        }))
    }

    /// The ring a stream receive takes buffers from: the packed one where
    /// the kernel has it. Datagrams always take whole buffers.
    fn stream_ring(&self) -> RingId {
        if self.pool.is_registered(RingId::Packed) {
            RingId::Packed
        } else {
            RingId::Whole
        }
    }

    /// Makes sure the ring a receive of this kind takes buffers from holds
    /// one: the ring of whole buffers for a receive of datagrams (or a
    /// stream receive under heap pressure while that ring can have one),
    /// else the stream ring. `false` if no buffer is free for it. A stream
    /// receive of one buffer never waits here: armed without a buffer for
    /// it, it waits in the driver ([`defer_recv`](Self::defer_recv)).
    pub(crate) fn ensure_recv_buffer(&self, kind: RecvKind) -> bool {
        match kind {
            RecvKind::StreamOnce => true,
            RecvKind::Datagram => self.pool.ensure_published(Some(RingId::Whole)),
            RecvKind::Stream => {
                self.one_buffer_per_arm() || self.pool.ensure_published(Some(self.stream_ring()))
            }
        }
    }

    /// Under heap pressure ([`check_heap`](Self::check_heap)), whether a
    /// stream receive takes one buffer of the ring of whole buffers: when
    /// that ring holds one or can be given one.
    ///
    /// When it cannot, every free buffer is in the stream ring, lent to the
    /// kernel before the pressure began, where only a receive through that
    /// ring can take it, and no other buffer comes back while the readers
    /// wait. A stream receive then takes from the stream ring as it would
    /// without pressure: waiting for the other ring, every reader of the
    /// worker waited forever with the whole pool free (#761). Its backlog
    /// stays bounded as always (see `dispatch`), and the buffers it fills
    /// and frees go back to the spare ones while the stream ring holds more
    /// than its half, for the ring of whole buffers to take.
    fn one_buffer_per_arm(&self) -> bool {
        self.heap_pressure && self.pool.ensure_published(Some(RingId::Whole))
    }

    pub(crate) fn arm_multi(&mut self, key: usize, io: MultiIo) {
        if self.rested != 0 && self.arm_rested(key, io) {
            return;
        }
        let stream_ring = self.stream_ring();
        let datagrams = matches!(io, MultiIo::RecvMsg { .. });
        let (MultiIo::Accept { fd } | MultiIo::Recv { fd, .. } | MultiIo::RecvMsg { fd, .. }) = io;
        let io = match io {
            // Readers are not keeping up and their data is piling up on the
            // heap: take no more than the reader asks for.
            MultiIo::Recv {
                fd,
                once: false,
                tcp,
            } if self.one_buffer_per_arm() => MultiIo::Recv {
                fd,
                once: true,
                tcp,
            },
            io => io,
        };
        let multishot = matches!(io, MultiIo::Recv { once: false, .. });
        #[cfg(test)]
        if matches!(io, MultiIo::Recv { .. }) {
            self.recv_counts[usize::from(!multishot)] += 1;
        }
        // Bundles only from the packed ring: on the ring of whole buffers,
        // a bundle the kernel retried cannot be told apart from one buffer.
        let bundle = multishot && self.recv_bundles && stream_ring == RingId::Packed;
        let (sqe, ring) = match io {
            MultiIo::Accept { fd } => (Sqe::accept_multi(fd, libc::SOCK_CLOEXEC), RingId::Whole),
            // One buffer, taken only once the data is there: the rest stays
            // in the socket for the reader's own buffer. The completion has
            // no `IORING_CQE_F_MORE`, so the next poll arms again.
            //
            // From the ring of whole buffers, never the packed one. There a
            // single-shot receive can complete without
            // `IORING_CQE_F_BUF_MORE` while the kernel keeps the buffer at the
            // head of the ring for the next receive (seen on Linux 7.0 with
            // kernel TLS): the pool takes the buffer back, lends it again,
            // and two receives write the same memory, one stream's data into
            // another's.
            MultiIo::Recv { fd, once: true, .. } => {
                if self.starves() {
                    return self.defer_recv(key, fd);
                }
                (Sqe::recv_select(fd, RingId::Whole.group()), RingId::Whole)
            }
            MultiIo::Recv {
                fd, once: false, ..
            } if bundle => (Sqe::recv_multi_bundle(fd, stream_ring.group()), stream_ring),
            MultiIo::Recv {
                fd, once: false, ..
            } => (Sqe::recv_multi(fd, stream_ring.group()), stream_ring),
            MultiIo::RecvMsg { fd, hdr } => (
                Sqe::recvmsg_multi(fd, hdr, RingId::Whole.group()),
                RingId::Whole,
            ),
        };
        match self.ops.get_mut(key) {
            Some(OpState::Multi(m)) if !m.armed => {
                m.armed = true;
                m.ring = ring;
                m.datagrams = datagrams;
                m.multishot = multishot;
                // Submitted by the next park, which counts one turn more.
                m.armed_turn = self.turn.wrapping_add(1) as u32;
                m.bundle = bundle;
                m.quiet = Quiet::No;
                m.fd = fd;
            }
            _ => panic!("giong: arming an invalid multishot operation"),
        }
        self.push(sqe.user_data(key as u64));
    }

    /// Whether a stream receive of one buffer armed now waits in the driver
    /// instead of being submitted: while others wait already (it joins
    /// them at the back), in a turn in which the kernel found the ring of
    /// whole buffers empty, and when the ring can have no buffer now.
    ///
    /// Otherwise the receive is submitted as it always was. A worker whose
    /// receives all find a buffer never comes here with any of the three.
    #[inline]
    fn starves(&self) -> bool {
        self.starved_recvs.live != 0
            || self.whole_dry == self.turn
            || !self.pool.ensure_published(Some(RingId::Whole))
    }

    /// Arms single-shot stream receive `key` on `fd` without submitting it:
    /// it waits, behind those that wait already, until the ring of whole
    /// buffers holds a buffer for it ([`submit_starved`](Self::submit_starved)).
    ///
    /// A single-shot receive takes a buffer from the ring when it finds its
    /// data, and comes back with `ENOBUFS` when the ring is empty. With more
    /// streams that have data than the ring has buffers (uploads over
    /// thousands of connections, whose readers each take one buffer at a
    /// time), submitting every receive as its reader asked for it gave a
    /// buffer to as many as the ring held and `ENOBUFS` to all the others,
    /// which their readers then armed again, in every turn: 30 submissions
    /// and completions that did nothing for each request served, a third
    /// of the worker's time, and whichever receive came first in a turn got
    /// the buffer, not the one that had waited longest
    /// (bench/results/starved-receives). Waiting here costs the stream
    /// nothing: its data stays in the socket, as it did, and nothing of the
    /// receive is in the kernel, so a stream that is dropped meanwhile just
    /// leaves the queue.
    #[cold]
    #[inline(never)]
    fn defer_recv(&mut self, key: usize, fd: RawFd) {
        match self.ops.get_mut(key) {
            Some(OpState::Multi(m)) if !m.armed => {
                m.armed = true;
                m.deferred = true;
                m.ring = RingId::Whole;
                m.datagrams = false;
                m.multishot = false;
                m.bundle = false;
                m.quiet = Quiet::No;
                m.fd = fd;
                m.armed_turn = self.starved_recvs.push(key, fd);
            }
            _ => panic!("giong: arming an invalid multishot operation"),
        }
        #[cfg(test)]
        {
            self.starved_counts[1] += 1;
        }
    }

    /// Submits the receives that wait for a whole buffer, longest first, as
    /// many as the ring of whole buffers holds buffers: called by every
    /// park that finds some waiting, before it counts its turn and enters
    /// the kernel. With the ring empty and no spare buffer, it first moves
    /// the data readers left unread out of the pool, as a receive that
    /// waits for the pool does (`net::wait_for_pool`).
    ///
    /// Returns `true` if the park must not sleep:
    ///
    /// * It submitted some and others still wait. A receive whose socket
    ///   has no data yet takes no buffer (it waits in the kernel from now
    ///   on), so after the enter the ring may still hold buffers for those
    ///   behind it, and nothing else would bring the worker back to submit
    ///   them.
    /// * It found no buffer, and data that came in this turn still sits
    ///   unread in the pool: the next turn's [`evacuate`](Self::evacuate)
    ///   moves it, and no completion need come to start that turn.
    ///
    /// Otherwise the park may sleep with receives waiting: every whole
    /// buffer is then held by a reader, and the task that gives one back
    /// runs before the next park.
    #[cold]
    #[inline(never)]
    fn submit_starved(&mut self) -> bool {
        let waiting = self.starved_recvs.live;
        let mut free = self.pool.lend_whole(waiting);
        if free == 0 {
            let unread = self.evacuate();
            free = self.pool.lend_whole(waiting);
            if free == 0 {
                return unread;
            }
        }
        // Submitted by this park, which counts one turn more.
        let turn = self.turn.wrapping_add(1) as u32;
        while free != 0 {
            let Some(next) = self.starved_recvs.pop() else {
                break;
            };
            let key = next.key;
            match self.ops.get_mut(key) {
                Some(OpState::Multi(m)) if m.deferred => {
                    m.deferred = false;
                    m.armed_turn = turn;
                }
                _ => {
                    debug_assert!(false, "giong: a waiting receive has no operation");
                    continue;
                }
            }
            self.push(Sqe::recv_select(next.fd, RingId::Whole.group()).user_data(key as u64));
            #[cfg(test)]
            {
                self.starved_counts[2] += 1;
            }
            free -= 1;
        }
        self.starved_recvs.live != 0
    }

    /// Takes receive `key` out of the queue of those that wait for a whole
    /// buffer, where it is ([`Multi::deferred`]): it is not armed after.
    fn leave_starved(&mut self, key: usize) {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return;
        };
        m.deferred = false;
        m.armed = false;
        if self.starved_recvs.remove(m.armed_turn, key) {
            self.close_gaps();
        }
    }

    /// Drops the gaps that receives which left the queue early have left in
    /// it, and gives those that still wait their new sequence numbers.
    #[cold]
    fn close_gaps(&mut self) {
        let queue = &mut self.starved_recvs;
        queue.queue.retain(|entry| entry.key != Starved::GONE);
        for (at, entry) in queue.queue.iter().enumerate() {
            if let Some(OpState::Multi(m)) = self.ops.get_mut(entry.key) {
                m.armed_turn = queue.base.wrapping_add(at as u32);
            }
        }
    }

    /// Gives back the memory of multishot operation `key`'s queue of
    /// results if it is empty: its socket is about to wait a long time
    /// (see `TcpStream::recv_idle`).
    pub(crate) fn shrink_multi(&mut self, key: usize) {
        if let Some(OpState::Multi(m)) = self.ops.get_mut(key) {
            if m.queue.is_empty() && m.queue.capacity() != 0 {
                m.queue = VecDeque::new();
            }
        }
    }

    /// Puts stream receive `key` on `fd` at rest: its connection is about to
    /// wait a long time. A receive that waits in the kernel holds about
    /// 860 bytes there (the request, 256; the message header it was
    /// prepared with, 512; its entry in the socket's wait queue, 96), a poll
    /// request the first 256 only. So a poll request goes in, and the
    /// receive is cancelled, in one visit to the kernel.
    ///
    /// What the receive takes before the cancellation reaches it is queued
    /// as always, and nothing is read out of order: while the receive is in
    /// flight its completion alone lets the reader go on. When the poll
    /// request completes, the reader is woken, and as it arms its receive
    /// the data is read at once ([`arm_rested`](Self::arm_rested)).
    ///
    /// The kernel searches for the request to cancel in a table of at most
    /// 256 lists, past all that were armed after it: with thousands of
    /// connections that search cost more than the rest of the wake-up. So
    /// a stream that has rested waits with a poll request from the start
    /// the next time, and again for as long as its waits are long. And with
    /// very many connections some keep their receive ([`Searches`]).
    pub(crate) fn rest_multi(&mut self, key: usize, fd: RawFd) {
        self.shrink_multi(key);
        if !self.rests {
            return;
        }
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return;
        };
        if m.rest.polls() {
            m.rest = Rest::Resting;
            return;
        }
        if m.kind != MultiKind::Recv
            || m.datagrams
            || !m.armed
            || m.deferred
            || m.pausing
            || m.rest.pending()
            || !m.queue.is_empty()
        {
            return;
        }
        if !self.searches.pay(self.ops.len()) {
            return;
        }
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return;
        };
        m.pausing = true;
        m.rest = Rest::Resting;
        self.push(Sqe::async_cancel(key as u64).user_data(UD_IGNORE));
        self.watch(key, fd);
    }

    /// See `Driver::watch_waits`.
    ///
    /// # Safety
    ///
    /// As there.
    pub(crate) unsafe fn watch_waits(&mut self, flag: &std::cell::Cell<u8>, bit: u8) {
        if self.rests {
            // SAFETY: passed on from the caller.
            unsafe { self.ops.watch_growth(flag, bit, Looks::FROM) };
        }
    }

    /// Puts streams at rest ([`rest_multi`](Self::rest_multi)) whose receive
    /// has brought nothing for [`Looks::EVERY`], whoever reads them: the
    /// layers above need not say that a connection is idle. Called before a
    /// sleep, with the time `now`; `Some` is when to call again even if
    /// nothing else ends that sleep.
    ///
    /// A look marks every receive that waits, and puts at rest those the
    /// look before had marked, unless data came in between. So a wait costs
    /// nothing while it lasts less than that, and no connection needs a
    /// timer: a timer per wait cost HTTP/2 connections with a request every
    /// three seconds a third more CPU than the memory was worth. A look with
    /// much to do is spread over many sleeps ([`Looks::RESTS`]). Once no
    /// receive is left that a further look could put at rest, and nothing
    /// is submitted, there is none: an idle worker sleeps on.
    pub(crate) fn rest_long_waits(&mut self, now: u64) -> Option<u64> {
        if self.looks.due == 0 {
            if self.closing || self.looks.tail == self.ring.sq_pushed() {
                return None;
            }
            self.looks.due = now.saturating_add(Looks::EVERY);
        }
        if now >= self.looks.due {
            self.look(now);
        }
        Some(self.looks.due).filter(|&due| due != 0)
    }

    /// One part of a look.
    #[cold]
    #[inline(never)]
    fn look(&mut self, now: u64) {
        if self.looks.below == 0 {
            self.looks.below = self.ops.keys_end();
            self.looks.again = false;
            self.looks.tail = self.ring.sq_pushed();
        }
        let stop = self.looks.below.saturating_sub(Looks::LOOKS);
        let mut rests = 0;
        while self.looks.below > stop && rests < Looks::RESTS {
            self.looks.below -= 1;
            let key = self.looks.below;
            let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
                continue;
            };
            if m.kind != MultiKind::Recv || m.datagrams || m.orphan || m.rest == Rest::Resting {
                continue;
            }
            match m.quiet {
                _ if !m.armed && m.rest != Rest::Watching => {}
                Quiet::Kept => {}
                Quiet::No => {
                    m.quiet = Quiet::Seen;
                    self.looks.again = true;
                }
                Quiet::Seen => {
                    let fd = m.fd;
                    let before = self.ring.sq_pushed();
                    self.rest_multi(key, fd);
                    let pushed = self.ring.sq_pushed().wrapping_sub(before);
                    self.looks.tail = self.looks.tail.wrapping_add(pushed);
                    rests += usize::from(pushed != 0);
                    if let Some(OpState::Multi(m)) = self.ops.get_mut(key) {
                        if m.rest != Rest::Resting {
                            m.quiet = Quiet::Kept;
                        }
                    }
                }
            }
        }
        self.looks.due = if self.looks.below != 0 {
            now.saturating_add(Looks::PAUSE)
        } else if self.looks.again || self.looks.tail != self.ring.sq_pushed() {
            // (What was submitted while it went on it may have missed.)
            now.saturating_add(Looks::EVERY)
        } else {
            0
        };
    }

    /// Submits the poll request of stream `key` on `fd`.
    fn watch(&mut self, key: usize, fd: RawFd) {
        let events = (libc::POLLIN | libc::POLLRDHUP) as u32;
        self.push(Sqe::poll_add(fd, events).user_data(WATCH | key as u64));
    }

    /// The poll request of stream `key` at rest completed: there is
    /// something to read, or it was cancelled.
    fn watched(&mut self, key: usize) {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            debug_assert!(false, "giong: a poll request outlived its stream");
            return;
        };
        if m.orphan {
            m.rest = Rest::No;
            if !m.armed {
                self.ops.remove(key);
            }
            return;
        }
        // Submitted by this visit to the kernel, and done at once: its task
        // goes behind those that were waiting, as after a receive (see
        // `dispatch`).
        let at_once = m.rest == Rest::Watching && m.armed_turn == self.turn as u32;
        m.rest = match m.rest {
            Rest::Watching => Rest::Woken,
            _ => Rest::Rested,
        };
        self.rested += 1;
        if m.armed {
            // The receive is still in flight: its completion wakes the
            // reader.
            return;
        }
        if let Some(waker) = m.waker.take() {
            if at_once && (!self.ring.cq_is_empty() || !self.inline_wakes.is_empty()) {
                self.inline_wakes.push(waker);
                self.after_batch |= KEPT_BACK;
            } else {
                waker.wake();
            }
        }
    }

    /// Operation `key` is about to be armed as `io`. If it is the receive of
    /// a stream at rest, and its poll request has said that there is
    /// something to read, it is read here, into a buffer the kernel does
    /// not hold, and queued: a receive through the ring would find it too,
    /// one visit to the kernel later. If its next wait is expected to be
    /// long, a poll request goes in instead of the receive. `false` if the
    /// receive is to be armed after all.
    #[cold]
    #[inline(never)]
    fn arm_rested(&mut self, key: usize, io: MultiIo) -> bool {
        let MultiIo::Recv { fd, .. } = io else {
            return false;
        };
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return false;
        };
        if !m.rest.pending() {
            return false;
        }
        let was = mem::replace(&mut m.rest, Rest::No);
        self.rested -= 1;
        if was == Rest::Expected {
            m.rest = Rest::Watching;
            m.armed_turn = self.turn.wrapping_add(1) as u32;
            self.watch(key, fd);
            return true;
        }
        let Some((bid, ptr, len)) = self.pool.next_free() else {
            return false;
        };
        let res = loop {
            // SAFETY: `ptr` is a free pool buffer of `len` bytes, which no
            // ring holds, so the kernel writes nothing else to it.
            let n = unsafe { libc::recv(fd, ptr.cast(), len, libc::MSG_DONTWAIT) };
            if n >= 0 {
                break n as i32;
            }
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EAGAIN) | None => return false,
                Some(e) => break -e,
            }
        };
        // A full buffer: more is waiting, and the receives that follow take
        // it as ever.
        if was == Rest::Rested && res > 0 && (res as usize) < len {
            m.rest = Rest::Expected;
            self.rested += 1;
        }
        m.queue.push_back(if res > 0 {
            self.pool.take_spare();
            self.pooled_queued += 1;
            Queued::Piece {
                bid,
                off: 0,
                len: res as u32,
                turn: self.turn as u32,
            }
        } else {
            Queued::Raw(res)
        });
        true
    }

    pub(crate) fn poll_multi(&mut self, key: usize, waker: &Waker) -> MultiPoll {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            panic!("giong: polling an invalid multishot operation");
        };
        match m.queue.pop_front() {
            Some(Queued::Raw(res)) => return MultiPoll::Item(res),
            Some(Queued::Piece { bid, off, len, .. }) => {
                let stream = !m.datagrams;
                m.quiet = Quiet::No;
                self.pooled_queued -= 1;
                let pool = self.pool.clone();
                if self.once_now && stream {
                    self.settle_recv(key);
                }
                return MultiPoll::Data(RecvBuf::pooled(pool, bid, off, len));
            }
            Some(Queued::Heap(data)) => {
                self.heap_queued -= data.len();
                return MultiPoll::Data(RecvBuf::heap(data));
            }
            None => {}
        }
        if !m.armed && !m.rest.polls() {
            return MultiPoll::NeedArm;
        }
        match &mut m.waker {
            Some(w) if w.wakes_same(waker) => {}
            slot => *slot = Some(KeptWaker::new(waker)),
        }
        MultiPoll::Pending
    }

    /// Cancels multishot operation `key` if it is in flight. Its last
    /// completion wakes the reader, whose poll then arms it again; what the
    /// kernel completed before the cancellation stays queued, in order.
    pub(crate) fn restart_multi(&mut self, key: usize) {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return;
        };
        if m.rest.polls() {
            self.push(Sqe::async_cancel(WATCH | key as u64).user_data(UD_IGNORE));
            return;
        }
        if !m.armed || m.pausing {
            return;
        }
        if m.deferred {
            // Not in the kernel: stopped at once. The reader is woken as
            // the completion of a cancellation would wake it.
            let waker = m.waker.take();
            self.leave_starved(key);
            if let Some(waker) = waker {
                waker.wake();
            }
            return;
        }
        m.pausing = true;
        self.push(Sqe::async_cancel(key as u64).user_data(UD_IGNORE));
    }

    /// [`restart_multi`](Self::restart_multi) for a receive bundle, at once,
    /// whatever it holds. A bundle takes everything the socket has in one
    /// completion, so a stream that turns to `recv_into` for a large body
    /// would otherwise get the rest of it, and every later body, through
    /// the pool and copy it out (64 KiB uploads: -10% requests per second).
    /// After the stop the stream's next receive takes one buffer, like any
    /// stream that has used `recv_into`.
    pub(crate) fn stop_bundle(&mut self, key: usize) {
        if matches!(self.ops.get(key), Some(OpState::Multi(m)) if m.bundle) {
            self.restart_multi(key);
        }
    }

    /// Puts `data` back at the front of multishot receive `key`'s queue: the
    /// part of a received piece a caller took but could not use (a
    /// `splice_to` that reached its limit inside it). The next poll hands it
    /// out first.
    pub(crate) fn unread_multi(&mut self, key: usize, data: Vec<u8>) {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            panic!("giong: putting data back into an invalid multishot operation");
        };
        self.heap_queued += data.len();
        m.queue.push_front(Queued::Heap(data));
    }

    /// See [`Driver::leave_multi`](super::Driver::leave_multi).
    pub(crate) fn leave_multi(&mut self, key: usize) -> Option<KeptWaker> {
        match self.ops.get_mut(key) {
            Some(OpState::Multi(m)) => m.waker.take(),
            _ => None,
        }
    }

    /// Called when the owner of a multishot operation (listener, stream) goes away.
    pub(crate) fn drop_multi(&mut self, key: usize) {
        match self.ops.get(key) {
            Some(OpState::Multi(m)) if m.rest != Rest::No => self.drop_rested(key),
            _ => self.let_go(key, false),
        }
    }

    /// [`drop_multi`](Self::drop_multi) of a stream at rest.
    #[cold]
    #[inline(never)]
    fn drop_rested(&mut self, key: usize) {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return;
        };
        let watching = m.rest.polls();
        if !watching {
            m.rest = Rest::No;
            self.rested -= 1;
        }
        self.let_go(key, watching);
    }

    /// Gives up operation `key`: what it received and nobody read is
    /// released, and what is in the kernel is stopped. `watching`: its poll
    /// request is, and the entry stays until that has completed.
    #[inline(always)]
    fn let_go(&mut self, key: usize, watching: bool) {
        let Some(OpState::Multi(m)) = self.ops.get_mut(key) else {
            return;
        };
        let kind = m.kind;
        // A receive that waits for a buffer is not in the kernel.
        let armed = m.armed && !m.deferred;
        let deferred = m.deferred;
        let queued = mem::take(&mut m.queue);
        m.waker = None;
        m.orphan = true;
        for item in queued {
            match &item {
                Queued::Piece { .. } => self.pooled_queued -= 1,
                Queued::Heap(data) => self.heap_queued -= data.len(),
                Queued::Raw(_) => {}
            }
            Self::release(&self.pool, kind, item);
        }
        if deferred {
            self.leave_starved(key);
        }
        if watching {
            self.push(Sqe::async_cancel(WATCH | key as u64).user_data(UD_IGNORE));
        }
        if !armed {
            if !watching {
                self.ops.remove(key);
            }
        } else {
            // Still in flight: stop it; the entry is removed by its final CQE.
            // Always ask, even if a pause is already under way — a redundant
            // cancellation is harmless, a missing one would keep the socket
            // open for ever (the operation holds a reference to it).
            self.push(Sqe::async_cancel(key as u64).user_data(UD_IGNORE));
        }
    }

    /// Releases what an unconsumed multishot completion carries: an
    /// accepted descriptor, or a piece of a pool buffer.
    fn release(pool: &BufPool, kind: MultiKind, item: Queued) {
        match item {
            Queued::Raw(res) if kind == MultiKind::Accept && res >= 0 => {
                // SAFETY: an accepted descriptor nobody else knows about.
                unsafe { libc::close(res) };
            }
            Queued::Piece { bid, .. } => pool.release(bid),
            Queued::Raw(..) | Queued::Heap(_) => {}
        }
    }

    /// Moves received data that its reader left unread for a whole turn out
    /// of the buffer pool and onto the heap, so those buffers become
    /// available to the kernel again.
    ///
    /// Called when a receive finds the pool empty. Data that arrived in this
    /// turn stays: its reader has not had a chance to run yet, and on kernels
    /// without `DEFER_TASKRUN` one fast stream can fill the whole pool in a
    /// single turn; copying that out only lets the kernel fill the pool with
    /// the same stream again. The reader takes it in the coming turn, and if
    /// it does not, the next receive that finds the pool empty moves it.
    /// Costs a scan over all tracked operations, so it scans once in a turn
    /// at most: what a scan leaves in the pool is this turn's data, and so
    /// is all that arrives until the next turn, so a second scan would move
    /// nothing. Under buffer starvation every receive that comes back
    /// without a buffer asks: with thousands of connections that each take
    /// a whole buffer (uploads read with `recv_into`), thousands in a turn,
    /// and a scan for each took two thirds of the worker's time
    /// (`bench/results/conns-8k`).
    ///
    /// Returns `true` if data is left in the pool: this turn's. Whoever
    /// still finds no buffer then has to ask again in the next turn: if
    /// nobody reads that data, nothing else brings a buffer back.
    pub(crate) fn evacuate(&mut self) -> bool {
        #[cfg(test)]
        {
            self.evacuations[0] += 1;
        }
        if self.pooled_queued == 0 || self.evacuated == self.turn {
            return self.pooled_queued != 0;
        }
        self.evacuated = self.turn;
        #[cfg(test)]
        {
            self.evacuations[1] += 1;
        }
        let pool = &self.pool;
        let now = self.turn as u32;
        let mut kept = 0;
        for op in self.ops.iter_mut() {
            let OpState::Multi(m) = op else { continue };
            if m.kind != MultiKind::Recv {
                continue;
            }
            for item in m.queue.iter_mut() {
                if let Queued::Piece {
                    bid,
                    off,
                    len,
                    turn,
                } = *item
                {
                    if turn == now {
                        kept += 1;
                        continue;
                    }
                    *item = Queued::Heap(pool.copy_out(bid, off, len));
                    pool.release(bid);
                    self.recv_copied += u64::from(len);
                    self.heap_queued += len as usize;
                }
            }
        }
        self.pooled_queued = kept;
        kept != 0
    }

    /// Bounds what readers that stopped reading can make the heap hold.
    ///
    /// A multishot receive takes data for as long as the pool has buffers,
    /// dozens of buffers in one burst, before its reader has run; and when
    /// the pool runs low, [`evacuate`](Self::evacuate) copies what readers
    /// left to the heap. A peer whose reader never reads (an HTTP client that
    /// sends requests and never reads the answers, so that the server blocks
    /// on writing) could thereby make every connection hold half a megabyte.
    ///
    /// Once more than the pool's size waits on the heap, the multishot
    /// receives of streams are stopped and every stream receive takes one
    /// buffer per arm, which happens only when its reader asks for data: the
    /// rest stays in the socket, under TCP flow control. Back to multishot
    /// once the heap holds half of that again. Only runs while data waits
    /// on the heap.
    #[cold]
    fn check_heap(&mut self) {
        let budget = self.pool.count() as usize * self.pool.buf_len();
        // Past half the budget, the stream ring gets no more buffers: a
        // multishot receive of a reader that stopped runs dry and is not
        // armed again until its reader reads, and the buffers evacuating
        // frees go to the spare ones, where the ring of whole buffers can
        // take them once stream receives take one buffer per arm.
        self.pool.starve_packed(self.heap_queued > budget / 2);
        if self.heap_pressure {
            self.heap_pressure = self.heap_queued > budget / 2;
            return;
        }
        if self.heap_queued <= budget {
            return;
        }
        self.heap_pressure = true;
        let mut stop = Vec::new();
        for (key, op) in self.ops.iter_keyed_mut() {
            if let OpState::Multi(m) = op {
                if m.kind == MultiKind::Recv && m.armed && m.multishot && !m.pausing && !m.orphan {
                    m.pausing = true;
                    stop.push(key);
                }
            }
        }
        for key in stop {
            self.push(Sqe::async_cancel(key as u64).user_data(UD_IGNORE));
        }
    }

    /// Closes a descriptor through the ring (batched with everything else).
    #[cfg(not(giong_tsan))]
    pub(crate) fn close_fd(&mut self, fd: RawFd) {
        self.push(Sqe::close(fd).user_data(UD_CLOSE));
        self.pending_closes += 1;
    }

    /// ThreadSanitizer builds (`--cfg giong_tsan`, see `scripts/check.sh`) close
    /// descriptors with `close(2)` instead.
    ///
    /// TSan keeps its own table of descriptors, fed only by the libc calls it
    /// intercepts. A close through the ring is invisible to it, so when the
    /// kernel hands the same number to another thread, TSan still believes it
    /// belongs to the old socket and reports a race that does not exist.
    #[cfg(giong_tsan)]
    pub(crate) fn close_fd(&mut self, fd: RawFd) {
        self.submit_queued();
        // SAFETY: the caller owns `fd` and gives it up here, exactly as with
        // the ring-based close.
        unsafe { libc::close(fd) };
    }

    /// `true` if SQEs wait in the submission queue for the next
    /// `io_uring_enter`: a system call made directly now would reach the
    /// kernel before them (see [`Driver::try_send_to`](super::Driver::try_send_to)).
    #[inline(always)]
    pub(crate) fn has_queued_submissions(&mut self) -> bool {
        !self.ring.sq_is_empty()
    }

    /// `true` if an SQE that a send made at once must not overtake waits
    /// for the next `io_uring_enter`: anything but a receive (see
    /// [`submits_later`]). Queued receives alone do not hold a send back.
    #[inline(always)]
    pub(crate) fn blocks_direct_send(&self) -> bool {
        // The usual case first: nothing queued at all.
        !self.ring.sq_is_empty() && self.ring.sq_holds(self.ordered_mark)
    }

    /// Hands every queued SQE to the kernel now. TSan builds call it before
    /// each close(2), and the send queue before its `sendmmsg(2)` (see
    /// `net::sendq`), for the reason given at
    /// [`Driver::try_send_to`](super::Driver::try_send_to).
    ///
    /// Queued SQEs name descriptors by number, and the kernel looks the
    /// number up only when it takes the SQE. Once close(2) returns, another
    /// thread can get the same number for a new socket, and a receive still
    /// in the queue would take that socket's data. (A close through the ring
    /// comes after those SQEs in the same queue, so it needs no such step.)
    pub(crate) fn submit_queued(&mut self) {
        let mut attempts = 0u32;
        while !self.ring.sq_is_empty() {
            match self.enter(0, None) {
                Ok(()) => {}
                Err(e) => match e.raw_os_error() {
                    Some(libc::EINTR) => {}
                    // Completion queue backed up: make room, then retry.
                    Some(libc::EBUSY) | Some(libc::EAGAIN) => self.reap(),
                    _ => super::event_loop_failed("io_uring submit", e),
                },
            }
            attempts += 1;
            assert!(
                attempts < 100_000,
                "giong: unable to make progress submitting to io_uring"
            );
        }
    }

    /// See [`Driver::sends_to`](super::Driver::sends_to).
    pub(crate) fn sends_to(&self) -> bool {
        self.send_to
    }

    pub(crate) fn pool(&self) -> &Rc<BufPool> {
        &self.pool
    }

    // ------------------------------------------------------------------ park

    /// `true` if completions are waiting to be collected in the completion
    /// queue. Makes no system call, except when the kernel flags deferred
    /// work (`IORING_SQ_TASKRUN`).
    ///
    /// That work becomes completions only in an `io_uring_enter` that asks
    /// for them, and the flag alone is not trusted: it can stay set after
    /// the work has run (seen on Linux 6.18 with `DEFER_TASKRUN`, with an
    /// empty work list and nothing in the completion queue). Reported as
    /// work, it kept a spinning worker turning forever: 100% CPU, never
    /// blocking, and never reaching anything checked after it. So the work
    /// is run here and the completion queue decides.
    pub(crate) fn has_completions(&mut self) -> bool {
        if !self.ring.cq_is_empty() {
            return true;
        }
        if !self.ring.taskrun() {
            return false;
        }
        // Failures are those of `park`; the next `park` reports them.
        let _ = self.enter(0, None);
        !self.ring.cq_is_empty()
    }

    /// Updates the saturation score after a park that brought completions.
    /// `waiting`: completions, or task work that makes them, had arrived
    /// while the worker ran its tasks, before the park entered the kernel.
    #[inline]
    fn note_busy(&mut self, waiting: bool) {
        let reaped = mem::replace(&mut self.recv_reaped, 0);
        if reaped >= BUSY_BATCH || self.watch {
            self.note_busy_now(waiting, reaped);
        }
    }

    #[inline(never)]
    fn note_busy_now(&mut self, waiting: bool, reaped: u32) {
        // A busy turn brought data for many readers, and found it waiting:
        // multishot receives show it as data that arrived while the worker
        // ran its tasks; single-shot ones (which wait in no poll) as
        // receives that completed in the park that submitted them, nearly
        // all of them (on a worker that keeps up, a quarter of them waiting
        // for their data costs more than multishot receives). A turn with
        // few receive completions is never busy, however many other ones it
        // brought: a single-shot receive costs the reader a turn before its
        // data comes back, which only pays off when that turn serves many
        // streams. (Counting every completion switched a server writing
        // 64 KiB answers to 16 clients, its sends completing all the time,
        // and raised its median latency by a tenth.)
        let batch = reaped >= BUSY_BATCH;
        // Once single-shot receives run, they are the measure: a turn in
        // which more than an eighth of them waited for their data is not
        // busy, whatever else was waiting.
        let busy = batch
            && match self.once_done {
                0 => waiting,
                done => self.once_inline * 8 >= done * 7,
            };
        let confirmed = busy && self.once_done > 0;
        // Single-shot receives completed in quiet turns before this one
        // count with it: they were not busy either.
        self.once_done = 0;
        self.once_inline = 0;
        self.saturation.note(busy, confirmed);
        #[cfg(test)]
        if let Some(on) = self.force_saturation {
            self.saturation = Saturation {
                score: if on { BUSY_ON + BUSY_QUIET } else { 0 },
                on,
                ..Saturation::default()
            };
        }
        self.once_now = match self.recv_mode {
            RecvMode::Adaptive => self.saturation.on,
            RecvMode::Multishot => false,
            RecvMode::Single => true,
        };
        self.watch = self.saturation.score != 0 || batch;
    }

    /// Whether a stream's receive is armed single-shot now.
    ///
    /// A multishot receive stays in the socket's wait queue: each message
    /// that arrives wakes it, the kernel runs the receive as task work at
    /// the next `io_uring_enter`, then tries again to find the socket empty.
    /// That is the cheapest way while the worker keeps up, since a reader
    /// usually asks before its data is there. On a saturated worker (most
    /// turns lately found new work waiting when they ended) a reader asks
    /// late, its data is already in the socket, and a single-shot receive
    /// armed then completes as it is submitted, with no wake-up and no
    /// retry. Single-shot receives take whole pool buffers, so they are
    /// used only while at least a quarter of the pool is free, and while the
    /// ring of whole buffers can get one: the free buffers may all sit in
    /// the packed ring, published to the kernel for multishot receives,
    /// and a reader that waited for a whole one would wait for ever (no
    /// multishot receive left to take the packed ones and hand them back).
    #[inline]
    pub(crate) fn recv_once(&self) -> bool {
        self.once_now
            && (self.recv_mode == RecvMode::Single
                || (self.pool.free() * 4 >= self.pool.count() as usize
                    && self.pool.ensure_published(Some(RingId::Whole))))
    }

    /// Ends multishot stream receive `key` while receives are armed
    /// single-shot (see [`recv_once`](Self::recv_once)), so that the
    /// stream's next receive is armed that way. Called as its reader takes
    /// data, so a stream switches on its next message.
    #[cold]
    #[inline(never)]
    fn settle_recv(&mut self, key: usize) {
        if !self.recv_once() {
            return;
        }
        if let Some(OpState::Multi(m)) = self.ops.get(key) {
            if m.multishot && m.armed && !m.pausing {
                self.restart_multi(key);
                #[cfg(test)]
                {
                    self.recv_counts[2] += 1;
                }
            }
        }
    }

    fn arm_wake(&mut self) {
        let buf = &mut *self.wake_buf as *mut u64 as *mut u8;
        let sqe = Sqe::read(self.wake_fd, buf, 8, 0).user_data(UD_WAKE);
        self.wake_armed = true;
        self.push(sqe);
    }

    /// `park(Park::Poll)` when it would do nothing but count the turn: the
    /// wake-up read is armed, nothing waits to be dropped, no SQE is queued,
    /// the kernel has no task work or overflowed completions waiting, and
    /// no completion waits to be reaped. A busy worker whose tasks wake
    /// each other without I/O polls before every batch; this test, inlined
    /// into the event loop, spares it the call.
    ///
    /// `defer`: the poll of a busy event loop, which goes on to run more
    /// tasks. It may leave queued receives for the next enter, a few times
    /// in a row (see [`defer_receives`](Self::defer_receives)).
    #[inline(always)]
    pub(crate) fn poll_is_idle(&mut self, defer: bool) -> bool {
        if !(self.wake_armed || self.closing)
            || !self.graveyard.is_empty()
            || self.starved_recvs.live != 0
        {
            return false;
        }
        let busy = self.ring.kernel_holds_work();
        if busy || !self.ring.cq_is_empty() {
            return false;
        }
        if !self.ring.sq_is_empty() && !(defer && self.defer_receives()) {
            return false;
        }
        self.turn = self.turn.wrapping_add(1);
        true
    }

    /// Whether a busy poll leaves the queued SQEs for the next
    /// `io_uring_enter`, which the event loop makes before it sleeps or at
    /// its next busy poll: only receives are queued (a client's read
    /// re-armed after a reply, say), fewer than [`DEFER_POLLS_MAX`] busy
    /// polls in a row have left them, and stream receives are not armed
    /// single-shot (a saturated worker's receives find their data at once,
    /// and are submitted at once). Entering only to arm a receive costs a
    /// system call; arming it a few batches of tasks later costs nothing,
    /// since data that arrives meanwhile waits in the socket, and sends made
    /// at once may overtake receives (see
    /// [`blocks_direct_send`](Self::blocks_direct_send)).
    #[inline(never)]
    fn defer_receives(&mut self) -> bool {
        if self.poll_deferred >= DEFER_POLLS_MAX || self.once_now || self.blocks_direct_send() {
            return false;
        }
        self.poll_deferred += 1;
        true
    }

    /// Enters the kernel: submits queued SQEs, optionally waits, then dispatches
    /// completions. Returns resources that must be dropped outside the driver.
    pub(crate) fn park(&mut self, mode: Park) -> Vec<Box<dyn Any>> {
        // Receives that waited for a whole buffer take those that came
        // back, in the turn that ends here (see `submit_starved`).
        let mode = if self.starved_recvs.live != 0 && self.submit_starved() {
            Park::Poll
        } else {
            mode
        };
        self.turn = self.turn.wrapping_add(1);
        if !self.wake_armed && !self.closing {
            self.arm_wake();
        }
        // Whether work arrived while the worker ran its tasks (see
        // `note_busy`). A worker that polls has more tasks to run anyway.
        let mut waiting = true;
        let res = match mode {
            Park::Poll => {
                let queued = self.ring.sq_len();
                let pending = self.ring.kernel_holds_work();
                if queued > 0 || pending {
                    self.enter(0, None)
                } else {
                    Ok(())
                }
            }
            Park::Wait(timeout) => {
                // Only looked at while the worker may be getting busy.
                if self.watch {
                    waiting = self.ring.taskrun() || !self.ring.cq_is_empty();
                }
                self.enter(1, timeout)
            }
        };
        if let Err(e) = res {
            match e.raw_os_error() {
                // Interrupted, timed out, or completion queue backed up (drained below).
                Some(libc::EINTR) | Some(libc::ETIME) | Some(libc::EBUSY) | Some(libc::EAGAIN) => {}
                _ => super::event_loop_failed("io_uring_enter", e),
            }
        }
        // `reap`, and the saturation score of a park that brought
        // completions (one that brought none changes nothing).
        let ready = self.ring.cq_len();
        if ready != 0 {
            // As many as a full pass of the kernel's, with more flagged:
            // the rest of the batch is collected now (see `drain_deferred`).
            if ready >= DRAIN_MIN && self.ring.taskrun() {
                self.drain_deferred();
            }
            self.reap_now();
            self.note_busy(waiting);
        }
        mem::take(&mut self.graveyard)
    }

    /// Collects the completions an enter left as deferred task work.
    ///
    /// Under `DEFER_TASKRUN`, Linux 6.13 and newer run at most
    /// `max(20, want)` items of a ring's deferred task work in a pass
    /// (`IO_LOCAL_TW_DEFAULT_MAX`), and flag the rest with
    /// `IORING_SQ_TASKRUN` for the next enter. An enter that asks for
    /// completions makes one pass when it waits and one more when it also
    /// submits, and a park waits for one completion, so it brought 20 or 40
    /// of the receives that had data: a worker with 64 busy connections
    /// answered 40 a turn, the others a turn late, and the flag left up
    /// read as saturation
    /// ([`note_busy`](Self::note_busy)), which moved the streams to
    /// single-shot receives, two turns per request. Entering again while
    /// the flag stays up and the enters bring completions gathers the whole
    /// batch into the turn: 64 answers a turn, 15% more requests a second
    /// on one core (`bench/results/defer-drain/`). Kernels before 6.13 and
    /// the other ring tiers run all their task work in one enter and never
    /// leave the flag up, so nothing changes there.
    ///
    /// Only a park that brought [`DRAIN_MIN`] completions looks: the flag
    /// is also up when work arrived while the enter ran (an accepted
    /// connection's first bytes, the answer to a send), and fetching that
    /// at once would add an enter to turns that have little to do, one per
    /// connection made and closed in the `conn-churn` count. In a turn
    /// that large the enter is a small part, and it pays there too: with
    /// 16 busy connections no pass is full, but a park that brought 16
    /// sends' completions and a few receives fetches the receives that
    /// came meanwhile, and the p99 of 1 KB answers was 11% lower
    /// (`bench/results/defer-drain/`, which also has the gates that were
    /// tried and dropped).
    ///
    /// Bounded: the flag can stay set after the work has run (see
    /// [`has_completions`](Self::has_completions)), so an enter that brings
    /// nothing ends the loop, and [`DRAIN_ENTERS_MAX`] ends it under a
    /// flood.
    ///
    /// Except for silent items: an operation submitted with a linked
    /// timeout (`submit_op_linked`) that completes leaves the end of that
    /// timeout as one more item of task work, which posts no completion.
    /// A pass can be made of those alone, and the completions queued behind
    /// them then waited for a later park, behind that turn's own: with 64
    /// connections reading under a deadline, some were not served for a
    /// dozen turns (`bench/results/waited-first/`). So an enter that brings
    /// nothing ends the loop only once a pass's worth of them is accounted
    /// for: as many as linked operations went to the kernel with this park
    /// (`links_sent`), which is how many such items a turn makes while the
    /// load stays as it is.
    #[inline(never)]
    fn drain_deferred(&mut self) {
        let mut silent = if self.links_turn == self.turn {
            self.links_sent
        } else {
            0
        };
        for _ in 0..DRAIN_ENTERS_MAX {
            let tail = self.ring.cq_ready();
            if self.enter(0, None).is_err() {
                break;
            }
            if self.ring.cq_ready() == tail {
                if silent < DRAIN_MIN {
                    break;
                }
                silent -= DRAIN_MIN;
            }
            if !self.ring.taskrun() {
                break;
            }
        }
    }

    /// `io_uring_enter`: submits every queued SQE, then waits until `want`
    /// completions are ready (0: does not wait), for at most `timeout`.
    ///
    /// The same as the `io-uring` crate's `submit_and_wait` and
    /// `submit_with_args`, except that it enters through the registered ring
    /// where there is one: the crate remembers a registration only in the
    /// short-lived `Submitter` that made it.
    fn enter(&mut self, want: u32, timeout: Option<Duration>) -> io::Result<()> {
        self.poll_deferred = 0;
        let to_submit = self.ring.sq_len() as u32;
        let pending = self.ring.kernel_holds_work();
        let (fd, mut flags) = match self.registered_ring {
            Some(index) => (index as i32, ENTER_REGISTERED_RING),
            None => (self.ring.as_raw_fd(), 0),
        };
        // Deferred task work and overflowed completions are only processed
        // by an enter that asks for completions.
        if want > 0 || pending {
            flags |= self.getevents;
        }
        let ts;
        let arg;
        let (arg_ptr, arg_len) = match timeout {
            None => (std::ptr::null::<GeteventsArg>(), 0),
            Some(d) => {
                ts = KernelTimespec {
                    tv_sec: d.as_secs().min(i64::MAX as u64) as i64,
                    tv_nsec: i64::from(d.subsec_nanos()),
                };
                arg = GeteventsArg {
                    sigmask: 0,
                    sigmask_sz: 0,
                    min_wait_usec: 0,
                    ts: &ts as *const KernelTimespec as u64,
                };
                flags |= ENTER_EXT_ARG;
                (&arg as *const GeteventsArg, mem::size_of::<GeteventsArg>())
            }
        };
        // SAFETY: the SQEs up to the published tail are complete (`push`),
        // and `arg_ptr` is null or points at a `GeteventsArg` (and its
        // timespec) that outlives the call.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_io_uring_enter,
                fd,
                to_submit,
                want,
                flags,
                arg_ptr,
                arg_len,
            )
        };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Dispatches every completion currently in the completion queue.
    /// Handles every completion waiting. Called on every turn, and on a
    /// busy worker usually with none: that test is inline, the work out of
    /// line.
    #[inline]
    fn reap(&mut self) {
        if !self.ring.cq_is_empty() {
            self.reap_now();
        }
    }

    /// [`reap`](Self::reap)'s work. Completions are handled where the
    /// kernel wrote them, each slot given back as it is read: no copy into
    /// a batch first.
    #[inline(never)]
    fn reap_now(&mut self) {
        loop {
            let tail = self.ring.cq_ready();
            if self.ring.cq_done_to(tail) {
                break;
            }
            if self.ops.len() >= OPS_PREFETCH_MIN {
                self.prefetch_ops(tail);
            }
            while let Some((user_data, res, flags)) = self.ring.next_cqe(tail) {
                // Out of the way of `dispatch`: a bundle's completion becomes
                // the completion of its last piece, after the pieces before
                // it are queued.
                let (res, flags) = if self.recv_bundles {
                    self.unbundle(user_data, res, flags)
                } else {
                    (res, flags)
                };
                self.dispatch(user_data, res, flags);
            }
            if !self.to_pause.is_empty() {
                self.pause_now();
            }
            // Free buffers that are not in the ring yet go in before the
            // kernel can take more; only when there are none is the data of
            // streams nobody is reading moved out of the pool.
            let after = mem::take(&mut self.after_batch);
            if after != 0 {
                self.after_batch(after);
            }
            if self.heap_queued != 0 || self.heap_pressure || self.pool.packed_starved() {
                self.check_heap();
            }
            self.pool.refill();
        }
        // A completion that comes later is of an operation that waited.
        self.entered_from = self.ring.sq_pushed();
    }

    /// What a batch of completions left to do once it is through (the bits
    /// of `after_batch`). Rare: out of line.
    #[cold]
    #[inline(never)]
    fn after_batch(&mut self, after: u8) {
        if after & KEPT_BACK != 0 {
            for waker in self.inline_wakes.drain(..) {
                waker.wake();
            }
        }
        if after & STARVED != 0 && self.pool.no_spare() {
            self.evacuate();
        }
    }

    /// With many operations in flight (many connections), the slot of each
    /// completion is likely cold in the cache: starts loading the slots of
    /// a batch's completions (those before `tail`, up to
    /// [`OPS_PREFETCH_MAX`]) before the batch is handled, so that their
    /// misses overlap instead of coming one at a time. Out of line, so that
    /// the usual batch pays one test for it.
    #[inline(never)]
    fn prefetch_ops(&self, tail: u32) {
        for user_data in self.ring.peek_user_data(tail, OPS_PREFETCH_MAX) {
            // Plain keys only: tagged values (bit 63 or 62) are not slots.
            if user_data < LINKED {
                self.ops.prefetch(user_data as usize);
            }
        }
    }

    /// Cancels the multishot receives that `dispatch` found too far ahead
    /// of their readers (rare: out of line).
    #[cold]
    #[inline(never)]
    fn pause_now(&mut self) {
        let mut to_pause = mem::take(&mut self.to_pause);
        for &key in &to_pause {
            self.push(Sqe::async_cancel(key as u64).user_data(UD_IGNORE));
        }
        to_pause.clear();
        self.to_pause = to_pause;
    }

    /// With [`IoUringFeature::RecvBundles`]: turns the completion of a
    /// receive bundle into the completion of its last piece, as a single
    /// receive into that buffer would have posted it (its bytes, its buffer,
    /// `IORING_CQE_F_BUF_MORE` if the buffer has room left), after queueing
    /// the pieces before it on the receive. [`dispatch`](Self::dispatch)
    /// then deals with that last piece as with any other. Other completions
    /// pass through unchanged. Out of line, so that `dispatch` stays as it
    /// was.
    ///
    /// The leading pieces follow the rule `dispatch` applies to every piece:
    /// while the reader is behind (its oldest piece came in an earlier turn)
    /// and the pool is low, they go to the heap instead of holding pool
    /// buffers. A bundle can take up to 256 buffers.
    #[inline(never)]
    fn unbundle(&mut self, user_data: u64, res: i32, flags: u32) -> (i32, u32) {
        if res <= 0 || user_data >= UD_LINK {
            return (res, flags);
        }
        let Some(bid) = uring::buffer_select(flags) else {
            return (res, flags);
        };
        let Some(OpState::Multi(m)) = self.ops.get_mut(user_data as usize) else {
            return (res, flags);
        };
        if !m.bundle {
            return (res, flags);
        }
        let turn = self.turn as u32;
        let pool = &self.pool;
        // Whether leading pieces go to the heap: worked out at the first
        // one, since most bundles (small messages) have none.
        let mut to_heap = None;
        let (last_bid, last_len, room_left) = pool.received_bundle(bid, res, |bid, off, len| {
            let to_heap = *to_heap.get_or_insert_with(|| {
                matches!(
                    m.queue.front(),
                    Some(Queued::Piece { turn: t, .. }) if *t != turn
                ) && pool.free() * 4 < pool.count() as usize
            });
            if m.orphan {
                pool.release(bid);
            } else if to_heap {
                m.queue
                    .push_back(Queued::Heap(pool.copy_out(bid, off, len)));
                pool.release(bid);
                self.recv_copied += u64::from(len);
                self.heap_queued += len as usize;
            } else {
                m.queue.push_back(Queued::Piece {
                    bid,
                    off,
                    len,
                    turn,
                });
                self.pooled_queued += 1;
            }
        });
        // The buffer id sits in the upper 16 bits (`IORING_CQE_BUFFER_SHIFT`).
        let mut flags = (flags & 0xffff) | (u32::from(last_bid) << 16);
        if room_left {
            flags |= F_BUF_MORE;
        } else {
            flags &= !F_BUF_MORE;
        }
        (last_len as i32, flags)
    }

    fn dispatch(&mut self, user_data: u64, res: i32, flags: u32) {
        // Every `UD_*` value has bit 63 set, a linked operation bit 62: one
        // test sends them out of line, and a plain key's path stays short.
        if user_data >= LINKED {
            return self.dispatch_tagged(user_data, res, flags);
        }
        let more = uring::more(flags);
        if !more {
            self.inflight = self.inflight.saturating_sub(1);
        }
        let key = user_data as usize;
        // A descriptor an ignored open produced: nobody will take it.
        let mut orphan_fd = None;
        let remove = match self.ops.get_mut(key) {
            None => false,
            Some(OpState::Single(lc, _, mark)) => {
                // Submitted by the visit to the kernel this batch comes
                // from, and done at once: its task was served in the turn
                // that just ended, so it goes behind the tasks whose
                // operations were waiting (see `inline_wakes`).
                if (mark.wrapping_sub(self.entered_from) as i32) > 0
                    && !more
                    && matches!(lc, Lifecycle::Waiting(_))
                    && (!self.ring.cq_is_empty() || !self.inline_wakes.is_empty())
                {
                    if let Lifecycle::Waiting(waker) = mem::replace(lc, Lifecycle::Done(res, flags))
                    {
                        self.inline_wakes.push(waker);
                        self.after_batch |= KEPT_BACK;
                    }
                    false
                } else {
                    let remove;
                    (remove, orphan_fd) =
                        Self::single_cqe(lc, res, flags, more, &mut self.graveyard);
                    remove
                }
            }
            Some(OpState::Multi(m)) => {
                if !more {
                    m.armed = false;
                    if !m.multishot && m.kind == MultiKind::Recv && !m.datagrams {
                        // A single-shot stream receive: did it find
                        // its data in the socket when submitted?
                        self.once_done = self.once_done.saturating_add(1);
                        if m.armed_turn == self.turn as u32 {
                            self.once_inline = self.once_inline.saturating_add(1);
                            // The kernel posts the completions of what this
                            // visit submitted before those of operations
                            // that were waiting in it, although the tasks
                            // behind the second kind have waited longer:
                            // they were not served in the turn that just
                            // ended. So this one's task is woken after the
                            // rest of the batch, in its order among its kind.
                            if !self.ring.cq_is_empty() || !self.inline_wakes.is_empty() {
                                if let Some(waker) = m.waker.take() {
                                    self.inline_wakes.push(waker);
                                    self.after_batch |= KEPT_BACK;
                                }
                            }
                        }
                    }
                }
                // What a receive brought: account for its buffer
                // first, in the order the kernel posted completions.
                let item = match uring::buffer_select(flags) {
                    Some(bid) if m.kind == MultiKind::Recv => {
                        self.recv_reaped = self.recv_reaped.wrapping_add(1);
                        let more_in_buf = flags & F_BUF_MORE != 0;
                        match self.pool.received(m.ring, bid, res, more_in_buf) {
                            Received::Data { bid, off, len } => Queued::Piece {
                                bid,
                                off,
                                len,
                                turn: self.turn as u32,
                            },
                            Received::Nothing => Queued::Raw(res),
                        }
                    }
                    _ => Queued::Raw(res),
                };
                if m.orphan {
                    Self::release(&self.pool, m.kind, item);
                    // (A poll request of a stream at rest goes last.)
                    !more && !m.rest.polls()
                } else {
                    let paused = !more && mem::replace(&mut m.pausing, false);
                    let recv = m.kind == MultiKind::Recv;
                    if recv && res == -libc::ENOBUFS {
                        // The ring ran dry. Not an error for the reader (its
                        // next poll re-arms); keep more buffers in the ring,
                        // and free up buffers after this batch.
                        self.pool.ran_dry(m.ring);
                        self.after_batch |= STARVED;
                        if m.ring == RingId::Whole {
                            // Receives of one buffer armed in this turn
                            // wait for theirs (see `defer_recv`).
                            self.whole_dry = self.turn;
                        }
                        #[cfg(test)]
                        if !m.multishot && !m.datagrams {
                            self.starved_counts[0] += 1;
                        }
                        Self::release(&self.pool, m.kind, item);
                    } else if paused && res == -libc::ECANCELED {
                        // The cancellation we asked for when pausing.
                        Self::release(&self.pool, m.kind, item);
                        if m.rest.polls() {
                            // At rest: the poll request wakes the reader.
                            return;
                        }
                    } else {
                        let limit = match m.kind {
                            MultiKind::Accept => ACCEPT_BACKLOG_LIMIT,
                            MultiKind::Recv => self.recv_limit,
                        };
                        // Behind: the oldest unread piece was already
                        // there in an earlier turn, so the reader ran
                        // and did not take it.
                        let behind = matches!(
                            m.queue.front(),
                            Some(Queued::Piece { turn, .. }) if *turn != self.turn as u32
                        );
                        let pool_low = self.pool.free() * 4 < self.pool.count() as usize;
                        match item {
                            Queued::Piece { bid, off, len, .. }
                                if m.queue.len() >= limit && behind && pool_low =>
                            {
                                // Nobody is keeping up with this stream, and
                                // others need buffers: do not let it sit on
                                // pool buffers.
                                m.queue
                                    .push_back(Queued::Heap(self.pool.copy_out(bid, off, len)));
                                self.pool.release(bid);
                                self.recv_copied += u64::from(len);
                                self.heap_queued += len as usize;
                            }
                            item => {
                                if let Queued::Piece { .. } = item {
                                    self.pooled_queued += 1;
                                }
                                m.queue.push_back(item);
                            }
                        }
                        // Pause when the backlog reaches the limit — and ask again
                        // each time it grows by another `limit`, in case an
                        // earlier cancellation did not take.
                        // (The queue is never empty here: the length test
                        // first spares the usual completion a division.)
                        let queued = m.queue.len();
                        if m.armed && queued >= limit && queued % limit == 0 {
                            m.pausing = true;
                            self.to_pause.push(key);
                        }
                    }
                    if let Some(waker) = m.waker.take() {
                        waker.wake();
                    }
                    false
                }
            }
        };
        if remove {
            self.ops.remove(key);
        }
        if let Some(fd) = orphan_fd {
            self.close_fd(fd);
        }
    }

    /// [`dispatch`](Self::dispatch) for a `user_data` that is not a plain
    /// key: one of the `UD_*` values, or an operation submitted with a
    /// linked timeout (see [`LINKED`]).
    #[inline(never)]
    fn dispatch_tagged(&mut self, user_data: u64, res: i32, flags: u32) {
        if user_data == UD_LINK {
            // A linked timeout that fired, or one the kernel reports
            // anyway: not counted in flight (see `UD_LINK`).
            return;
        }
        let more = uring::more(flags);
        if !more {
            self.inflight = self.inflight.saturating_sub(1);
        }
        match user_data {
            UD_IGNORE => {}
            UD_WAKE => self.wake_armed = false,
            UD_CLOSE => self.pending_closes -= 1,
            watch if watch & WATCH != 0 => self.watched((watch & !WATCH) as usize),
            room if (room >> 32) as u32 & ROOM != 0 => self.dispatch_room(room, res, more),
            linked => self.dispatch_linked(linked, res, flags, more),
        }
    }

    /// [`dispatch_tagged`](Self::dispatch_tagged) for an operation
    /// submitted with a linked timeout (see [`LINKED`]).
    fn dispatch_linked(&mut self, user_data: u64, res: i32, flags: u32, more: bool) {
        let key = user_data as u32 as usize;
        let remove;
        let orphan_fd;
        match self.ops.get_mut(key) {
            Some(OpState::Single(lc, generation, mark))
                if op_user_data(key, *generation) == user_data =>
            {
                // As in `dispatch`: done in the visit to the kernel that
                // submitted it, it goes behind those that were waiting.
                if (mark.wrapping_sub(self.entered_from) as i32) > 0
                    && !more
                    && matches!(lc, Lifecycle::Waiting(_))
                    && (!self.ring.cq_is_empty() || !self.inline_wakes.is_empty())
                {
                    if let Lifecycle::Waiting(waker) = mem::replace(lc, Lifecycle::Done(res, flags))
                    {
                        self.inline_wakes.push(waker);
                        self.after_batch |= KEPT_BACK;
                    }
                    return;
                }
                (remove, orphan_fd) = Self::single_cqe(lc, res, flags, more, &mut self.graveyard);
            }
            // Not the operation this completion is for; it never happens, a
            // linked operation's slot is freed only by its own completion.
            _ => return,
        }
        if remove {
            self.ops.remove(key);
        }
        if let Some(fd) = orphan_fd {
            self.close_fd(fd);
        }
    }

    /// [`dispatch_tagged`](Self::dispatch_tagged) for a wait for room (see
    /// [`submit_room`](Self::submit_room)).
    #[cold]
    fn dispatch_room(&mut self, user_data: u64, res: i32, more: bool) {
        let key = user_data as u32 as usize;
        let (lc, fd) = match self.ops.get_mut(key) {
            Some(OpState::Single(lc, generation, fd))
                if op_user_data(key, *generation) == user_data =>
            {
                (lc, *fd as RawFd)
            }
            // The last completion of a wait that was over before.
            _ => return,
        };
        let mut res = res;
        let says_nothing = res > 0 && res & ENDS_WAIT_FOR_ROOM == 0;
        if says_nothing && !more && matches!(lc, Lifecycle::Waiting(_)) {
            // A single-shot request, as a send begins with: the wait goes on
            // with one that stays.
            let sqe = Sqe::poll_add_multi(fd, libc::POLLOUT as u32);
            self.push(sqe.user_data(user_data));
            return;
        }
        if says_nothing && more {
            // The peer has closed its sending side, which is known. Up to
            // Linux 6.0.9 that is all it says even if there was room before
            // this completion was posted, and the socket tells of that once.
            // Whoever finds none here is told of the next.
            let mut now = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one valid `pollfd`, and a timeout of zero. The future
            // that waits keeps the socket open.
            if !matches!(lc, Lifecycle::Waiting(_)) || unsafe { libc::poll(&mut now, 1, 0) } < 1 {
                return;
            }
            res = i32::from(now.revents);
        }
        let waiting = match lc {
            Lifecycle::Waiting(_) => true,
            // Dropped, and cancelled then: the slot goes with the last one.
            Lifecycle::Ignored { .. } if !more => false,
            // Over, and its future has yet to see it.
            _ => return,
        };
        let for_send = (user_data >> 32) as u32 & FOR_SEND != 0;
        let (res, flags) = match res {
            0.. if for_send => (-libc::EAGAIN, F_ROOM),
            res => (res, 0),
        };
        if Self::complete(lc, res, flags, false, &mut self.graveyard) {
            self.ops.remove(key);
        }
        if waiting && more {
            self.push(Sqe::async_cancel(user_data).user_data(UD_IGNORE));
        }
    }

    /// A completion of single-shot operation `lc`: [`complete`](Self::complete),
    /// and the descriptor an ignored open produced, which nobody will take
    /// and the caller closes.
    fn single_cqe<D: Leftover>(
        lc: &mut Lifecycle<D>,
        res: i32,
        flags: u32,
        more: bool,
        graveyard: &mut Vec<D>,
    ) -> (bool, Option<RawFd>) {
        let mut orphan_fd = None;
        if let Lifecycle::Ignored {
            closes_result: true,
            ..
        } = lc
        {
            if !more && res >= 0 {
                orphan_fd = Some(res);
            }
        }
        (Self::complete(lc, res, flags, more, graveyard), orphan_fd)
    }

    /// Records a completion of single-shot operation `lc`. Returns `true` if
    /// its slab entry can go.
    ///
    /// A zero-copy send completes twice: first with its result and
    /// `IORING_CQE_F_MORE`, then with a notification once the kernel no
    /// longer reads the buffer. A future with a [`ZeroCopyHold`] gets the
    /// result at the first (see [`poll_op`](Self::poll_op)), any other at
    /// the second.
    fn complete<D: Leftover>(
        lc: &mut Lifecycle<D>,
        res: i32,
        flags: u32,
        more: bool,
        graveyard: &mut Vec<D>,
    ) -> bool {
        if more {
            // The result of a zero-copy send; the notification follows. A
            // dropped send stays `Ignored`: its buffer waits for it too.
            // The task is woken now, so that a future with a hold collects
            // the result here instead of at the notification, which comes
            // only once the peer has acknowledged every byte (up to a
            // delayed acknowledgement, 40 ms, later).
            if matches!(lc, Lifecycle::Waiting(_)) {
                if let Lifecycle::Waiting(waker) = mem::replace(lc, Lifecycle::Done(res, flags)) {
                    waker.wake_by_ref();
                    *lc = Lifecycle::Sent(waker, res, flags & !F_MORE);
                }
            }
            return false;
        }
        let done = match *lc {
            Lifecycle::Sent(_, sent, sent_flags) if flags & F_NOTIF != 0 => {
                let copied = if res as u32 & NOTIF_COPIED != 0 {
                    ZC_COPIED
                } else {
                    0
                };
                Lifecycle::Done(sent, sent_flags | copied)
            }
            _ => Lifecycle::Done(res, flags),
        };
        match mem::replace(lc, done) {
            Lifecycle::Waiting(waker) | Lifecycle::Sent(waker, ..) => {
                waker.wake();
                false
            }
            Lifecycle::Ignored { data, .. } => {
                if let Some(data) = data {
                    if flags & F_NOTIF != 0 && res as u32 & NOTIF_COPIED != 0 {
                        if let Some(hold) = data.as_hold() {
                            hold.copied.set(true);
                        }
                    }
                    graveyard.push(data);
                }
                true
            }
            Lifecycle::Done(..) => false,
        }
    }

    // -------------------------------------------------------------- teardown

    /// Drains batched closes, cancels remaining I/O, and waits for its buffers.
    ///
    /// Returns `true` once no operation is in flight any more. On `false` the
    /// caller must leak the driver and the buffer pool instead of freeing them.
    pub(crate) fn shutdown(&mut self) -> bool {
        self.closing = true;
        // Rounds in a row that brought no completion.
        let mut quiet = 0;
        while quiet < 100 {
            let before = self.inflight;
            // Push out queued SQEs (cancels, closes) and collect completions:
            // in one call as many as are in flight. Asked for none, the
            // kernel runs twenty deferred completions a call and looks
            // through all that wait each time: the operations of a few
            // thousand tasks that were dropped just now took more calls
            // than this loop makes.
            let all = u32::try_from(self.inflight).unwrap_or(u32::MAX);
            match self.enter(all, Some(Duration::ZERO)) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EINTR | libc::EBUSY | libc::EAGAIN | libc::ETIME)
                    ) => {}
                Err(_) => {
                    self.drain_multis();
                    return false;
                }
            }
            self.reap();
            if self.inflight == 0 {
                self.drain_multis();
                return true;
            }
            if self.inflight < before {
                // More may be ready: none of what follows before they are in.
                quiet = 0;
                continue;
            }
            // A cancelled close can leave its descriptor open. Retrying a
            // failed close could also close a reused descriptor, so let the
            // batched closes finish before cancelling the remaining requests.
            //
            // Only now that nothing more comes in by itself: the kernel
            // looks for each request to cancel from the start of its table,
            // past every one cancelled already whose completion has not
            // been collected, so the call takes the square of their number
            // (8,000 of them: 40 s, in which no signal ends the process).
            if self.pending_closes == 0 {
                let _ = self.ring.cancel_all_sync(Duration::from_millis(10));
            }
            let _ = self.enter(1, Some(Duration::from_millis(10)));
            quiet += 1;
        }
        self.reap();
        self.drain_multis();
        self.inflight == 0
    }

    /// Closes the accepted descriptors and gives back the pool pieces that
    /// every multishot operation still holds. Its owner (a listener or
    /// stream) can outlive the runtime, and on a later runtime gets a new
    /// operation: what was queued here would never be taken.
    fn drain_multis(&mut self) {
        let pool = &self.pool;
        let mut pieces = 0;
        for op in self.ops.iter_mut() {
            if let OpState::Multi(m) = op {
                for item in mem::take(&mut m.queue) {
                    if let Queued::Piece { .. } = item {
                        pieces += 1;
                    }
                    Self::release(pool, m.kind, item);
                }
            }
        }
        self.pooled_queued -= pieces;
        self.heap_queued = 0;
    }

    pub(crate) fn take_graveyard(&mut self) -> Vec<Box<dyn Any>> {
        mem::take(&mut self.graveyard)
    }

    pub(crate) fn has_graveyard(&self) -> bool {
        !self.graveyard.is_empty()
    }

    /// SQEs whose final completion is still outstanding.
    pub(crate) fn inflight(&self) -> usize {
        self.inflight
    }

    /// Number of tracked operations (used by tests to detect leaks).
    pub(crate) fn tracked_ops(&self) -> usize {
        self.ops.len()
    }

    /// Received bytes moved out of the pool to the heap so far.
    pub(crate) fn recv_copied(&self) -> u64 {
        self.recv_copied
    }

    /// Kernel bugs worked around while setting the ring up.
    pub(crate) fn workarounds(&self) -> &[KernelWorkaround] {
        &self.workarounds
    }

    /// io_uring features this ring uses.
    pub(crate) fn features(&self) -> &[IoUringFeature] {
        &self.features
    }

    /// The smallest send that goes out without a copy, or `None` without
    /// [`IoUringFeature::ZeroCopySend`].
    pub(crate) fn zero_copy_min(&self) -> Option<usize> {
        self.zero_copy_min
    }
}

impl Drop for Uring {
    fn drop(&mut self) {
        // The thread's table holds a reference to the ring, which would keep
        // it (and its memory) alive until the thread exits.
        if let Some(index) = self.registered_ring {
            unregister_ring_fd(&self.ring, index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Closes go to the kernel with `IOSQE_ASYNC`, so that a cancellation
    /// can catch one before it runs.
    pub(super) static CLOSE_ASYNC: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// How many descriptors of this process refer to `path`.
    fn open_fds(path: &std::path::Path) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target == path)
            .count()
    }

    /// A worker counts as saturated only after a run of busy turns, stays
    /// so through a few quiet ones, and stops after a run of quiet turns.
    #[test]
    fn saturation_needs_a_run_of_busy_turns_and_has_hysteresis() {
        let mut s = Saturation::default();
        for _ in 0..BUSY_ON - 1 {
            s.note(true, false);
        }
        assert!(!s.on, "not yet saturated after {} busy turns", BUSY_ON - 1);
        s.note(true, true);
        assert!(s.on);
        // One quiet turn in twenty keeps it on.
        for _ in 0..100 {
            for _ in 0..19 {
                s.note(true, true);
            }
            s.note(false, false);
        }
        assert!(s.on);
        // So does a single quiet turn from the top ...
        s.note(false, false);
        assert!(s.on);
        // ... but not a run of them.
        s.note(false, false);
        s.note(false, false);
        assert!(!s.on);
        // A confirmed spell leaves the threshold where it was.
        assert_eq!(s.threshold, BUSY_ON);
        // One quiet turn in five never gets there: a worker that keeps up
        // most of the time is not saturated.
        let mut s = Saturation::default();
        for _ in 0..1000 {
            for _ in 0..4 {
                s.note(true, false);
            }
            s.note(false, false);
        }
        assert!(!s.on);
    }

    /// A saturated spell in which single-shot receives never paid off
    /// doubles the run of busy turns the next one needs, up to a limit; a
    /// spell in which they did brings it back.
    #[test]
    fn unconfirmed_saturation_backs_off() {
        let mut s = Saturation::default();
        let spell = |s: &mut Saturation, confirmed: bool| -> u16 {
            let mut turns = 0;
            while !s.on {
                s.note(true, false);
                turns += 1;
            }
            s.note(true, confirmed);
            while s.on {
                s.note(false, false);
            }
            turns
        };
        assert_eq!(spell(&mut s, false), BUSY_ON);
        assert_eq!(spell(&mut s, false), 2 * BUSY_ON);
        assert_eq!(spell(&mut s, false), 4 * BUSY_ON);
        for _ in 0..10 {
            spell(&mut s, false);
        }
        assert_eq!(s.threshold, BUSY_ON_MAX);
        assert_eq!(spell(&mut s, true), BUSY_ON_MAX);
        assert_eq!(s.threshold, BUSY_ON);
        assert_eq!(spell(&mut s, false), BUSY_ON);
    }

    /// A close whose future is dropped once it was submitted still closes
    /// the descriptor. It was cancelled like any other operation, and a
    /// close a kernel worker had not started yet then never ran.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_dropped_close_still_closes() {
        use std::future::Future;
        use std::sync::atomic::Ordering;
        use std::task::Context;

        let path = std::env::temp_dir().join(format!("giong-drop-close-{}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let path = path.canonicalize().unwrap();
        CLOSE_ASYNC.store(true, Ordering::Relaxed);
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    eprintln!("skipped: io_uring is not available");
                    return;
                }
                for _ in 0..100 {
                    let file = crate::fs::File::open(&path).await.unwrap();
                    let mut close = Box::pin(file.close());
                    let mut cx = Context::from_waker(std::task::Waker::noop());
                    // Submitted, then dropped, as when a timeout fires.
                    // (Under ThreadSanitizer the close is a close(2), done here.)
                    let _ = close.as_mut().poll(&mut cx);
                    drop(close);
                }
                // Let the driver run the closes.
                for _ in 0..200 {
                    if open_fds(&path) == 0 && crate::observe::worker_stats().tracked_ops == 0 {
                        break;
                    }
                    crate::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(
                    open_fds(&path),
                    0,
                    "a dropped close left its descriptor open"
                );
                assert_eq!(crate::observe::worker_stats().tracked_ops, 0);
            });
        CLOSE_ASYNC.store(false, Ordering::Relaxed);
        std::fs::remove_file(&path).unwrap();
        match run {
            // Blocked (Docker's seccomp profile), missing or too old (5.15):
            // the cases in which the automatic choice falls back to epoll.
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// Where the kernel puts the submission ring's flags word (the same in
    /// every ring of a kernel): `io_uring_params.sq_off.flags`, from a
    /// throwaway ring, since the `io-uring` crate keeps it private.
    fn sq_flags_offset() -> usize {
        // `struct io_uring_params`: 120 bytes; `sq_off` starts at byte 40,
        // and `flags` is its fifth `u32`.
        let mut params = [0u32; 30];
        // SAFETY: a zeroed `io_uring_params` for the kernel to fill.
        let fd = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1u32, params.as_mut_ptr()) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: the ring just made, closed once.
        unsafe { libc::close(fd as i32) };
        params[14] as usize
    }

    /// Only a kernel that reports `IORING_FEAT_NO_IOWAIT` is passed
    /// `IORING_ENTER_NO_IOWAIT`: an older one refuses an enter with a flag it
    /// does not know (`EINVAL`), which would stop the event loop.
    #[test]
    fn only_a_kernel_that_knows_the_flag_is_told_a_waiting_worker_is_idle() {
        let kept = matches!(std::env::var("GIONG_IOWAIT").as_deref(), Ok("on"));
        let told = if kept { 0 } else { ENTER_NO_IOWAIT };
        assert_eq!(getevents_flags(0), ENTER_GETEVENTS);
        assert_eq!(
            getevents_flags(uring::feat::SINGLE_MMAP | uring::feat::RECVSEND_BUNDLE),
            ENTER_GETEVENTS
        );
        assert_eq!(
            getevents_flags(uring::feat::NO_IOWAIT),
            ENTER_GETEVENTS | told
        );
        assert_eq!(
            getevents_flags(u32::MAX),
            ENTER_GETEVENTS | told,
            "no other feature changes the flags"
        );
    }

    /// The `iowait` ticks of every CPU, from the `cpu` line of `/proc/stat`.
    fn iowait_ticks() -> u64 {
        let stat = std::fs::read_to_string("/proc/stat").unwrap();
        let line = stat.lines().next().unwrap();
        // cpu user nice system idle iowait ...
        line.split_ascii_whitespace()
            .nth(5)
            .unwrap()
            .parse()
            .unwrap()
    }

    /// A worker that sleeps in `io_uring_enter` with its wake-up read pending
    /// is idle: the kernel must not count its CPU as waiting for I/O. Before
    /// the flag, a second of sleep added a second of `iowait` (100 ticks) on
    /// an idle machine, with a timeout or without one.
    ///
    /// It reads the whole machine's counters, which any other process's disk
    /// I/O moves too, so it runs only when asked:
    /// `cargo test -p giong --lib idle_not_as_waiting_for_io -- --ignored`.
    #[test]
    #[ignore = "reads the machine's /proc/stat: run it alone, on a quiet machine"]
    fn a_sleeping_worker_is_counted_as_idle_not_as_waiting_for_io() {
        use crate::driver::Driver;

        let told = crate::runtime::Builder::new()
            .workers(1)
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    return false;
                }
                crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                    Driver::Uring(d) => d.getevents & ENTER_NO_IOWAIT != 0,
                    _ => unreachable!(),
                })
            });
        if !matches!(told, Ok(true)) {
            eprintln!("skipped: no io_uring here, or a kernel before 6.15");
            return;
        }
        // With a timeout: the worker sleeps until its timer.
        let before = iowait_ticks();
        crate::runtime::Builder::new()
            .workers(1)
            .driver(crate::DriverKind::IoUring)
            .block_on(crate::time::sleep(Duration::from_secs(1)))
            .unwrap();
        let timed = iowait_ticks() - before;
        // Without one: only another thread's wake-up ends the sleep.
        let before = iowait_ticks();
        crate::runtime::Builder::new()
            .workers(1)
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                let (tx, rx) = crate::sync::oneshot::channel::<()>();
                let waker = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    let _ = tx.send(());
                });
                let _ = rx.await;
                waker.join().unwrap();
            })
            .unwrap();
        let untimed = iowait_ticks() - before;
        assert!(
            timed < 30 && untimed < 30,
            "a worker asleep for a second was counted as waiting for I/O: \
             {timed} ticks with a timeout, {untimed} without (100 = all of it)"
        );
    }

    /// A deferred-work flag the kernel left set with no work behind it is
    /// not reported as completions. It was, and a worker that spins before
    /// parking then turned forever at 100% CPU without blocking (seen on
    /// Linux 6.18, in about one of 70 runs streaming 10 million messages
    /// between two processes).
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stale_taskrun_flag_is_not_work() {
        use crate::driver::Driver;
        use std::sync::atomic::{AtomicU32, Ordering};

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    eprintln!("skipped: io_uring is not available");
                    return;
                }
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    // The submission ring's flags word, through a second
                    // mapping of the ring: the stale state, made on purpose.
                    let off = sq_flags_offset();
                    let len = off + 4;
                    // SAFETY: maps the ring's own pages (shared, offset 0 is
                    // IORING_OFF_SQ_RING); unmapped below.
                    let base = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            len,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_SHARED,
                            d.ring.as_raw_fd(),
                            0,
                        )
                    };
                    assert_ne!(base, libc::MAP_FAILED, "{}", io::Error::last_os_error());
                    // SAFETY: the flags word, inside the mapping and aligned.
                    let flags = unsafe { &*(base.cast::<u8>().add(off) as *const AtomicU32) };
                    const TASKRUN: u32 = 1 << 2; // IORING_SQ_TASKRUN
                    flags.fetch_or(TASKRUN, Ordering::SeqCst);
                    assert!(d.ring.taskrun());
                    let reported = d.has_completions();
                    flags.fetch_and(!TASKRUN, Ordering::SeqCst);
                    // SAFETY: mapped above.
                    unsafe { libc::munmap(base, len) };
                    assert!(
                        !reported,
                        "a stale IORING_SQ_TASKRUN counted as completions"
                    );
                });
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// Submits what is queued, with the wake-up read, and reaps what is done.
    /// From here on the worker's parks find that read armed and add none.
    ///
    /// A worker arms it as it first parks. A test that slept for a
    /// millisecond to have had a park did not always get one: on a machine
    /// that stood still between the making of the sleep and its first poll,
    /// the sleep was over at that poll, and the read was armed by the park
    /// under test, one more operation in flight than counted (#1123).
    fn settle(d: &mut Uring) {
        if !d.wake_armed {
            d.arm_wake();
        }
        d.submit_queued();
        d.reap();
        assert!(d.wake_armed, "something woke a worker nobody else knows");
    }

    /// Queued receives alone neither hold back a send made at once nor make
    /// a busy poll enter the kernel, for at most `DEFER_POLLS_MAX` polls in
    /// a row; any other queued operation (here a cancel) does both, and the
    /// plain poll (`poll_is_idle(false)`) never leaves anything queued.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn busy_polls_leave_queued_receives_for_the_next_enter() {
        use crate::driver::Driver;

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    eprintln!("skipped: io_uring is not available");
                    return;
                }
                let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
                // Outlives the receive: the end of this block waits for it.
                let mut buf = [0u8; 8];
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    settle(d);
                    d.once_now = false;
                    assert!(!d.blocks_direct_send());
                    // The wake-up read stays in flight.
                    let before = d.inflight();
                    d.push(Sqe::recv(a.as_raw_fd(), buf.as_mut_ptr(), 8).user_data(UD_IGNORE));
                    assert!(d.has_queued_submissions());
                    assert!(!d.blocks_direct_send(), "a queued receive held a send back");
                    assert!(
                        !d.poll_is_idle(false),
                        "the plain poll left a receive queued"
                    );
                    for _ in 0..DEFER_POLLS_MAX {
                        assert!(d.poll_is_idle(true), "a busy poll entered for a receive");
                    }
                    assert!(!d.poll_is_idle(true), "receives were left queued for ever");
                    d.push(Sqe::async_cancel(u64::MAX >> 2).user_data(UD_IGNORE));
                    assert!(d.blocks_direct_send(), "a send may overtake a cancel");
                    d.submit_queued();
                    assert!(!d.blocks_direct_send() && !d.has_queued_submissions());
                    assert_eq!(d.poll_deferred, 0, "an enter starts the count again");
                    // The receive completes and nothing stays in flight.
                    std::io::Write::write_all(&mut &b, b"x").unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while d.inflight() > before {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the receive never completed"
                        );
                        let _ = d.park(Park::Wait(Some(Duration::from_millis(10))));
                    }
                });
                drop((a, b));
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// One park collects every completion the kernel has ready, however many
    /// were deferred: Linux 6.13 and newer run at most 20 deferred ones in a
    /// pass, and `drain_deferred` enters again for the rest. Without it, a
    /// park brought 20 of these 60 receives, which all had data.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn one_park_collects_more_than_twenty_deferred_completions() {
        use crate::driver::Driver;

        const N: usize = 60;
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    eprintln!("skipped: io_uring is not available");
                    return;
                }
                let pairs: Vec<_> = (0..N)
                    .map(|_| std::os::unix::net::UnixStream::pair().unwrap())
                    .collect();
                // Outlive the receives: each completes before this block ends.
                let mut bufs = vec![[0u8; 8]; N];
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    settle(d);
                    let before = d.inflight();
                    for ((a, _), buf) in pairs.iter().zip(bufs.iter_mut()) {
                        d.push(Sqe::recv(a.as_raw_fd(), buf.as_mut_ptr(), 8).user_data(UD_IGNORE));
                    }
                    // No data yet: every receive waits in the kernel.
                    d.submit_queued();
                    d.reap();
                    assert_eq!(d.inflight(), before + N);
                    // Data for all of them: each completion becomes deferred
                    // task work of this ring.
                    for (_, b) in &pairs {
                        std::io::Write::write_all(&mut &*b, b"x").unwrap();
                    }
                    let _ = d.park(Park::Wait(Some(Duration::from_secs(10))));
                    assert_eq!(
                        d.inflight(),
                        before,
                        "one park left receives with data uncollected"
                    );
                });
                drop(pairs);
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// Linked timeouts keep a fixed set of timespecs however busy the
    /// worker is. They were kept until the submission queue was seen empty
    /// at the next linked operation, which in a worker that queues other
    /// work first (here an open) it never was: one more per operation, for
    /// ever. A small ring makes the slots come round many times.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn linked_timeouts_reuse_a_fixed_set_of_timespecs() {
        use crate::driver::Driver;
        use std::future::{poll_fn, Future};
        use std::pin::pin;
        use std::task::Poll;
        use std::time::{Duration, Instant};

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .ring_entries(8)
            .block_on(async {
                let linked = crate::runtime::driver_choice()
                    .io_uring_features
                    .contains(&crate::IoUringFeature::LinkedDeadlines);
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring || !linked {
                    eprintln!("skipped: no io_uring with linked deadlines");
                    return;
                }
                let listener = crate::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let a = crate::net::TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let b = listener.accept().await.unwrap();
                let deadline = Instant::now() + Duration::from_secs(60);
                crate::task::Scope::<crate::task::Cancelled>::typed(Some(deadline))
                    .run(async {
                        for _ in 0..300 {
                            let mut write = pin!(a.write_all(&b"x"[..]));
                            let mut open = pin!(crate::fs::File::open("/dev/null"));
                            let mut read = pin!(b.read(vec![0u8; 1]));
                            let (mut w, mut o, mut r) = (false, false, None);
                            poll_fn(|cx| {
                                if !w {
                                    if let Poll::Ready(x) = write.as_mut().poll(cx) {
                                        x.0.unwrap();
                                        w = true;
                                    }
                                }
                                // Queued before the read: the submission
                                // queue is not empty when the read goes in.
                                if !o {
                                    if let Poll::Ready(x) = open.as_mut().poll(cx) {
                                        x.unwrap();
                                        o = true;
                                    }
                                }
                                if r.is_none() {
                                    if let Poll::Ready((n, buf)) = read.as_mut().poll(cx) {
                                        r = Some(buf[..n.unwrap()].to_vec());
                                    }
                                }
                                if w && o && r.is_some() {
                                    Poll::Ready(())
                                } else {
                                    Poll::Pending
                                }
                            })
                            .await;
                            assert_eq!(r.as_deref(), Some(&b"x"[..]));
                        }
                        Ok(())
                    })
                    .await
                    .unwrap();
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    let capacity = d.ring.sq_capacity();
                    assert_eq!(d.link_ts.len(), capacity / 2 + 1);
                });
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// A deadline's linked timeout that fires after its operation finished
    /// by itself cancels nothing else (#724). Under `DEFER_TASKRUN` the
    /// kernel runs task work in batches (20 in Linux 6.18), and a fired link
    /// timeout cancels its operation from task work, by `user_data`. Here the
    /// linked receive completes in the first batch, its slot goes to a new
    /// receive, and the timeout's task work runs after that: when the slot
    /// key was the `user_data`, it cancelled the new receive, which then
    /// failed with `ECANCELED` though nobody cancelled it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_late_link_timeout_cancels_nothing_that_took_its_slot() {
        use crate::driver::{Driver, Io, Park};
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                let linked = crate::runtime::driver_choice()
                    .io_uring_features
                    .contains(&crate::IoUringFeature::LinkedDeadlines);
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring || !linked {
                    eprintln!("skipped: no io_uring with linked deadlines");
                    return;
                }
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    let waker = Waker::noop();
                    // More receives than an enter runs task work for (20,
                    // or 40 when it also submits).
                    const OTHERS: usize = 100;
                    let (x, x_peer) = UnixStream::pair().unwrap();
                    let (y, _y_peer) = UnixStream::pair().unwrap();
                    let others: Vec<_> = (0..OTHERS).map(|_| UnixStream::pair().unwrap()).collect();
                    // Boxed: the kernel may write to them until each receive
                    // has completed (the last goes to the graveyard below).
                    let mut bufs: Vec<Box<[u8; 16]>> =
                        (0..OTHERS + 2).map(|_| Box::new([0; 16])).collect();
                    let recv = |fd: &UnixStream, buf: &mut [u8; 16]| Io::Recv {
                        fd: fd.as_raw_fd(),
                        buf: buf.as_mut_ptr(),
                        len: 16,
                        short_is_empty: false,
                    };
                    // The deadline: 20 ms from now, CLOCK_MONOTONIC.
                    let mut now = libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    // SAFETY: a valid timespec to fill.
                    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
                    let ns = now.tv_nsec as u64 + 20_000_000;
                    let deadline = (
                        now.tv_sec as u64 + ns / 1_000_000_000,
                        (ns % 1_000_000_000) as u32,
                    );
                    let linked = d.submit_op_linked(&recv(&x, &mut bufs[0]), waker, deadline);
                    let keys: Vec<usize> = others
                        .iter()
                        .zip(bufs[2..].iter_mut())
                        .map(|((a, _), buf)| d.submit_op(&recv(a, buf), waker))
                        .collect();
                    d.submit_queued();
                    // The linked receive's data first, then the others'; the
                    // deadline passes before any task work runs.
                    (&x_peer).write_all(b"a").unwrap();
                    for (_, b) in &others {
                        (&*b).write_all(b"b").unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(40));
                    // One batch of task work: the linked receive is in it.
                    d.park(Park::Poll);
                    match d.poll_op(linked, waker, &mut None) {
                        Poll::Ready((res, _)) => assert_eq!(res, 1),
                        Poll::Pending => panic!("the linked receive did not complete first"),
                    }
                    // Its slot goes to a receive nobody cancels (no data).
                    let reused = d.submit_op(&recv(&y, &mut bufs[1]), waker);
                    assert_eq!(reused, linked, "the slab reuses the slot freed last");
                    d.submit_queued();
                    // The rest of the task work, the timeout's included.
                    for _ in 0..10 {
                        std::thread::sleep(Duration::from_millis(2));
                        d.park(Park::Poll);
                    }
                    if let Poll::Ready((res, _)) = d.poll_op(reused, waker, &mut None) {
                        panic!("a receive nobody cancelled completed with {res}");
                    }
                    for key in keys {
                        match d.poll_op(key, waker, &mut None) {
                            Poll::Ready((res, _)) => assert_eq!(res, 1),
                            Poll::Pending => panic!("a receive with data did not complete"),
                        }
                    }
                    let buf = bufs.swap_remove(1);
                    d.cancel_op(reused, Some(buf as Box<dyn Any>), false, false);
                    drop(y);
                });
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// A stream whose peer has closed its sending side is waited for all the
    /// same: until the peer has read enough, or is gone. The poll request
    /// behind that leaves nothing in the kernel, and its last completion
    /// means nothing to the operation that has its slot by then.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_wait_for_room_outlasts_the_hang_up_of_the_peer() {
        use crate::driver::{Driver, Io, Park};
        use std::io::{Read, Write};
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;

        fn turns(d: &mut Uring) {
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(2));
                d.park(Park::Poll);
            }
        }
        fn done(d: &mut Uring, key: usize) -> i32 {
            for _ in 0..1000 {
                if let Poll::Ready((res, _)) = d.poll_op(key, Waker::noop(), &mut None) {
                    return res;
                }
                d.park(Park::Wait(Some(Duration::from_millis(10))));
            }
            panic!("it waits for ever");
        }
        fn fill(sock: &UnixStream) -> usize {
            let buf = [0; 4096];
            let sent = std::iter::from_fn(|| (&*sock).write(&buf).ok());
            sent.sum()
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    eprintln!("skipped: no io_uring");
                    return;
                }
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    let waker = Waker::noop();
                    let (sock, mut peer) = UnixStream::pair().unwrap();
                    let (full, _quiet_peer) = UnixStream::pair().unwrap();
                    sock.set_nonblocking(true).unwrap();
                    full.set_nonblocking(true).unwrap();
                    let fd = sock.as_raw_fd();
                    turns(d);
                    let before = (d.inflight, d.tracked_ops());
                    let mut held = fill(&sock);
                    peer.shutdown(Shutdown::Write).unwrap();

                    // What such a wait is there for: the plain one ends. (Not
                    // from Linux 7.3.5 on, which waits as it should.)
                    let key = d.submit_op(&Io::Writable { fd }, waker);
                    turns(d);
                    match d.poll_op(key, waker, &mut None) {
                        Poll::Ready((res, _)) => {
                            assert!(res > 0 && res & ENDS_WAIT_FOR_ROOM == 0, "{res:#x}");
                        }
                        Poll::Pending => {
                            d.cancel_op(key, None, false, false);
                            turns(d);
                        }
                    }
                    assert_eq!((d.inflight, d.tracked_ops()), before);

                    fill(&full);
                    for next_is_one_too in [false, true] {
                        let key = d.submit_room(fd, false, waker);
                        turns(d);
                        assert!(d.poll_op(key, waker, &mut None).is_pending());
                        let mut buf = vec![0; held];
                        peer.read_exact(&mut buf[..1]).unwrap();
                        turns(d);
                        assert!(d.poll_op(key, waker, &mut None).is_pending());
                        peer.read_exact(&mut buf[1..]).unwrap();
                        let res = done(d, key);
                        assert_ne!(res & i32::from(libc::POLLOUT), 0, "{res:#x}");

                        // Its cancel is still to go out: it finds its own
                        // request, not what has its slot by then.
                        let next = if next_is_one_too {
                            d.submit_room(full.as_raw_fd(), false, waker)
                        } else {
                            let readable = Io::Readable {
                                fd: full.as_raw_fd(),
                                alone: false,
                            };
                            d.submit_op(&readable, waker)
                        };
                        assert_eq!(next, key, "the slab reuses the slot freed last");
                        turns(d);
                        assert!(d.poll_op(next, waker, &mut None).is_pending());
                        assert_eq!(d.inflight, before.0 + 1);
                        d.cancel_op(next, None, false, false);
                        held = fill(&sock);
                    }

                    // Dropped: once the kernel has it, and before. The slot
                    // goes, and with it what the kernel might have used.
                    let key = d.submit_room(fd, false, waker);
                    turns(d);
                    d.cancel_op(key, None, false, false);
                    let key = d.submit_room(fd, false, waker);
                    d.cancel_op(key, None, false, false);
                    turns(d);
                    assert_eq!((d.inflight, d.tracked_ops()), before);

                    // Nobody is left to read.
                    let key = d.submit_room(fd, false, waker);
                    turns(d);
                    assert!(d.poll_op(key, waker, &mut None).is_pending());
                    drop(peer);
                    let res = done(d, key);
                    assert_ne!(res & ENDS_WAIT_FOR_ROOM, 0, "{res:#x}");
                    turns(d);
                    assert_eq!((d.inflight, d.tracked_ops()), before);
                });
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// The refusals that a send carries in its flags stay out of what the
    /// kernel gets, and the ring never waits for room itself.
    #[test]
    fn a_send_is_submitted_without_its_count_of_refusals() {
        use crate::driver::Io;

        let nosignal = libc::MSG_NOSIGNAL;
        let send = |zero_copy| Io::Send {
            fd: 3,
            buf: std::ptr::null(),
            len: 1,
            flags: nosignal,
            zero_copy,
        };
        let send_msg = |zero_copy| Io::SendMsg {
            fd: 3,
            msg: std::ptr::null(),
            flags: nosignal as u32,
            zero_copy,
        };
        for mut io in [send(false), send(true), send_msg(false), send_msg(true)] {
            for refusals in (0..20).map(|n: u8| n.min(15)) {
                assert_eq!(io.refusals(), refusals);
                let sqe = sqe_for(&io, true);
                assert_eq!(sqe.op_flags, (nosignal | libc::MSG_DONTWAIT) as u32);
                io.count_refusal();
            }
        }
    }

    /// A socket that says it is writable and takes nothing, as a TCP socket
    /// with a fixed buffer does while the system is at its limit for TCP
    /// memory: a send to it goes again ever more rarely, not in a loop. Here
    /// it is a datagram socket that has sent nothing yet, and the queue of the
    /// receiver it sends to is full.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_send_refused_by_a_writable_socket_pauses() {
        use crate::driver::Io;
        use crate::op::Op;
        use crate::time::sleep;
        use std::cell::Cell;
        use std::future::{poll_fn, Future};
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        use std::pin::Pin;
        use std::time::Instant;

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
                    eprintln!("skipped: no io_uring");
                    return;
                }
                let name = format!("giong-op-pauses-{}", std::process::id());
                let at = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
                let to = UnixDatagram::bind_addr(&at).unwrap();
                to.set_nonblocking(true).unwrap();
                let sender = || {
                    let from = UnixDatagram::unbound().unwrap();
                    from.set_nonblocking(true).unwrap();
                    from
                };
                // With a long queue (`net.unix.max_dgram_qlen`), the buffer
                // of one sender is used up before that: the next one goes on.
                let mut queued = 0;
                loop {
                    let (other, before) = (sender(), queued);
                    let full = loop {
                        match other.send_to_addr(b"x", &at) {
                            Ok(_) => queued += 1,
                            Err(e) => break e,
                        }
                    };
                    assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
                    if queued == before {
                        break;
                    }
                }

                let from = sender();
                let polls = Rc::new(Cell::new(0));
                let sending = {
                    let (polls, fd) = (polls.clone(), from.as_raw_fd());
                    crate::spawn(async move {
                        // SAFETY: all-zero is a valid `sockaddr_un`, and a
                        // valid `msghdr` below.
                        let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
                        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
                        for (to, &from) in addr.sun_path[1..].iter_mut().zip(name.as_bytes()) {
                            *to = from as libc::c_char;
                        }
                        let addr_len =
                            mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name.len();
                        let addr = Box::new(addr);
                        let byte = Box::new(*b"y");
                        let mut iov = Box::new(crate::sys::io_vec(byte.as_ptr(), 1));
                        // SAFETY: as above.
                        let mut msg: Box<libc::msghdr> = Box::new(unsafe { mem::zeroed() });
                        msg.msg_name = std::ptr::from_ref(&*addr).cast_mut().cast();
                        msg.msg_namelen = addr_len as libc::socklen_t;
                        msg.msg_iov = std::ptr::from_mut(&mut *iov).cast();
                        msg.msg_iovlen = 1;
                        let io = Io::SendMsg {
                            fd,
                            msg: std::ptr::from_ref(&*msg).cast(),
                            flags: libc::MSG_NOSIGNAL as u32,
                            zero_copy: false,
                        };
                        // SAFETY: what `io` points at is on the heap, and
                        // moves into the operation as boxes.
                        let mut op = unsafe { Op::new(io, (addr, byte, iov, msg)) };
                        poll_fn(|cx| {
                            polls.set(polls.get() + 1);
                            Pin::new(&mut op).poll(cx).map(|(res, ..)| res)
                        })
                        .await
                    })
                };
                let start = Instant::now();
                sleep(Duration::from_millis(300)).await;
                // Pauses, but goes on trying: also where this thread got
                // little of the CPU so far.
                while polls.get() < 12 {
                    assert!(start.elapsed() < Duration::from_secs(30), "no more tries");
                    sleep(Duration::from_millis(1)).await;
                }
                assert!(!sending.is_finished());
                // About 46 in 300 ms, for 16 tries: three at once, then one
                // after each pause of 1, 2, 4, 8, 16 and then 32 ms.
                let (polls, ms) = (polls.get(), start.elapsed().as_millis() as usize);
                assert!(polls <= 30 + 3 * ms / 32, "polled {polls} times in {ms} ms");

                for _ in 0..queued {
                    to.recv(&mut [0]).unwrap();
                }
                assert_eq!(sending.await.unwrap(), 1);
                let mut last = [0];
                assert_eq!((to.recv(&mut last).unwrap(), &last), (1, b"y"));
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => eprintln!("skipped: {e}"),
            other => other.unwrap(),
        }
    }

    /// A receive whose data came is collected by the park that follows,
    /// however many operations with a linked timeout finished before it.
    /// Each of those leaves the end of its timeout as deferred task work
    /// that posts no completion, Linux 6.13 and newer run 20 items in a
    /// pass, and the receive's own item is behind them: a park that stopped
    /// at the first enter that brought nothing left the receive to a later
    /// turn, and with as many linked operations again in every turn, to a
    /// much later one.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_park_looks_past_the_silent_ends_of_linked_timeouts() {
        use crate::driver::{Driver, Io, Park};
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                let linked = crate::runtime::driver_choice()
                    .io_uring_features
                    .contains(&crate::IoUringFeature::LinkedDeadlines);
                if crate::runtime::driver_kind() != crate::DriverKind::IoUring || !linked {
                    eprintln!("skipped: no io_uring with linked deadlines");
                    return;
                }
                crate::runtime::with_worker(|w| {
                    let mut driver = w.driver.borrow_mut();
                    let Driver::Uring(d) = &mut *driver else {
                        unreachable!()
                    };
                    let waker = Waker::noop();
                    // Six passes' worth of linked operations.
                    const LINKED: usize = 120;
                    let pairs: Vec<_> = (0..LINKED).map(|_| UnixStream::pair().unwrap()).collect();
                    let (late, late_peer) = UnixStream::pair().unwrap();
                    let mut bufs: Vec<Box<[u8; 16]>> =
                        (0..LINKED + 1).map(|_| Box::new([0; 16])).collect();
                    let recv = |fd: &UnixStream, buf: &mut [u8; 16]| Io::Recv {
                        fd: fd.as_raw_fd(),
                        buf: buf.as_mut_ptr(),
                        len: 16,
                        short_is_empty: false,
                    };
                    // A deadline far away, CLOCK_MONOTONIC.
                    let mut now = libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    // SAFETY: a valid timespec to fill.
                    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
                    let deadline = (now.tv_sec as u64 + 600, 0);
                    settle(d);
                    // The receive that waits: no data yet.
                    let waiting = d.submit_op(&recv(&late, &mut bufs[LINKED]), waker);
                    d.submit_queued();
                    // The linked receives find their data as they are
                    // submitted; what each leaves behind runs no sooner
                    // than the next enter that asks for completions.
                    for (_, b) in &pairs {
                        (&*b).write_all(b"x").unwrap();
                    }
                    let keys: Vec<usize> = pairs
                        .iter()
                        .zip(bufs.iter_mut())
                        .map(|((a, _), buf)| d.submit_op_linked(&recv(a, buf), waker, deadline))
                        .collect();
                    d.submit_queued();
                    // Behind all of that, the waiting receive's data.
                    (&late_peer).write_all(b"late").unwrap();
                    let _ = d.park(Park::Wait(Some(Duration::from_secs(10))));
                    match d.poll_op(waiting, waker, &mut None) {
                        Poll::Ready((res, _)) => assert_eq!(res, 4),
                        Poll::Pending => {
                            // The kernel still holds the receive's buffer.
                            mem::forget(bufs);
                            panic!("one park left a receive with data behind the linked timeouts")
                        }
                    }
                    for key in keys {
                        match d.poll_op(key, waker, &mut None) {
                            Poll::Ready((res, _)) => assert_eq!(res, 1),
                            Poll::Pending => panic!("a linked receive with data did not complete"),
                        }
                    }
                });
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// A blocked or missing io_uring is explained; other errors pass through.
    #[test]
    fn setup_errors_say_why_io_uring_is_missing() {
        for errno in [libc::EPERM, libc::ENOSYS, libc::EINVAL] {
            let original = io::Error::from_raw_os_error(errno);
            let kind = original.kind();
            let e = explain_setup_error(original);
            assert_eq!(e.kind(), kind);
            assert_eq!(crate::error::code(&e), Some(Code::IoUringUnavailable));
            let text = e.to_string();
            assert!(text.starts_with("GIONG-E0001: "), "{text}");
            assert!(text.contains("docs/DEPLOYMENT.md"), "{text}");
            let source = std::error::Error::source(e.get_ref().unwrap()).unwrap();
            let source = source.downcast_ref::<io::Error>().unwrap();
            assert_eq!(source.raw_os_error(), Some(errno));
        }
        let e = explain_setup_error(io::Error::from_raw_os_error(libc::ENOMEM));
        assert_eq!(e.raw_os_error(), Some(libc::ENOMEM));
    }

    /// An `ENOMEM` under a locked-memory limit names the limit and how to
    /// raise it; other errors are not touched.
    #[test]
    fn a_used_up_locked_memory_limit_is_named() {
        let enomem = io::Error::from_raw_os_error(libc::ENOMEM);
        let e = locked_memory_error(enomem, "rings", 8 << 20);
        assert_eq!(crate::error::code(&e), Some(Code::LockedMemoryLimit));
        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
        let text = e.to_string();
        assert!(text.starts_with("GIONG-E0010: "), "{text}");
        assert!(text.contains("memory for its rings"), "{text}");
        assert!(text.contains("(RLIMIT_MEMLOCK, 8 MiB)"), "{text}");
        // The C library's words for ENOMEM: glibc's "Cannot allocate memory",
        // musl's "Out of memory".
        let words = io::Error::from_raw_os_error(libc::ENOMEM).to_string();
        assert!(text.contains(&words), "{text}");
        for fix in [
            "LimitMEMLOCK=infinity",
            "--ulimit memlock=-1",
            "CAP_IPC_LOCK",
        ] {
            assert!(text.contains(fix), "{text}");
        }
        let source = std::error::Error::source(e.get_ref().unwrap()).unwrap();
        let source = source.downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.raw_os_error(), Some(libc::ENOMEM));

        let e = explain_out_of_memory(io::Error::from_raw_os_error(libc::EINVAL), "rings");
        assert_eq!(e.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn limits_are_written_in_the_largest_whole_unit() {
        assert_eq!(bytes(0), "0 bytes");
        assert_eq!(bytes(1000), "1000 bytes");
        assert_eq!(bytes(64 << 10), "64 KiB");
        assert_eq!(bytes(8 << 20), "8 MiB");
        assert_eq!(bytes((8 << 20) + 4096), "8196 KiB");
        assert_eq!(bytes(2 << 30), "2 GiB");
    }

    /// Linked deadlines on a deferred-task-work ring only from Linux 6.8 on
    /// (see `defer_keeps_link_order`).
    #[test]
    fn linked_deadlines_need_6_8_with_deferred_task_work() {
        assert!(!defer_keeps_link_order((6, 1)));
        assert!(!defer_keeps_link_order((6, 7)));
        assert!(defer_keeps_link_order((6, 8)));
        assert!(defer_keeps_link_order((7, 0)));
    }

    /// Linux 6.0 and 6.1 up to 6.1.6 can lose a poll request (see
    /// `tracks_polls`); Debian names its 6.1 in the build string.
    #[test]
    fn the_kernels_that_lose_poll_requests_are_6_0_and_early_6_1() {
        for lost in [
            ("6.0.0-060000-generic", "#202210022231 SMP PREEMPT_DYNAMIC"),
            ("6.0.19-060019-generic", "#202301141033 SMP PREEMPT_DYNAMIC"),
            ("6.1.0", "#1 SMP PREEMPT_DYNAMIC"),
            ("6.1.6-arch1-1", "#1 SMP PREEMPT_DYNAMIC"),
            (
                "6.1.0-1-amd64",
                "#1 SMP PREEMPT_DYNAMIC Debian 6.1.4-1 (2023-01-07)",
            ),
            // Nothing says which 6.1 it is, or which kernel at all: the
            // safe answer.
            ("6.1.0-1036-oem", "#36-Ubuntu SMP PREEMPT_DYNAMIC"),
            ("6.1-custom", "#1 SMP"),
            ("unknown", ""),
            ("", ""),
        ] {
            assert!(!tracks_polls(lost.0, lost.1), "{lost:?}");
        }
        for kept in [
            ("5.15.0-100-generic", "#110-Ubuntu SMP"),
            (
                "5.19.17-051917-generic",
                "#202210240939 SMP PREEMPT_DYNAMIC",
            ),
            ("6.1.7", "#1 SMP PREEMPT_DYNAMIC"),
            (
                "6.1.155-0601155-generic",
                "#202509281342 SMP PREEMPT_DYNAMIC",
            ),
            (
                "6.1.0-18-amd64",
                "#1 SMP PREEMPT_DYNAMIC Debian 6.1.76-1 (2024-02-01)",
            ),
            ("6.2.0-39-generic", "#40~22.04.1-Ubuntu SMP PREEMPT_DYNAMIC"),
            ("6.18.44-fc-v445", "#1 SMP"),
            ("6.1.21-v8+", "#1642 SMP PREEMPT"),
            ("7.0.0-1017-azure", "#17-Ubuntu SMP"),
            // Red Hat Enterprise Linux 9.2 (io_uring of 5.x) and 9.6 (of
            // 6.x, with the fixes).
            ("5.14.0-284.11.1.el9_2.x86_64", "#1 SMP PREEMPT_DYNAMIC"),
            ("5.14.0-570.12.1.el9_6.x86_64", "#1 SMP PREEMPT_DYNAMIC"),
        ] {
            assert!(tracks_polls(kept.0, kept.1), "{kept:?}");
        }
        assert_eq!(patch_of_6_1("6.1.76-1"), 76);
        assert_eq!(patch_of_6_1("Debian 6.1.4-1, not 16.1.9 or 5.6.1.8"), 4);
        assert_eq!(patch_of_6_1("6.1"), 0);
    }

    #[test]
    fn kernel_versions_are_read_from_the_release() {
        assert_eq!(kernel_version("6.8.0-147-generic"), Some((6, 8)));
        assert_eq!(kernel_version("5.15.225-0515225-generic"), Some((5, 15)));
        assert_eq!(kernel_version("7.0.0-1017-azure"), Some((7, 0)));
        assert_eq!(kernel_version("6.18.44-fc-v445"), Some((6, 18)));
        assert_eq!(kernel_version("6"), None);
        assert_eq!(kernel_version("unknown"), None);
    }

    /// A refused buffer ring is "too old" only on a kernel older than 6.0;
    /// on a newer one the error names the kernel instead of blaming its age.
    #[test]
    fn a_refused_buffer_ring_names_the_kernel() {
        let einval = || io::Error::from_raw_os_error(libc::EINVAL);
        let e = buffer_ring_error("5.15.0-100-generic", einval());
        assert_eq!(crate::error::code(&e), Some(Code::KernelTooOld));
        assert!(
            e.to_string().contains("this kernel is 5.15.0-100-generic"),
            "{e}"
        );

        for release in ["6.8.0-147-generic", "unknown"] {
            let e = buffer_ring_error(release, einval());
            assert_eq!(crate::error::code(&e), Some(Code::BufferRingRefused));
            let text = e.to_string();
            assert!(text.starts_with("GIONG-E0009: "), "{text}");
            assert!(text.contains(&format!("this kernel ({release})")), "{text}");
            assert!(!text.contains("too old"), "{text}");
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
            let source = std::error::Error::source(e.get_ref().unwrap()).unwrap();
            let source = source.downcast_ref::<io::Error>().unwrap();
            assert_eq!(source.raw_os_error(), Some(libc::EINVAL));
        }
    }

    /// The buffer ring registers on any kernel from 6.0 on, and the
    /// workaround for the inverted reserved-field check is used exactly when
    /// the probe finds that check: never on a correct kernel.
    #[test]
    fn the_buffer_ring_registers_with_a_workaround_only_where_needed() {
        let Ok(ring) = build_ring_from(64, RingTier::Basic, false) else {
            eprintln!("skipped: io_uring is not available here");
            return;
        };
        let pool = BufPool::new(64, 1024).unwrap();
        // SAFETY: `pool` outlives `ring` (dropped first, below).
        let res = unsafe { register_buf_ring(&ring, &pool) };
        let release = kernel_release();
        match res {
            Ok(w) => {
                let inverted = registers_with_reserved_bits(ring.as_raw_fd());
                assert_eq!(
                    w.contains(&KernelWorkaround::BufferRingReservedCheck),
                    inverted,
                    "{release}: {w:?}"
                );
                // scripts/kernels.sh boots kernels whose bugs are known.
                if let Ok(names) = std::env::var("GIONG_TEST_EXPECT_KERNEL_WORKAROUNDS") {
                    let got: Vec<&str> = w.iter().map(|w| w.name()).collect();
                    assert_eq!(got.join(","), names, "{release}");
                }
            }
            // Older than 6.0: no buffer rings to work around.
            Err(e) => {
                assert_eq!(crate::error::code(&e), Some(Code::KernelTooOld), "{e}");
                assert!(kernel_version(&release).is_some_and(|v| v < (6, 0)), "{e}");
            }
        }
        drop(ring);
    }

    /// The result of a zero-copy send wakes the task that waits for it, so
    /// that a write leaving a `ZeroCopyHold` returns then. Without the wake
    /// it returned only at the notification, after the peer acknowledged
    /// the data: one connection sending 16 MiB from memory that never
    /// changes stalled for 40 ms (a delayed acknowledgement) on about one
    /// response in five on bare metal. Loopback copies and notifies at once,
    /// so no test over a real socket here can tell the difference.
    #[test]
    fn the_result_of_a_zero_copy_send_wakes_its_task() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let woken = Arc::new(Count(AtomicUsize::new(0)));
        let mut lc = Lifecycle::Waiting(KeptWaker::new(&Waker::from(woken.clone())));
        let mut graveyard: Vec<Box<dyn Any>> = Vec::new();

        assert!(!Uring::complete(
            &mut lc,
            65536,
            F_MORE,
            true,
            &mut graveyard
        ));
        assert_eq!(
            woken.0.load(Ordering::SeqCst),
            1,
            "the result must wake the task"
        );
        assert!(matches!(lc, Lifecycle::Sent(_, 65536, 0)));

        // A task that did not collect it is woken again by the notification.
        assert!(!Uring::complete(&mut lc, 0, F_NOTIF, false, &mut graveyard));
        assert_eq!(woken.0.load(Ordering::SeqCst), 2);
        assert!(matches!(lc, Lifecycle::Done(65536, 0)));

        // A send whose future already returned (`Ignored`) wakes nobody,
        // and its hold goes when the notification comes.
        let mut lc = Lifecycle::Ignored {
            data: Some(Box::new(()) as Box<dyn Any>),
            closes_result: false,
        };
        assert!(!Uring::complete(
            &mut lc,
            65536,
            F_MORE,
            true,
            &mut graveyard
        ));
        assert!(Uring::complete(&mut lc, 0, F_NOTIF, false, &mut graveyard));
        assert_eq!(graveyard.len(), 1);
        assert_eq!(woken.0.load(Ordering::SeqCst), 2);
    }

    /// Every setup tier must produce a working ring on a current kernel, so
    /// that `GIONG_RING_TIER` really exercises the older-kernel paths.
    #[test]
    fn every_ring_tier_builds() {
        // Where io_uring is blocked (a container's seccomp profile, a
        // sandbox) there is no ring to build; giong runs on epoll there, and
        // tests/blocked.rs covers that.
        if let Err(e) = build_ring_from(64, RingTier::Basic, false) {
            if matches!(
                e.raw_os_error(),
                Some(libc::EPERM | libc::EACCES | libc::ENOSYS)
            ) {
                eprintln!("skipped: io_uring is blocked here ({e})");
                return;
            }
        }
        // `SINGLE_ISSUER` is only requested by the preferred tier.
        let coop = build_ring_from(64, RingTier::Coop, false).expect("coop tier");
        assert_eq!(coop.params().flags() & uring::setup::SINGLE_ISSUER, 0);

        let basic = build_ring_from(64, RingTier::Basic, false).expect("basic tier");
        assert_eq!(basic.params().flags() & uring::setup::SINGLE_ISSUER, 0);

        // The preferred tier may legitimately fall back on an old kernel, but
        // it must always yield a ring.
        build_ring_from(64, RingTier::Defer, false).expect("default tier");
    }

    /// Every SQE giong builds runs on a ring the sandbox restricted for
    /// `FileAccess::ReadWrite`, and the operations by path are exactly the
    /// ones `FileAccess::None` takes away: a new operation needs its rule in
    /// `sandbox::linux` (see `crate::sandbox`), or this fails.
    #[test]
    fn every_operation_giong_submits_has_a_sandbox_rule() {
        use crate::sandbox::{linux::allowed_ops, FileAccess};
        let p: *mut u8 = std::ptr::null_mut();
        let by_descriptor = [
            Io::Connect {
                fd: 3,
                addr: p.cast(),
                len: 0,
                nonblocking: false,
            },
            Io::Recv {
                fd: 3,
                buf: p,
                len: 0,
                short_is_empty: false,
            },
            Io::Send {
                fd: 3,
                buf: p,
                len: 0,
                flags: 0,
                zero_copy: false,
            },
            Io::Send {
                fd: 3,
                buf: p,
                len: 0,
                flags: 0,
                zero_copy: true,
            },
            Io::Writable { fd: 3 },
            Io::SendMsg {
                fd: 3,
                msg: p.cast(),
                flags: 0,
                zero_copy: false,
            },
            Io::SendMsg {
                fd: 3,
                msg: p.cast(),
                flags: 0,
                zero_copy: true,
            },
            Io::SendTo {
                fd: 3,
                buf: p,
                len: 0,
                addr: p.cast(),
                addr_len: 0,
            },
            Io::RecvMsg {
                fd: 3,
                msg: p.cast(),
                flags: 0,
            },
            Io::Readable {
                fd: 3,
                alone: false,
            },
            Io::ReadReady {
                fd: 3,
                buf: p,
                len: 0,
            },
            Io::Read {
                fd: 3,
                buf: p,
                len: 0,
                offset: 0,
            },
            Io::Write {
                fd: 3,
                buf: p,
                len: 0,
                offset: 0,
            },
            Io::Close { fd: 3 },
            Io::Statx {
                dir: 3,
                path: p.cast(),
                flags: 0,
                mask: 0,
                out: p.cast(),
            },
            Io::Fsync {
                fd: 3,
                datasync: false,
            },
            Io::Fallocate {
                fd: 3,
                offset: 0,
                len: 0,
            },
        ];
        let by_path = [
            Io::OpenAt {
                path: p.cast(),
                flags: 0,
                mode: 0,
            },
            Io::OpenBeneath {
                dir: 3,
                path: p.cast(),
                how: p.cast(),
            },
            Io::UnlinkAt {
                dir: 3,
                path: p.cast(),
                flags: 0,
            },
            Io::MkDirAt {
                dir: 3,
                path: p.cast(),
                mode: 0,
            },
            Io::RenameAt {
                from_dir: 3,
                from: p.cast(),
                to_dir: 3,
                to: p.cast(),
            },
        ];
        let none = allowed_ops(FileAccess::None);
        let all = allowed_ops(FileAccess::ReadWrite);
        let op = |e: Sqe| e.opcode;
        for io in &by_descriptor {
            for zc in [false, true] {
                assert!(
                    none.contains(&op(sqe_for(io, zc))),
                    "no rule for {:?}",
                    op(sqe_for(io, zc))
                );
            }
        }
        for io in &by_path {
            assert!(!none.contains(&op(sqe_for(io, false))));
            assert!(all.contains(&op(sqe_for(io, false))));
        }
        // What the driver builds outside `sqe_for`.
        for code in [
            Sqe::accept_multi(0, 0).opcode,
            Sqe::recv_multi(0, 0).opcode,
            Sqe::recv_select(0, 0).opcode,
            Sqe::recvmsg_multi(0, std::ptr::null(), 0).opcode,
            Sqe::async_cancel(0).opcode,
            Sqe::read(0, std::ptr::null_mut(), 0, 0).opcode,
            Sqe::link_timeout(std::ptr::null(), 0).opcode,
        ] {
            assert!(none.contains(&code));
        }
    }

    /// A ring the sandbox restricted runs what it allows and refuses the
    /// rest in the kernel, with `EACCES`.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_restricted_ring_refuses_what_the_sandbox_does_not_allow() {
        use crate::sandbox::{linux::restrict_ring, FileAccess, LayerState};
        // The io_uring driver, and so the ring layer, starts at Linux 6.0;
        // older kernels know neither every register operation the
        // restrictions name nor `SKIP_SUCCESS`.
        if kernel_version(&kernel_release()).is_some_and(|v| v < (6, 0)) {
            eprintln!("skipped: the io_uring driver needs Linux 6.0");
            return;
        }
        let mut ring = match build_ring_from(8, RingTier::Basic, true) {
            Ok(ring) => ring,
            Err(e) => {
                eprintln!("skipped: io_uring is blocked here ({e})");
                return;
            }
        };
        let lines = restrict_ring(ring.as_raw_fd(), FileAccess::None).unwrap();
        assert_eq!(lines[0].state, LayerState::Applied, "{lines:?}");
        let path = c"/";
        let mut buf = [0u8; 8];
        let (r, w) = {
            let mut fds = [0; 2];
            // SAFETY: `pipe` fills the two descriptors.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            (fds[0], fds[1])
        };
        // SAFETY: one byte from a valid buffer to our pipe.
        assert_eq!(unsafe { libc::write(w, b"x".as_ptr().cast(), 1) }, 1);
        let open = Sqe::openat(libc::AT_FDCWD, path.as_ptr(), 0, 0).user_data(1);
        let read = Sqe::read(r, buf.as_mut_ptr(), 1, 0).user_data(2);
        let nop = Sqe::nop().user_data(3);
        // One at a time: without `SUBMIT_ALL` the kernel stops a batch at
        // the first entry it refuses.
        let mut results = Vec::new();
        for sqe in [open, read, nop] {
            // SAFETY: the path, the buffer and the pipe outlive the
            // submission, which is waited for here.
            assert!(unsafe { ring.push(&sqe) });
            ring.submit_and_wait(1).unwrap();
            let mut done = Vec::new();
            ring.drain_cq(&mut done);
            results.extend(done.iter().map(|&(d, res, _)| (d, res)));
        }
        assert_eq!(results, [(1, -libc::EACCES), (2, 1), (3, -libc::EACCES)]);
        // A read with a linked deadline, the way a task scope submits it:
        // the link flags and `LINK_TIMEOUT` are allowed, and the deadline's
        // completion is skipped when the read finishes first.
        // SAFETY: one byte from a valid buffer to our pipe.
        assert_eq!(unsafe { libc::write(w, b"y".as_ptr().cast(), 1) }, 1);
        let ts = uring::Timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        let read = Sqe::read(r, buf.as_mut_ptr(), 1, 0)
            .flags(sqe_flags::IO_LINK)
            .user_data(4);
        let deadline = Sqe::link_timeout(&ts, 0)
            .flags(sqe_flags::CQE_SKIP_SUCCESS)
            .user_data(5);
        // SAFETY: the buffer, the pipe and `ts` outlive the submission,
        // which is waited for here.
        unsafe {
            assert!(ring.push(&read));
            assert!(ring.push(&deadline));
        }
        ring.submit_and_wait(1).unwrap();
        let mut done = Vec::new();
        ring.drain_cq(&mut done);
        let linked: Vec<_> = done.iter().map(|&(d, res, _)| (d, res)).collect();
        // The deadline's -ECANCELED is skipped where the kernel has
        // `SKIP_SUCCESS` for it; an older one may still post it.
        assert_eq!(linked.first(), Some(&(4, 1)), "{linked:?}");
        assert!(
            linked[1..]
                .iter()
                .all(|&(d, res)| d == 5 && res == -libc::ECANCELED),
            "{linked:?}"
        );
        assert_eq!(buf[0], b'y');
        // SAFETY: both ends are ours.
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }

    /// Stream receives follow the saturation: multishot while the worker
    /// keeps up, single-shot while it is saturated (multishot ones end on
    /// their next message), multishot again after; no byte lost or
    /// reordered on the way.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn stream_receives_follow_the_saturation_and_keep_their_data() {
        use crate::driver::Driver;
        use crate::net::{TcpListener, TcpStream};

        fn with_uring<R>(f: impl FnOnce(&mut Uring) -> R) -> Option<R> {
            crate::runtime::with_worker(|w| match &mut *w.driver.borrow_mut() {
                Driver::Uring(u) => Some(f(u)),
                #[allow(unreachable_patterns)]
                _ => None,
            })
        }
        fn force(on: Option<bool>) {
            with_uring(|u| {
                u.force_saturation = on;
                u.once_now = on == Some(true);
                u.watch = true;
            });
        }
        fn counts() -> [u64; 3] {
            with_uring(|u| u.recv_counts).unwrap()
        }
        fn message(stream: usize, seq: u64) -> Vec<u8> {
            (0..64u64)
                .map(|i| (seq.wrapping_mul(31) ^ (stream as u64 * 7 + i)) as u8)
                .collect()
        }
        /// Each client sends a message and reads its echo, `rounds` times.
        async fn exchange(clients: &[TcpStream], rounds: u64, seq: &mut u64) {
            for _ in 0..rounds {
                *seq += 1;
                for (i, c) in clients.iter().enumerate() {
                    let (res, _) = c.write_all(message(i, *seq)).await;
                    res.unwrap();
                }
                for (i, c) in clients.iter().enumerate() {
                    let mut got = Vec::new();
                    while got.len() < 64 {
                        let chunk = c.recv().await.unwrap();
                        assert!(!chunk.is_empty(), "the echo server closed");
                        got.extend_from_slice(&chunk);
                    }
                    assert_eq!(got, message(i, *seq), "stream {i}, message {seq}");
                }
            }
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                if with_uring(|u| u.recv_mode) != Some(RecvMode::Adaptive) {
                    eprintln!("skipped: needs io_uring with adaptive receives");
                    return;
                }
                const STREAMS: usize = 8;
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let server = crate::spawn(async move {
                    for _ in 0..STREAMS {
                        let s = listener.accept().await.unwrap();
                        crate::spawn(async move {
                            loop {
                                let buf = s.recv().await.unwrap();
                                if buf.is_empty() {
                                    return;
                                }
                                let (res, _) = s.write_all(buf.to_vec()).await;
                                res.unwrap();
                            }
                        });
                    }
                });
                let mut clients = Vec::new();
                for _ in 0..STREAMS {
                    clients.push(TcpStream::connect(addr).await.unwrap());
                }
                let mut seq = 0;

                force(Some(false));
                exchange(&clients, 20, &mut seq).await;
                let quiet = counts();
                assert!(quiet[0] >= 2 * STREAMS as u64, "multishot first: {quiet:?}");
                assert_eq!(quiet[1], 0, "no single-shot receive while quiet: {quiet:?}");

                force(Some(true));
                exchange(&clients, 20, &mut seq).await;
                let busy = counts();
                assert!(
                    busy[2] >= 2 * STREAMS as u64,
                    "every stream switches on its next message: {busy:?}"
                );
                assert!(
                    busy[1] - quiet[1] >= 20 * STREAMS as u64,
                    "then receives single-shot: {busy:?}"
                );

                force(Some(false));
                exchange(&clients, 5, &mut seq).await;
                let back = counts();
                assert!(
                    back[0] - busy[0] >= 2 * STREAMS as u64,
                    "multishot again: {back:?}"
                );
                exchange(&clients, 20, &mut seq).await;
                let after = counts();
                assert_eq!(after[1], back[1], "and stays so: {after:?}");
                assert_eq!(after[2], back[2]);

                drop(clients);
                server.await.unwrap();
            });
        match run {
            // Blocked (Docker's seccomp profile, gVisor), missing or too old
            // (5.15): no io_uring worker to test.
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// A connection whose receive was waiting in the kernel is served before
    /// the connections whose receives the worker has just submitted: it was
    /// not served in the turn before, they were. The kernel posts the two
    /// kinds the other way round when the receives are single-shot, on a
    /// ring with deferred task work: on the other tiers the kernel's order
    /// already serves the one that waited first, and the test only holds
    /// the driver to it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_receive_that_waited_is_served_before_those_just_submitted() {
        the_one_that_waited_is_served_first(false);
    }

    /// The same for a receive into the caller's own buffer, a single
    /// operation like any other: one that waited goes before those
    /// submitted and done in the same visit to the kernel.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_read_that_waited_is_served_before_those_just_submitted() {
        the_one_that_waited_is_served_first(true);
    }

    /// The same inside a [`Scope`](crate::task::Scope) with a deadline,
    /// where the read goes to the kernel with a timeout linked to it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_read_with_a_deadline_that_waited_is_served_before_those_just_submitted() {
        the_one_that_waited_is_served_first_by(true, true);
    }

    fn the_one_that_waited_is_served_first(own_buffer: bool) {
        the_one_that_waited_is_served_first_by(own_buffer, false);
    }

    /// Eight connections, each served when bytes arrive, by `read` into a
    /// buffer of its own (`own_buffer`) or by `recv`: checks the order of
    /// service of a turn that follows one that left a connection out.
    /// With `deadline` every connection runs in a scope that has one, far
    /// away.
    ///
    /// The connections are Unix socket pairs: a write puts its bytes in the
    /// peer's socket before it returns, so the test decides which receives
    /// wait and which find their bytes as they are submitted. Over loopback
    /// TCP the kernel decides: it may hand the bytes over later, in
    /// `ksoftirqd`. Then receives that were to complete as submitted wait
    /// too, and those that waited come in the kernel's order, which Linux
    /// 6.0 and 6.1 make last in, first out (#1084, #1099). The operations are the
    /// same for both kinds of socket.
    fn the_one_that_waited_is_served_first_by(own_buffer: bool, deadline: bool) {
        use crate::driver::Driver;
        use crate::net::UnixStream;
        use std::cell::{Cell, RefCell};
        use std::future::poll_fn;
        use std::io::Write;
        use std::rc::Rc;
        use std::task::Poll;

        const STREAMS: usize = 8;
        const ROUNDS: usize = 24;

        /// What the connections share with the test.
        struct Shared {
            /// The peers, written to with blocking calls: the bytes are in
            /// the server's socket when the call returns.
            clients: RefCell<Vec<std::os::unix::net::UnixStream>>,
            /// The order in which the connections were served.
            served: RefCell<Vec<usize>>,
            /// The connection left out of this round's first turn, while
            /// that turn has not written to it yet.
            left_out: Cell<Option<usize>>,
            /// Connections that still answer themselves in this round.
            again: RefCell<[bool; STREAMS]>,
            test: Cell<Option<Waker>>,
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                let single = crate::runtime::with_worker(|w| match &mut *w.driver.borrow_mut() {
                    Driver::Uring(u) => {
                        u.force_saturation = Some(true);
                        u.once_now = true;
                        true
                    }
                    #[allow(unreachable_patterns)]
                    _ => false,
                });
                if !single {
                    eprintln!("skipped: needs io_uring");
                    return;
                }
                let shared = Rc::new(Shared {
                    clients: RefCell::new(Vec::new()),
                    served: RefCell::new(Vec::new()),
                    left_out: Cell::new(None),
                    again: RefCell::new([false; STREAMS]),
                    test: Cell::new(None),
                });
                for id in 0..STREAMS {
                    let (client, stream) = std::os::unix::net::UnixStream::pair().unwrap();
                    shared.clients.borrow_mut().push(client);
                    let stream = UnixStream::from_std(stream);
                    let shared = shared.clone();
                    crate::spawn(async move {
                        let serve = async {
                            loop {
                                let closed = if own_buffer {
                                    let (read, _) = stream.read(Vec::with_capacity(16)).await;
                                    read.unwrap() == 0
                                } else {
                                    stream.recv().await.unwrap().is_empty()
                                };
                                if closed {
                                    return Ok::<(), io::Error>(());
                                }
                                shared.served.borrow_mut().push(id);
                                let mut clients = shared.clients.borrow_mut();
                                // The first connection of the turn sends to the
                                // one left out, whose receive is in the kernel.
                                if let Some(left_out) = shared.left_out.take() {
                                    clients[left_out].write_all(b"late").unwrap();
                                }
                                // Each sends itself more before it goes back to
                                // its receive: that receive finds the bytes when
                                // the worker submits it, at the end of the turn.
                                if mem::take(&mut shared.again.borrow_mut()[id]) {
                                    clients[id].write_all(b"again").unwrap();
                                }
                                drop(clients);
                                if let Some(waker) = shared.test.take() {
                                    waker.wake();
                                }
                            }
                        };
                        if deadline {
                            let far = Duration::from_secs(600);
                            let _ = crate::task::Scope::with_timeout(far).run(serve).await;
                        } else {
                            let _ = serve.await;
                        }
                    });
                }
                let wait_for = |n: usize| {
                    let shared = shared.clone();
                    poll_fn(move |cx| {
                        if shared.served.borrow().len() >= n {
                            return Poll::Ready(());
                        }
                        shared.test.set(Some(cx.waker().clone()));
                        Poll::Pending
                    })
                };
                // Every receive is in the kernel, waiting, single-shot.
                for round in 0..2 {
                    for client in shared.clients.borrow_mut().iter_mut() {
                        client.write_all(b"warm").unwrap();
                    }
                    wait_for((round + 1) * STREAMS).await;
                    crate::time::sleep(Duration::from_millis(5)).await;
                }

                for round in 0..ROUNDS {
                    shared.served.borrow_mut().clear();
                    if round % 3 == 2 {
                        // Nobody is left out: two turns serve everyone, and
                        // every receive of the second is of the one kind,
                        // which keeps its order.
                        *shared.again.borrow_mut() = [true; STREAMS];
                        for client in shared.clients.borrow_mut().iter_mut() {
                            client.write_all(b"first").unwrap();
                        }
                        wait_for(2 * STREAMS).await;
                        let served = shared.served.borrow().clone();
                        assert_eq!(
                            served[..STREAMS],
                            served[STREAMS..],
                            "round {round}: served in the order {served:?}"
                        );
                        crate::time::sleep(Duration::from_millis(2)).await;
                        continue;
                    }
                    let waited = round % STREAMS;
                    shared.left_out.set(Some(waited));
                    *shared.again.borrow_mut() = [true; STREAMS];
                    shared.again.borrow_mut()[waited] = false;
                    // One turn serves every connection but one.
                    for (id, client) in shared.clients.borrow_mut().iter_mut().enumerate() {
                        if id != waited {
                            client.write_all(b"first").unwrap();
                        }
                    }
                    // The next serves all of them: the one left out first.
                    wait_for(2 * STREAMS - 1).await;
                    let served = shared.served.borrow().clone();
                    assert!(
                        !served[..STREAMS - 1].contains(&waited),
                        "round {round}: served in the order {served:?}"
                    );
                    assert_eq!(
                        served[STREAMS - 1],
                        waited,
                        "round {round}: served in the order {served:?}"
                    );
                    crate::time::sleep(Duration::from_millis(2)).await;
                }
                shared.clients.borrow_mut().clear();
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// A worker that becomes saturated while bulk streams have every free
    /// buffer published in the packed ring keeps receiving: a stream that
    /// cannot get a whole buffer stays multishot rather than wait for one
    /// that only a multishot receive would free (`bench/pipelines bulk`
    /// hung so with 4 to 8 streams).
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn saturation_with_every_buffer_in_the_packed_ring_does_not_stall() {
        use crate::driver::Driver;
        use std::io::Write;

        const STREAMS: usize = 8;
        const BYTES: usize = 32 << 20;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let writers: Vec<_> = (0..STREAMS)
            .map(|_| {
                std::thread::spawn(move || {
                    // Refused when there is no io_uring worker to accept.
                    let Ok(mut s) = std::net::TcpStream::connect(addr) else {
                        return;
                    };
                    let chunk = vec![7u8; 64 * 1024];
                    for _ in 0..BYTES / chunk.len() {
                        if s.write_all(&chunk).is_err() {
                            return;
                        }
                    }
                })
            })
            .collect();
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async move {
                let adaptive = crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                    Driver::Uring(u) => u.recv_mode == RecvMode::Adaptive,
                    #[allow(unreachable_patterns)]
                    _ => false,
                });
                let listener = crate::net::TcpListener::from_std(listener);
                let mut tasks = Vec::new();
                for _ in 0..STREAMS {
                    let s = listener.accept().await.unwrap();
                    tasks.push(crate::spawn(async move {
                        let mut n = 0;
                        loop {
                            let b = s.recv().await.unwrap();
                            if b.is_empty() {
                                return n;
                            }
                            n += b.len();
                            if n >= BYTES / 8 && adaptive {
                                // Saturated from here on, whatever the load.
                                crate::runtime::with_worker(|w| {
                                    if let Driver::Uring(u) = &mut *w.driver.borrow_mut() {
                                        u.force_saturation = Some(true);
                                        u.once_now = true;
                                        u.watch = true;
                                    }
                                });
                            }
                        }
                    }));
                }
                let all = async {
                    let mut total = 0;
                    for t in tasks {
                        total += t.await.unwrap();
                    }
                    total
                };
                let total = crate::time::timeout(Duration::from_secs(60), all)
                    .await
                    .expect("the streams stalled");
                assert_eq!(total, STREAMS * BYTES);
            });
        match run {
            // Blocked (Docker's seccomp profile, gVisor), missing or too old
            // (5.15): no io_uring worker to test.
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
        for w in writers {
            w.join().unwrap();
        }
    }

    /// The queue of receives that wait for a buffer hands them out longest
    /// first, and one that leaves early is found by its sequence number,
    /// whatever left before it.
    #[test]
    fn receives_that_wait_for_a_buffer_are_taken_longest_first() {
        let mut q = Starved::default();
        let seqs: Vec<u32> = (0..6).map(|key| q.push(key, 100 + key as RawFd)).collect();
        assert_eq!(seqs, [0, 1, 2, 3, 4, 5]);
        assert_eq!(q.live, 6);
        // One in the middle and the one at the front leave.
        assert!(!q.remove(seqs[2], 2));
        assert!(!q.remove(seqs[0], 0));
        assert_eq!((q.live, q.queue.len(), q.base), (4, 5, 1));
        let next = q.pop().unwrap();
        assert_eq!((next.key, next.fd), (1, 101));
        // The gap is skipped.
        assert_eq!(q.pop().unwrap().key, 3);
        assert_eq!((q.live, q.queue.len(), q.base), (2, 2, 4));
        // New ones go behind those that wait, numbered on from them.
        assert_eq!(q.push(7, 107), 6);
        assert!(!q.remove(seqs[5], 5));
        assert_eq!(q.pop().unwrap().key, 4);
        assert_eq!(q.pop().unwrap().key, 7);
        assert!(q.pop().is_none());
        assert_eq!((q.live, q.queue.len()), (0, 0));
        // The numbers wrap.
        q.base = u32::MAX - 1;
        let seqs: Vec<u32> = (0..4).map(|key| q.push(key, 0)).collect();
        assert_eq!(seqs, [u32::MAX - 1, u32::MAX, 0, 1]);
        assert!(!q.remove(1, 3));
        assert!(!q.remove(u32::MAX, 1));
        assert_eq!(q.pop().unwrap().key, 0);
        assert_eq!(q.pop().unwrap().key, 2);
        assert!(q.pop().is_none());
    }

    /// Gaps in the queue are worth closing once they outnumber the receives
    /// that wait by more than a few: a stream that waits, is stopped and
    /// waits again while no buffer comes back cannot make the queue grow.
    #[test]
    fn gaps_in_the_queue_of_waiting_receives_are_bounded() {
        let mut q = Starved::default();
        let first = q.push(0, 0);
        let mut seq = q.push(1, 1);
        let mut asked = 0;
        for _ in 0..1000 {
            // The second leaves and comes back, behind the first.
            if q.remove(seq, 1) {
                asked += 1;
                // What `Uring::close_gaps` does.
                q.queue.retain(|entry| entry.key != Starved::GONE);
            }
            seq = q.push(1, 1);
        }
        assert!(asked >= 10, "{asked}");
        assert!(q.queue.len() <= 2 * 2 + 64 + 1, "{}", q.queue.len());
        assert_eq!(q.live, 2);
        assert!(!q.remove(first, 0));
        assert_eq!(q.pop().unwrap().key, 1);
        assert!(q.pop().is_none());
    }

    /// More streams that take a whole buffer for each receive than the
    /// pool has buffers, all with data: the receives the ring has no buffer
    /// for wait in the driver and are submitted as buffers come back, the
    /// ones that waited longest first. Few come back without a buffer
    /// (submitted as their readers asked, most did, in every turn: 30 for
    /// each request served with 8,000 such connections), every stream is
    /// served, and no byte is lost or reordered.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn receives_without_a_buffer_wait_in_the_driver() {
        use crate::driver::Driver;
        use crate::net::{TcpListener, TcpStream};

        const STREAMS: usize = 96;
        const ROUNDS: usize = 40;
        const HEAD: usize = 64;
        const BODY: usize = 6000;
        fn byte(stream: usize, at: usize) -> u8 {
            ((at % 251) ^ stream) as u8
        }
        /// Single-shot stream receives that came back without a buffer,
        /// that waited in the driver, and that were submitted from there;
        /// then those armed, and how many wait now.
        fn counts() -> Option<[u64; 5]> {
            crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                Driver::Uring(u) => {
                    let [dry, waited, submitted] = u.starved_counts;
                    let waiting = u.starved_recvs.live as u64;
                    Some([dry, waited, submitted, u.recv_counts[1], waiting])
                }
                #[allow(unreachable_patterns)]
                _ => None,
            })
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .recv_buffers(16, 4096)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let before = counts().unwrap();
                let mut tasks = Vec::new();
                for i in 0..STREAMS {
                    tasks.push(crate::spawn(async move {
                        let c = TcpStream::connect(addr).await.unwrap();
                        // A request, then its answer, like a client that
                        // uploads: every server stream has data waiting
                        // when its turn comes.
                        let mut at = 0;
                        for _ in 0..ROUNDS {
                            let request: Vec<u8> =
                                (at..at + HEAD + BODY).map(|at| byte(i, at)).collect();
                            let (res, _) = c.write_all(request).await;
                            res.unwrap();
                            at += HEAD + BODY;
                            let (res, _) = c.read(Vec::with_capacity(1)).await;
                            assert_eq!(res.unwrap(), 1);
                        }
                    }));
                }
                for _ in 0..STREAMS {
                    let s = listener.accept().await.unwrap();
                    tasks.push(crate::spawn(async move {
                        let mut got: Vec<u8> = Vec::new();
                        let mut i = None;
                        for round in 1..=ROUNDS {
                            // The head from the pool (a whole buffer each
                            // time, from the second request on), the body
                            // into the stream's own buffer.
                            let head = s.recv().await.unwrap();
                            assert!(!head.is_empty());
                            got.extend_from_slice(&head);
                            drop(head);
                            let i = *i.get_or_insert(usize::from(got[0]));
                            while got.len() < round * (HEAD + BODY) {
                                let room = round * (HEAD + BODY) - got.len();
                                let (res, buf) = s.recv_into(Vec::with_capacity(room)).await;
                                assert_ne!(res.unwrap(), 0, "stream {i}");
                                got.extend_from_slice(&buf);
                            }
                            assert_eq!(got.len(), round * (HEAD + BODY), "stream {i}");
                            let (res, _) = s.write_all(vec![1u8]).await;
                            res.unwrap();
                        }
                        let i = i.unwrap();
                        assert!(
                            got.iter().enumerate().all(|(at, &b)| b == byte(i, at)),
                            "stream {i}"
                        );
                    }));
                }
                let all = async {
                    for t in tasks {
                        t.await.unwrap();
                    }
                };
                crate::time::timeout(Duration::from_secs(60), all)
                    .await
                    .expect("the streams stalled");
                let after = counts().unwrap();
                let [dry, waited, submitted, armed] = [0, 1, 2, 3].map(|i| after[i] - before[i]);
                eprintln!(
                    "{armed} receives of one buffer armed: {waited} waited in the driver, \
                     {submitted} submitted from there, {dry} came back without a buffer"
                );
                assert_eq!(after[4], 0, "receives still wait for a buffer");
                assert_eq!(waited, submitted);
                assert!(waited > 0, "no receive waited: the test starved nothing");
                // One for each receive that found the ring empty while none
                // waited, at most: far fewer than were armed.
                assert!(
                    dry * 4 <= armed,
                    "{dry} of {armed} came back without a buffer"
                );
            });
        match run {
            // Blocked (Docker's seccomp profile, gVisor), missing or too old
            // (5.15): no io_uring worker to test.
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// A stream that goes away while its receive waits for a buffer takes
    /// the receive out of the queue as it goes, wherever in the queue it
    /// is: the queue never holds a receive without an operation.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_that_goes_away_takes_its_waiting_receive_out_of_the_queue() {
        use crate::driver::Driver;
        use crate::net::{TcpListener, TcpStream};
        use crate::time::timeout;

        fn waiting() -> usize {
            crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                Driver::Uring(u) => u.starved_recvs.live,
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            })
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .recv_buffers(2, 1024)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut held = Vec::new();
                let mut clients = Vec::new();
                let mut readers = Vec::new();
                let mut waiters = Vec::new();
                for i in 0..5u8 {
                    let c = TcpStream::connect(addr).await.unwrap();
                    let s = listener.accept().await.unwrap();
                    // `recv_into` first: the stream's receives take whole
                    // buffers from now on.
                    c.write_all(vec![i; 8]).await.0.unwrap();
                    let (res, _) = s.recv_into(Vec::with_capacity(8)).await;
                    assert_eq!(res.unwrap(), 8);
                    c.write_all(vec![i; 100]).await.0.unwrap();
                    clients.push(c);
                    if i < 2 {
                        // Two readers keep both buffers.
                        held.push(s.recv().await.unwrap());
                        readers.push(s);
                    } else {
                        waiters.push(s);
                    }
                }
                // The other three wait for one, in this order; a receive
                // whose future is dropped keeps its place.
                for s in &waiters {
                    let gave_up = timeout(Duration::from_millis(5), s.recv()).await;
                    assert!(gave_up.is_err());
                }
                assert_eq!(waiting(), 3);
                // From the middle of the queue, then from its front.
                drop(waiters.remove(1));
                assert_eq!(waiting(), 2);
                drop(waiters.remove(0));
                assert_eq!(waiting(), 1);
                // The one that is left gets the first buffer that comes back.
                drop(held.pop());
                let data = timeout(Duration::from_secs(5), waiters[0].recv())
                    .await
                    .expect("the receive left in the queue was not served")
                    .unwrap();
                assert!(!data.is_empty() && data.iter().all(|&b| b == 4));
                assert_eq!(waiting(), 0);
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// All streams rest up to the number of connections the constant is made
    /// for; past it, what they cost together stays the same per stream.
    #[test]
    fn the_searches_for_streams_that_rest_have_a_limit() {
        for (waiting, all) in [(1_000, true), (16_384, true), (100_000, false)] {
            let mut searches = Searches::new(4096);
            let rested = (0..waiting).filter(|_| searches.pay(waiting)).count();
            assert_eq!(rested == waiting, all, "{rested} of {waiting}");
            assert!(rested * (waiting / 128) <= waiting * Searches::EARNED);
            // Those that did not come to rest do so as they ask again.
            assert!(rested >= 16_000.min(waiting), "{rested} of {waiting}");
        }
        // What was not used is not kept for a burst.
        let mut searches = Searches::new(4096);
        assert!((0..1_000_000).all(|_| searches.pay(0)));
        let at_once = (0..10_000).filter(|_| searches.pay(1_000_000)).count();
        assert!(at_once <= 2 + 10_000 * 128 / 7_812, "{at_once}");
        assert_eq!(Searches::new(16).lists, 2);
        assert_eq!(Searches::new(1 << 17).lists, 256);
    }

    /// The only multishot receive the worker has: how it waits.
    fn the_rest() -> (Rest, bool) {
        crate::runtime::with_worker(|w| match &*w.driver.borrow() {
            crate::driver::Driver::Uring(u) => {
                let mut all = u.ops.iter().filter_map(|op| match op {
                    OpState::Multi(m) if m.kind == MultiKind::Recv => Some((m.rest, m.armed)),
                    _ => None,
                });
                let one = all.next().expect("no stream receives");
                assert!(all.next().is_none(), "more than one stream receives");
                one
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        })
    }

    /// How many streams the next arming of a receive has to look out for.
    fn streams_rested() -> usize {
        crate::runtime::with_worker(|w| match &*w.driver.borrow() {
            crate::driver::Driver::Uring(u) => u.rested,
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        })
    }

    /// Runs `test` on io_uring with a connected pair of streams, of which
    /// the first is the one under test, unless streams never rest here.
    fn at_rest<F: std::future::Future<Output = ()>>(
        test: impl FnOnce(crate::net::TcpStream, std::net::TcpStream) -> F,
    ) {
        at_rest_with(64, test);
    }

    /// [`at_rest`] with a pool of `buffers`. The ring of whole buffers
    /// starts with sixteen: where it is the only one, a pool of eight has
    /// none to spare, and a stream that rested goes back to a receive.
    fn at_rest_with<F: std::future::Future<Output = ()>>(
        buffers: usize,
        test: impl FnOnce(crate::net::TcpStream, std::net::TcpStream) -> F,
    ) {
        if !tracks_every_poll() {
            eprintln!("skipped: this kernel can lose a poll request");
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_nodelay(true).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .recv_buffers(buffers, 1024)
            .block_on(async move {
                test(crate::net::TcpStream::from_std(stream), peer).await;
                assert_eq!(streams_rested(), 0, "of streams that are gone");
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => eprintln!("skipped: {e}"),
            other => other.unwrap(),
        }
    }

    /// Lets `stream` wait for data long enough for the kernel to have what
    /// it waits with, going to rest on the way if `rest` says so.
    async fn wait_a_while(stream: &crate::net::TcpStream, rest: bool) {
        use crate::time::timeout;
        for rest in [rest, false] {
            let waited = timeout(Duration::from_millis(3), async {
                std::future::poll_fn(|cx| {
                    let poll = stream.poll_recv(cx);
                    if rest && poll.is_pending() {
                        stream.recv_idle();
                    }
                    poll
                })
                .await
            });
            assert!(waited.await.is_err(), "received what nobody sent");
        }
        settled().await;
    }

    /// Waits until the kernel has all that was queued and no receive is left
    /// whose cancellation is under way. A few milliseconds of sleep do not
    /// promise that: on a machine that stands still at the wrong moment they
    /// are over at their first poll, and the worker never parked (#1123).
    async fn settled() {
        until("the kernel has what was queued", || {
            crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                crate::driver::Driver::Uring(u) => {
                    let going = |op: &OpState| matches!(op, OpState::Multi(m) if m.pausing || m.rest == Rest::Resting && m.armed);
                    u.ring.sq_is_empty() && !u.ops.iter().any(going)
                }
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            })
        })
        .await;
    }

    /// Sleeps a little at a time until `done`, for ten seconds at most.
    async fn until(what: &str, done: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "not so: {what}");
            crate::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// A stream at rest has a poll request in the kernel instead of its
    /// receive; what comes is read and handed out; it waits the same way
    /// from the start the next time, and with a receive again once a wait
    /// was short.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_at_rest_waits_with_a_poll_request() {
        use std::io::Write as _;
        at_rest(|stream, mut peer| async move {
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::No, true));
            wait_a_while(&stream, true).await;
            assert_eq!(the_rest(), (Rest::Resting, false));
            peer.write_all(b"one").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"one");
            assert_eq!(the_rest(), (Rest::Expected, false));
            // Long again.
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::Watching, false));
            wait_a_while(&stream, true).await;
            assert_eq!(the_rest(), (Rest::Resting, false));
            peer.write_all(b"two").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"two");
            // Short this time.
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::Watching, false));
            peer.write_all(b"three").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"three");
            assert_eq!(the_rest(), (Rest::No, false));
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::No, true));
            // More than one buffer: the rest of it comes through receives.
            wait_a_while(&stream, true).await;
            peer.write_all(&[7; 5000]).unwrap();
            let mut got = 0;
            while got < 5000 {
                let data = stream.recv().await.unwrap();
                assert!(data.iter().all(|&b| b == 7));
                got += data.len();
                assert_eq!(the_rest().0, Rest::No);
            }
        });
    }

    /// Has the driver look for receives that have waited for long, at `now`.
    fn rest_long_waits(now: u64) -> Option<u64> {
        crate::runtime::with_worker(|w| w.driver.borrow_mut().rest_long_waits(now))
    }

    /// A receive that brings nothing from one look to the next goes to rest
    /// at the second, unasked; one that brings something in between stays a
    /// receive; and there is no further look once none would find anything.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_receive_that_waits_for_long_goes_to_rest_by_itself() {
        use std::io::Write as _;
        const EVERY: u64 = Looks::EVERY;
        at_rest(|stream, mut peer| async move {
            wait_a_while(&stream, false).await;
            // A clock of the test's own: this worker has too few operations
            // to look by itself.
            let mut now = EVERY;
            assert_eq!(rest_long_waits(now), Some(now + EVERY));
            assert_eq!(rest_long_waits(now + EVERY - 1), Some(now + EVERY));
            now += EVERY;
            assert_eq!(rest_long_waits(now), Some(now + EVERY));
            assert_eq!(the_rest(), (Rest::No, true));
            // Something came since: as if it had just been armed.
            peer.write_all(b"one").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"one");
            wait_a_while(&stream, false).await;
            now += EVERY;
            assert_eq!(rest_long_waits(now), Some(now + EVERY));
            assert_eq!(the_rest(), (Rest::No, true));
            now += EVERY;
            assert_eq!(rest_long_waits(now), None);
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::Resting, false));
            assert_eq!(rest_long_waits(now + 9 * EVERY), None);
            peer.write_all(b"two").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"two");
            // The next wait starts as a poll request, and is found to be
            // long the same way.
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::Watching, false));
            for left in [2, 1] {
                now += EVERY;
                assert_eq!(rest_long_waits(now), Some(now + EVERY), "{left}");
                assert_eq!(the_rest(), (Rest::Watching, false));
            }
            now += EVERY;
            assert_eq!(rest_long_waits(now), None);
            assert_eq!(the_rest(), (Rest::Resting, false));
            peer.write_all(b"three").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"three");
        });
    }

    /// Streams at rest, their receives gone.
    fn streams_at_rest() -> usize {
        crate::runtime::with_worker(|w| match &*w.driver.borrow() {
            crate::driver::Driver::Uring(u) => {
                let at_rest = |op: &&OpState| matches!(op, OpState::Multi(m) if m.rest == Rest::Resting && !m.armed);
                u.ops.iter().filter(at_rest).count()
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        })
    }

    /// A look puts [`Looks::RESTS`] streams at rest and leaves the others to
    /// the next sleeps. What is submitted behind it while it goes on gets a
    /// look of its own.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_look_puts_a_few_streams_at_rest_at_a_time() {
        use crate::net::TcpStream;
        use std::io::Write as _;
        const EVERY: u64 = Looks::EVERY;
        const PAUSE: u64 = Looks::PAUSE;
        const RESTS: usize = Looks::RESTS;
        at_rest(|stream, peer| async move {
            let mut pairs = vec![(stream, peer)];
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            for _ in 1..2 * RESTS + 2 {
                let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let stream = TcpStream::from_std(listener.accept().unwrap().0);
                pairs.push((stream, peer));
            }
            for (stream, _) in &pairs {
                wait_a_while(stream, false).await;
            }
            let mut now = EVERY;
            for _ in 0..2 {
                assert_eq!(rest_long_waits(now), Some(now + EVERY));
                now += EVERY;
            }
            for part in 1..3 {
                assert_eq!(rest_long_waits(now), Some(now + PAUSE));
                assert_eq!(rest_long_waits(now + PAUSE - 1), Some(now + PAUSE));
                settled().await;
                assert_eq!(streams_at_rest(), part * RESTS);
                now += PAUSE;
            }
            // The stream that armed last was looked at first. It receives
            // and waits again, where this look does not come by any more.
            let (last, peer) = pairs.last_mut().unwrap();
            peer.write_all(b"one").unwrap();
            assert_eq!(&last.recv().await.unwrap()[..], b"one");
            wait_a_while(last, false).await;
            assert_eq!(streams_at_rest(), 2 * RESTS - 1);
            assert_eq!(rest_long_waits(now), Some(now + EVERY));
            wait_a_while(last, false).await;
            assert_eq!(streams_at_rest(), 2 * RESTS + 1);
            now += EVERY;
            assert_eq!(rest_long_waits(now), Some(now + EVERY));
            now += EVERY;
            assert_eq!(rest_long_waits(now), None);
            assert_eq!(streams_at_rest(), 2 * RESTS + 2);
        });
    }

    /// A wait that begins after `recv_into` took the stream over is a new
    /// one, though no `recv` returned anything in between.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_receive_armed_after_recv_into_has_not_waited_yet() {
        use std::io::Write as _;
        const EVERY: u64 = Looks::EVERY;
        at_rest(|stream, mut peer| async move {
            wait_a_while(&stream, false).await;
            let mut now = EVERY;
            for _ in 0..2 {
                assert_eq!(rest_long_waits(now), Some(now + EVERY));
                now += EVERY;
            }
            peer.write_all(b"one").unwrap();
            let (res, buf) = stream.recv_into(Vec::with_capacity(3)).await;
            assert_eq!((res.unwrap(), &buf[..]), (3, &b"one"[..]));
            wait_a_while(&stream, false).await;
            assert_eq!(rest_long_waits(now), Some(now + EVERY));
            assert_eq!(the_rest(), (Rest::No, true));
            now += EVERY;
            assert_eq!(rest_long_waits(now), None);
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::Resting, false));
        });
    }

    /// A stream whose very first receive had to wait for a pool buffer goes
    /// to rest like any other.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_receive_that_first_waited_for_a_buffer_goes_to_rest() {
        use crate::net::{TcpListener, TcpStream};
        use crate::time::timeout;

        fn starved_and_resting() -> (usize, usize) {
            crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                crate::driver::Driver::Uring(u) => {
                    let resting =
                        |op: &&OpState| matches!(op, OpState::Multi(m) if m.rest == Rest::Resting);
                    (u.starved_recvs.live, u.ops.iter().filter(resting).count())
                }
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            })
        }

        if !tracks_every_poll() {
            eprintln!("skipped: this kernel can lose a poll request");
            return;
        }
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .recv_buffers(2, 1024)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut held = Vec::new();
                let mut streams = Vec::new();
                for i in 0..3u8 {
                    let c = TcpStream::connect(addr).await.unwrap();
                    let s = listener.accept().await.unwrap();
                    // `recv_into` first: the stream's receives take whole
                    // buffers from now on.
                    c.write_all(vec![i; 8]).await.0.unwrap();
                    s.recv_into(Vec::with_capacity(8)).await.0.unwrap();
                    if i < 2 {
                        // Two readers keep both buffers.
                        c.write_all(vec![i; 100]).await.0.unwrap();
                        held.push(s.recv().await.unwrap());
                    }
                    streams.push((c, s));
                }
                let (peer, stream) = &streams[2];
                let short = Duration::from_millis(5);
                let mut looks = (1..).map(|n| rest_long_waits(n * Looks::EVERY));
                for round in 0..2 {
                    assert!(timeout(short, stream.recv()).await.is_err());
                    until("it waits for a buffer", || starved_and_resting() == (1, 0)).await;
                    held.clear();
                    assert!(timeout(short, stream.recv()).await.is_err());
                    until("it has one", || starved_and_resting() == (0, 0)).await;
                    if round == 0 {
                        // Two looks, the second of which marks the wait. Then
                        // `recv_into` takes the stream over and the readers
                        // the buffers: the wait after that is a new one.
                        looks.by_ref().take(2).for_each(drop);
                        peer.write_all(b"one".to_vec()).await.0.unwrap();
                        stream.recv_into(Vec::with_capacity(8)).await.0.unwrap();
                        for (c, s) in &streams[..2] {
                            c.write_all(b"full".to_vec()).await.0.unwrap();
                            held.push(s.recv().await.unwrap());
                        }
                    }
                }
                assert!(looks.next().unwrap().is_some());
                assert!(timeout(short, stream.recv()).await.is_err());
                assert_eq!(starved_and_resting(), (0, 0));
                looks.next();
                assert!(timeout(short, stream.recv()).await.is_err());
                assert_eq!(starved_and_resting(), (0, 1));
                peer.write_all(b"at last".to_vec()).await.0.unwrap();
                assert_eq!(&stream.recv().await.unwrap()[..], b"at last");
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => eprintln!("skipped: {e}"),
            other => other.unwrap(),
        }
    }

    /// A worker with many streams puts those that wait for long at rest
    /// while it has nothing else to do, a few per sleep, then sleeps on.
    /// They all receive afterwards.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn an_idle_worker_puts_its_streams_at_rest_and_sleeps_on() {
        idle_worker(None, |resting| resting == IDLE_STREAMS);
    }

    /// The same where the kernel's searches for the receives are long, and
    /// not all are paid for: the streams that keep theirs are not asked
    /// again and again.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn an_idle_worker_sleeps_on_when_not_all_its_streams_may_rest() {
        idle_worker(Some(1), |resting| (1..IDLE_STREAMS).contains(&resting));
    }

    const IDLE_STREAMS: usize = 2 * Looks::FROM;

    /// Many streams that wait, on a worker with nothing to do, until it
    /// plans no further look; `right` says whether the number at rest is
    /// then. `lists` is how many lists the kernel is taken to have.
    fn idle_worker(lists: Option<usize>, right: fn(usize) -> bool) {
        use crate::net::{TcpListener, TcpStream};

        /// Whether another look is planned, and the worker's parks so far.
        fn planned() -> (bool, u64) {
            crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                crate::driver::Driver::Uring(u) => (u.looks.due != 0, u.turn),
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            })
        }

        if !tracks_every_poll() {
            eprintln!("skipped: this kernel can lose a poll request");
            return;
        }
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                if let Some(lists) = lists {
                    crate::runtime::with_worker(|w| match &mut *w.driver.borrow_mut() {
                        crate::driver::Driver::Uring(u) => u.searches.lists = lists,
                        #[allow(unreachable_patterns)]
                        _ => unreachable!(),
                    });
                }
                let mut peers = Vec::new();
                let mut readers = Vec::new();
                for _ in 0..IDLE_STREAMS {
                    peers.push(TcpStream::connect(addr).await.unwrap());
                    let stream = listener.accept().await.unwrap();
                    readers.push(crate::spawn(async move {
                        let data = stream.recv().await.unwrap();
                        (stream, data.to_vec())
                    }));
                }
                // This task sleeps for long, so that the looks themselves
                // have to end the worker's sleeps. They take about 150 ms in
                // all; the second time is for a machine that stood still, and
                // two wake-ups by this task alone are too few for them.
                for _ in 0..2 {
                    crate::time::sleep(Duration::from_secs(2)).await;
                    if !planned().0 {
                        break;
                    }
                }
                let resting = streams_at_rest();
                assert!(!planned().0, "another look planned, {resting} at rest");
                assert!(right(resting), "{resting} at rest");
                // Then it sleeps on; looks that went on would end about 20
                // sleeps in this second.
                let before = planned().1;
                crate::time::sleep(Duration::from_secs(1)).await;
                let parks = planned().1 - before;
                assert!(parks < 8, "{parks} parks in a second with nothing to do");
                for (i, peer) in peers.iter().enumerate() {
                    peer.write_all(i.to_be_bytes().to_vec()).await.0.unwrap();
                }
                for (i, reader) in readers.into_iter().enumerate() {
                    let (_stream, data) = reader.await.unwrap();
                    assert_eq!(data, i.to_be_bytes());
                }
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => eprintln!("skipped: {e}"),
            other => other.unwrap(),
        }
    }

    /// The end of the stream and a reset reach a stream at rest.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_at_rest_sees_its_peer_leave() {
        at_rest(|stream, peer| async move {
            wait_a_while(&stream, true).await;
            drop(peer);
            assert!(stream.recv().await.unwrap().is_empty());
        });
        at_rest(|stream, peer| async move {
            wait_a_while(&stream, true).await;
            socket_linger_zero(&peer);
            drop(peer);
            let err = stream.recv().await.map(|_| ()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        });
    }

    /// Closing `socket` resets its connection.
    fn socket_linger_zero(socket: &std::net::TcpStream) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the option's value is a `linger` of the size given.
        let res = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(res, 0);
    }

    /// A stream dropped at rest, whether or not the kernel has seen that it
    /// is, closes its socket and leaves nothing in the driver.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_dropped_at_rest_leaves_nothing_behind() {
        use std::io::{Read as _, Write as _};
        for seen in [true, false] {
            for woken in [true, false] {
                at_rest(|stream, mut peer| async move {
                    wait_a_while(&stream, seen).await;
                    stream.recv_idle();
                    if woken {
                        peer.write_all(b"x").unwrap();
                        if seen {
                            crate::time::sleep(Duration::from_millis(3)).await;
                        }
                    }
                    drop(stream);
                    until("the driver has forgotten it", || {
                        crate::observe::worker_stats().tracked_ops == 0
                    })
                    .await;
                    // (A park closes the socket.)
                    peer.set_nonblocking(true).unwrap();
                    until("the socket is closed", || match (&peer).read(&mut [0; 8]) {
                        Ok(n) => {
                            assert_eq!(n, 0, "nobody wrote to the peer");
                            true
                        }
                        Err(e) => e.kind() == io::ErrorKind::ConnectionReset,
                    })
                    .await;
                });
            }
        }
    }

    /// A stream dropped between its rest and its next wait is forgotten too.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_dropped_after_its_rest_is_not_counted() {
        use std::io::Write as _;
        at_rest(|stream, mut peer| async move {
            wait_a_while(&stream, true).await;
            peer.write_all(b"x").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"x");
            assert_eq!(the_rest(), (Rest::Expected, false));
            assert_eq!(streams_rested(), 1);
        });
    }

    /// With more streams than the searches for their receives are paid for,
    /// some keep the receive, and all are served.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn of_very_many_streams_some_keep_their_receive() {
        use std::io::Write as _;
        // The smallest ring has two lists, so this many wait as 19,200 do
        // in a ring of the default size.
        const STREAMS: usize = 300;
        if !tracks_every_poll() {
            eprintln!("skipped: this kernel can lose a poll request");
            return;
        }
        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .ring_entries(8)
            .block_on(async {
                let pairs: Vec<_> = (0..STREAMS)
                    .map(|_| {
                        let (peer, stream) = std::os::unix::net::UnixStream::pair().unwrap();
                        let stream = std::net::TcpStream::from(std::os::fd::OwnedFd::from(stream));
                        (peer, crate::net::TcpStream::from_std(stream))
                    })
                    .collect();
                std::future::poll_fn(|cx| {
                    for (_, stream) in &pairs {
                        assert!(stream.poll_recv(cx).is_pending());
                    }
                    for (_, stream) in &pairs {
                        stream.recv_idle();
                    }
                    std::task::Poll::Ready(())
                })
                .await;
                let (lists, rested) = crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                    crate::driver::Driver::Uring(u) => {
                        let rested = u.ops.iter().filter(|op| match op {
                            OpState::Multi(m) => m.rest.polls(),
                            _ => false,
                        });
                        (u.searches.lists, rested.count())
                    }
                    #[allow(unreachable_patterns)]
                    _ => unreachable!(),
                });
                assert_eq!(lists, 2);
                // Each brings 128 steps, and a search takes 150.
                assert!(rested * 150 <= STREAMS * 128, "{rested} rest");
                assert!(rested * 150 > (STREAMS - 2) * 128, "{rested} rest");
                for (i, (mut peer, stream)) in pairs.iter().map(|(p, s)| (p, s)).enumerate() {
                    peer.write_all(&[i as u8]).unwrap();
                    assert_eq!(&stream.recv().await.unwrap()[..], [i as u8]);
                }
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => eprintln!("skipped: {e}"),
            other => other.unwrap(),
        }
    }

    /// A receive that is started again, because the end of the stream came
    /// without word (`StreamSocket::end_was_missed`), is one at rest too.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_at_rest_starts_its_wait_again() {
        use std::io::Write as _;
        at_rest(|stream, mut peer| async move {
            wait_a_while(&stream, true).await;
            crate::runtime::with_worker(|w| match &mut *w.driver.borrow_mut() {
                crate::driver::Driver::Uring(u) => {
                    let mut keys = (0..64).filter(|&key| {
                        matches!(u.ops.get_mut(key), Some(OpState::Multi(m)) if m.rest.polls())
                    });
                    let key = keys.next().expect("a stream at rest");
                    drop(keys);
                    u.restart_multi(key);
                }
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            });
            until("its rest is over", || the_rest() == (Rest::Rested, false)).await;
            // Nothing to read: it waits with a receive.
            wait_a_while(&stream, false).await;
            assert_eq!(the_rest(), (Rest::No, true));
            peer.write_all(b"x").unwrap();
            assert_eq!(&stream.recv().await.unwrap()[..], b"x");
        });
    }

    /// Of streams that wait with a poll request, one whose bytes came while
    /// it waited is served before those that found theirs as they began to
    /// wait: the order that receives keep, see
    /// `a_receive_that_waited_is_served_before_those_just_submitted`. (Unix
    /// sockets for the reason given there.)
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_at_rest_that_waited_is_served_first() {
        use std::cell::{Cell, RefCell};
        use std::io::Write as _;
        use std::rc::Rc;
        const STREAMS: usize = 8;
        at_rest(|_, _| async {
            for left_out in 0..STREAMS {
                let (peers, streams): (Vec<_>, Vec<_>) = (0..STREAMS)
                    .map(|_| {
                        let (peer, stream) = std::os::unix::net::UnixStream::pair().unwrap();
                        let stream = std::net::TcpStream::from(std::os::fd::OwnedFd::from(stream));
                        (peer, crate::net::TcpStream::from_std(stream))
                    })
                    .unzip();
                let peers = Rc::new(peers);
                let served = Rc::new(RefCell::new(Vec::new()));
                let late = Rc::new(Cell::new(false));
                let resting = Rc::new(Cell::new(0));
                let mut tasks = Vec::new();
                for (id, stream) in streams.into_iter().enumerate() {
                    let (peers, served, late) = (peers.clone(), served.clone(), late.clone());
                    let resting = resting.clone();
                    tasks.push(crate::spawn(async move {
                        wait_a_while(&stream, true).await;
                        resting.set(resting.get() + 1);
                        stream.recv().await.unwrap();
                        served.borrow_mut().push(id);
                        if id == left_out {
                            return;
                        }
                        // The first of this turn sends to the one left out,
                        // which waits in the kernel. Each sends to itself
                        // before it waits again.
                        if !late.replace(true) {
                            (&peers[left_out]).write_all(b"late").unwrap();
                        }
                        (&peers[id]).write_all(b"again").unwrap();
                        stream.recv().await.unwrap();
                        served.borrow_mut().push(id);
                    }));
                }
                // All wait, however late their timers ran, and the kernel has
                // what they wait with.
                while resting.get() < STREAMS {
                    crate::time::sleep(Duration::from_millis(1)).await;
                }
                crate::time::sleep(Duration::from_millis(3)).await;
                for (id, mut peer) in peers.iter().enumerate() {
                    if id != left_out {
                        peer.write_all(b"first").unwrap();
                    }
                }
                for task in tasks {
                    task.await.unwrap();
                }
                let served = served.borrow();
                assert_eq!(served.len(), 2 * STREAMS - 1);
                assert_eq!(
                    served[STREAMS - 1],
                    left_out,
                    "served in the order {served:?}"
                );
            }
        });
    }

    /// Whatever moment a stream goes to rest at, with its peer sending
    /// meanwhile, and whichever way it is read: every byte arrives once,
    /// in order.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn streams_that_rest_at_any_moment_lose_and_reorder_nothing() {
        use crate::time::timeout;
        use std::io::Write as _;
        const BYTES: usize = 400_000;
        for (buffers, threaded) in [(8, false), (8, true), (64, false), (64, true)] {
            at_rest_with(buffers, |stream, mut peer| async move {
                let mut random = 0x9e37_79b9_7f4a_7c15u64;
                let mut next = move |below: usize| {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    (random >> 33) as usize % below
                };
                let sent: Vec<u8> = (0..BYTES).map(|i| (i % 251) as u8).collect();
                let mut unsent = Some((peer.try_clone().unwrap(), 0));
                let writer = threaded.then(|| {
                    unsent = None;
                    let sent = sent.clone();
                    std::thread::spawn(move || {
                        let mut at = 0;
                        while at < BYTES {
                            let n = (1 + at * 7 % 1500).min(BYTES - at);
                            peer.write_all(&sent[at..at + n]).unwrap();
                            at += n;
                            if at % 5 == 0 {
                                std::thread::sleep(Duration::from_micros((at % 90) as u64));
                            }
                        }
                    })
                });
                let mut got = Vec::with_capacity(BYTES);
                let (mut rests, mut into) = (0, 0);
                while got.len() < BYTES {
                    // Without a thread, this one sends between any two steps.
                    let received = got.len();
                    let mut send = |chance: usize| {
                        if let Some((peer, at)) = &mut unsent {
                            if next(chance) == 0 && *at < BYTES && *at - received < 20_000 {
                                let n = (1 + next(1500)).min(BYTES - *at);
                                peer.write_all(&sent[*at..*at + n]).unwrap();
                                *at += n;
                            }
                        }
                    };
                    send(2);
                    let idle = rests % 3 != 2;
                    rests += 1;
                    let recv = std::future::poll_fn(|cx| {
                        let poll = stream.poll_recv(cx);
                        if idle && poll.is_pending() {
                            send(3);
                            stream.recv_idle();
                            send(3);
                        }
                        poll
                    });
                    match timeout(Duration::from_micros(200), recv).await {
                        Ok(data) => got.extend_from_slice(&data.unwrap()),
                        Err(_) => send(1),
                    }
                    if rests % 17 == 0 && got.len() < BYTES {
                        send(1);
                        if !unsent.as_ref().is_some_and(|u| u.1 <= got.len()) {
                            into += 1;
                            let (res, data) = stream.recv_into(Vec::with_capacity(700)).await;
                            assert_eq!(res.unwrap(), data.len());
                            got.extend_from_slice(&data);
                        }
                    }
                }
                assert!(got == sent, "bytes lost, repeated or out of order");
                assert!(rests > 100 && into > 10, "{rests} waits, {into} recv_into");
                if let Some(writer) = writer {
                    writer.join().unwrap();
                }
            });
        }
    }

    /// A runtime that ends with a stream at rest ends as always.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_runtime_ends_with_streams_at_rest() {
        let mut kept = None;
        at_rest(|stream, peer| {
            kept = Some(peer);
            async move {
                crate::spawn(async move {
                    wait_a_while(&stream, true).await;
                    let _ = stream.recv().await;
                });
                crate::time::sleep(Duration::from_millis(20)).await;
            }
        });
    }

    /// A runtime that ends while receives wait for a buffer in the driver:
    /// nothing of them is in the kernel, and the worker shuts down as with
    /// none.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_runtime_ends_while_receives_wait_for_a_buffer() {
        use crate::driver::Driver;
        use crate::net::{TcpListener, TcpStream};

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .recv_buffers(2, 1024)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut held = Vec::new();
                let mut streams = Vec::new();
                for i in 0..6u8 {
                    let c = TcpStream::connect(addr).await.unwrap();
                    let s = listener.accept().await.unwrap();
                    // `recv_into` first: the stream's receives take whole
                    // buffers from now on.
                    c.write_all(vec![i; 8]).await.0.unwrap();
                    let (res, _) = s.recv_into(Vec::with_capacity(8)).await;
                    assert_eq!(res.unwrap(), 8);
                    c.write_all(vec![i; 100]).await.0.unwrap();
                    streams.push(c);
                    if i < 2 {
                        // Two readers keep both buffers.
                        held.push(s.recv().await.unwrap());
                        streams.push(s);
                    } else {
                        // The others wait for one, in tasks that are still
                        // waiting when the runtime ends.
                        crate::spawn(async move {
                            let _ = s.recv().await;
                            unreachable!("no buffer came back");
                        });
                    }
                }
                crate::time::sleep(Duration::from_millis(50)).await;
                let waiting = crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                    Driver::Uring(u) => u.starved_recvs.live,
                    #[allow(unreachable_patterns)]
                    _ => unreachable!(),
                });
                assert_eq!(waiting, 4);
                // The buffers and the streams outlive the runtime.
                (held, streams)
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => drop(other.unwrap()),
        }
    }

    /// Polls `wait` once, which has to begin to wait, and drops it.
    async fn waits<F: std::future::Future>(wait: F) {
        let mut wait = std::pin::pin!(wait);
        std::future::poll_fn(|cx| {
            assert!(wait.as_mut().poll(cx).is_pending(), "did not wait");
            Poll::Ready(())
        })
        .await;
    }

    /// `wait` with a limit no working machine reaches: one that takes longer
    /// was never woken.
    async fn woken<F: std::future::Future>(wait: F) -> F::Output {
        let wait = crate::time::timeout(Duration::from_secs(5), wait);
        wait.await.expect("nothing woke the task")
    }

    /// A connected pair of streams, the first of which has received a byte
    /// with `recv_into`: its receives take a whole buffer each.
    async fn bulk_stream() -> (crate::net::TcpStream, std::net::TcpStream) {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stream = crate::net::TcpStream::from_std(listener.accept().unwrap().0);
        peer.write_all(b"!").unwrap();
        let (got, _) = stream.recv_into(Vec::with_capacity(1)).await;
        assert_eq!(got.unwrap(), 1);
        (stream, peer)
    }

    /// How many stream receives wait in the driver for a whole buffer.
    fn waiting_for_a_whole_buffer() -> usize {
        crate::runtime::with_worker(|w| match &*w.driver.borrow() {
            crate::driver::Driver::Uring(u) => u.starved_recvs.live,
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        })
    }

    /// `recv_into` stops a receive that waits for a whole buffer, which the
    /// kernel has never seen: no completion says so, the driver does. It
    /// then needs no buffer of the pool, and neither does it get one.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn recv_into_takes_over_from_a_receive_that_waits_for_a_buffer() {
        use std::io::Write as _;
        at_rest_with(4, |_stream, _peer| async move {
            let (hog, mut hog_peer) = bulk_stream().await;
            let (stream, mut peer) = bulk_stream().await;
            let mut held = Vec::new();
            while crate::runtime::with_worker(|w| {
                w.driver.borrow().ensure_recv_buffer(RecvKind::Datagram)
            }) {
                hog_peer.write_all(b"kept").unwrap();
                held.push(woken(hog.recv()).await.unwrap());
            }
            waits(stream.recv()).await;
            assert_eq!(waiting_for_a_whole_buffer(), 1);
            peer.write_all(b"hello").unwrap();
            let (got, data) = woken(stream.recv_into(Vec::with_capacity(8))).await;
            assert_eq!((got.unwrap(), &data[..]), (5, &b"hello"[..]));
            assert_eq!(waiting_for_a_whole_buffer(), 0);
            drop(held);
        });
    }

    /// Lets the worker run until no receive of `kind` finds a buffer: from
    /// the turn on in which data nobody reads filled the last one.
    async fn pool_filled(kind: RecvKind) {
        let start = std::time::Instant::now();
        while crate::runtime::with_worker(|w| w.driver.borrow().ensure_recv_buffer(kind)) {
            assert!(start.elapsed() < Duration::from_secs(10), "not filled");
            crate::yield_now().await;
        }
    }

    /// Of a worker's two receive buffers a reader keeps one, and the data of
    /// a stream that nobody reads fills the other in the very turn in which
    /// a second stream asks for one. That data leaves the pool a turn later
    /// at the earliest, and only the task that waits asks for it: nothing
    /// else brings the worker back.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_stream_waits_a_turn_at_most_for_buffers_nobody_reads() {
        use std::io::Write as _;
        at_rest_with(2, |stalled, mut peer| async move {
            // Whatever `GIONG_RECV_MODE` says: receives of one buffer wait
            // in the driver.
            crate::runtime::with_worker(|w| match &mut *w.driver.borrow_mut() {
                crate::driver::Driver::Uring(u) => {
                    u.recv_mode = RecvMode::Multishot;
                    u.once_now = false;
                }
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            });
            peer.write_all(&[1; 1024]).unwrap();
            let held = stalled.recv().await.unwrap();
            peer.write_all(&[2; 8 * 1024]).unwrap();
            pool_filled(RecvKind::Stream).await;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let stream = crate::net::TcpStream::from_std(listener.accept().unwrap().0);
            peer.write_all(b"hello").unwrap();
            assert_eq!(&woken(stream.recv()).await.unwrap()[..], b"hello");
            drop(held);
        });
    }

    /// The same for datagrams, which take their buffers from the other ring.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_datagram_waits_a_turn_at_most_for_buffers_nobody_reads() {
        use crate::net::UdpSocket;
        at_rest_with(2, |_stream, _peer| async move {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let stalled = UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = stalled.local_addr().unwrap();
            peer.send_to(b"kept", to).unwrap();
            let held = stalled.recv_from().await.unwrap();
            // The receive that found the ring empty after this one has
            // ended: one more goes in, with the last buffer.
            waits(stalled.recv_from()).await;
            peer.send_to(b"unread", to).unwrap();
            pool_filled(RecvKind::Datagram).await;

            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.send_to(b"hello", socket.local_addr().unwrap())
                .unwrap();
            let (data, _) = woken(socket.recv_from()).await.unwrap();
            assert_eq!(&data[..], b"hello");
            drop(held);
        });
    }

    /// Streams that take a whole buffer for each receive (those that read
    /// with `recv_into`: uploads) and outnumber the buffers: every receive
    /// that comes back without one asks for the data nobody is reading to be
    /// moved out of the pool. However many ask, the tracked operations are
    /// scanned once in a turn at most (each asked scanned, which took two
    /// thirds of a worker's time with 4,000 such connections), and no byte
    /// is lost or reordered.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn starved_receives_scan_for_unread_data_once_in_a_turn() {
        use crate::driver::Driver;
        use crate::net::{TcpListener, TcpStream};

        const STREAMS: usize = 96;
        const BYTES: usize = 256 * 1024;
        fn byte(stream: usize, at: usize) -> u8 {
            ((at % 251) ^ stream) as u8
        }
        /// The turns counted, and how often a scan was asked for and made.
        fn counts() -> Option<[u64; 3]> {
            crate::runtime::with_worker(|w| match &*w.driver.borrow() {
                Driver::Uring(u) => Some([u.turn, u.evacuations[0], u.evacuations[1]]),
                #[allow(unreachable_patterns)]
                _ => None,
            })
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .recv_buffers(16, 4096)
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let before = counts().unwrap();
                let mut tasks = Vec::new();
                for i in 0..STREAMS {
                    tasks.push(crate::spawn(async move {
                        let c = TcpStream::connect(addr).await.unwrap();
                        let mut at = 0;
                        while at < BYTES {
                            let chunk: Vec<u8> = (at..at + 8192).map(|at| byte(i, at)).collect();
                            let (res, _) = c.write_all(chunk).await;
                            res.unwrap();
                            at += 8192;
                        }
                    }));
                }
                for _ in 0..STREAMS {
                    let s = listener.accept().await.unwrap();
                    tasks.push(crate::spawn(async move {
                        // A pooled receive, then one into a buffer of its
                        // own, like a server that reads a head and then a
                        // body: the pooled ones take a whole buffer each.
                        let first = s.recv().await.unwrap();
                        let i = usize::from(first[0]);
                        let mut got = first.to_vec();
                        drop(first);
                        loop {
                            let (res, buf) = s.recv_into(Vec::with_capacity(4096)).await;
                            if res.unwrap() == 0 {
                                break;
                            }
                            got.extend_from_slice(&buf);
                            let data = s.recv().await.unwrap();
                            if data.is_empty() {
                                break;
                            }
                            got.extend_from_slice(&data);
                        }
                        assert_eq!(got.len(), BYTES, "stream {i}");
                        assert!(
                            got.iter().enumerate().all(|(at, &b)| b == byte(i, at)),
                            "stream {i}"
                        );
                    }));
                }
                let all = async {
                    for t in tasks {
                        t.await.unwrap();
                    }
                };
                crate::time::timeout(Duration::from_secs(60), all)
                    .await
                    .expect("the streams stalled");
                let after = counts().unwrap();
                let [turns, asked, scans] = [0, 1, 2].map(|i| after[i] - before[i]);
                eprintln!("{turns} turns, {asked} scans asked for, {scans} made");
                assert!(scans <= turns, "{scans} scans in {turns} turns");
            });
        match run {
            // Blocked (Docker's seccomp profile, gVisor), missing or too old
            // (5.15): no io_uring worker to test.
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }

    /// Data that came in this turn stays in the pool, and the one who asks
    /// for it to be moved is told to ask again: nothing else would bring
    /// the buffer back. The next turn moves it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn unread_data_of_this_turn_is_reported_and_moved_in_the_next() {
        use crate::driver::Driver;
        use crate::net::TcpStream;
        use std::future::Future;
        use std::io::Write;
        use std::task::Poll;

        /// Buffers with unread data, whether asking to move them leaves
        /// some, and how many it leaves.
        fn ask() -> (usize, bool, usize) {
            crate::runtime::with_worker(|w| match &mut *w.driver.borrow_mut() {
                Driver::Uring(u) => (u.pooled_queued, u.evacuate(), u.pooled_queued),
                #[allow(unreachable_patterns)]
                _ => unreachable!("not the io_uring driver"),
            })
        }

        let run = crate::runtime::Builder::new()
            .driver(crate::DriverKind::IoUring)
            .block_on(async {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let s = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let (mut peer, _) = listener.accept().unwrap();
                let mut unread = std::pin::pin!(s.recv());
                // The data wakes this task in the turn it comes in, and the
                // task asks instead of reading.
                let mut waits = false;
                let came = std::future::poll_fn(|cx| {
                    if !waits {
                        waits = true;
                        assert!(unread.as_mut().poll(cx).is_pending());
                        assert_eq!(ask(), (0, false, 0));
                        peer.write_all(b"unread").unwrap();
                        return Poll::Pending;
                    }
                    match ask() {
                        (0, left, _) => {
                            assert!(!left);
                            Poll::Pending
                        }
                        came => Poll::Ready(came),
                    }
                });
                let came = crate::time::timeout(Duration::from_secs(60), came).await;
                assert_eq!(came.expect("no data came"), (1, true, 1));
                assert_eq!(ask(), (1, true, 1), "still the same turn");
                crate::time::sleep(Duration::from_millis(1)).await;
                assert_eq!(ask(), (1, false, 0));
                assert_eq!(&unread.await.unwrap()[..], b"unread");
            });
        match run {
            Err(e) if crate::driver::io_uring_unusable(&e) => {
                eprintln!("skipped: {e}");
            }
            other => other.unwrap(),
        }
    }
}

/// Kani proofs (`scripts/check.sh kani`) for the lifetime of a single-shot
/// operation in the io_uring driver: the same functions the driver calls
/// ([`poll_single`], [`cancel_single`], [`Uring::single_cqe`]) on a real
/// slab, against a model of the kernel that posts the operation's
/// completions in any order relative to the future's polls and drop.
///
/// For any interleaving of three events (the kernel posts the next
/// completion; the future polls; the future is dropped), followed by the
/// kernel posting whatever is left and a last poll, it proves the list
/// below. Three are enough for every order: at most three events change
/// the state (two completions, and either the poll that collects the
/// result or the drop), and a poll that finds the operation pending
/// changes nothing but the waker.
///
/// * the slab entry stays until the kernel's last completion for it (a
///   reused key would deliver a completion to another operation), and is
///   gone once the future and the kernel are both done;
/// * resources handed over by a dropped future are released (reach the
///   graveyard) only after the kernel's last completion, exactly once; a
///   zero-copy send's hold likewise only after its notification;
/// * the future gets its result once, the one the kernel posted, and only
///   a send that leaves a hold gets it before the last completion;
/// * a descriptor an open produced after its future was dropped is closed
///   exactly once, and never one the future collected.
///
/// The kernel model covers a plain operation (one completion) and a
/// zero-copy send (a result flagged `MORE` then a notification, or a single
/// completion), with any result in -2..=2 and either notification usage.
/// Not covered: multishot operations, the `Op` future's own code around
/// these calls (the thread-local worker lookup, the retry on `EAGAIN`, the
/// copy fallback on `EOPNOTSUPP`), the SQEs submitted (`AsyncCancel`,
/// `Close`), and the epoll driver's lifecycle.
///
/// The proofs use a slab of bare [`Lifecycle`]s whose leftovers are a
/// concrete type ([`Left`]) instead of the driver's `OpState`s holding
/// `Box<dyn Any>`: the functions are generic over both, and Kani cannot
/// follow the drop code of a `Box<dyn Any>` (any type the crate ever boxes
/// that way, recursively through `ZeroCopyHold`), nor of a multishot
/// queue, within its memory.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// What a dropped operation leaves with the driver in the proofs.
    enum Left {
        /// The resources the future handed over.
        Resources,
        Hold(Box<ZeroCopyHold>),
    }

    impl Leftover for Left {
        fn from_hold(hold: Box<ZeroCopyHold>) -> Self {
            Left::Hold(hold)
        }
        fn as_hold(&self) -> Option<&ZeroCopyHold> {
            match self {
                Left::Hold(hold) => Some(hold),
                Left::Resources => None,
            }
        }
    }

    struct Model {
        ops: Slab<Lifecycle<Left>>,
        key: usize,
        graveyard: Vec<Left>,
        // The operation.
        zero_copy: bool,
        with_hold: bool,
        opens: bool,
        hold: Option<Box<ZeroCopyHold>>,
        // The kernel's side.
        posted: u8,
        last_posted: bool,
        /// The result the kernel posted (in the first completion).
        result: i32,
        // The future's side.
        alive: bool,
        collected: Option<(i32, u32)>,
        closed: u8,
    }

    impl Model {
        fn new() -> Self {
            let zero_copy: bool = kani::any();
            let with_hold = zero_copy && kani::any::<bool>();
            let mut ops = Slab::new();
            let key = ops.insert(Lifecycle::Waiting(KeptWaker::new(Waker::noop())));
            Self {
                ops,
                key,
                graveyard: Vec::with_capacity(2),
                zero_copy,
                with_hold,
                opens: !zero_copy && kani::any::<bool>(),
                hold: with_hold.then(|| {
                    Box::new(ZeroCopyHold {
                        owners: Vec::new(),
                        scratch: Vec::new(),
                        copied: Rc::new(std::cell::Cell::new(false)),
                    })
                }),
                posted: 0,
                last_posted: false,
                result: 0,
                alive: true,
                collected: None,
                closed: 0,
            }
        }

        /// The kernel posts the operation's next completion and the driver
        /// dispatches it.
        fn kernel_posts(&mut self) {
            let res: i32 = kani::any();
            kani::assume((-2..=2).contains(&res));
            let (res, flags, more) = if self.zero_copy && self.posted == 1 {
                // The notification; its result says whether it copied.
                let copied = if kani::any() { NOTIF_COPIED as i32 } else { 0 };
                (copied, F_NOTIF, false)
            } else {
                self.result = res;
                // A zero-copy send's result: flagged MORE when its
                // notification follows (not always: not when it fails).
                let more = self.zero_copy && kani::any::<bool>();
                (res, if more { F_MORE } else { 0 }, more)
            };
            let Some(lc) = self.ops.get_mut(self.key) else {
                panic!("a completion for an entry that is gone");
            };
            let before = self.graveyard.len();
            let (remove, fd) = Uring::single_cqe(lc, res, flags, more, &mut self.graveyard);
            if more {
                assert!(
                    self.graveyard.len() == before,
                    "released before the notification"
                );
            }
            if remove {
                self.ops.remove(self.key);
            }
            if let Some(fd) = fd {
                assert!(
                    fd == self.result && self.opens,
                    "closed a descriptor it does not own"
                );
                self.closed += 1;
            }
            self.posted += 1;
            self.last_posted = !more;
        }

        fn poll(&mut self) {
            let waker = Waker::noop();
            if let Poll::Ready(out) = poll_single(&mut self.ops, self.key, waker, &mut self.hold) {
                self.collected = Some(out);
            }
        }

        fn drop_future(&mut self) {
            self.alive = false;
            let data = Some(Left::Resources);
            match cancel_single(
                &mut self.ops,
                self.key,
                data,
                self.opens,
                &mut self.graveyard,
            ) {
                AfterCancel::Close(fd) => {
                    assert!(self.last_posted && self.opens && fd == self.result && fd >= 0);
                    self.closed += 1;
                }
                AfterCancel::Cancel => assert!(!self.last_posted),
                AfterCancel::Nothing => {}
            }
        }

        fn step(&mut self) {
            let pending = self.alive && self.collected.is_none();
            match kani::any::<u8>() {
                0 if !self.last_posted => self.kernel_posts(),
                1 if pending => self.poll(),
                2 if pending => self.drop_future(),
                _ => {}
            }
            self.check();
        }

        /// What holds after every step.
        fn check(&self) {
            if !self.last_posted {
                assert!(
                    self.graveyard.is_empty(),
                    "released while the kernel may use it"
                );
                assert!(
                    self.ops.get(self.key).is_some(),
                    "entry gone while in flight"
                );
            }
            if let Some((res, _)) = self.collected {
                assert!(
                    self.last_posted || self.with_hold,
                    "a result before the last completion"
                );
                assert!(res == self.result, "not the result the kernel posted");
            }
        }

        /// The kernel posts what is left, the future (if any) polls once
        /// more, and both are done.
        fn finish(mut self) {
            // A zero-copy send posts at most two completions.
            if !self.last_posted {
                self.kernel_posts();
                self.check();
            }
            if !self.last_posted {
                self.kernel_posts();
                self.check();
            }
            assert!(self.last_posted);
            if self.alive && self.collected.is_none() {
                self.poll();
                assert!(self.collected.is_some(), "the future never gets its result");
                self.check();
            }
            assert!(self.ops.get(self.key).is_none(), "entry left behind");
            assert!(self.ops.len() == 0);
            let handed_over =
                usize::from(!self.alive) + usize::from(self.with_hold && self.hold.is_none());
            assert!(
                self.graveyard.len() == handed_over,
                "released twice or never"
            );
            let unowned_fd = self.opens && !self.alive && self.result >= 0;
            assert!(
                self.closed == u8::from(unowned_fd),
                "a descriptor closed wrongly"
            );
            // Dropping the harness's bookkeeping only adds drop code.
            mem::forget(self);
        }
    }

    /// Three free events, then the end (see the module docs). One
    /// harness for every kind of operation: split by kind, the zero-copy
    /// send alone took twice as long and as much memory.
    #[kani::proof]
    #[kani::unwind(3)]
    fn resources_outlive_the_kernel() {
        let mut m = Model::new();
        m.step();
        m.step();
        m.step();
        m.finish();
    }
}
