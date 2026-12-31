//! The futures that wait on one socket, for what several tasks may wait on
//! at once: a listener's `accept`, a datagram socket's `recv_from`.
//!
//! Nearly always one future waits, or none. It waits alone
//! ([`Seats::wait_alone`]): the driver has its task's own waker, and there
//! is no list, no lock and no allocation, nor a second copy of the waker:
//! all it costs is one comparison before a poll.
//!
//! When a second future comes to wait, the driver is given one waker for
//! the socket instead, the list's own ([`Seats::waker`]), whatever number
//! of futures wait. Each waiting future has a [`Seat`] in the list, with
//! its task's waker, in the order they came to wait: the one that waited
//! alone first, with the waker the driver gives back for it. When the
//! driver has something for the socket it wakes the list, which wakes the
//! task that has waited longest; a future that is served wakes the next
//! one, which finds what else has arrived or goes on waiting where it is.
//! When the last one has left, the next waits alone again.
//!
//! So the driver holds one waker for a socket at any time, the one of the
//! latest poll: the lone future's, or the list's.
//!
//! A future takes its seat when a poll finds nothing and leaves it when it
//! is served or dropped, both without a search: the seat is an index into
//! the list's slots, which link to each other. So a wait that is given up
//! (under a timeout, in a `select`) leaves nothing behind, and ten thousand
//! tasks waiting on one socket cost each other nothing. A future that was
//! woken and is dropped before it looked passes its wake-up on.
//!
//! So does one that is kept and not polled (the other arm of a `select` is
//! busy, its task sleeps): when the turn in which its task ran has ended
//! and the future has still not looked, the worker passes the wake-up to
//! the next one ([`Owed`]) and the future is set aside, out of the line.
//! It takes a seat at the back when it polls again. A future kept that way
//! therefore holds up nobody behind it, and costs a wake-up one extra poll
//! of a task, once.
//!
//! The list is behind a lock because its waker may be woken from another
//! thread (a listener that shares connections between workers, the thread
//! that receives for a shared UDP port on Windows). Seats are taken and
//! left on the socket's own thread only. A future polls the socket first
//! and sits down afterwards, so a wake-up can come in between (from another
//! thread, or from the driver when the task's budget is spent) and find
//! nobody, or a seat whose future is looking the other way: the list counts
//! its wake-ups, and a future compares the count from before its poll when
//! it sits down. `models` below checks that handshake with loom
//! (`RUSTFLAGS="--cfg loom" cargo test --release --lib net::seats::models`).

use std::cell::{Cell, OnceCell};
use std::sync::{Arc, PoisonError};
use std::task::{Wake, Waker};

use crate::companion::{kept_waker, wakes_same};
use crate::executor::{drop_quietly, quietly, KeptWaker};
use crate::runtime::{self, Inject, WorkerShared};

#[cfg(all(loom, test))]
use loom::sync::{
    atomic::{AtomicU32, Ordering},
    Mutex, MutexGuard,
};
#[cfg(not(all(loom, test)))]
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Mutex, MutexGuard,
};

/// No slot: the end of a chain, or a future that has no seat.
const NONE: u32 = u32::MAX;

/// The seat of the future that waits alone, in no slot of the list.
const ALONE: u32 = u32::MAX - 1;

/// In [`Seats::moved`]: the future that waited alone got no seat, as the
/// driver no longer had its waker. Its task is woken, then: it sits down
/// like any other when it polls.
const UNSEATED: u32 = u32::MAX - 1;

/// In [`Seats::state`]: seats of the list are taken, this many (the other
/// bits). No seat's number has this bit, so a seat in the list never
/// compares equal to the state.
const LISTED: u32 = 1 << 31;

/// A list that held more slots than this gives its memory back when the
/// last future leaves.
const KEEP_SLOTS: usize = 64;

/// One waiting future's place in a socket's [`Seats`], or none.
pub(crate) struct Seat(u32);

impl Seat {
    pub(crate) const fn none() -> Self {
        Self(NONE)
    }

    /// `true` if the future waits: alone (or did when it last polled), or
    /// in a seat of the list.
    #[inline(always)]
    pub(crate) fn is_taken(&self) -> bool {
        self.0 != NONE
    }

    #[cfg(test)]
    fn is_alone(&self) -> bool {
        self.0 == ALONE
    }
}

/// The futures waiting on one socket.
pub(crate) struct Seats {
    /// The list, and the waker the driver gets for it. Made when a future
    /// first polls the socket.
    shared: OnceCell<(Arc<Shared>, Waker)>,
    /// Who waits: nobody ([`NONE`]), one future alone ([`ALONE`]), or
    /// [`LISTED`] and the number of seats taken in the list. A future may
    /// poll with its task's own waker when this is what its [`Seat`] says
    /// (no seat and nobody waits, or alone and still so): one comparison
    /// before every poll.
    state: Cell<u32>,
    /// The seat the future that waited alone was given when a second one
    /// came ([`UNSEATED`] if it got none), until that future has heard of
    /// it; [`NONE`] otherwise.
    moved: Cell<u32>,
    /// The list's wake-ups as counted before the poll that is under way,
    /// for [`sit`](Self::sit).
    before: Cell<u32>,
}

struct Shared {
    list: Mutex<List>,
    /// The list's wake-ups, counted (it wraps). Changed under the lock; a
    /// future reads it before it polls the socket, and again when it sits
    /// down.
    wakes: AtomicU32,
}

struct List {
    slots: Vec<Slot>,
    /// The seat taken longest ago, of those in the line.
    head: u32,
    tail: u32,
    /// The first slot that is free; they chain through `next`.
    free: u32,
    /// Seats taken, in the line or set aside.
    taken: u32,
    /// The count of `Shared::wakes` at the wake-up the head [`owes`]
    /// (Slot::owes), which names that wake-up in its [`Owed`].
    told: u32,
    /// The worker whose tasks wait here, to tell it of a wake-up given
    /// from another thread, and its id (0: none yet).
    owner: Option<Arc<WorkerShared>>,
    owner_uid: usize,
}

struct Slot {
    /// The waiting task; `None` in a free slot.
    waker: Option<Waker>,
    prev: u32,
    next: u32,
    /// The list woke this task and its future has not polled since.
    woken: bool,
    /// The list woke this task as the one that had waited longest, its
    /// future has not polled since, and the turn its task runs in has not
    /// ended: the worker holds an [`Owed`] for it. Only ever the head.
    owes: bool,
    /// Set aside, out of the line: woken, and its future did not look in
    /// its task's turn, so the wake-up went on to the next. It is seated
    /// again, at the back, when it polls.
    aside: bool,
}

/// A wake-up the list gave to the task that had waited longest, kept by
/// that task's worker until the turn in which the task runs has ended
/// (`Worker::wake_owed`): if its future has not looked by then, the
/// wake-up goes on to the next ([`pass_on`](Self::pass_on)).
pub(crate) struct Owed {
    list: Arc<Shared>,
    /// Which wake-up: the list's count at it.
    wake: u32,
}

impl Owed {
    /// The turn has ended. If the future the wake-up went to has not polled
    /// since, it is set aside and the next in line is woken, to look in its
    /// place.
    pub(crate) fn pass_on(self) {
        {
            let mut list = self.list.list();
            let head = list.head;
            if head == NONE || list.told != self.wake || !list.slots[head as usize].owes {
                // It looked, or left, or was woken again since (which has
                // an `Owed` of its own).
                return;
            }
            list.set_aside(head);
        }
        self.list.wake_first();
    }
}

impl Shared {
    fn list(&self) -> MutexGuard<'_, List> {
        // Nothing runs under the lock that can panic half-way through a
        // change of the list.
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wakes the task that has waited longest, if any waits, and tells its
    /// worker to look after the wake-up (see [`Owed`]).
    fn wake_first(self: &Arc<Self>) {
        let (waker, owed) = {
            let mut list = self.list();
            // Perhaps for a future that is polling the socket right now:
            // it finds the count changed when it sits down.
            let wakes = self.wakes.load(Ordering::Relaxed).wrapping_add(1);
            self.wakes.store(wakes, Ordering::Release);
            let head = list.head;
            if head == NONE {
                return;
            }
            let slot = &mut list.slots[head as usize];
            slot.woken = true;
            // Woken again before it looked: the wake-up it owes already is
            // the one that counts, with the turn that one is due in.
            let first = !std::mem::replace(&mut slot.owes, true);
            // The clone is the application's as well. Without it, its task is
            // not woken, and the wake-up goes on once the turn has ended.
            let waker = quietly(|| slot.waker.clone()).flatten();
            if first {
                list.told = wakes;
            }
            (waker, first.then_some((wakes, list.owner_uid)))
        };
        // Outside the lock: a waker is somebody else's code.
        if let Some(waker) = waker {
            crate::executor::wake(waker);
        }
        if let Some((wake, owner)) = owed {
            self.owe(wake, owner);
        }
    }

    /// Hands the worker `owner`, whose tasks wait here, the [`Owed`] of
    /// wake-up `wake`: on its own thread directly, from another one behind
    /// the task's wake-up in its injector.
    fn owe(self: &Arc<Self>, wake: u32, owner: usize) {
        let mut owed = Some(Owed {
            list: self.clone(),
            wake,
        });
        runtime::try_with_worker(|w| {
            if w.shared.uid == owner {
                if let Some(owed) = owed.take() {
                    w.wake_owed(owed);
                }
            }
        });
        let Some(owed) = owed else {
            return;
        };
        let owner = self.list().owner.clone();
        if let Some(owner) = owner {
            // A worker that has ended polls nothing any more.
            owner.inject(Inject::Owed(owed));
        }
    }
}

impl Wake for Shared {
    fn wake(self: Arc<Self>) {
        self.wake_first();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake_first();
    }
}

impl List {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            head: NONE,
            tail: NONE,
            free: NONE,
            taken: 0,
            told: 0,
            owner: None,
            owner_uid: 0,
        }
    }

    /// Seats `waker` behind everyone else, for a task of the worker of
    /// this thread.
    fn push(&mut self, waker: Waker) -> u32 {
        runtime::try_with_worker(|w| {
            if self.owner_uid != w.shared.uid {
                self.owner_uid = w.shared.uid;
                self.owner = Some(w.shared.clone());
            }
        });
        let slot = Slot {
            waker: Some(waker),
            prev: NONE,
            next: NONE,
            woken: false,
            owes: false,
            aside: false,
        };
        let at = if self.free == NONE {
            self.slots.push(slot);
            (self.slots.len() - 1) as u32
        } else {
            let at = self.free;
            self.free = self.slots[at as usize].next;
            self.slots[at as usize] = slot;
            at
        };
        self.taken += 1;
        self.link(at);
        at
    }

    /// Puts seat `at` at the back of the line.
    fn link(&mut self, at: u32) {
        let slot = &mut self.slots[at as usize];
        slot.prev = self.tail;
        slot.next = NONE;
        match self.tail {
            NONE => self.head = at,
            tail => self.slots[tail as usize].next = at,
        }
        self.tail = at;
    }

    /// Takes seat `at` out of the line.
    fn unlink(&mut self, at: u32) {
        let slot = &self.slots[at as usize];
        let (prev, next) = (slot.prev, slot.next);
        match prev {
            NONE => self.head = next,
            prev => self.slots[prev as usize].next = next,
        }
        match next {
            NONE => self.tail = prev,
            next => self.slots[next as usize].prev = prev,
        }
    }

    /// Seat `at` was woken and did not look: out of the line, with nothing
    /// owed, until its future polls again.
    fn set_aside(&mut self, at: u32) {
        self.unlink(at);
        let slot = &mut self.slots[at as usize];
        slot.woken = false;
        slot.owes = false;
        slot.aside = true;
    }

    /// Frees seat `at`. Its waker, and whether its task was woken and has
    /// not looked since.
    fn remove(&mut self, at: u32) -> (Option<Waker>, bool) {
        if !self.slots[at as usize].aside {
            self.unlink(at);
        }
        let slot = &mut self.slots[at as usize];
        let waker = slot.waker.take();
        // Set aside: its wake-up has gone on already.
        let woken = std::mem::take(&mut slot.woken);
        slot.owes = false;
        slot.aside = false;
        slot.next = self.free;
        self.free = at;
        self.taken -= 1;
        if self.taken == 0 && self.slots.len() > KEEP_SLOTS {
            // A crowd has left: its slots are not kept for the next one.
            self.slots = Vec::new();
            self.free = NONE;
        }
        (waker, woken)
    }
}

impl Seats {
    /// For a socket whose futures, when a poll finds nothing, always leave
    /// their waker with the socket's multishot operation in the driver (or
    /// are woken already). That is where a second future gets the first
    /// one's waker from when it comes (`Driver::leave_multi`), so that one
    /// future waiting alone, the usual case, keeps no copy of its own.
    /// Whatever else such a poll leaves the waker with has to keep every
    /// waker it is given until it wakes them (the buffer pool does), or be
    /// polled together with the driver (a balanced listener's inbox).
    /// Otherwise: [`listed`](Self::listed).
    pub(crate) const fn new() -> Self {
        Self {
            shared: OnceCell::new(),
            state: Cell::new(NONE),
            moved: Cell::new(NONE),
            before: Cell::new(0),
        }
    }

    /// For a socket whose futures may wait some other way (a listener
    /// `giong dev` handed over): none waits alone, each has a seat in the
    /// list.
    pub(crate) const fn listed() -> Self {
        let mut seats = Self::new();
        // A seat nobody leaves.
        seats.state = Cell::new(LISTED | 1);
        seats
    }

    /// For a socket that waits in the driver only: [`new`](Self::new) on
    /// Unix. The Windows driver cannot give a waker back, nor forget one
    /// when a wait is given up: there it gets the list's waker only, the
    /// same one whoever waits ([`listed`](Self::listed)).
    pub(crate) const fn of_a_socket() -> Self {
        if cfg!(unix) {
            Self::new()
        } else {
            Self::listed()
        }
    }

    /// `true` if the future of `seat` may poll the socket with its task's
    /// own waker: nobody else waits.
    #[inline(always)]
    pub(crate) fn may_wait_alone(&self, seat: &Seat) -> bool {
        seat.0 == self.state.get()
    }

    /// A poll with the task's own waker found nothing: the future waits
    /// alone, and the driver has that waker (the latest, if another task
    /// polled before).
    #[inline(always)]
    pub(crate) fn wait_alone(&self, seat: &mut Seat) {
        seat.0 = ALONE;
        self.state.set(ALONE);
    }

    /// A poll with the task's own waker was served, or the future that
    /// waits alone is dropped (then the driver is to forget its waker).
    #[inline(always)]
    pub(crate) fn served_alone(&self, seat: &mut Seat) {
        seat.0 = NONE;
        self.state.set(NONE);
    }

    /// `true` if one future waits alone: before another one polls, the
    /// driver is to give its waker back for
    /// [`seat_the_one_alone`](Self::seat_the_one_alone).
    pub(crate) fn one_waits_alone(&self) -> bool {
        self.state.get() == ALONE
    }

    /// Another future comes to wait: the one that waits alone gets the
    /// first seat of the list, with the waker the driver had for it. If it
    /// had none, the driver has woken its task: that future takes a seat
    /// when it polls, or leaves what it was woken for to the others when
    /// it is dropped.
    pub(crate) fn seat_the_one_alone(&self, from_driver: Option<KeptWaker>) {
        debug_assert!(self.one_waits_alone());
        self.moved.set(match from_driver {
            Some(waker) => {
                let mut list = self.shared().0.list();
                let at = list.push(waker.into_inner());
                // Something else may have woken its task already (another
                // thread that had its waker too), for what the newcomer's
                // poll does not take: if it is dropped before it looks, the
                // next one has to.
                list.slots[at as usize].woken = true;
                at
            }
            None => UNSEATED,
        });
        // The one future counts, seated or not, until it has heard of it.
        self.state.set(LISTED | 1);
    }

    /// The seat of a future that waited alone when it last polled, if it
    /// was given one in the list since. `true` if it was given none: its
    /// task was woken, for something it has not looked at yet.
    pub(crate) fn find(&self, seat: &mut Seat) -> bool {
        if seat.0 != ALONE {
            return false;
        }
        seat.0 = self.moved.replace(NONE);
        debug_assert!(
            seat.0 != NONE,
            "a future that waits alone is polled as such"
        );
        if seat.0 != UNSEATED {
            return false;
        }
        seat.0 = NONE;
        self.one_less();
        true
    }

    fn one_less(&self) {
        debug_assert!(self.state.get() > LISTED && self.state.get() < ALONE);
        self.state.set(match self.state.get() - 1 {
            LISTED => NONE,
            seats => seats,
        });
    }

    fn shared(&self) -> &(Arc<Shared>, Waker) {
        self.shared.get_or_init(|| {
            let shared = Arc::new(Shared {
                list: Mutex::new(List::new()),
                wakes: AtomicU32::new(0),
            });
            let waker = Waker::from(shared.clone());
            (shared, waker)
        })
    }

    /// The waker the socket is polled with: it wakes the task that has
    /// waited longest.
    pub(crate) fn waker(&self) -> &Waker {
        &self.shared().1
    }

    /// `true` if no future waits.
    pub(crate) fn is_empty(&self) -> bool {
        self.state.get() == NONE
    }

    /// Before a poll with the list's waker: notes the list's wake-ups so
    /// far, for [`sit`](Self::sit).
    pub(crate) fn look(&self) {
        self.before
            .set(self.shared().0.wakes.load(Ordering::Acquire));
    }

    /// A poll found nothing: the future waits, in the seat it has or at
    /// the back, and `waker` is who to wake for it. If the list was woken
    /// since [`look`](Self::look), the poll may have looked too early: a
    /// future that had no seat yet is woken here, to look again, and one
    /// that had still owes its wake-up to the next if it is dropped before
    /// it does.
    pub(crate) fn sit(&self, seat: &mut Seat, waker: &Waker) {
        let shared = &self.shared().0;
        let mut list = shared.list();
        let woken_since = shared.wakes.load(Ordering::Acquire) != self.before.get();
        if !seat.is_taken() {
            seat.0 = list.push(kept_waker(waker));
            debug_assert!(seat.0 < LISTED);
            // Never while one waits alone: it is given a seat first.
            self.state.set(match self.state.get() {
                NONE => LISTED | 1,
                seats => seats + 1,
            });
            if woken_since {
                list.slots[seat.0 as usize].woken = true;
                drop(list);
                waker.wake_by_ref();
            }
            return;
        }
        if list.slots[seat.0 as usize].aside {
            // It did not look when it was woken and the wake-up went on:
            // behind the others now, as one that comes to wait.
            list.link(seat.0);
            let slot = &mut list.slots[seat.0 as usize];
            slot.aside = false;
            slot.woken = woken_since;
            if !slot
                .waker
                .as_ref()
                .is_some_and(|old| wakes_same(old, waker))
            {
                let old = slot.waker.replace(kept_waker(waker));
                drop(list);
                drop_quietly(old);
            } else {
                drop(list);
            }
            if woken_since {
                waker.wake_by_ref();
            }
            return;
        }
        let slot = &mut list.slots[seat.0 as usize];
        if !woken_since {
            // It looked, and goes on waiting: no wake-up is owed to anyone.
            slot.woken = false;
            slot.owes = false;
        }
        let old = match &slot.waker {
            Some(old) if wakes_same(old, waker) => return,
            _ => slot.waker.replace(kept_waker(waker)),
        };
        let woken = slot.woken;
        drop(list);
        // Polled by another task than before, whose waker is not this one's to
        // panic for. If the list woke that task in the meantime, this one
        // looks in its place.
        drop_quietly(old);
        if woken {
            waker.wake_by_ref();
        }
    }

    /// Frees `seat` if it is taken. `true` if its task was woken and the
    /// future has not polled since.
    fn rise(&self, seat: &mut Seat) -> bool {
        if !seat.is_taken() {
            return false;
        }
        let at = std::mem::replace(&mut seat.0, NONE);
        let (waker, woken) = self.shared().0.list().remove(at);
        self.one_less();
        // Whoever calls this has a wake-up to pass on, or what it was served:
        // neither may go with a panic of the waker.
        drop_quietly(waker);
        woken
    }

    /// A poll with the list's waker was served: the future no longer
    /// waits, and the task that has waited longest looks at what else there
    /// is. `true` if the future had a seat and nobody waits any more.
    pub(crate) fn served(&self, seat: &mut Seat) -> bool {
        let seated = seat.is_taken();
        self.rise(seat);
        if !self.is_empty() {
            self.shared().0.wake_first();
            return false;
        }
        seated
    }

    /// The future is dropped. A wake-up it got and did not look at goes to
    /// the task that has waited longest: one the list gave it in its seat,
    /// or, `unseated` (see [`find`](Self::find)), the one it was woken
    /// with while it waited alone. `true` if it waited and nobody waits any
    /// more.
    pub(crate) fn given_up(&self, seat: &mut Seat, unseated: bool) -> bool {
        if !seat.is_taken() && !unseated {
            return false;
        }
        let woken = self.rise(seat) || unseated;
        if self.is_empty() {
            return true;
        }
        if woken {
            self.shared().0.wake_first();
        }
        false
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A waker that counts its wake-ups.
    struct Counted(AtomicUsize);

    impl Wake for Counted {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A task and its waker. The waker is a clone, as the ones the list
    /// keeps are: `will_wake` takes a waker made from an `Arc` and a clone
    /// of it for the same only where the compiler merged the two tables
    /// they point to, which Miri does not.
    fn task() -> (Arc<Counted>, Waker) {
        let counted = Arc::new(Counted(AtomicUsize::new(0)));
        (counted.clone(), Waker::from(counted).clone())
    }

    fn woken(tasks: &[(Arc<Counted>, Waker)]) -> Vec<usize> {
        tasks
            .iter()
            .map(|(counted, _)| counted.0.load(Ordering::Relaxed))
            .collect()
    }

    #[test]
    fn the_list_wakes_the_task_that_has_waited_longest_and_it_stays_seated() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..3).map(|_| task()).collect();
        let mut held: Vec<_> = (0..3).map(|_| Seat::none()).collect();
        // Woken with nobody seated: nothing happens.
        seats.waker().wake_by_ref();
        for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
            seats.look();
            seats.sit(seat, waker);
        }
        seats.waker().wake_by_ref();
        seats.waker().wake_by_ref();
        // The first is woken each time: a wake-up takes no seat away.
        assert_eq!(woken(&tasks), [2, 0, 0]);
        // It is served: the next one is woken for what else there may be.
        seats.served(&mut held[0]);
        assert_eq!(woken(&tasks), [2, 1, 0]);
        // That one looks, finds nothing and waits on, in its seat.
        seats.look();
        seats.sit(&mut held[1], &tasks[1].1);
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [2, 2, 0]);
        assert!(!seats.is_empty());
    }

    #[test]
    fn a_future_dropped_after_its_wake_up_passes_it_on() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..3).map(|_| task()).collect();
        let mut held: Vec<_> = (0..3).map(|_| Seat::none()).collect();
        for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
            seats.look();
            seats.sit(seat, waker);
        }
        // Not woken: it leaves, from the middle, and nobody is disturbed.
        assert!(!seats.given_up(&mut held[1], false));
        assert_eq!(woken(&tasks), [0, 0, 0]);
        // Woken, and dropped before it polled: the wake-up goes on.
        seats.waker().wake_by_ref();
        assert!(!seats.given_up(&mut held[0], false));
        assert_eq!(woken(&tasks), [1, 0, 1]);
        // The last one leaves: the caller is told nobody waits.
        assert!(seats.given_up(&mut held[2], false));
        assert!(seats.is_empty());
        // A seat that is not taken can be given up any number of times.
        assert!(!seats.given_up(&mut held[2], false));
    }

    /// The wake-up the list gave last, as the worker holds it until the
    /// turn of the task that got it has ended.
    fn owed(seats: &Seats) -> Owed {
        let list = seats.shared().0.clone();
        let wake = list.list().told;
        Owed { list, wake }
    }

    /// The seats in line, first to last, and how many are set aside; checks
    /// that the list is whole.
    fn line(seats: &Seats) -> (Vec<u32>, usize) {
        let list = seats.shared().0.list();
        let mut line = Vec::new();
        let (mut at, mut prev) = (list.head, NONE);
        while at != NONE {
            let slot = &list.slots[at as usize];
            assert!(slot.waker.is_some() && !slot.aside, "a seat in line");
            assert_eq!(slot.prev, prev);
            assert!(!slot.owes || at == list.head, "only the first owes");
            assert!(!slot.owes || slot.woken);
            line.push(at);
            (prev, at) = (at, slot.next);
        }
        assert_eq!(list.tail, prev);
        let aside = list.slots.iter().filter(|s| s.aside).count();
        for slot in list.slots.iter().filter(|s| s.aside) {
            assert!(slot.waker.is_some() && !slot.woken && !slot.owes);
        }
        let taken = list.slots.iter().filter(|s| s.waker.is_some()).count();
        assert_eq!(taken, line.len() + aside);
        assert_eq!(taken, list.taken as usize);
        (line, aside)
    }

    #[test]
    fn a_wake_up_not_looked_at_when_its_turn_has_ended_goes_to_the_next() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..3).map(|_| task()).collect();
        let mut held: Vec<_> = (0..3).map(|_| Seat::none()).collect();
        for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
            seats.look();
            seats.sit(seat, waker);
        }
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [1, 0, 0]);
        // The first one's task ran and its future did not poll (it is kept
        // while the task does something else): the next one looks instead,
        // and the first is out of the line.
        owed(&seats).pass_on();
        assert_eq!(woken(&tasks), [1, 1, 0]);
        assert_eq!(line(&seats), (vec![held[1].0, held[2].0], 1));
        // What comes now is the second one's, which waits longest of those
        // in line. It does not look either, nor does the third.
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [1, 2, 0]);
        owed(&seats).pass_on();
        assert_eq!(woken(&tasks), [1, 2, 1]);
        owed(&seats).pass_on();
        // Everyone has been told and nobody is in line: nobody to wake.
        assert_eq!(line(&seats), (vec![], 3));
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [1, 2, 1]);
        assert!(!seats.is_empty());
        // The third polls at last, finds nothing and waits: at the back of
        // the line, which is the front now.
        seats.look();
        seats.sit(&mut held[2], &tasks[2].1);
        assert_eq!(line(&seats), (vec![held[2].0], 2));
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [1, 2, 2]);
        // The first polls and is served: the one in line looks at what
        // else there is.
        assert!(!seats.served(&mut held[0]));
        assert_eq!(woken(&tasks), [1, 2, 3]);
        // The second is dropped: its wake-up went on long ago.
        assert!(!seats.given_up(&mut held[1], false));
        assert_eq!(woken(&tasks), [1, 2, 3]);
        assert_eq!(line(&seats), (vec![held[2].0], 0));
        assert!(seats.served(&mut held[2]));
        assert!(seats.is_empty());
    }

    #[test]
    fn a_future_that_looked_in_its_turn_keeps_its_place() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut held: Vec<_> = (0..2).map(|_| Seat::none()).collect();
        for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
            seats.look();
            seats.sit(seat, waker);
        }
        seats.waker().wake_by_ref();
        let first = owed(&seats);
        // It polls, finds nothing (a wake-up for nothing, or another took
        // it) and waits on: the end of the turn changes nothing.
        seats.look();
        seats.sit(&mut held[0], &tasks[0].1);
        first.pass_on();
        assert_eq!(woken(&tasks), [1, 0]);
        assert_eq!(line(&seats), (vec![held[0].0, held[1].0], 0));
        // Woken again, and the turn of the first wake-up ends once more
        // (the worker held two for it): that one is settled.
        seats.waker().wake_by_ref();
        let second = owed(&seats);
        Owed {
            list: seats.shared().0.clone(),
            wake: second.wake.wrapping_sub(1),
        }
        .pass_on();
        assert_eq!(woken(&tasks), [2, 0]);
        assert_eq!(line(&seats), (vec![held[0].0, held[1].0], 0));
        // Woken a third time before it looks: still due with the second.
        seats.waker().wake_by_ref();
        assert_eq!(owed(&seats).wake, second.wake);
        second.pass_on();
        assert_eq!(woken(&tasks), [3, 1]);
        assert_eq!(line(&seats), (vec![held[1].0], 1));
        // Twice is once.
        Owed {
            list: seats.shared().0.clone(),
            wake: owed(&seats).wake.wrapping_sub(1),
        }
        .pass_on();
        assert_eq!(line(&seats), (vec![held[1].0], 1));
    }

    #[test]
    fn a_future_set_aside_sits_down_again_like_one_that_comes_to_wait() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..3).map(|_| task()).collect();
        let mut held: Vec<_> = (0..2).map(|_| Seat::none()).collect();
        for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
            seats.look();
            seats.sit(seat, waker);
        }
        seats.waker().wake_by_ref();
        owed(&seats).pass_on();
        assert_eq!(woken(&tasks), [1, 1, 0]);
        // Polled by another task than before, and the list is woken while
        // it polls: that task is woken, to look again, and nobody else.
        seats.look();
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [1, 2, 0]);
        seats.sit(&mut held[0], &tasks[2].1);
        assert_eq!(woken(&tasks), [1, 2, 1]);
        assert_eq!(line(&seats), (vec![held[1].0, held[0].0], 0));
        // Dropped before it does: what it was woken for is the next one's.
        assert!(!seats.given_up(&mut held[0], false));
        assert_eq!(woken(&tasks), [1, 3, 1]);
        assert!(seats.given_up(&mut held[1], false));
    }

    #[test]
    fn seats_set_aside_keep_their_slots_while_a_crowd_leaves() {
        let seats = Seats::new();
        let (_, waker) = task();
        let mut crowd: Vec<_> = (0..KEEP_SLOTS + 2).map(|_| Seat::none()).collect();
        for seat in &mut crowd {
            seats.look();
            seats.sit(seat, &waker);
        }
        // The first two do not look.
        seats.waker().wake_by_ref();
        owed(&seats).pass_on();
        owed(&seats).pass_on();
        // Everyone in line leaves: the two set aside still have their
        // slots, and their numbers.
        for seat in &mut crowd[2..] {
            seats.given_up(seat, false);
        }
        assert_eq!(line(&seats), (vec![], 2));
        seats.look();
        seats.sit(&mut crowd[1], &waker);
        assert_eq!(line(&seats), (vec![crowd[1].0], 1));
        assert!(!seats.given_up(&mut crowd[0], false));
        assert!(seats.given_up(&mut crowd[1], false));
        assert_eq!(seats.shared().0.list().slots.len(), 0);
    }

    #[test]
    fn the_line_stays_whole_whatever_its_futures_do() {
        // Futures that sit down, look, are served and dropped, wake-ups,
        // and ends of turns (the latest wake-up's, or an old one's), in any
        // order: the list's links, its count and the flags of each seat
        // are checked after every step, and nobody is woken who has no
        // seat.
        const FUTURES: usize = 12;
        let steps = if cfg!(miri) { 2_000 } else { 200_000 };
        let seats = Seats::new();
        let tasks: Vec<_> = (0..FUTURES).map(|_| task()).collect();
        let mut held: Vec<_> = (0..FUTURES).map(|_| Seat::none()).collect();
        let mut old = None;
        let mut random = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };
        for step in 0..steps {
            let i = (next() % FUTURES as u64) as usize;
            match next() % 8 {
                0 | 1 => {
                    seats.look();
                    seats.sit(&mut held[i], &tasks[i].1);
                }
                2 => {
                    seats.served(&mut held[i]);
                }
                3 => {
                    seats.given_up(&mut held[i], false);
                }
                4 | 5 => {
                    let before = woken(&tasks);
                    seats.waker().wake_by_ref();
                    for (j, (was, is)) in before.iter().zip(woken(&tasks)).enumerate() {
                        assert!(was == &is || held[j].is_taken(), "step {step}");
                    }
                }
                6 => owed(&seats).pass_on(),
                _ => {
                    if let Some(wake) = old.replace(owed(&seats).wake) {
                        Owed {
                            list: seats.shared().0.clone(),
                            wake,
                        }
                        .pass_on();
                    }
                }
            }
            let (line, aside) = line(&seats);
            let taken = held.iter().filter(|s| s.is_taken()).count();
            assert_eq!(line.len() + aside, taken, "step {step}");
            assert_eq!(seats.is_empty(), taken == 0, "step {step}");
        }
    }

    #[test]
    fn a_wake_up_from_another_thread_that_is_not_looked_at_goes_to_the_next() {
        // A listener that shares connections between workers, a shared UDP
        // port on Windows: the list is woken from another thread, which
        // cannot tell the worker directly whose wake-up to look after.
        use std::future::poll_fn;
        use std::rc::Rc;
        use std::sync::atomic::AtomicBool;
        use std::task::Poll;
        use std::time::Duration;
        crate::block_on(async {
            let seats = Rc::new(Seats::new());
            let arrived = Arc::new(AtomicBool::new(false));
            // The first sits down and never polls its wait again.
            let first = {
                let seats = seats.clone();
                crate::spawn(async move {
                    let mut seat = Seat::none();
                    seats.look();
                    poll_fn(|cx| {
                        if !seat.is_taken() {
                            seats.sit(&mut seat, cx.waker());
                        }
                        Poll::<()>::Pending
                    })
                    .await;
                })
            };
            let second = {
                let (seats, arrived) = (seats.clone(), arrived.clone());
                crate::spawn(async move {
                    let mut seat = Seat::none();
                    poll_fn(|cx| {
                        seats.look();
                        if arrived.load(Ordering::SeqCst) {
                            seats.served(&mut seat);
                            return Poll::Ready(());
                        }
                        seats.sit(&mut seat, cx.waker());
                        Poll::Pending
                    })
                    .await;
                })
            };
            crate::time::sleep(Duration::from_millis(20)).await;
            let list = seats.waker().clone();
            std::thread::spawn(move || {
                arrived.store(true, Ordering::SeqCst);
                list.wake();
            })
            .join()
            .unwrap();
            crate::time::timeout(Duration::from_secs(5), second)
                .await
                .expect("the second future was not woken for what the first did not look at")
                .unwrap();
            drop(first);
        });
    }

    #[test]
    fn a_seat_follows_its_future_to_another_task() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut seat = Seat::none();
        seats.look();
        seats.sit(&mut seat, &tasks[0].1);
        seats.look();
        seats.sit(&mut seat, &tasks[1].1);
        assert_eq!(seats.state.get(), LISTED | 1);
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [0, 1]);
        // Each waker is held once: by the test.
        seats.served(&mut seat);
        assert_eq!(Arc::strong_count(&tasks[0].0), 2);
        assert_eq!(Arc::strong_count(&tasks[1].0), 2);
    }

    #[test]
    fn a_wake_up_between_a_poll_and_its_seat_is_not_lost() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut held: Vec<_> = (0..2).map(|_| Seat::none()).collect();
        // The poll found nothing; then something came, and woke the list
        // with nobody seated.
        seats.look();
        seats.waker().wake_by_ref();
        seats.sit(&mut held[0], &tasks[0].1);
        assert_eq!(woken(&tasks), [1, 0]);
        // An old wake-up is not taken for a new one.
        seats.look();
        seats.sit(&mut held[1], &tasks[1].1);
        assert_eq!(woken(&tasks), [1, 0]);
    }

    #[test]
    fn a_wake_up_during_the_poll_of_a_seated_future_is_still_owed() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut held: Vec<_> = (0..2).map(|_| Seat::none()).collect();
        for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
            seats.look();
            seats.sit(seat, waker);
        }
        // The first polls again, finds nothing, and the list is woken
        // before it is back in its seat: its task is woken, and if the
        // future is dropped instead of polled, the next one is.
        seats.look();
        seats.waker().wake_by_ref();
        seats.sit(&mut held[0], &tasks[0].1);
        assert_eq!(woken(&tasks), [1, 0]);
        assert!(!seats.given_up(&mut held[0], false));
        assert_eq!(woken(&tasks), [1, 1]);
        // Woken, it looked and found nothing: nothing is owed after that.
        seats.look();
        seats.sit(&mut held[1], &tasks[1].1);
        let (_, third) = task();
        let mut seat = Seat::none();
        seats.look();
        seats.sit(&mut seat, &third);
        assert!(!seats.given_up(&mut held[1], false));
        assert_eq!(woken(&tasks), [1, 1]);
    }

    #[test]
    fn one_future_waits_alone_without_the_list() {
        let seats = Seats::new();
        let mut seat = Seat::none();
        assert!(seats.may_wait_alone(&seat));
        seats.wait_alone(&mut seat);
        assert!(seat.is_alone() && !seats.is_empty());
        // Polled again, by its task or by another: nothing changes here.
        assert!(seats.may_wait_alone(&seat));
        seats.wait_alone(&mut seat);
        assert!(seats.may_wait_alone(&seat));
        // Another future may not wait alone beside it.
        assert!(!seats.may_wait_alone(&Seat::none()));
        seats.served_alone(&mut seat);
        assert!(seats.is_empty() && !seat.is_taken());
        // Served at once: nothing changes either.
        seats.served_alone(&mut seat);
        assert!(seats.may_wait_alone(&seat));
        assert!(seats.shared.get().is_none(), "no list was made");
    }

    #[test]
    fn on_a_socket_that_is_listed_no_future_waits_alone() {
        let seats = Seats::listed();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut held: Vec<_> = (0..2).map(|_| Seat::none()).collect();
        for round in 1..=2 {
            assert!(!seats.may_wait_alone(&held[0]) && !seats.one_waits_alone());
            for (seat, (_, waker)) in held.iter_mut().zip(&tasks) {
                assert!(!seats.find(seat));
                seats.look();
                seats.sit(seat, waker);
                assert!(!seats.may_wait_alone(seat));
            }
            seats.waker().wake_by_ref();
            assert_eq!(woken(&tasks), [round, round - 1]);
            // Served or dropped, the last one too: the list stays.
            assert!(!seats.served(&mut held[0]));
            assert_eq!(woken(&tasks), [round, round]);
            assert!(!seats.given_up(&mut held[1], false));
            assert!(!seats.is_empty());
        }
        assert_eq!(Arc::strong_count(&tasks[0].0), 2);
    }

    #[test]
    fn the_future_that_waited_alone_gets_the_first_seat_when_a_second_comes() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut first = Seat::none();
        let mut second = Seat::none();
        seats.wait_alone(&mut first);
        // The second one's poll: the driver gives the first one's waker
        // back.
        assert!(!seats.may_wait_alone(&second));
        assert!(seats.one_waits_alone());
        seats.seat_the_one_alone(Some(KeptWaker::new(&tasks[0].1)));
        assert!(!seats.one_waits_alone());
        assert!(!seats.find(&mut second));
        seats.look();
        seats.sit(&mut second, &tasks[1].1);
        // The first has the seat in front, before it has heard of it.
        seats.waker().wake_by_ref();
        assert_eq!(woken(&tasks), [1, 0]);
        // Its next poll is one with the list's waker, in that seat.
        assert!(!seats.may_wait_alone(&first));
        assert!(!seats.find(&mut first));
        assert!(!first.is_alone());
        assert!(!seats.served(&mut first));
        assert_eq!(woken(&tasks), [1, 1]);
        // The last one leaves: the next future waits alone again.
        assert!(seats.served(&mut second));
        assert!(seats.may_wait_alone(&Seat::none()));
    }

    #[test]
    fn a_future_that_waited_alone_and_is_dropped_leaves_its_seat_in_the_list() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..2).map(|_| task()).collect();
        let mut first = Seat::none();
        let mut second = Seat::none();
        seats.wait_alone(&mut first);
        seats.seat_the_one_alone(Some(KeptWaker::new(&tasks[0].1)));
        seats.look();
        seats.sit(&mut second, &tasks[1].1);
        // Dropped without another poll. Its task may have been woken
        // before the second one came: the second looks.
        let unseated = seats.find(&mut first);
        assert!(!unseated);
        assert!(!seats.given_up(&mut first, unseated));
        assert_eq!(woken(&tasks), [0, 1]);
        assert_eq!(Arc::strong_count(&tasks[0].0), 2);
        assert!(seats.given_up(&mut second, false));
    }

    #[test]
    fn a_lone_future_the_driver_has_woken_gets_no_seat_and_counts_until_it_looks() {
        let seats = Seats::new();
        let tasks: Vec<_> = (0..3).map(|_| task()).collect();
        let mut first = Seat::none();
        let mut second = Seat::none();
        // Its task is woken, so the driver has no waker to give back.
        seats.wait_alone(&mut first);
        seats.seat_the_one_alone(None);
        // Nobody may wait alone before it has heard of it, even when the
        // second is served at once and leaves.
        assert!(!seats.find(&mut second));
        assert!(!seats.served(&mut second));
        assert!(!seats.may_wait_alone(&first));
        assert!(!seats.may_wait_alone(&Seat::none()));
        // It polls: it has no seat, and sits down at the back like any
        // other.
        assert!(seats.find(&mut first));
        assert!(!first.is_taken() && seats.is_empty());
        seats.look();
        seats.sit(&mut first, &tasks[0].1);
        assert!(seats.served(&mut first));

        // Or it is dropped: what it was woken for is left to the others.
        seats.wait_alone(&mut first);
        seats.seat_the_one_alone(None);
        seats.look();
        seats.sit(&mut second, &tasks[1].1);
        let unseated = seats.find(&mut first);
        assert!(unseated);
        assert!(!seats.given_up(&mut first, unseated));
        assert_eq!(woken(&tasks), [0, 1, 0]);
        assert!(seats.given_up(&mut second, false));
        // Dropped as the last one: the driver is to forget the list.
        seats.wait_alone(&mut first);
        seats.seat_the_one_alone(None);
        let unseated = seats.find(&mut first);
        assert!(seats.given_up(&mut first, unseated));
        assert!(seats.may_wait_alone(&Seat::none()));
    }

    #[test]
    fn seats_are_used_again_and_a_crowds_slots_are_given_back() {
        let seats = Seats::new();
        let (_, waker) = task();
        let mut held: Vec<_> = (0..4).map(|_| Seat::none()).collect();
        for seat in &mut held {
            seats.look();
            seats.sit(seat, &waker);
        }
        // Waves of futures that come and go while others stay.
        for _ in 0..1_000 {
            seats.given_up(&mut held[1], false);
            seats.given_up(&mut held[2], false);
            seats.look();
            seats.sit(&mut held[2], &waker);
            seats.look();
            seats.sit(&mut held[1], &waker);
        }
        let slots = || seats.shared().0.list().slots.len();
        assert_eq!(slots(), 4);
        for seat in &mut held {
            seats.given_up(seat, false);
        }
        assert_eq!(slots(), 4, "a few slots are kept");
        let mut crowd: Vec<_> = (0..KEEP_SLOTS + 1).map(|_| Seat::none()).collect();
        for seat in &mut crowd {
            seats.look();
            seats.sit(seat, &waker);
        }
        // Oldest first, as timeouts end.
        for seat in &mut crowd {
            seats.given_up(seat, false);
        }
        assert_eq!(slots(), 0);
        assert_eq!(seats.shared().0.list().slots.capacity(), 0);
    }
}

#[cfg(all(test, loom))]
mod models {
    //! A lost wake-up leaves `block_on` waiting for ever, which loom reports
    //! as a deadlock.

    use super::*;
    use loom::future::block_on;
    use loom::sync::atomic::AtomicBool;
    use loom::thread;
    use std::future::poll_fn;
    use std::task::Poll;

    /// One future polls a socket that has nothing, and sits down; another
    /// thread puts something there and wakes the list, at any point of
    /// that.
    #[test]
    fn a_wake_up_from_another_thread_reaches_the_future_that_is_sitting_down() {
        loom::model(|| {
            let seats = Seats::new();
            let arrived = loom::sync::Arc::new(AtomicBool::new(false));
            let (there, list) = (arrived.clone(), seats.waker().clone());
            let t = thread::spawn(move || {
                there.store(true, Ordering::SeqCst);
                list.wake();
            });
            let mut seat = Seat::none();
            block_on(poll_fn(|cx| {
                seats.look();
                if arrived.load(Ordering::SeqCst) {
                    seats.served(&mut seat);
                    return Poll::Ready(());
                }
                seats.sit(&mut seat, cx.waker());
                Poll::Pending
            }));
            t.join().unwrap();
            assert!(seats.is_empty());
        });
    }

    /// Two futures wait. Something arrives from another thread while the
    /// first polls for a reason of its own, finds nothing yet, and is then
    /// dropped: the second has to be woken, wherever the wake-up fell.
    #[test]
    fn a_wake_up_from_another_thread_reaches_whoever_still_waits() {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        loom::model(|| {
            let seats = Seats::new();
            let arrived = loom::sync::Arc::new(AtomicBool::new(false));
            let flags: Vec<_> = (0..2)
                .map(|_| Arc::new(Flag(AtomicBool::new(false))))
                .collect();
            let wakers: Vec<_> = flags.iter().map(|f| Waker::from(f.clone())).collect();
            let mut first = Seat::none();
            let mut second = Seat::none();
            seats.look();
            seats.sit(&mut first, &wakers[0]);
            seats.look();
            seats.sit(&mut second, &wakers[1]);
            let (there, list) = (arrived.clone(), seats.waker().clone());
            let t = thread::spawn(move || {
                there.store(true, Ordering::SeqCst);
                list.wake();
            });
            seats.look();
            if arrived.load(Ordering::SeqCst) {
                seats.served(&mut first);
            } else {
                seats.sit(&mut first, &wakers[0]);
                seats.given_up(&mut first, false);
            }
            t.join().unwrap();
            assert!(flags[1].0.load(Ordering::SeqCst), "nobody looks");
            assert!(seats.given_up(&mut second, false));
        });
    }

    /// Two futures wait. The first was woken and its task's turn has ended
    /// without a poll, so its worker passes the wake-up on, while another
    /// thread wakes the list for something else: the second is woken
    /// wherever that falls, and the first sits down again when it polls.
    #[test]
    fn a_wake_up_passed_on_while_another_thread_wakes_the_list_reaches_the_next() {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        loom::model(|| {
            let seats = Seats::new();
            let flags: Vec<_> = (0..2)
                .map(|_| Arc::new(Flag(AtomicBool::new(false))))
                .collect();
            let wakers: Vec<_> = flags.iter().map(|f| Waker::from(f.clone())).collect();
            let mut first = Seat::none();
            let mut second = Seat::none();
            seats.look();
            seats.sit(&mut first, &wakers[0]);
            seats.look();
            seats.sit(&mut second, &wakers[1]);
            seats.waker().wake_by_ref();
            let list = seats.shared().0.clone();
            let wake = list.list().told;
            let owed = Owed { list, wake };
            let list = seats.waker().clone();
            let t = thread::spawn(move || list.wake());
            owed.pass_on();
            t.join().unwrap();
            assert!(flags[1].0.load(Ordering::SeqCst), "nobody looks");
            seats.look();
            seats.sit(&mut first, &wakers[0]);
            assert!(!seats.served(&mut second));
            assert!(seats.given_up(&mut first, false));
        });
    }
}
