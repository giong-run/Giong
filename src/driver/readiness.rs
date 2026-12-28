//! The readiness drivers: epoll on Linux, for machines where io_uring is
//! blocked or missing, and kqueue on macOS. Both are this one driver over a
//! different [`Poller`]: everything below is written once, and the poller
//! only registers descriptors and reports which became ready. The poller is
//! a type parameter, so each build has direct calls and no indirection.
//!
//! Operations are tried at once with a non-blocking system call. One that
//! would block waits for its descriptor to become ready and is tried again
//! the next time its future is polled. Each descriptor is registered once,
//! edge-triggered for reading and writing, the first time an operation uses
//! it, and set to non-blocking mode then.
//!
//! * Multishot accept and receive become "try on poll": nothing is read
//!   until the owner asks, so data waits in the kernel's socket buffer and
//!   TCP flow control does the pushing back. A receive fills the buffer the
//!   kernel would have taken from the worker's pool, and reports it with
//!   io_uring's completion flags, so the socket code has one path for both
//!   drivers.
//! * File operations run on the blocking threads ([`super::blocking`]): a
//!   regular file is always "ready", so waiting for the disk on the worker
//!   would stall every connection on it.
//! * Cancelling an operation that waits for readiness frees its resources at
//!   once: no system call is in progress. One on a blocking thread keeps them
//!   until the thread is done, exactly like an io_uring operation in flight.
//! * A descriptor that blocking threads are using is closed only once the
//!   last of them has reported. io_uring operations hold a reference to the
//!   file; a thread holds only the number, which the kernel would otherwise
//!   hand to the next `open` while the thread is about to use it.
//!
//! An operation that finishes at once does not yield, so a task whose every
//! read and write succeeds immediately could keep the worker to itself. A
//! budget of [`BUDGET`](super::budget::BUDGET) immediate operations per task poll prevents that:
//! once it is spent, operations report "pending" and wake their task again,
//! which puts it at the back of the run queue.

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::mem;
use std::os::fd::RawFd;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use super::blocking::{self, Cancel, Completions};
use super::budget::spend_budget;
use super::{Io, MultiIo, MultiKind, MultiPoll, Park, Start, BUFFER_SHIFT, F_BUFFER, F_MORE};
use crate::buf::{BufPool, RecvBuf};
use crate::executor::KeptWaker;
use crate::slab::Slab;
use crate::sys;

#[cfg(any(target_os = "macos", giong_inject_enobufs))]
mod nobufs;

/// What the readiness driver needs from the kernel's event queue (epoll,
/// kqueue). Tokens are 64 bits: [`WAKE`] and [`DONE`] for the two bells,
/// otherwise a descriptor number in the lower half and a generation in the
/// upper half.
pub(crate) trait Poller: Sized {
    /// A look that cannot wait (`Park::Poll`) is skipped while no
    /// descriptor is registered: it could only find the two bells, whose
    /// news keeps (the blocking threads' reports are read from memory, and
    /// a wake-up stays pending for the next wait). Set where a look costs
    /// far more than the polls between looks: on macOS each `kevent` is an
    /// involuntary context switch (about 20 µs on the CI runners), while an
    /// `epoll_wait` that finds nothing is cheap, so epoll keeps looking.
    const SKIP_EMPTY_POLL: bool;
    /// The worker's wake-up ([`waker`](Self::waker)) needs no descriptor and
    /// no draining, so the blocking threads ring it too, and not a bell of
    /// their own.
    const WAKES_WITHOUT_DRAIN: bool = false;
    /// Creates the event queue.
    fn new() -> io::Result<Self>;
    /// Times short waits exactly, without the kernel's timer slack (see
    /// `Builder::precise_timers`). Only kqueue has that slack.
    fn set_precise_timers(&mut self, _enable: bool) {}
    /// Makes the worker's wake-up: ringing it from any thread makes
    /// [`wait`](Self::wait) report an event with the token [`WAKE`], and
    /// [`WakeHandle::seen`](super::WakeHandle) resets it. Called once.
    fn waker(&self) -> io::Result<super::WakeHandle>;
    /// Watches a bell for readability, level-triggered.
    fn watch(&self, fd: RawFd, token: u64) -> io::Result<()>;
    /// Registers a descriptor for reading and writing, edge-triggered;
    /// `-errno` on failure. Registering a number again replaces the old
    /// registration.
    fn register(&self, fd: RawFd, token: u64) -> Result<(), i32>;
    /// Adds back a descriptor that [`unregister`](Self::unregister) took
    /// out, as [`register`](Self::register) registers one (but only for
    /// reading with [`WATCHES_LATER`](Self::WATCHES_LATER)); readiness that
    /// is already there is reported. 0, or `-errno`.
    fn rearm(&self, fd: RawFd, token: u64) -> i32;
    /// Takes a registered descriptor out of the set; `false` if the kernel
    /// refused.
    fn unregister(&self, fd: RawFd) -> bool;
    /// Waits for events, for at most `timeout` (`None`: no limit), and
    /// returns how many arrived. An interrupted wait returns 0; an error the
    /// event loop cannot go on after stops the worker
    /// ([`super::event_loop_failed`]).
    fn wait(&mut self, timeout: Option<Duration>) -> usize;
    /// Event `i` of the last wait: its token, and whether it means
    /// "readable" and "writable" (end of stream and errors count as both
    /// where they apply).
    fn event(&self, i: usize) -> (u64, bool, bool);
    /// The poller says when a short receive may leave something behind
    /// ([`stops_short`](Self::stops_short)), so a TCP stream whose last
    /// receive came back short may skip the next one until data is reported
    /// (see [`Registration::dry`]).
    const TELLS_STOPS_SHORT: bool = false;
    /// An `accept` on a listener that found no connection is not made again
    /// until the poller reports the listener readable (see
    /// [`Readiness::accept_edge`]).
    const SKIPS_EMPTY_ACCEPT: bool = false;
    /// The same for the receive of a datagram socket's
    /// [`poll_multi`](Readiness::poll_multi).
    const SKIPS_EMPTY_DATAGRAM: bool = false;
    /// Whether event `i` of the last wait reports what a receive that came
    /// back short may leave behind without a later event: urgent data
    /// (`EPOLLPRI`; a TCP receive stops at its mark, with data queued behind
    /// it), or the peer's end of stream or an error (`EPOLLRDHUP`,
    /// `EPOLLHUP`, `EPOLLERR`; the receive that takes the last data does not
    /// report the end, and no event comes for it again).
    fn stops_short(&self, _i: usize) -> bool {
        true
    }
    /// A "readable" event says how much there is to take
    /// ([`readable`](Self::readable)), so a short receive that took less
    /// than that is known to have left something behind (urgent data).
    const COUNTS_BYTES: bool = false;
    /// As [`COUNTS_BYTES`](Self::COUNTS_BYTES), for the connections that
    /// wait on a listener: the `accept` that takes the last of them is known
    /// to be the last. The count may be too high (macOS counts some that
    /// `accept` does not give yet): then one `accept` finds nothing, and the
    /// event of the connection that was missing is still to come.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    const COUNTS_CONNECTIONS: bool = false;
    /// How much there is to take, as event `i` of the last wait says.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    fn readable(&self, _i: usize) -> u32 {
        0
    }
    /// A socket is registered by the next wait, in the same system call
    /// ([`watch_next`](Self::watch_next)), and for writing only while an
    /// operation waits to write.
    ///
    /// On kqueue reading and writing are two registrations, and the one for
    /// writing reports each time the peer acknowledges data, whether or not
    /// anyone waits for room. (On Linux a socket says "writable" again only
    /// after a send found it full.)
    const WATCHES_LATER: bool = false;
    /// The next wait registers `fd` before it waits: for reading, until the
    /// descriptor is closed, or for writing, until the one event that says
    /// so. Readiness that is already there is reported.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    fn watch_next(&mut self, _fd: RawFd, _write: bool, _token: u64) {}
    /// Event `i` of the last wait says that a registration it was to make
    /// failed.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    fn refused(&self, _i: usize) -> bool {
        false
    }
}

/// The most registrations left to one wait: each may come back as an event
/// that says it failed, so there is room for all of them (and for what the
/// poller changes for itself: the kqueue one has a timer).
#[cfg(any(target_os = "macos", giong_libkqueue))]
const WATCH_NEXT_MAX: usize = MAX_EVENTS - 8;

/// Token of the worker's wake-up bell (cross-thread wake-ups).
pub(crate) const WAKE: u64 = u64::MAX;
/// Token of the bell the blocking threads ring.
pub(crate) const DONE: u64 = u64::MAX - 1;

/// The fewest descriptor slots for which the slots of a wait's events are
/// prefetched (see `Readiness::prefetch_fds`).
const FDS_PREFETCH_MIN: usize = 256;
/// The most slots of one wait's events prefetched at once: about as many
/// cache misses as a core keeps in flight.
const FDS_PREFETCH_MAX: usize = 16;

/// Datagrams a socket receives while in the poller's set before it leaves
/// it, once no task waits on it (see [`Registration::armed`]): a socket that
/// stays busy pays for no wake-ups, and one that is not pays at most two
/// poller calls (`epoll_ctl` on Linux) per this many.
const QUIET_AFTER: u32 = 64;

/// `list.push(w)`, inlined: `Vec::push` stayed a call in
/// [`Readiness::wait`], which every stream receive that finds nothing runs,
/// and cost a TCP round trip 1% more instructions. The list nearly always
/// has room (it keeps its capacity when drained).
#[inline(always)]
fn push_inline<T>(list: &mut Vec<T>, w: T) {
    if list.len() == list.capacity() {
        list.reserve(1);
    }
    let len = list.len();
    // SAFETY: there is room for one more element (reserved above); it is
    // written before the length covers it.
    unsafe {
        list.as_mut_ptr().add(len).write(w);
        list.set_len(len + 1);
    }
}

/// In a descriptor's lists, the place of the waker that belongs to no
/// single operation: its multishot wait's (an accept, a datagram socket's
/// receive), or a stream's one reader. One waker at a time, the latest
/// poll's: several tasks that wait in `accept` or `recv_from` are behind
/// one waker (see `net::Waiting`).
const NO_OP: u32 = u32::MAX;

/// A waker in a descriptor's list, and the single operation that waits
/// with it ([`NO_OP`] for none).
///
/// The lists are emptied when the descriptor becomes ready. An operation
/// whose future is dropped before that (a receive under a timeout) would
/// leave its waker there until then: on a socket that stays silent, one for
/// every wait that was given up, each keeping its task's memory. So each
/// entry says whose it is, and the operation takes it out again when it is
/// done or dropped ([`Readiness::waits_no_more`]): it need not keep a
/// waker of its own to find it by.
///
/// The operation knows where its entry is ([`EOp::Ready::at`]) and does
/// not look for it: of thousands of receives that wait on one socket,
/// each comes and goes without a look at the others.
type Waiter = (u32, KeptWaker);

/// In an operation's place ([`EOp::Ready::at`]): the entry is in the list
/// of those waiting to write.
const AT_WRITE: u32 = 1 << 31;
/// In an operation's place: the operation has waited in a list of its
/// descriptor, so it may have an entry there.
const LISTED: u32 = 1 << 30;
/// In an operation's place: the index of its entry in the list.
const AT_INDEX: u32 = LISTED - 1;

/// The tasks waiting to read a descriptor: nearly always one, kept in
/// place, so that a waiting stream costs no allocation of its own (an idle
/// connection's list would otherwise sit among task memory for as long as
/// it waits, and keep that memory's pages from going back to the system).
/// The operation of `first` is [`Registration::first_reader`].
#[derive(Default)]
struct Readers {
    first: Option<KeptWaker>,
    /// The others; keeps its capacity when drained.
    rest: Vec<Waiter>,
}

impl Readers {
    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// Wakes every waiting task.
    #[inline(always)]
    fn wake(&mut self) {
        if let Some(first) = self.first.take() {
            first.wake();
            // Tested first: a drain of the empty list is still a call.
            if !self.rest.is_empty() {
                wake_all(&mut self.rest);
            }
        }
    }
}

/// Wakes and removes every waker of `list` (which keeps its capacity).
#[inline(never)]
fn wake_all(list: &mut Vec<Waiter>) {
    // Nearly always one entry: not worth what draining a vector sets up.
    list.reverse();
    while let Some((_, waker)) = list.pop() {
        waker.wake();
    }
}

/// Adds `fd`, a datagram socket that left the poller's set while busy, back
/// to it before a task waits on it. Adding reports readiness that is already
/// there, so nothing is missed while it was out. `false` (and `waker` woken,
/// to try again on the next turn rather than hang) if it cannot be added.
#[cold]
#[inline(never)]
fn rearm<P: Poller>(poller: &P, reg: &mut Registration, fd: RawFd, waker: &Waker) -> bool {
    #[cfg(test)]
    if refuse_rearm() {
        waker.wake_by_ref();
        return false;
    }
    if poller.rearm(fd, (u64::from(reg.gen) << 32) | u64::from(fd as u32)) < 0 {
        waker.wake_by_ref();
        return false;
    }
    reg.armed = true;
    reg.datagrams = 0;
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    if P::WATCHES_LATER {
        // Only reading came back (see `Poller::rearm`).
        reg.writing = Writing::Off;
    }
    true
}

/// Takes busy datagram socket `fd` out of the poller's set if no task waits
/// on it (see [`Registration::armed`]).
/// `true` once it is out (or cannot be taken out).
fn leave_set<P: Poller>(poller: &P, reg: &mut Registration, fd: RawFd) -> bool {
    if !reg.readers.is_empty() || !reg.writers.is_empty() {
        return false;
    }
    if poller.unregister(fd) {
        reg.armed = false;
        reg.dry = false;
    }
    true
}

/// Events collected per wait.
pub(crate) const MAX_EVENTS: usize = 1024;

/// Which readiness an operation waits for.
#[derive(Clone, Copy, PartialEq)]
enum Dir {
    Read,
    Write,
    /// To read, as the descriptor's one reader at a time
    /// (`Io::Readable::alone`): the latest poll's waker replaces the ones
    /// before, as in [`wait_alone`](Readiness::wait_alone).
    Alone,
}

/// What the driver knows about a descriptor number.
enum Slot {
    /// Registered with the poller.
    Pollable(Registration),
    /// A regular file, a directory or a device: its reads and writes go to
    /// the blocking threads.
    Blocking,
    /// A socket not registered yet that its owner made non-blocking where
    /// it made it (see `Driver::nonblocking_known`): its registration sets
    /// no mode. Gone when the descriptor is closed or released, like a
    /// registration.
    NonBlocking,
    /// A socket the poller refused to register when a wait was to do it
    /// (see [`Poller::WATCHES_LATER`]). The next operation on it registers
    /// it at once, and reports the error if that fails too.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    Refused,
}

/// Whether the poller watches a descriptor for writing.
#[cfg(any(target_os = "macos", giong_libkqueue))]
#[derive(Clone, Copy, PartialEq)]
enum Writing {
    /// All the time.
    Always,
    /// Not now: an operation that has to wait asks for it
    /// ([`Poller::WATCHES_LATER`]).
    Off,
    /// Until the next event that says "writable".
    Once,
}

/// One registered descriptor and the tasks waiting for it.
struct Registration {
    /// Matches the upper half of the token, so that events for a
    /// descriptor number that has since been closed and reused are ignored.
    gen: u32,
    readers: Readers,
    /// The operation `readers.first` waits for ([`NO_OP`] for none). Here,
    /// where the structure has room for it.
    first_reader: u32,
    writers: Vec<Waiter>,
    /// In the poller's set. A busy datagram socket leaves it (see
    /// [`QUIET_AFTER`]) and comes back when a task has to wait for it.
    armed: bool,
    /// Datagrams received since the descriptor was last added to the set.
    datagrams: u32,
    /// A TCP stream's last receive came back short (or found nothing), and
    /// no "readable" event has come since: the socket is empty, and the
    /// next receive would only find that out with a system call (#291).
    /// Edge-triggered, the poller reports any data that arrives after that
    /// receive, which clears it. Short does not mean empty after urgent
    /// data (a TCP receive stops at its mark) or once the peer's end of
    /// stream or an error has been reported (the receive that takes the
    /// last data does not report the end, and no event comes for it
    /// again), so such a stream is never taken for empty (`stops_short`).
    dry: bool,
    /// An event said a short receive may leave something behind (see
    /// [`Poller::stops_short`] and `dry`). Never cleared.
    stops_short: bool,
    /// How many sends began to wait for room, wrapping around (see
    /// [`Readiness::sent_late`]).
    sent_late: u8,
    /// Whether the poller watches it for writing.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    writing: Writing,
    /// What the last "readable" event said there is to take
    /// ([`Poller::readable`]), less what was taken since. What arrives after
    /// that event raises another, so once this is zero, whatever is there
    /// is still to be reported.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    left: u32,
    /// A named pipe, about which macOS does not tell everything: what waits
    /// for it is also tried again on the timer (see
    /// [`nobufs::is_named_pipe`]).
    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
    named_pipe: bool,
}

impl Registration {
    /// A receive on this TCP stream took `n` bytes (0 if it found nothing),
    /// and came back short if `short`: whether the socket is empty now (see
    /// `dry`). Before anything else of the driver runs: an event in between
    /// would be for data this would then hide.
    #[inline(always)]
    fn took(&mut self, n: usize, short: bool) {
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        {
            self.left = match n {
                0 => 0,
                n => self.left.saturating_sub(n as u32),
            };
            if self.left > 0 {
                // It stopped before the end of what is there.
                return;
            }
        }
        let _ = n;
        if short {
            self.dry = !self.stops_short;
        }
    }

    /// `waker` is the first to wait to read, for operation `op`: nobody
    /// does so far. The compiler does not see that there is none to drop,
    /// and asked for one on every wait.
    #[inline(always)]
    fn start_readers(&mut self, op: u32, waker: &Waker) {
        debug_assert!(self.readers.first.is_none());
        mem::forget(self.readers.first.replace(KeptWaker::new(waker)));
        self.first_reader = op;
    }

    /// `waker` waits to read, for operation `op`, which is in the list
    /// once, with the waker of its latest poll. `at`: the operation's
    /// place so far ([`EOp::Ready::at`]). The index of its entry from now
    /// on.
    #[inline(always)]
    fn add_reader(&mut self, op: u32, waker: &Waker, at: u32) -> u32 {
        let Some(first) = &self.readers.first else {
            self.start_readers(op, waker);
            return 0;
        };
        if self.first_reader == op {
            if !first.wakes_same(waker) {
                self.readers.first = Some(KeptWaker::new(waker));
            }
            return 0;
        }
        add_waiter(&mut self.readers.rest, op, waker, at)
    }

    /// `waker` waits to read for the descriptor's multishot wait, which is
    /// in the list once, with the waker of its latest poll, and always as
    /// the first: it has no operation that could say where else it is. An
    /// operation that was the first moves to the others, and `moved` is
    /// told its new place.
    #[inline(always)]
    fn add_multi_reader(&mut self, waker: &Waker, moved: impl FnOnce(u32, u32)) {
        let Some(first) = &mut self.readers.first else {
            self.start_readers(NO_OP, waker);
            return;
        };
        if self.first_reader == NO_OP {
            if !first.wakes_same(waker) {
                *first = KeptWaker::new(waker);
            }
            return;
        }
        self.multi_reader_first(waker, moved);
    }

    /// The multishot wait's `waker` takes the place of the operation that
    /// is the first of those waiting to read; see
    /// [`add_multi_reader`](Self::add_multi_reader). Rare (single
    /// receives and the socket's multishot wait at once), and kept out of
    /// every multishot wait's path.
    #[cold]
    #[inline(never)]
    fn multi_reader_first(&mut self, waker: &Waker, moved: impl FnOnce(u32, u32)) {
        let Some(first) = &mut self.readers.first else {
            return;
        };
        let waker = mem::replace(first, KeptWaker::new(waker));
        let op = mem::replace(&mut self.first_reader, NO_OP);
        moved(op, self.readers.rest.len() as u32 | LISTED);
        self.readers.rest.push((op, waker));
    }

    /// Makes `waker` the only one waiting to read.
    #[inline(always)]
    fn only_reader(&mut self, waker: &Waker) {
        match &mut self.readers.first {
            Some(first) if first.wakes_same(waker) => self.first_reader = NO_OP,
            Some(first) => {
                *first = KeptWaker::new(waker);
                self.first_reader = NO_OP;
            }
            None => self.start_readers(NO_OP, waker),
        }
        if !self.readers.rest.is_empty() {
            self.readers.rest.clear();
        }
    }

    /// Takes the multishot wait's reader off the list. Its waker, if it
    /// was there.
    fn remove_multi_reader(&mut self) -> Option<KeptWaker> {
        self.readers.first.as_ref()?;
        if self.first_reader != NO_OP {
            return None;
        }
        self.take_first_reader()
    }

    /// Takes the first reader off the list; the last of the others takes
    /// its place (the first is found without a place, so none is told).
    fn take_first_reader(&mut self) -> Option<KeptWaker> {
        let next = self.readers.rest.pop().map(|(op, waker)| {
            self.first_reader = op;
            waker
        });
        mem::replace(&mut self.readers.first, next)
    }

    /// The entry operation `op` has in the lists goes, if it is still
    /// there (`at`: the operation's place, see [`EOp::Ready::at`]): the
    /// operation is done, or its future was dropped. `moved` is told the
    /// new place of the operation whose entry fills the gap.
    #[inline(always)]
    fn forget_op(&mut self, op: u32, at: u32, moved: impl FnOnce(u32, u32)) {
        if at & AT_WRITE != 0 {
            // Nearly always the event the operation waited for has
            // emptied the list.
            if !self.writers.is_empty() {
                drop(remove_waiter(&mut self.writers, op, at, moved));
            }
        } else if !self.readers.is_empty() {
            if self.first_reader == op {
                drop(self.take_first_reader());
            } else if !self.readers.rest.is_empty() {
                drop(remove_waiter(&mut self.readers.rest, op, at, moved));
            }
        }
    }
}

/// Adds `waker` to `list` for operation `op`, which is there once, with
/// the waker of its latest poll, and returns the index of its entry.
/// `at`: the operation's place so far ([`EOp::Ready::at`]). If it has
/// waited before, its entry may be there already, at that index: the
/// entry at an operation's index is the operation's own or the operation
/// has none, since every entry's operation is told when the entry moves.
/// So no operation looks for itself among the others.
#[inline(always)]
fn add_waiter(list: &mut Vec<Waiter>, op: u32, waker: &Waker, at: u32) -> u32 {
    if at & LISTED != 0 {
        if let Some((o, old)) = list.get_mut((at & AT_INDEX) as usize) {
            if *o == op {
                if !old.wakes_same(waker) {
                    *old = KeptWaker::new(waker);
                }
                return at & AT_INDEX;
            }
        }
    }
    let index = list.len() as u32;
    debug_assert!(index < AT_INDEX);
    push_inline(list, (op, KeptWaker::new(waker)));
    index
}

/// Takes the entry of operation `op` out of `list` if it is there, at
/// the index of its place `at` (see [`add_waiter`]). The last entry fills
/// the gap, and `moved` is told its operation and new place. The waker,
/// if the entry was there.
#[inline(always)]
fn remove_waiter(
    list: &mut Vec<Waiter>,
    op: u32,
    at: u32,
    moved: impl FnOnce(u32, u32),
) -> Option<KeptWaker> {
    let index = (at & AT_INDEX) as usize;
    match list.get(index) {
        Some((o, _)) if *o == op => {}
        _ => return None,
    }
    let (_, waker) = list.swap_remove(index);
    if let Some((other, _)) = list.get(index) {
        moved(*other, at);
    }
    Some(waker)
}

/// The descriptor an operation that waits for readiness works on, and
/// waits for.
#[inline(always)]
fn socket_of(io: &Io) -> RawFd {
    match *io {
        Io::Connect { fd, .. }
        | Io::Recv { fd, .. }
        | Io::Send { fd, .. }
        | Io::Writable { fd }
        | Io::SendMsg { fd, .. }
        | Io::SendTo { fd, .. }
        | Io::RecvMsg { fd, .. }
        | Io::Readable { fd, .. }
        | Io::ReadReady { fd, .. }
        | Io::Read { fd, .. }
        | Io::Write { fd, .. } => fd,
        _ => unreachable!("file operations go to the blocking threads"),
    }
}

/// Tells an operation the new place of its entry in a list (see
/// [`EOp::Ready::at`]).
#[inline(always)]
fn moved_to(ops: &mut Slab<EOp>) -> impl FnOnce(u32, u32) + '_ {
    |op, to| {
        if let Some(EOp::Ready { at, .. }) = ops.get_mut(op as usize) {
            *at = to;
        }
    }
}

enum Lifecycle {
    Waiting(KeptWaker),
    Done(i32),
    /// The future was dropped; holds the resources until the thread is done.
    /// With `closes_result`, a result that is not negative is a descriptor
    /// nobody owns (an open), which the driver closes.
    Ignored {
        data: Option<Box<dyn Any>>,
        closes_result: bool,
    },
}

enum EOp {
    /// Waits for its descriptor; tried again when its future is polled.
    Ready {
        io: Io,
        /// The connect is under way; for the others that use it, a wait has
        /// begun.
        connecting: bool,
        /// The operation's place in the lists of its descriptor (see
        /// [`Waiter`]). [`LISTED`] once an attempt had to wait, unless it
        /// waits as the descriptor's one reader ([`Dir::Alone`]): it may
        /// have an entry there. Then [`AT_WRITE`] says in which list, and
        /// [`AT_INDEX`] where, unless the entry is the first of those
        /// waiting to read or the descriptor's event has taken it. The
        /// index is kept right while the entry is there (an entry that
        /// moves tells its operation), and never trusted further than
        /// that: the entry at the index is this operation's, or there is
        /// none.
        at: u32,
    },
    /// Runs on a blocking thread, on descriptor `fd` (-1 for none).
    Blocking {
        state: Lifecycle,
        cancel: Arc<Cancel>,
        fd: RawFd,
    },
    /// A multishot operation, armed once `io` is set. `batch`: datagrams
    /// the next receive asks for; `streak`: receives in a row that found a
    /// datagram (see [`Readiness::set_batch`]).
    Multi {
        io: Option<MultiIo>,
        batch: u8,
        streak: u8,
    },
}

/// Datagrams one `recvmmsg` takes at most.
const RECV_BATCH: usize = 16;

/// What a non-blocking attempt came to.
enum Attempt {
    Done(i32),
    Wait(RawFd, Dir),
}

use sys::neg_errno;

/// Runs `f` until it is not interrupted by a signal; `-errno` on failure.
/// Always inline: it is one system call and two tests, and a call to it
/// from a large function was left out of line (23 instructions each time).
#[inline(always)]
fn retry(mut f: impl FnMut() -> isize) -> i32 {
    loop {
        let r = f();
        if r >= 0 {
            return r.min(i32::MAX as isize) as i32;
        }
        let e = neg_errno();
        if e != -libc::EINTR {
            return e;
        }
    }
}

fn is_would_block(res: i32) -> bool {
    res == -libc::EAGAIN || res == -libc::EWOULDBLOCK
}

/// An operation for a blocking thread; its pointers are only used there
/// while the driver keeps what they point at alive.
struct SendIo(Io);

// SAFETY: the memory behind the pointers stays put and untouched by the
// worker until the job reports completion (see the module docs).
unsafe impl Send for SendIo {}

impl SendIo {
    fn run(self) -> i32 {
        // SAFETY: see `SendIo`; the pointers come from `Op` resources.
        unsafe { run_blocking(self.0) }
    }
}

/// Performs a file operation with a blocking system call.
///
/// # Safety
///
/// The pointers in `io` must be valid for the call.
unsafe fn run_blocking(io: Io) -> i32 {
    match io {
        Io::Read {
            fd,
            buf,
            len,
            offset,
        } => {
            if offset == u64::MAX {
                // The file's own position, as io_uring reads at offset -1.
                return retry(|| libc::read(fd, buf.cast(), len as usize));
            }
            let res = retry(|| sys::pread(fd, buf, len as usize, offset));
            if res == -libc::ESPIPE {
                // A pipe or a device: no offsets, as with io_uring.
                retry(|| libc::read(fd, buf.cast(), len as usize))
            } else {
                res
            }
        }
        Io::Write {
            fd,
            buf,
            len,
            offset,
        } => {
            if offset == u64::MAX {
                return retry(|| libc::write(fd, buf.cast(), len as usize));
            }
            let res = retry(|| sys::pwrite(fd, buf, len as usize, offset));
            if res == -libc::ESPIPE {
                retry(|| libc::write(fd, buf.cast(), len as usize))
            } else {
                res
            }
        }
        Io::OpenAt { path, flags, mode } => {
            retry(|| libc::openat(libc::AT_FDCWD, path, flags, mode) as isize)
        }
        Io::OpenBeneath { dir, path, how } => retry(|| sys::open_beneath(dir, path, &*how)),
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        Io::Blocking { job } => (*job).run(),
        // Only a ring is probed (sandbox::seal).
        #[cfg(target_os = "linux")]
        Io::Probe { .. } => -libc::ENOSYS,
        // A close is never retried: after EINTR the descriptor is gone.
        Io::Close { fd } => match libc::close(fd) {
            0 => 0,
            _ => neg_errno(),
        },
        Io::Statx {
            dir,
            path,
            flags,
            mask,
            out,
        } => retry(|| sys::stat_at(dir, path, flags, mask, out)),
        Io::Fsync { fd, datasync } => retry(|| sys::fsync(fd, datasync)),
        Io::Fallocate { fd, offset, len } => retry(|| sys::fallocate(fd, offset, len)),
        Io::UnlinkAt { dir, path, flags } => retry(|| libc::unlinkat(dir, path, flags) as isize),
        Io::MkDirAt { dir, path, mode } => {
            retry(|| libc::mkdirat(dir, path, mode as libc::mode_t) as isize)
        }
        Io::RenameAt {
            from_dir,
            from,
            to_dir,
            to,
        } => retry(|| libc::renameat(from_dir, from, to_dir, to) as isize),
        Io::Connect { .. }
        | Io::Recv { .. }
        | Io::Send { .. }
        | Io::Writable { .. }
        | Io::SendMsg { .. }
        | Io::SendTo { .. }
        | Io::RecvMsg { .. }
        | Io::Readable { .. }
        | Io::ReadReady { .. } => unreachable!("socket operations never block a thread"),
    }
}

/// A datagram of an earlier `recvmmsg` (pool buffer, length written), or
/// the error it met after its datagrams.
type Ahead = Result<(u16, u32), i32>;

/// The readiness driver over poller `P`.
pub(crate) struct Readiness<P: Poller> {
    poller: P,
    pool: Rc<BufPool>,
    /// The worker's wake-up, made by the poller and rung by threads that
    /// wake this worker.
    wake: super::WakeHandle,
    completions: Arc<Completions>,
    ops: Slab<EOp>,
    /// By multishot operation: datagrams received in the same `recvmmsg` as
    /// one already handed out, as pool buffers and the length of what was
    /// written into each, then the error (a negative `errno`) that the
    /// receive met after them, if any (see `sys::take_recv_error`). Apart
    /// from the operations, which every stream has, so that they stay small.
    ahead: HashMap<usize, VecDeque<Ahead>>,
    /// Registrations the next wait makes ([`Poller::WATCHES_LATER`]): the
    /// token, and whether it is for writing. One whose descriptor was closed
    /// meanwhile is passed over.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    unwatched: Vec<(u64, bool)>,
    /// Busy datagram sockets (descriptor, generation) to take out of the
    /// poller's set once no task waits on them (see [`QUIET_AFTER`]).
    quieting: Vec<(RawFd, u32)>,
    /// What is known about each descriptor, indexed by its number.
    fds: Vec<Option<Slot>>,
    /// How many of `fds` are [`Slot::Pollable`].
    pollable: usize,
    next_gen: u32,
    /// Events collected by `has_completions` and not dispatched yet.
    ready: usize,
    done: Vec<(usize, i32)>,
    /// Blocking jobs whose result has not been collected yet.
    blocking: usize,
    /// Descriptors that blocking jobs use: how many jobs, and whether the
    /// descriptor is to be closed when the last one reports.
    busy: HashMap<RawFd, (u32, bool)>,
    graveyard: Vec<Box<dyn Any>>,
    /// Sends and connects waiting out a shortage of network buffers.
    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
    retries: nobufs::Retries,
}

impl<P: Poller> Readiness<P> {
    /// See [`Poller::set_precise_timers`].
    #[cfg_attr(not(any(target_os = "macos", giong_libkqueue)), allow(dead_code))]
    pub(crate) fn set_precise_timers(&mut self, enable: bool) {
        self.poller.set_precise_timers(enable);
    }

    pub(crate) fn new(pool: Rc<BufPool>) -> io::Result<Self> {
        let poller = P::new()?;
        let wake = poller.waker()?;
        let completions = match P::WAKES_WITHOUT_DRAIN {
            true => Completions::ringing(wake.clone()),
            false => Completions::new()?,
        };
        let driver = Self {
            poller,
            pool,
            wake,
            completions,
            ops: Slab::new(),
            fds: Vec::new(),
            pollable: 0,
            next_gen: 1,
            ready: 0,
            done: Vec::new(),
            blocking: 0,
            busy: HashMap::new(),
            ahead: HashMap::new(),
            #[cfg(any(target_os = "macos", giong_libkqueue))]
            unwatched: Vec::new(),
            quieting: Vec::new(),
            graveyard: Vec::new(),
            #[cfg(any(target_os = "macos", giong_inject_enobufs))]
            retries: nobufs::Retries::default(),
        };
        if let Some(fd) = driver.completions.fd() {
            driver.poller.watch(fd, DONE)?;
        }
        Ok(driver)
    }

    pub(crate) fn waker(&self) -> super::WakeHandle {
        self.wake.clone()
    }

    pub(crate) fn pool(&self) -> &Rc<BufPool> {
        &self.pool
    }

    // ------------------------------------------------------------ descriptors

    /// Registers `fd` with the poller (once) and makes it non-blocking.
    /// Every socket operation asks, and nearly always finds it registered
    /// already: that test is inline, the registration out of line (the
    /// call cost a TCP round trip six calls of about 29 instructions).
    #[inline(always)]
    fn register(&mut self, fd: RawFd) -> Result<(), i32> {
        // A negative `fd` becomes a huge index, which no slot has.
        if let Some(Some(Slot::Pollable(_))) = self.fds.get(fd as usize) {
            return Ok(());
        }
        self.register_new(fd)
    }

    /// [`register`](Self::register) for the descriptor of `io`. The
    /// operation is looked at only when `fd` is not registered yet, so the
    /// path every operation takes stays as it was.
    #[inline(always)]
    fn register_for(&mut self, fd: RawFd, io: &Io) -> Result<(), i32> {
        if let Some(Some(Slot::Pollable(_))) = self.fds.get(fd as usize) {
            return Ok(());
        }
        self.register_new_for(fd, io)
    }

    /// [`register_for`](Self::register_for) for a descriptor not registered
    /// yet: a connect says whether its socket was made non-blocking.
    #[cold]
    #[inline(never)]
    fn register_new_for(&mut self, fd: RawFd, io: &Io) -> Result<(), i32> {
        if let Io::Connect {
            nonblocking: true, ..
        } = *io
        {
            return self.register_unconnected(fd);
        }
        self.register_new(fd)
    }

    /// [`register`](Self::register) for a descriptor not registered yet.
    #[cold]
    #[inline(never)]
    fn register_new(&mut self, fd: RawFd) -> Result<(), i32> {
        let Ok(i) = usize::try_from(fd) else {
            return Err(-libc::EBADF);
        };
        match self.fds.get(i) {
            Some(Some(Slot::Pollable(_))) => return Ok(()),
            // Made non-blocking where it was made.
            Some(Some(Slot::NonBlocking)) => {}
            #[cfg(any(target_os = "macos", giong_libkqueue))]
            Some(Some(Slot::Refused)) => return self.add::<false>(i, fd, false),
            _ => set_nonblocking(fd).map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))?,
        }
        self.add::<true>(i, fd, false)
    }

    /// [`register`](Self::register) for a pipe or a socket used as a file:
    /// in the poller's set, for both directions, when this returns.
    fn register_now(&mut self, i: usize, fd: RawFd) -> Result<(), i32> {
        if !P::WATCHES_LATER {
            return self.register(fd);
        }
        set_nonblocking(fd).map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))?;
        self.add::<false>(i, fd, false)
    }

    /// [`register`](Self::register) for a socket made non-blocking where it
    /// was made, which has not begun to connect (see `Io::Connect`): no
    /// mode to set, and nothing can have been received on it.
    #[inline]
    fn register_unconnected(&mut self, fd: RawFd) -> Result<(), i32> {
        let Ok(i) = usize::try_from(fd) else {
            return Err(-libc::EBADF);
        };
        if let Some(Some(Slot::Pollable(_))) = self.fds.get(i) {
            return Ok(());
        }
        // Whatever arrives later raises an event on this registration,
        // which clears `dry`: the first receive (a client's answer, mostly
        // not there yet) waits for that instead of a `recv` that finds
        // nothing.
        self.add::<true>(i, fd, true)
    }

    /// Adds `fd` (number `i`), not registered yet and non-blocking, to the
    /// poller's set: now, or with `LATER` by the next wait if the poller can
    /// ([`Poller::WATCHES_LATER`]).
    #[inline(always)]
    fn add<const LATER: bool>(&mut self, i: usize, fd: RawFd, dry: bool) -> Result<(), i32> {
        let gen = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);
        let token = (u64::from(gen) << 32) | u64::from(fd as u32);
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        let later = LATER && P::WATCHES_LATER;
        #[cfg(not(any(target_os = "macos", giong_libkqueue)))]
        let later = false;
        if !later {
            self.poller.register(fd, token)?;
        }
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        let writing = if later {
            self.unwatched.push((token, false));
            Writing::Off
        } else {
            Writing::Always
        };
        let slot = Slot::Pollable(Registration {
            gen,
            readers: Readers::default(),
            writers: Vec::new(),
            first_reader: NO_OP,
            armed: true,
            datagrams: 0,
            dry,
            stops_short: false,
            sent_late: 0,
            #[cfg(any(target_os = "macos", giong_libkqueue))]
            writing,
            #[cfg(any(target_os = "macos", giong_libkqueue))]
            left: 0,
            #[cfg(any(target_os = "macos", giong_inject_enobufs))]
            named_pipe: false,
        });
        match self.fds.get_mut(i) {
            // The mark holds nothing to drop: no call to drop it.
            Some(old @ Some(Slot::NonBlocking)) => {
                mem::forget(old.replace(slot));
                self.pollable += 1;
            }
            _ => self.set_slot(i, slot),
        }
        Ok(())
    }

    fn set_slot(&mut self, i: usize, slot: Slot) {
        if self.fds.len() <= i {
            // To a power of two. Left to double from the first length, the
            // table for the same sockets was up to twice as large or not by
            // which of the first two was registered first.
            let room = (i + 1).next_power_of_two();
            self.fds.reserve_exact(room - self.fds.len());
            self.fds.resize_with(i + 1, || None);
        }
        self.pollable += usize::from(matches!(slot, Slot::Pollable(_)));
        if let Some(Slot::Pollable(_)) = self.fds[i].replace(slot) {
            self.pollable -= 1;
        }
    }

    /// `true` if reads and writes on file descriptor `fd` can wait for
    /// readiness: a pipe, a FIFO or a socket. Those are made non-blocking
    /// and registered. Regular files, directories and devices (a terminal
    /// may be shared with the shell, whose mode must not change) go to the
    /// blocking threads, and so do pipes on standard input, output and
    /// error: a shell pipeline shares them with the processes on either
    /// side, and non-blocking mode is a property of the pipe, not of this
    /// process (`cat` on the other end would fail with `EAGAIN`). Decided
    /// once per descriptor.
    fn pollable_file(&mut self, fd: RawFd) -> bool {
        let Ok(i) = usize::try_from(fd) else {
            return false;
        };
        match self.fds.get(i) {
            Some(Some(Slot::Pollable(_))) => return true,
            Some(Some(Slot::Blocking)) => return false,
            _ => {}
        }
        let streams = match sys::fd_mode(fd).map(|m| m & sys::mode::S_IFMT) {
            Some(sys::mode::S_IFSOCK) => true,
            Some(sys::mode::S_IFIFO) => fd > 2,
            _ => false,
        };
        if streams && self.register_now(i, fd).is_ok() {
            #[cfg(any(target_os = "macos", giong_inject_enobufs))]
            if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(i) {
                reg.named_pipe = nobufs::is_named_pipe(fd);
            }
            return true;
        }
        self.set_slot(i, Slot::Blocking);
        false
    }

    /// Notes that socket `fd`, not registered yet, is non-blocking already
    /// (see `Driver::nonblocking_known`). A number this driver already
    /// knows otherwise is left as it is.
    pub(crate) fn nonblocking_known(&mut self, fd: RawFd) {
        let Ok(i) = usize::try_from(fd) else {
            return;
        };
        match self.fds.get_mut(i) {
            Some(slot @ None) => *slot = Some(Slot::NonBlocking),
            Some(Some(_)) => {}
            None => self.set_slot(i, Slot::NonBlocking),
        }
    }

    /// Sends `fd`'s reads and writes to the blocking threads from now on,
    /// leaving its flags alone (see `Driver::keep_blocking`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn keep_blocking(&mut self, fd: RawFd) {
        if let Ok(i) = usize::try_from(fd) {
            if !matches!(self.fds.get(i), Some(Some(Slot::Pollable(_)))) {
                self.set_slot(i, Slot::Blocking);
            }
        }
    }

    /// Forgets `fd`, which leaves this driver's care without being closed,
    /// and takes it out of the poller's set.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn release_fd(&mut self, fd: RawFd) {
        if let Ok(i) = usize::try_from(fd) {
            if matches!(self.fds.get(i), Some(Some(Slot::Pollable(_)))) {
                self.poller.unregister(fd);
            }
        }
        self.forget(fd);
    }

    /// Forgets what is known about `fd`, which is being closed.
    fn forget(&mut self, fd: RawFd) {
        if let Some(slot) = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)) {
            if let Some(Slot::Pollable(_)) = slot.take() {
                self.pollable -= 1;
            }
        }
    }

    /// Wakes `waker` when `fd` becomes ready in direction `dir`. Inlined:
    /// every stream receive that finds nothing comes here.
    ///
    /// For operation `op`, whose place so far is `at`; returns its place
    /// from now on ([`EOp::Ready::at`]).
    #[inline(always)]
    fn wait(&mut self, fd: RawFd, dir: Dir, waker: &Waker, op: u32, at: u32) -> u32 {
        let poller = &self.poller;
        let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) else {
            // Not registered (cannot happen after a successful attempt):
            // try again on the next turn rather than hang.
            waker.wake_by_ref();
            return at;
        };
        if !reg.armed && !rearm(poller, reg, fd, waker) {
            return at;
        }
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        if dir == Dir::Write && reg.writing == Writing::Off {
            // Room that comes before the next wait is reported by it.
            reg.writing = Writing::Once;
            let token = (u64::from(reg.gen) << 32) | u64::from(fd as u32);
            self.unwatched.push((token, true));
        }
        match dir {
            Dir::Read => reg.add_reader(op, waker, at) | LISTED,
            Dir::Write => add_waiter(&mut reg.writers, op, waker, at) | LISTED | AT_WRITE,
            Dir::Alone => {
                reg.only_reader(waker);
                at
            }
        }
    }

    /// [`wait`](Self::wait) to read for the descriptor's multishot wait
    /// (an accept, a datagram socket's receive).
    #[inline(always)]
    fn wait_multi(&mut self, fd: RawFd, waker: &Waker) {
        let poller = &self.poller;
        let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) else {
            // As in `wait`.
            waker.wake_by_ref();
            return;
        };
        if !reg.armed && !rearm(poller, reg, fd, waker) {
            return;
        }
        reg.add_multi_reader(waker, moved_to(&mut self.ops));
    }

    /// [`wait`](Self::wait) to read a stream's multishot receive: one
    /// reader at a time, so the latest poll's waker replaces the ones
    /// before, as under io_uring (a stream's `poll_recv` wakes only the
    /// waker of its latest call). A waker left behind would keep its task's
    /// state alive, and the list's memory, for as long as the stream waits:
    /// a parked giong-http connection waits for minutes with a waker of its
    /// own.
    #[inline(always)]
    fn wait_alone(&mut self, fd: RawFd, waker: &Waker) {
        let poller = &self.poller;
        let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) else {
            // As in `wait`.
            waker.wake_by_ref();
            return;
        };
        if !reg.armed && !rearm(poller, reg, fd, waker) {
            return;
        }
        reg.only_reader(waker);
    }

    /// Operation `op`, of `io`, whose place in the lists of its
    /// descriptor was `at`, is done or was dropped: its entry goes, if it
    /// had one and the event it waited for has not taken it.
    #[inline(always)]
    fn waits_no_more(&mut self, op: usize, io: &Io, at: u32) {
        if at & LISTED == 0 {
            return;
        }
        // It has waited, so an attempt has found this descriptor.
        let fd = socket_of(io);
        if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
            reg.forget_op(op as u32, at, moved_to(&mut self.ops));
        }
    }

    /// Closes a descriptor the caller gives up: now, or when the last
    /// blocking job using it reports.
    pub(crate) fn close_fd(&mut self, fd: RawFd) {
        self.forget(fd);
        if let Some((_, close)) = self.busy.get_mut(&fd) {
            *close = true;
            return;
        }
        // SAFETY: the caller owns `fd` and gives it up here. Closing also
        // removes it from the poller (no other descriptor shares it).
        unsafe { libc::close(fd) };
    }

    /// A blocking job on `fd` has reported; closes `fd` if it was given up
    /// and no other job uses it.
    fn release(&mut self, fd: RawFd) {
        let Some((jobs, close)) = self.busy.get_mut(&fd) else {
            return;
        };
        *jobs -= 1;
        if *jobs > 0 {
            return;
        }
        let close = *close;
        self.busy.remove(&fd);
        if close {
            // SAFETY: the owner gave `fd` up in `close_fd`, and the last job
            // that used it is done.
            unsafe { libc::close(fd) };
        }
    }

    // ---------------------------------------------------------------- attempts

    /// Tries a socket operation without blocking.
    fn attempt(&mut self, io: &Io, connecting: &mut bool) -> Attempt {
        let fd = socket_of(io);
        if let Err(e) = self.register_for(fd, io) {
            return Attempt::Done(e);
        }
        #[cfg(giong_inject_enobufs)]
        if let Some(res) = nobufs::inject::refused(io, *connecting) {
            // An `EAGAIN` takes the path of a real one, below.
            return match is_would_block(res) {
                true => Self::would_block(io, *connecting, fd, Dir::Write, res),
                false => Attempt::Done(res),
            };
        }
        // SAFETY: for every call below, the pointers come from `Op`
        // resources, valid while the operation exists; the descriptor is
        // non-blocking.
        let (res, dir) = unsafe {
            match *io {
                Io::Connect { fd, addr, len, .. } => {
                    if *connecting {
                        let res = connect_result(fd, addr, len);
                        #[cfg(giong_inject_enobufs)]
                        let res = nobufs::inject::connected(res, connecting);
                        return Attempt::Done(res).or_wait(fd, Dir::Write);
                    }
                    let res = match libc::connect(fd, addr, len) {
                        0 => 0,
                        _ => neg_errno(),
                    };
                    // Tried again after `ENOBUFS`, the call may find the
                    // first one under way after all.
                    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                    let res = nobufs::connect_again(res);
                    #[cfg(giong_inject_enobufs)]
                    let res = nobufs::inject::connected(res, connecting);
                    if res == -libc::EINPROGRESS || res == -libc::EINTR {
                        // In progress: done when the socket becomes writable.
                        *connecting = true;
                        return Attempt::Wait(fd, Dir::Write);
                    }
                    // EAGAIN (a Unix socket whose listener's backlog is full)
                    // means "try again": the connect is repeated when ready.
                    (res, Dir::Write)
                }
                Io::Writable { fd } => {
                    // The caller got EAGAIN, so the socket was full.
                    if P::WATCHES_LATER {
                        // The poller watches for "writable" from here on, and
                        // reports what is there by itself (`connecting` marks
                        // a wait that has begun).
                        if *connecting {
                            return Attempt::Done(0);
                        }
                        *connecting = true;
                        return Attempt::Wait(fd, Dir::Write);
                    }
                    // Since that EAGAIN the edge may have come and gone, with
                    // nobody listed for it: the wait starts later if the task
                    // had used up its share of the turn, or its budget had no
                    // slot left. And a wait that goes on is polled whatever
                    // the task was woken for, which is no edge. So the socket
                    // itself is asked, each time.
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    if libc::poll(&mut pfd, 1, 0) > 0 {
                        return Attempt::Done(0);
                    }
                    return Attempt::Wait(fd, Dir::Write);
                }
                Io::Recv {
                    fd,
                    buf,
                    len,
                    short_is_empty,
                } => {
                    // A socket with nothing to receive and no event since
                    // (`Registration::dry`) is not asked: the wait starts,
                    // or goes on, without a system call. So a stream that
                    // answers and then reads the next request, or asks and
                    // then reads the answer, makes one receive a message
                    // instead of two, the first of which found nothing.
                    let mut reg = match self.fds.get_mut(fd as usize) {
                        Some(Some(Slot::Pollable(reg))) if P::TELLS_STOPS_SHORT => Some(reg),
                        _ => None,
                    };
                    if len != 0 && reg.as_ref().is_some_and(|reg| reg.dry) {
                        return Attempt::Wait(fd, Dir::Read);
                    }
                    #[cfg(test)]
                    RECV_CALLS.with(|calls| calls.set(calls.get() + 1));
                    let res =
                        retry(|| libc::recv(fd, buf.cast(), len as usize, libc::MSG_DONTWAIT));
                    // Before anything else of the driver runs: an event in
                    // between would be for data this would then hide.
                    let short = (res > 0 && (res as u32) < len) || is_would_block(res);
                    if (short || P::COUNTS_BYTES) && short_is_empty {
                        if let Some(reg) = reg.as_mut() {
                            reg.took(res.max(0) as usize, short);
                        }
                    }
                    (res, Dir::Read)
                }
                // Zero-copy sends are io_uring's: epoll always copies.
                Io::Send {
                    fd,
                    buf,
                    len,
                    flags,
                    ..
                } => {
                    let res = retry(|| {
                        libc::send(fd, buf.cast(), len as usize, flags | sys::SEND_DONTWAIT)
                    });
                    // Here, not where a wait begins or ends: every receive
                    // that waits goes through there.
                    if is_would_block(res) && !*connecting {
                        *connecting = true;
                        self.count_sent_late(fd);
                    }
                    (res, Dir::Write)
                }
                Io::SendMsg { fd, msg, flags, .. } => {
                    let res = retry(|| libc::sendmsg(fd, msg, flags as i32 | sys::SEND_DONTWAIT));
                    if is_would_block(res) && !*connecting {
                        *connecting = true;
                        self.count_sent_late(fd);
                    }
                    (res, Dir::Write)
                }
                Io::SendTo {
                    fd,
                    buf,
                    len,
                    addr,
                    addr_len,
                } => (
                    retry(|| {
                        libc::sendto(
                            fd,
                            buf.cast(),
                            len as usize,
                            sys::MSG_NOSIGNAL | sys::SEND_DONTWAIT,
                            addr,
                            addr_len,
                        )
                    }),
                    Dir::Write,
                ),
                Io::RecvMsg { fd, msg, flags } => (
                    retry(|| libc::recvmsg(fd, msg, flags | libc::MSG_DONTWAIT)),
                    Dir::Read,
                ),
                Io::Readable { fd, alone } => {
                    let dir = if alone { Dir::Alone } else { Dir::Read };
                    // Waits for the next "readable" edge (`connecting`
                    // marks a wait that has begun). A descriptor that is
                    // readable already reports it at once, since
                    // registering it raises the edge.
                    //
                    // A descriptor with nothing to read and no event since
                    // (`Registration::dry`: a stream's receive found it
                    // empty, or this asked the kernel) has nothing to
                    // report: the wait starts without asking again, and a
                    // wait polled again before its event (its task was
                    // woken by something else, such as a deadline) goes on.
                    let mut reg = match self.fds.get_mut(fd as usize) {
                        Some(Some(Slot::Pollable(reg))) => Some(reg),
                        _ => None,
                    };
                    let dry = reg.as_ref().is_some_and(|reg| reg.dry);
                    if *connecting {
                        if dry {
                            return Attempt::Wait(fd, dir);
                        }
                        return Attempt::Done(0);
                    }
                    if !dry {
                        let mut pfd = libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        if libc::poll(&mut pfd, 1, 0) > 0 {
                            return Attempt::Done(0);
                        }
                        // No data, no end of stream and no error: whatever
                        // comes next raises an event, which clears this.
                        if let Some(reg) = reg.as_mut() {
                            reg.dry = !reg.stops_short;
                        }
                    }
                    *connecting = true;
                    return Attempt::Wait(fd, dir);
                }
                // A pipe or a socket: offsets do not apply.
                Io::ReadReady { fd, buf, len } | Io::Read { fd, buf, len, .. } => (
                    retry(|| libc::read(fd, buf.cast(), len as usize)),
                    Dir::Read,
                ),
                Io::Write { fd, buf, len, .. } => (
                    retry(|| libc::write(fd, buf.cast(), len as usize)),
                    Dir::Write,
                ),
                _ => unreachable!(),
            }
        };
        if is_would_block(res) {
            Self::would_block(io, *connecting, fd, dir, res)
        } else {
            Attempt::Done(res)
        }
    }

    /// What an attempt of `io` on `fd` that would block (`res`) comes to:
    /// a wait for readiness in direction `dir`, except for a send that asked
    /// not to wait (`MSG_DONTWAIT`), which ends with `res`, and for a UDP
    /// send on macOS, whose `EAGAIN` gets no "writable" event to wait for:
    /// it is tried again on a timer instead (see `nobufs`).
    #[cfg_attr(
        not(any(target_os = "macos", giong_inject_enobufs)),
        allow(unused_variables)
    )]
    fn would_block(io: &Io, connecting: bool, fd: RawFd, dir: Dir, res: i32) -> Attempt {
        if matches!(io, Io::Send { .. } | Io::SendMsg { .. }) && !io.waits_when_not_ready() {
            return Attempt::Done(res);
        }
        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
        if nobufs::retries(io, connecting, res) {
            return Attempt::Done(res);
        }
        Attempt::Wait(fd, dir)
    }

    // ------------------------------------------------------------- single-shot

    pub(crate) fn start(&mut self, io: &Io, waker: &Waker) -> Start {
        if let Io::Close { fd } = *io {
            if self.busy.contains_key(&fd) {
                // A cancelled job still uses it: close it when that reports.
                self.close_fd(fd);
                return Start::Done(0, 0);
            }
        }
        if self.goes_to_thread(io) {
            return Start::Submitted(self.start_blocking(io, waker));
        }
        if !spend_budget() {
            // The task has done enough at once: let the others run first.
            // Woken first: a waker that panics leaves no entry behind.
            waker.wake_by_ref();
            return Start::Submitted(self.ops.insert(EOp::Ready {
                io: *io,
                connecting: false,
                at: 0,
            }));
        }
        let mut connecting = false;
        match self.attempt(io, &mut connecting) {
            #[cfg(any(target_os = "macos", giong_inject_enobufs))]
            Attempt::Done(res) if nobufs::retries(io, connecting, res) => {
                let key = self.ops.insert(EOp::Ready {
                    io: *io,
                    connecting,
                    at: 0,
                });
                // The first step is always taken.
                self.retries.schedule(key, waker, nobufs::endless(res));
                Start::Submitted(key)
            }
            Attempt::Done(res) => Start::Done(res, 0),
            Attempt::Wait(fd, dir) => {
                // A new operation: in no list yet. It takes its place
                // under the key it is about to get, and is written once,
                // with the place (the wait inserts no operation).
                let key = self.ops.vacant_key();
                let at = self.wait(fd, dir, waker, key as u32, 0);
                self.ops.fill_vacant(|| EOp::Ready {
                    io: *io,
                    connecting,
                    at,
                });
                #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                self.retry_named_pipe(key, io, waker);
                Start::Submitted(key)
            }
        }
    }

    /// `true` for the operations that go to a blocking thread: every file
    /// operation, except reads and writes on pipes and sockets.
    fn goes_to_thread(&mut self, io: &Io) -> bool {
        match *io {
            Io::Read { fd, .. } | Io::Write { fd, .. } => !self.pollable_file(fd),
            Io::Close { fd } => {
                // The number may be reused as soon as the thread closes it.
                self.forget(fd);
                true
            }
            #[cfg(target_os = "linux")]
            Io::Probe { .. } => true,
            #[cfg(any(target_os = "macos", giong_libkqueue))]
            Io::Blocking { .. } => true,
            Io::OpenAt { .. }
            | Io::OpenBeneath { .. }
            | Io::Statx { .. }
            | Io::Fsync { .. }
            | Io::Fallocate { .. }
            | Io::UnlinkAt { .. }
            | Io::MkDirAt { .. }
            | Io::RenameAt { .. } => true,
            Io::Connect { .. }
            | Io::Recv { .. }
            | Io::Send { .. }
            | Io::Writable { .. }
            | Io::SendMsg { .. }
            | Io::SendTo { .. }
            | Io::RecvMsg { .. }
            | Io::Readable { .. }
            | Io::ReadReady { .. } => false,
        }
    }

    fn start_blocking(&mut self, io: &Io, waker: &Waker) -> usize {
        // First, before anything counts the operation: the clone may panic.
        let state = Lifecycle::Waiting(KeptWaker::new(waker));
        let cancel = Cancel::new();
        let fd = match *io {
            Io::Read { fd, .. }
            | Io::Write { fd, .. }
            | Io::Fsync { fd, .. }
            | Io::Fallocate { fd, .. }
            | Io::Statx { dir: fd, .. }
            | Io::OpenBeneath { dir: fd, .. } => fd,
            _ => -1,
        };
        if fd >= 0 {
            self.busy.entry(fd).or_insert((0, false)).0 += 1;
        }
        let key = self.ops.insert(EOp::Blocking {
            state,
            cancel: cancel.clone(),
            fd,
        });
        self.blocking += 1;
        let completions = self.completions.clone();
        let job = SendIo(*io);
        blocking::spawn(Box::new(move || {
            let res = if cancel.is_cancelled() {
                -libc::ECANCELED
            } else {
                job.run()
            };
            completions.push(key, res);
        }));
        key
    }

    pub(crate) fn poll_op(&mut self, key: usize, waker: &Waker) -> Poll<(i32, u32)> {
        let (io, mut connecting) = match self.ops.get_mut(key) {
            Some(EOp::Ready { io, connecting, .. }) => (*io, *connecting),
            Some(EOp::Blocking {
                state: Lifecycle::Done(res),
                ..
            }) => {
                let res = *res;
                self.ops.remove(key);
                return Poll::Ready((res, 0));
            }
            Some(EOp::Blocking {
                state: Lifecycle::Waiting(w),
                ..
            }) => {
                if !w.wakes_same(waker) {
                    *w = KeptWaker::new(waker);
                }
                return Poll::Pending;
            }
            _ => panic!("giong: operation polled in an invalid state"),
        };
        // One comparison while no operation waits for network buffers.
        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
        if !self.retries.is_empty() && self.retries.waiting(key, waker) {
            return Poll::Pending;
        }
        if !spend_budget() {
            waker.wake_by_ref();
            return Poll::Pending;
        }
        match self.attempt(&io, &mut connecting) {
            Attempt::Done(res) => {
                #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                if self.retry_later(key, &io, connecting, res, waker) {
                    return Poll::Pending;
                }
                if let Some(EOp::Ready { at, .. }) = self.ops.remove(key) {
                    self.waits_no_more(key, &io, at);
                }
                Poll::Ready((res, 0))
            }
            Attempt::Wait(fd, dir) => {
                // In no list if it has not waited before.
                let mut was = 0;
                if let Some(EOp::Ready {
                    connecting: c, at, ..
                }) = self.ops.get_mut(key)
                {
                    *c = connecting;
                    was = *at;
                }
                #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                if !self.retry_named_pipe(key, &io, waker) {
                    self.retries.forget(key);
                }
                let at = self.wait(fd, dir, waker, key as u32, was);
                // Nearly always where it was (the first, or in its place).
                if at != was {
                    moved_to(&mut self.ops)(key as u32, at);
                }
                Poll::Pending
            }
        }
    }

    /// `true` if operation `key`, whose attempt came to `res`, waits for
    /// network buffers and is tried again later (see [`nobufs`]); otherwise
    /// it no longer waits for them.
    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
    #[cold]
    fn retry_later(
        &mut self,
        key: usize,
        io: &Io,
        connecting: bool,
        res: i32,
        waker: &Waker,
    ) -> bool {
        if nobufs::retries(io, connecting, res)
            && self.retries.schedule(key, waker, nobufs::endless(res))
        {
            return true;
        }
        self.retries.forget(key);
        false
    }

    /// Operation `key` is about to wait for readiness: on a named pipe
    /// (`true`) it is tried again on the timer as well, whichever comes
    /// first (see [`nobufs::is_named_pipe`]).
    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
    #[inline(always)]
    fn retry_named_pipe(&mut self, key: usize, io: &Io, waker: &Waker) -> bool {
        let (Io::Read { fd, .. } | Io::Write { fd, .. }) = *io else {
            return false;
        };
        match self.fds.get(fd as usize) {
            Some(Some(Slot::Pollable(reg))) if reg.named_pipe => {
                self.retries.schedule_beside_events(key, waker);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn cancel_op(
        &mut self,
        key: usize,
        data: Option<Box<dyn Any>>,
        closes_result: bool,
        finish: bool,
    ) {
        match self.ops.get_mut(key) {
            Some(EOp::Blocking {
                state: state @ Lifecycle::Waiting(_),
                cancel,
                ..
            }) => {
                // The thread may be using the resources: keep them until it
                // reports. A job that has not started yet skips its call,
                // unless it must run to the end (a close).
                if !finish {
                    cancel.cancel();
                }
                *state = Lifecycle::Ignored {
                    data,
                    closes_result,
                };
            }
            Some(&mut EOp::Blocking {
                state: Lifecycle::Done(res),
                ..
            }) => {
                // Nothing is using the resources any more.
                self.ops.remove(key);
                if let Some(data) = data {
                    self.graveyard.push(data);
                }
                // An open that finished before its future was dropped.
                if closes_result && res >= 0 {
                    self.close_fd(res);
                }
            }
            Some(EOp::Ready { .. }) => {
                // Nothing is using the resources any more.
                if let Some(EOp::Ready { io, at, .. }) = self.ops.remove(key) {
                    self.waits_no_more(key, &io, at);
                }
                #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                self.retries.forget(key);
                if let Some(data) = data {
                    self.graveyard.push(data);
                }
            }
            _ => {
                // Unknown state: never free memory that may still be used.
                mem::forget(data);
            }
        }
    }

    // --------------------------------------------------------------- multishot

    pub(crate) fn new_multi(&mut self, _kind: MultiKind) -> usize {
        self.ops.insert(EOp::Multi {
            io: None,
            batch: 1,
            streak: 0,
        })
    }

    pub(crate) fn arm_multi(&mut self, key: usize, new: MultiIo) {
        match self.ops.get_mut(key) {
            Some(EOp::Multi { io: io @ None, .. }) => *io = Some(new),
            _ => panic!("giong: arming an invalid multishot operation"),
        }
    }

    /// Stream receive `key` can come back short with more data queued
    /// (kernel TLS stops at the end of each record): it is never taken for
    /// empty after a short receive (see [`recv_tcp`](Self::recv_tcp)).
    /// Only kernel TLS calls it, so only Linux has it.
    #[cfg(target_os = "linux")]
    pub(crate) fn recv_stops_short(&mut self, key: usize) {
        if let Some(EOp::Multi {
            io: Some(MultiIo::Recv { tcp, .. }),
            ..
        }) = self.ops.get_mut(key)
        {
            *tcp = false;
        }
    }

    /// A receive the caller made itself on stream `fd` (`recv(2)` with
    /// `MSG_DONTWAIT`, see `StreamSocket::recv_now`) came back short or
    /// found nothing: the socket is empty until the poller reports data, as
    /// after a short receive of the driver's own (see
    /// [`Registration::dry`]). Must be called before anything else of the
    /// driver runs after that receive: an event in between would be for
    /// data this would then hide.
    #[cfg(target_os = "linux")]
    pub(crate) fn recv_came_short(&mut self, fd: RawFd) {
        if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
            reg.took(0, true);
        }
    }

    /// A send on stream `fd` begins to wait for room, or the caller itself
    /// sent something after it waited for room with `Io::Writable`.
    #[cold]
    pub(crate) fn count_sent_late(&mut self, fd: RawFd) {
        if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
            reg.sent_late = reg.sent_late.wrapping_add(1);
        }
    }

    /// A count that moves whenever a write on stream `fd` that found no room
    /// sends some of its bytes later: the send for the rest of them is a new
    /// one, and begins to wait, which is what is counted. A send is
    /// tried again each time its future is polled, whether or not the poller
    /// has reported room, so this tells that the peer took some long before
    /// the poller does: that waits for a good part of the socket's buffer to
    /// be free. (Not so for a file on Linux, whose wait is for that part as
    /// well; but there the kernel counts what a TCP peer took.) `None` if the
    /// driver does not know the descriptor.
    pub(crate) fn sent_late(&self, fd: RawFd) -> Option<u8> {
        match self.fds.get(fd as usize) {
            Some(Some(Slot::Pollable(reg))) => Some(reg.sent_late),
            _ => None,
        }
    }

    pub(crate) fn poll_multi(&mut self, key: usize, waker: &Waker) -> MultiPoll {
        let io = match self.ops.get(key) {
            Some(EOp::Multi { io: Some(io), .. }) => *io,
            Some(EOp::Multi { io: None, .. }) => return MultiPoll::NeedArm,
            _ => panic!("giong: polling an invalid multishot operation"),
        };
        let (fd, hdr) = match io {
            MultiIo::Accept { fd } | MultiIo::Recv { fd, .. } => (fd, None),
            MultiIo::RecvMsg { fd, hdr } => (fd, Some(hdr)),
        };
        if let Some(hdr) = hdr {
            return self.poll_datagram(key, fd, hdr, waker);
        }
        if !spend_budget() {
            waker.wake_by_ref();
            return MultiPoll::Pending;
        }
        if let Err(e) = self.register(fd) {
            self.disarm(key);
            return MultiPoll::Item(e);
        }
        match io {
            MultiIo::Accept { fd } if P::SKIPS_EMPTY_ACCEPT => self.accept_edge(key, fd, waker),
            MultiIo::Accept { fd } => {
                let outcome = self.accept(fd);
                self.received(key, fd, outcome, waker, false)
            }
            MultiIo::Recv { tcp: true, .. } if P::TELLS_STOPS_SHORT => {
                self.recv_tcp(key, fd, waker)
            }
            _ => {
                let outcome = self.recv_into_pool(fd);
                self.received(key, fd, outcome, waker, true)
            }
        }
    }

    /// A listener's accept: none when its last one found no connection and
    /// the poller has reported none since (`Registration::dry`, as for a
    /// stream's receive). A registration is edge-triggered, so every
    /// connection that arrives after an `accept` that found nothing raises
    /// an event, which clears the mark. An `accept` is polled again without
    /// a connection having come more often than it looks: by each turn of a
    /// loop that selects between it and something else, by a timeout around
    /// it when the time is up, and by every other task waiting on the same
    /// listener.
    #[inline(always)]
    fn accept_edge(&mut self, key: usize, fd: RawFd, waker: &Waker) -> MultiPoll {
        let poller = &self.poller;
        // One look at the registration for the mark, the call and the wait.
        let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) else {
            // Not registered (cannot happen after `register`).
            waker.wake_by_ref();
            return MultiPoll::Pending;
        };
        if !reg.dry {
            #[cfg(test)]
            ACCEPT_CALLS.with(|calls| calls.set(calls.get() + 1));
            let res = retry(|| sys::accept(fd));
            if !is_would_block(res) {
                #[cfg(any(target_os = "macos", giong_libkqueue))]
                if P::COUNTS_CONNECTIONS && res >= 0 {
                    // The last of those the listener's event counted: one
                    // that came later raised an event of its own, which is
                    // still to be reported.
                    reg.dry = reg.left == 1;
                    reg.left = reg.left.saturating_sub(1);
                }
                let outcome = Some(if res >= 0 { Ok((res, 0)) } else { Err(res) });
                return self.received(key, fd, outcome, waker, false);
            }
            // Before anything else of the driver runs: an event in between
            // would be for a connection this would then hide.
            reg.dry = true;
            #[cfg(any(target_os = "macos", giong_libkqueue))]
            {
                reg.left = 0;
            }
        }
        if !reg.armed && !rearm(poller, reg, fd, waker) {
            return MultiPoll::Pending;
        }
        reg.add_multi_reader(waker, moved_to(&mut self.ops));
        MultiPoll::Pending
    }

    /// A TCP stream's receive: none when its last one showed the socket
    /// empty and no data has been reported since (see
    /// [`Registration::dry`]), which saves the `recv` that would find
    /// nothing after every message. See [`Poller::TELLS_STOPS_SHORT`].
    #[inline(always)]
    fn recv_tcp(&mut self, key: usize, fd: RawFd, waker: &Waker) -> MultiPoll {
        if let Some(Some(Slot::Pollable(reg))) = self.fds.get(fd as usize) {
            if reg.dry {
                self.wait_alone(fd, waker);
                return MultiPoll::Pending;
            }
        }
        let (outcome, short) = match self.pool.next_free() {
            None => return self.received(key, fd, None, waker, true),
            Some((bid, ptr, len)) => {
                // SAFETY: `ptr` is a free pool buffer of `len` bytes.
                let res = retry(|| unsafe { libc::recv(fd, ptr.cast(), len, libc::MSG_DONTWAIT) });
                match res {
                    n if n > 0 => {
                        self.pool.take_next();
                        (Some(Ok((n, pooled_flags(bid)))), (n as usize) < len)
                    }
                    0 => (Some(Ok((0, 0))), false),
                    e => (Some(Err(e)), is_would_block(e)),
                }
            }
        };
        if short || P::COUNTS_BYTES {
            if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
                let n = match outcome {
                    Some(Ok((n, _))) => n as usize,
                    _ => 0,
                };
                reg.took(n, short);
            }
        }
        self.received(key, fd, outcome, waker, true)
    }

    /// [`poll_multi`](Self::poll_multi) for a datagram socket's receive:
    /// first what an earlier `recvmmsg` brought. Out of line, so that the
    /// path every stream takes stays as small as it was.
    #[inline(never)]
    fn poll_datagram(
        &mut self,
        key: usize,
        fd: RawFd,
        hdr: *const libc::msghdr,
        waker: &Waker,
    ) -> MultiPoll {
        match self.ahead.get_mut(&key).and_then(VecDeque::pop_front) {
            // Received earlier, in the same system call as another.
            Some(Ok((bid, len))) => {
                let pool = self.pool.clone();
                return MultiPoll::Data(RecvBuf::pooled(pool, bid, 0, len));
            }
            // What that system call met after them.
            Some(Err(res)) => {
                self.disarm(key);
                return MultiPoll::Item(res);
            }
            None => {}
        }
        if !spend_budget() {
            waker.wake_by_ref();
            return MultiPoll::Pending;
        }
        if let Err(e) = self.register(fd) {
            self.disarm(key);
            return MultiPoll::Item(e);
        }
        // Each task that serves a datagram asks for the next: the first that
        // finds none has asked for all of them (`Registration::dry`, as for a
        // listener).
        if P::SKIPS_EMPTY_DATAGRAM {
            if let Some(Some(Slot::Pollable(reg))) = self.fds.get(fd as usize) {
                if reg.dry {
                    self.wait_multi(fd, waker);
                    return MultiPoll::Pending;
                }
            }
        }
        #[cfg(test)]
        DATAGRAM_CALLS.with(|calls| calls.set(calls.get() + 1));
        let outcome = self.recvmsg_into_pool(key, fd, hdr);
        if P::SKIPS_EMPTY_DATAGRAM && matches!(outcome, Some(Err(e)) if is_would_block(e)) {
            if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
                // Out of the poller's set, nothing would say more came.
                reg.dry = reg.armed;
            }
        }
        // Not as the descriptor's one reader: single receives may wait on
        // a datagram socket beside this one.
        self.received(key, fd, outcome, waker, false)
    }

    /// What a receive on multishot operation `key` (on `fd`) came to.
    /// `alone`: a stream's receive, which one task reads at a time (see
    /// [`wait_alone`](Self::wait_alone)).
    #[inline(always)]
    fn received(
        &mut self,
        key: usize,
        fd: RawFd,
        outcome: Option<Result<(i32, u32), i32>>,
        waker: &Waker,
        alone: bool,
    ) -> MultiPoll {
        match outcome {
            Some(Ok((res, flags))) => match super::buffer_id(flags) {
                Some(bid) if res > 0 => {
                    let pool = self.pool.clone();
                    MultiPoll::Data(RecvBuf::pooled(pool, bid, 0, res as u32))
                }
                _ => MultiPoll::Item(res),
            },
            Some(Err(res)) if is_would_block(res) => {
                if alone {
                    self.wait_alone(fd, waker);
                } else {
                    self.wait_multi(fd, waker);
                }
                MultiPoll::Pending
            }
            Some(Err(res)) => {
                // Like a multishot that ended with an error: the next poll
                // arms it again.
                self.disarm(key);
                MultiPoll::Item(res)
            }
            None => {
                // No pool buffer: the caller waits for one, then arms again.
                self.disarm(key);
                MultiPoll::NeedArm
            }
        }
    }

    fn disarm(&mut self, key: usize) {
        if let Some(EOp::Multi { io, .. }) = self.ops.get_mut(key) {
            *io = None;
        }
    }

    fn accept(&mut self, fd: RawFd) -> Option<Result<(i32, u32), i32>> {
        let res = retry(|| sys::accept(fd));
        Some(if res >= 0 { Ok((res, 0)) } else { Err(res) })
    }

    fn recv_into_pool(&mut self, fd: RawFd) -> Option<Result<(i32, u32), i32>> {
        let (bid, ptr, len) = self.pool.next_free()?;
        // SAFETY: `ptr` is a free pool buffer of `len` bytes.
        let res = retry(|| unsafe { libc::recv(fd, ptr.cast(), len, libc::MSG_DONTWAIT) });
        Some(match res {
            n if n > 0 => {
                self.pool.take_next();
                Ok((n, pooled_flags(bid)))
            }
            // End of stream: no buffer. Every later poll reports it again.
            0 => Ok((0, 0)),
            e => Err(e),
        })
    }

    /// One datagram into a pool buffer, laid out like io_uring's multishot
    /// `recvmsg`: header, address field, payload (see [`MultiIo::RecvMsg`]).
    fn recvmsg_into_pool(
        &mut self,
        key: usize,
        fd: RawFd,
        hdr: *const libc::msghdr,
    ) -> Option<Result<(i32, u32), i32>> {
        const OUT_HEADER: usize = 16;
        // SAFETY: `hdr` points at a `'static` template (see `MultiIo`).
        #[allow(clippy::unnecessary_cast)]
        let no_control = unsafe { (*hdr).msg_controllen as usize == 0 };
        // Several datagrams in one system call, like io_uring's multishot
        // receive, while at least half the pool stays free for others. The
        // number asked for doubles while each receive comes back full and
        // drops to one when the socket runs dry, so that a socket that gets
        // one datagram at a time does not set up a batch for each.
        let batch = match self.ops.get(key) {
            Some(EOp::Multi { batch, .. }) => usize::from(*batch),
            _ => 1,
        };
        let room = self
            .pool
            .free()
            .saturating_sub(usize::from(self.pool.count()) / 2)
            .min(batch);
        if no_control && room > 1 {
            // SAFETY: as above.
            let name_space = unsafe { (*hdr).msg_namelen as usize };
            let out = self.recvmmsg_into_pool(key, fd, name_space, room);
            let got = match out {
                Some(Ok(_)) => {
                    1 + self
                        .ahead
                        .get(&key)
                        .map_or(0, |a| a.iter().filter(|d| d.is_ok()).count())
                }
                _ => 0,
            };
            self.set_batch(key, room, got);
            return out;
        }
        let (bid, ptr, len) = self.pool.next_free()?;
        // SAFETY: `hdr` points at a `'static` template (see `MultiIo`).
        // `msg_controllen` is a `usize` on glibc and a `u32` on musl.
        #[allow(clippy::unnecessary_cast)]
        let (name_space, control_space) =
            unsafe { ((*hdr).msg_namelen as usize, (*hdr).msg_controllen as usize) };
        let payload_at = OUT_HEADER + name_space + control_space;
        if len < payload_at {
            return Some(Err(-libc::ENOBUFS));
        }
        // SAFETY: every pointer in this block stays inside the free pool
        // buffer of `len` bytes; all-zero is a valid `msghdr`.
        unsafe {
            let mut iov = libc::iovec {
                iov_base: ptr.add(payload_at).cast(),
                iov_len: len - payload_at,
            };
            let mut msg: libc::msghdr = mem::zeroed();
            msg.msg_name = ptr.add(OUT_HEADER).cast();
            msg.msg_namelen = name_space as libc::socklen_t;
            if control_space > 0 {
                msg.msg_control = ptr.add(OUT_HEADER + name_space).cast();
                msg.msg_controllen = control_space as _;
            }
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            // RECV_REAL_LEN (MSG_TRUNC on Linux): the result is the
            // datagram's real length, so a cut off datagram is reported as
            // such. Elsewhere only `recvmsg` says that one was cut off.
            let res = if control_space == 0 && sys::RECVFROM_REPORTS_TRUNCATION {
                // No control data wanted: `recvfrom`, which spares the kernel
                // copying a message header and an iovec array in and out.
                let res = retry(|| {
                    libc::recvfrom(
                        fd,
                        iov.iov_base,
                        iov.iov_len,
                        libc::MSG_DONTWAIT | sys::RECV_REAL_LEN,
                        msg.msg_name.cast(),
                        &mut msg.msg_namelen,
                    ) as isize
                });
                if res as usize > iov.iov_len {
                    msg.msg_flags = libc::MSG_TRUNC;
                }
                res
            } else {
                retry(|| {
                    libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT | sys::RECV_REAL_LEN) as isize
                })
            };
            if no_control {
                self.set_batch(key, 1, usize::from(res >= 0));
            }
            if res >= 0 {
                self.note_datagrams(fd, 1);
            }
            if res < 0 {
                return Some(Err(res));
            }
            let header = [
                msg.msg_namelen as u32,
                msg.msg_controllen as u32,
                res as u32,
                msg.msg_flags as u32,
            ];
            for (i, field) in header.iter().enumerate() {
                ptr.add(i * 4).cast::<u32>().write_unaligned(*field);
            }
            self.pool.take_next();
            let total = payload_at + (res as usize).min(len - payload_at);
            Some(Ok((total as i32, pooled_flags(bid))))
        }
    }

    /// Up to `count` datagrams into pool buffers with one `recvmmsg`, each
    /// laid out as [`recvmsg_into_pool`](Self::recvmsg_into_pool) lays out
    /// one. The first is the result; the others wait in the operation's
    /// `ahead` queue for the next polls.
    fn recvmmsg_into_pool(
        &mut self,
        key: usize,
        fd: RawFd,
        name_space: usize,
        count: usize,
    ) -> Option<Result<(i32, u32), i32>> {
        const OUT_HEADER: usize = 16;
        let payload_at = OUT_HEADER + name_space;
        let mut bufs = [(0u16, ptr::null_mut::<u8>(), 0usize); RECV_BATCH];
        for i in 0..count {
            // `count` is at most the free buffers, so this cannot run out;
            // if it did, give back what was taken.
            let Some(b) = self.pool.next_free() else {
                for &(bid, ..) in &bufs[..i] {
                    self.pool.release(bid);
                }
                return None;
            };
            bufs[i] = b;
            self.pool.take_next();
        }
        let bufs = &bufs[..count];
        if bufs[0].2 < payload_at {
            for &(bid, ..) in bufs {
                self.pool.release(bid);
            }
            return Some(Err(-libc::ENOBUFS));
        }
        // SAFETY: all-zero is valid for these plain C structs.
        let mut iov: [libc::iovec; RECV_BATCH] = unsafe { mem::zeroed() };
        // SAFETY: as above.
        let mut msgs: [sys::MMsgHdr; RECV_BATCH] = unsafe { mem::zeroed() };
        for (i, &(_, p, len)) in bufs.iter().enumerate() {
            // SAFETY: every pointer stays inside its pool buffer of `len`
            // bytes, which this driver holds until it is handed out or
            // released.
            unsafe {
                iov[i].iov_base = p.add(payload_at).cast();
                iov[i].iov_len = len - payload_at;
                msgs[i].msg_hdr.msg_name = p.add(OUT_HEADER).cast();
            }
            msgs[i].msg_hdr.msg_namelen = name_space as libc::socklen_t;
            msgs[i].msg_hdr.msg_iov = &mut iov[i];
            msgs[i].msg_hdr.msg_iovlen = 1;
        }
        // SAFETY: `count` headers pointing at the buffers above.
        // RECV_REAL_LEN: each length is the datagram's real one (Linux).
        let n = retry(|| unsafe {
            sys::recvmmsg(
                fd,
                msgs.as_mut_ptr(),
                count,
                libc::MSG_DONTWAIT | sys::RECV_REAL_LEN,
            )
        });
        let got = n.max(0) as usize;
        self.note_datagrams(fd, got);
        for &(bid, ..) in &bufs[got..] {
            self.pool.release(bid);
        }
        if n <= 0 {
            return Some(Err(if n == 0 { -libc::EAGAIN } else { n }));
        }
        let mut first = None;
        for (i, &(bid, p, len)) in bufs[..got].iter().enumerate() {
            let m = &msgs[i];
            let res = m.msg_len as usize;
            let mut flags = m.msg_hdr.msg_flags as u32;
            if res > len - payload_at {
                flags |= libc::MSG_TRUNC as u32;
            }
            let header = [m.msg_hdr.msg_namelen as u32, 0, res as u32, flags];
            for (j, field) in header.iter().enumerate() {
                // SAFETY: inside the pool buffer, which holds at least
                // `payload_at` bytes.
                unsafe { p.add(j * 4).cast::<u32>().write_unaligned(*field) };
            }
            let total = (payload_at + res.min(len - payload_at)) as u32;
            if i == 0 {
                first = Some((total as i32, pooled_flags(bid)));
            } else if matches!(self.ops.get(key), Some(EOp::Multi { .. })) {
                self.ahead
                    .entry(key)
                    .or_default()
                    .push_back(Ok((bid, total)));
            } else {
                self.pool.release(bid);
            }
        }
        let mut queued = got > 1;
        if let Some(errno) = sys::take_recv_error() {
            if matches!(self.ops.get(key), Some(EOp::Multi { .. })) {
                self.ahead.entry(key).or_default().push_back(Err(-errno));
                queued = true;
            }
        }
        if queued {
            self.wake_readers(fd);
        }
        first.map(Ok)
    }

    /// Wakes the tasks waiting for datagram socket `fd` to become readable,
    /// after a receive put datagrams in the `ahead` queue. They are out of
    /// the socket, which may have nothing left: no readiness event would
    /// tell the waiting tasks (an edge-triggered event that arrives once the
    /// socket is empty again does not say "readable"). Each woken task takes
    /// one or waits again. All of them, since a task may have stopped
    /// waiting without taking its waker off the list.
    #[cold]
    #[inline(never)]
    fn wake_readers(&mut self, fd: RawFd) {
        if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
            reg.readers.wake();
        }
    }

    /// After a receive that asked for `asked` datagrams and got `got`: the
    /// next asks for twice as many if this one came back full, else for
    /// what came (at least one). From one, it grows only after two
    /// receives in a row found a datagram, so that a socket that gets one
    /// datagram at a time (and finds nothing on every other try) never sets
    /// up a batch.
    fn set_batch(&mut self, key: usize, asked: usize, got: usize) {
        if let Some(EOp::Multi { batch, streak, .. }) = self.ops.get_mut(key) {
            if got == 0 {
                *batch = 1;
                *streak = 0;
                return;
            }
            *streak = streak.saturating_add(1);
            let next = if got < asked {
                got
            } else if asked > 1 || *streak >= 2 {
                asked * 2
            } else {
                1
            };
            *batch = next.min(RECV_BATCH) as u8;
        }
    }

    /// Counts datagrams received on `fd` towards [`QUIET_AFTER`]. A busy
    /// datagram socket leaves the poller's set until a task has to wait for it
    /// again: in the set, every datagram that arrives and every one sent and
    /// freed wakes the set's wait queue, which costs about as much as the
    /// receive.
    fn note_datagrams(&mut self, fd: RawFd, n: usize) {
        if let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd as usize) {
            let before = reg.datagrams;
            reg.datagrams = before.saturating_add(n as u32);
            if reg.armed && before < QUIET_AFTER && reg.datagrams >= QUIET_AFTER {
                // Leaves at the end of a turn's events, once the tasks
                // waiting on it have been woken (see `leave_busy_sets`).
                self.quieting.push((fd, reg.gen));
            }
        }
    }

    /// Takes the busy datagram sockets that no task waits on out of the
    /// poller's set; the others stay listed for the next turn.
    #[cold]
    #[inline(never)]
    fn leave_busy_sets(&mut self) {
        let poller = &self.poller;
        let mut quieting = mem::take(&mut self.quieting);
        quieting.retain(|&(fd, gen)| match self.fds.get_mut(fd as usize) {
            Some(Some(Slot::Pollable(reg))) if reg.gen == gen && reg.armed => {
                !leave_set(poller, reg, fd)
            }
            _ => false,
        });
        self.quieting = quieting;
    }

    /// See [`Driver::leave_multi`](super::Driver::leave_multi).
    pub(crate) fn leave_multi(&mut self, key: usize) -> Option<KeptWaker> {
        let Some(EOp::Multi {
            io: Some(MultiIo::Accept { fd } | MultiIo::RecvMsg { fd, .. }),
            ..
        }) = self.ops.get(key)
        else {
            return None;
        };
        let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(*fd as usize) else {
            return None;
        };
        reg.remove_multi_reader()
    }

    pub(crate) fn drop_multi(&mut self, key: usize) {
        if let Some(EOp::Multi { .. }) = self.ops.get(key) {
            if let Some(ahead) = (!self.ahead.is_empty())
                .then(|| self.ahead.remove(&key))
                .flatten()
            {
                for (bid, _) in ahead.into_iter().flatten() {
                    self.pool.release(bid);
                }
            }
            self.ops.remove(key);
        }
    }

    // -------------------------------------------------------------------- park

    /// `true` if something can be collected without waiting.
    pub(crate) fn has_completions(&mut self) -> bool {
        if self.ready > 0 || self.completions.any() {
            return true;
        }
        if self.nothing_to_poll() {
            return false;
        }
        self.ready = self.wait_events(Some(Duration::ZERO));
        self.ready > 0
    }

    pub(crate) fn park(&mut self, mode: Park) -> Vec<Box<dyn Any>> {
        let n = if self.ready > 0 {
            mem::take(&mut self.ready)
        } else if matches!(mode, Park::Poll) && self.nothing_to_poll() {
            0
        } else {
            let timeout = match mode {
                _ if self.completions.any() => Some(Duration::ZERO),
                Park::Poll => Some(Duration::ZERO),
                Park::Wait(timeout) => timeout,
            };
            #[cfg(any(target_os = "macos", giong_inject_enobufs))]
            let timeout = if self.retries.is_empty() {
                timeout
            } else {
                self.retries.limit(timeout)
            };
            self.wait_events(timeout)
        };
        self.dispatch(n);
        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
        if !self.retries.is_empty() {
            self.retries.wake_due();
        }
        if !self.quieting.is_empty() {
            self.leave_busy_sets();
        }
        self.collect_blocking();
        mem::take(&mut self.graveyard)
    }

    /// `true` if a look that cannot wait is to be skipped (see
    /// [`Poller::SKIP_EMPTY_POLL`]).
    #[inline]
    fn nothing_to_poll(&self) -> bool {
        P::SKIP_EMPTY_POLL && self.pollable == 0
    }

    /// Waits for events; `None` waits without a time limit.
    fn wait_events(&mut self, timeout: Option<Duration>) -> usize {
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        if !self.unwatched.is_empty() {
            let all = self.watch_unwatched();
            // The next wait makes the others: soon.
            let timeout = if all { timeout } else { Some(Duration::ZERO) };
            return self.poller.wait(timeout);
        }
        self.poller.wait(timeout)
    }

    /// Hands the registrations due to the poller, for the wait that
    /// follows. `false` if some are left for the wait after that.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    #[inline(never)]
    fn watch_unwatched(&mut self) -> bool {
        let n = self.unwatched.len().min(WATCH_NEXT_MAX);
        for (token, write) in self.unwatched.drain(..n) {
            let fd = token as u32 as RawFd;
            // Closed since, or taken out of the set, or another socket's
            // number now: nothing to watch.
            if let Some(Some(Slot::Pollable(reg))) = self.fds.get(fd as usize) {
                if u64::from(reg.gen) == token >> 32 && (write || reg.armed) {
                    self.poller.watch_next(fd, write, token);
                }
            }
        }
        self.unwatched.is_empty()
    }

    /// The poller could not register descriptor number `i` in a wait: the
    /// tasks that wait for it try again, and the first to do so registers
    /// it itself and gets the error, if there still is one.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    #[cold]
    #[inline(never)]
    fn watch_refused(&mut self, i: usize) {
        if let Some(Slot::Pollable(mut reg)) = self.fds[i].replace(Slot::Refused) {
            self.pollable -= 1;
            reg.readers.wake();
            wake_all(&mut reg.writers);
        }
    }

    /// Wakes the tasks waiting for the descriptors in the first `n` events.
    fn dispatch(&mut self, n: usize) {
        if n > 1 && self.fds.len() >= FDS_PREFETCH_MIN {
            self.prefetch_fds(n);
        }
        for i in 0..n {
            let (token, readable, writable) = self.poller.event(i);
            match token {
                WAKE => self.wake.seen(),
                // Collected below; a ring left over from results that
                // were already taken is reset, or every wait would end
                // at once.
                DONE => self.completions.quiet(),
                token => {
                    let fd = token as u32 as usize;
                    let gen = (token >> 32) as u32;
                    let Some(Some(Slot::Pollable(reg))) = self.fds.get_mut(fd) else {
                        continue;
                    };
                    if reg.gen != gen {
                        continue;
                    }
                    #[cfg(any(target_os = "macos", giong_libkqueue))]
                    if self.poller.refused(i) {
                        self.watch_refused(fd);
                        continue;
                    }
                    if readable {
                        reg.dry = false;
                        #[cfg(any(target_os = "macos", giong_libkqueue))]
                        {
                            reg.left = self.poller.readable(i);
                        }
                        if P::TELLS_STOPS_SHORT && !reg.stops_short && self.poller.stops_short(i) {
                            reg.stops_short = true;
                        }
                        reg.readers.wake();
                    }
                    // Nearly every event of a stream says "writable" (an
                    // edge reports all the readiness there is), and nearly
                    // always no task waits to write.
                    #[cfg(any(target_os = "macos", giong_libkqueue))]
                    if writable && reg.writing == Writing::Once {
                        reg.writing = Writing::Off;
                    }
                    if writable && !reg.writers.is_empty() {
                        wake_all(&mut reg.writers);
                    }
                }
            }
        }
    }

    /// With many descriptors registered (many connections), the slot of
    /// each event's descriptor is likely cold in the cache: starts loading
    /// the slots of the first events (up to [`FDS_PREFETCH_MAX`]) before
    /// they are handled, so that their misses overlap instead of coming one
    /// at a time. Out of line, so that the usual wait pays one test for it.
    #[inline(never)]
    fn prefetch_fds(&self, n: usize) {
        for i in 0..n.min(FDS_PREFETCH_MAX) {
            let (token, _, _) = self.poller.event(i);
            if token != WAKE && token != DONE {
                let fd = token as u32 as usize;
                if fd < self.fds.len() {
                    crate::sys::prefetch(self.fds.as_ptr().wrapping_add(fd));
                }
            }
        }
    }

    /// Applies the results the blocking threads have reported. Called on
    /// every park, nearly always with none: the test is inline, the work
    /// out of line.
    #[inline(always)]
    fn collect_blocking(&mut self) {
        if self.completions.any() {
            self.collect_blocking_now();
        }
    }

    #[inline(never)]
    fn collect_blocking_now(&mut self) {
        let mut done = mem::take(&mut self.done);
        self.completions.take(&mut done);
        for (key, res) in done.drain(..) {
            self.blocking -= 1;
            let mut used = -1;
            // A descriptor an ignored open produced: nobody will take it.
            let mut orphan_fd = None;
            let remove = match self.ops.get_mut(key) {
                Some(EOp::Blocking { state, fd, .. }) => {
                    used = *fd;
                    match mem::replace(state, Lifecycle::Done(res)) {
                        Lifecycle::Waiting(waker) => {
                            waker.wake();
                            false
                        }
                        Lifecycle::Ignored {
                            data,
                            closes_result,
                        } => {
                            if let Some(data) = data {
                                self.graveyard.push(data);
                            }
                            if closes_result && res >= 0 {
                                orphan_fd = Some(res);
                            }
                            true
                        }
                        Lifecycle::Done(_) => false,
                    }
                }
                _ => false,
            };
            if remove {
                self.ops.remove(key);
            }
            self.release(used);
            if let Some(fd) = orphan_fd {
                self.close_fd(fd);
            }
        }
        self.done = done;
    }

    // ---------------------------------------------------------------- teardown

    /// Cancels what is left and waits for the blocking threads, up to a
    /// second in which none reports. `false` if one is still running: the
    /// caller leaks the driver's memory rather than free what the thread may
    /// write to.
    ///
    /// Waits for their results alone. The poller also reports the worker's
    /// own bell, rung by any thread, for as long as nobody resets it: with a
    /// wake-up pending every wait was over at once, and the second lasted
    /// microseconds.
    pub(crate) fn shutdown(&mut self) -> bool {
        for op in self.ops.iter_mut() {
            if let EOp::Blocking { cancel, .. } = op {
                cancel.cancel();
            }
        }
        // Rounds in a row in which no job reported.
        let mut quiet = 0;
        loop {
            let before = self.blocking;
            self.collect_blocking();
            if self.blocking == 0 {
                return true;
            }
            if self.blocking < before {
                quiet = 0;
            } else if quiet == 100 {
                return false;
            }
            self.completions.wait(Duration::from_millis(10));
            quiet += 1;
        }
    }

    pub(crate) fn take_graveyard(&mut self) -> Vec<Box<dyn Any>> {
        mem::take(&mut self.graveyard)
    }

    pub(crate) fn has_graveyard(&self) -> bool {
        !self.graveyard.is_empty()
    }

    /// Blocking jobs that have not reported yet.
    pub(crate) fn inflight(&self) -> usize {
        self.blocking
    }

    pub(crate) fn tracked_ops(&self) -> usize {
        self.ops.len()
    }
}

impl Attempt {
    /// Turns "still connecting" into a wait for writability.
    fn or_wait(self, fd: RawFd, dir: Dir) -> Attempt {
        match self {
            Attempt::Done(res) if res == -libc::ENOTCONN => Attempt::Wait(fd, dir),
            other => other,
        }
    }
}

/// The outcome of a connect in progress: `0` once connected, `-errno` if it
/// failed, `-ENOTCONN` while it is still going on (a wake-up that came
/// before the handshake ended).
///
/// On Linux one system call answers: `connect` again, to the same address.
/// A TCP socket whose connect is under way (the only kind that gets here:
/// a Unix socket's connect ends at once) gives `EALREADY` while the
/// handshake goes on; `0` once it is over, or `EISCONN` if a call before
/// already said so; and when the handshake failed, the error that ended it,
/// which it takes from the socket as reading `SO_ERROR` does (ECONNABORTED
/// when the socket closed without one). It never starts a connect: the
/// socket is connecting until it reports success or an error, and the
/// operation ends there.
///
/// # Safety
///
/// `fd` must be an open socket, and `addr` valid for `len` bytes: the
/// address the connect began with.
#[cfg(all(target_os = "linux", not(miri)))]
unsafe fn connect_result(fd: RawFd, addr: *const sys::SockAddr, len: sys::SockLen) -> i32 {
    loop {
        if libc::connect(fd, addr, len) == 0 {
            return 0;
        }
        return match neg_errno() {
            e if e == -libc::EISCONN => 0,
            e if e == -libc::EALREADY || e == -libc::EINPROGRESS => -libc::ENOTCONN,
            e if e == -libc::EINTR => continue,
            e => e,
        };
    }
}

/// The outcome of a connect in progress, as on Linux: `SO_ERROR`, and
/// `getpeername` to tell a socket still connecting from a connected one.
/// Under Miri too, whose sockets answer a second `connect` with `EALREADY`
/// even once the handshake is over.
///
/// # Safety
///
/// `fd` must be an open socket.
#[cfg(any(not(target_os = "linux"), miri))]
unsafe fn connect_result(fd: RawFd, _addr: *const sys::SockAddr, _len: sys::SockLen) -> i32 {
    let mut err: libc::c_int = 0;
    let mut len = mem::size_of::<libc::c_int>() as libc::socklen_t;
    if libc::getsockopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_ERROR,
        (&mut err as *mut libc::c_int).cast(),
        &mut len,
    ) < 0
    {
        return neg_errno();
    }
    if err != 0 {
        return -err;
    }
    let mut addr: libc::sockaddr_storage = mem::zeroed();
    let mut len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    if libc::getpeername(
        fd,
        (&mut addr as *mut libc::sockaddr_storage).cast(),
        &mut len,
    ) < 0
    {
        return neg_errno();
    }
    0
}

/// Completion flags for data in pool buffer `bid`.
fn pooled_flags(bid: u16) -> u32 {
    F_BUFFER | (u32::from(bid) << BUFFER_SHIFT) | F_MORE
}

/// Puts `fd` in non-blocking mode.
#[cfg(not(miri))]
pub(super) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let mut on: libc::c_int = 1;
    // SAFETY: FIONBIO reads an int from a valid pointer.
    if unsafe { libc::ioctl(fd, libc::FIONBIO, &mut on) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Puts `fd` in non-blocking mode. Miri has no `ioctl(FIONBIO)`, but has
/// `fcntl` for pipes and sockets.
#[cfg(miri)]
pub(super) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain syscalls on a descriptor; the results are checked.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The `accept` calls this thread's driver made, for the tests.
    static ACCEPT_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The receives of [`Readiness::poll_datagram`] on this thread.
    static DATAGRAM_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The receives into a caller's buffer (`Io::Recv`) it made.
    static RECV_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// How many more times [`rearm`] fails on this thread, as when the
    /// system has no memory for it.
    static REARMS_REFUSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn refuse_rearm() -> bool {
    REARMS_REFUSED.with(|left| {
        let refuse = left.get() > 0;
        left.set(left.get().saturating_sub(1));
        refuse
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    type Platform = super::super::epoll::Epoll;
    #[cfg(all(not(target_os = "linux"), any(target_os = "macos", giong_libkqueue)))]
    type Platform = super::super::kqueue::Kqueue;

    /// The platform's readiness driver, through the runtime.
    const READINESS: crate::DriverKind = if cfg!(target_os = "macos") {
        crate::DriverKind::Kqueue
    } else {
        crate::DriverKind::Epoll
    };

    /// A blocking job that finishes while its worker takes the results
    /// rings the bell after the results are gone. The next wait sees the
    /// ring and resets it: the one after waits again.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait or kevent")]
    fn a_late_ring_of_the_blocking_threads_does_not_end_every_wait() {
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.completions.push(usize::MAX, 0);
        let mut taken = Vec::new();
        driver.completions.take(&mut taken);
        assert_eq!(taken.len(), 1);
        // The ring of a job whose result was already taken.
        driver.completions.ring();
        driver.park(Park::Wait(Some(Duration::from_millis(1))));
        let wait = Duration::from_millis(50);
        let start = std::time::Instant::now();
        driver.park(Park::Wait(Some(wait)));
        assert!(
            start.elapsed() >= wait - Duration::from_millis(5),
            "{:?}",
            start.elapsed()
        );
    }

    /// How much memory the table of descriptors takes depends on how many
    /// there are, and not on which was the first to be registered: of a
    /// listener and a client's socket it is now one and now the other.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait or kevent")]
    fn the_table_of_descriptors_is_as_large_whichever_came_first() {
        let room = |first: &[usize]| {
            let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
            for &i in first {
                driver.set_slot(i, Slot::NonBlocking);
            }
            for i in 16..2_000 {
                driver.set_slot(i, Slot::NonBlocking);
            }
            driver.fds.capacity()
        };
        assert_eq!(room(&[14, 15]), 2_048);
        assert_eq!(room(&[15, 14]), 2_048);
        assert_eq!(room(&[]), 2_048);
    }

    /// The wait at the end of a runtime ends with a result, and not with a
    /// ring that came without one, whichever bell the results ring.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait or kevent")]
    fn only_a_result_ends_the_wait_for_the_blocking_threads() {
        let driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        for done in [
            Completions::new().unwrap(),
            Completions::ringing(driver.waker()),
        ] {
            done.ring();
            let limit = Duration::from_millis(20);
            // A wait may end early, but not every time.
            let lasted = (0..5).any(|_| {
                let start = std::time::Instant::now();
                done.wait(limit);
                start.elapsed() >= limit
            });
            assert!(lasted, "a ring without a result ends the wait");

            let start = std::time::Instant::now();
            let jobs = done.clone();
            let job = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                jobs.push(7, 1);
            });
            while !done.any() {
                done.wait(Duration::from_secs(60));
            }
            // One that is there already ends it, too.
            done.wait(Duration::from_secs(60));
            assert!(start.elapsed() < Duration::from_secs(50));
            job.join().unwrap();
            let mut taken = Vec::new();
            done.take(&mut taken);
            assert_eq!(taken, [(7, 1)]);
        }
    }

    /// The end of a runtime waits for the blocking threads, which report one
    /// at a time and late, though the worker's own bell was rung before and
    /// nobody saw it: without the wait the worker's memory is leaked.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait or kevent")]
    fn shutdown_waits_for_the_blocking_threads_with_a_wake_up_pending() {
        const JOBS: usize = 150;
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.waker().ring();
        driver.blocking = JOBS;
        let completions = driver.completions.clone();
        let threads = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            for _ in 0..JOBS {
                completions.push(usize::MAX, 0);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let quiesced = driver.shutdown();
        threads.join().unwrap();
        assert!(quiesced, "{} jobs had not reported", driver.blocking);
    }

    /// A connected loopback pair: the driver's side, non-blocking, and its
    /// blocking peer.
    fn stream_pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sock, _) = listener.accept().unwrap();
        sock.set_nonblocking(true).unwrap();
        peer.set_nodelay(true).unwrap();
        (sock, peer)
    }

    /// Blocks until `fd` is readable, without the driver.
    #[cfg(target_os = "linux")]
    fn until_readable(fd: RawFd) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized `pollfd`.
        let n = unsafe { libc::poll(&mut pfd, 1, 10_000) };
        assert_eq!(n, 1, "{}", io::Error::last_os_error());
    }

    /// A wait for room may start after the edge that it waits for has come,
    /// with nobody listed for it: the task had used up its share of the turn
    /// when its send found none. It finds the room by itself.
    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait")]
    fn a_wait_for_room_that_starts_late_finds_it() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;

        let (mut sock, mut peer) = stream_pair();
        sock.set_nonblocking(true).unwrap();
        let fd = sock.as_raw_fd();
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.register(fd).unwrap();
        let mut buf = vec![0; 1 << 16];
        let mut sent = 0;
        loop {
            match sock.write(&buf) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        while driver.wait_events(Some(Duration::ZERO)) > 0 {}
        while sent > 0 {
            sent -= peer.read(&mut buf).unwrap();
        }
        assert!(driver.wait_events(Some(Duration::from_secs(10))) > 0);
        while driver.wait_events(Some(Duration::from_millis(10))) > 0 {}
        let started = driver.start(&Io::Writable { fd }, Waker::noop());
        assert!(matches!(started, Start::Done(0, _)), "waits for ever");
        driver.forget(fd);
    }

    /// A wait for room that is polled for another reason, as one of several in
    /// a task, goes on until there is room.
    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait")]
    fn a_wait_for_room_goes_on_until_there_is_some() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;

        let (mut sock, mut peer) = stream_pair();
        sock.set_nonblocking(true).unwrap();
        let fd = sock.as_raw_fd();
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.register(fd).unwrap();
        let mut buf = vec![0; 1 << 16];
        let mut sent = 0;
        // The kernel may still move what it took to the peer's side, which
        // makes room too: until it does not any more.
        while let Start::Done(..) = driver.start(&Io::Writable { fd }, Waker::noop()) {
            while let Ok(n) = sock.write(&buf) {
                sent += n;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let Start::Submitted(key) = driver.start(&Io::Writable { fd }, Waker::noop()) else {
            panic!("writable with no room");
        };
        for _ in 0..3 {
            assert!(driver.poll_op(key, Waker::noop()).is_pending());
        }
        while sent > 0 {
            sent -= peer.read(&mut buf).unwrap();
        }
        while driver.poll_op(key, Waker::noop()).is_pending() {
            driver.park(Park::Wait(Some(Duration::from_secs(10))));
        }
        driver.forget(fd);
    }

    /// A wait for a descriptor to become readable asks the kernel once
    /// whether it is readable already. Once the answer was no, or a receive
    /// found the stream empty, the driver knows without asking until the
    /// poller reports an event: a wait polled again before that goes on, and
    /// a new one starts without the system call. Seen from here by what a
    /// wait makes of data the poller has not reported yet: asking the
    /// kernel would find it.
    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait")]
    fn a_wait_to_read_asks_the_kernel_only_while_the_descriptor_may_hold_something() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;

        let (sock, mut peer) = stream_pair();
        let fd = sock.as_raw_fd();
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.register(fd).unwrap();
        let io = Io::Readable { fd, alone: false };
        let long = || Park::Wait(Some(Duration::from_secs(10)));

        // Nothing to read: the kernel says so, and the wait begins.
        let mut first = false;
        assert!(matches!(
            driver.attempt(&io, &mut first),
            Attempt::Wait(_, Dir::Read)
        ));
        assert!(first);
        // Its task woken by something else: the wait goes on.
        assert!(matches!(
            driver.attempt(&io, &mut first),
            Attempt::Wait(_, Dir::Read)
        ));
        // Data the poller has not reported: a new wait does not ask.
        peer.write_all(b"a").unwrap();
        until_readable(fd);
        let mut second = false;
        assert!(matches!(
            driver.attempt(&io, &mut second),
            Attempt::Wait(_, Dir::Read)
        ));
        // The event ends both waits, and a new one asks again.
        while matches!(driver.attempt(&io, &mut first), Attempt::Wait(..)) {
            driver.park(long());
        }
        assert!(matches!(driver.attempt(&io, &mut second), Attempt::Done(0)));
        assert!(matches!(driver.attempt(&io, &mut false), Attempt::Done(0)));

        // A receive of the caller's own that came back short: empty again,
        // without asking.
        let mut byte = [0u8; 8];
        // SAFETY: `byte` is writable, and `fd` is open.
        let n = unsafe { libc::recv(fd, byte.as_mut_ptr().cast(), byte.len(), libc::MSG_DONTWAIT) };
        assert_eq!(n, 1);
        driver.recv_came_short(fd);
        peer.write_all(b"b").unwrap();
        until_readable(fd);
        let mut third = false;
        assert!(matches!(
            driver.attempt(&io, &mut third),
            Attempt::Wait(_, Dir::Read)
        ));
        while matches!(driver.attempt(&io, &mut third), Attempt::Wait(..)) {
            driver.park(long());
        }
        driver.forget(fd);
    }

    /// What the lists' tags cost: nothing, for a descriptor or an operation
    /// (an idle connection has one of each).
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_waiters_operation_is_kept_without_more_memory() {
        // kqueue's count of what is there to take is in it, and saves the
        // kernel a filter a socket.
        let counts = cfg!(any(target_os = "macos", giong_libkqueue));
        let size = if counts { 88 } else { 80 };
        assert_eq!(mem::size_of::<Registration>(), size);
        assert_eq!(mem::size_of::<EOp>(), 40);
    }

    /// A descriptor's lists as the driver uses them: the operations'
    /// places are kept beside them, as the driver keeps them in the
    /// operations.
    struct Lists {
        reg: Registration,
        /// An operation that has waited, and the place it was last told.
        places: HashMap<u32, u32>,
    }

    impl Lists {
        fn new() -> Self {
            Lists {
                reg: Registration {
                    #[cfg(any(target_os = "macos", giong_libkqueue))]
                    writing: Writing::Always,
                    #[cfg(any(target_os = "macos", giong_libkqueue))]
                    left: 0,
                    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                    named_pipe: false,
                    gen: 0,
                    readers: Readers::default(),
                    first_reader: NO_OP,
                    writers: Vec::new(),
                    armed: true,
                    datagrams: 0,
                    dry: false,
                    stops_short: false,
                    sent_late: 0,
                },
                places: HashMap::new(),
            }
        }

        fn reads(&mut self, op: u32, waker: &Waker) {
            let at = self.reg.add_reader(op, waker, self.at(op)) | LISTED;
            self.places.insert(op, at);
        }

        fn writes(&mut self, op: u32, waker: &Waker) {
            let at = self.at(op);
            let at = add_waiter(&mut self.reg.writers, op, waker, at);
            self.places.insert(op, at | LISTED | AT_WRITE);
        }

        fn at(&self, op: u32) -> u32 {
            self.places.get(&op).copied().unwrap_or(0)
        }

        fn multi_reads(&mut self, waker: &Waker) {
            let places = &mut self.places;
            self.reg.add_multi_reader(waker, |op, to| {
                places.insert(op, to);
            });
        }

        /// The operation is done or dropped.
        fn forget(&mut self, op: u32) {
            if let Some(at) = self.places.remove(&op) {
                let places = &mut self.places;
                self.reg.forget_op(op, at, |op, to| {
                    places.insert(op, to).expect("an entry of no operation");
                });
            }
        }

        /// The operations with an entry, to read and to write, and whether
        /// the multishot wait has one. Each entry's operation knows its
        /// place, and the multishot wait's is the first.
        fn listed(&self) -> (Vec<u32>, Vec<u32>, bool) {
            let readers = &self.reg.readers;
            let mut reading = Vec::new();
            let mut multi = false;
            if readers.first.is_some() {
                match self.reg.first_reader {
                    NO_OP => multi = true,
                    op => reading.push(op),
                }
            } else {
                assert!(readers.rest.is_empty());
            }
            for (i, (op, _)) in readers.rest.iter().enumerate() {
                let at = i as u32 | LISTED;
                assert_eq!(self.places.get(op), Some(&at), "reader {op}");
                reading.push(*op);
            }
            let mut writing = Vec::new();
            for (i, (op, _)) in self.reg.writers.iter().enumerate() {
                let at = i as u32 | LISTED | AT_WRITE;
                assert_eq!(self.places.get(op), Some(&at), "writer {op}");
                writing.push(*op);
            }
            reading.sort_unstable();
            writing.sort_unstable();
            (reading, writing, multi)
        }
    }

    struct Quiet;

    impl std::task::Wake for Quiet {
        fn wake(self: Arc<Self>) {}
    }

    /// A descriptor's lists hold an operation once, with its latest waker,
    /// and a multishot wait's task once; an operation's entry is found by
    /// the operation, wherever it is.
    #[test]
    #[allow(clippy::disallowed_methods)] // no grants here
    fn an_operation_is_in_a_descriptors_lists_once_and_leaves_them_alone() {
        let tasks: Vec<Arc<Quiet>> = (0..4).map(|_| Arc::new(Quiet)).collect();
        // Clones, as the ones a list keeps are: `will_wake` takes a waker
        // made from an `Arc` and a clone of it for the same only where the
        // compiler merged the two tables they point to, which Miri does not.
        let wakers: Vec<Waker> = tasks
            .iter()
            .map(|t| Waker::from(t.clone()).clone())
            .collect();
        let held = || -> Vec<usize> { tasks.iter().map(|t| Arc::strong_count(t) - 2).collect() };
        let mut lists = Lists::new();
        // Two operations of one task, and a multishot wait polled twice
        // by a second task.
        lists.reads(7, &wakers[0]);
        lists.reads(8, &wakers[0]);
        lists.multi_reads(&wakers[1]);
        lists.multi_reads(&wakers[1]);
        assert_eq!(held(), [2, 1, 0, 0]);
        assert_eq!(lists.listed(), (vec![7, 8], vec![], true));
        // Polled by another task: the entry follows, an operation's and
        // the multishot wait's.
        lists.multi_reads(&wakers[2]);
        assert_eq!(held(), [2, 0, 1, 0]);
        lists.reads(8, &wakers[3]);
        lists.reads(7, &wakers[3]);
        assert_eq!(held(), [0, 0, 1, 2]);
        // One entry goes; then the multishot wait's, which gives its
        // waker back, once.
        lists.forget(7);
        assert_eq!(held(), [0, 0, 1, 1]);
        assert!(lists
            .reg
            .remove_multi_reader()
            .unwrap()
            .wakes_same(&wakers[2]));
        assert!(lists.reg.remove_multi_reader().is_none());
        assert_eq!(held(), [0, 0, 0, 1]);
        assert_eq!(lists.listed(), (vec![8], vec![], false));
        lists.multi_reads(&wakers[2]);
        // An operation that waits to write, and one more.
        lists.forget(8);
        lists.writes(8, &wakers[0]);
        lists.writes(8, &wakers[0]);
        lists.writes(9, &wakers[0]);
        assert_eq!(held(), [2, 0, 1, 0]);
        assert_eq!(lists.listed(), (vec![], vec![8, 9], true));
        lists.forget(8);
        assert_eq!(held(), [1, 0, 1, 0]);
        lists.forget(9);
        lists.forget(9);
        drop(lists.reg.remove_multi_reader());
        assert_eq!(held(), [0, 0, 0, 0]);
        assert!(lists.reg.readers.is_empty() && lists.reg.writers.is_empty());
        // A stream's one reader replaces whoever waits.
        lists.reads(7, &wakers[0]);
        lists.multi_reads(&wakers[1]);
        lists.reg.only_reader(&wakers[2]);
        assert_eq!(held(), [0, 0, 1, 0]);
        lists.forget(7);
        assert_eq!(held(), [0, 0, 1, 0]);
    }

    /// Operations come to wait, are polled again, are woken and leave in
    /// any order: after every step the lists hold exactly the ones that
    /// wait, each once, and each one's entry is where the operation was
    /// told (so none ever looks for it).
    #[test]
    fn an_operation_always_knows_where_its_entry_is() {
        const OPS: u32 = 24;
        let rounds = if cfg!(miri) { 2_000 } else { 200_000 };
        let tasks: Vec<Arc<Quiet>> = (0..=OPS).map(|_| Arc::new(Quiet)).collect();
        let wakers: Vec<Waker> = tasks.iter().map(|t| Waker::from(t.clone())).collect();
        // Operation `op` writes if it is odd; the last waker is the
        // multishot wait's.
        let mut lists = Lists::new();
        let (mut reading, mut writing) = (Vec::<u32>::new(), Vec::<u32>::new());
        let mut multi = false;
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for round in 0..rounds {
            // A multiplier with a full period (Knuth's MMIX); the high
            // bits choose.
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let (step, op) = ((seed >> 60) as u32, (seed >> 32) as u32 % OPS);
            let (list, same) = match op % 2 {
                0 => (&mut reading, &wakers[op as usize]),
                _ => (&mut writing, &wakers[op as usize]),
            };
            match step {
                // Waits, for the first time or again.
                0..=6 => {
                    match op % 2 {
                        0 => lists.reads(op, same),
                        _ => lists.writes(op, same),
                    }
                    if !list.contains(&op) {
                        list.push(op);
                    }
                }
                // Is done or dropped, waiting or not.
                7..=10 => {
                    lists.forget(op);
                    list.retain(|o| *o != op);
                }
                11 => {
                    lists.multi_reads(&wakers[OPS as usize]);
                    multi = true;
                }
                12 => {
                    assert_eq!(lists.reg.remove_multi_reader().is_some(), multi);
                    multi = false;
                }
                // The descriptor is readable, or writable.
                13 => {
                    lists.reg.readers.wake();
                    reading.clear();
                    multi = false;
                }
                14 => {
                    wake_all(&mut lists.reg.writers);
                    writing.clear();
                }
                // A stream's one reader takes the place of all.
                _ => {
                    lists.reg.only_reader(&wakers[OPS as usize]);
                    reading.clear();
                    multi = true;
                }
            }
            reading.sort_unstable();
            writing.sort_unstable();
            let expected = (reading.clone(), writing.clone(), multi);
            assert_eq!(lists.listed(), expected, "round {round}");
            for (op, task) in tasks.iter().enumerate() {
                let waits = match op as u32 {
                    OPS => multi,
                    op => reading.contains(&op) || writing.contains(&op),
                };
                assert_eq!(Arc::strong_count(task) - 2, usize::from(waits), "{op}");
            }
        }
    }

    /// A wait to read keeps the waker of its latest poll only: an earlier
    /// one would keep its task alive for as long as the wait lasts, and be
    /// woken for what is no longer its business. As a descriptor's one
    /// reader (`Io::Readable::alone`) the descriptor has one waker at a
    /// time; otherwise the operation has one entry in the descriptor's
    /// list (see [`Waiter`]).
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call epoll_wait")]
    fn a_wait_to_read_keeps_its_latest_waker_only() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let long = || Park::Wait(Some(Duration::from_secs(10)));

        for alone in [true, false] {
            let (sock, mut peer) = stream_pair();
            let fd = sock.as_raw_fd();
            let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
            driver.register(fd).unwrap();
            let (task, entry) = (
                Arc::new(Count(AtomicUsize::new(0))),
                Arc::new(Count(AtomicUsize::new(0))),
            );
            // The test's own, and the driver's.
            let held = 2;
            let Start::Submitted(key) =
                driver.start(&Io::Readable { fd, alone }, &Waker::from(task.clone()))
            else {
                panic!("readable with nothing sent");
            };
            assert_eq!(Arc::strong_count(&task), held, "alone: {alone}");
            assert!(driver
                .poll_op(key, &Waker::from(entry.clone()))
                .is_pending());
            assert_eq!(Arc::strong_count(&task), 1, "alone: {alone}");
            assert_eq!(Arc::strong_count(&entry), held, "alone: {alone}");

            peer.write_all(b"a").unwrap();
            while entry.0.load(Ordering::SeqCst) == 0 {
                driver.park(long());
            }
            assert_eq!(task.0.load(Ordering::SeqCst), 0, "alone: {alone}");
            assert!(driver.poll_op(key, &Waker::from(entry.clone())).is_ready());
            driver.forget(fd);
        }
    }

    /// A listener's `accept` asks the kernel once and then waits for the
    /// poller's word (`Readiness::accept_edge`): polled again with nothing
    /// there, it makes no system call.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no listening sockets")]
    fn an_accept_that_found_no_connection_is_not_made_again_until_one_comes() {
        use std::future::Future;
        use std::task::Context;

        crate::runtime::Builder::new()
            .driver(READINESS)
            .block_on(async {
                let listener = crate::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let calls = || ACCEPT_CALLS.with(std::cell::Cell::get);
                let poll_and_drop = |times: usize| {
                    for _ in 0..times {
                        let mut accept = std::pin::pin!(listener.accept());
                        let mut cx = Context::from_waker(std::task::Waker::noop());
                        assert!(accept.as_mut().poll(&mut cx).is_pending());
                    }
                };
                let start = calls();
                // As a loop does that selects between the accept and
                // something else that keeps happening.
                poll_and_drop(100);
                assert_eq!(calls() - start, 1, "one call found the listener empty");
                // Two connections come: the first accept after the event
                // takes one, the next takes the other, the third finds
                // nothing, and after that none is made. macOS says how many
                // there are, and saves the third, unless it counted the
                // second before `accept` can take it: then one comes too
                // early (see `Poller::COUNTS_CONNECTIONS`).
                let clients = [
                    std::net::TcpStream::connect(addr).unwrap(),
                    std::net::TcpStream::connect(addr).unwrap(),
                ];
                for _ in &clients {
                    let accepted =
                        crate::time::timeout(Duration::from_secs(10), listener.accept()).await;
                    accepted
                        .expect("a connection that came later is accepted")
                        .unwrap();
                }
                let told = u32::from(cfg!(target_os = "macos"));
                let made = calls() - start;
                assert!((3..=3 + told).contains(&made), "{made}");
                poll_and_drop(100);
                let made = made + 1 - told;
                assert_eq!(calls() - start, made);
                // A connection that comes while nothing polls the listener
                // is found by the next accept.
                let late = std::net::TcpStream::connect(addr).unwrap();
                crate::time::sleep(Duration::from_millis(50)).await;
                let accepted =
                    crate::time::timeout(Duration::from_secs(10), listener.accept()).await;
                accepted.expect("found after the wait").unwrap();
                assert_eq!(calls() - start, made + 1);
                drop((clients, late));
            })
            .unwrap();
    }

    /// The same for the tasks that receive from one datagram socket: once
    /// one of them has found nothing, none asks again until something
    /// comes, an empty datagram too.
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    #[test]
    fn a_datagram_receive_that_found_nothing_is_not_made_again_until_one_comes() {
        use std::future::Future;
        use std::task::Context;

        crate::runtime::Builder::new()
            .driver(crate::DriverKind::Kqueue)
            .block_on(async {
                let socket = crate::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = socket.local_addr().unwrap();
                let from = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let calls = || DATAGRAM_CALLS.with(std::cell::Cell::get);
                let poll_and_drop = |times: usize| {
                    for _ in 0..times {
                        let mut receive = std::pin::pin!(socket.recv_from());
                        let mut cx = Context::from_waker(std::task::Waker::noop());
                        assert!(receive.as_mut().poll(&mut cx).is_pending());
                    }
                };
                // More than `QUIET_AFTER` rounds: it also leaves the
                // poller's set and comes back.
                for round in 0..200u32 {
                    let start = calls();
                    poll_and_drop(20);
                    // Two when it has just left the set: only what was found
                    // while in it counts.
                    let made = calls() - start;
                    assert!(made <= 2, "round {round}: {made}");
                    let sent = match round % 3 {
                        0 => &b"a datagram"[..],
                        1 => &b""[..],
                        _ => &[7; 1000][..],
                    };
                    from.send_to(sent, addr).unwrap();
                    let got = crate::time::timeout(Duration::from_secs(10), socket.recv_from());
                    let (got, _) = got.await.expect("what came is received").unwrap();
                    assert_eq!(&got[..], sent, "round {round}");
                }
            })
            .unwrap();
    }

    /// A busy datagram socket that has left the poller's set, and that the
    /// system will not take back: no event says what comes, so a receive
    /// that found nothing asks again each time, and gets it.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn a_datagram_comes_through_while_the_poller_refuses_its_socket() {
        use std::future::Future;
        use std::task::Context;

        // The kqueue driver alone skips the receive (see
        // `Poller::SKIPS_EMPTY_DATAGRAM`), also where it is built on Linux.
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        const DRIVER: crate::DriverKind = crate::DriverKind::Kqueue;
        #[cfg(not(any(target_os = "macos", giong_libkqueue)))]
        const DRIVER: crate::DriverKind = READINESS;
        crate::runtime::Builder::new()
            .driver(DRIVER)
            .block_on(async {
                let socket = crate::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = socket.local_addr().unwrap();
                let from = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                // Refusals from now on, and whether a receive met one: the
                // socket was out of the set.
                let refuse = |times| REARMS_REFUSED.with(|left| left.set(times));
                let out_of_the_set = || {
                    refuse(u32::MAX);
                    let mut receive = std::pin::pin!(socket.recv_from());
                    let mut cx = Context::from_waker(std::task::Waker::noop());
                    assert!(receive.as_mut().poll(&mut cx).is_pending());
                    REARMS_REFUSED.with(std::cell::Cell::get) < u32::MAX
                };
                // One datagram a turn: it leaves at the end of the turn that
                // made it a busy one. (A receive that waits takes it back,
                // so a fixed number would do only where none has to wait.)
                let mut turns = 0;
                while !out_of_the_set() {
                    refuse(0);
                    from.send_to(b"busy", addr).unwrap();
                    socket.recv_from().await.unwrap();
                    crate::time::sleep(Duration::from_millis(1)).await;
                    turns += 1;
                    assert!(turns <= QUIET_AFTER, "the socket never left the set");
                }
                from.send_to(b"late", addr).unwrap();
                let got = crate::time::timeout(Duration::from_secs(10), socket.recv_from()).await;
                refuse(0);
                let (got, _) = got.expect("what came is received").unwrap();
                assert_eq!(&got[..], b"late");
            })
            .unwrap();
    }

    /// A stream's read into the caller's buffer asks the kernel only when
    /// the socket may hold something: after a read that came back short,
    /// the next one waits for the poller's word, so a stream that reads a
    /// message, answers and reads again makes one receive a message.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no listening sockets")]
    fn a_read_on_a_stream_found_empty_is_not_made_again_until_data_comes() {
        use std::future::Future;
        use std::io::Write;
        use std::task::Context;

        crate::runtime::Builder::new()
            .driver(READINESS)
            .block_on(async {
                let listener = crate::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap())?;
                client.set_nodelay(true)?;
                let stream = listener.accept().await?;
                let calls = || RECV_CALLS.with(std::cell::Cell::get);
                let start = calls();
                const ROUNDS: u32 = 100;
                for round in 0..ROUNDS {
                    // The read begins before its message is there, and is
                    // polled again and again with nothing there.
                    let mut read = std::pin::pin!(stream.read(Vec::with_capacity(64)));
                    for _ in 0..10 {
                        let mut cx = Context::from_waker(std::task::Waker::noop());
                        assert!(read.as_mut().poll(&mut cx).is_pending());
                    }
                    client.write_all(b"ping")?;
                    let (res, buf) = crate::time::timeout(Duration::from_secs(10), read)
                        .await
                        .expect("the message that came later is read");
                    assert_eq!((res?, &buf[..]), (4, &b"ping"[..]), "round {round}");
                }
                // The first read found nothing once; after that the socket
                // was known to be empty before each message.
                assert_eq!(calls() - start, ROUNDS + 1);
                // The end of the stream is no data, and is still found.
                drop(client);
                let (res, _) =
                    crate::time::timeout(Duration::from_secs(10), stream.read(vec![0; 64]))
                        .await
                        .expect("the end of the stream is read");
                assert_eq!(res?, 0);
                io::Result::Ok(())
            })
            .unwrap()
            .unwrap();
    }

    /// A socket is not watched for writing unless an operation waits to
    /// write: what the peer acknowledges wakes nobody. One that waits is
    /// told when there is room, each time.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_socket_is_watched_for_writing_only_while_an_operation_waits_for_room() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;

        let (mut sock, mut peer) = stream_pair();
        let fd = sock.as_raw_fd();
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.register(fd).unwrap();
        let mut buf = vec![0u8; 1 << 16];
        for _ in 0..10 {
            sock.write_all(b"answer").unwrap();
            peer.read_exact(&mut buf[..6]).unwrap();
            // The acknowledgement comes at once on loopback.
            assert_eq!(driver.wait_events(Some(Duration::from_millis(5))), 0);
        }
        for _ in 0..3 {
            let mut sent = 0;
            loop {
                match sock.write(&buf) {
                    Ok(n) => sent += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("{e}"),
                }
            }
            let waker = std::task::Waker::noop();
            let Start::Submitted(key) = driver.start(&Io::Writable { fd }, waker) else {
                panic!("writable with no room");
            };
            // The kernel may still move what it took to the peer's side,
            // which makes room too; reading it all makes sure of it.
            while sent > 0 {
                sent -= peer.read(&mut buf).unwrap();
            }
            while driver.poll_op(key, waker).is_pending() {
                driver.park(Park::Wait(Some(Duration::from_secs(10))));
            }
        }
        driver.forget(fd);
    }

    /// A registration the wait could not make wakes the tasks that count on
    /// it, and the next operation meets the error itself.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_registration_that_fails_in_the_wait_wakes_who_waits() {
        use std::os::fd::IntoRawFd as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let (sock, _peer) = stream_pair();
        // A number far from what the other tests of this process open.
        // SAFETY: `sock` is open, and the copy is this test's own.
        let fd = unsafe { libc::fcntl(sock.into_raw_fd(), libc::F_DUPFD, 900) };
        assert!(fd >= 900, "{}", io::Error::last_os_error());
        let mut driver = Readiness::<Platform>::new(BufPool::new(2, 64).unwrap()).unwrap();
        driver.register(fd).unwrap();
        let task = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(task.clone());
        let io = Io::Readable { fd, alone: false };
        let Start::Submitted(key) = driver.start(&io, &waker) else {
            panic!("readable with nothing sent");
        };
        // Closed behind the driver's back.
        // SAFETY: closes the copy, once.
        unsafe { libc::close(fd) };
        driver.park(Park::Wait(Some(Duration::from_secs(10))));
        assert_eq!(task.0.load(Ordering::SeqCst), 1);
        assert!(driver.poll_op(key, &waker).is_ready());
        assert_eq!(driver.register(fd), Err(-libc::EBADF));
        driver.forget(fd);
    }
}
