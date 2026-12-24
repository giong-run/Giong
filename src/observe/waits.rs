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
//! # Who holds a mutex
//!
//! A mutex keeps the [`Tag`](tag) of the task that took it last, where it
//! kept the thread before (it spins only for a lock held on another
//! thread). Without a guard the tag names the worker alone; with one, the
//! worker sets it before every poll.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::{Location, WorkerState};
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
const TASK_BITS: u32 = usize::BITS / 8 * 5;
const TASK_MASK: usize = (1 << TASK_BITS) - 1;
/// The task part of a tag when the worker does not say which task it polls.
const NO_TASK: usize = TASK_MASK;

thread_local! {
    /// Who takes a lock on this thread now: 0 on a thread that is no
    /// worker's.
    static TAG: Cell<usize> = const { Cell::new(0) };
}

/// A number for the worker on this thread and, under a wait guard, the task
/// it polls. 0 outside a worker.
#[inline]
pub(crate) fn tag() -> usize {
    TAG.with(Cell::get)
}

/// Whether a lock taken under tag `owner` may be held on another thread
/// than the one `me` was read on.
#[inline]
pub(crate) fn elsewhere(owner: usize, me: usize) -> bool {
    me == 0 || (owner ^ me) >> TASK_BITS != 0
}

fn worker_part(uid: usize) -> usize {
    uid << TASK_BITS
}

/// The worker `uid` starts on this thread, or has ended (0).
pub(crate) fn set_worker(uid: usize) {
    let tag = if uid == 0 {
        0
    } else {
        worker_part(uid) | NO_TASK
    };
    let _ = TAG.try_with(|t| t.set(tag));
}

/// Task `task` (its number on the worker, 0 for the main future) of the
/// worker on this thread is polled next.
pub(crate) fn set_task(task: u64) {
    TAG.with(|t| t.set(t.get() & !TASK_MASK | task as usize & TASK_MASK));
}

/// Whether `tag` names task `task` of its worker.
pub(crate) fn names(tag: usize, task: u64) -> bool {
    tag & TASK_MASK == task as usize & TASK_MASK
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
    owner: Option<Word>,
}

/// A pointer to an atomic that outlives its entry in the registry.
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
            owner: owner.map(|o| Word(o)),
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

struct Entry {
    /// The wait's number: keys are addresses, and come back.
    seq: u64,
    lock: usize,
    kind: WaitKind,
    value: Option<&'static str>,
    owner: Option<Word>,
    grant: Grant,
    /// The runtime whose worker the wait is on (its address).
    rt: usize,
    worker: usize,
    tag: usize,
    task: Option<Location>,
    since: Instant,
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

struct Registry {
    waits: Option<HashMap<(usize, u64), Entry, BuildHasherDefault<KeyHasher>>>,
    next: u64,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    waits: None,
    next: 0,
});

fn registry() -> MutexGuard<'static, Registry> {
    lock(&REGISTRY)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn enter(key: (usize, u64), lock: usize, label: Option<Label>, grant: Grant, plain: WaitKind) {
    // A wait on a thread that is no worker's has no task to name.
    let Some((rt, worker, task)) = runtime::try_with_worker(|w| {
        (
            Arc::as_ptr(&w.rt) as usize,
            w.index,
            w.shared.counters.polled(),
        )
    }) else {
        return;
    };
    let mut entry = Entry {
        seq: 0,
        lock,
        kind: label.map_or(plain, |l| l.kind),
        value: label.map(|l| l.value),
        owner: label.and_then(|l| l.owner),
        grant,
        rt,
        worker,
        tag: tag(),
        task,
        since: Instant::now(),
    };
    let mut reg = registry();
    entry.seq = reg.next;
    reg.next += 1;
    if reg
        .waits
        .get_or_insert_with(HashMap::default)
        .insert(key, entry)
        .is_none()
    {
        WATCHED.fetch_add(1, Ordering::Relaxed);
    }
}

/// A future's node was queued on the semaphore at `sem`; `state` becomes
/// `DONE` once it is served.
///
/// # Safety
///
/// `node` and `state` stay alive until [`left`] is called for `node`. With
/// `labelled`, the calling thread called [`label`] for this very wait, no
/// other label since, and the owner word it was given stays alive until
/// then too.
#[cold]
pub(crate) unsafe fn queued(
    node: *const (),
    state: *const AtomicUsize,
    sem: *const (),
    labelled: bool,
) {
    let label = LABEL.with(Cell::take).filter(|_| labelled);
    enter(
        (node as usize, 0),
        sem as usize,
        label,
        Grant::Node(Word(state)),
        WaitKind::Semaphore,
    );
}

/// The node's future is served, or gone.
#[cold]
pub(crate) fn left(node: *const ()) {
    leave((node as usize, 0));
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

/// Send `id` used its slot, or was dropped.
#[cold]
pub(crate) fn send_left(channel: *const (), id: u64) {
    leave((channel as usize, id + 1));
}

fn leave(key: (usize, u64)) {
    let mut reg = registry();
    if reg.waits.as_mut().and_then(|w| w.remove(&key)).is_some() {
        WATCHED.fetch_sub(1, Ordering::Relaxed);
    }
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
    OwnTask,
    /// The task that holds the lock waits, directly or through others, for
    /// a lock that the waiting task holds.
    Circle,
    /// Another task has held the lock all this time.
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

    /// Nothing ends such a wait but a timeout or a future being dropped.
    fn lasts(self) -> bool {
        matches!(self, Self::NotPolled | Self::OwnTask | Self::Circle)
    }

    fn fix(self) -> &'static str {
        match self {
            Self::NotPolled => {
                "the holder's task started this wait in a future and then stopped polling it, \
                 usually a `&mut` arm of select! while another arm awaits: drop the future before \
                 awaiting anything else, or give it a task of its own with giong::spawn"
            }
            Self::OwnTask => {
                "the task holds the lock already: drop the first guard before locking again, or \
                 pass the guard on; under join!, another branch of the same task holds it"
            }
            Self::Circle => {
                "the tasks hold a lock each and wait for the other's: take the locks in the same \
                 order everywhere, or drop the first before waiting for the second"
            }
            Self::Held => {
                "the holder keeps the lock across a long await: copy out what it needs and drop \
                 the guard before that await"
            }
            Self::Busy => {
                "too many tasks take turns on the lock: hold it for less time, or split what it \
                 guards"
            }
        }
    }
}

/// Who holds what a task waits for: see [`StuckWait::holder`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitHolder {
    /// The holder's worker.
    pub worker: usize,
    /// Where the holder's task was spawned; `None` if the task has ended
    /// (it gave its guard away or forgot it) or its worker did not answer.
    pub task: Option<Location>,
    /// The holder is the task that waits.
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
    /// The worker of the task that has waited longest.
    pub worker: usize,
    /// Where that task was spawned.
    pub task: Option<Location>,
    /// When it began to wait.
    pub began: SystemTime,
    /// How long it has waited: until the wait ended once
    /// [`ended`](Self::ended), else until the guard's last look.
    pub waited: Duration,
    /// The wait is over.
    pub ended: bool,
    /// How many tasks waited there when it was reported.
    pub waiters: usize,
    /// Why it does not end.
    pub cause: WaitCause,
    /// Who holds it, where that is known: not for an
    /// [`RwLock`](crate::sync::RwLock) held by a guard, nor for a mutex
    /// taken outside a worker.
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

    fn push(&self, seq: u64, wait: StuckWait) {
        let mut list = lock(&self.list);
        if list.len() == KEEP {
            list.pop_front();
        }
        list.push_back((seq, wait));
    }

    fn update(&self, seq: u64, waited: Duration, ended: bool) -> Option<StuckWait> {
        let mut list = lock(&self.list);
        let (_, wait) = list.iter_mut().rev().find(|(s, _)| *s == seq)?;
        wait.waited = waited;
        wait.ended = ended;
        Some(wait.clone())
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
                eprintln!(
                    "giong: the wait guard could not start its thread ({e}); running without it"
                );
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
    owner: Option<usize>,
    granted: bool,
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
}

/// A report whose lock has had a task waiting too long ever since.
struct Reported {
    seq: u64,
    since: Instant,
    cause: WaitCause,
}

/// What the guard remembers between looks.
#[derive(Default)]
struct Memory {
    /// By the wait's number.
    untaken: HashMap<u64, Untaken>,
    /// By lock: the tag that held it at the last look, and since when.
    held: HashMap<usize, (usize, Instant)>,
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
        if last {
            return;
        }
    }
}

/// Copies the registry, so that its lock is held for as little as can be.
fn read(rt: usize) -> Vec<Seen> {
    let reg = registry();
    let Some(waits) = &reg.waits else {
        return Vec::new();
    };
    waits
        .values()
        .map(|e| Seen {
            seq: e.seq,
            lock: e.lock,
            kind: e.kind,
            value: e.value,
            // SAFETY: the entry is in the registry, whose lock we hold, so
            // `left` has not returned for it: the lock is still borrowed by
            // the waiting future (see `queued`).
            owner: e.owner.map(|o| unsafe { &*o.0 }.load(Ordering::Relaxed)),
            granted: match &e.grant {
                Grant::Node(state) => {
                    // SAFETY: as above, for the future's own node.
                    unsafe { &*state.0 }.load(Ordering::Acquire) == crate::sync::GRANTED
                }
                Grant::Told(granted) => *granted,
            },
            here: e.rt == rt,
            worker: e.worker,
            tag: e.tag,
            task: e.task,
            since: e.since,
        })
        .collect()
}

fn look(rt: &Arc<RuntimeShared>, after: Duration, memory: &mut Memory, last: bool) {
    let all = read(Arc::as_ptr(rt) as usize);
    let now = Instant::now();
    if all.is_empty() && memory.reported.is_empty() {
        memory.untaken.clear();
        memory.held.clear();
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
            memory
                .untaken
                .entry(wait.seq)
                .or_insert(Untaken { since: now, ticks });
        }
        if let Some(owner) = wait.owner {
            let held = memory.held.entry(wait.lock).or_insert((owner, now));
            if held.0 != owner {
                *held = (owner, now);
            }
        }
    }
    let alive: HashSet<u64> = all.iter().map(|w| w.seq).collect();
    memory.untaken.retain(|seq, _| alive.contains(seq));
    memory.held.retain(|lock, _| locks.contains_key(lock));

    // The reported locks: over once nobody waits too long there any more. A
    // long queue is one report, not one for each task in it.
    memory.reported.retain(|lock, report| {
        let waiting = !last
            && locks.get(lock).is_some_and(|w| {
                w.iter()
                    .any(|w| w.here && !w.granted && now - w.since >= after)
            });
        update(rt, report, now, !waiting);
        waiting
    });
    if last {
        return;
    }

    for (lock, waits) in &locks {
        let queue = waits.iter().filter(|w| !w.granted);
        let Some(first) = queue.clone().filter(|w| w.here).min_by_key(|w| w.since) else {
            continue;
        };
        if now - first.since < after {
            continue;
        }
        let Some((cause, holder)) = why(rt, after, now, memory, &all, waits, first) else {
            continue;
        };
        if let Some(report) = memory.reported.get(lock) {
            // A slow lock may still turn into one that never comes.
            if cause == report.cause || !cause.lasts() {
                continue;
            }
            update(rt, report, now, true);
        }
        let holder = holder.map(|(worker, tag, task)| WaitHolder {
            worker,
            task: task.or_else(|| ask(rt, worker, tag)),
            same_task: tag == first.tag,
        });
        let wait = StuckWait {
            on: first.kind,
            value: first.value,
            worker: first.worker,
            task: first.task,
            began: SystemTime::now()
                .checked_sub(now - first.since)
                .unwrap_or(SystemTime::UNIX_EPOCH),
            waited: now - first.since,
            ended: false,
            waiters: queue.count(),
            cause,
            holder,
        };
        eprintln!("{}", line(&wait));
        rt.waits.push(first.seq, wait);
        let report = Reported {
            seq: first.seq,
            since: first.since,
            cause,
        };
        memory.reported.insert(*lock, report);
    }
}

/// Notes how long a reported wait has lasted, or that it is over.
fn update(rt: &RuntimeShared, report: &Reported, now: Instant, ended: bool) {
    if let Some(wait) = rt.waits.update(report.seq, now - report.since, ended) {
        if ended {
            eprintln!("{}", ended_line(&wait));
        }
    }
}

/// A holder: its worker, its tag, and where its task was spawned, if known.
type Holder = (usize, usize, Option<Location>);

/// Why `first`, the oldest wait of those on one lock, is still waiting;
/// `None` if there is nothing to report, or not yet.
fn why(
    rt: &RuntimeShared,
    after: Duration,
    now: Instant,
    memory: &Memory,
    all: &[Seen],
    waits: &[&Seen],
    first: &Seen,
) -> Option<(WaitCause, Option<Holder>)> {
    // Handed to a future that has not looked: is its task not going to?
    let granted = waits.iter().filter(|w| w.granted);
    let oldest = granted
        .filter_map(|w| memory.untaken.get(&w.seq).map(|u| (w, u)))
        .min_by_key(|(_, u)| u.since);
    if let Some((wait, untaken)) = oldest {
        if now - untaken.since < after / 2 {
            return None;
        }
        if wait.here {
            // A worker that sleeps has polled every task it had to poll,
            // and one that made a few turns has polled those woken before.
            let pulse = rt.pulse_of(wait.worker);
            let polled = pulse.state == WorkerState::Parked || pulse.ticks >= untaken.ticks + TURNS;
            if !polled {
                // The worker is held up: the hang guard's to report.
                return None;
            }
        }
        return Some((
            WaitCause::NotPolled,
            wait.here.then_some((wait.worker, wait.tag, wait.task)),
        ));
    }
    if first.kind.only_grants() {
        return None;
    }
    let Some(owner) = first.owner else {
        return Some((WaitCause::Held, None));
    };
    let holder = holder(rt, all, owner);
    let known = owner & TASK_MASK != NO_TASK;
    if known && owner == first.tag {
        return Some((WaitCause::OwnTask, holder));
    }
    if known && in_circle(all, owner, first.tag) {
        return Some((WaitCause::Circle, holder));
    }
    let since = memory.held.get(&first.lock).map_or(now, |h| h.1);
    if now - since < after / 2 {
        return Some((WaitCause::Busy, holder));
    }
    Some((WaitCause::Held, holder))
}

/// Whether task `from` waits, directly or through the tasks that hold what
/// it waits for, for a mutex that task `to` holds.
fn in_circle(all: &[Seen], from: usize, to: usize) -> bool {
    let mut seen = HashSet::new();
    let mut next = vec![from];
    while let Some(task) = next.pop() {
        if !seen.insert(task) {
            continue;
        }
        for wait in all.iter().filter(|w| w.tag == task && !w.granted) {
            // A mutex just handed on still names the task that had it.
            let handed = all.iter().any(|w| w.lock == wait.lock && w.granted);
            match wait.owner {
                Some(owner) if !handed && owner == to => return true,
                Some(owner) if !handed => next.push(owner),
                _ => {}
            }
        }
    }
    false
}

/// The holder `tag` names, if it is a task of a worker of `rt`.
fn holder(rt: &RuntimeShared, all: &[Seen], tag: usize) -> Option<Holder> {
    let worker = (0..rt.worker_count()).find(|&i| worker_part(rt.uid_of(i)) == tag & !TASK_MASK)?;
    let task = all
        .iter()
        .find(|w| w.tag == tag && w.here)
        .and_then(|w| w.task);
    Some((worker, tag, task))
}

/// Asks `worker` where the task `tag` names was spawned.
fn ask(rt: &RuntimeShared, worker: usize, tag: usize) -> Option<Location> {
    if tag & TASK_MASK == NO_TASK {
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
    answer.recv_timeout(ANSWER).ok().flatten()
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
                 \"holder\":{\"worker\":1,\"task\":null,\"same_task\":false},\"fix\":\"the holder"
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

    #[test]
    fn a_tag_names_its_worker_and_task() {
        let (a, b) = (worker_part(1) | 7, worker_part(2) | 7);
        assert!(names(a, 7) && !names(a, 8));
        assert!(elsewhere(a, b) && !elsewhere(a, worker_part(1) | NO_TASK));
        // A thread that is no worker's shares its lock with nobody.
        assert!(elsewhere(a, 0));
    }
}
