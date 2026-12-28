//! The connections to one origin, handed out first come, first served.
//!
//! A request that finds no idle connection and no room to open one waits in
//! line. A connection that comes back goes to the first in line, and so does
//! the room left by one that closed: a request that has just finished cannot
//! jump the queue by asking again at once, so no request waits for long
//! while others are served.
//!
//! An HTTP/2 connection is not handed out: it stays in the pool and every
//! request that finds room on it sends its stream there. Once an origin is
//! known to speak HTTP/2, a request that would open a connection while one
//! is being opened waits for it instead, so that a burst of requests shares
//! one connection rather than opening one each. So does a request to an
//! `https` origin offered HTTP/2 through ALPN whose protocol is not known
//! yet: should ALPN pick HTTP/1.1, the requests in line are told to look
//! again, and open their own.
//!
//! Such a connection is opened in a task of its own ([`SharedOpening`]), not by the
//! request that needs it first: that one may be kept without being polled
//! again, and would hold up all the others. For the same reason no single
//! request is given the turn to open one: whichever in line is polled first,
//! while nobody opens one and there is room, has it opened.
//!
//! Such a task connects under the capability grants of the request that needs
//! the connection first. If those keep it from some of the addresses of the
//! host, those who are not under them may do better: they stop waiting for it,
//! and have another connection opened.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use giong::companion::MadeUnder;
use giong::JoinHandle;

use super::conn::Conn;
use super::proxy::Route;
use super::{h2, Error, ErrorKind};

/// The connections to one origin.
#[derive(Default)]
pub(crate) struct HostPool {
    /// Connections not in use, the most recently used last. Only ever
    /// non-empty while nobody waits.
    idle: Vec<Conn>,
    /// Connections open, being opened, or in use.
    open: usize,
    waiters: VecDeque<Rc<Waiter>>,
    /// HTTP/2 connections, each counted in `open`, with an identifier.
    h2: Vec<(u64, h2::Connection)>,
    next_h2: u64,
    /// The origin chose HTTP/2 the last time a connection was opened.
    h2_known: bool,
    /// HTTP/2 is offered to the origin through ALPN.
    h2_offered: bool,
    /// The origin chose HTTP/1.1 the last time a connection was opened,
    /// although HTTP/2 was offered.
    h1_seen: bool,
    /// What opens a connection to an origin expected to speak HTTP/2, for all
    /// who wait in line.
    opening: Option<Attempt>,
    /// The same for those alone who are under these capability grants
    /// ([`SharedOpening::set_apart`]).
    apart: Vec<(Attempt, MadeUnder)>,
    next_attempt: u64,
    failing: Failing,
}

/// Whether the last connection that a line waited for could not be opened.
#[derive(Default)]
enum Failing {
    #[default]
    No,
    /// One for those alone who are under these capability grants, the last of
    /// such.
    Under(MadeUnder),
    /// One for all in line.
    All,
}

impl Failing {
    /// One could not be opened, `for_all` in line or for those under the
    /// grants in force.
    fn note(&mut self, for_all: bool) {
        match self {
            _ if for_all => *self = Failing::All,
            Failing::All => {}
            Failing::No | Failing::Under(_) => *self = Failing::Under(MadeUnder::new()),
        }
    }
}

/// The task that holds a [`SharedOpening`].
pub(crate) struct Attempt {
    id: u64,
    task: JoinHandle<()>,
}

impl Attempt {
    /// `id` is that of the opening ([`SharedOpening::id`]).
    pub(crate) fn new(id: u64, task: JoinHandle<()>) -> Self {
        Self { id, task }
    }
}

pub(crate) type Shared = Rc<RefCell<HostPool>>;

struct Waiter {
    grant: RefCell<Option<Taken>>,
    waker: RefCell<Option<Waker>>,
    /// The attempt that it had made to open a connection.
    opener: Cell<Option<u64>>,
    /// The capability grants that the request was polled under the last time.
    under: RefCell<MadeUnder>,
}

impl Waiter {
    fn is_under(&self, grants: &MadeUnder) -> bool {
        self.under.borrow().same(grants)
    }
}

/// The one in line that had a connection opened, unless it was dropped or got
/// another.
pub(crate) struct Opener(Option<Rc<Waiter>>);

impl Opener {
    /// Nobody in line: the request opened the connection by itself.
    pub(crate) fn none() -> Self {
        Self(None)
    }
}

/// What [`acquire`] got.
pub(crate) enum Taken {
    /// A connection that has carried requests before.
    Reused(Conn),
    /// Room for a connection of the request's own, counted in `open`: open
    /// one, and call [`free`] if that fails.
    Open,
    /// The HTTP/1.1 connection that this request had opened.
    New(Conn),
    /// The HTTP/2 connection that this request had opened.
    NewH2(h2::Connection),
    /// Why the connection that this request had opened could not be.
    Failed(Error),
    /// An HTTP/2 connection may have room now: look again.
    Retry,
}

impl HostPool {
    /// Open connections, and how many of them are idle.
    pub(crate) fn counts(&self) -> (usize, usize) {
        let idle_h2 = self.h2.iter().filter(|(_, c)| c.streams() == 0).count();
        (self.open, self.idle.len() + idle_h2)
    }

    /// Whether a connection opened now should speak HTTP/2: the origin did
    /// last time, or it is offered HTTP/2 and has not turned it down.
    fn expects_h2(&self) -> bool {
        self.h2_known || (self.h2_offered && !self.h1_seen)
    }

    /// The first waiter still waiting.
    fn next_waiter(&mut self) -> Option<Rc<Waiter>> {
        // A waiter whose request was dropped is held by the queue alone.
        while let Some(w) = self.waiters.pop_front() {
            if Rc::strong_count(&w) > 1 {
                return Some(w);
            }
        }
        None
    }

    /// Whether `waiter` waits for a connection that nobody opens.
    fn lacks_opening(&self, waiter: &Waiter) -> bool {
        self.opening.is_none()
            && self.expects_h2()
            && !self.apart.iter().any(|(_, under)| waiter.is_under(under))
    }

    /// The same, where there is a place for one.
    fn needs_opening(&self, waiter: &Waiter, max: usize) -> bool {
        self.open < max && self.lacks_opening(waiter)
    }

    /// Whether an opening is only for requests of which none is in line.
    fn has_unwanted(&self) -> bool {
        let wanted = |under: &MadeUnder| self.waiters.iter().any(|w| w.is_under(under));
        self.apart.iter().any(|(_, under)| !wanted(under))
    }

    /// Takes the openings that nobody in line waits for, to be ended.
    fn unwanted(&mut self) -> Vec<Attempt> {
        let mut unwanted = Vec::new();
        if self.waiters.is_empty() {
            unwanted.extend(self.opening.take());
        }
        for (attempt, under) in std::mem::take(&mut self.apart) {
            if self.waiters.iter().any(|w| w.is_under(&under)) {
                self.apart.push((attempt, under));
            } else {
                // Nor for the one that had it made, if that is still in line.
                let made = |w: &&Rc<Waiter>| w.opener.get() == Some(attempt.id);
                self.waiters
                    .iter()
                    .filter(made)
                    .for_each(|w| w.opener.set(None));
                unwanted.push(attempt);
            }
        }
        unwanted
    }

    /// Attempt `id` is over. Whether it was for all in line, and the one there
    /// that had it made, which leaves the line. One that is under other
    /// capability grants by now than an attempt that was for some alone has no
    /// part in it any more.
    fn over(&mut self, id: u64) -> (bool, Opener) {
        let for_all = self.opening.as_ref().is_some_and(|a| a.id == id);
        let mut under = None;
        if for_all {
            self.opening = None;
        } else if let Some(at) = self.apart.iter().position(|(a, _)| a.id == id) {
            under = Some(self.apart.remove(at).1);
        }
        let made = |w: &Rc<Waiter>| {
            w.opener.get() == Some(id) && under.as_ref().map_or(true, |under| w.is_under(under))
        };
        let at = self.waiters.iter().position(made);
        let opener = Opener(at.and_then(|at| self.waiters.remove(at)));
        (for_all, opener)
    }
}

/// Ends attempts that were taken out of the pool, which is not borrowed: that
/// drops their [`SharedOpening`]s.
fn end(attempts: Vec<Attempt>) {
    attempts.iter().for_each(|attempt| attempt.task.abort());
}

fn grant(waiter: &Waiter, grant: Taken) {
    *waiter.grant.borrow_mut() = Some(grant);
    if let Some(w) = waiter.waker.borrow_mut().take() {
        crate::wake(w);
    }
}

/// A connection for one request: an idle one (unless `fresh`), or room to
/// open one, waiting in line when there is neither. `h2` says the origin
/// is known to speak HTTP/2 before any connection is opened (prior
/// knowledge); `h2_offered`, that it is offered HTTP/2 through ALPN, so
/// that while its first connection is being opened the others wait for it.
/// `open` starts the task that opens a connection for all in line, which
/// holds a [`SharedOpening`], unless the request is to look in another pool.
/// Cancel safe: a request dropped while it waits gives its place, or what
/// it was granted, to the next in line. The last one dropped ends the opening
/// that it waited for.
pub(crate) async fn acquire(
    pool: &Shared,
    max: usize,
    idle_timeout: Duration,
    fresh: bool,
    h2: bool,
    h2_offered: bool,
    open: impl Fn() -> Option<Attempt>,
) -> Taken {
    let waiter = {
        let mut p = pool.borrow_mut();
        p.h2_known |= h2;
        p.h2_offered |= h2_offered;
        if p.waiters.is_empty() {
            if fresh {
                // Make room by closing an idle connection, if need be.
                if p.open >= max && p.idle.pop().is_some() {
                    p.open -= 1;
                }
            } else {
                while let Some(conn) = p.idle.pop() {
                    if idle_for(conn.idle_since) >= idle_timeout || conn.is_spoiled() {
                        p.open -= 1;
                        continue;
                    }
                    return Taken::Reused(conn);
                }
            }
            if p.open < max && !p.expects_h2() {
                p.open += 1;
                return Taken::Open;
            }
        }
        let waiter = Rc::new(Waiter {
            grant: RefCell::default(),
            waker: RefCell::default(),
            opener: Cell::default(),
            under: RefCell::new(MadeUnder::new()),
        });
        p.waiters.push_back(waiter.clone());
        waiter
    };
    let guard = InLine { pool, waiter };
    // A connection put back finished a response a moment ago, so it is not
    // checked for a close the way an idle one is: should the server have closed
    // it since, the request finds out at once (see `Failure::NothingReceived`).
    poll_fn(|cx| {
        let waiter = &guard.waiter;
        if let Some(granted) = waiter.grant.borrow_mut().take() {
            return Poll::Ready(granted);
        }
        *waiter.waker.borrow_mut() = Some(giong::companion::kept_waker(cx.waker()));
        // A request may be polled in one grant first and in another later. What
        // it has opened now is opened under those in force now.
        *waiter.under.borrow_mut() = MadeUnder::new();
        let mut p = pool.borrow_mut();
        if p.open >= max && p.lacks_opening(waiter) && p.has_unwanted() {
            // Its place is for one that somebody waits for.
            let unwanted = p.unwanted();
            drop(p);
            end(unwanted);
            p = pool.borrow_mut();
        }
        if p.needs_opening(waiter, max) {
            p.open += 1;
            drop(p);
            let Some(attempt) = open() else {
                pool.borrow_mut().open -= 1;
                return Poll::Ready(Taken::Retry);
            };
            waiter.opener.set(Some(attempt.id));
            pool.borrow_mut().opening = Some(attempt);
        }
        Poll::Pending
    })
    .await
}

/// Puts a connection that can carry another request back: to the first in
/// line, or among the idle ones.
pub(crate) fn put_back(pool: &Shared, conn: Conn, idle_timeout: Duration) {
    let mut p = pool.borrow_mut();
    if let Some(w) = p.next_waiter() {
        drop(p);
        grant(&w, Taken::Reused(conn));
        return;
    }
    let before = p.idle.len();
    p.idle.retain(|c| idle_for(c.idle_since) < idle_timeout);
    p.open -= before - p.idle.len();
    p.idle.push(conn);
}

/// Closes the connections that have been idle for `idle_timeout`, and lets
/// those idle for `rest_after` give back their TLS record keys (see
/// `Conn::rest`). Returns whether the origin is left with no connection and
/// nobody waiting.
pub(crate) fn sweep(pool: &Shared, idle_timeout: Duration, rest_after: Duration) -> bool {
    let mut p = pool.borrow_mut();
    let before = p.idle.len();
    p.idle.retain(|c| {
        let idle = idle_for(c.idle_since);
        if idle >= rest_after && idle < idle_timeout {
            c.rest();
        }
        idle < idle_timeout
    });
    p.open -= before - p.idle.len();
    p.open == 0 && p.waiters.is_empty()
}

/// Gives up a place: a connection closed, or one could not be opened. The
/// first in line may open one instead; where it would be everybody's, whoever
/// in line is polled first has it opened.
pub(crate) fn free(pool: &Shared) {
    leave(pool);
    let p = pool.borrow();
    if p.expects_h2() && p.opening.is_none() {
        let wakers: Vec<_> = p.waiters.iter().filter_map(|w| w.waker.take()).collect();
        drop(p);
        wakers.into_iter().for_each(crate::wake);
    }
}

/// Gives up a place, to the first in line if that opens a connection of its
/// own.
fn leave(pool: &Shared) {
    let mut p = pool.borrow_mut();
    if !p.expects_h2() {
        if let Some(w) = p.next_waiter() {
            drop(p);
            grant(&w, Taken::Open);
            return;
        }
    }
    p.open -= 1;
}

/// A connection that is being opened for all in line, by the task that holds
/// this. It has a place in `open`. However it ends, the line goes on.
pub(crate) struct SharedOpening {
    id: u64,
    pool: Shared,
    route: Route,
    ended: bool,
}

impl SharedOpening {
    pub(crate) fn new(pool: &Shared, route: &Route) -> Self {
        let mut p = pool.borrow_mut();
        p.next_attempt += 1;
        Self {
            id: p.next_attempt,
            pool: pool.clone(),
            route: route.clone(),
            ended: false,
        }
    }

    /// Tells it from the other openings of the pool.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn route(&self) -> &Route {
        &self.route
    }

    /// The capability grants in force, those of the request that had it opened,
    /// keep it from some of the addresses of the host. From now on it is for
    /// the requests under the same ones alone: the server may answer the others
    /// at an address where this one does not go.
    pub(crate) fn set_apart(&self) {
        let mut p = self.pool.borrow_mut();
        let Some(attempt) = p.opening.take() else {
            return;
        };
        if attempt.id != self.id {
            p.opening = Some(attempt);
            return;
        }
        let under = MadeUnder::new();
        let others = p.waiters.iter().filter(|w| !w.is_under(&under));
        let wakers: Vec<_> = others.filter_map(|w| w.waker.take()).collect();
        p.apart.push((attempt, under));
        drop(p);
        wakers.into_iter().for_each(crate::wake);
    }

    /// The connection is open, and keeps the place. Returns the pool, to be
    /// told at once what it speaks ([`add_h2`], [`share_h1`]).
    pub(crate) fn opened(mut self) -> (Shared, Opener) {
        self.ended = true;
        let mut p = self.pool.borrow_mut();
        p.failing = Failing::No;
        let (_, opener) = p.over(self.id);
        drop(p);
        (self.pool.clone(), opener)
    }

    /// The connection could not be opened. The error is for the request that
    /// had it opened, alone: the reason may be what that one may do. The others
    /// try again, `max` connections at most.
    pub(crate) async fn failed(mut self, error: Error, max: usize) {
        // A refusal by a capability grant says nothing about the server.
        let refused = giong::grant::is_refusal(&error);
        let for_all = self.end(error);
        if !refused {
            self.pool.borrow_mut().failing.note(for_all);
        }
        leave(&self.pool);
        // They are woken one by one, until one has the next connection opened:
        // all at once, they would do so again after every failure. One that was
        // woken and did nothing until this task runs again may not be polled at
        // all: the next one's turn.
        loop {
            let next = {
                let p = self.pool.borrow();
                let mut left = p.waiters.iter().filter(|w| p.needs_opening(w, max));
                left.find_map(|w| w.waker.take())
            };
            let Some(next) = next else { return };
            crate::wake(next);
            giong::yield_now().await;
        }
    }

    /// Whether it was for all in line.
    fn end(&mut self, error: Error) -> bool {
        self.ended = true;
        let (for_all, opener) = self.pool.borrow_mut().over(self.id);
        if let Opener(Some(w)) = opener {
            grant(&w, Taken::Failed(error));
        }
        for_all
    }
}

impl Drop for SharedOpening {
    fn drop(&mut self) {
        if !self.ended {
            // Nobody waits for it any more, or its task panicked, or went with
            // the runtime.
            self.end(Error::new(
                ErrorKind::Connect,
                format!("opening a connection to {} was cut off", self.route.origin),
            ));
            free(&self.pool);
        }
    }
}

/// The HTTP/2 connection with the most room of those that have some and are
/// `given` to the request. [`NotGiven`] if only others have.
pub(crate) fn h2_with_room(
    pool: &Shared,
    given: impl Fn(&h2::Connection) -> bool,
) -> Result<Option<h2::Connection>, NotGiven> {
    let p = pool.borrow();
    let with_room = || p.h2.iter().map(|(_, c)| c).filter(|c| c.has_room());
    match with_room().filter(|c| given(c)).min_by_key(|c| c.streams()) {
        Some(c) => Ok(Some(c.clone())),
        None if with_room().next().is_some() => Err(NotGiven),
        None => Ok(None),
    }
}

/// The connections of a pool are not for this request: its capability grants
/// do not give the address they go to.
pub(crate) struct NotGiven;

/// The HTTP/2 connections that can take requests, now or once a stream ends.
pub(crate) fn usable_h2(pool: &Shared) -> Vec<h2::Connection> {
    let p = pool.borrow();
    let usable = p.h2.iter().map(|(_, c)| c).filter(|c| c.is_usable());
    usable.cloned().collect()
}

/// The HTTP/2 connections that can take requests and have none in
/// progress, with their identifiers.
pub(crate) fn idle_h2(pool: &Shared) -> Vec<(u64, h2::Connection)> {
    pool.borrow()
        .h2
        .iter()
        .filter(|(_, c)| c.is_usable() && c.streams() == 0)
        .map(|(id, c)| (*id, c.clone()))
        .collect()
}

/// Whether no connection is open, and the last one that a request with the
/// capability grants in force waited for could not be opened. It may say no
/// where requests under several grants wait beside each other: the last failure
/// of one that was for some alone is all that is known.
pub(crate) fn is_out_of_reach(pool: &Shared) -> bool {
    let p = pool.borrow();
    let failing = match &p.failing {
        Failing::No => false,
        Failing::Under(grants) => grants.same(&MadeUnder::new()),
        Failing::All => true,
    };
    failing && p.open == usize::from(p.opening.is_some()) + p.apart.len()
}

/// An identifier for the next HTTP/2 connection.
pub(crate) fn next_h2_id(pool: &Shared) -> u64 {
    let mut p = pool.borrow_mut();
    p.next_h2 += 1;
    p.next_h2
}

/// A connection just opened speaks HTTP/2: it keeps its place in `open`
/// until it ends ([`h2_closed`]), and everyone in line looks again, the one
/// that had it opened first.
pub(crate) fn add_h2(pool: &Shared, id: u64, conn: h2::Connection, opener: Opener) {
    let mut p = pool.borrow_mut();
    p.h2.push((id, conn.clone()));
    p.h2_known = true;
    p.h1_seen = false;
    if let Opener(Some(w)) = opener {
        drop(p);
        grant(&w, Taken::NewH2(conn));
        p = pool.borrow_mut();
    }
    retry_all(p);
}

/// A connection just opened to an `https` origin speaks HTTP/1.1: requests
/// in line no longer wait for an HTTP/2 one, and look again.
pub(crate) fn opened_h1(pool: &Shared) {
    let mut p = pool.borrow_mut();
    let expected_h2 = p.expects_h2();
    p.h1_seen = true;
    p.h2_known = false;
    if expected_h2 {
        retry_all(p);
    }
}

/// As [`opened_h1`], for a connection opened for all in line: it goes to the
/// one that had it opened, or to the first if that one was dropped.
pub(crate) fn share_h1(pool: &Shared, conn: Conn, opener: Opener, idle_timeout: Duration) {
    match opener {
        Opener(Some(w)) => grant(&w, Taken::New(conn)),
        Opener(None) => put_back(pool, conn, idle_timeout),
    }
    opened_h1(pool);
}

fn retry_all(mut p: std::cell::RefMut<'_, HostPool>) {
    let mut waiters = Vec::new();
    while let Some(w) = p.next_waiter() {
        waiters.push(w);
    }
    drop(p);
    for w in waiters {
        grant(&w, Taken::Retry);
    }
}

/// A stream of an HTTP/2 connection ended: the first in line may use its
/// room. If it is not polled any more, the next one may
/// ([`h2::Connection::offered`]).
pub(crate) fn h2_stream_closed(pool: &Shared) {
    let mut p = pool.borrow_mut();
    if p.waiters.is_empty() {
        return;
    }
    let with_room = p.h2.iter().find(|(_, c)| c.has_room());
    let Some(conn) = with_room.map(|(_, c)| c.clone()) else {
        return;
    };
    if let Some(w) = p.next_waiter() {
        drop(p);
        grant(&w, Taken::Retry);
        conn.offered();
    }
}

/// An HTTP/2 connection has room for more streams than it had: everyone in
/// line looks again.
pub(crate) fn h2_more_streams(pool: &Shared) {
    retry_all(pool.borrow_mut());
}

/// HTTP/2 connection `id` ended: it leaves the pool, and its place goes to
/// the first in line.
pub(crate) fn h2_closed(pool: &Shared, id: u64) {
    let mut p = pool.borrow_mut();
    let before = p.h2.len();
    p.h2.retain(|(i, _)| *i != id);
    if p.h2.len() == before {
        return;
    }
    drop(p);
    free(pool);
}

/// A place in line. If the request is dropped after it was granted
/// something, the grant goes to the next in line. The last one to be dropped
/// ends the opening that it waited for.
struct InLine<'a> {
    pool: &'a Shared,
    waiter: Rc<Waiter>,
}

impl Drop for InLine<'_> {
    fn drop(&mut self) {
        let granted = self.waiter.grant.borrow_mut().take();
        match granted {
            Some(Taken::Reused(conn) | Taken::New(conn)) => {
                put_back(self.pool, conn, Duration::MAX);
            }
            Some(Taken::Open) => free(self.pool),
            // Passed on, in case it was the room a stream left.
            Some(Taken::Retry | Taken::NewH2(_)) => h2_stream_closed(self.pool),
            Some(Taken::Failed(_)) => {}
            None => {
                let mut p = self.pool.borrow_mut();
                let before = p.waiters.len();
                p.waiters.retain(|w| !Rc::ptr_eq(w, &self.waiter));
                if p.waiters.len() < before {
                    let unwanted = p.unwanted();
                    drop(p);
                    end(unwanted);
                }
            }
        }
        // It may be the last that an opening was for. If it does not come back
        // at once, the next that needs the place takes it.
        let p = self.pool.borrow();
        if p.has_unwanted() {
            let mut left = p.waiters.iter().filter(|w| p.lacks_opening(w));
            let next = left.find_map(|w| w.waker.take());
            drop(p);
            next.into_iter().for_each(crate::wake);
        }
    }
}

/// How long a connection put back at `since` has been idle, by the
/// worker's clock of this turn (`giong::time::turn_clock`), which also
/// stamps connections as they are put back: one clock read a turn, not one
/// for every request. That clock is behind the real time by at most the
/// turn so far, at both ends.
fn idle_for(since: Instant) -> Duration {
    giong::time::turn_clock().saturating_duration_since(since)
}

#[cfg(test)]
mod tests {
    use super::super::url::Url;
    use super::*;

    /// What a request gets whose opening `task` does.
    async fn taken(task: impl Fn(SharedOpening) -> JoinHandle<()>) -> (Shared, Taken) {
        let pool = Shared::default();
        let route = Route::new(Url::parse("http://localhost/").unwrap().origin(), None);
        let open = || {
            let opening = SharedOpening::new(&pool, &route);
            Some(Attempt::new(opening.id(), task(opening)))
        };
        let idle = Duration::from_secs(60);
        let wait = acquire(&pool, 1, idle, false, true, false, open);
        let taken = giong::time::timeout(Duration::from_secs(30), wait).await;
        let taken = taken.expect("held up by an opening that ended");
        (pool, taken)
    }

    #[test]
    fn an_opening_that_is_cut_off_ends_the_wait_for_it() {
        giong::block_on(async {
            // As when its task panics.
            let cut_off = |opening| giong::spawn(async move { drop(opening) });
            let (pool, taken) = taken(cut_off).await;
            let Taken::Failed(e) = taken else {
                panic!("not an error");
            };
            assert_eq!(e.kind(), ErrorKind::Connect);
            assert!(e.to_string().contains("http://localhost"), "{e}");
            assert_eq!(pool.borrow().counts(), (0, 0));
        });
    }

    /// Requests of one tenant beside others in a line for one connection, where
    /// the tenant's grant leaves it some of the addresses alone.
    #[cfg(feature = "unstable-grants")]
    mod apart {
        use std::future::Future;
        use std::pin::Pin;

        use giong::grant::Grant;
        use giong::sync::Notify;

        use super::*;

        /// One request in line, and whether it was given something.
        type Request = Pin<Box<dyn Future<Output = Taken>>>;

        struct Line {
            pool: Shared,
            tenant: Grant,
            /// Lets the openings go on, once they are looking for the server.
            found: Rc<Notify>,
            /// The openings that were begun and those that ended.
            begun: Rc<Cell<u32>>,
            ended: Rc<Cell<u32>>,
        }

        /// Ends with what holds it.
        struct Ends(Rc<Cell<u32>>);

        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        impl Line {
            fn new() -> Self {
                Self {
                    pool: Shared::default(),
                    tenant: Grant::builder("tenant").build().unwrap(),
                    found: Rc::default(),
                    begun: Rc::default(),
                    ended: Rc::default(),
                }
            }

            /// A request. An opening of the tenant's is set apart once the
            /// server is found, and gets no answer until it is found again:
            /// that it was the `n`th. Another gets this at once.
            fn request(&self) -> Request {
                let (pool, found) = (self.pool.clone(), self.found.clone());
                let (begun, ended) = (self.begun.clone(), self.ended.clone());
                let tenant = self.tenant.clone();
                Box::pin(async move {
                    let route = Url::parse("http://localhost/").unwrap().origin();
                    let route = Route::new(route, None);
                    let own = tenant.scope(|| async { MadeUnder::new() }).await;
                    let open = || {
                        begun.set(begun.get() + 1);
                        let opening = SharedOpening::new(&pool, &route);
                        let (id, n) = (opening.id(), begun.get());
                        let apart = own.same(&MadeUnder::new());
                        let (found, ends) = (found.clone(), Ends(ended.clone()));
                        let task = giong::spawn(async move {
                            let _ends = ends;
                            if apart {
                                found.notified().await;
                                opening.set_apart();
                                found.notified().await;
                            }
                            let error = Error::new(ErrorKind::Connect, format!("no. {n}"));
                            opening.failed(error, 1).await;
                        });
                        Some(Attempt::new(id, task))
                    };
                    let idle = Duration::from_secs(60);
                    acquire(&pool, 1, idle, false, true, false, open).await
                })
            }

            /// Polls a request of the tenant's, which has to wait.
            async fn waits(&self, request: &mut Request) {
                self.tenant.scope(|| waits(request)).await;
            }

            async fn server_is_found(&self) {
                self.found.notify_one();
                giong::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn waits(request: &mut Request) {
            let pending = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx).is_pending()));
            assert!(pending.await);
        }

        /// The request gets its own opening, the second.
        async fn goes_on(request: Request) {
            let taken = giong::time::timeout(Duration::from_secs(30), request).await;
            let taken = taken.expect("held up by an opening that nobody waits for");
            let Taken::Failed(e) = taken else {
                panic!("not an error");
            };
            assert!(e.to_string().contains("no. 2"), "{e}");
        }

        #[test]
        fn an_opening_set_apart_for_nobody_gives_its_place_up() {
            giong::block_on(async {
                let line = Line::new();
                let (mut first, second) = (line.request(), line.request());
                line.waits(&mut first).await;
                let second = giong::spawn(goes_on(second));
                giong::yield_now().await;
                drop(first);
                assert_eq!((line.begun.get(), line.ended.get()), (1, 0));
                line.server_is_found().await;
                second.await.unwrap();
                assert_eq!((line.begun.get(), line.ended.get()), (2, 2));
            });
        }

        #[test]
        fn an_opening_apart_gives_its_place_up_when_its_last_request_left() {
            giong::block_on(async {
                let line = Line::new();
                let (mut first, second) = (line.request(), line.request());
                line.waits(&mut first).await;
                let second = giong::spawn(goes_on(second));
                line.server_is_found().await;
                assert_eq!((line.begun.get(), line.ended.get()), (1, 0));
                // As when another connection has room again.
                let left = line.pool.borrow_mut().next_waiter().unwrap();
                grant(&left, Taken::Retry);
                drop(left);
                assert!(matches!(first.await, Taken::Retry));
                second.await.unwrap();
                assert_eq!((line.begun.get(), line.ended.get()), (2, 2));
            });
        }

        #[test]
        fn an_opening_apart_is_not_for_a_request_that_left_its_grant() {
            giong::block_on(async {
                let line = Line::new();
                let (mut first, mut second) = (line.request(), line.request());
                line.waits(&mut first).await;
                line.waits(&mut second).await;
                line.server_is_found().await;
                // It had the opening made, and is in the grant no more.
                waits(&mut first).await;
                drop(second);
                goes_on(first).await;
                assert_eq!((line.begun.get(), line.ended.get()), (2, 2));
            });
        }

        #[test]
        fn the_error_of_an_opening_apart_is_not_for_a_request_that_left_its_grant() {
            giong::block_on(async {
                let line = Line::new();
                let (mut first, mut second) = (line.request(), line.request());
                line.waits(&mut first).await;
                line.waits(&mut second).await;
                line.server_is_found().await;
                waits(&mut first).await;
                line.server_is_found().await;
                assert_eq!((line.begun.get(), line.ended.get()), (1, 1));
                goes_on(first).await;
            });
        }
    }
}
