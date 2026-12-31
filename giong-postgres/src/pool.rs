//! A pool of connections for one worker thread.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::ops::{Deref, DerefMut};
use std::pin::{pin, Pin};
use std::rc::{Rc, Weak};
use std::task::{Poll, Waker};
use std::time::Duration;

use giong::companion::MadeUnder;
use giong::time::Instant;
use giong::JoinHandle;

use crate::client::{Client, Transaction};
use crate::config::Config;
use crate::error::{Error, ErrorKind};
#[cfg(feature = "listen")]
use crate::listen::Listener;
use crate::row::Row;
use crate::types::ToSql;

/// How long a connection's oldest statement may have been running before
/// shared statements avoid that connection.
const STALLED: Duration = Duration::from_millis(5);

/// How long a statement waits before it looks by itself. It is woken when there
/// is room for it, but not for what a task before it leaves, which was woken
/// for that and is no longer polled.
const LOOK: Duration = Duration::from_secs(1);

/// The default of [`Pool::max_pipeline`].
const MAX_PIPELINE: usize = 1024;

/// Connections to one server, for the tasks of one worker thread.
///
/// Make one pool per worker, inside [`giong::Runtime::run`]: nothing is
/// shared between threads, so nothing is locked.
///
/// ```no_run
/// use giong_postgres::{Config, Pool};
///
/// fn main() -> std::io::Result<()> {
///     let config = Config::from_url("postgres://app:secret@db.internal/shop")?;
///     giong::Builder::new().build()?.run(move |_worker| {
///         let pool = Pool::new(config.clone(), 4);
///         async move {
///             let row = pool.query_one("SELECT count(*) FROM orders", &[]).await.unwrap();
///             let n: i64 = row.get(0).unwrap();
///             println!("{n} orders");
///         }
///     })
/// }
/// ```
///
/// [`query`](Self::query) and the other statement methods do not take a
/// connection for themselves: they run on the least busy connection, beside
/// statements from other tasks (pipelining), and the pool opens another
/// connection, up to its maximum, when every open one is busy. That is the
/// fast path for statements that stand alone. On one connection the server
/// answers in order, so a statement waits for those sent before it; the pool
/// steers new statements away from a connection whose oldest statement has
/// been running for more than 5 ms. Run statements known to be slow (reports,
/// migrations) on a connection of their own, from [`get`](Self::get). At most
/// 1024 statements ([`max_pipeline`](Self::max_pipeline)) run on one
/// connection at a time; past that, statements use another connection or
/// wait for room.
///
/// **How many connections.** Because statements pipeline, a few connections
/// keep the server busy: start with the server's cores, shared among the
/// workers' pools. More than that adds no throughput and raises tail latency,
/// since a backend waiting for a core holds up every statement queued on its
/// connection. Statements that wait on disk or on locks need more.
///
/// [`get`](Self::get) takes a connection for one task alone: for a
/// transaction, for session settings (`SET`, `SET ROLE`, temporary tables,
/// advisory locks, `LISTEN`), or for a slow statement. While it is out, no
/// shared statement runs on it. Tasks waiting in `get` are served in the
/// order they came, and shared statements stop using a connection while a
/// `get` waits for it, so `get` is served even when shared statements keep
/// every connection busy; shared statements always keep at least one
/// connection when the pool has room for two. The connection comes back when
/// the [`PooledClient`] is dropped, and its session is reset before anything
/// else runs on it: a transaction left open is rolled back, and if anything
/// was sent on it, `SET SESSION AUTHORIZATION DEFAULT; CLOSE ALL; UNLISTEN *;
/// SELECT pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES; RESET
/// ALL` follows (plus `DEALLOCATE ALL` after an SQL-level `PREPARE`).
/// Settings given to [`Config`] survive the reset; settings made with `SET`
/// do not. These requests are pipelined in front of the next statement, so
/// nobody waits a round trip for them. If the reset fails (an administrator
/// cancelled it, or it took longer than the 30 s that it has, whatever
/// [`Config::statement_timeout`] is), the server ends the session instead of
/// running what comes after it: those statements fail with
/// [`ErrorKind::Closed`], and the pool opens a new connection. Only an error
/// in the reset's first microseconds does not end the session: a cancel
/// request that comes just then, or a statement timeout of a millisecond that
/// the task left. The statements sent behind it fail with the same kind, but
/// may have run in the session of the task before, and the error says so. If
/// the task has changed a setting (with `SET`, or `set_config` in the text of
/// a statement) or may have (with `DO` or `CALL`), its role and settings are
/// reset in a request of their own first: then it takes two such errors in a
/// row for another task's statement to run under them. Only a setting that a
/// function made, called without `set_config` in the statement's text, goes
/// unseen: there one such error is enough.
///
/// **Transactions and session changes never run on the shared
/// connections**, since the statements of other tasks would run inside them
/// or under them. `query`, `query_one`, `query_opt` and `execute` refuse
/// `BEGIN`, `COMMIT`, `ROLLBACK` and the other transaction statements, and
/// all the statement methods refuse statements that change the session
/// (`SET` without `LOCAL`, `RESET`, `DISCARD`, `LISTEN`, `UNLISTEN`,
/// `PREPARE`, `DEALLOCATE`, `DECLARE`, `LOAD`, `CREATE TEMP ...`) and
/// `COPY ... FROM STDIN`, before sending anything ([`ErrorKind::Statement`]).
/// Functions that change the session (`set_config(.., false)`,
/// `pg_advisory_lock`) cannot be recognised this way: call them on a
/// connection from `get`. [`batch_execute`](Self::batch_execute) may carry a
/// whole transaction (`BEGIN; ...; COMMIT`); if a batch leaves one open, its
/// connection is closed, which rolls it back, and the batch and every
/// statement sent on that connection after it fail with
/// [`ErrorKind::Closed`].
///
/// Connections the server closed, or that broke, are left behind as soon as
/// that is noticed, which is when it happens: each connection is read
/// continuously. Of the free connections the one that was used last is used
/// next, behind the reset of its session if that is still on its way: after a
/// task that made hundreds of temporary tables that can take a good part of a
/// second. A connection unused for the [idle timeout](Self::idle_timeout) is
/// closed, and so is one older than the [maximum
/// lifetime](Self::max_lifetime) or whose server refused a write because it
/// is a standby (after a failover), once no statement uses it.
#[derive(Clone)]
pub struct Pool {
    inner: Rc<Inner>,
}

struct Inner {
    config: Config,
    max_size: usize,
    wait_timeout: Duration,
    idle_timeout: Duration,
    max_lifetime: Duration,
    state: Rc<RefCell<State>>,
    /// The pool as `giong::observe` sees it; registered by a weak reference,
    /// so it leaves snapshots when the pool is dropped.
    _observed: Rc<Observed>,
    /// Those of the code that made the pool, which its connections are
    /// opened under: the pool stands for them, whoever uses it.
    grants: MadeUnder,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The task that closes idle connections ends with the pool.
        let reaper = {
            let mut st = self.state.borrow_mut();
            st.stopped = true;
            st.reaper_waker.take()
        };
        if let Some(w) = reaper {
            crate::wake(w);
        }
    }
}

/// Reports the pool's state in `giong::observe` snapshots (and so to
/// giong-mcp).
struct Observed {
    name: String,
    max_size: usize,
    state: Rc<RefCell<State>>,
}

impl giong::observe::Source for Observed {
    fn kind(&self) -> &'static str {
        "postgres pool"
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        let s = stats_of(&self.state.borrow());
        let n = |v: usize| v as u64;
        vec![
            ("max_size", n(self.max_size)),
            ("connections", n(s.connections)),
            ("taken", n(s.taken)),
            ("connecting", n(s.connecting)),
            ("in_flight", n(s.in_flight)),
            ("waiting", n(s.waiting)),
            ("opened", s.opened),
            ("connect_errors", s.connect_errors),
            ("timeouts", s.timeouts),
            ("recycled", s.recycled),
        ]
    }
}

fn stats_of(st: &State) -> PoolStats {
    PoolStats {
        connections: st.shared.len() + st.taken,
        taken: st.taken,
        connecting: st.connecting,
        in_flight: st.shared.iter().map(|m| m.client.in_flight()).sum(),
        waiting: st.waiting,
        opened: st.opened,
        connect_errors: st.connect_errors,
        timeouts: st.timeouts,
        recycled: st.recycled,
    }
}

#[derive(Default)]
struct State {
    /// Open connections that are not taken.
    shared: Vec<Member>,
    /// See [`Pool::max_pipeline`].
    max_pipeline: usize,
    taken: usize,
    connecting: usize,
    waiting: usize,
    /// Tasks of the statement methods waiting for room, oldest first. A task
    /// is taken out and woken when there is room for it; if another was
    /// faster, it goes back to its place.
    shared_waiters: VecDeque<Queued>,
    /// Tasks taken out of `shared_waiters` that have not looked yet: that
    /// much of the free room is theirs. One that does not look is not polled:
    /// it is left out, see [`leave_out`](Self::leave_out).
    called: VecDeque<u64>,
    /// Tasks waiting in `get`, all woken when a connection may have become
    /// free (there are few of them).
    get_waiters: Vec<Waker>,
    /// The tickets of the `get` calls waiting, oldest first: only the oldest
    /// may take a connection. One that is called and does not look is not
    /// polled: it is left out until it is, see [`leave_out`](Self::leave_out).
    queue: VecDeque<u64>,
    /// How often the first of them looked, or was about to.
    looks: u64,
    /// Also numbers `shared_waiters`.
    next_ticket: u64,
    /// Wakers to wake once the state is no longer borrowed.
    to_wake: Vec<Waker>,
    /// The task that closes idle and old connections is running.
    reaper: bool,
    reaper_waker: Option<Waker>,
    /// The pool was dropped.
    stopped: bool,
    /// The last attempt to open a connection failed, and none has opened
    /// since: the error. Meanwhile one attempt runs at a time, and the tasks
    /// that waited through it get its error.
    failing: Option<Error>,
    /// Attempts to open a connection that failed in a row.
    failures_in_row: u32,
    /// While opening connections fails and none is open, calls fail at once
    /// with `failing` until then, rather than try again (see
    /// [`connect_backoff`]).
    retry_at: Option<Instant>,
    /// How often `failing` was set.
    failures: u64,
    opened: u64,
    /// Attempts to open a connection that failed.
    connect_errors: u64,
    timeouts: u64,
    recycled: u64,
}

/// A task in [`State::shared_waiters`].
struct Queued {
    /// Counts up, so that the queue is sorted by it.
    id: u64,
    waker: Waker,
}

/// A connection among the shared ones.
struct Member {
    client: Rc<Client>,
    /// Kept free for a task waiting in `get`: shared statements do not use it.
    draining: bool,
    /// The requests that reset its session when it came back from a task:
    /// how many, and how many the connection had been sent with them. They
    /// are mostly done before the next statement reaches the server, which
    /// is sent behind them; after a task that made hundreds of temporary
    /// tables the statement waits until they are dropped.
    reset: (u64, u64),
    /// When it was last lent or came back. Of the connections that are free
    /// the last one used is used next: its server process has what it needs
    /// in its caches, and those that a quiet time has no use for get old
    /// enough to be closed.
    used: Instant,
    /// When it is to be closed, however busy it is.
    expires: Instant,
}

impl Member {
    /// No statement method is using it: nobody else holds it.
    fn is_free(&self) -> bool {
        Rc::strong_count(&self.client) == 1
    }

    /// The requests in flight but for those that reset its session, which the
    /// pool sent and nobody waits for.
    fn statements(&self) -> usize {
        let in_flight = self.client.in_flight();
        let answered = self.client.requests().saturating_sub(in_flight as u64);
        let (reset, sent) = self.reset;
        in_flight.saturating_sub(sent.saturating_sub(answered).min(reset) as usize)
    }

    /// The server has more to do on it than to reset a session: the statement
    /// of somebody who stopped waiting, for one, which can take any time.
    fn is_answering(&self) -> bool {
        self.statements() > 0
    }

    /// To be closed once free: too old, or its server is a standby.
    fn is_retiring(&self, now: Instant) -> bool {
        now >= self.expires || self.client.should_retire()
    }

    /// How many more statements of the statement methods it takes.
    ///
    /// The tasks holding the connection count, not only the requests sent:
    /// tasks waiting for a statement to be prepared have sent nothing yet.
    /// Abandoned requests count too, though nobody holds them; those that
    /// reset the session do not.
    fn free_room(&self, now: Instant, max_pipeline: usize) -> usize {
        if self.draining || self.is_retiring(now) {
            return 0;
        }
        let users = Rc::strong_count(&self.client) - 1;
        max_pipeline.saturating_sub(users.max(self.statements()))
    }

    /// Busy only with requests whose tasks stopped waiting (a timeout
    /// dropped them): their answers free it, which only
    /// `Client::wake_when_idle` announces.
    fn is_owed_nobody(&self) -> bool {
        self.is_free() && self.client.in_flight() > 0
    }
}

/// How long calls fail at once after `failures` attempts to open a
/// connection failed in a row with none open: 10 ms doubling to 1 s, less a
/// random part of up to half, so that the pools of many workers and
/// processes do not try again together.
fn connect_backoff(failures: u32) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let full = Duration::from_millis(10)
        .saturating_mul(1 << failures.saturating_sub(1).min(7))
        .min(Duration::from_secs(1));
    // Not for secrets: only spreads the attempts. The standard library
    // seeds each RandomState differently.
    let seed = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    full - (full / 2).mul_f64((seed % 1024) as f64 / 1024.0)
}

impl State {
    /// Room for one more connection: below the maximum, and, while opening
    /// connections fails, no attempt under way.
    fn room(&self, max: usize) -> bool {
        self.shared.len() + self.taken + self.connecting < max
            && (self.failing.is_none() || self.connecting == 0)
    }

    /// Wakes every waiting task (later, see `to_wake`), to look again.
    fn wake_all(&mut self) {
        self.called.extend(self.shared_waiters.iter().map(|w| w.id));
        self.to_wake
            .extend(self.shared_waiters.drain(..).map(|w| w.waker));
        self.to_wake.append(&mut self.get_waiters);
    }

    /// Wakes the tasks waiting in `get`.
    fn wake_gets(&mut self) {
        let gets = std::mem::take(&mut self.get_waiters);
        self.to_wake.extend(gets);
    }

    /// How many more statements the statement methods may send now, or
    /// connections they may open for one.
    fn free_room(&self, now: Instant, max: usize) -> usize {
        let limit = self.max_pipeline;
        let open = self
            .shared
            .iter()
            .map(|m| m.free_room(now, limit))
            .sum::<usize>();
        open + usize::from(self.room(max))
    }

    /// Wakes the tasks of the statement methods that have waited longest, as
    /// many as there is room for.
    fn call_shared(&mut self, now: Instant, max: usize) {
        if self.shared_waiters.is_empty() {
            return;
        }
        let mut free = self.free_room(now, max);
        if free == 0 && self.called.is_empty() && self.shared.iter().any(Member::is_owed_nobody) {
            // The oldest is told when such a connection has its answers
            // (see `acquire`): it may be another task than before.
            free = 1;
        }
        while self.called.len() < free {
            let Some(w) = self.shared_waiters.pop_front() else {
                break;
            };
            self.called.push_back(w.id);
            self.to_wake.push(w.waker);
        }
    }

    /// Whether a task of the statement methods that has not waited yet may
    /// take room: no other waits for it.
    fn may_go_first(&self, now: Instant, max: usize) -> bool {
        self.shared_waiters.is_empty()
            && (self.called.is_empty() || self.called.len() < self.free_room(now, max))
    }

    /// Puts a waiting task in its place.
    fn queue_shared(&mut self, id: u64, waker: Waker) {
        let i = self.shared_waiters.partition_point(|w| w.id < id);
        self.shared_waiters.insert(i, Queued { id, waker });
    }

    /// Takes a task out of the queue, when it looks for room or gives up.
    /// Returns whether it was called, or is next: whether it may take room.
    fn unqueue_shared(&mut self, id: u64, now: Instant, max: usize) -> bool {
        if let Some(i) = self.called.iter().position(|&called| called == id) {
            self.called.remove(i);
            return true;
        }
        let place = self.shared_waiters.binary_search_by_key(&id, |w| w.id);
        if let Ok(i) = place {
            self.shared_waiters.remove(i);
        }
        // Or it was called, and left out as it did not look.
        let (Ok(i) | Err(i)) = place;
        i == 0 && self.called.len() < self.free_room(now, max)
    }

    /// The connection for a task of `get`: one that nobody else holds, busy
    /// at most with requests whose tasks stopped waiting (and only briefly),
    /// draining ones first; of several, the one that was used last (see
    /// [`Member::used`]).
    fn free(&self, now: Instant) -> Option<usize> {
        self.shared
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.is_free()
                    && !m.is_retiring(now)
                    && (m.client.in_flight() == 0 || m.client.waiting_for(now) <= STALLED)
            })
            .min_by_key(|(_, m)| (m.is_answering(), !m.draining, Reverse(m.used)))
            .map(|(i, _)| i)
    }

    /// The task that goes before one that waits, if there is room or a
    /// connection for it that it has not taken. `ticket` is that of the one that
    /// waits, in `get`.
    fn first(
        &mut self,
        waits: Waiter,
        ticket: Option<u64>,
        now: Instant,
        max: usize,
    ) -> Option<First> {
        if waits == Waiter::Shared && self.free_room(now, max) > 0 {
            // Nobody was, if only the oldest was told that a connection has its
            // answers (see `acquire`).
            self.call_shared(now, max);
            return self.called.front().map(|&id| First::Statement(id));
        }
        let get = *self.queue.front().filter(|&&get| Some(get) != ticket)?;
        let free = self.free(now);
        let for_it = match waits {
            Waiter::Get => free.is_some() || self.room(max),
            // Set aside for it.
            Waiter::Shared => free.is_some_and(|i| self.shared[i].draining),
        };
        for_it.then_some(First::Get(get, self.looks))
    }

    /// Goes on without the task that [`first`](Self::first) named, unless it has
    /// looked since. It is back in its place when it looks.
    fn leave_out(&mut self, first: First, now: Instant, max: usize) {
        match first {
            First::Statement(id) if self.called.front() == Some(&id) => {
                self.called.pop_front();
                self.call_shared(now, max);
            }
            First::Get(id, looks) if self.queue.front() == Some(&id) && self.looks == looks => {
                self.queue.pop_front();
                self.rebalance(now, max);
                self.wake_gets();
            }
            _ => {}
        }
    }

    /// Why a task waited in vain, and what to do about it.
    fn why_none_is_free(&self, max: usize) -> String {
        let open = self.shared.len() + self.taken;
        let all = match open {
            n if n == max => format!("all {max} are"),
            n => format!("all that are open ({n} of {max}) are"),
        };
        let mut why = match self.taken {
            _ if open == 0 => "none is open".to_owned(),
            n if n == open => format!("{all} taken with Pool::get"),
            n => format!("{all} taken or busy ({n} taken with Pool::get)"),
        };
        match self.connecting {
            0 => {}
            1 => why += ", one is being opened",
            n => why += &format!(", {n} are being opened"),
        }
        if let Some(e) = &self.failing {
            let (code, what) = (e.giong_code(), e.what());
            let what = what.trim_end_matches('.');
            why += &format!(", and the last attempt to open one failed ({code}: {what})");
        }
        why += if open == 0 || self.failing.is_some() {
            ". Check that the server is up and lets the pool in: a larger max_size does not help"
        } else {
            ". Raise the pool's max_size (the server's max_connections allowing), look for \
             transactions or connections from Pool::get held too long, or raise Pool::wait_timeout"
        };
        why
    }

    /// Lets the free connections unused for `after` give back what they can
    /// build again (a TLS connection's record keys, see `Client::rest`).
    fn rest(&self, now: Instant, after: Duration) {
        for m in &self.shared {
            if m.is_free()
                && m.client.in_flight() == 0
                && now.saturating_duration_since(m.used) >= after
            {
                m.client.rest();
            }
        }
    }

    /// Closes the shared connections that broke, and the free ones that are
    /// idle, too old, or on a standby.
    fn sweep(&mut self, now: Instant, idle_timeout: Duration) {
        let before = self.shared.len();
        let mut recycled = 0;
        self.shared.retain(|m| {
            if m.client.is_closed() {
                return false;
            }
            let stale = m.is_free()
                && (m.is_retiring(now)
                    || (m.client.in_flight() == 0
                        && now.saturating_duration_since(m.used) >= idle_timeout));
            recycled += u64::from(stale);
            !stale
        });
        self.recycled += recycled;
        if self.shared.len() != before {
            // Room for a new connection, or fewer to drain.
            self.wake_all();
        }
    }

    /// Marks as many shared connections draining as tasks wait in `get`,
    /// leaving at least one to the statement methods when the pool has room
    /// for two.
    fn rebalance(&mut self, now: Instant, max: usize) {
        let target = match self.queue.len() {
            0 => 0,
            n if max == 1 => n.min(self.shared.len()),
            n => n.min(self.shared.len().saturating_sub(1)),
        };
        let mut draining = self.shared.iter().filter(|m| m.draining).count();
        while draining < target {
            // The least used one, so that it drains soonest.
            let next = self
                .shared
                .iter_mut()
                .filter(|m| !m.draining)
                .min_by_key(|m| (Rc::strong_count(&m.client), m.client.in_flight()));
            let Some(m) = next else { break };
            m.draining = true;
            draining += 1;
        }
        if draining > target {
            for m in self.shared.iter_mut().filter(|m| m.draining) {
                if draining == target {
                    break;
                }
                m.draining = false;
                draining -= 1;
            }
            self.call_shared(now, max);
            self.wake_gets();
        }
    }

    fn remove_ticket(&mut self, ticket: u64) {
        if let Some(i) = self.queue.iter().position(|&t| t == ticket) {
            self.queue.remove(i);
        }
    }
}

/// What a pool is doing, from [`Pool::stats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolStats {
    /// Open connections, taken or not.
    pub connections: usize,
    /// Connections taken with [`Pool::get`].
    pub taken: usize,
    /// Connections being opened.
    pub connecting: usize,
    /// Requests sent on the shared connections and not answered yet.
    pub in_flight: usize,
    /// Tasks waiting for a connection.
    pub waiting: usize,
    /// Connections opened since the pool was made.
    pub opened: u64,
    /// Attempts to open a connection that failed.
    pub connect_errors: u64,
    /// Waits that ended with [`ErrorKind::PoolTimeout`].
    pub timeouts: u64,
    /// Connections the pool closed although they worked: idle longer than
    /// the [idle timeout](Pool::idle_timeout), older than the [maximum
    /// lifetime](Pool::max_lifetime), or on a server that turned out to be a
    /// standby.
    pub recycled: u64,
}

enum Decision<T> {
    Ready(T),
    Connect,
    Wait,
}

/// Which list a waiting task is in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiter {
    Shared,
    Get,
}

/// Who goes before a task that waits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum First {
    /// A statement that was called, and has not looked yet.
    Statement(u64),
    /// The first in line of `get`, with [`State::looks`].
    Get(u64, u64),
}

/// An attempt to open a connection, in a task of the pool's own. The pool counts
/// it, and all wait for it while none can be opened: so it cannot be left to
/// the future that asked for it, which may be kept without being polled again.
struct Attempt {
    pool: Pool,
    /// Where the task that asked for it takes the connection.
    to: Rc<Handover>,
}

/// What an [`Attempt`] ended with, until it is taken.
#[derive(Default)]
struct Handover {
    result: RefCell<Option<Result<Client, Error>>>,
    waker: Cell<Option<Waker>>,
}

impl Attempt {
    async fn run(self) {
        let result = Client::connect(&self.pool.inner.config).await;
        self.pool.record(result.as_ref().err());
        let opened = result.is_ok();
        *self.to.result.borrow_mut() = Some(result);
        if let Some(w) = self.to.waker.take() {
            crate::wake(w);
        }
        if opened {
            // Two turns to take it, as in `let_called_look`.
            giong::yield_now().await;
            giong::yield_now().await;
        }
    }
}

impl Drop for Attempt {
    /// However it ended, the pool counts it no longer. A connection that was
    /// not taken, as the future that asked for it was dropped or is not
    /// polled, is for the others.
    fn drop(&mut self) {
        let left = self.to.result.borrow_mut().take_if(|r| r.is_ok());
        if let Some(Ok(client)) = left {
            self.pool.share(client);
        }
        let mut st = self.pool.inner.state.borrow_mut();
        st.connecting -= 1;
        st.wake_all();
        drop(st);
        self.pool.flush_wakes();
    }
}

/// Ends the task of an [`Attempt`] when the future that asked for it has the
/// connection, or is dropped.
struct Opening(JoinHandle<()>);

impl Drop for Opening {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Counts a task as waiting from its first wait until it gets a connection
/// or gives up. A task of the statement methods that leaves passes its turn
/// on: it may have been woken for room it will not use.
struct Waiting<'a> {
    pool: &'a Pool,
    /// Its place among the tasks of the statement methods; `None` in `get`.
    id: Option<u64>,
    /// It is in [`State::shared_waiters`], or was called and has not looked
    /// yet.
    queued: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut st = self.pool.inner.state.borrow_mut();
        st.waiting -= 1;
        if let Some(id) = self.id {
            let (now, max) = (Instant::now(), self.pool.inner.max_size);
            if self.queued {
                st.unqueue_shared(id, now, max);
            }
            st.call_shared(now, max);
        }
        drop(st);
        self.pool.flush_wakes();
    }
}

/// A `get` call's place in the queue, given up however the call ends.
struct Ticket<'a> {
    pool: &'a Pool,
    id: Cell<Option<u64>>,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let mut st = self.pool.inner.state.borrow_mut();
            st.remove_ticket(id);
            st.rebalance(Instant::now(), self.pool.inner.max_size);
            // The next one in the queue may go now.
            st.wake_gets();
            drop(st);
            self.pool.flush_wakes();
        }
    }
}

impl Pool {
    /// A pool of at most `max_size` connections to the server in `config`.
    /// Connections are opened when needed, not here.
    ///
    /// When opening one fails, the pool opens one at a time until one
    /// succeeds, and tasks that waited through a failed attempt, with no
    /// connection open to wait for, get its error at once: while the server
    /// is down, a burst of calls makes one attempt, not one each. With no
    /// connection open, calls after a failed attempt also get its error at
    /// once for a pause that starts at 10 ms and doubles with each failure
    /// in a row up to 1 s (less a random part of up to half, so that many
    /// pools do not try together); the first call after the pause tries
    /// again, and the first success ends it.
    ///
    /// Size it from the server's `max_connections`: the pools of all workers
    /// of all processes together must stay below it.
    ///
    /// # Panics
    ///
    /// Panics if `max_size` is 0.
    pub fn new(config: Config, max_size: usize) -> Self {
        assert!(
            max_size > 0,
            "a pool needs room for at least one connection"
        );
        #[cfg(feature = "tls")]
        config.keep_system_roots();
        let state = Rc::new(RefCell::new(State {
            max_pipeline: MAX_PIPELINE,
            ..State::default()
        }));
        let observed = Rc::new(Observed {
            name: config.describe(),
            max_size,
            state: Rc::clone(&state),
        });
        let source: Weak<dyn giong::observe::Source> = Rc::downgrade(&observed) as _;
        giong::observe::register(source);
        Self {
            inner: Rc::new(Inner {
                config,
                max_size,
                wait_timeout: Duration::from_secs(5),
                idle_timeout: Duration::from_secs(10 * 60),
                max_lifetime: Duration::from_secs(30 * 60),
                state,
                _observed: observed,
                grants: MadeUnder::new(),
            }),
        }
    }

    fn settings(&mut self, what: &str) -> &mut Inner {
        Rc::get_mut(&mut self.inner)
            .unwrap_or_else(|| panic!("set the {what} before cloning the pool"))
    }

    /// The longest a task waits for a connection when all `max_size` are
    /// taken or busy: 5 seconds by default. A longer wait fails with
    /// [`ErrorKind::PoolTimeout`]. A task that opens a new connection waits
    /// for it up to [`Config::connect_timeout`] instead.
    ///
    /// A wait longer than a century (`Duration::MAX`) counts as a
    /// century: no limit.
    ///
    /// # Panics
    ///
    /// Panics if other clones of this pool exist; set it right after
    /// [`new`](Self::new).
    pub fn wait_timeout(mut self, timeout: Duration) -> Self {
        self.settings("wait timeout").wait_timeout =
            timeout.min(Duration::from_secs(100 * 365 * 24 * 3600));
        self
    }

    /// The most statements the statement methods ([`query`](Self::query) and
    /// the others) keep on one connection at a time: 1024 by default. When
    /// every connection has that many, further ones wait in the pool, up to
    /// the [wait timeout](Self::wait_timeout), in the order they came.
    ///
    /// A statement that waits in the pool is given up when its future is
    /// dropped or its wait times out. One that was sent cannot be taken
    /// back: the server runs it although nobody wants the answer any more.
    /// So with the default, a server that slows down collects work for
    /// callers that have left: 1024 statements of 10 ms are ten seconds of
    /// it on each connection. When those callers try again, a service can
    /// stay down after its server has recovered.
    ///
    /// To prevent that, set this **together with
    /// [`wait_timeout`](Self::wait_timeout)**, so that
    ///
    /// limit × time of one statement + wait timeout < time your callers wait
    ///
    /// with the time a statement takes when the server is slow, if callers
    /// are to be answered then too. The limit alone does not do it, since
    /// statements then wait in the pool until they are too late. For callers
    /// that wait a second and statements that take up to 30 ms:
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use giong_postgres::{Config, Pool};
    /// # fn pool(config: Config) -> Pool {
    /// Pool::new(config, 8)
    ///     .max_pipeline(16)
    ///     .wait_timeout(Duration::from_millis(300))
    /// # }
    /// ```
    ///
    /// Do not go lower than the rule asks. Statements much faster than the
    /// round trip to the server are answered at most `statements` at a time
    /// per round trip and connection: with statements of 0.05 ms and 512
    /// clients, a limit of 16 cost a pool up to 17% of its throughput, one
    /// of 2 up to 51%.
    ///
    /// # Panics
    ///
    /// Panics if `statements` is 0, or if other clones of this pool exist;
    /// set it right after [`new`](Self::new).
    pub fn max_pipeline(mut self, statements: usize) -> Self {
        assert!(
            statements > 0,
            "a pool's connections need room for at least one statement"
        );
        let inner = self.settings("maximum pipeline");
        inner.state.borrow_mut().max_pipeline = statements;
        self
    }

    /// How long a connection may sit unused before the pool closes it: 10
    /// minutes by default. The pool opens connections again when it needs
    /// them, so a burst does not hold the server's connections forever.
    ///
    /// # Panics
    ///
    /// Panics if other clones of this pool exist; set it right after
    /// [`new`](Self::new).
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.settings("idle timeout").idle_timeout = timeout;
        self
    }

    /// How long a connection may live: 30 minutes by default, less up to a
    /// tenth at random so that the connections of a pool do not all close at
    /// once. An older connection is closed as soon as no statement uses it,
    /// and replaced when needed, so that connections follow DNS changes and
    /// failovers, and the server's per-connection memory is given back.
    ///
    /// # Panics
    ///
    /// Panics if other clones of this pool exist; set it right after
    /// [`new`](Self::new).
    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.settings("maximum lifetime").max_lifetime = lifetime;
        self
    }

    /// Runs a statement on a shared connection and returns its rows; see
    /// [`Client::query`]. Statements that control a transaction or change
    /// the session are refused ([`ErrorKind::Statement`]): run them on a
    /// connection from [`get`](Self::get).
    ///
    /// Not cancel safe: if the future is dropped, the statement may still run
    /// on the server, and what it changes stays; the pool and its connections
    /// stay usable.
    pub async fn query(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Vec<Row>, Error> {
        refuse_on_shared(sql, false)?;
        let client = self.shared().await?;
        let batch = self.inner.config.batch_reads && is_select(sql);
        client.query_shared(sql, params, batch).await
    }

    /// [`query`](Self::query), with the result in `arena`; see
    /// [`Client::query_in`]. Built with the `allocator-api` feature (Rust
    /// 1.100).
    ///
    /// Not cancel safe, like [`query`](Self::query).
    #[cfg(feature = "allocator-api")]
    pub async fn query_in(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
        arena: &giong::arena::Arena,
    ) -> Result<Vec<Row, giong::arena::Arena>, Error> {
        refuse_on_shared(sql, false)?;
        let client = self.shared().await?;
        let batch = self.inner.config.batch_reads && is_select(sql);
        client.query_shared_in(sql, params, batch, arena).await
    }

    /// Runs a statement that returns exactly one row; see
    /// [`Client::query_one`]. Refuses the statements [`query`](Self::query)
    /// refuses.
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn query_one(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Row, Error> {
        refuse_on_shared(sql, false)?;
        let client = self.shared().await?;
        let batch = self.inner.config.batch_reads && is_select(sql);
        crate::client::one_row(client.query_shared(sql, params, batch).await?)
    }

    /// Runs a statement that returns at most one row; see
    /// [`Client::query_opt`]. Refuses the statements [`query`](Self::query)
    /// refuses.
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn query_opt(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Option<Row>, Error> {
        refuse_on_shared(sql, false)?;
        let client = self.shared().await?;
        let batch = self.inner.config.batch_reads && is_select(sql);
        crate::client::at_most_one_row(client.query_shared(sql, params, batch).await?)
    }

    /// Runs a statement and returns the number of rows it changed; see
    /// [`Client::execute`]. Refuses the statements [`query`](Self::query)
    /// refuses.
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn execute(&self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, Error> {
        refuse_on_shared(sql, false)?;
        let client = self.shared().await?;
        client.execute(sql, params).await
    }

    /// Runs several statements without parameters; see
    /// [`Client::batch_execute`].
    ///
    /// The batch may hold a whole transaction, `BEGIN; ...; COMMIT`. If it
    /// leaves one open, the connection is closed, which rolls the
    /// transaction back, and the batch fails with [`ErrorKind::Closed`], as
    /// do the statements other tasks sent on that connection after it: they
    /// would otherwise have run inside the transaction. Statements that
    /// change the session (`SET` without `LOCAL`, `LISTEN`,
    /// `COPY ... FROM STDIN` and the others listed on [`Pool`]) are refused
    /// before anything is sent ([`ErrorKind::Statement`]).
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn batch_execute(&self, sql: &str) -> Result<(), Error> {
        refuse_on_shared(sql, true)?;
        let client = self.shared().await?;
        client.batch_execute(sql).await
    }

    /// Opens a connection of its own to the pool's server, outside the
    /// pool's connections, and listens to `channel` on it: a [`Listener`]
    /// whose [`recv`](Listener::recv) returns the notifications sent to the
    /// channel with `NOTIFY channel, 'payload'` or
    /// `SELECT pg_notify('channel', 'payload')`. Built with the `listen`
    /// feature.
    ///
    /// The channel name is taken as it is (quoted), as `pg_notify` takes
    /// it: `"Jobs"` and `"jobs"` are two channels. Notifications sent once
    /// this returns are received; read the state they report on after it
    /// returns, so that no change falls in between.
    ///
    /// Fails as [`Client::connect`] does, with [`ErrorKind::Statement`] for
    /// a channel name that is empty, longer than 63 bytes or contains a NUL
    /// byte (nothing is sent), and with the server's error if it refuses
    /// `LISTEN` (a standby does).
    ///
    /// Cancel safe: if the future is dropped, the connection being opened is
    /// closed.
    #[cfg(feature = "listen")]
    pub async fn listen(&self, channel: &str) -> Result<Listener, Error> {
        Listener::open(
            self.inner.config.clone(),
            self.inner.grants.clone(),
            channel,
        )
        .await
    }

    /// A connection with the pool's settings, outside the pool and its size
    /// and under its grants: giong-durable renews its lease on one when every
    /// connection of the pool is taken.
    #[doc(hidden)]
    pub async fn connect_outside(&self) -> Result<Client, Error> {
        let connect = Client::connect(&self.inner.config);
        self.inner.grants.run(connect).await
    }

    /// Takes a connection for this task alone, for a transaction, session
    /// settings or a slow statement:
    ///
    /// ```no_run
    /// # async fn f(pool: &giong_postgres::Pool) -> Result<(), giong_postgres::Error> {
    /// let mut conn = pool.get().await?;
    /// let tx = conn.transaction().await?;
    /// tx.execute("INSERT INTO audit (what) VALUES ($1)", &[&"signup"]).await?;
    /// tx.commit().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Waits up to the [wait timeout](Self::wait_timeout) when every
    /// connection is taken or busy and the pool is full. Tasks waiting here
    /// are served in the order they came, and statements that wait for a
    /// connection go before a task that asks for one anew. A future that is
    /// not polled when its turn comes is passed over until it is. The session
    /// is reset when the connection comes back (see [`Pool`]).
    ///
    /// Cancel safe: if the future is dropped, no connection is taken, and the
    /// place in line goes to the next task.
    pub async fn get(&self) -> Result<PooledClient, Error> {
        let ticket = Ticket {
            pool: self,
            id: Cell::new(None),
        };
        let max = self.inner.max_size;
        let taken = self
            .acquire(Some(&ticket), |st, now| {
                let mine = ticket.id.get();
                let first = st.queue.front().copied();
                let first = first.filter(|&t| mine.map_or(true, |mine| t < mine));
                let free = st.free(now);
                if first.is_none() {
                    let decision = if let Some(i) = free {
                        let m = st.shared.swap_remove(i);
                        st.taken += 1;
                        let Ok(client) = Rc::try_unwrap(m.client) else {
                            unreachable!("checked: nobody else holds it")
                        };
                        Some(Decision::Ready((client, m.expires, m.reset)))
                    } else if st.room(max) {
                        st.connecting += 1;
                        Some(Decision::Connect)
                    } else {
                        None
                    };
                    if let Some(decision) = decision {
                        if let Some(id) = ticket.id.take() {
                            st.remove_ticket(id);
                        }
                        st.rebalance(now, max);
                        // The next in the queue may find a connection too.
                        st.wake_gets();
                        return decision;
                    }
                }
                let id = mine.unwrap_or_else(|| {
                    st.next_ticket += 1;
                    st.next_ticket
                });
                ticket.id.set(Some(id));
                let place = st.queue.partition_point(|&t| t < id);
                if st.queue.get(place) != Some(&id) {
                    st.queue.insert(place, id);
                }
                st.rebalance(now, max);
                Decision::Wait
            })
            .await?;
        let (client, expires, reset) = match taken {
            Ok(taken) => taken,
            Err(new) => {
                self.inner.state.borrow_mut().taken += 1;
                (new, self.expiry(), (0, 0))
            }
        };
        client.set_shared(false);
        client.begin_lease();
        Ok(PooledClient {
            requests: client.requests(),
            client: Some(client),
            expires,
            reset,
            pool: self.clone(),
        })
    }

    /// The pool's current state and counters.
    pub fn stats(&self) -> PoolStats {
        stats_of(&self.inner.state.borrow())
    }

    /// When a connection opened now is to be closed: the maximum lifetime,
    /// less up to a tenth of it.
    fn expiry(&self) -> Instant {
        use std::hash::{BuildHasher, Hasher};
        let life = self.inner.max_lifetime;
        // Not for secrets: only spreads the closing times. The standard
        // library seeds each RandomState differently.
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let jitter = life / 10_000 * u32::try_from(seed % 1000).unwrap_or(0);
        // A lifetime too long for the clock (`Duration::MAX`) means none.
        Instant::now()
            .checked_add(life - jitter)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(100 * 365 * 24 * 3600))
    }

    /// The least busy shared connection, or a new one if every open one is
    /// busy and there is room.
    ///
    /// A connection whose oldest statement has been running for more than
    /// [`STALLED`] is passed over while another will do: statements queue
    /// behind it in order, so a slow one would hold up everything sent after
    /// it on that connection. Connections kept for a task waiting in `get`
    /// and connections about to be closed are not used.
    async fn shared(&self) -> Result<Lent<'_>, Error> {
        let max = self.inner.max_size;
        let client = self
            .acquire(None, |st, now| {
                let room = st.room(max);
                let limit = st.max_pipeline;
                // Busy means used by other tasks right now.
                let best = st
                    .shared
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| {
                        m.free_room(now, limit) > 0 && m.client.waiting_for(now) <= STALLED
                    })
                    .min_by_key(|(_, m)| {
                        let users = Rc::strong_count(&m.client);
                        (users, m.is_answering(), Reverse(m.used))
                    })
                    .map(|(i, m)| (i, m.is_free()));
                let pick = match best {
                    Some((i, free)) if free || !room => Some(i),
                    _ if room => {
                        st.connecting += 1;
                        return Decision::Connect;
                    }
                    // Every usable connection is stalled and the pool is
                    // full: the one whose oldest statement has waited least,
                    // which is the one most likely to be moving.
                    _ => st
                        .shared
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| m.free_room(now, limit) > 0)
                        .min_by_key(|(_, m)| m.client.waiting_for(now))
                        .map(|(i, _)| i),
                };
                match pick {
                    Some(i) => {
                        let m = &mut st.shared[i];
                        m.used = now;
                        Decision::Ready(m.client.clone())
                    }
                    None => Decision::Wait,
                }
            })
            .await?;
        let client = match client {
            Ok(c) => c,
            Err(new) => self.share(new),
        };
        Ok(Lent {
            pool: self,
            client: Some(client),
        })
    }

    /// Puts a new connection among the shared ones.
    fn share(&self, new: Client) -> Rc<Client> {
        new.set_shared(true);
        let c = Rc::new(new);
        let member = Member {
            client: c.clone(),
            draining: false,
            reset: (0, 0),
            used: Instant::now(),
            expires: self.expiry(),
        };
        let mut st = self.inner.state.borrow_mut();
        st.shared.push(member);
        // Room for other waiting statements too.
        st.wake_all();
        drop(st);
        self.flush_wakes();
        c
    }

    /// Opens a connection for this task (see [`Attempt`]). `None` when this
    /// future was not polled while the connection was there, and the others
    /// have it.
    ///
    /// Takes no longer than the connect timeout. If the future is dropped, the
    /// connection being opened is closed.
    async fn open(&self) -> Result<Option<Client>, Error> {
        let to = Rc::new(Handover::default());
        let attempt = Attempt {
            pool: self.clone(),
            to: to.clone(),
        };
        // Outside the budget and the capability grants of the task that needs it
        // first: every task of the worker shares the connection.
        let start = || giong::budget::outside(|| giong::spawn(attempt.run()));
        let task = self.inner.grants.call(start);
        let mut opening = Opening(task);
        poll_fn(|cx| {
            if let Some(result) = to.result.take() {
                return Poll::Ready(result.map(Some));
            }
            to.waker.set(Some(giong::companion::kept_waker(cx.waker())));
            Pin::new(&mut opening.0).poll(cx).map(|ended| match ended {
                Ok(()) => Ok(None),
                Err(e) => match e.try_into_panic() {
                    Ok(payload) => std::panic::resume_unwind(payload),
                    Err(e) => Err(Error::new(
                        ErrorKind::Connect,
                        format!(
                            "opening a connection to {} was cut off: {e}",
                            self.inner.config.target()
                        ),
                    )),
                },
            })
        })
        .await
    }

    /// Takes note of how an attempt to open a connection ended.
    fn record(&self, error: Option<&Error>) {
        let mut st = self.inner.state.borrow_mut();
        let Some(e) = error else {
            st.opened += 1;
            st.failing = None;
            st.failures_in_row = 0;
            st.retry_at = None;
            self.start_reaper(&mut st);
            return;
        };
        st.connect_errors += 1;
        // Says nothing about the server, and is not for the tasks that wait or
        // come next to be told.
        if giong::grant::is_refusal(e) {
            return;
        }
        st.failing = Some(e.clone());
        st.failures += 1;
        st.failures_in_row = st.failures_in_row.saturating_add(1);
        st.retry_at = Some(Instant::now() + connect_backoff(st.failures_in_row));
    }

    /// Wakes the tasks the state says to wake. Called with the state not
    /// borrowed.
    fn flush_wakes(&self) {
        let wakers = std::mem::take(&mut self.inner.state.borrow_mut().to_wake);
        for w in wakers {
            crate::wake(w);
        }
    }

    /// Before a task of `get` looks: a statement that was called for room looks
    /// first. That task may be the one which made the room, and asks again at
    /// once, over and over. Two turns, as a set of futures in one task may poll
    /// a future again at once when it wakes itself, before the statement's task
    /// runs; no more, as the statement may be a future that nobody polls.
    async fn let_called_look(&self, ticket: &Ticket<'_>) {
        for turn in 0.. {
            {
                let mut st = self.inner.state.borrow_mut();
                if ticket.id.get() == st.queue.front().copied() {
                    st.looks += 1;
                }
                if turn == 2 || st.called.is_empty() {
                    break;
                }
            }
            giong::yield_now().await;
        }
    }

    /// A number for a waiting task: a larger one than those before it.
    fn next_id(&self) -> u64 {
        let mut st = self.inner.state.borrow_mut();
        st.next_ticket += 1;
        st.next_ticket
    }

    /// Starts the task that closes idle and old connections, once.
    fn start_reaper(&self, st: &mut State) {
        if st.reaper {
            return;
        }
        st.reaper = true;
        let state = Rc::downgrade(&self.inner.state);
        let idle_timeout = self.inner.idle_timeout;
        let period = (self.inner.idle_timeout.min(self.inner.max_lifetime) / 4)
            .clamp(Duration::from_millis(50), Duration::from_secs(30));
        let reap = reap(state, idle_timeout, period);
        let start = || giong::budget::outside(|| giong::spawn(reap));
        self.inner.grants.call(start);
    }

    /// Runs `decide` until it hands out a connection (`Ok`), or a new one is
    /// opened for the caller (`Err(client)`), or the wait times out.
    async fn acquire<T>(
        &self,
        ticket: Option<&Ticket<'_>>,
        mut decide: impl FnMut(&mut State, Instant) -> Decision<T>,
    ) -> Result<Result<T, Client>, Error> {
        let kind = ticket.map_or(Waiter::Shared, |_| Waiter::Get);
        let _wait = giong::observe::wait(giong::observe::Wait::Pool, "postgres");
        let mut deadline = Instant::now() + self.inner.wait_timeout;
        let mut waiting: Option<Waiting<'_>> = None;
        // The one that goes before this one, and for how many turns it has not
        // looked.
        let mut behind = None;
        // Failed attempts to open a connection so far: when one fails while
        // this task waits, and the pool has no connection open to wait for,
        // the task fails with its error rather than try again at once.
        let mut failed_before = self.inner.state.borrow().failures;
        loop {
            if let Some(ticket) = ticket {
                self.let_called_look(ticket).await;
            }
            let decision = {
                let mut st = self.inner.state.borrow_mut();
                let none_open = st.shared.is_empty() && st.taken == 0;
                if waiting.is_some() && none_open && st.failures != failed_before {
                    if let Some(e) = st.failing.clone() {
                        drop(st);
                        return Err(e);
                    }
                }
                if none_open && st.connecting == 0 {
                    if let (Some(e), Some(at)) = (&st.failing, st.retry_at) {
                        if Instant::now() < at {
                            let e = e.clone();
                            drop(st);
                            return Err(e);
                        }
                    }
                }
                let now = Instant::now();
                st.sweep(now, self.inner.idle_timeout);
                let max = self.inner.max_size;
                // Two turns, as in `let_called_look`.
                if let Some((first, 1)) = behind {
                    st.leave_out(first, now, max);
                }
                let mut turn =
                    kind == Waiter::Get || waiting.is_some() || st.may_go_first(now, max);
                if let Some(w) = waiting.as_mut().filter(|w| w.queued) {
                    w.queued = false;
                    turn = w.id.map_or(true, |id| st.unqueue_shared(id, now, max));
                }
                let d = if turn {
                    decide(&mut st, now)
                } else {
                    Decision::Wait
                };
                let mut first = None;
                if matches!(d, Decision::Wait) {
                    let newcomer = waiting.is_none();
                    st.waiting += usize::from(newcomer);
                    first = st.first(kind, ticket.and_then(|t| t.id.get()), now, max);
                    // A statement that was called looks in a moment, but for
                    // one that nobody polls: `LOOK` is soon enough for that.
                    if newcomer && matches!(first, Some(First::Statement(_))) {
                        first = None;
                    }
                }
                behind = first.map(|first| match behind {
                    Some((before, turns)) if before == first => (first, turns + 1),
                    _ => (first, 0),
                });
                d
            };
            self.flush_wakes();
            match decision {
                Decision::Ready(c) => return Ok(Ok(c)),
                Decision::Connect => {
                    waiting = None;
                    if let Some(new) = self.open().await? {
                        return Ok(Err(new));
                    }
                    // It looks as one that comes now.
                    deadline = Instant::now() + self.inner.wait_timeout;
                    failed_before = self.inner.state.borrow().failures;
                }
                Decision::Wait => {
                    let w = waiting.get_or_insert_with(|| Waiting {
                        pool: self,
                        id: (kind == Waiter::Shared).then(|| self.next_id()),
                        queued: false,
                    });
                    let mut registered = false;
                    let woken = poll_fn(|cx| {
                        if registered {
                            return Poll::Ready(());
                        }
                        registered = true;
                        // Behind one that may not be polled it looks again by
                        // itself. A task of `get` is not among those to wake
                        // then: the one that goes first is to look first.
                        if behind.is_some() {
                            cx.waker().wake_by_ref();
                        }
                        let mut st = self.inner.state.borrow_mut();
                        let waker = giong::companion::kept_waker(cx.waker());
                        match w.id {
                            Some(id) => {
                                st.queue_shared(id, waker);
                                w.queued = true;
                                if st.shared_waiters.front().map(|w| w.id) != w.id {
                                    return Poll::Pending;
                                }
                            }
                            None if behind.is_some() => {}
                            None => st.get_waiters.push(waker),
                        }
                        // A connection kept busy only by requests whose tasks
                        // stopped waiting (a timeout dropped them) frees up
                        // once they are answered, which nothing else would
                        // announce.
                        for m in &st.shared {
                            if m.is_owed_nobody() {
                                m.client.wake_when_idle(cx.waker());
                            }
                        }
                        Poll::Pending
                    });
                    let left = deadline.saturating_duration_since(Instant::now());
                    let look = match kind {
                        Waiter::Shared => left.min(LOOK),
                        Waiter::Get => left,
                    };
                    let timed_out = giong::time::timeout(look, woken).await.is_err();
                    if timed_out && look == left {
                        if let Some((_, turns)) = &mut behind {
                            *turns = 1;
                            continue;
                        }
                        let mut st = self.inner.state.borrow_mut();
                        st.timeouts += 1;
                        return Err(Error::new(
                            ErrorKind::PoolTimeout,
                            format!(
                                "no connection to {} became free within {:?}: {}",
                                self.inner.config.target(),
                                self.inner.wait_timeout,
                                st.why_none_is_free(self.inner.max_size)
                            ),
                        ));
                    }
                }
            }
        }
    }
}

/// Closes idle and old connections now and then, until the pool is dropped.
async fn reap(state: Weak<RefCell<State>>, idle_timeout: Duration, period: Duration) {
    loop {
        let mut sleep = pin!(giong::time::sleep(period));
        let stopped = poll_fn(|cx| {
            let Some(state) = state.upgrade() else {
                return Poll::Ready(true);
            };
            let mut st = state.borrow_mut();
            if st.stopped {
                return Poll::Ready(true);
            }
            st.reaper_waker = Some(giong::companion::kept_waker(cx.waker()));
            drop(st);
            sleep.as_mut().poll(cx).map(|()| false)
        })
        .await;
        if stopped {
            return;
        }
        let Some(state) = state.upgrade() else { return };
        let wakers = {
            let mut st = state.borrow_mut();
            let now = Instant::now();
            st.sweep(now, idle_timeout);
            // Connections unused since the last round give back their TLS
            // record keys: off the request path, and at most a period late.
            st.rest(now, period);
            std::mem::take(&mut st.to_wake)
        };
        for w in wakers {
            crate::wake(w);
        }
    }
}

/// A shared connection lent to one statement. Dropping it, when the
/// statement is answered or its future is dropped, tells waiting tasks to
/// look again: there is room for one more statement, and the connection may
/// have become free.
struct Lent<'a> {
    pool: &'a Pool,
    client: Option<Rc<Client>>,
}

impl Deref for Lent<'_> {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.client.as_ref().expect("present until dropped")
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        let client = self.client.take().expect("present until dropped");
        // The pool's reference and this one.
        let free = Rc::strong_count(&client) == 2;
        drop(client);
        let mut st = self.pool.inner.state.borrow_mut();
        // The clock is read only when a task waits.
        let waited_for = (!st.shared_waiters.is_empty()).then(Instant::now);
        if let Some(now) = waited_for {
            st.call_shared(now, self.pool.inner.max_size);
        }
        if free {
            // One that is too old has no room for a waiting task: closed, it
            // makes room for a new connection, and nobody else may come to
            // close it for a while.
            let retired = |m: &Member| match waited_for {
                Some(now) => m.is_retiring(now),
                None => m.client.should_retire(),
            };
            if st.shared.iter().any(|m| m.is_free() && retired(m)) {
                st.sweep(Instant::now(), self.pool.inner.idle_timeout);
            }
            st.wake_gets();
        }
        drop(st);
        self.pool.flush_wakes();
    }
}

/// Whether `sql` starts with the word `SELECT`, the statements a batch may
/// take ([`Config::batch_reads`]), and does not contain `set_config`: a
/// transaction-local setting made that way (`set_config(..., true)`, as
/// row-level security policies read) would reach the rest of its batch.
/// Matched anywhere in the text, quoted or commented too, since a false
/// match only runs a statement alone. A call hidden inside a function is
/// not seen; [`Config::batch_reads`] says so.
fn is_select(sql: &str) -> bool {
    let sql = sql.trim_start();
    sql.get(..6)
        .is_some_and(|w| w.eq_ignore_ascii_case("select"))
        && !sql[6..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && !calls_set_config(sql)
}

/// Whether `set_config` is anywhere in `sql`, quoted or commented too.
pub(crate) fn calls_set_config(sql: &str) -> bool {
    sql.as_bytes()
        .windows(10)
        .any(|w| w.eq_ignore_ascii_case(b"set_config"))
}

/// Refuses, before anything is sent, a statement that must not run on a
/// shared connection: one that controls a transaction (unless in a `batch`),
/// changes the session, or starts `COPY ... FROM STDIN`. It is on the path of
/// every shared statement, so it reads no further than the first word or
/// three that decide.
fn refuse_on_shared(sql: &str, batch: bool) -> Result<(), Error> {
    // Through the extended protocol the server refuses more than one
    // statement, so only a batch needs looking at past its first.
    let mut statements = Statements {
        sql,
        i: 0,
        first_only: !batch,
    };
    while let Some(words) = statements.next() {
        let word = |i: usize| words.get(i);
        let is = |i: usize, any: &[&str]| any.iter().any(|w| word(i).eq_ignore_ascii_case(w));
        let transaction = match words.lead {
            Lead::Transaction => true,
            // Two-phase commit's second phase may run on any connection.
            Lead::CommitOrRollback => !is(1, &["PREPARED"]),
            Lead::Prepare => is(1, &["TRANSACTION"]),
            _ => false,
        };
        if transaction && !batch {
            return Err(Error::new(
                ErrorKind::Statement,
                format!(
                    "{} controls a transaction, and the pool's own methods run statements on \
                     connections that other tasks share, whose statements would run inside it; \
                     nothing was sent. Run the transaction on a connection of this task's own: \
                     let mut conn = pool.get().await?; let tx = conn.transaction().await?; ...; \
                     tx.commit().await?",
                    word(0).to_ascii_uppercase()
                ),
            ));
        }
        if transaction {
            continue;
        }
        let session = match words.lead {
            // SET LOCAL and the transaction's own settings end with it.
            Lead::Set => !is(1, &["LOCAL", "TRANSACTION", "CONSTRAINTS"]),
            Lead::Create => {
                is(1, &["TEMP", "TEMPORARY"])
                    || (is(1, &["LOCAL", "GLOBAL"]) && is(2, &["TEMP", "TEMPORARY"]))
            }
            Lead::Prepare | Lead::Session => true,
            _ => false,
        };
        if session {
            let what = match words.lead {
                Lead::Create => "CREATE TEMP".to_owned(),
                Lead::Set => format!("SET {}", word(1).to_ascii_uppercase()),
                _ => word(0).to_ascii_uppercase(),
            };
            return Err(Error::new(
                ErrorKind::Statement,
                format!(
                    "{what} changes the session, and the pool's own methods run statements on \
                     connections that other tasks share, which would then run under it; nothing \
                     was sent. Run it on a connection of this task's own, from pool.get(): its \
                     session is reset when it goes back to the pool. For a setting that every \
                     connection needs, use Config::param"
                ),
            ));
        }
        if words.lead == Lead::Copy && words.from_stdin {
            #[cfg(not(feature = "copy"))]
            let message = "COPY ... FROM STDIN is not supported by giong-postgres without its \
                 `copy` feature, and on a connection that other tasks share it would fail their \
                 statements too; nothing was sent. Turn on the `copy` feature and use \
                 pool.get().await?.copy_in(sql), or insert the rows with INSERT, several per \
                 statement";
            #[cfg(feature = "copy")]
            let message = "COPY ... FROM STDIN needs the connection to itself while the data \
                 streams, and the pool's own methods run statements on connections that other \
                 tasks share; nothing was sent. Use a connection of this task's own: \
                 let mut conn = pool.get().await?; let mut copy = conn.copy_in(sql).await?; \
                 copy.send(data).await?; copy.finish().await?";
            return Err(Error::new(ErrorKind::Statement, message));
        }
    }
    Ok(())
}

/// Whether `sql` begins, ends or names a point in a transaction (`BEGIN`,
/// `COMMIT`, `ROLLBACK TO`, `SAVEPOINT` and the like).
pub(crate) fn controls_transaction(sql: &str) -> bool {
    let mut statements = Statements {
        sql,
        i: 0,
        first_only: true,
    };
    statements.next().is_some_and(|words| {
        matches!(
            words.lead,
            Lead::Transaction | Lead::CommitOrRollback | Lead::Prepare
        )
    })
}

/// Whether the transaction that `sql` runs in may be over after it
/// (`COMMIT`, `END`, `ROLLBACK`, `PREPARE TRANSACTION` and the like). A
/// `ROLLBACK TO` counts too.
pub(crate) fn ends_transaction(sql: &str) -> bool {
    let mut statements = Statements {
        sql,
        i: 0,
        first_only: true,
    };
    statements.next().is_some_and(|words| match words.lead {
        Lead::CommitOrRollback | Lead::Prepare => true,
        Lead::Transaction => ["END", "ABORT"]
            .iter()
            .any(|w| words.get(0).eq_ignore_ascii_case(w)),
        _ => false,
    })
}

/// Whether `sql` is one `COPY ... FROM STDIN` (`Some(true)`) or one
/// `COPY ... TO STDOUT` (`Some(false)`), and nothing else; `None` for
/// anything else, several statements included.
#[cfg(feature = "copy")]
pub(crate) fn copy_kind(sql: &str) -> Option<bool> {
    let mut statements = Statements {
        sql,
        i: 0,
        first_only: false,
    };
    let words = statements.next()?;
    if words.lead != Lead::Copy || statements.next().is_some() {
        return None;
    }
    match (words.from_stdin, words.to_stdout) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

/// What the first word of a statement says about it, for
/// [`refuse_on_shared`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Lead {
    /// Anything else (`SELECT`, `INSERT`, `WITH`...): the rest of the
    /// statement does not matter.
    #[default]
    Other,
    /// `BEGIN`, `START`, `END`, `ABORT`, `SAVEPOINT`, `RELEASE`.
    Transaction,
    /// `COMMIT` or `ROLLBACK`, unless `PREPARED` follows.
    CommitOrRollback,
    /// `PREPARE`, or `PREPARE TRANSACTION`.
    Prepare,
    /// `SET`, unless `LOCAL`, `TRANSACTION` or `CONSTRAINTS` follows.
    Set,
    /// `CREATE`, which matters when a temporary object follows.
    Create,
    /// `RESET`, `DISCARD`, `LISTEN`, `UNLISTEN`, `DEALLOCATE`, `DECLARE`,
    /// `LOAD`.
    Session,
    /// `COPY`, which matters when `FROM STDIN` appears in it.
    Copy,
}

impl Lead {
    fn of(word: &str) -> Lead {
        let mut upper = [0u8; 10];
        let Some(upper) = upper.get_mut(..word.len()) else {
            return Lead::Other;
        };
        for (u, b) in upper.iter_mut().zip(word.bytes()) {
            *u = b.to_ascii_uppercase();
        }
        match &*upper {
            b"BEGIN" | b"START" | b"END" | b"ABORT" | b"SAVEPOINT" | b"RELEASE" => {
                Lead::Transaction
            }
            b"COMMIT" | b"ROLLBACK" => Lead::CommitOrRollback,
            b"PREPARE" => Lead::Prepare,
            b"SET" => Lead::Set,
            b"CREATE" => Lead::Create,
            b"RESET" | b"DISCARD" | b"LISTEN" | b"UNLISTEN" | b"DEALLOCATE" | b"DECLARE"
            | b"LOAD" => Lead::Session,
            b"COPY" => Lead::Copy,
            _ => Lead::Other,
        }
    }

    /// How many words decide the statement (the whole of it for `COPY`).
    fn words(self) -> usize {
        match self {
            Lead::Other | Lead::Transaction | Lead::Session => 1,
            Lead::CommitOrRollback | Lead::Prepare | Lead::Set => 2,
            Lead::Create => 3,
            Lead::Copy => usize::MAX,
        }
    }
}

/// The first words of one statement, as they are written, and whether
/// `FROM STDIN` appears in it. A quoted identifier counts as the word `"`.
#[derive(Default)]
struct Words<'a> {
    lead: Lead,
    first: [&'a str; 3],
    len: usize,
    from_stdin: bool,
    after_from: bool,
    /// `TO STDOUT` appears in a `COPY`.
    #[cfg(feature = "copy")]
    to_stdout: bool,
    #[cfg(feature = "copy")]
    after_to: bool,
}

impl<'a> Words<'a> {
    /// Word `i`, or `""` past the last one kept.
    fn get(&self, i: usize) -> &'a str {
        if i < self.len {
            self.first[i]
        } else {
            ""
        }
    }

    fn push(&mut self, word: &'a str) {
        if self.len == 0 {
            self.lead = Lead::of(word);
        }
        if self.len < self.first.len() {
            self.first[self.len] = word;
            self.len += 1;
        }
        if self.lead == Lead::Copy {
            self.from_stdin |= self.after_from && word.eq_ignore_ascii_case("STDIN");
            self.after_from = word.eq_ignore_ascii_case("FROM");
            #[cfg(feature = "copy")]
            {
                self.to_stdout |= self.after_to && word.eq_ignore_ascii_case("STDOUT");
                self.after_to = word.eq_ignore_ascii_case("TO");
            }
        }
    }

    /// Whether the rest of the statement can change nothing that
    /// [`refuse_on_shared`] decides.
    fn settled(&self) -> bool {
        self.len > 0 && self.len >= self.lead.words()
    }
}

/// The statements of `sql`, split at `;` outside comments, string
/// constants, quoted identifiers and dollar-quoted bodies; empty ones are
/// skipped. With `first_only`, only the first statement, and only as far as
/// it needs reading.
struct Statements<'a> {
    sql: &'a str,
    i: usize,
    first_only: bool,
}

impl<'a> Statements<'a> {
    fn next(&mut self) -> Option<Words<'a>> {
        let (sql, b) = (self.sql, self.sql.as_bytes());
        let mut i = self.i;
        let mut words = Words::default();
        while i < b.len() {
            if self.first_only && words.settled() {
                i = b.len();
                break;
            }
            match b[i] {
                b';' => {
                    i += 1;
                    if words.len > 0 {
                        break;
                    }
                }
                b'-' if b.get(i + 1) == Some(&b'-') => {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                }
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    // PostgreSQL's block comments nest.
                    let mut depth = 0;
                    while i < b.len() {
                        if b[i..].starts_with(b"/*") {
                            depth += 1;
                            i += 2;
                        } else if b[i..].starts_with(b"*/") {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                }
                q @ (b'\'' | b'"') => {
                    i = skip_quoted(b, i + 1, q, false);
                    if q == b'"' {
                        words.push("\"");
                    }
                }
                b'$' => match dollar_tag(b, i) {
                    Some(tag_len) => {
                        let tag = &b[i..i + tag_len];
                        i += tag_len;
                        while i < b.len() && !b[i..].starts_with(tag) {
                            i += 1;
                        }
                        i = (i + tag_len).min(b.len());
                    }
                    // A parameter, $1.
                    None => i += 1,
                },
                c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                    let start = i;
                    while i < b.len()
                        && (b[i].is_ascii_alphanumeric()
                            || matches!(b[i], b'_' | b'$')
                            || b[i] >= 0x80)
                    {
                        i += 1;
                    }
                    let word = &sql[start..i];
                    // E'...' takes backslash escapes; U&'...', B'...', X'...'
                    // and N'...' are ordinary string constants after their
                    // prefix.
                    if b.get(i) == Some(&b'\'') {
                        let escapes = word.eq_ignore_ascii_case("e");
                        if escapes || ["b", "x", "n"].iter().any(|p| word.eq_ignore_ascii_case(p)) {
                            i = skip_quoted(b, i + 1, b'\'', escapes);
                            continue;
                        }
                    }
                    if word.eq_ignore_ascii_case("u") && b[i..].starts_with(b"&'") {
                        i = skip_quoted(b, i + 2, b'\'', false);
                        continue;
                    }
                    words.push(word);
                }
                _ => i += 1,
            }
        }
        self.i = if self.first_only { b.len() } else { i };
        (words.len > 0).then_some(words)
    }
}

/// The position after the quote that closes the one before `i`; a doubled
/// quote stands for itself, and with `escapes` so does a backslash and the
/// byte after it.
fn skip_quoted(b: &[u8], mut i: usize, quote: u8, escapes: bool) -> usize {
    while i < b.len() {
        if escapes && b[i] == b'\\' {
            i += 2;
        } else if b[i] == quote {
            if b.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// The length of the dollar-quote tag at `i` (`$$` or `$name$`), if one
/// starts there.
fn dollar_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if b.get(j).is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
        j += 1;
    }
    (b.get(j) == Some(&b'$')).then_some(j + 1 - i)
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("server", &self.inner.config.target())
            .field("max_size", &self.inner.max_size)
            .field("stats", &self.stats())
            .finish()
    }
}

/// A connection taken from a [`Pool`] with [`Pool::get`]. It dereferences to
/// the [`Client`], and goes back to the pool when dropped, where its session
/// is reset (see [`Pool`]).
pub struct PooledClient {
    client: Option<Client>,
    pool: Pool,
    /// When the connection is to be closed rather than go back.
    expires: Instant,
    /// The connection's request count when it was taken.
    requests: u64,
    /// [`Member::reset`] when it was taken.
    reset: (u64, u64),
}

impl PooledClient {
    /// Starts a transaction; see [`Client::transaction`].
    ///
    /// Cancel safe, like [`Client::transaction`].
    pub async fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        self.deref_mut().transaction().await
    }
}

impl Deref for PooledClient {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.client.as_ref().expect("present until dropped")
    }
}

impl DerefMut for PooledClient {
    fn deref_mut(&mut self) -> &mut Client {
        self.client.as_mut().expect("present until dropped")
    }
}

impl Drop for PooledClient {
    fn drop(&mut self) {
        let client = self.client.take().expect("present until dropped");
        // A cancel request taken during the lease may still reach the
        // server: the connection is closed rather than lent to another task.
        let cancelling = client.end_lease();
        let now = Instant::now();
        let mut st = self.pool.inner.state.borrow_mut();
        st.taken -= 1;
        let old = now >= self.expires || client.should_retire();
        let retire = old || cancelling;
        if old && !client.is_closed() {
            // Closing rolls back whatever was left open.
            st.recycled += 1;
        }
        if !client.is_closed() && !retire {
            // Queued ahead of anything a shared statement sends next, and
            // nothing if the task sent nothing: what is on its way then is
            // the reset after the task before.
            let mut reset = self.reset;
            let mut sent = client.requests();
            if sent != self.requests {
                let rolled_back = client.is_rolled_back();
                // A statement still on its way (its future was dropped, by a
                // timeout say) may be a BEGIN: the last answer cannot tell.
                let given_up = client.in_flight() > usize::from(rolled_back);
                if rolled_back {
                    // By a `Transaction` that was dropped last.
                    sent -= 1;
                } else if given_up || client.in_transaction() {
                    client.roll_back();
                }
                client.reset_session(given_up);
                let sent_now = client.requests();
                reset = (sent_now - sent, sent_now);
            }
            client.set_shared(true);
            st.shared.push(Member {
                client: Rc::new(client),
                draining: false,
                reset,
                used: now,
                expires: self.expires,
            });
            // The only connection goes to the statements that wait, and is set
            // aside for the next task of `get` when that one looks, after them.
            if self.pool.inner.max_size > 1 || st.shared_waiters.is_empty() {
                st.rebalance(now, self.pool.inner.max_size);
            }
        }
        // Not all that wait: they may be thousands, with a small limit, and a
        // connection may come back as often.
        st.call_shared(now, self.pool.inner.max_size);
        st.wake_gets();
        drop(st);
        self.pool.flush_wakes();
    }
}

impl std::fmt::Debug for PooledClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PooledClient").field(&**self).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Duration::MAX` reads as "no limit" and must not overflow the clock
    /// when a task starts waiting (issue #298). Nothing listens on port 1,
    /// so the task fails to connect instead.
    #[test]
    fn an_unbounded_wait_timeout_does_not_overflow() {
        let pool = Pool::new(
            Config::new()
                .host("127.0.0.1")
                .port(1)
                .connect_timeout(Duration::from_secs(2)),
            1,
        )
        .wait_timeout(Duration::MAX);
        let got = giong::block_on(async move { pool.get().await.map(drop) });
        assert!(got.is_err());
    }

    fn refused(sql: &str) -> bool {
        refuse_on_shared(sql, false).is_err()
    }

    fn refused_in_batch(sql: &str) -> bool {
        refuse_on_shared(sql, true).is_err()
    }

    #[test]
    fn only_select_statements_may_join_a_batch() {
        for sql in ["SELECT 1", "  select\n1", "Select(1)", "SELECT"] {
            assert!(is_select(sql), "{sql}");
        }
        for sql in [
            "SELECTED",
            "select_x()",
            "WITH a AS (SELECT 1) SELECT 1",
            "INSERT 1",
            "sel",
            "",
            "SELECT set_config('app.user', $1, true)",
            "select 1 from t where pg_catalog.SET_CONFIG('a', 'b', true) is not null",
        ] {
            assert!(!is_select(sql), "{sql}");
        }
    }

    #[test]
    fn transaction_statements_are_refused_outside_batches() {
        for sql in [
            "BEGIN",
            " begin isolation level serializable",
            "/* x /* nested */ */ COMMIT",
            "-- c\nROLLBACK",
            "start transaction",
            "PREPARE TRANSACTION 'x'",
            "savepoint a",
        ] {
            assert!(refused(sql), "{sql}");
            assert!(!refused_in_batch(sql), "{sql}");
        }
        for sql in ["COMMIT PREPARED 'x'", "ROLLBACK PREPARED 'x'", "SELECT 1"] {
            assert!(!refused(sql), "{sql}");
        }
    }

    #[test]
    fn session_changes_are_refused_everywhere() {
        for sql in [
            "SET search_path = tenant_a",
            "set session authorization app",
            "SET ROLE tenant",
            "SET statement_timeout = 0",
            "RESET ALL",
            "DISCARD ALL",
            "LISTEN jobs",
            "UNLISTEN *",
            "PREPARE q AS SELECT 1",
            "DEALLOCATE ALL",
            "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
            "LOAD 'auto_explain'",
            "CREATE TEMP TABLE t (a int)",
            "create temporary table t (a int)",
            "CREATE LOCAL TEMPORARY TABLE t (a int)",
            "COPY t FROM STDIN",
            "copy t (a, b) from stdin with (format csv)",
            "BEGIN; SET work_mem = '1GB'; COMMIT",
        ] {
            assert!(refused(sql), "{sql}");
            assert!(refused_in_batch(sql), "{sql}");
        }
        // Statements after the first matter in a batch only: through the
        // extended protocol, the server refuses more than one.
        assert!(refused_in_batch("SELECT 1; SET search_path = x"));
        assert!(!refused("SELECT 1; SET search_path = x"));
        for sql in [
            "SET LOCAL work_mem = '1GB'",
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SET CONSTRAINTS ALL DEFERRED",
            "CREATE TABLE t (a int)",
            "COPY t TO STDOUT",
            "COPY t FROM '/tmp/x'",
            "SELECT 'SET x = 1; LISTEN y'",
            "SELECT E'it\\'s; SET x = 1'",
            "SELECT $$; SET x = 1$$, $f$ ; LISTEN y $f$",
            "SELECT \"set\" FROM t",
            "SELECT $1::text; SELECT 2",
            "SELECT 1 -- ; SET x = 1",
            "SELECT /* ; SET x = 1 */ 1",
            "UPDATE t SET a = 1",
            "INSERT INTO t SELECT 'from stdin'",
        ] {
            assert!(!refused_in_batch(sql), "{sql}");
        }
        assert!(refused_in_batch("BEGIN; SET LOCAL a = 1; COMMIT; LISTEN x"));
    }

    #[cfg(feature = "copy")]
    #[test]
    fn copy_statements_are_told_apart() {
        for sql in [
            "COPY t FROM STDIN",
            " copy t (a, \"b\") from stdin with (format csv, header)",
            "COPY t FROM STDIN;",
            "/* load */ COPY t FROM STDIN WHERE a > 'to stdout'",
        ] {
            assert_eq!(copy_kind(sql), Some(true), "{sql}");
        }
        for sql in [
            "COPY t TO STDOUT",
            "copy (select 'from stdin' from t) to stdout with (format binary)",
            "COPY (DELETE FROM jobs RETURNING *) TO STDOUT -- done",
        ] {
            assert_eq!(copy_kind(sql), Some(false), "{sql}");
        }
        for sql in [
            "",
            "SELECT 1",
            "COPY t FROM '/tmp/x'",
            "COPY t TO '/tmp/x'",
            "COPY t FROM PROGRAM 'cat'",
            "COPY t FROM STDIN; SELECT 1",
            "SELECT 1; COPY t TO STDOUT",
            "COPY t FROM STDIN; COPY t FROM STDIN",
            "INSERT INTO t SELECT 'COPY t FROM STDIN'",
            "COPY t TO STDIN",
        ] {
            assert_eq!(copy_kind(sql), None, "{sql}");
        }
    }

    #[test]
    fn statements_are_split_outside_quotes() {
        let all = |sql| {
            let mut s = Statements {
                sql,
                i: 0,
                first_only: false,
            };
            let mut all = Vec::new();
            while let Some(w) = s.next() {
                all.push((0..w.len).map(|i| w.get(i).to_owned()).collect::<Vec<_>>());
            }
            all
        };
        let s = all("SELECT 'a;b'; SELECT \"x;y\" ; ; /* ; */ -- ;\n VALUES (1)");
        assert_eq!(s.len(), 3);
        assert_eq!(s[1], ["SELECT", "\""]);
        assert_eq!(s[2], ["VALUES"]);
        // An unterminated quote swallows the rest, as the server would.
        assert_eq!(all("SELECT 'a; SET x = 1").len(), 1);
        assert_eq!(all("SELECT $q$ a; SET x $q").len(), 1);
        assert_eq!(all("SELECT a$b; SET x = 1")[1], ["SET", "x"]);
        // Only the first three words are kept, and FROM STDIN is seen anywhere.
        let mut s = Statements {
            sql: "copy t (a, b, c, d) from stdin; select 1",
            i: 0,
            first_only: true,
        };
        let w = s.next().unwrap();
        assert_eq!((w.lead, w.len, w.from_stdin), (Lead::Copy, 3, true));
        assert!(s.next().is_none());
    }
}
