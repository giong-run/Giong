//! The wait guard ([`Builder::wait_guard`](crate::Builder::wait_guard)): a
//! thread that looks at the tasks waiting in `giong::sync` and reports the
//! waits that do not end, with the reason.
//!
//! The reason that is hardest to see from outside is a *futurelock*: a lock
//! (or the free slot of a bounded channel) was handed to a future that its
//! task keeps but no longer polls, such as the `&mut` arm of a `select!`
//! whose other arm is running. The lock is then held by a future that will
//! not look, and everybody behind it waits, often the task itself. No
//! thread is blocked and no task computes, so the hang guard sees nothing.
//!
//! # What it costs
//!
//! Without a guard in the process, [`on`] is one relaxed load, read only
//! where a future starts or stops waiting: taking and releasing a lock that
//! nobody waits for does not look at it. With one, each wait enters itself
//! in [`REGISTRY`] and leaves it again.
//!
//! # What the registry may point to
//!
//! The nodes of waiting futures, and nothing else: a future's memory stays
//! as it is until the future is dropped, also when it is leaked, because it
//! is pinned. The lock it waits for is only borrowed, and can go while a
//! leaked future still names it, so what the guard has to know of a lock
//! (who took it last) is copied into the registry. A leaked future's own
//! entry stays for good, and with it what it says of the address of its
//! lock.
//!
//! # Who holds a mutex
//!
//! A mutex keeps the [`Tag`](tag) of the task that took it last, where it
//! kept the thread before (it spins only for a lock held on another
//! thread). Without a guard the tag names the worker alone; with one, the
//! worker sets it before every poll.
//!
//! A task that queues can read the tag of the task that had the mutex
//! before: it was given back, taken again at once on another thread, and that
//! thread was stopped before its next instruction, which writes the new tag.
//! Clearing the tag when a mutex is given back would cost every mutex, with
//! or without a guard. So the guard wakes each wait once, early, which makes
//! its future read the tag again, and only then says that a task waits for
//! itself.

use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::Waker;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::Location;
use crate::companion::kept_waker;
use crate::error::Code;
use crate::runtime::{self, RuntimeShared};

/// The shortest threshold the guard takes.
pub(crate) const MIN_AFTER: Duration = Duration::from_millis(20);
/// The longest threshold it takes.
pub(crate) const MAX_AFTER: Duration = Duration::from_secs(600);
/// How many reports [`Handle::stuck_waits`](crate::Handle::stuck_waits) keeps.
const KEEP: usize = 32;
/// Turns of its event loop after which a worker has surely polled a task
/// that was woken before them.
const TURNS: u64 = 3;
/// How long the guard waits for a worker to say which task a tag names: all
/// of it only when the worker is held up.
const ANSWER: Duration = Duration::from_secs(1);

// ------------------------------------------------------------------ tags

/// The bits of a tag that name the task; the others name its worker.
const TASK_BITS: u32 = if usize::BITS == 64 { 40 } else { 24 };
const TASK_MASK: usize = (1 << TASK_BITS) - 1;
/// In a lock's tag: it may be held by another task than the one that took
/// it (its guard owns the lock, and can be given away).
const MAY_MOVE: usize = 1;
/// The task part of a tag when the worker does not say which task it polls.
/// It has [`MAY_MOVE`], so nothing certain is concluded from it.
const NO_TASK: usize = TASK_MASK;
/// The tag of a thread that is no worker's: all of them have this one.
const NO_WORKER: usize = NO_TASK;
/// The owner, in the registry, of a lock that nobody is known to have.
const UNKNOWN: usize = 0;

thread_local! {
    /// Who takes a lock on this thread now.
    static TAG: Cell<usize> = const { Cell::new(NO_WORKER) };
}

/// A number for the worker on this thread and, under a wait guard, the task
/// it polls; [`NO_WORKER`] outside a worker.
#[inline]
pub(crate) fn tag() -> usize {
    TAG.with(Cell::get)
}

/// Whether a lock taken under tag `owner` may be held on another thread
/// than the one `me` was read on, so that it can come free while this one
/// looks.
#[inline]
pub(crate) fn elsewhere(owner: usize, me: usize) -> bool {
    (owner ^ me) >> TASK_BITS != 0 || me == NO_WORKER
}

fn worker_part(uid: usize) -> usize {
    uid << TASK_BITS
}

/// The worker `uid` starts on this thread, or has ended (0).
pub(crate) fn set_worker(uid: usize) {
    // For 0 this is `NO_WORKER`.
    let tag = worker_part(uid) | NO_TASK;
    let _ = TAG.try_with(|t| t.set(tag));
}

/// Task `task` (its number on the worker, 0 for the main future) of the
/// worker on this thread is polled next.
pub(crate) fn set_task(task: u64) {
    TAG.with(|t| t.set(t.get() & !TASK_MASK | task_part(task)));
}

/// The worker on this thread runs code that belongs to no task.
#[cold]
pub(crate) fn no_task() {
    TAG.with(|t| t.set(t.get() | NO_TASK));
}

fn task_part(task: u64) -> usize {
    ((task as usize) << 1) & TASK_MASK
}

/// Whether `tag` names task `task` of its worker.
pub(crate) fn names(tag: usize, task: u64) -> bool {
    tag & TASK_MASK & !MAY_MOVE == task_part(task)
}

/// The tag of a lock whose guard owns it, taken under `tag`.
#[inline]
pub(crate) fn may_move(tag: usize) -> usize {
    tag | MAY_MOVE
}

/// Whether the task `tag` names has the lock for certain.
fn certain(tag: usize) -> bool {
    tag != UNKNOWN && tag & MAY_MOVE == 0
}

/// Whether locks taken under `a` and `b` were taken by one task.
fn same_task(a: usize, b: usize) -> bool {
    let known = |tag| tag != UNKNOWN && tag & TASK_MASK != NO_TASK;
    known(a) && known(b) && (a ^ b) & !MAY_MOVE == 0
}

// -------------------------------------------------------------- registry

/// Guards running in the process, plus waits in [`REGISTRY`]: a wait that
/// was entered finds this above zero when it leaves, whatever became of the
/// guard meanwhile.
static WATCHED: AtomicUsize = AtomicUsize::new(0);

/// Whether waits are entered in the registry.
#[inline(always)]
pub(crate) fn on() -> bool {
    WATCHED.load(Ordering::Relaxed) != 0
}

/// What a stuck wait waits for: see [`StuckWait::on`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitKind {
    /// [`Mutex::lock`](crate::sync::Mutex::lock) or `lock_owned`.
    Mutex,
    /// [`RwLock::read`](crate::sync::RwLock::read).
    RwLockRead,
    /// [`RwLock::write`](crate::sync::RwLock::write).
    RwLockWrite,
    /// [`Semaphore::acquire`](crate::sync::Semaphore::acquire) and its kin.
    Semaphore,
    /// [`Sender::send`](crate::sync::mpsc::Sender::send) on a full bounded
    /// channel.
    Send,
}

impl WaitKind {
    fn name(self) -> &'static str {
        match self {
            Self::Mutex => "Mutex::lock",
            Self::RwLockRead => "RwLock::read",
            Self::RwLockWrite => "RwLock::write",
            Self::Semaphore => "Semaphore::acquire",
            Self::Send => "mpsc::Sender::send",
        }
    }

    /// A wait of any length is ordinary for a semaphore (idle workers wait
    /// for jobs so) and a channel (its receiver is slow): only a grant that
    /// nobody takes is reported.
    fn only_grants(self) -> bool {
        matches!(self, Self::Semaphore | Self::Send)
    }
}

/// What a lock says of itself before its wait is entered.
#[derive(Clone, Copy)]
struct Label {
    kind: WaitKind,
    value: &'static str,
    /// The lock's word that says who took it last.
    owner: Option<Owner>,
}

/// A pointer to a mutex's word that says who took it last. The mutex can be
/// gone while a leaked wait still has this: it is read only while the future
/// of the wait is polled, and so borrows the mutex.
#[derive(Clone, Copy)]
struct Owner(*const AtomicUsize);

// SAFETY: only shared access is ever made through it, to an atomic.
unsafe impl Send for Owner {}

impl Owner {
    /// # Safety
    ///
    /// The mutex is alive.
    unsafe fn read(self) -> usize {
        // SAFETY: the caller's promise.
        unsafe { &*self.0 }.load(Ordering::Relaxed)
    }
}

/// A pointer to the state of a node, which outlives its entry in the
/// registry.
#[derive(Clone, Copy)]
struct Word(*const AtomicUsize);

// SAFETY: only shared access is ever made through it, to an atomic.
unsafe impl Send for Word {}

thread_local! {
    static LABEL: Cell<Option<Label>> = const { Cell::new(None) };
}

/// Says what the wait for a lock that this task is about to begin is for.
/// The next thing the caller does is to poll that wait, which enters it
/// with [`queued`]; a label whose wait was served at once is overwritten by
/// the next.
#[cold]
pub(crate) fn label(kind: WaitKind, value: &'static str, owner: Option<&AtomicUsize>) {
    LABEL.with(|l| {
        l.set(Some(Label {
            kind,
            value,
            owner: owner.map(|o| Owner(o)),
        }))
    });
}

/// How the guard learns that a wait was given what it waits for.
enum Grant {
    /// The node's state, set by whoever serves it.
    Node(Word),
    /// Told by [`granted`].
    Told(bool),
}

struct Wait {
    /// The wait's number: keys are addresses, and come back.
    seq: u64,
    lock: usize,
    kind: WaitKind,
    value: Option<&'static str>,
    grant: Grant,
    /// [`Lock::served`] when the wait began.
    served: u64,
    owner: Option<Owner>,
    /// Wakes the wait's task, for a mutex that the guard has not had read
    /// again yet.
    waker: Option<Waker>,
    by: Polls,
    since: Instant,
}

/// What the registry knows of a mutex or `RwLock` that tasks wait for. It
/// changes hands only through its queue as long as they do.
#[derive(Clone, Copy)]
struct Lock {
    /// The tag of who took it last; [`UNKNOWN`] for an `RwLock`.
    owner: usize,
    /// `owner` was read again, or written by who took the lock.
    checked: bool,
    /// Handed to a wait whose task has not written that it has it: the
    /// mutex still names who had it before.
    passing: bool,
    /// How often a wait for it was served.
    served: u64,
    /// The waits entered for it.
    waits: usize,
}

/// Hashes the registry's keys, an address and a count, with one
/// multiplication each: nobody outside the process chooses them.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b.into());
        }
    }

    fn write_u64(&mut self, n: u64) {
        // The high half of the product goes into the low bits, which choose
        // the bucket.
        let mixed = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ (mixed >> 32);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

type Hashed = BuildHasherDefault<KeyHasher>;

struct Registry {
    waits: Option<HashMap<(usize, u64), Wait, Hashed>>,
    locks: Option<HashMap<usize, Lock, Hashed>>,
    next: u64,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    waits: None,
    locks: None,
    next: 0,
});

fn registry() -> MutexGuard<'static, Registry> {
    lock(&REGISTRY)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Who polls a wait.
struct Polls {
    /// Its worker, by its number in the process (0 on a thread that is no
    /// worker's: such a wait has no task to name and no report of its own,
    /// but it may be what others wait for) and in its runtime.
    uid: usize,
    worker: usize,
    tag: usize,
    task: Option<Location>,
}

/// Who polls on this thread now.
fn polls() -> Polls {
    let (uid, worker, task) =
        runtime::try_with_worker(|w| (w.rt.uid_of(w.index), w.index, w.shared.counters.polled()))
            .unwrap_or((0, 0, None));
    Polls {
        uid,
        worker,
        tag: tag(),
        task,
    }
}

fn enter(
    key: (usize, u64),
    lock: usize,
    label: Option<Label>,
    grant: Grant,
    plain: WaitKind,
    waker: Option<Waker>,
) {
    let by = polls();
    let since = Instant::now();
    let mut reg = registry();
    let served = label.map_or(0, |label| {
        // SAFETY: the caller of `queued` polls the wait that it labelled, so
        // the lock is borrowed until it returns.
        let owner = label.owner.map_or(UNKNOWN, |o| unsafe { o.read() });
        let known = reg
            .locks
            .get_or_insert_with(HashMap::default)
            .entry(lock)
            .or_insert(Lock {
                owner,
                checked: false,
                passing: false,
                served: 0,
                waits: 0,
            });
        if !known.passing {
            known.owner = owner;
        }
        known.waits += 1;
        known.served
    });
    let entry = Wait {
        seq: reg.next,
        lock,
        kind: label.map_or(plain, |l| l.kind),
        value: label.map(|l| l.value),
        grant,
        served,
        owner: label.and_then(|l| l.owner),
        waker,
        by,
        since,
    };
    reg.next += 1;
    let before = reg
        .waits
        .get_or_insert_with(HashMap::default)
        .insert(key, entry);
    if before.is_none() {
        WATCHED.fetch_add(1, Ordering::Relaxed);
    }
    // Dropping a waker can drop a future that leaves the registry.
    drop(reg);
    drop(before);
}

/// A future's node was queued on the semaphore at `sem`; `state` becomes
/// `DONE` once it is served.
///
/// # Safety
///
/// `node` and `state` are in pinned memory, and [`left`] is called for
/// `node` before that memory is used for anything else. With `labelled`, the
/// calling thread called [`label`] for this very wait, no other label since,
/// and the lock is borrowed whenever the wait's future is polled.
#[cold]
pub(crate) unsafe fn queued(
    node: *const (),
    state: *const AtomicUsize,
    sem: *const (),
    labelled: bool,
    waker: &Waker,
) {
    let label = LABEL.with(Cell::take).filter(|_| labelled);
    // Woken and dropped on the guard's thread, where no grant is in force.
    let waker = label.and_then(|l| l.owner).map(|_| kept_waker(waker));
    enter(
        (node as usize, 0),
        sem as usize,
        label,
        Grant::Node(Word(state)),
        WaitKind::Semaphore,
        waker,
    );
}

/// The node's future is served, or gone; `granted` if it had been given what
/// it waited for.
#[cold]
pub(crate) fn left(node: *const (), granted: bool) {
    leave((node as usize, 0), granted);
}

/// The node's future is polled again and still waits; `moved` if another task
/// polls it than before.
///
/// # Safety
///
/// The calling thread polls that future.
#[cold]
pub(crate) unsafe fn polled(node: *const (), moved: bool) {
    let by = moved.then(polls);
    let mut reg = registry();
    let reg = &mut *reg;
    let Some(wait) = reg
        .waits
        .as_mut()
        .and_then(|w| w.get_mut(&(node as usize, 0)))
    else {
        return;
    };
    if let Some(by) = by {
        wait.by = by;
    }
    let known = reg.locks.as_mut().and_then(|l| l.get_mut(&wait.lock));
    let known = known.filter(|l| !l.passing);
    if let (Some(owner), Some(known)) = (wait.owner, known) {
        // SAFETY: the future is polled, so it borrows the mutex.
        known.owner = unsafe { owner.read() };
        known.checked = true;
    }
}

/// Send `id` is polled by another task than before.
#[cold]
pub(crate) fn send_moved(channel: *const (), id: u64) {
    let by = polls();
    let key = (channel as usize, id + 1);
    if let Some(wait) = registry().waits.as_mut().and_then(|w| w.get_mut(&key)) {
        wait.by = by;
    }
}

/// A task that waited for the mutex whose semaphore is at `sem` has it now,
/// and has written `owner` into the mutex.
#[cold]
pub(crate) fn taken(sem: *const (), owner: usize) {
    if let Some(lock) = registry()
        .locks
        .as_mut()
        .and_then(|l| l.get_mut(&(sem as usize)))
    {
        lock.owner = owner;
        lock.checked = true;
        lock.passing = false;
    }
}

/// Send `id` waits for room in the channel at `channel`.
#[cold]
pub(crate) fn send_queued(channel: *const (), id: u64) {
    enter(
        (channel as usize, id + 1),
        channel as usize,
        None,
        Grant::Told(false),
        WaitKind::Send,
        None,
    );
}

/// Send `id` was given a slot.
#[cold]
pub(crate) fn send_granted(channel: *const (), id: u64) {
    if let Some(entry) = registry()
        .waits
        .as_mut()
        .and_then(|w| w.get_mut(&(channel as usize, id + 1)))
    {
        entry.grant = Grant::Told(true);
    }
}

/// Send `id` used its slot, was dropped, or fails for want of a receiver.
#[cold]
pub(crate) fn send_left(channel: *const (), id: u64) {
    leave((channel as usize, id + 1), false);
}

fn leave(key: (usize, u64), granted: bool) {
    let mut reg = registry();
    let Some(wait) = reg.waits.as_mut().and_then(|w| w.remove(&key)) else {
        return;
    };
    WATCHED.fetch_sub(1, Ordering::Relaxed);
    let locks = reg.locks.as_mut().filter(|_| !wait.kind.only_grants());
    if let Some(Entry::Occupied(mut slot)) = locks.map(|l| l.entry(wait.lock)) {
        let lock = slot.get_mut();
        lock.waits -= 1;
        if granted {
            // Whoever had it has let go; `taken` says who has it now.
            lock.owner = UNKNOWN;
            lock.passing = true;
            lock.served += 1;
        }
        if lock.waits == 0 {
            slot.remove();
        }
    }
    // Dropping a waker can drop a future that leaves the registry.
    drop(reg);
    drop(wait);
}

// --------------------------------------------------------------- reports

/// Why a wait does not end: see [`StuckWait::cause`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitCause {
    /// A futurelock. What the task waits for was handed to a future that
    /// its task ([`StuckWait::holder`]) keeps and does not poll.
    NotPolled,
    /// The task that waits took the lock itself, and has not released it.
    /// Under `join!` or in a [`Scope`](crate::task::Scope) another branch of
    /// the task may have it, and still let go.
    OwnTask,
    /// The task that took the lock waits, directly or through others, for
    /// a lock that the waiting task took.
    Circle,
    /// The lock has been held all this time.
    Held,
    /// The lock changes hands; the queue is longer than it is fast.
    Busy,
}

impl WaitCause {
    fn name(self) -> &'static str {
        match self {
            Self::NotPolled => "not-polled",
            Self::OwnTask => "own-task",
            Self::Circle => "circle",
            Self::Held => "held",
            Self::Busy => "busy",
        }
    }

    /// A report gives way to one of a higher rank: a slow lock may turn into
    /// one that is never let go.
    fn rank(self) -> u8 {
        match self {
            Self::Busy => 0,
            Self::Held => 1,
            Self::NotPolled | Self::OwnTask | Self::Circle => 2,
        }
    }

    fn fix(self) -> &'static str {
        match self {
            Self::NotPolled => {
                "the holder's task started this wait in a future and then stopped polling it, \
                 usually a `&mut` arm of select! while another arm awaits: drop the future before \
                 awaiting anything else, or give it a task of its own with giong::spawn"
            }
            Self::OwnTask => {
                "the task took the lock already: drop the first guard before locking again, or \
                 pass the guard on; under join! or in a Scope, another branch of the same task \
                 has it"
            }
            Self::Circle => {
                "the tasks hold a lock each and wait for the other's: take the locks in the same \
                 order everywhere, or drop the first before waiting for the second"
            }
            Self::Held => {
                "a guard is kept across a long await: copy out what is needed and drop the guard \
                 before that await; a task that holds an RwLock's read guard and waits to write \
                 waits for itself"
            }
            Self::Busy => {
                "too many tasks take turns on the lock: hold it for less time, or split what it \
                 guards"
            }
        }
    }
}

/// Who took what a task waits for: see [`StuckWait::holder`]. A guard that
/// owns its lock ([`lock_owned`](crate::sync::Mutex::lock_owned)) or borrows
/// it for `'static` may have been given to another task since.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitHolder {
    /// The holder's worker.
    pub worker: usize,
    /// Where the holder's task was spawned; `None` if the task has ended
    /// (it gave its guard away or forgot it) or its worker did not answer.
    pub task: Option<Location>,
    /// It is the task that waits.
    pub same_task: bool,
}

/// A wait in `giong::sync` that has lasted longer than the wait guard's
/// threshold: see [`Builder::wait_guard`](crate::Builder::wait_guard) and
/// [`Handle::stuck_waits`](crate::Handle::stuck_waits).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StuckWait {
    /// What is waited for.
    pub on: WaitKind,
    /// The type of the value the lock guards.
    pub value: Option<&'static str>,
    /// The worker of the task that has waited longest; for
    /// [`OwnTask`](WaitCause::OwnTask) and [`Circle`](WaitCause::Circle), of
    /// the one that waits for itself.
    pub worker: usize,
    /// Where that task was spawned.
    pub task: Option<Location>,
    /// When it began to wait.
    pub began: SystemTime,
    /// How long it waited, as of the guard's last look at it.
    pub waited: Duration,
    /// It is over: no task has waited there for longer than the threshold
    /// since.
    pub ended: bool,
    /// How many tasks waited there when it was reported.
    pub waiters: usize,
    /// Why it does not end.
    pub cause: WaitCause,
    /// Who took it, where that is known: not for an
    /// [`RwLock`](crate::sync::RwLock) held by a guard, nor for a mutex
    /// taken outside a worker of this runtime.
    pub holder: Option<WaitHolder>,
}

/// The waits a runtime's guard has reported, newest last.
#[derive(Debug, Default)]
pub(crate) struct Reports {
    list: Mutex<VecDeque<(u64, StuckWait)>>,
}

impl Reports {
    pub(crate) fn list(&self) -> Vec<StuckWait> {
        lock(&self.list).iter().map(|(_, w)| w.clone()).collect()
    }

    fn push(&self, id: u64, wait: StuckWait) {
        let mut list = lock(&self.list);
        if list.len() == KEEP {
            // The oldest that is over, before one that is not.
            let over = list.iter().position(|(_, w)| w.ended).unwrap_or(0);
            list.remove(over);
        }
        list.push_back((id, wait));
    }

    /// Replaces report `id`, if it is still kept.
    fn update(&self, id: u64, wait: &StuckWait) {
        let mut list = lock(&self.list);
        if let Some((_, w)) = list.iter_mut().rev().find(|(i, _)| *i == id) {
            w.clone_from(wait);
        }
    }
}

// ----------------------------------------------------------------- guard

/// The running guard: stops its thread when dropped.
pub(crate) struct Guard {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Guard {
    /// Starts the guard thread for `rt`, reporting waits of `after` or
    /// more. `None` if the thread could not be started: the runtime runs
    /// without a guard rather than not at all, and says so on stderr.
    pub(crate) fn start(rt: Arc<RuntimeShared>, after: Duration) -> Option<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let flag = stop.clone();
        let spawned = runtime::spawn_helper(
            thread::Builder::new().name("giong-wait-guard".into()),
            move || watch(&rt, after, &flag),
        );
        match spawned {
            Ok(thread) => {
                WATCHED.fetch_add(1, Ordering::Relaxed);
                Some(Self {
                    stop,
                    thread: Some(thread),
                })
            }
            Err(e) => {
                crate::error::say(format_args!(
                    "giong: the wait guard could not start its thread ({e}); running without it"
                ));
                None
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        *lock(&self.stop.0) = true;
        self.stop.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        WATCHED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One entry as the guard read it.
#[derive(Clone, Copy)]
struct Seen {
    seq: u64,
    lock: usize,
    kind: WaitKind,
    value: Option<&'static str>,
    /// Of the lock, for one that has an owner to know, and whether it is
    /// sure ([`Lock::checked`]).
    owner: usize,
    checked: bool,
    /// [`check`] has woken it, or has no need to ([`Wait::waker`]).
    asked: bool,
    /// How often a wait for the lock was served, and whether one was since
    /// this one began.
    served: u64,
    changed: bool,
    granted: bool,
    /// On a worker of the guard's runtime.
    here: bool,
    worker: usize,
    tag: usize,
    task: Option<Location>,
    since: Instant,
}

/// A grant nobody has taken yet, since the guard first saw it.
struct Untaken {
    since: Instant,
    ticks: u64,
    /// Half the threshold later its task had been polled and had left the
    /// grant alone. A look sees the waits first and the workers after, and
    /// the task may take the grant in between: so this counts from the next
    /// look, if the grant is still there.
    over: bool,
}

/// A report whose lock has had a task waiting too long ever since.
struct Reported {
    /// What it is called in [`Reports`]: the number of its first wait.
    id: u64,
    wait: StuckWait,
    /// The wait it names, and when that began.
    seq: u64,
    since: Instant,
    /// That wait was still there at the last look.
    there: bool,
    /// The holder whose worker has not said yet where its task was spawned.
    unnamed: Option<(usize, usize)>,
}

/// A wait that [`check`] woke and that did not read again who has the mutex.
struct Asked {
    ticks: u64,
    /// Its task was polled since and left the wait alone: from the next look,
    /// as in [`Untaken`].
    over: bool,
}

/// What the guard remembers between looks.
#[derive(Default)]
struct Memory {
    /// By the wait's number.
    untaken: HashMap<u64, Untaken>,
    /// By the wait's number, for a mutex: see [`Asked`].
    asked: HashMap<u64, Asked>,
    /// By lock: how often it was served at the last look, and when the
    /// guard saw that change last.
    served: HashMap<usize, (u64, Instant)>,
    /// By lock: what is reported of it and not over.
    reported: HashMap<usize, Reported>,
}

fn watch(rt: &Arc<RuntimeShared>, after: Duration, stop: &(Mutex<bool>, Condvar)) {
    let mut memory = Memory::default();
    let mut stopped = lock(&stop.0);
    loop {
        if !*stopped {
            stopped = stop
                .1
                .wait_timeout(stopped, after / 4)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let last = *stopped;
        look(rt, after, &mut memory, last);
        if !last {
            check(rt, after);
        }
        if last {
            return;
        }
    }
}

/// Copies the registry, so that its lock is held for as little as can be.
fn read(rt: &RuntimeShared) -> Vec<Seen> {
    let reg = registry();
    let Some(waits) = &reg.waits else {
        return Vec::new();
    };
    let see = |e: &Wait| {
        let granted = match &e.grant {
            // SAFETY: the entry is in the registry, whose lock we hold, so
            // `left` has not returned for it: the node is where it was
            // pinned (see `queued`).
            Grant::Node(state) => match unsafe { &*state.0 }.load(Ordering::Acquire) {
                // Over, whether its future looks or not.
                crate::sync::CLOSED => return None,
                state => state == crate::sync::GRANTED,
            },
            Grant::Told(granted) => *granted,
        };
        let lock = reg.locks.as_ref().and_then(|l| l.get(&e.lock));
        let served = lock.map_or(0, |l| l.served);
        Some(Seen {
            seq: e.seq,
            lock: e.lock,
            kind: e.kind,
            value: e.value,
            owner: lock.map_or(UNKNOWN, |l| l.owner),
            checked: lock.is_some_and(|l| l.checked),
            asked: e.waker.is_none(),
            served,
            changed: served != e.served,
            granted,
            here: rt.has(e.by.worker, e.by.uid),
            worker: e.by.worker,
            tag: e.by.tag,
            task: e.by.task,
            since: e.since,
        })
    };
    waits.values().filter_map(see).collect()
}

/// Wakes the waits for a mutex that have lasted a quarter of the threshold,
/// once each, so that they read again who has it.
fn check(rt: &RuntimeShared, after: Duration) {
    let now = Instant::now();
    let wakers: Vec<Waker> = {
        let mut reg = registry();
        let waits = reg.waits.iter_mut().flat_map(|w| w.values_mut());
        waits
            .filter(|w| rt.has(w.by.worker, w.by.uid) && now - w.since >= after / 4)
            .filter_map(|w| w.waker.take())
            .collect()
    };
    for waker in wakers {
        crate::executor::wake(waker);
    }
}

fn look(rt: &Arc<RuntimeShared>, after: Duration, memory: &mut Memory, last: bool) {
    let all = read(rt);
    let now = Instant::now();
    if all.is_empty() && memory.reported.is_empty() {
        memory.untaken.clear();
        memory.asked.clear();
        memory.served.clear();
        return;
    }

    let mut locks: HashMap<usize, Vec<&Seen>> = HashMap::new();
    for wait in &all {
        locks.entry(wait.lock).or_default().push(wait);
        if wait.granted {
            let ticks = if wait.here {
                rt.pulse_of(wait.worker).ticks
            } else {
                0
            };
            memory.untaken.entry(wait.seq).or_insert(Untaken {
                since: now,
                ticks,
                over: false,
            });
        }
        let served = memory.served.entry(wait.lock).or_insert((wait.served, now));
        if served.0 != wait.served {
            *served = (wait.served, now);
        }
    }
    let alive: HashSet<u64> = all.iter().map(|w| w.seq).collect();
    memory.untaken.retain(|seq, _| alive.contains(seq));
    memory.asked.retain(|seq, _| alive.contains(seq));
    memory.served.retain(|lock, _| locks.contains_key(lock));

    // Workers that did not answer: not asked again in this look.
    let mut silent = HashSet::new();

    // The reported locks: over once nobody waits too long there any more. A
    // long queue is one report, not one for each task in it.
    memory.reported.retain(|lock, report| {
        let waiting = !last
            && locks.get(lock).is_some_and(|w| {
                w.iter()
                    .any(|w| w.here && !w.granted && now - w.since >= after)
            });
        if report.there {
            report.wait.waited = now - report.since;
            report.there = alive.contains(&report.seq);
        }
        if let Some((worker, tag)) = report.unnamed.filter(|_| waiting) {
            if let Some(task) = ask(rt, worker, tag, &mut silent) {
                report.unnamed = None;
                if let Some(holder) = &mut report.wait.holder {
                    holder.task = task;
                }
            }
        }
        report.wait.ended = !waiting;
        rt.waits.update(report.id, &report.wait);
        if !waiting {
            crate::error::say(format_args!("{}", ended_line(&report.wait)));
        }
        waiting
    });
    if last {
        return;
    }

    for (lock, waits) in &locks {
        let mut late: Vec<&Seen> = waits
            .iter()
            .filter(|w| !w.granted && w.here && now - w.since >= after)
            .copied()
            .collect();
        late.sort_by_key(|w| w.since);
        if late.is_empty() {
            continue;
        }
        let Some((cause, wait, holder)) = why(rt, after, now, memory, &all, waits, &late) else {
            continue;
        };
        let before = memory.reported.get(lock);
        // Said already, unless this says more: a graver cause, or who has the
        // lock, which was not sure before.
        if before.is_some_and(|r| {
            let said = (r.wait.cause.rank(), r.wait.holder.is_some());
            (cause.rank(), holder.is_some()) <= said
        }) {
            continue;
        }
        let id = before.map(|r| r.id);
        let mut unnamed = None;
        let holder = holder.map(|(worker, tag, task)| WaitHolder {
            worker,
            task: task.or_else(|| {
                let answer = ask(rt, worker, tag, &mut silent);
                if answer.is_none() {
                    unnamed = Some((worker, tag));
                }
                answer.flatten()
            }),
            same_task: same_task(tag, wait.tag),
        });
        let (seq, since) = (wait.seq, wait.since);
        let wait = StuckWait {
            on: wait.kind,
            value: wait.value,
            worker: wait.worker,
            task: wait.task,
            began: SystemTime::now()
                .checked_sub(now - since)
                .unwrap_or(SystemTime::UNIX_EPOCH),
            waited: now - since,
            ended: false,
            waiters: waits.iter().filter(|w| !w.granted).count(),
            cause,
            holder,
        };
        crate::error::say(format_args!("{}", line(&wait)));
        match id {
            Some(id) => rt.waits.update(id, &wait),
            None => rt.waits.push(seq, wait.clone()),
        }
        let report = Reported {
            id: id.unwrap_or(seq),
            wait,
            seq,
            since,
            there: true,
            unnamed,
        };
        memory.reported.insert(*lock, report);
    }

    for wait in &all {
        if !wait.here {
            continue;
        }
        if wait.granted {
            // Half the threshold also covers whoever granted it, should it
            // stop before it wakes the task.
            let untaken = memory.untaken.get_mut(&wait.seq);
            if let Some(u) = untaken.filter(|u| now - u.since >= after / 2) {
                u.over |= polled_since(rt, wait.worker, u.ticks);
            }
        } else if wait.kind == WaitKind::Mutex && wait.asked && !wait.checked {
            let ticks = rt.pulse_of(wait.worker).ticks;
            let asked = memory
                .asked
                .entry(wait.seq)
                .or_insert(Asked { ticks, over: false });
            asked.over |= polled_since(rt, wait.worker, asked.ticks);
        }
    }
}

/// Whether worker `i` has polled the tasks that were woken when it had made
/// `ticks` turns: one with nothing to do has polled every task it had to
/// poll, and one that made a few turns has polled those woken before.
fn polled_since(rt: &RuntimeShared, i: usize, ticks: u64) -> bool {
    rt.idle(i) || rt.pulse_of(i).ticks >= ticks + TURNS
}

/// A holder: its worker, its tag, and where its task was spawned, if known.
type Holder = (usize, usize, Option<Location>);

/// Why the waits of one lock that are late, oldest first, are still waiting,
/// and which of them to name; `None` if there is nothing to report, or not
/// yet. `waits` are all of that lock.
fn why<'a>(
    rt: &RuntimeShared,
    after: Duration,
    now: Instant,
    memory: &Memory,
    all: &[Seen],
    waits: &[&Seen],
    late: &[&'a Seen],
) -> Option<(WaitCause, &'a Seen, Option<Holder>)> {
    let first = late[0];
    // Handed to a future that has not looked: is its task not going to?
    let granted = waits.iter().filter(|w| w.granted);
    let oldest = granted
        .filter_map(|w| memory.untaken.get(&w.seq).map(|u| (w, u)))
        .min_by_key(|(_, u)| u.since);
    if let Some((wait, untaken)) = oldest {
        if !wait.here {
            // On another runtime or a plain thread, which may be held up:
            // all that is known is that it has the lock.
            let long = now - untaken.since >= after / 2 && !first.kind.only_grants();
            return long.then_some((WaitCause::Held, first, None));
        }
        if !untaken.over {
            return None;
        }
        return Some((
            WaitCause::NotPolled,
            first,
            Some((wait.worker, wait.tag, wait.task)),
        ));
    }
    if first.kind.only_grants() {
        return None;
    }
    let asked = || memory.asked.get(&first.seq).is_some_and(|a| a.over);
    if first.kind == WaitKind::Mutex && !first.checked && !asked() {
        // Who has it is still to be read again, by a worker that is held up
        // or because the guard itself was late.
        return None;
    }
    let owner = first.owner;
    // Not named before it is sure: whoever took the mutex may have been
    // stopped before it wrote its tag, and then this is who had it last.
    let holder = first.checked.then(|| holder(rt, all, owner)).flatten();
    if first.checked && certain(owner) {
        if let Some(own) = late.iter().find(|w| w.tag == owner) {
            return Some((WaitCause::OwnTask, own, holder));
        }
        let waited_for = waited_for(all, owner);
        if let Some(wait) = late.iter().find(|w| waited_for.contains(&w.tag)) {
            return Some((WaitCause::Circle, wait, holder));
        }
    }
    let quiet = memory.served.get(&first.lock).map(|s| now - s.1);
    if first.changed && quiet.is_some_and(|q| q < after / 2) {
        return Some((WaitCause::Busy, first, holder));
    }
    Some((WaitCause::Held, first, holder))
}

/// The tasks whose mutexes `task` waits for, directly or through those
/// tasks.
fn waited_for(all: &[Seen], task: usize) -> HashSet<usize> {
    let mut found = HashSet::new();
    let mut next = vec![task];
    while let Some(task) = next.pop() {
        for wait in all.iter().filter(|w| w.tag == task && !w.granted) {
            // A mutex just handed on may still name the task that had it.
            let handed = all.iter().any(|w| w.lock == wait.lock && w.granted);
            if !handed && wait.checked && certain(wait.owner) && found.insert(wait.owner) {
                next.push(wait.owner);
            }
        }
    }
    found
}

/// The holder `tag` names, if it is a task of a worker of `rt`.
fn holder(rt: &RuntimeShared, all: &[Seen], tag: usize) -> Option<Holder> {
    let worker = (0..rt.worker_count()).find(|&i| worker_part(rt.uid_of(i)) == tag & !TASK_MASK)?;
    let task = all
        .iter()
        .find(|w| w.here && same_task(w.tag, tag))
        .and_then(|w| w.task);
    Some((worker, tag, task))
}

/// Asks `worker` where the task `tag` names was spawned: `None` if it does
/// not answer in time, `Some(None)` if there is no such task.
fn ask(
    rt: &RuntimeShared,
    worker: usize,
    tag: usize,
    silent: &mut HashSet<usize>,
) -> Option<Option<Location>> {
    if tag & TASK_MASK == NO_TASK {
        return Some(None);
    }
    if silent.contains(&worker) {
        return None;
    }
    let (send, answer) = std::sync::mpsc::sync_channel(1);
    rt.run_on(
        worker,
        Box::new(move || {
            let task = runtime::try_with_worker(|w| w.task_named(tag)).flatten();
            let _ = send.try_send(task);
        }),
    );
    match answer.recv_timeout(ANSWER) {
        Ok(task) => Some(task),
        // It has stopped, and dropped the question.
        Err(RecvTimeoutError::Disconnected) => Some(None),
        Err(RecvTimeoutError::Timeout) => {
            silent.insert(worker);
            None
        }
    }
}

/// The JSON line that reports `wait`.
fn line(wait: &StuckWait) -> String {
    let mut line = format!(
        "{{\"giong\":\"stuck-wait\",\"code\":\"{}\",\"cause\":\"{}\",\"on\":\"{}\",\
         \"waited_ms\":{},\"worker\":{},\"task\":{},\"waiters\":{}",
        Code::WaitStuck,
        wait.cause.name(),
        wait.on.name(),
        wait.waited.as_millis(),
        wait.worker,
        place(wait.task),
        wait.waiters,
    );
    if let Some(value) = wait.value {
        let _ = write!(line, ",\"value\":{}", crate::sandbox::json_string(value));
    }
    if let Some(holder) = &wait.holder {
        let _ = write!(
            line,
            ",\"holder\":{{\"worker\":{},\"task\":{},\"same_task\":{}}}",
            holder.worker,
            place(holder.task),
            holder.same_task
        );
    }
    let _ = write!(
        line,
        ",\"fix\":{},\"docs\":{}}}",
        crate::sandbox::json_string(wait.cause.fix()),
        crate::sandbox::json_string(&Code::WaitStuck.url()),
    );
    line
}

fn ended_line(wait: &StuckWait) -> String {
    format!(
        "{{\"giong\":\"stuck-wait-end\",\"code\":\"{}\",\"cause\":\"{}\",\"on\":\"{}\",\
         \"waited_ms\":{},\"worker\":{},\"task\":{}}}",
        Code::WaitStuck,
        wait.cause.name(),
        wait.on.name(),
        wait.waited.as_millis(),
        wait.worker,
        place(wait.task),
    )
}

fn place(task: Option<Location>) -> String {
    match task {
        Some(l) => {
            crate::sandbox::json_string(&format!("{}:{}:{}", l.file(), l.line(), l.column()))
        }
        None => "null".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stuck(value: Option<&'static str>, holder: Option<WaitHolder>) -> StuckWait {
        StuckWait {
            on: WaitKind::Mutex,
            value,
            worker: 2,
            task: None,
            began: SystemTime::UNIX_EPOCH,
            waited: Duration::from_millis(5003),
            ended: false,
            waiters: 4,
            cause: WaitCause::Held,
            holder,
        }
    }

    #[test]
    fn a_report_is_one_json_line() {
        let holder = WaitHolder {
            worker: 1,
            task: None,
            same_task: false,
        };
        let line = line(&stuck(Some("alloc::string::String"), Some(holder)));
        assert!(!line.contains('\n'));
        assert!(
            line.starts_with(
                "{\"giong\":\"stuck-wait\",\"code\":\"GIONG-E0029\",\"cause\":\"held\",\
                 \"on\":\"Mutex::lock\",\"waited_ms\":5003,\"worker\":2,\"task\":null,\
                 \"waiters\":4,\"value\":\"alloc::string::String\",\
                 \"holder\":{\"worker\":1,\"task\":null,\"same_task\":false},\"fix\":\"a guard"
            ),
            "{line}"
        );
        assert!(line.ends_with("E0029.md\"}"), "{line}");
        assert_eq!(
            ended_line(&stuck(None, None)),
            "{\"giong\":\"stuck-wait-end\",\"code\":\"GIONG-E0029\",\"cause\":\"held\",\
             \"on\":\"Mutex::lock\",\"waited_ms\":5003,\"worker\":2,\"task\":null}"
        );
    }

    /// Of more reports than are kept, those still open stay, however old, as
    /// long as one is over.
    #[test]
    fn an_open_report_outlives_newer_ones_that_are_over() {
        let reports = Reports::default();
        let kept = |id: u64| lock(&reports.list).iter().any(|(i, _)| *i == id);
        for id in 0..KEEP as u64 + 10 {
            let mut wait = stuck(None, None);
            wait.ended = id != 0;
            reports.push(id, wait);
        }
        assert_eq!(reports.list().len(), KEEP);
        assert!(kept(0) && !kept(10) && kept(11));

        let reports = Reports::default();
        for id in 0..=KEEP as u64 {
            reports.push(id, stuck(None, None));
        }
        let ids: Vec<u64> = lock(&reports.list).iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, (1..=KEEP as u64).collect::<Vec<_>>());
    }

    #[test]
    fn a_tag_names_its_worker_and_task() {
        let (a, b) = (worker_part(1) | task_part(7), worker_part(2) | task_part(7));
        assert!(names(a, 7) && names(may_move(a), 7) && !names(a, 8));
        assert!(elsewhere(a, b) && !elsewhere(a, worker_part(1) | NO_TASK));
        assert!(same_task(a, may_move(a)) && !same_task(a, b));
        // Nothing is concluded from a worker that does not say its task.
        let unknown = worker_part(1) | NO_TASK;
        assert!(!same_task(unknown, unknown) && unknown & MAY_MOVE != 0);
        // Threads that are no workers' cannot be told apart.
        assert!(elsewhere(a, NO_WORKER) && elsewhere(NO_WORKER, NO_WORKER));
        assert!(!same_task(NO_WORKER, NO_WORKER) && !certain(NO_WORKER));
        assert!(!certain(UNKNOWN) && certain(a) && !certain(may_move(a)));
    }
}
