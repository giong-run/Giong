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

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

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
    /// The task that opens a connection to an origin expected to speak
    /// HTTP/2, for all who wait in line.
    opening: Option<JoinHandle<()>>,
    /// The last one for all who wait in line could not be opened.
    failing: bool,
}

pub(crate) type Shared = Rc<RefCell<HostPool>>;

#[derive(Default)]
struct Waiter {
    grant: RefCell<Option<Taken>>,
    waker: RefCell<Option<Waker>>,
    /// It had the connection opened that is being opened now.
    opener: Cell<bool>,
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

    /// The one in line that had the connection opened that is being opened,
    /// unless it was dropped or got another. It leaves the line.
    fn opener(&mut self) -> Option<Rc<Waiter>> {
        let at = self.waiters.iter().position(|w| w.opener.get())?;
        self.waiters.remove(at)
    }

    /// Whether the line waits for a connection that nobody opens.
    fn needs_opening(&self, max: usize) -> bool {
        self.opening.is_none() && self.open < max && self.expects_h2()
    }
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
/// holds a [`SharedOpening`].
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
    open: impl Fn() -> JoinHandle<()>,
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
        let waiter = Rc::new(Waiter::default());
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
        *waiter.waker.borrow_mut() = Some(cx.waker().clone());
        let mut p = pool.borrow_mut();
        if p.needs_opening(max) {
            p.open += 1;
            drop(p);
            waiter.opener.set(true);
            let task = open();
            pool.borrow_mut().opening = Some(task);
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
    pool: Shared,
    route: Route,
    ended: bool,
}

impl SharedOpening {
    pub(crate) fn new(pool: &Shared, route: &Route) -> Self {
        Self {
            pool: pool.clone(),
            route: route.clone(),
            ended: false,
        }
    }

    pub(crate) fn route(&self) -> &Route {
        &self.route
    }

    /// The connection is open, and keeps the place. Returns the pool, to be
    /// told at once what it speaks ([`add_h2`], [`share_h1`]).
    pub(crate) fn opened(mut self) -> Shared {
        self.ended = true;
        let mut p = self.pool.borrow_mut();
        p.opening = None;
        p.failing = false;
        drop(p);
        self.pool.clone()
    }

    /// The connection could not be opened. The error is for the request that
    /// had it opened, alone: the reason may be what that one may do. The others
    /// try again, `max` connections at most.
    pub(crate) async fn failed(mut self, error: Error, max: usize) {
        self.pool.borrow_mut().failing = true;
        self.end(error);
        leave(&self.pool);
        // They are woken one by one, until one has the next connection opened:
        // all at once, they would do so again after every failure. One that was
        // woken and did nothing until this task runs again may not be polled at
        // all: the next one's turn.
        loop {
            let next = {
                let p = self.pool.borrow();
                if !p.needs_opening(max) {
                    return;
                }
                p.waiters.iter().find_map(|w| w.waker.take())
            };
            let Some(next) = next else { return };
            crate::wake(next);
            giong::yield_now().await;
        }
    }

    fn end(&mut self, error: Error) {
        self.ended = true;
        let mut p = self.pool.borrow_mut();
        p.opening = None;
        let opener = p.opener();
        drop(p);
        if let Some(w) = opener {
            grant(&w, Taken::Failed(error));
        }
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

/// The HTTP/2 connection with the most room, if one has room.
pub(crate) fn h2_with_room(pool: &Shared) -> Option<h2::Connection> {
    let p = pool.borrow();
    p.h2.iter()
        .filter(|(_, c)| c.has_room())
        .min_by_key(|(_, c)| c.streams())
        .map(|(_, c)| c.clone())
}

/// Whether the pool holds an HTTP/2 connection that can take requests, now
/// or once a stream ends.
pub(crate) fn has_usable_h2(pool: &Shared) -> bool {
    pool.borrow().h2.iter().any(|(_, c)| c.is_usable())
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

/// Whether no connection is open, and the last one that a line waited for
/// could not be opened.
pub(crate) fn is_out_of_reach(pool: &Shared) -> bool {
    let p = pool.borrow();
    p.failing && p.open == usize::from(p.opening.is_some())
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
pub(crate) fn add_h2(pool: &Shared, id: u64, conn: h2::Connection) {
    let mut p = pool.borrow_mut();
    p.h2.push((id, conn.clone()));
    p.h2_known = true;
    p.h1_seen = false;
    if let Some(w) = p.opener() {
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
pub(crate) fn share_h1(pool: &Shared, conn: Conn, idle_timeout: Duration) {
    let opener = pool.borrow_mut().opener();
    match opener {
        Some(w) => grant(&w, Taken::New(conn)),
        None => put_back(pool, conn, idle_timeout),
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
                if p.waiters.is_empty() && before > 0 {
                    let opening = p.opening.take();
                    drop(p);
                    if let Some(opening) = opening {
                        opening.abort();
                    }
                }
            }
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
        let route = Route {
            origin: Url::parse("http://localhost/").unwrap().origin(),
            proxy: None,
        };
        let open = || task(SharedOpening::new(&pool, &route));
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
}
