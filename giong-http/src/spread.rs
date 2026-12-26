//! Moving connections off a worker that has more to do than the others
//! (`Server::spread_connections`).
//!
//! A connection stays on the worker that accepted it, and a new one goes
//! to a worker without regard to what the clients do with it afterwards.
//! Most HTTP clients reuse the connection they used last (Go's `net/http`
//! and Node's `http.Agent` do by default), so the few connections that
//! carry the load can sit on one worker. A slow spell makes that last: on
//! the worker that got behind, requests wait, so its connections are the
//! ones that come back last, and are used next. The worker stays full after
//! the cause is gone, while the others have time to spare.
//!
//! What moves the load is what a server may always do: close a connection
//! after an answer. The client opens another, which another worker may
//! accept. Over HTTP/1.1 the answer says `Connection: close`, so the client
//! sends nothing more on it. Over HTTP/2 a `GOAWAY` that refuses no stream
//! goes out (RFC 9113, section 6.8), and the client closes the connection
//! once its requests are answered; one that does not keeps it until
//! `Server::idle_timeout`. (Some clients still fail requests on such a
//! connection; the documentation of the option names them.)
//!
//! Each worker compares itself with the others that serve the same address,
//! when it answers requests and at most every [`LOOK_EVERY`]. Two things
//! make it the full one, each averaged over a [`WINDOW`] and seen in
//! [`WINDOWS`] of them in a row (a standing difference, not a burst):
//!
//! - Its handlers that wait (for a database, another service) are more than
//!   twice those of the worker with the fewest, and [`MARGIN`] more. A
//!   worker that sleeps less than one [`SPARE`]th of the time does not count
//!   as the one with the fewest: it has no time for more requests.
//! - It hardly ever sleeps, and its tasks that are ready to run are more
//!   than twice those of the worker with the fewest, and [`MARGIN`] more.
//!   Requests that wait for the processor have not been read yet, so the
//!   first count does not see them.
//!
//! How many tasks are ready is a number that rises and falls with every turn
//! of a worker, and a worker that looks at it does so in the middle of a
//! turn. So each worker takes its own average, and the others go by that:
//! averages taken in the same way can be compared. But it takes one only when
//! it answers requests. It may have had nothing to do then, and compute all
//! the time since, or compute only between its answers. So the average of a
//! worker without time to spare (the same [`SPARE`]th) counts as no less than
//! the tasks that were ready when the window began and when it ended. Those
//! two numbers are less exact, but all they can do is keep connections from
//! being closed.
//!
//! While it is full, one answer in [`ANSWERS_PER_CLOSE`] closes its
//! connection, at most one every [`CLOSE_EVERY`]: a new connection costs a
//! TLS handshake. Among handlers that wait, a connection that carries many
//! requests at once (HTTP/2) counts as that many, and stays if its requests
//! would only make the next worker the full one. (Among the tasks that are
//! ready to run it is one, whatever it carries.)
//!
//! Which connection closes matters as much. Ten requests that wait for
//! half a minute each (long polls) make a worker full, and none of them is
//! answered soon. Closing the connections of the short requests beside them
//! would send all of those to other workers and leave the ten. So a worker
//! that is full of handlers that wait closes a connection only after a
//! request that waited at least half as long as they do on average:
//! `waiting = answers per second * wait` (Little's law), so requests like
//! that one are at least half of what makes the worker full.
//!
//! Nor does it help to close connections when the new ones cannot be taken,
//! or come back to the same worker:
//!
//! - The kernel hands a new connection to any of the workers, not to the one
//!   with the least to do. While one of them is held up in a task, or at
//!   `Server::max_connections` (where a new connection costs another client
//!   its idle one, or waits), or memory is low and all refuse them, no
//!   connection is closed.
//! - Clients that choose their port, or workers that share one listening
//!   socket, can lead every new connection back to the full worker. Each time
//!   it has given away twice as many connections as it has and still is full,
//!   it waits twice as long between two closes. (Idle ones included: a
//!   client may have to use up those it keeps before it opens one that
//!   another worker can get.)
//!
//! What a worker shares are a count, an average with its time, and a flag,
//! written by it alone and read by the others. Twice in a window they also
//! read its pulse. ([`giong::Handle::pulse`] can wait for a worker that lost
//! its CPU on the way to sleep, 20 ms at most. Nothing else here waits for
//! another worker.)

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use giong::observe::WorkerState;
use giong::time::turn_clock;

/// How often a worker looks at the others, at most.
const LOOK_EVERY: Duration = Duration::from_millis(5);
/// What is seen is averaged over this long before it counts.
const WINDOW: Duration = Duration::from_millis(100);
/// How many windows in a row must show the worker full.
const WINDOWS: u32 = 2;
/// How many requests more than its share a worker may always have.
const MARGIN: u64 = 4;
/// One answer in this many closes its connection while the worker is full.
const ANSWERS_PER_CLOSE: u32 = 10;
/// The shortest time between two connections closed by one worker.
const CLOSE_EVERY: Duration = Duration::from_millis(10);
/// How many times that doubles at most while closing does not help: then it
/// is 41 seconds.
const DOUBLINGS: u32 = 12;
/// After this many windows in a row that did not show the worker full,
/// closing starts over at [`CLOSE_EVERY`]: a second.
const CALM: u32 = 10;
/// How much of a window a worker may sleep and still count as one that
/// hardly ever does: a twentieth.
const BUSY: u32 = 20;
/// How long a worker's average of its ready tasks counts. One that has not
/// answered for longer has none to compare with.
const FRESH: Duration = Duration::from_secs(1);
/// How much of a window a worker must have slept to count as one with time
/// to spare: a fifth.
const SPARE: u32 = 5;

/// The accept loops that serve one address, one per worker.
struct Group {
    address: String,
    /// When the group was made: where [`Member::ready_at`] counts from.
    since: Instant,
    members: Mutex<Vec<Arc<Member>>>,
    /// Counts the changes of `members`.
    version: AtomicU64,
}

/// One accept loop, as other workers see it. On a cache line of its own:
/// its worker writes `waiting` for each request.
#[repr(align(128))]
struct Member {
    /// Handlers that wait. Written by the member's own worker only.
    waiting: AtomicUsize,
    /// Its average of its ready tasks in its last window, and when that
    /// ended, in milliseconds since [`Group::since`]. Written by its own
    /// worker only.
    ready: AtomicU64,
    ready_at: AtomicU64,
    /// It has `Server::max_connections` open. Written by its own worker only.
    at_limit: AtomicBool,
    handle: giong::Handle,
    worker: usize,
    thread: ThreadId,
}

static GROUPS: Mutex<Vec<std::sync::Weak<Group>>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The group of `address`, made if it has no member yet.
fn group_of(address: String) -> Arc<Group> {
    let mut groups = lock(&GROUPS);
    groups.retain(|group| group.strong_count() != 0);
    let found = groups
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .find(|group| group.address == address);
    found.unwrap_or_else(|| {
        let group = Arc::new(Group {
            address,
            since: Instant::now(),
            members: Mutex::new(Vec::new()),
            version: AtomicU64::new(0),
        });
        groups.push(Arc::downgrade(&group));
        group
    })
}

/// Another worker of the group, as this one has seen it in this window.
struct Peer {
    member: Arc<Member>,
    /// Its `waiting` at each look, added up.
    waiting: u64,
    /// When the window began: its tasks that were ready to run, how long it
    /// had slept in all, and how many tasks it had polled.
    ready: usize,
    slept: Duration,
    polls: u64,
}

impl Peer {
    /// How long the worker slept in a window that was `long`, and how many
    /// tasks were ready to run when it began and when it ended, on average;
    /// `None` if it takes no connections: those it gets wait.
    fn did(&self, long: Duration) -> Option<(Duration, u64)> {
        let pulse = self.member.handle.pulse(self.member.worker);
        // In one task all the time, or busy-polling with nothing to do
        // (`giong::Builder::spin_before_park`).
        let same = pulse.state == WorkerState::Running && pulse.polls == self.polls;
        if self.member.at_limit.load(Relaxed) || same && pulse.polling.is_some() {
            return None;
        }
        let slept = if same && pulse.runnable == 0 {
            long
        } else {
            pulse.idle.saturating_sub(self.slept).min(long)
        };
        Some((slept, (self.ready + pulse.runnable) as u64 / 2))
    }
}

/// A window: when it began, and what the looks since then saw.
struct Window {
    since: Instant,
    looks: u64,
    /// This worker's handlers that wait, and its tasks that are ready to
    /// run, at each look, added up.
    waiting: u64,
    ready: u64,
    slept: Duration,
    peers: Vec<Peer>,
    /// `Group::version` when `peers` was taken.
    version: u64,
}

/// What a window showed, all of it averages.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Seen {
    waiting: u64,
    /// The fewest handlers that wait on another worker with time to spare.
    least_waiting: u64,
    /// How long a handler that waits does so, on average.
    wait: Duration,
    ready: u64,
    /// The fewest tasks ready to run on another worker.
    least_ready: u64,
    /// This worker hardly slept.
    busy: bool,
}

/// What stands for the fewest of a thing on another worker when there is no
/// worker to send connections to.
const NOWHERE: u64 = u64::MAX / 4;

impl Seen {
    /// The worker has more to do than its share, by more than the `moves`
    /// requests that would go elsewhere with a connection.
    fn full(self, moves: u64) -> bool {
        self.waiting > 2 * self.least_waiting + MARGIN + moves || self.queues()
    }

    /// It has more tasks that wait for the processor than its share.
    fn queues(self) -> bool {
        self.busy && self.ready > 2 * self.least_ready + MARGIN
    }

    /// A connection with `moves` requests goes to the worker with the
    /// fewest.
    fn moved(&mut self, moves: u64) {
        self.waiting = self.waiting.saturating_sub(moves);
        self.least_waiting += moves;
        self.ready = self.ready.saturating_sub(1);
        self.least_ready += 1;
    }
}

/// One accept loop's part in spreading its connections. Its connections
/// share it through their slots.
pub(crate) struct Spread {
    member: Arc<Member>,
    group: Arc<Group>,
    /// `Server::min_free_memory`.
    reserve: u64,
    looked: Cell<Instant>,
    window: RefCell<Window>,
    seen: Cell<Seen>,
    /// Windows in a row that showed the worker full, up to [`WINDOWS`].
    full_for: Cell<u32>,
    /// Answers since a connection was last closed, while the worker is
    /// full.
    answers: Cell<u32>,
    closed_at: Cell<Option<Instant>>,
    /// Handlers that waited and ended, in this window.
    ended: Cell<u32>,
    /// Windows in a row that did not show it full.
    calm: Cell<u32>,
    /// Its open connections, the most it had since it became full, and how
    /// many it has given away since then.
    open: Cell<u64>,
    most: Cell<u64>,
    given: Cell<u64>,
    /// Connections closed in all.
    closed: Cell<u64>,
}

/// Adds this worker's accept loop on `address` to the others there. It
/// refuses connections while less than `reserve` bytes of memory are free
/// (`Server::min_free_memory`).
pub(crate) fn join(address: String, reserve: u64) -> Joined {
    let member = Arc::new(Member {
        waiting: AtomicUsize::new(0),
        ready: AtomicU64::new(0),
        ready_at: AtomicU64::new(0),
        at_limit: AtomicBool::new(false),
        handle: giong::handle(),
        worker: giong::worker_id(),
        thread: std::thread::current().id(),
    });
    let group = group_of(address);
    lock(&group.members).push(member.clone());
    group.version.fetch_add(1, SeqCst);
    let now = Instant::now();
    let spread = Rc::new(Spread {
        window: RefCell::new(Window {
            since: now,
            looks: 0,
            waiting: 0,
            ready: 0,
            slept: Duration::ZERO,
            peers: Vec::new(),
            version: 0,
        }),
        member,
        group,
        reserve,
        looked: Cell::new(now),
        seen: Cell::new(Seen::default()),
        full_for: Cell::new(0),
        answers: Cell::new(0),
        closed_at: Cell::new(None),
        ended: Cell::new(0),
        calm: Cell::new(CALM),
        open: Cell::new(0),
        most: Cell::new(0),
        given: Cell::new(0),
        closed: Cell::new(0),
    });
    let source: Weak<dyn giong::observe::Source> = Rc::downgrade(&spread) as _;
    giong::observe::register(source);
    Joined(spread)
}

/// Membership of the group, for as long as the accept loop runs: a worker
/// that accepts no more is nowhere to send connections to.
pub(crate) struct Joined(Rc<Spread>);

impl Joined {
    pub(crate) fn spread(&self) -> Rc<Spread> {
        self.0.clone()
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        let spread = &self.0;
        lock(&spread.group.members).retain(|member| !Arc::ptr_eq(member, &spread.member));
        spread.group.version.fetch_add(1, SeqCst);
    }
}

impl Spread {
    /// Called after `answers` requests of one connection were answered:
    /// whether the connection is to close, so that its client opens another.
    /// `waited` is how long the handlers waited, on average over those that
    /// did, and `moves` says how many requests at a time go elsewhere with
    /// the connection.
    pub(crate) fn closes(
        &self,
        answers: u32,
        waited: Duration,
        moves: impl FnOnce() -> usize,
    ) -> bool {
        let now = turn_clock();
        if now.saturating_duration_since(self.looked.get()) >= LOOK_EVERY {
            self.look(now);
        }
        self.full_for.get() >= WINDOWS && self.closes_now(answers, waited, moves())
    }

    /// How many requests at a time a connection has that had `answered`
    /// answered just now and has `running` handlers left. The numbers of a
    /// moment say little: a client that sends sixty at a time has none
    /// running right after they were answered. So: its part of this worker's
    /// handlers right now, of their average.
    #[cold]
    fn requests_of(&self, answered: usize, running: usize) -> usize {
        let all = self.member.waiting.load(Relaxed) + answered;
        let own = answered + running;
        let average = usize::try_from(self.seen.get().waiting).unwrap_or(usize::MAX);
        own.saturating_mul(average).div_ceil(all.max(1)).max(own)
    }

    /// Whether the connection closes, on a worker that is full.
    #[cold]
    fn closes_now(&self, answers: u32, waited: Duration, moves: usize) -> bool {
        let mut seen = self.seen.get();
        // Requests like this one are not what makes the worker full.
        if waited < seen.wait / 2 && !seen.queues() {
            return false;
        }
        let answers = self.answers.get().saturating_add(answers);
        self.answers.set(answers);
        // What a connection with many requests at once takes along counts as
        // that many connections.
        let moves = u32::try_from(moves).unwrap_or(u32::MAX).max(1);
        if answers < ANSWERS_PER_CLOSE.saturating_mul(moves) || !seen.full(u64::from(moves)) {
            return false;
        }
        // The turn's clock stands still through a turn, and a full worker's
        // turns are long.
        let now = Instant::now();
        let last = self.closed_at.get();
        if last.is_some_and(|at| now.saturating_duration_since(at) < self.close_every()) {
            return false;
        }
        self.closed_at.set(Some(now));
        self.answers.set(0);
        // Every worker would refuse the client's next connection. (Asked
        // last: near the limit each time reads files.)
        if crate::memory::low(self.reserve) {
            return false;
        }
        // The next window shows what came of it. Until then: as if all of it
        // went to the one worker that has the least.
        seen.moved(u64::from(moves));
        self.seen.set(seen);
        self.given.set(self.given.get() + 1);
        self.closed.set(self.closed.get() + 1);
        true
    }

    /// The shortest time between two closes: [`CLOSE_EVERY`], and twice as
    /// long each time it has given away twice as many connections as it has
    /// and still is full.
    fn close_every(&self) -> Duration {
        let times = self.given.get() / (2 * self.most.get()).max(1);
        CLOSE_EVERY * (1 << times.min(u64::from(DOUBLINGS)))
    }

    /// Takes a look at this worker and the others, and judges the window
    /// once it is over.
    #[cold]
    fn look(&self, now: Instant) {
        let last = self.looked.replace(now);
        let mut window = self.window.borrow_mut();
        let window = &mut *window;
        let me = self.member.handle.pulse(self.member.worker);
        let version = self.group.version.load(SeqCst);
        // Nothing was answered for so long that what was seen before says
        // nothing about now. (A turn of a very full worker can take as long:
        // then it did not sleep.)
        let gap = now.saturating_duration_since(last);
        let stale = gap >= FRESH && me.idle.saturating_sub(window.slept) >= gap / SPARE;
        if window.version != version || stale {
            // (Or workers came or went.) From the start, with those there are.
            window.peers = lock(&self.group.members)
                .iter()
                .filter(|member| member.thread != self.member.thread)
                .map(|member| Peer {
                    member: member.clone(),
                    waiting: 0,
                    ready: 0,
                    slept: Duration::ZERO,
                    polls: 0,
                })
                .collect();
            window.version = version;
            self.full_for.set(0);
            self.calm.set(CALM);
            self.ended.set(0);
            window.begin(now, me.idle);
            return;
        }
        window.looks += 1;
        window.waiting += self.member.waiting.load(Relaxed) as u64;
        window.ready += me.runnable as u64;
        for peer in &mut window.peers {
            peer.waiting += peer.member.waiting.load(Relaxed) as u64;
        }
        let long = now.saturating_duration_since(window.since);
        if long < WINDOW {
            return;
        }
        let looks = window.looks;
        let ready = window.ready / looks;
        let clock = millis(now.saturating_duration_since(self.group.since));
        self.member.ready.store(ready, Relaxed);
        self.member.ready_at.store(clock, Relaxed);
        let mut least_waiting = NOWHERE;
        let mut least_ready = NOWHERE;
        for peer in &window.peers {
            let Some((slept, ready)) = peer.did(long) else {
                // It still gets its part of the new connections.
                (least_waiting, least_ready) = (NOWHERE, NOWHERE);
                break;
            };
            let spare = slept >= long / SPARE;
            if spare {
                least_waiting = least_waiting.min(peer.waiting / looks);
            }
            let at = peer.member.ready_at.load(Relaxed);
            if at != 0 && clock.saturating_sub(at) <= millis(FRESH) {
                let average = peer.member.ready.load(Relaxed);
                least_ready = least_ready.min(if spare { average } else { average.max(ready) });
            } else if spare {
                least_ready = 0;
            }
        }
        let waiting = window.waiting / looks;
        self.judge(Seen {
            waiting,
            least_waiting,
            wait: long.saturating_mul(u32::try_from(waiting).unwrap_or(u32::MAX))
                / self.ended.replace(0).max(1),
            ready,
            least_ready,
            busy: me.idle.saturating_sub(window.slept) < long / BUSY,
        });
        window.begin(now, me.idle);
    }

    /// Takes note of what a window showed.
    fn judge(&self, seen: Seen) {
        self.seen.set(seen);
        if !seen.full(0) {
            self.full_for.set(0);
            self.answers.set(0);
            self.calm.set(self.calm.get().saturating_add(1));
            return;
        }
        if self.calm.replace(0) >= CALM {
            self.most.set(0);
            self.given.set(0);
        }
        self.most.set(self.most.get().max(self.open.get()));
        self.full_for.set((self.full_for.get() + 1).min(WINDOWS));
    }

    /// Counts a handler that waits, until what this returns is dropped.
    pub(crate) fn waiting(self: &Rc<Self>) -> Waiting {
        self.count(1, 0);
        Waiting {
            spread: self.clone(),
            since: turn_clock(),
        }
    }

    /// `more` handlers wait than before, after `ended` that waited did not
    /// go on. Only this worker writes the count: no other can come between.
    fn count(&self, more: isize, ended: u32) {
        let count = &self.member.waiting;
        count.store(count.load(Relaxed).wrapping_add_signed(more), Relaxed);
        self.ended.set(self.ended.get().saturating_add(ended));
    }

    /// The accept loop has `open` connections: as many as it may, or not.
    pub(crate) fn connections(&self, open: usize, at_limit: bool) {
        self.open.set(open as u64);
        self.member.at_limit.store(at_limit, Relaxed);
    }
}

impl Window {
    /// A new window. `slept`: how long this worker has in all.
    fn begin(&mut self, now: Instant, slept: Duration) {
        self.since = now;
        self.looks = 0;
        self.waiting = 0;
        self.ready = 0;
        self.slept = slept;
        for peer in &mut self.peers {
            let pulse = peer.member.handle.pulse(peer.member.worker);
            peer.waiting = 0;
            peer.ready = pulse.runnable;
            peer.slept = pulse.idle;
            peer.polls = pulse.polls;
        }
    }
}

impl giong::observe::Source for Spread {
    fn kind(&self) -> &'static str {
        "giong-http connection spreading"
    }

    fn name(&self) -> String {
        self.group.address.clone()
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        let seen = self.seen.get();
        let full = self.full_for.get() >= WINDOWS && self.looked.get().elapsed() < FRESH;
        vec![
            ("waiting", self.member.waiting.load(Relaxed) as u64),
            ("ready", seen.ready),
            ("full", u64::from(full)),
            ("connections_closed", self.closed.get()),
        ]
    }
}

/// A handler that waits; counted until dropped.
pub(crate) struct Waiting {
    spread: Rc<Spread>,
    since: Instant,
}

impl Waiting {
    /// The handler has answered: how long it waited, if it is counted.
    pub(crate) fn end(waiting: Option<Self>) -> Duration {
        waiting.map_or(Duration::ZERO, |waiting| {
            turn_clock().saturating_duration_since(waiting.since)
        })
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.spread.count(-1, 1);
    }
}

/// The handlers of one connection that serves many requests at once
/// (HTTP/2); those that wait are counted until this is dropped.
pub(crate) struct Handlers {
    spread: Rc<Spread>,
    waiting: usize,
    /// Since when it is that many, and how long handlers had waited until
    /// then since one last ended, all of them added up.
    since: Instant,
    waited: Duration,
}

impl Handlers {
    pub(crate) fn new(spread: &Rc<Spread>) -> Self {
        Self {
            spread: spread.clone(),
            waiting: 0,
            since: turn_clock(),
            waited: Duration::ZERO,
        }
    }

    /// Called at the end of each turn of the connection: `waiting` handlers
    /// wait now, and `ended` that did have answered.
    pub(crate) fn count(&mut self, waiting: usize, ended: u32) {
        let now = turn_clock();
        let long = now.saturating_duration_since(self.since);
        let before = u32::try_from(self.waiting).unwrap_or(u32::MAX);
        self.waited = self.waited.saturating_add(long.saturating_mul(before));
        self.since = now;
        let more = waiting.wrapping_sub(self.waiting) as isize;
        self.spread.count(more, ended);
        self.waiting = waiting;
    }

    /// Called after [`count`](Self::count) in a turn that answered `answers`
    /// requests, `ended` of them after their handler had waited: whether the
    /// connection is to close.
    pub(crate) fn closes(&mut self, answers: u32, ended: u32) -> bool {
        // The connection's part in what the worker waits for: its handlers
        // that go on waiting count too, since the client's next requests of
        // that kind go elsewhere.
        let waited = match ended {
            0 => Duration::ZERO,
            ended => std::mem::take(&mut self.waited) / ended,
        };
        let spread = &self.spread;
        spread.closes(answers, waited, || {
            spread.requests_of(answers as usize, self.waiting)
        })
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        self.count(0, 0);
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use super::*;

    const EVEN: Seen = Seen {
        waiting: 100,
        least_waiting: 100,
        wait: Duration::ZERO,
        ready: 100,
        least_ready: 100,
        busy: true,
    };

    /// More than twice what the least loaded worker has, and `MARGIN` more.
    #[test]
    fn full_is_more_than_twice_the_least_and_a_margin() {
        assert!(!EVEN.full(0));
        let waiting = |waiting, least_waiting| Seen {
            waiting,
            least_waiting,
            ..EVEN
        };
        assert!(!waiting(MARGIN, 0).full(0));
        assert!(waiting(MARGIN + 1, 0).full(0));
        assert!(!waiting(200 + MARGIN, 100).full(0));
        assert!(waiting(201 + MARGIN, 100).full(0));
        let ready = |ready, least_ready, busy| Seen {
            ready,
            least_ready,
            busy,
            ..EVEN
        };
        assert!(!ready(MARGIN, 0, true).full(0));
        assert!(ready(MARGIN + 1, 0, true).full(0));
        assert!(!ready(100, 0, false).full(0), "a worker that also sleeps");
        assert!(!ready(200 + MARGIN, 100, true).full(0));
    }

    /// A worker alone has nowhere to send a connection.
    #[test]
    fn a_worker_alone_is_never_full() {
        let alone = Seen {
            waiting: 1 << 40,
            least_waiting: NOWHERE,
            ready: 1 << 40,
            least_ready: NOWHERE,
            ..EVEN
        };
        assert!(!alone.full(0));
    }

    /// A connection that carries most of the load stays: it would only make
    /// the next worker the full one.
    #[test]
    fn a_connection_that_is_the_load_stays() {
        let seen = Seen {
            waiting: 100,
            least_waiting: 0,
            busy: false,
            ..EVEN
        };
        assert!(seen.full(50));
        assert!(!seen.full(100 - MARGIN));
        assert!(!seen.full(100));
    }

    /// Between two windows no more connections leave than even the load out,
    /// wherever they go.
    #[test]
    fn what_was_moved_counts_before_it_is_seen() {
        let mut seen = Seen {
            waiting: 60,
            least_waiting: 0,
            busy: false,
            ..EVEN
        };
        let mut moved = 0;
        while seen.full(10) {
            seen.moved(10);
            moved += 10;
        }
        assert_eq!(moved, 20);
        assert_eq!((seen.waiting, seen.least_waiting), (40, 20));
    }

    /// A worker that is full by the handlers that wait, 10 ms each: runs
    /// `test` with its part, all in one turn, so that it does not look at
    /// itself again.
    fn while_full(reserve: u64, test: impl FnOnce(&Rc<Spread>) + 'static) {
        let run = async move {
            let joined = join("a unit test".into(), reserve);
            let spread = joined.spread();
            spread.full_for.set(WINDOWS);
            spread.calm.set(CALM);
            spread.most.set(1 << 30);
            spread.seen.set(Seen {
                waiting: 1 << 30,
                least_waiting: 0,
                wait: Duration::from_millis(10),
                busy: false,
                ..EVEN
            });
            test(&spread);
        };
        giong::Builder::new().block_on(run).unwrap();
    }

    /// Runs `test` with the parts of two workers that serve the same address,
    /// on the first one, which has seen the other. The other has nothing to
    /// do; it leaves once the sender it is given is dropped.
    fn with_another<F: Future>(
        address: &'static str,
        test: impl FnOnce(Rc<Spread>, OtherWorker) -> F + 'static,
    ) {
        let run = async move {
            let (joined, has_joined) = std::sync::mpsc::channel();
            let (leaves, told) = giong::sync::oneshot::channel::<()>();
            let thread = std::thread::spawn(move || {
                let other = async move {
                    let other = join(address.into(), 0);
                    joined.send(()).unwrap();
                    let _ = told.await;
                    drop(other);
                };
                giong::Builder::new().block_on(other).unwrap();
            });
            has_joined.recv().unwrap();
            let this = join(address.into(), 0);
            let spread = this.spread();
            spread.look(Instant::now());
            assert_eq!(spread.window.borrow().peers.len(), 1);
            test(spread, OtherWorker { leaves, thread }).await;
        };
        giong::Builder::new().block_on(run).unwrap();
    }

    struct OtherWorker {
        leaves: giong::sync::oneshot::Sender<()>,
        thread: std::thread::JoinHandle<()>,
    }

    impl OtherWorker {
        fn leave(self) {
            drop(self.leaves);
            self.thread.join().unwrap();
        }
    }

    /// A worker whose accept loop has ended gets no new connections, so it
    /// is nowhere to send them to, although it has nothing to do.
    #[test]
    fn a_worker_that_accepts_no_more_does_not_count() {
        with_another("a worker that leaves", |spread, other| async move {
            other.leave();
            spread.look(Instant::now());
            assert!(spread.window.borrow().peers.is_empty());
        });
    }

    /// What a worker said of its ready tasks when it last answered counts for
    /// as long as it has time to spare, whatever it does in between. Once it
    /// computes all the time, what the others see counts.
    #[test]
    fn a_worker_without_time_has_what_is_seen_of_it() {
        with_another("a worker that computes", |spread, other| async move {
            let peer = spread.window.borrow().peers[0].member.clone();
            let look = |ready| {
                // It has just answered, and had nothing else to do then.
                let clock = millis(spread.group.since.elapsed());
                peer.ready.store(1, Relaxed);
                peer.ready_at.store(clock, Relaxed);
                if let Some(ready) = ready {
                    spread.window.borrow_mut().peers[0].ready = ready;
                }
                spread.look(Instant::now());
                spread.seen.get().least_ready
            };
            // A window that begins once it sleeps.
            while peer.handle.pulse(peer.worker).state != WorkerState::Parked {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            giong::time::sleep(WINDOW).await;
            look(None);
            giong::time::sleep(WINDOW).await;
            assert_eq!(look(Some(100)), 1);

            for _ in 0..30 {
                drop(peer.handle.spawn_on(peer.worker, || async {
                    loop {
                        let from = Instant::now();
                        while from.elapsed() < Duration::from_micros(100) {
                            std::hint::spin_loop();
                        }
                        giong::yield_now().await;
                    }
                }));
            }
            while peer.handle.pulse(peer.worker).runnable < 30 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            // The window in which it began to compute.
            giong::time::sleep(WINDOW).await;
            look(None);
            giong::time::sleep(WINDOW).await;
            assert!(look(None) >= 30, "{:?}", spread.seen.get());
            other.leave();
        });
    }

    /// After a second or more without an answer, what was seen before and the
    /// one look since are not taken for an average.
    #[test]
    fn a_pause_starts_the_window_again() {
        with_another("a worker that pauses", |spread, other| async move {
            spread.full_for.set(WINDOWS);
            spread.member.waiting.store(100, Relaxed);
            giong::time::sleep(FRESH + LOOK_EVERY).await;
            spread.look(Instant::now());
            assert_eq!(
                (spread.full_for.get(), spread.seen.get()),
                Default::default()
            );
            // The next window counts, and shows it full.
            giong::time::sleep(WINDOW).await;
            spread.look(Instant::now());
            assert_eq!(spread.full_for.get(), 1, "{:?}", spread.seen.get());
            other.leave();
        });
    }

    /// One in ten of the answers whose handlers waited as long as most do,
    /// and not more than one every 10 ms.
    #[test]
    fn one_in_ten_answers_closes() {
        while_full(0, |spread| {
            let wait = Duration::from_millis(5);
            let answers = |moves: usize| {
                let closes = |_: &u32| spread.closes(1, wait, || moves);
                (1..1 << 24).find(closes).unwrap()
            };
            let short = wait - Duration::from_millis(1);
            assert!((0..100).all(|_| !spread.closes(1, short, || 1)));
            assert_eq!(answers(1), 10);
            let first = spread.closed_at.get().unwrap();
            assert!(answers(1) >= 10);
            assert!(spread.closed_at.get().unwrap() - first >= CLOSE_EVERY);
            // A connection with five requests at a time is worth five.
            std::thread::sleep(CLOSE_EVERY);
            assert_eq!(answers(5), 50);
            assert_eq!((spread.closed.get(), spread.given.get()), (3, 3));
            assert_eq!(spread.seen.get().waiting, (1 << 30) - 7);
        });
    }

    /// The handlers of an HTTP/2 connection that breaks are given back, and
    /// one that carries all the load counts as that after each answer.
    #[test]
    fn a_connection_counts_as_what_it_carries_until_it_ends() {
        while_full(0, |spread| {
            let mut handlers = Handlers::new(spread);
            handlers.count(5, 0);
            assert_eq!(spread.member.waiting.load(Relaxed), 5);
            drop(handlers);
            assert_eq!(spread.member.waiting.load(Relaxed), 0);
            assert_eq!(spread.requests_of(1, 0), 1 << 30);
        });
    }

    /// As long as closing does not help, it is done more and more rarely.
    /// What counts is the most connections the worker had, also if they came
    /// after it was full, and it starts over only after a second without need.
    #[test]
    fn closing_to_no_effect_ends() {
        while_full(0, |spread| {
            let full = spread.seen.get();
            let every = |given: u64| {
                spread.given.set(given);
                spread.close_every().as_millis() / CLOSE_EVERY.as_millis()
            };
            for open in [5, 20, 10] {
                spread.connections(open, false);
                spread.judge(full);
            }
            assert_eq!([39, 40, 80, 1 << 40].map(every), [1, 2, 4, 4096]);
            for calm in [CALM - 1, CALM] {
                (0..calm).for_each(|_| spread.judge(EVEN));
                spread.judge(full);
                assert_eq!(spread.given.get() == 0, calm == CALM);
            }
            assert_eq!([19, 20].map(every), [1, 2]);
        });
    }

    /// While memory is low the client's next connection would be refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_closes_while_memory_is_low() {
        // More than any machine has: what is free is always less.
        while_full(u64::MAX - 1, |spread| {
            let wait = Duration::from_millis(10);
            assert!((0..100).all(|_| !spread.closes(1, wait, || 1)));
        });
    }
}
