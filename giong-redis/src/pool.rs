//! A pool of connections for one worker thread.

use std::cell::{Cell, RefCell};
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

use crate::client::Client;
use crate::cmd::{Cmd, Pipeline};
use crate::commands::commands;
use crate::config::Config;
use crate::error::{Error, ErrorKind};
use crate::value::{FromValue, ToArg};

/// How long a connection's oldest command may have been waiting before
/// shared commands avoid that connection.
const STALLED: Duration = Duration::from_millis(5);

/// Connections to one server, for the tasks of one worker thread.
///
/// Make one pool per worker, inside [`giong::Runtime::run`]: nothing is
/// shared between threads, so nothing is locked.
///
/// ```no_run
/// use giong_redis::{Config, Pool};
///
/// fn main() -> std::io::Result<()> {
///     let config = Config::from_url("redis://cache.internal:6379")?;
///     giong::Builder::new().build()?.run(move |_worker| {
///         let pool = Pool::new(config.clone(), 2);
///         async move {
///             let hits = pool.incr("hits", 1).await.unwrap();
///             println!("{hits} hits");
///         }
///     })
/// }
/// ```
///
/// [`query`](Self::query), [`pipeline`](Self::pipeline) and the command
/// methods (`get`, `set`...) do not take a connection for themselves: they
/// run on the least busy connection, beside the commands of other tasks
/// (pipelining), and the pool opens another connection, up to its maximum,
/// when every open one is in use by another task. On one connection the
/// server answers in order, so the pool steers new commands away from a
/// connection whose oldest command has waited more than 5 ms.
///
/// **How many connections.** Redis runs commands one at a time, and one
/// connection already carries the commands of many tasks at once, so one
/// or two per worker are usually enough; more raise the server's work for
/// little gain.
///
/// [`take`](Self::take) takes a connection for one task alone, for blocking
/// commands ([`Client::query_blocking`]) and `WATCH`
/// ([`Client::watch`]). While it is out, no shared command runs on it. It
/// comes back when the [`PooledClient`] is dropped, unless a blocking
/// command was cancelled and is still in flight, in which case it is
/// closed. When the pool is full, tasks waiting in `take` are served in
/// order: a connection is set aside for the first of them, shared commands
/// go elsewhere, and it is handed over as soon as the shared commands
/// already on it are answered. Shared commands keep at least one
/// connection unless `max_size` is 1.
///
/// Connections the server closed, or that broke, are left behind as soon
/// as that is noticed, which is when it happens: each connection is read
/// continuously. So is a connection whose server answers `READONLY`: it
/// became a replica, as the old primary does after a failover, and a new
/// connection (with the name resolved again) reaches the new primary.
///
/// **With sentinels** ([`Config::sentinels`], the `sentinel` feature), each
/// new connection goes to the primary the sentinels name, and the pool
/// also listens to every sentinel for failovers (`+switch-master`), on a
/// connection to each, and asks it where the primary is when it begins to:
/// when that is another server, the connections to the old primary take no new
/// command and close once the commands already on them are answered, so
/// the next command goes to the new primary. Without this, the old
/// primary, if still up, would take writes until the sentinels turn it
/// into a replica (about 10 s in the tests), and those writes would be
/// lost.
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
        let (reaper, watcher) = {
            let mut st = self.state.borrow_mut();
            st.stopped = true;
            #[cfg(feature = "sentinel")]
            let watcher = st.watcher_waker.take();
            #[cfg(not(feature = "sentinel"))]
            let watcher: Option<Waker> = None;
            (st.reaper_waker.take(), watcher)
        };
        for w in reaper.into_iter().chain(watcher) {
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
        "redis pool"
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
        connections: st.shared.len() + st.draining.len() + st.taken,
        taken: st.taken,
        connecting: st.connecting,
        in_flight: st.untaken().map(|c| c.in_flight()).sum(),
        waiting: st.waiting,
        opened: st.opened,
        connect_errors: st.connect_errors,
        timeouts: st.timeouts,
        recycled: st.recycled,
    }
}

#[derive(Default)]
struct State {
    /// Open connections that are not taken, lent to shared commands.
    shared: Vec<Member>,
    /// Open connections set aside for the tasks waiting in `take`: no new
    /// shared command is sent on them, so they become free as soon as the
    /// commands already sent are answered.
    draining: Vec<Member>,
    /// The tasks waiting in `take` with the pool full, by ticket, oldest
    /// first. Only the first may take a connection. One that is called and does
    /// not look is not polled: it is left out until it is, see
    /// [`leave_out`](Self::leave_out).
    takers: VecDeque<u64>,
    next_ticket: u64,
    /// How often the first of them looked, or was about to.
    looks: u64,
    taken: usize,
    connecting: usize,
    waiting: usize,
    /// The commands that wait for a connection.
    commands: Commands,
    /// The tasks that wait in `take`.
    waiters: Vec<Waker>,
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
    connect_errors: u64,
    timeouts: u64,
    recycled: u64,
    /// The task that closes idle and old connections is running.
    reaper: bool,
    reaper_waker: Option<Waker>,
    /// Counts how often the watch on the sentinels said where the primary
    /// is: a connection opened before the last time goes to the old one,
    /// and is left behind, unless it goes to `primary`.
    generation: u64,
    /// Where the primary was the last time.
    #[cfg(feature = "sentinel")]
    primary: Option<(String, u16)>,
    /// The task that watches the sentinels for failovers is running.
    #[cfg(feature = "sentinel")]
    watcher: bool,
    #[cfg(feature = "sentinel")]
    watcher_waker: Option<Waker>,
    /// The pool was dropped.
    stopped: bool,
}

/// The shared commands that wait for a connection. All are woken at once.
#[derive(Default)]
struct Commands {
    wakers: Vec<Waker>,
    /// Those not woken: as many as `wakers`, less the ones that gave up.
    asleep: usize,
    /// Those woken that have not looked yet.
    called: usize,
    /// How often they were woken.
    round: u64,
}

impl Commands {
    /// One waits. Returns the round, for [`leave`](Self::leave).
    fn wait(&mut self, waker: Waker) -> u64 {
        self.wakers.push(waker);
        self.asleep += 1;
        self.round
    }

    /// One that waited since `round` looks again, or gives up.
    fn leave(&mut self, round: u64) {
        if round == self.round {
            self.asleep -= 1;
        } else {
            self.called -= 1;
        }
    }

    /// Those to wake now.
    fn call(&mut self) -> Vec<Waker> {
        self.round += 1;
        self.called += std::mem::take(&mut self.asleep);
        std::mem::take(&mut self.wakers)
    }
}

/// An open connection that is not taken.
///
/// Shared commands read no clock: they only mark the connection `lent`, and
/// the task that closes idle connections turns that mark into `used` and an
/// expired lifetime into `retiring`, once per period.
struct Member {
    client: Rc<Client>,
    /// Lent to a shared command since the last sweep with a clock.
    lent: bool,
    /// When it was last seen lent or in use, or came back.
    used: Instant,
    /// When it is to be closed, however busy it is.
    expires: Instant,
    /// Past its lifetime, or opened before a failover: takes no new shared
    /// command, and closes once free.
    retiring: bool,
    /// The pool's `generation` when it was opened, or the later one it was
    /// found to be good for.
    generation: u64,
}

impl Member {
    /// No command uses it, and nobody else holds it.
    fn is_free(&self) -> bool {
        Rc::strong_count(&self.client) == 1 && self.client.in_flight() == 0
    }
}

/// What a pool is doing, from [`Pool::stats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolStats {
    /// Open connections, taken or not.
    pub connections: usize,
    /// Connections taken with [`Pool::take`].
    pub taken: usize,
    /// Connections being opened.
    pub connecting: usize,
    /// Commands sent on the shared connections and not answered yet.
    pub in_flight: usize,
    /// Tasks waiting for a connection.
    pub waiting: usize,
    /// Connections opened since the pool was made.
    pub opened: u64,
    /// Attempts to open a connection that failed.
    pub connect_errors: u64,
    /// Waits that ended with [`ErrorKind::PoolTimeout`].
    pub timeouts: u64,
    /// Connections the pool closed because they sat unused for the [idle
    /// timeout](Pool::idle_timeout) or were older than the [maximum
    /// lifetime](Pool::max_lifetime).
    pub recycled: u64,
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
        self.shared.len() + self.draining.len() + self.taken + self.connecting < max
            && (self.failing.is_none() || self.connecting == 0)
    }

    /// The connections that are not taken.
    fn untaken(&self) -> impl Iterator<Item = &Rc<Client>> {
        self.shared.iter().chain(&self.draining).map(|m| &m.client)
    }

    /// Goes on without the task of `take` that is first in line, unless it has
    /// looked since `first` was noted: its ticket, and [`looks`](Self::looks).
    /// It is back in its place when it looks.
    fn leave_out(&mut self, first: (u64, u64), max: usize) {
        if self.takers.front() == Some(&first.0) && self.looks == first.1 {
            self.takers.pop_front();
            self.balance(max, Waiter::Take);
        }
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

    /// Leaves out the connections that broke or whose server became a
    /// replica (they close once the commands on them are answered), and
    /// closes the free ones that are past their lifetime or, given the time,
    /// idle for `idle_timeout`. Returns whether any went.
    fn sweep(&mut self, now: Option<Instant>, idle_timeout: Duration) -> bool {
        let before = self.shared.len() + self.draining.len();
        let mut recycled = 0;
        let mut keep = |m: &mut Member| {
            if m.client.is_closed() || m.client.is_stale() {
                return false;
            }
            let mut idle = false;
            if let Some(now) = now {
                // A command still in flight counts as use: one that takes
                // longer than the idle timeout leaves no mark after the
                // sweep that cleared it.
                if std::mem::take(&mut m.lent) || !m.is_free() {
                    m.used = now;
                }
                m.retiring |= now >= m.expires;
                idle = now.saturating_duration_since(m.used) >= idle_timeout;
            }
            let old = m.is_free() && (m.retiring || idle);
            recycled += u64::from(old);
            !old
        };
        self.shared.retain_mut(&mut keep);
        self.draining.retain_mut(&mut keep);
        self.recycled += recycled;
        self.shared.len() + self.draining.len() != before
    }

    /// Why a task waited in vain, and what to do about it.
    fn why_none_is_free(&self, max: usize) -> String {
        let open = self.shared.len() + self.draining.len() + self.taken;
        let mut why = match open {
            0 => "none is open".to_owned(),
            n if n == max => format!("all {max} are taken"),
            n => format!("all that are open ({n} of {max}) are taken"),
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
            ". Raise the pool's max_size, give connections taken with Pool::take back sooner, or \
             raise Pool::wait_timeout"
        };
        why
    }

    /// Sets aside one connection for each task waiting in `take`, but
    /// leaves shared commands at least one unless the pool holds only one.
    /// Returns whether a connection went back to shared commands.
    ///
    /// The only connection is set aside when a task of `take` looks, and not
    /// for a command: those that wait go before that task.
    fn balance(&mut self, max_size: usize, who: Waiter) -> bool {
        let untaken = self.shared.len() + self.draining.len();
        let keep = if max_size == 1 { 0 } else { 1 };
        let want = self.takers.len().min(untaken.saturating_sub(keep));
        let aside = max_size > 1 || who == Waiter::Take;
        while aside && self.draining.len() < want {
            // The least busy one is free soonest.
            let Some(i) =
                (0..self.shared.len()).min_by_key(|&i| Rc::strong_count(&self.shared[i].client))
            else {
                break;
            };
            let c = self.shared.swap_remove(i);
            self.draining.push(c);
        }
        let mut returned = false;
        while self.draining.len() > want {
            let c = self.draining.pop().expect("more than wanted");
            self.shared.push(c);
            returned = true;
        }
        returned
    }

    /// The sentinels say where the primary is, maybe after a failover. The
    /// open connections that go elsewhere take no new command, and close
    /// once the commands on them are answered; those taken close when they
    /// come back.
    #[cfg(feature = "sentinel")]
    fn primary_is(&mut self, at: (String, u16)) {
        self.generation += 1;
        for m in self.shared.iter_mut().chain(&mut self.draining) {
            if m.client.goes_to(&at) {
                m.generation = self.generation;
            } else {
                m.retiring = true;
            }
        }
        self.primary = Some(at);
    }

    /// Whether `client`, opened in `generation`, goes to the primary as far
    /// as the pool knows.
    fn is_current(&self, client: &Client, generation: u64) -> bool {
        #[cfg(feature = "sentinel")]
        if self.primary.as_ref().is_some_and(|at| client.goes_to(at)) {
            return true;
        }
        let _ = client;
        generation == self.generation
    }

    /// The place among `members` of a connection that no command is using.
    fn idle(&self, members: &[Member]) -> Option<usize> {
        members
            .iter()
            .position(|m| Rc::strong_count(&m.client) == 1 && m.generation == self.generation)
    }

    /// Hands a connection no command is using to the task taking it.
    fn take_idle(&mut self) -> Option<(Client, Instant, u64)> {
        let m = if let Some(i) = self.idle(&self.draining) {
            self.draining.swap_remove(i)
        } else {
            let i = self.idle(&self.shared)?;
            self.shared.swap_remove(i)
        };
        self.taken += 1;
        match Rc::try_unwrap(m.client) {
            Ok(client) => Some((client, m.expires, m.generation)),
            Err(_) => unreachable!("checked: nobody else holds it"),
        }
    }
}

/// A task's place in the queue of `take`, given up however the wait ends.
struct Ticket<'a> {
    pool: &'a Pool,
    number: Cell<Option<u64>>,
}

impl Ticket<'_> {
    /// Leaves the line (the caller holds the state).
    fn leave(&self, st: &mut State, max_size: usize) {
        if let Some(n) = self.number.take() {
            st.takers.retain(|&t| t != n);
            st.balance(max_size, Waiter::Take);
        }
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if self.number.get().is_none() {
            return;
        }
        let max_size = self.pool.inner.max_size;
        self.leave(&mut self.pool.inner.state.borrow_mut(), max_size);
        // The next taker may go, and a connection set aside for this one
        // may be back with shared commands.
        self.pool.notify();
    }
}

enum Decision<T> {
    Ready(T),
    Connect,
    /// With the ticket of the task of `take` that goes first, if there is a
    /// connection for it, or room for one, that it has not taken.
    Wait(Option<u64>),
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
    /// The connection, and the pool's `generation` when the attempt began.
    result: RefCell<Option<Result<(Client, u64), Error>>>,
    waker: Cell<Option<Waker>>,
}

impl Attempt {
    async fn run(self) {
        let generation = self.pool.inner.state.borrow().generation;
        let result = Client::connect(&self.pool.inner.config).await;
        self.pool.record(result.as_ref().err());
        let opened = result.is_ok();
        *self.to.result.borrow_mut() = Some(result.map(|client| (client, generation)));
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
        if let Some(Ok((client, generation))) = left {
            self.pool.share(client, generation);
        }
        self.pool.inner.state.borrow_mut().connecting -= 1;
        self.pool.notify();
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

/// Undoes the `waiting` count however the wait ends.
struct Waiting<'a> {
    pool: &'a Pool,
    /// Since when a command waits: see [`Commands::wait`].
    round: Option<u64>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut st = self.pool.inner.state.borrow_mut();
        st.waiting -= 1;
        if let Some(round) = self.round {
            st.commands.leave(round);
        }
    }
}

/// What a task waits with [`Pool::acquire`] for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiter {
    /// A shared connection, for one command.
    Command,
    /// A connection of its own, in [`Pool::take`].
    Take,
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
    /// # Panics
    ///
    /// Panics if `max_size` is 0.
    pub fn new(config: Config, max_size: usize) -> Self {
        assert!(
            max_size > 0,
            "a pool needs room for at least one connection"
        );
        let state = Rc::new(RefCell::default());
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

    /// The longest a task waits for a connection when all `max_size` are
    /// taken: 5 seconds by default. A longer wait fails with
    /// [`ErrorKind::PoolTimeout`]. `Duration::MAX` waits as long as it
    /// takes.
    ///
    /// # Panics
    ///
    /// Panics if other clones of this pool exist; set it right after
    /// [`new`](Self::new).
    pub fn wait_timeout(mut self, timeout: Duration) -> Self {
        self.settings("wait timeout").wait_timeout = timeout;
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
    /// once. An older connection takes no new command, is closed as soon as
    /// the commands on it are answered, and is replaced when needed, so that
    /// connections follow DNS changes and failovers.
    ///
    /// # Panics
    ///
    /// Panics if other clones of this pool exist; set it right after
    /// [`new`](Self::new).
    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.settings("maximum lifetime").max_lifetime = lifetime;
        self
    }

    fn settings(&mut self, what: &str) -> &mut Inner {
        Rc::get_mut(&mut self.inner)
            .unwrap_or_else(|| panic!("set the {what} before cloning the pool"))
    }

    /// Sends a command on a shared connection; see [`Client::query`].
    ///
    /// Not cancel safe, like [`Client::query`].
    pub async fn query<T: FromValue>(&self, cmd: &Cmd) -> Result<T, Error> {
        // Refused before a connection is opened for it.
        cmd.check(false, false)?;
        self.shared().await?.query(cmd).await
    }

    /// Sends one of the command methods' commands on a shared connection.
    pub(crate) async fn query_raw<T: FromValue>(
        &self,
        name: &'static str,
        args: &[&dyn ToArg],
    ) -> Result<T, Error> {
        self.shared().await?.query_raw(name, args).await
    }

    /// Sends a pipeline on a shared connection; see [`Client::pipeline`].
    ///
    /// Not cancel safe, like [`Client::query`].
    pub async fn pipeline<T: FromValue>(&self, pipe: &Pipeline) -> Result<T, Error> {
        pipe.check(pipe.is_atomic())?;
        self.shared().await?.pipeline(pipe).await
    }

    commands!();

    /// Takes a connection for this task alone, for blocking commands and
    /// `WATCH`:
    ///
    /// ```no_run
    /// use giong_redis::cmd;
    /// # async fn f(pool: &giong_redis::Pool) -> Result<(), giong_redis::Error> {
    /// let mut conn = pool.take().await?;
    /// let job: Option<(String, String)> =
    ///     conn.query_blocking(&cmd("BRPOP").arg("jobs").arg(10)).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Waits up to the [wait timeout](Self::wait_timeout) when every
    /// connection is taken or busy and the pool is full. Tasks waiting here
    /// are served in the order they came, and commands that wait for a
    /// connection go before a task that asks for one anew. A future that is
    /// not polled when its turn comes is passed over until it is.
    ///
    /// Cancel safe: if the future is dropped, no connection is taken.
    pub async fn take(&self) -> Result<PooledClient, Error> {
        let ticket = Ticket {
            pool: self,
            number: Cell::new(None),
        };
        let client = self
            .acquire(Some(&ticket), |st, max| {
                let number = ticket.number.get();
                // Tasks that came first go first.
                let first = st.takers.front().copied();
                let first = first.filter(|&n| number.map_or(true, |number| n < number));
                if first.is_none() {
                    if let Some(client) = st.take_idle() {
                        return Decision::Ready(client);
                    }
                    if st.room(max) {
                        st.connecting += 1;
                        // The next one need not wait for that.
                        ticket.leave(st, max);
                        return Decision::Connect;
                    }
                }
                let idle = |members| st.idle(members).is_some();
                let for_first = idle(&st.draining) || idle(&st.shared) || st.room(max);
                let number = number.unwrap_or_else(|| {
                    st.next_ticket += 1;
                    st.next_ticket
                });
                ticket.number.set(Some(number));
                let place = st.takers.partition_point(|&n| n < number);
                if st.takers.get(place) != Some(&number) {
                    st.takers.insert(place, number);
                    st.balance(max, Waiter::Take);
                }
                Decision::Wait(first.filter(|_| for_first))
            })
            .await?;
        drop(ticket);
        let (client, expires, generation) = match client {
            Ok(c) => c,
            Err((new, generation)) => {
                self.inner.state.borrow_mut().taken += 1;
                (new, self.expiry(), generation)
            }
        };
        Ok(PooledClient {
            client: Some(client),
            expires,
            generation,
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

    /// Starts the task that watches the sentinels for failovers, once.
    #[cfg(feature = "sentinel")]
    fn start_watcher(&self, st: &mut State) {
        if st.watcher || self.inner.config.sentinel.is_none() {
            return;
        }
        st.watcher = true;
        let state = Rc::downgrade(&self.inner.state);
        let same = state.clone();
        // Ends with the pool, which wakes it when dropped.
        let alive = move |waker: &Waker| {
            let Some(state) = state.upgrade() else {
                return false;
            };
            let mut st = state.borrow_mut();
            st.watcher_waker = Some(giong::companion::kept_waker(waker));
            !st.stopped
        };
        let primary_is = move |at| {
            if let Some(state) = same.upgrade() {
                state.borrow_mut().primary_is(at);
            }
        };
        let watch = crate::sentinel::watch(self.inner.config.clone(), alive, primary_is);
        let start = || giong::budget::outside(|| giong::spawn(watch));
        self.inner.grants.call(start);
    }

    /// The least busy shared connection, or a new one if every open one is
    /// busy and there is room.
    ///
    /// A connection whose oldest command has waited more than [`STALLED`]
    /// is passed over while another will do: commands queue behind it in
    /// order, so a slow one would hold up everything sent after it on that
    /// connection.
    async fn shared(&self) -> Result<Lent<'_>, Error> {
        let client = self
            .acquire(None, |st, max| {
                let room = st.room(max);
                // The clock is read only if a connection is busy.
                let mut now = None;
                let mut stalled = |c: &Client| match c.head_since() {
                    None => false,
                    Some(t) => t + STALLED < *now.get_or_insert_with(Instant::now),
                };
                // A connection past its lifetime takes no new command, so
                // that it frees up and closes.
                let usable = |m: &Member| !m.retiring;
                // Busy means used by other tasks right now.
                let mut best: Option<usize> = None;
                for (i, m) in st.shared.iter().enumerate() {
                    if usable(m)
                        && !stalled(&m.client)
                        && best.map_or(true, |b| {
                            Rc::strong_count(&m.client) < Rc::strong_count(&st.shared[b].client)
                        })
                    {
                        best = Some(i);
                    }
                }
                let pick = match best {
                    Some(i) if Rc::strong_count(&st.shared[i].client) == 1 || !room => Some(i),
                    _ if room => {
                        st.connecting += 1;
                        return Decision::Connect;
                    }
                    // Every connection is stalled and the pool is full: the
                    // one whose oldest command has waited least, which is
                    // the one most likely to be moving.
                    _ => st
                        .shared
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| usable(m))
                        .max_by_key(|(_, m)| m.client.head_since())
                        .map(|(i, _)| i),
                };
                match pick {
                    Some(i) => {
                        let m = &mut st.shared[i];
                        m.lent = true;
                        Decision::Ready(m.client.clone())
                    }
                    None => {
                        let first = st.takers.front().copied();
                        Decision::Wait(first.filter(|_| st.idle(&st.draining).is_some()))
                    }
                }
            })
            .await?;
        let client = match client {
            Ok(c) => c,
            Err((new, generation)) => self.share(new, generation),
        };
        Ok(Lent {
            pool: self,
            client: Some(client),
        })
    }

    /// Puts a new connection, opened in `generation`, among the shared ones.
    fn share(&self, new: Client, generation: u64) -> Rc<Client> {
        let c = Rc::new(new);
        let mut st = self.inner.state.borrow_mut();
        // Opened to the primary of before a failover seen meanwhile: used for
        // the command it was opened for, then left behind.
        let current = st.is_current(&c, generation);
        let generation = if current { st.generation } else { generation };
        st.shared.push(Member {
            client: c.clone(),
            lent: false,
            used: Instant::now(),
            expires: self.expiry(),
            retiring: !current,
            generation,
        });
        c
    }

    /// Opens a connection for this task (see [`Attempt`]). `None` when this
    /// future was not polled while the connection was there, and the others
    /// have it.
    ///
    /// Takes no longer than the connect timeout. If the future is dropped, the
    /// connection being opened is closed.
    async fn open(&self) -> Result<Option<(Client, u64)>, Error> {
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
            #[cfg(feature = "sentinel")]
            self.start_watcher(&mut st);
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

    /// Wakes every task waiting for a connection, to look again: the commands
    /// first (see [`let_called_look`](Self::let_called_look)).
    fn notify(&self) {
        let (commands, tasks) = {
            let mut st = self.inner.state.borrow_mut();
            (st.commands.call(), std::mem::take(&mut st.waiters))
        };
        for w in commands.into_iter().chain(tasks) {
            crate::wake(w);
        }
    }

    /// Before a task of `take` looks: a command that was called for room looks
    /// first. That task may be the one which made the room, and asks again at
    /// once, over and over. Two turns, as a set of futures in one task may poll
    /// a future again at once when it wakes itself, before the command's task
    /// runs; no more, as the command may be a future that nobody polls.
    async fn let_called_look(&self, ticket: &Ticket<'_>) {
        for turn in 0.. {
            {
                let mut st = self.inner.state.borrow_mut();
                if ticket.number.get() == st.takers.front().copied() {
                    st.looks += 1;
                }
                if turn == 2 || st.commands.called == 0 {
                    break;
                }
            }
            giong::yield_now().await;
        }
    }

    /// Runs `decide` until it hands out a connection (`Ok`), or a new one is
    /// opened for the caller (`Err(client)`), or the wait times out.
    async fn acquire<T>(
        &self,
        ticket: Option<&Ticket<'_>>,
        mut decide: impl FnMut(&mut State, usize) -> Decision<T>,
    ) -> Result<Result<T, (Client, u64)>, Error> {
        let kind = ticket.map_or(Waiter::Command, |_| Waiter::Take);
        let _wait = giong::observe::wait(giong::observe::Wait::Pool, "redis");
        // A timeout too long for the clock (`Duration::MAX`) means none.
        let mut deadline = Instant::now().checked_add(self.inner.wait_timeout);
        // Failed attempts to open a connection so far: when one fails while
        // this task waits, and the pool has no connection open to wait for,
        // the task fails with its error rather than try again at once.
        let mut failed_before = self.inner.state.borrow().failures;
        let mut waited = false;
        // The one that goes before this one, with `State::looks`, and for how
        // many turns it has not looked since.
        let mut behind = None;
        loop {
            if let Some(ticket) = ticket {
                self.let_called_look(ticket).await;
            }
            let (decision, returned) = {
                let mut st = self.inner.state.borrow_mut();
                let none_open = st.shared.is_empty() && st.draining.is_empty() && st.taken == 0;
                if waited && none_open && st.failures != failed_before {
                    if let Some(e) = st.failing.clone() {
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
                // Connections that broke, or whose server became a replica
                // (`READONLY`, after a failover), are left behind; they
                // close once the commands on them are answered.
                let swept = st.sweep(None, self.inner.idle_timeout);
                // Two turns, as in `let_called_look`.
                if let Some((first, 1)) = behind {
                    st.leave_out(first, self.inner.max_size);
                }
                let returned = st.balance(self.inner.max_size, kind) || swept;
                let decision = decide(&mut st, self.inner.max_size);
                let first = match decision {
                    Decision::Wait(first) => first.map(|ticket| (ticket, st.looks)),
                    _ => None,
                };
                behind = first.map(|first| match behind {
                    Some((before, turns)) if before == first => (first, turns + 1),
                    _ => (first, 0),
                });
                (decision, returned)
            };
            if returned {
                self.notify();
            }
            match decision {
                Decision::Ready(c) => return Ok(Ok(c)),
                Decision::Connect => {
                    if kind == Waiter::Take {
                        // The next in line may find room too.
                        self.notify();
                    }
                    if let Some(new) = self.open().await? {
                        return Ok(Err(new));
                    }
                    // It looks as one that comes now.
                    deadline = Instant::now().checked_add(self.inner.wait_timeout);
                    failed_before = self.inner.state.borrow().failures;
                    waited = false;
                }
                Decision::Wait(_) => {
                    waited = true;
                    self.inner.state.borrow_mut().waiting += 1;
                    let mut waiting = Waiting {
                        pool: self,
                        round: None,
                    };
                    let mut registered = false;
                    let woken = poll_fn(|cx| {
                        if registered {
                            return Poll::Ready(());
                        }
                        registered = true;
                        // Behind one that may not be polled it looks again by
                        // itself. A task of `take` is not among those to wake
                        // then: the one that goes first is to look first.
                        if behind.is_some() {
                            cx.waker().wake_by_ref();
                        }
                        let mut st = self.inner.state.borrow_mut();
                        let kept = giong::companion::kept_waker(cx.waker());
                        if kind == Waiter::Command {
                            waiting.round = Some(st.commands.wait(kept));
                        } else if behind.is_none() {
                            st.waiters.push(kept);
                        }
                        Poll::Pending
                    });
                    let timed_out = match deadline {
                        Some(deadline) => {
                            let left = deadline.saturating_duration_since(Instant::now());
                            giong::time::timeout(left, woken).await.is_err()
                        }
                        None => {
                            woken.await;
                            false
                        }
                    };
                    if timed_out {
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
        let waiters = {
            let mut st = state.borrow_mut();
            let now = Instant::now();
            let room = st.sweep(Some(now), idle_timeout);
            // Connections unused since the last round give back their TLS
            // record keys: off the request path, and at most a period late.
            st.rest(now, period);
            if room {
                // Room for a new connection.
                let mut all = st.commands.call();
                all.append(&mut st.waiters);
                all
            } else {
                Vec::new()
            }
        };
        for w in waiters {
            crate::wake(w);
        }
    }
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

/// A shared connection lent to one command or pipeline. Dropping it, when
/// the reply came or the future was dropped, tells waiting tasks to look
/// again: the connection may have become free to take.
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
        self.client = None;
        self.pool.notify();
    }
}

/// A connection taken from a [`Pool`] with [`Pool::take`]. It dereferences
/// to the [`Client`], and goes back to the pool when dropped.
pub struct PooledClient {
    client: Option<Client>,
    /// When the connection is to be closed rather than go back.
    expires: Instant,
    /// The pool's `generation` when the connection was opened: from before
    /// a failover, it is closed rather than go back.
    generation: u64,
    pool: Pool,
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
        {
            let mut st = self.pool.inner.state.borrow_mut();
            st.taken -= 1;
            // A blocking command still in flight was cancelled: it would
            // hold up the commands of other tasks until it returns.
            let now = Instant::now();
            if !client.is_closed() && !client.is_blocked() && !client.is_stale() {
                if now >= self.expires {
                    // Past its lifetime: closed (dropped) instead of going
                    // back.
                    st.recycled += 1;
                } else if st.is_current(&client, self.generation) {
                    let generation = st.generation;
                    st.shared.push(Member {
                        client: Rc::new(client),
                        lent: false,
                        used: now,
                        expires: self.expires,
                        retiring: false,
                        generation,
                    });
                }
            }
        }
        self.pool.notify();
    }
}

impl std::fmt::Debug for PooledClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PooledClient").field(&**self).finish()
    }
}
