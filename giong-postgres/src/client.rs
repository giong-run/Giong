//! A connection: requests are queued, written by one task and answered in
//! order by another, so that any number of tasks can use one connection at
//! once and their statements share round trips.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::net::Shutdown;
use std::ops::Deref;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use giong::companion::MadeUnder;

use crate::config::Config;
use crate::connect::{self, ReadBuf, Startup, Stream};
use crate::error::{DbError, Error, ErrorKind};
use crate::protocol::{self, parse_backend, Backend, MAX_PARAMS};
use crate::row::{Column, ResultSet, Row, RowsBuilder};
use crate::sql_hash::SqlHash;
use crate::store::Store;
use crate::types::{ToSql, Type};

#[cfg(feature = "copy")]
mod copy;
#[cfg(feature = "copy")]
pub use copy::{CopyIn, CopyOut};
#[cfg(feature = "stream")]
mod stream;
#[cfg(feature = "stream")]
pub use stream::RowStream;

/// A connection to a PostgreSQL server.
///
/// Every method takes `&self`, so tasks can share a client (through an `Rc`)
/// and run statements at the same time: their messages go out together and
/// the server answers them in order, one round trip for all of them
/// (pipelining). A [`Transaction`] needs `&mut self`, so that no other task
/// can slip a statement into it.
///
/// Statements are prepared on the server the first time the connection runs
/// them and kept (see
/// [`Config::statement_cache_capacity`](crate::Config::statement_cache_capacity)),
/// so a statement that ran before takes a single round trip.
///
/// A client lives on the worker thread that opened it. Dropping it closes the
/// connection once the statements already sent have been written.
pub struct Client {
    conn: Rc<Conn>,
}

/// A prepared statement on one connection.
pub(crate) struct Statement {
    sql: Rc<str>,
    name: Box<str>,
    params: Vec<Type>,
    columns: Rc<[Column]>,
    /// Set for a statement that is not cached: the connection, so that the
    /// statement can be closed if it was never run.
    conn: Option<Weak<Conn>>,
    closed: Cell<bool>,
    /// It failed in a batch because it writes (`25006`): it is sent on its
    /// own from then on.
    writes: Cell<bool>,
    /// It calls `set_config`.
    sets: bool,
}

impl Drop for Statement {
    fn drop(&mut self) {
        let Some(conn) = self.conn.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        if !self.closed.get() {
            // No Sync: the close travels with the next request.
            if let Ok(mut st) = conn.state.try_borrow_mut() {
                if st.broken.is_none() {
                    let _ = protocol::close_statement(&mut st.out, &self.name);
                    // A batch must end `out` to take more statements.
                    st.batch = None;
                }
            }
        }
    }
}

/// The error for a statement sent in a transaction that can no longer be
/// committed.
#[cold]
#[inline(never)]
fn abandoned() -> Error {
    Error::new(
        ErrorKind::Db,
        "a statement of this transaction was given up before its answer came (its future was \
         dropped, by a timeout say), and it may have run, so the transaction cannot be \
         committed; this statement was not sent. Drop the transaction (which rolls it back) and \
         run it again from the start",
    )
}

/// The error for a statement that went out in one request with an earlier
/// one of its transaction that failed: the server skipped it, where it would
/// have refused it with this SQLSTATE in a request of its own.
#[cold]
#[inline(never)]
fn skipped() -> Error {
    Error::with_sqlstate(
        "25P02",
        "a statement sent just before this one failed, and with it the transaction, so the \
         server skipped this one. Drop the transaction (which rolls it back) and run it again \
         from the start",
    )
}

/// Why the pool's reset of a session ([`RESET`], or [`GUARD`] ahead of it)
/// closed its connection, with everything sent behind it.
#[cold]
#[inline(never)]
fn reset_failed(e: &Error) -> Error {
    let ran = match e.db() {
        // `exit_on_error`: the session ended with the error.
        Some(db) if db.severity() != "ERROR" => "nothing sent on it after that ran",
        _ => {
            "it had not begun yet, so what was sent on it after that may have run in the \
             session of the task before"
        }
    };
    // The server's words alone: a note on `Config::statement_timeout` would be
    // wrong, since the reset has a limit of its own.
    let why = e.db().map_or_else(|| e.what(), ToString::to_string);
    Error::closed(format!(
        "resetting the session of a connection that went back to the pool failed, so it was \
         closed rather than reused, and {ran}: {why}"
    ))
}

/// The error of a connection that the server closed, and said why.
fn server_closed(db: DbError) -> Error {
    Error::with_db(ErrorKind::Closed, "the server closed the connection", db)
}

/// Why a shared connection was closed under its statements.
const LEFT_OPEN: &str = "a statement sent through the pool's shared methods (Pool::batch_execute) \
     left a transaction open on a connection other tasks share, so the connection was closed and \
     the transaction rolled back, with every statement sent on it since BEGIN, this one included. \
     Run transactions on a connection of the task's own: pool.get().await?.transaction()";

/// What a pool sends when a connection taken with `get()` comes back, so
/// that the next task finds a clean session: `DISCARD ALL` without
/// `DEALLOCATE ALL` (which would also drop the statement cache) and without
/// `DISCARD PLANS` (plans are not session state).
///
/// Statements are sent behind it before its answer is there, and an error
/// would undo all of it, so an error in it ends the session
/// (`exit_on_error`): the server then runs nothing that comes after it. That
/// comes first, since what stops this one setting, a few microseconds long,
/// is an error like others (see [`GUARD`]). The reset has a statement timeout
/// of its own: what the last task left behind can take longer to drop than a
/// statement of the application may run. [`RESET_ALL`] follows, in the same
/// request.
const RESET: &str = "SET exit_on_error = on; SET statement_timeout = '30s'; \
     SET SESSION AUTHORIZATION DEFAULT; CLOSE ALL; UNLISTEN *; \
     SELECT pg_catalog.pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES";

/// Goes ahead of [`RESET`], in a request of its own, when the task has changed
/// a setting: its role and its settings go back. A cancel request that comes
/// just as the server begins, or a statement timeout of a millisecond that
/// the task left, stops this one only, and the reset still runs; otherwise
/// the reset would be undone, and what is sent behind it would run with the
/// role and the settings of the task before.
///
/// It leaves nothing set: behind PgBouncer in transaction mode, the next
/// request may go to another server process, and somebody else's to this one.
const GUARD: &str = "SET exit_on_error = on; SET SESSION AUTHORIZATION DEFAULT; RESET ALL";

/// The end of the pool's reset: the settings go back to what was sent when
/// connecting (`statement_timeout`, `Config::param`), not to the server's
/// defaults. Last, because it takes back the two settings of [`RESET`] too.
const RESET_ALL: &str = "RESET ALL";

/// How long the server has to say why it takes no more, which it has mostly
/// said before.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// The prefix of the names of the statements this crate prepares, chosen to
/// stay clear of names an application would give its own.
const NAME_PREFIX: &str = "__giong_";

/// The state shared by a client and its two tasks.
struct Conn {
    weak: Weak<Conn>,
    stream: Stream,
    state: RefCell<State>,
    /// When the oldest unanswered request became the oldest; `None` with
    /// nothing in flight.
    head_since: Cell<Option<giong::time::Instant>>,
    config: Config,
    key: Option<(i32, i32)>,
    /// The capability grants it was opened under. Whoever may use the
    /// connection may cancel what it runs.
    grants: MadeUnder,
    /// Several tasks send statements on this connection at once (it is among
    /// a pool's shared connections): none of them may leave a transaction
    /// open, which would take in the statements of the others.
    shared: Cell<bool>,
    /// Woken when nothing is in flight any more, or the connection fails.
    idle_wakers: RefCell<Vec<Waker>>,
    /// Requests sent since the connection opened: a pool compares the count
    /// before and after lending it, to know whether it was used.
    requests: Cell<u64>,
    /// `requests` when the last [`roll_back`](Client::roll_back) was sent.
    rolled_back: Cell<u64>,
    /// How many `ReadyForQuery` the server has sent (for [`Gather`]).
    answered: Cell<u64>,
    /// While a pool lends the connection to one task: the flag its cancel
    /// tokens check, cleared when the connection goes back.
    lease: RefCell<Option<Arc<Lease>>>,
    /// The server refused a write because it is a standby (it was a primary
    /// once, or DNS still points at it): a pool closes the connection rather
    /// than keep sending writes there.
    retire: Cell<bool>,
    /// A statement ran SQL-level `PREPARE`, whose prepared statement outlives
    /// the task that made it.
    user_prepared: Cell<bool>,
    /// A statement changed a setting since the last reset, with `SET` or by
    /// calling `set_config`, or may have, as a `DO` or a `CALL`: the pool then
    /// takes more care that no statement of another task runs under it
    /// ([`GUARD`]).
    has_set: Cell<bool>,
    /// The requests of the open [`Transaction`] that are not sent yet, in the
    /// order they were asked for ([`Turn`]), each with the waker to call when
    /// its turn comes.
    line: RefCell<VecDeque<(u64, Option<Waker>)>>,
    /// The number of the next place in `line`.
    next_turn: Cell<u64>,
    /// The state of the [`Transaction`] open on this connection.
    tx: Cell<Tx>,
    /// How many transactions have begun: the number of the newest one.
    tx_number: Cell<u64>,
    /// Why the server ended the session, when it said so in the answer to a
    /// request (a `FATAL` error): what was sent behind that one has no other
    /// answer.
    ended: Cell<Option<Error>>,
    /// Why nothing can be written any more, until the reader is done
    /// ([`unwritable`](Self::unwritable)).
    unwritten: Cell<Option<Error>>,
    /// The notifications received, kept for a `Listener`;
    /// `None` on other connections, which throw them away.
    #[cfg(feature = "listen")]
    inbox: RefCell<Option<crate::listen::Inbox>>,
    /// A `CopyIn` waiting for the writer to take `out`, full of its data.
    #[cfg(feature = "copy")]
    copy_room: Cell<Option<Waker>>,
    /// A `CopyOut` or a `RowStream` holds as much received data as it may:
    /// the reader stops taking messages apart until its owner takes some.
    #[cfg(any(feature = "copy", feature = "stream"))]
    paused: Cell<bool>,
    /// The reader, waiting while `paused`.
    #[cfg(any(feature = "copy", feature = "stream"))]
    paused_reader: Cell<Option<Waker>>,
}

/// Where a [`Transaction`] stands, as the client sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tx {
    /// No `Transaction` is open.
    None,
    /// `BEGIN` was sent and is not answered yet ([`State::begin`]). If it
    /// fails, the server runs what comes after the next `Sync` outside the
    /// transaction, and keeps it: so only what shares the `Sync` that ends
    /// `BEGIN` is sent until the answer comes.
    Opening,
    Open,
    /// `BEGIN` failed ([`State::refused`]): no transaction is open, so
    /// nothing more is sent until this one ends.
    Refused,
    /// A statement in it was given up before its answer came (its future
    /// was dropped): it may have run, so committing would commit work the
    /// application believes undone. Nothing more is sent until it ends.
    Abandoned,
}

/// The place of a request of a [`Transaction`] among those asked for at the
/// same time (by a `join!`, say), until it is sent. One that has to be
/// prepared first would otherwise be overtaken by those behind it that are
/// prepared already, and a lock be taken after what it protects was read.
struct Turn<'a> {
    conn: &'a Conn,
    number: u64,
}

/// What [`Conn::made_ready`] returns.
type MadeReady<'a> =
    Pin<Box<dyn Future<Output = Result<(Rc<Statement>, Option<Turn<'a>>), Error>> + 'a>>;

impl Turn<'_> {
    /// Waits until every request ahead is sent or given up.
    ///
    /// One ahead may never be polled again while this one is awaited (the
    /// loser of a `select!` kept for later, say). All it can wait for is an
    /// answer of the server: once none is owed any more, and it was given
    /// the chance to run, this one goes first. That chance is each one's
    /// own: when the one ahead has left, the next is at the front and has to
    /// be given it anew.
    async fn comes(&self) {
        let mut offered = None;
        poll_fn(|cx| {
            let front = {
                let mut line = self.conn.line.borrow_mut();
                match line.iter().position(|(n, _)| *n == self.number) {
                    Some(at @ 1..) => {
                        line[at].1 = Some(giong::companion::kept_waker(cx.waker()));
                        line[0].0
                    }
                    _ => return Poll::Ready(()),
                }
            };
            if !self.conn.state.borrow().queue.is_empty() {
                offered = None;
                self.conn.wake_when_idle(cx.waker());
                return Poll::Pending;
            }
            if offered == Some(front) {
                return Poll::Ready(());
            }
            offered = Some(front);
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let next = {
            let mut line = self.conn.line.borrow_mut();
            line.retain(|(n, _)| *n != self.number);
            line.front_mut().and_then(|(_, waker)| waker.take())
        };
        if let Some(w) = next {
            crate::wake(w);
        }
    }
}

struct State {
    /// Messages waiting to be written.
    out: Vec<u8>,
    writer: Option<Waker>,
    /// One entry per `Sync` or simple query sent, answered in order.
    queue: VecDeque<Rc<Slot>>,
    /// Why the connection stopped working, once it has.
    broken: Option<Error>,
    /// The client was dropped: write what is queued, then `Terminate`.
    closing: bool,
    /// The transaction status from the last `ReadyForQuery`.
    status: u8,
    cache: HashMap<Rc<str>, Entry, SqlHash>,
    clock: u64,
    next_name: u64,
    server_params: Vec<(String, String)>,
    /// The last request in `out`, while it may still grow into a batch, or
    /// the batch it grew into.
    batch: Option<OpenBatch>,
    /// How many slots of `queue` are a batch's guard or end, or a `BEGIN`
    /// or a statement with others behind it that end with the same `Sync`:
    /// the rest are answered with a `ReadyForQuery` each.
    extra: usize,
    /// How many of those are statements with others behind them
    /// ([`Role::First`]).
    firsts: usize,
    /// The `BEGIN` of the newest [`Transaction`], until it is answered.
    begin: Option<Rc<Slot>>,
    /// Where the `Flush` after `BEGIN` starts in `out`, until it is written
    /// or taken off.
    flush_at: Option<usize>,
    /// Why the open [`Transaction`] did not begin ([`Tx::Refused`]).
    refused: Option<Error>,
    /// [`READ_ONLY`] is prepared (or its Parse is queued).
    read_only_prepared: bool,
    /// The statements of the batch being answered that have their answer:
    /// they complete with the batch's `ReadyForQuery`, once it is known
    /// whether its transaction committed.
    held: Vec<Rc<Slot>>,
    /// The batch being answered had an error: its transaction rolled back.
    batch_failed: bool,
}

/// Statements in `out` that end with one `Sync` (see [`Config::batch_reads`]).
struct OpenBatch {
    /// Where the first statement's messages start in `out`.
    start: usize,
    /// How many statements it holds.
    members: usize,
    /// It is not a batch of reads, but the statements that go out with the
    /// `BEGIN` of their transaction (see [`Conn::enqueue_beside`]).
    tx: bool,
}

/// The most statements in one batch.
const BATCH_MAX: usize = 16;
/// The length of a `Sync` message, and of a `Flush`.
const SYNC_LEN: usize = 5;
/// Makes the transaction of a batch read-only, until its `Sync`: a
/// statement that writes then fails instead of writing what the batch's
/// rollback would undo.
///
/// It also caps how long a statement of the batch waits for a lock, at 50 ms
/// (a constant: computed from the session's `lock_timeout`, the guard cost
/// the batch 10% of its speed): a batch holds the locks its statements took
/// until it ends, so a statement that waits behind another transaction while
/// earlier ones hold their locks could close a cycle that the statements one
/// by one never would (a migration that locks two tables, say), and the
/// server would roll back one side after its `deadlock_timeout`. Given up within 50 ms instead, the wait fails the
/// batch, whose statements run again on their own and wait as they would
/// without batches.
const READ_ONLY: &str =
    "SELECT set_config('transaction_read_only', 'on', true), set_config('lock_timeout', '50ms', true)";

/// The name [`READ_ONLY`] is prepared under, once per connection.
const READ_ONLY_NAME: &str = "__giong_read_only";

/// Bind and Execute of [`READ_ONLY`], after its Parse unless `prepared`.
fn read_only_guard(out: &mut Vec<u8>, prepared: bool) {
    let parsed = if prepared {
        Ok(())
    } else {
        protocol::parse(out, READ_ONLY_NAME, READ_ONLY)
    };
    let encoded = parsed
        .and_then(|()| {
            protocol::bind(
                out,
                READ_ONLY_NAME,
                0,
                |_, _| unreachable!("no parameters"),
                [].into_iter(),
            )
        })
        .and_then(|()| protocol::execute(out));
    debug_assert!(encoded.is_ok(), "a constant statement encodes");
}

impl State {
    /// Whether `BEGIN` is the last request sent: nothing shares its `Sync`
    /// yet.
    fn begin_is_last(&self) -> bool {
        self.begin.is_some()
            && matches!(self.queue.back(), Some(slot) if slot.batch.get() == Role::Begin)
    }

    /// Takes the `Flush` after `BEGIN` off the end of `out`, if it is still
    /// there: the `Sync` of what comes next does its work, and the server
    /// answers both in one packet. Returns whether it was there.
    fn take_flush(&mut self) -> bool {
        match self.flush_at.take() {
            Some(at) if at + SYNC_LEN == self.out.len() => {
                self.out.truncate(at);
                true
            }
            _ => false,
        }
    }

    /// Ends `BEGIN` with a `Flush`: the server answers it at once, and still
    /// skips what follows if it failed (a `Sync` would end that).
    fn put_flush(&mut self) {
        self.flush_at = Some(self.out.len());
        protocol::flush(&mut self.out);
    }
}

enum Entry {
    Ready { stmt: Rc<Statement>, used: u64 },
    Preparing(Rc<Slot>),
}

/// A request in flight and what has arrived for it.
struct Slot {
    kind: Kind,
    /// Sent while the connection was shared.
    shared: bool,
    purpose: Purpose,
    /// A statement of an open transaction: giving it up before its answer
    /// marks the transaction [`Tx::Abandoned`].
    in_tx: Option<InTx>,
    /// Its part in a batch, or in the start of a transaction: it ends with
    /// its own `CommandComplete` or error, or (the batch's end) with the
    /// `ReadyForQuery`.
    batch: Cell<Role>,
    inner: RefCell<SlotInner>,
}

/// What a request is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Purpose {
    /// A task's own ends.
    Task,
    /// To guard the pool's reset of a session ([`GUARD`]).
    Guard,
    /// The pool's reset of a session: if it fails, the session is in an
    /// unknown state, so the connection is closed rather than reused.
    Reset,
}

/// The transaction that a request was sent in.
struct InTx {
    conn: Weak<Conn>,
    /// Which one ([`Conn::tx_number`]): a `CopyOut` may be dropped after its
    /// transaction, when the next one is open.
    number: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// A request of its own, ended by its `ReadyForQuery`.
    Alone,
    /// One of the batch's statements.
    Member,
    /// The statement that makes the batch's transaction read-only.
    Guard,
    /// The batch's `Sync`.
    End,
    /// The `BEGIN` of a [`Transaction`]. The slot behind it always owns the
    /// `Sync` that ends both: the transaction's first statement, or a
    /// `Sync` sent on its own ([`Conn::sync_begin`]).
    Begin,
    /// A statement between a `BEGIN` and the last one that ends with the
    /// same `Sync`: it ends with its own answer.
    First,
}

enum Kind {
    Prepare {
        sql: Rc<str>,
        name: Box<str>,
        cached: bool,
    },
    Execute {
        stmt: Rc<Statement>,
    },
    Simple,
    /// A `COPY ... FROM STDIN` or `COPY ... TO STDOUT`, sent as a simple
    /// query (the `copy` feature).
    #[cfg(feature = "copy")]
    Copy(Rc<copy::CopyState>),
}

/// The tasks waiting for a request's answer: almost always one, which is
/// kept without an allocation.
#[derive(Default)]
struct Wakers {
    first: Option<Waker>,
    more: Vec<Waker>,
}

impl Wakers {
    /// Adds `waker` unless it would wake a task already here.
    fn register(&mut self, waker: &Waker) {
        match &self.first {
            None => self.first = Some(giong::companion::kept_waker(waker)),
            Some(w) if giong::companion::wakes_same(w, waker) => {}
            Some(_) => {
                if !self
                    .more
                    .iter()
                    .any(|w| giong::companion::wakes_same(w, waker))
                {
                    self.more.push(giong::companion::kept_waker(waker));
                }
            }
        }
    }

    fn wake_all(&mut self) {
        if let Some(w) = self.first.take() {
            crate::wake(w);
        }
        for w in self.more.drain(..) {
            crate::wake(w);
        }
    }
}

#[derive(Default)]
struct SlotInner {
    wakers: Wakers,
    /// Nobody is waiting for the result any more: rows are not kept.
    abandoned: bool,
    /// The outcome was handed to the caller.
    delivered: bool,
    error: Option<Error>,
    params: Option<Vec<Type>>,
    columns: Option<Vec<Column>>,
    rows: RowsBuilder,
    tag: Option<Tag>,
    /// The server confirmed the Bind: the statement started running.
    bound: bool,
    /// The transaction status in the `ReadyForQuery` that ended the request.
    status: u8,
    /// The request failed on a stale cached statement before running, outside
    /// a transaction: running it again is safe.
    retry: bool,
    /// A statement of a batch that did not run (the server skipped it after
    /// another failed), or that failed because it writes: it is sent again on
    /// its own.
    alone: bool,
    /// Its rows go to a `RowStream` as they arrive, a bounded number at a
    /// time, rather than all at once with its outcome.
    #[cfg(feature = "stream")]
    streaming: bool,
    outcome: Option<Result<Response, Error>>,
}

enum Response {
    Statement(Rc<Statement>),
    Rows(ResultSet, Option<Tag>),
    Done(Option<Tag>),
}

impl Slot {
    fn new(kind: Kind, shared: bool, purpose: Purpose, in_tx: Option<InTx>) -> Rc<Self> {
        Rc::new(Slot {
            kind,
            shared,
            purpose,
            in_tx,
            batch: Cell::new(Role::Alone),
            inner: RefCell::default(),
        })
    }
}

/// Waits for a slot's outcome. Dropping it lets the reader throw the rows
/// away; the statement still runs.
struct Wait {
    slot: Rc<Slot>,
}

impl Future for Wait {
    type Output = Result<Response, Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.slot.inner.borrow_mut();
        let shared = matches!(self.slot.kind, Kind::Prepare { .. });
        match &inner.outcome {
            Some(Ok(Response::Statement(stmt))) if shared => {
                return Poll::Ready(Ok(Response::Statement(stmt.clone())))
            }
            Some(Err(e)) if shared => return Poll::Ready(Err(e.clone())),
            Some(_) => {
                inner.delivered = true;
                return Poll::Ready(inner.outcome.take().expect("checked"));
            }
            None => {}
        }
        inner.wakers.register(cx.waker());
        Poll::Pending
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if matches!(self.slot.kind, Kind::Prepare { .. }) {
            return;
        }
        // Its answer arrived (handed over or not): its outcome is known.
        let known = {
            let mut inner = self.slot.inner.borrow_mut();
            inner.abandoned = true;
            inner.rows = RowsBuilder::default();
            inner.delivered || inner.outcome.is_some()
        };
        // The application gave up on a statement of its transaction, which
        // may run all the same: the transaction must not commit it unseen.
        if !known && self.slot.in_tx.is_some() {
            abandon_tx(&self.slot);
        }
    }
}

/// Marks the transaction `slot` was sent in as abandoned (see [`Tx::Abandoned`]).
#[cold]
#[inline(never)]
fn abandon_tx(slot: &Slot) {
    let Some(tx) = &slot.in_tx else { return };
    if let Some(conn) = tx.conn.upgrade().filter(|c| c.tx_number.get() == tx.number) {
        conn.abandon_tx();
    }
}

/// A statement on its way to be sent, which may wait for the answer to
/// `BEGIN` or for its own prepare first. Dropped there, it is given up, and
/// counts in a transaction as one that was sent does: the application cannot
/// tell the two apart, since it depends on what the connection has prepared
/// and on how soon `BEGIN` was answered.
struct Unsent<'a>(&'a Conn);

impl Unsent<'_> {
    /// It is sent now, or failed.
    fn over(self) {
        std::mem::forget(self);
    }
}

impl Drop for Unsent<'_> {
    fn drop(&mut self) {
        self.0.abandon_tx();
    }
}

/// Whether the server's error says a prepared statement no longer fits: the
/// schema changed under its cached plan (`0A000` from
/// `RevalidateCachedQuery`; the message is matched too, for servers that send
/// no routine, but it is translated when `lc_messages` is not English), or it
/// does not exist any more (`26000`, after `DEALLOCATE` or `DISCARD ALL`).
fn is_stale(db: &DbError) -> bool {
    match db.code() {
        "26000" => true,
        "0A000" => {
            db.routine() == Some("RevalidateCachedQuery")
                || db.message().contains("cached plan must not change")
        }
        _ => false,
    }
}

/// What this crate uses of a command tag (`INSERT 0 5`, `ROLLBACK`), read
/// as it arrives so that the tag itself need not be kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tag {
    /// The rows it reports: `INSERT 0 5`, `UPDATE 3`, `SELECT 7`; 0 for a
    /// tag without a count.
    rows: u64,
    /// `COMMIT` ended a failed transaction with a rollback.
    rollback: bool,
}

impl Tag {
    fn of(tag: &str) -> Self {
        Self {
            rows: tag
                .rsplit(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0),
            rollback: tag == "ROLLBACK",
        }
    }
}

impl Client {
    /// Opens a connection and logs in.
    ///
    /// Fails with [`ErrorKind::Connect`] when the server cannot be reached
    /// within [`Config::connect_timeout`](crate::Config::connect_timeout),
    /// [`ErrorKind::Auth`] when it refuses the credentials, and
    /// [`ErrorKind::Config`] when the configuration is incomplete.
    ///
    /// # Panics
    ///
    /// Panics when called outside of a giong runtime.
    ///
    /// Cancel safe: if the future is dropped, the connection being opened is
    /// closed.
    pub async fn connect(config: &Config) -> Result<Client, Error> {
        let (startup, reached) = connect::connect(config).await?;
        Ok(Self::start(startup, reached))
    }

    pub(crate) fn start(startup: Startup, config: Config) -> Client {
        let Startup {
            stream,
            buf,
            params,
            key,
            status,
        } = startup;
        let conn = Rc::new_cyclic(|weak| Conn {
            weak: weak.clone(),
            head_since: Cell::new(None),
            stream,
            config,
            key,
            grants: MadeUnder::new(),
            shared: Cell::new(false),
            idle_wakers: RefCell::new(Vec::new()),
            requests: Cell::new(0),
            rolled_back: Cell::new(0),
            answered: Cell::new(0),
            lease: RefCell::new(None),
            retire: Cell::new(false),
            user_prepared: Cell::new(false),
            has_set: Cell::new(false),
            line: RefCell::default(),
            next_turn: Cell::new(0),
            tx: Cell::new(Tx::None),
            tx_number: Cell::new(0),
            ended: Cell::new(None),
            unwritten: Cell::new(None),
            #[cfg(feature = "listen")]
            inbox: RefCell::new(None),
            #[cfg(feature = "copy")]
            copy_room: Cell::new(None),
            #[cfg(any(feature = "copy", feature = "stream"))]
            paused: Cell::new(false),
            #[cfg(any(feature = "copy", feature = "stream"))]
            paused_reader: Cell::new(None),
            state: RefCell::new(State {
                out: Vec::new(),
                writer: None,
                queue: VecDeque::new(),
                extra: 0,
                firsts: 0,
                begin: None,
                flush_at: None,
                refused: None,
                read_only_prepared: false,
                held: Vec::new(),
                batch_failed: false,
                broken: None,
                closing: false,
                status,
                cache: HashMap::default(),
                clock: 0,
                next_name: 0,
                server_params: params,
                batch: None,
            }),
        });
        giong::spawn(read_loop(conn.clone(), buf));
        giong::spawn(write_loop(conn.clone()));
        Client { conn }
    }

    /// Runs a statement and returns its rows.
    ///
    /// Parameters are written `$1`, `$2`... in the SQL and passed in order:
    ///
    /// ```no_run
    /// # async fn f(client: &giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// let rows = client
    ///     .query("SELECT id, email FROM users WHERE created_at > now() - $1::interval", &[&"7 days"])
    ///     .await?;
    /// for row in &rows {
    ///     let id: i64 = row.get("id")?;
    ///     let email: &str = row.get("email")?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// The server decides each parameter's type from the SQL; see the
    /// [`types`](crate::types) module for which Rust types fit which.
    ///
    /// Not cancel safe: if the future is dropped, the statement may still run
    /// on the server, and what it changes stays; the connection stays usable.
    /// A [`Transaction`] can then no longer be committed (see there).
    pub async fn query(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Vec<Row>, Error> {
        let (set, _) = self.run(sql, params, false, Store::global()).await?;
        Ok(set.into_rows())
    }

    /// [`query`](Self::query) for the pool's shared connections: `batch`
    /// lets the statement join a batch ([`Config::batch_reads`]).
    pub(crate) async fn query_shared(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
        batch: bool,
    ) -> Result<Vec<Row>, Error> {
        let (set, _) = self.run(sql, params, batch, Store::global()).await?;
        Ok(set.into_rows())
    }

    /// [`query`](Self::query), with the result in `arena`: the rows' values
    /// and the list of rows are allocated there instead of by the global
    /// allocator, three allocations fewer per statement (see
    /// [`giong::arena`]). Built with the `allocator-api` feature (Rust
    /// 1.100).
    ///
    /// ```no_run
    /// # async fn f(client: &giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// let arena = giong::arena::Arena::new();
    /// let rows = client
    ///     .query_in("SELECT id, email FROM users WHERE team = $1", &[&7i64], &arena)
    ///     .await?;
    /// for row in &rows {
    ///     let email: &str = row.get("email")?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// The rows keep the arena's memory alive however long they are kept;
    /// it goes back when the arena and every row list in it are dropped.
    ///
    /// Not cancel safe, like [`query`](Self::query).
    #[cfg(feature = "allocator-api")]
    pub async fn query_in(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
        arena: &giong::arena::Arena,
    ) -> Result<Vec<Row, giong::arena::Arena>, Error> {
        let (set, _) = self.run(sql, params, false, Store::arena(arena)).await?;
        Ok(set.into_rows_in(arena))
    }

    /// [`query_in`](Self::query_in) for the pool's shared connections.
    #[cfg(feature = "allocator-api")]
    pub(crate) async fn query_shared_in(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
        batch: bool,
        arena: &giong::arena::Arena,
    ) -> Result<Vec<Row, giong::arena::Arena>, Error> {
        let (set, _) = self.run(sql, params, batch, Store::arena(arena)).await?;
        Ok(set.into_rows_in(arena))
    }

    /// Runs a statement that must return exactly one row, and returns it.
    ///
    /// No row or several rows fail with [`ErrorKind::RowCount`].
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn query_one(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Row, Error> {
        one_row(self.query(sql, params).await?)
    }

    /// Runs a statement that returns at most one row.
    ///
    /// Several rows fail with [`ErrorKind::RowCount`].
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn query_opt(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Option<Row>, Error> {
        at_most_one_row(self.query(sql, params).await?)
    }
}

/// The one row of a result, or [`ErrorKind::RowCount`].
pub(crate) fn one_row(mut rows: Vec<Row>) -> Result<Row, Error> {
    match rows.len() {
        1 => Ok(rows.pop().expect("one row")),
        n => Err(Error::new(
            ErrorKind::RowCount,
            format!(
                "the statement returned {n} rows where exactly one was expected; use \
                     query_opt for zero or one, or query for any number"
            ),
        )),
    }
}

/// The row of a result of at most one, or [`ErrorKind::RowCount`].
pub(crate) fn at_most_one_row(mut rows: Vec<Row>) -> Result<Option<Row>, Error> {
    match rows.len() {
        0 | 1 => Ok(rows.pop()),
        n => Err(Error::new(
            ErrorKind::RowCount,
            format!(
                "the statement returned {n} rows where at most one was expected; add a \
                     LIMIT, or use query"
            ),
        )),
    }
}

impl Client {
    /// Runs a statement and returns the number of rows it inserted, updated
    /// or deleted (or returned, for a `SELECT`).
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn execute(&self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, Error> {
        let (_, tag) = self.run(sql, params, false, Store::global()).await?;
        Ok(tag.map_or(0, |t| t.rows))
    }

    /// Runs SQL that may hold several statements separated by `;`, with no
    /// parameters, such as a schema migration. Rows they return are thrown
    /// away.
    ///
    /// The statements run in one implicit transaction unless the SQL has its
    /// own `BEGIN` and `COMMIT`: if one fails, the earlier ones are rolled
    /// back.
    ///
    /// Not cancel safe: if the future is dropped, the statements may still run
    /// on the server, and what they change stays.
    pub async fn batch_execute(&self, sql: &str) -> Result<(), Error> {
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        self.conn.look_for_set_config(sql);
        let unsent = Unsent(&self.conn);
        let turn = self.conn.turn(None).await;
        self.conn.begun().await;
        unsent.over();
        let slot = self
            .conn
            .enqueue(Kind::Simple, |out| protocol::query(out, sql))?;
        drop(turn);
        Wait { slot }.await.map(|_| ())
    }

    /// Starts a transaction.
    ///
    /// It is committed by [`Transaction::commit`]; dropping it without a
    /// commit rolls it back. While it is open, it holds the client mutably,
    /// so no other statement can run on the connection outside it.
    ///
    /// `BEGIN` is sent at once, so `now()` in the transaction is the time of
    /// this call, but its answer is not waited for: the first statement
    /// travels right behind it, which saves a round trip. Statements sent at
    /// the same moment as the first one go with it, if they were prepared
    /// before. If `BEGIN` fails (the connection was lost, or a cancel request
    /// stopped it), the first statement does not run and fails with that
    /// error, as do every later one and [`commit`](Transaction::commit). This
    /// call itself fails only when the connection is already known to be
    /// closed.
    ///
    /// ```no_run
    /// # async fn f(client: &mut giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// let tx = client.transaction().await?;
    /// tx.execute("UPDATE accounts SET balance = balance - $1 WHERE id = $2", &[&100i64, &1i64]).await?;
    /// tx.execute("UPDATE accounts SET balance = balance + $1 WHERE id = $2", &[&100i64, &2i64]).await?;
    /// tx.commit().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Cancel safe: it waits for nothing, and dropping the transaction rolls
    /// it back.
    pub async fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        self.conn.begin()?;
        Ok(Transaction {
            client: self,
            done: false,
        })
    }

    /// A handle that asks the server to cancel whatever this connection is
    /// running, from any thread.
    ///
    /// A token taken from a [`PooledClient`](crate::PooledClient) stops
    /// working when the connection goes back to the pool, so that it cannot
    /// cancel the statements of the tasks that use the connection next; and
    /// a connection that goes back while a request from such a token is on
    /// its way is closed rather than lent to another task.
    pub fn cancel_token(&self) -> CancelToken {
        CancelToken {
            config: self.conn.config.without_password(),
            key: self.conn.key,
            grants: self.conn.grants.clone(),
            lease: self.conn.lease.borrow().clone(),
        }
    }

    /// A setting the server reported, such as `server_version`, `TimeZone`
    /// or `integer_datetimes`.
    pub fn parameter(&self, name: &str) -> Option<String> {
        let st = self.conn.state.borrow();
        st.server_params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    /// Whether the connection has stopped working. A closed client fails
    /// every statement with [`ErrorKind::Closed`].
    pub fn is_closed(&self) -> bool {
        self.conn.state.borrow().broken.is_some()
    }

    /// The connection has been idle in a pool for a while: a TLS one gives
    /// back its record keys, built again on its next statement.
    pub(crate) fn rest(&self) {
        self.conn.stream.idle();
    }

    /// How many requests have been sent and not answered yet: statements,
    /// for the most part. Those that go out together count one by one; the
    /// `BEGIN` of a [`Transaction`] counts until its first statement is sent.
    pub fn in_flight(&self) -> usize {
        let st = self.conn.state.borrow();
        st.queue.len() - st.extra + st.firsts + st.held.len()
    }

    /// How long the oldest unanswered request has been waiting for its
    /// answer; zero with nothing in flight.
    pub(crate) fn waiting_for(&self, now: giong::time::Instant) -> std::time::Duration {
        self.conn
            .head_since
            .get()
            .map_or(std::time::Duration::ZERO, |t| {
                now.saturating_duration_since(t)
            })
    }

    /// Whether the last answer from the server said a transaction was open.
    pub(crate) fn in_transaction(&self) -> bool {
        self.conn.state.borrow().status != b'I'
    }

    /// Marks the connection as shared between tasks, or as one task's own.
    /// Statements sent while it is shared must not leave a transaction open:
    /// if one does, the connection is closed, which rolls the transaction
    /// back, rather than let the statements of other tasks run inside it.
    pub(crate) fn set_shared(&self, shared: bool) {
        self.conn.shared.set(shared);
    }

    /// Wakes `waker` once nothing is in flight, or the connection fails.
    pub(crate) fn wake_when_idle(&self, waker: &Waker) {
        self.conn.wake_when_idle(waker);
    }

    /// How many requests have been sent on the connection since it opened.
    pub(crate) fn requests(&self) -> u64 {
        self.conn.requests.get()
    }

    /// Starts lending the connection to one task: cancel tokens taken from
    /// now on work until [`end_lease`](Self::end_lease).
    pub(crate) fn begin_lease(&self) {
        *self.conn.lease.borrow_mut() = Some(Arc::new(Lease::default()));
    }

    /// Ends the lease: the cancel tokens taken during it stop working.
    /// Returns whether a cancel request taken during it may still be on its
    /// way to the server, in which case the connection must not be lent to
    /// another task: the request would stop that task's statement.
    pub(crate) fn end_lease(&self) -> bool {
        self.conn
            .lease
            .borrow_mut()
            .take()
            .is_some_and(|lease| lease.end())
    }

    /// Whether the connection should not be used any more although it works:
    /// the server refused a write because it is a standby.
    pub(crate) fn should_retire(&self) -> bool {
        self.conn.retire.get()
    }

    /// Queues the pool's session reset ([`RESET`]), behind [`GUARD`] if a
    /// setting was changed, and with `DEALLOCATE ALL` if a statement ran
    /// SQL-level `PREPARE` (the statement cache is emptied with it). Nobody
    /// waits for the result; if it fails, the connection is closed, and what
    /// was sent behind it does not run, but for an error in the first
    /// microseconds.
    ///
    /// `given_up`: a statement of the task's is not answered yet, and has not
    /// said what it was.
    pub(crate) fn reset_session(&self, given_up: bool) {
        // The pool rolled back what was open: a `Transaction` that was
        // leaked instead of dropped ends here.
        self.conn.tx.set(Tx::None);
        if self.conn.has_set.replace(false) || given_up {
            if let Ok(slot) = self.conn.enqueue_with(Kind::Simple, Purpose::Guard, |out| {
                protocol::query(out, GUARD)
            }) {
                slot.inner.borrow_mut().abandoned = true;
            }
        }
        let deallocate = if self.conn.user_prepared.replace(false) {
            let mut st = self.conn.state.borrow_mut();
            st.cache.clear();
            st.read_only_prepared = false;
            "; DEALLOCATE ALL"
        } else {
            ""
        };
        let sql = format!("{RESET}{deallocate}; {RESET_ALL}");
        if let Ok(slot) = self.conn.enqueue_with(Kind::Simple, Purpose::Reset, |out| {
            protocol::query(out, &sql)
        }) {
            slot.inner.borrow_mut().abandoned = true;
        }
    }

    /// Queues a `ROLLBACK` whose result nobody waits for, and ends the
    /// [`Transaction`]: what is sent next is outside it.
    pub(crate) fn roll_back(&self) {
        self.conn.tx.set(Tx::None);
        if let Ok(slot) = self
            .conn
            .enqueue(Kind::Simple, |out| protocol::query(out, "ROLLBACK"))
        {
            slot.inner.borrow_mut().abandoned = true;
            self.conn.rolled_back.set(self.conn.requests.get());
        }
    }

    /// Whether a [`roll_back`](Self::roll_back) is the last request sent.
    pub(crate) fn is_rolled_back(&self) -> bool {
        let at = self.conn.rolled_back.get();
        at > 0 && at == self.conn.requests.get()
    }

    #[cfg_attr(not(feature = "allocator-api"), allow(unused_variables))]
    async fn run(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
        batch: bool,
        store: Store,
    ) -> Result<(ResultSet, Option<Tag>), Error> {
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        if params.len() > MAX_PARAMS {
            return Err(Error::conversion(format!(
                "{} parameters were given; a statement can have at most {MAX_PARAMS}",
                params.len()
            )));
        }
        // A cached statement the schema changed under fails before running
        // and is dropped from the cache: it is prepared again and run once
        // more, unless that happened inside a transaction, which the error
        // aborted.
        let mut retried = false;
        // A statement a batch skipped, or that writes, is sent again alone.
        let mut alone = !batch;
        loop {
            let unsent = Unsent(&self.conn);
            let slot = self.send(sql, params, !alone).await;
            unsent.over();
            let slot = slot?;
            #[cfg(feature = "allocator-api")]
            if store.is_arena() {
                // Before the reader can see it: it runs only once this task
                // waits.
                slot.inner.borrow_mut().rows = RowsBuilder::new_in(store.clone());
            }
            let result = Wait { slot: slot.clone() }.await;
            if result.is_err() {
                let (skipped, stale) = {
                    let inner = slot.inner.borrow();
                    (inner.alone, inner.retry)
                };
                if skipped && !alone {
                    alone = true;
                    continue;
                }
                if stale && !retried {
                    retried = true;
                    continue;
                }
            }
            return match result? {
                Response::Rows(set, tag) => Ok((set, tag)),
                _ => unreachable!("an execute slot ends with rows"),
            };
        }
    }

    /// Prepares the statement if needed and sends a Bind and Execute for it.
    /// Until it is done the statement is [`Unsent`].
    async fn send(&self, sql: &str, params: &[&dyn ToSql], batch: bool) -> Result<Rc<Slot>, Error> {
        let (stmt, _turn) = match self.conn.ready(sql) {
            Some(stmt) => (stmt, None),
            None => self.conn.made_ready(sql).await?,
        };
        if stmt.params.len() != params.len() {
            return Err(Error::conversion(format!(
                "the statement has {} parameters but {} values were given",
                stmt.params.len(),
                params.len()
            )));
        }
        let cached = stmt.conn.is_none();
        let encode = |out: &mut Vec<u8>| {
            protocol::bind(
                out,
                &stmt.name,
                params.len(),
                |i, out| {
                    params[i].to_sql(stmt.params[i], out).map_err(|e| {
                        e.context(&format!("parameter ${} ({})", i + 1, stmt.params[i]))
                    })
                },
                stmt.columns.iter().map(|c| c.ty().binary_result()),
            )?;
            protocol::execute(out)
        };
        let kind = Kind::Execute { stmt: stmt.clone() };
        if self.conn.waits_for_begin() {
            return self.conn.enqueue_beside(kind, encode);
        }
        let slot = if batch
            && cached
            && !stmt.writes.get()
            && self.conn.shared.get()
            && self.conn.tx.get() == Tx::None
        {
            self.conn.enqueue_batched(kind, encode)?
        } else {
            self.conn.enqueue(kind, |out| {
                encode(out)?;
                protocol::sync(out);
                Ok(())
            })?
        };
        if !cached {
            // In a request of its own: after an error the server skips the
            // rest of a request, and the statement must go either way.
            let close = self.conn.enqueue(Kind::Simple, |out| {
                protocol::close_statement(out, &stmt.name)?;
                protocol::sync(out);
                Ok(())
            });
            if let Ok(close) = close {
                close.inner.borrow_mut().abandoned = true;
                stmt.closed.set(true);
            }
        }
        Ok(slot)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut st = self.conn.state.borrow_mut();
        st.closing = true;
        if st.broken.is_none() {
            protocol::terminate(&mut st.out);
            st.batch = None;
        }
        if let Some(w) = st.writer.take() {
            crate::wake(w);
        }
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("server", &self.conn.config.target())
            .field("in_flight", &self.in_flight())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Conn {
    /// The prepared statement for `sql`, if it can be sent right now.
    #[inline]
    fn ready(&self, sql: &str) -> Option<Rc<Statement>> {
        if self.tx.get() != Tx::None && self.holds_back(sql) {
            return None;
        }
        let mut st = self.state.borrow_mut();
        st.clock += 1;
        let now = st.clock;
        match st.cache.get_mut(sql) {
            Some(Entry::Ready { stmt, used }) => {
                *used = now;
                Some(stmt.clone())
            }
            _ => None,
        }
    }

    /// Whether a prepared statement of the open transaction has to wait:
    /// for those asked for before it, or for the answer to `BEGIN`.
    #[cold]
    #[inline(never)]
    fn holds_back(&self, sql: &str) -> bool {
        !self.line.borrow().is_empty() || (self.waits_for_begin() && !self.goes_beside(sql))
    }

    /// Waits until the statement for `sql` can be sent ([`ready`](Self::ready)
    /// says it cannot yet), and prepares it if needed. In a transaction its
    /// place in the line comes with it, to keep until it is sent.
    ///
    /// In an allocation of its own, so that the future of a statement that
    /// has nothing to wait for stays small.
    #[cold]
    #[inline(never)]
    fn made_ready<'a>(&'a self, sql: &'a str) -> MadeReady<'a> {
        Box::pin(async move {
            let turn = self.turn(Some(sql)).await?;
            let stmt = self.statement(sql).await?;
            let beside = stmt.conn.is_none() && self.waits_for_begin() && self.goes_beside(sql);
            if self.waits_for_begin() && !beside {
                self.begin_answered().await;
            }
            Ok((stmt, turn))
        })
    }

    /// Waits for the turn of a request of the open transaction: it is kept
    /// until the value is dropped. `None` outside one, where requests have no
    /// order to keep. `sql` is the statement to prepare, if it is one.
    #[inline]
    async fn turn(&self, sql: Option<&str>) -> Result<Option<Turn<'_>>, Error> {
        if self.tx.get() == Tx::None {
            return Ok(None);
        }
        let (turn, first) = self.take_place();
        if !first {
            // Rare, and kept out of the future of every statement.
            Box::pin(self.turn_comes(&turn, sql)).await?;
        }
        Ok(Some(turn))
    }

    /// The last place in the line, and whether it is the first too.
    #[cold]
    #[inline(never)]
    fn take_place(&self) -> (Turn<'_>, bool) {
        let number = self.next_turn.get();
        self.next_turn.set(number + 1);
        let mut line = self.line.borrow_mut();
        line.push_back((number, None));
        (Turn { conn: self, number }, line.len() == 1)
    }

    async fn turn_comes(&self, turn: &Turn<'_>, sql: Option<&str>) -> Result<(), Error> {
        // The same statement ahead, being prepared: if that fails, its error
        // says more than that the transaction is aborted.
        let same = sql.and_then(|sql| match self.state.borrow().cache.get(sql) {
            Some(Entry::Preparing(slot)) if self.is_in_tx(slot) => Some(slot.clone()),
            _ => None,
        });
        if let Some(slot) = same {
            Wait { slot }.await?;
        }
        turn.comes().await;
        Ok(())
    }

    /// Whether `slot` was sent in the transaction that is open now.
    fn is_in_tx(&self, slot: &Slot) -> bool {
        self.tx.get() != Tx::None
            && matches!(&slot.in_tx, Some(tx) if tx.number == self.tx_number.get())
    }

    /// Wakes `waker` once nothing is in flight, or the connection fails.
    fn wake_when_idle(&self, waker: &Waker) {
        let mut wakers = self.idle_wakers.borrow_mut();
        if !wakers
            .iter()
            .any(|w| giong::companion::wakes_same(w, waker))
        {
            wakers.push(giong::companion::kept_waker(waker));
        }
    }

    /// Marks the open transaction, if there is one, as abandoned.
    #[cold]
    #[inline(never)]
    fn abandon_tx(&self) {
        if matches!(self.tx.get(), Tx::Open | Tx::Opening) {
            self.tx.set(Tx::Abandoned);
        }
    }

    /// Appends a request's messages and queues its slot, or fails without
    /// sending anything.
    fn enqueue(
        &self,
        kind: Kind,
        encode: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Rc<Slot>, Error> {
        self.enqueue_with(kind, Purpose::Task, encode)
    }

    /// The link a request sent in the open transaction keeps, or the error
    /// if the transaction can no longer be committed, or never began.
    #[cold]
    #[inline(never)]
    fn in_tx(&self, st: &State) -> Result<InTx, Error> {
        match (self.tx.get(), &st.refused) {
            (Tx::Abandoned, _) => Err(abandoned()),
            (Tx::Refused, Some(e)) => Err(e.clone()),
            _ => Ok(InTx {
                conn: self.weak.clone(),
                number: self.tx_number.get(),
            }),
        }
    }

    /// Queues the `BEGIN` of a [`Transaction`], in the extended protocol and
    /// with a `Flush` instead of a `Sync` (see [`Tx::Opening`]).
    fn begin(&self) -> Result<(), Error> {
        // One still set belongs to a `Transaction` that was leaked, and so
        // does a place in the line.
        self.tx.set(Tx::None);
        self.line.borrow_mut().clear();
        let slot = self.enqueue(Kind::Simple, |out| {
            protocol::parse(out, "", "BEGIN")?;
            protocol::bind(
                out,
                "",
                0,
                |_, _| unreachable!("no parameters"),
                [].into_iter(),
            )?;
            protocol::execute(out)
        })?;
        slot.batch.set(Role::Begin);
        let mut st = self.state.borrow_mut();
        st.put_flush();
        st.begin = Some(slot);
        st.refused = None;
        self.tx.set(Tx::Opening);
        self.tx_number.set(self.tx_number.get() + 1);
        Ok(())
    }

    /// Ends `BEGIN` with a `Sync` of its own, if nothing was sent behind it.
    fn sync_begin(&self, st: &mut State) {
        if !st.begin_is_last() {
            return;
        }
        st.take_flush();
        protocol::sync(&mut st.out);
        st.extra += 1; // The BEGIN: the slot queued here has the answer.
        let sync = Slot::new(Kind::Simple, false, Purpose::Task, None);
        sync.inner.borrow_mut().abandoned = true;
        st.queue.push_back(sync);
        if let Some(w) = st.writer.take() {
            crate::wake(w);
        }
    }

    /// Whether a prepare, or a statement, has to wait for the answer to
    /// `BEGIN`: another request already shares its `Sync`.
    #[inline]
    fn waits_for_begin(&self) -> bool {
        self.tx.get() == Tx::Opening && {
            let st = self.state.borrow();
            st.begin.is_some() && !st.begin_is_last()
        }
    }

    /// Waits until the server has answered `BEGIN`, before any request that
    /// cannot share its `Sync`: a simple query (after an error in `BEGIN`,
    /// the server throws it away up to the `Sync`, and runs it outside the
    /// transaction after it), and `COMMIT`. What is sent next fails if
    /// `BEGIN` did.
    async fn begun(&self) {
        if self.tx.get() == Tx::Opening {
            self.sync_begin(&mut self.state.borrow_mut());
            self.begin_answered().await;
        }
    }

    /// Waits for the answer to `BEGIN`, or for the connection to fail.
    async fn begin_answered(&self) {
        poll_fn(|cx| match &self.state.borrow().begin {
            Some(slot) => {
                slot.inner.borrow_mut().wakers.register(cx.waker());
                Poll::Pending
            }
            None => Poll::Ready(()),
        })
        .await;
    }

    fn enqueue_with(
        &self,
        kind: Kind,
        purpose: Purpose,
        encode: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Rc<Slot>, Error> {
        let mut st = self.state.borrow_mut();
        if let Some(e) = &st.broken {
            return Err(e.clone());
        }
        let in_tx = if self.tx.get() == Tx::None {
            None
        } else {
            Some(self.in_tx(&st)?)
        };
        // Anything else written after a batch ends it.
        st.batch = None;
        // Only a request in the extended protocol, which the server skips
        // when BEGIN fails, may end with the same Sync.
        let joins_begin = st.begin_is_last()
            && if matches!(kind, Kind::Prepare { .. } | Kind::Execute { .. }) {
                true
            } else {
                self.sync_begin(&mut st);
                false
            };
        debug_assert!(
            joins_begin || self.tx.get() != Tx::Opening,
            "sent before BEGIN was answered"
        );
        let unflushed = joins_begin && st.take_flush();
        let start = st.out.len();
        if let Err(e) = encode(&mut st.out) {
            st.out.truncate(start);
            if unflushed {
                st.put_flush();
            }
            return Err(e);
        }
        if joins_begin {
            st.extra += 1; // The BEGIN: this request has the answer of both.
            if matches!(kind, Kind::Execute { .. }) {
                st.batch = Some(OpenBatch {
                    start,
                    members: 1,
                    tx: true,
                });
            }
        }
        let slot = Slot::new(kind, self.shared.get(), purpose, in_tx);
        self.requests.set(self.requests.get() + 1);
        if st.queue.is_empty() {
            self.head_since.set(Some(giong::time::Instant::now()));
        }
        st.queue.push_back(slot.clone());
        if let Some(w) = st.writer.take() {
            crate::wake(w);
        }
        Ok(slot)
    }

    /// Appends a statement's Bind and Execute (`encode`) and a `Sync`, and
    /// queues its slot: the statement joins the batch that ends `out` when
    /// there is one with room, or may start one; its `Sync` is then taken
    /// off and the statement's messages go before it (see
    /// [`Config::batch_reads`]). On a shared connection outside a
    /// transaction only.
    #[inline(never)]
    fn enqueue_batched(
        &self,
        kind: Kind,
        encode: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Rc<Slot>, Error> {
        let mut st = self.state.borrow_mut();
        if let Some(e) = &st.broken {
            return Err(e.clone());
        }
        let joins = |b: &OpenBatch| !b.tx && b.members < BATCH_MAX;
        let joins = st.batch.as_ref().is_some_and(joins);
        if !joins {
            let start = st.out.len();
            if let Err(e) = encode(&mut st.out) {
                st.out.truncate(start);
                return Err(e);
            }
            protocol::sync(&mut st.out);
            st.batch = Some(OpenBatch {
                start,
                members: 1,
                tx: false,
            });
            return Ok(self.queue_slot(&mut st, Slot::new(kind, true, Purpose::Task, None)));
        }
        // Encoded apart first: a value that cannot be encoded leaves the
        // batch as it was.
        let mut messages = Vec::new();
        encode(&mut messages)?;
        let sync_at = st.out.len() - SYNC_LEN;
        st.out.truncate(sync_at);
        let b = st.batch.as_mut().expect("joins");
        if b.members == 1 {
            // The request alone so far becomes the batch's first statement,
            // behind the one that makes the transaction read-only.
            let start = b.start;
            let mut guard = Vec::new();
            read_only_guard(&mut guard, st.read_only_prepared);
            st.read_only_prepared = true;
            st.out.splice(start..start, guard);
            let first = st.queue.pop_back().expect("the batch's first statement");
            first.batch.set(Role::Member);
            let guard = Slot::new(Kind::Simple, true, Purpose::Task, None);
            guard.batch.set(Role::Guard);
            st.extra += 2; // The guard, and the end queued below.
            guard.inner.borrow_mut().abandoned = true;
            st.queue.push_back(guard);
            st.queue.push_back(first);
        } else {
            let end = st.queue.pop_back().expect("the batch's end");
            debug_assert_eq!(end.batch.get(), Role::End);
        }
        st.batch.as_mut().expect("joins").members += 1;
        st.out.extend_from_slice(&messages);
        protocol::sync(&mut st.out);
        let slot = Slot::new(kind, true, Purpose::Task, None);
        slot.batch.set(Role::Member);
        st.queue.push_back(slot.clone());
        let end = Slot::new(Kind::Simple, true, Purpose::Task, None);
        end.batch.set(Role::End);
        end.inner.borrow_mut().abandoned = true;
        self.queue_slot(&mut st, end);
        Ok(slot)
    }

    /// Whether a statement of a transaction may go in the request that
    /// carries its `BEGIN` and first statement, instead of waiting for the
    /// answer: that request is not written yet, and nothing is overtaken
    /// that waits.
    ///
    /// If a statement before it in the request fails, the server skips it.
    /// In a request of its own it would be refused then, unless it takes the
    /// transaction back to a savepoint: those go in requests of their own.
    /// And after a first statement that ended the transaction by hand, the
    /// request would be one transaction up to its `Sync`: a later failure
    /// would undo what had its answer already.
    #[cold]
    #[inline(never)]
    fn goes_beside(&self, sql: &str) -> bool {
        let st = self.state.borrow();
        let room = |b: &OpenBatch| b.tx && b.members < BATCH_MAX;
        let nobody_waits = |b: &Rc<Slot>| b.inner.borrow().wakers.first.is_none();
        // What joined is no such statement: only the first can be.
        let ended = |s: &Rc<Slot>| match &s.kind {
            Kind::Execute { stmt } => crate::pool::ends_transaction(&stmt.sql),
            _ => false,
        };
        st.batch.as_ref().is_some_and(room)
            && st.begin.as_ref().is_some_and(nobody_waits)
            && !crate::pool::controls_transaction(sql)
            && !st.queue.back().is_some_and(ended)
    }

    /// Adds a statement to the request that carries its transaction's
    /// `BEGIN` ([`goes_beside`](Self::goes_beside)): if `BEGIN` fails, the
    /// server skips it too.
    #[cold]
    #[inline(never)]
    fn enqueue_beside(
        &self,
        kind: Kind,
        encode: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Rc<Slot>, Error> {
        let mut st = self.state.borrow_mut();
        let in_tx = self.in_tx(&st)?;
        let mut messages = Vec::new();
        encode(&mut messages)?;
        let sync_at = st.out.len() - SYNC_LEN;
        st.out.truncate(sync_at);
        // The answers so far are not held back until this one is there.
        protocol::flush(&mut st.out);
        st.out.extend_from_slice(&messages);
        protocol::sync(&mut st.out);
        st.batch.as_mut().expect("it has room").members += 1;
        let before = st.queue.back().expect("the statement before it");
        before.batch.set(Role::First);
        st.extra += 1;
        st.firsts += 1;
        let slot = Slot::new(kind, self.shared.get(), Purpose::Task, Some(in_tx));
        Ok(self.queue_slot(&mut st, slot))
    }

    /// Queues `slot` behind the requests in flight and wakes the writer.
    fn queue_slot(&self, st: &mut State, slot: Rc<Slot>) -> Rc<Slot> {
        self.requests.set(self.requests.get() + 1);
        if st.queue.is_empty() {
            self.head_since.set(Some(giong::time::Instant::now()));
        }
        st.queue.push_back(slot.clone());
        if let Some(w) = st.writer.take() {
            crate::wake(w);
        }
        slot
    }

    /// A statement of a batch is done: its `CommandComplete` or its error
    /// arrived, or the batch ended without running it.
    /// Its result is held until the batch's end, when it is known whether
    /// the batch's transaction committed.
    fn finish_member(&self, slot: &Rc<Slot>) {
        // The batch's transaction ends with its `Sync`: the outcome is as
        // outside a transaction.
        slot.inner.borrow_mut().status = b'I';
        let mut st = self.state.borrow_mut();
        st.queue.pop_front();
        if slot.batch.get() == Role::Guard {
            st.extra -= 1;
        } else {
            st.held.push(slot.clone());
        }
        self.head_since
            .set((!st.queue.is_empty()).then(giong::time::Instant::now));
    }

    /// The prepared statement for `sql`: from the cache, from a prepare
    /// already in flight, or prepared now.
    async fn statement(&self, sql: &str) -> Result<Rc<Statement>, Error> {
        let mut again = true;
        loop {
            let pending = {
                let mut st = self.state.borrow_mut();
                st.clock += 1;
                let now = st.clock;
                match st.cache.get_mut(sql) {
                    Some(Entry::Ready { stmt, used }) => {
                        *used = now;
                        return Ok(stmt.clone());
                    }
                    Some(Entry::Preparing(slot)) => Some(slot.clone()),
                    None => None,
                }
            };
            let Some(slot) = pending else {
                if self.waits_for_begin() {
                    // Another task may prepare the statement meanwhile.
                    self.begin_answered().await;
                    continue;
                }
                return self.prepare(sql).await;
            };
            let same_tx = self.is_in_tx(&slot);
            match (Wait { slot }).await {
                Ok(Response::Statement(stmt)) => return Ok(stmt),
                Ok(_) => unreachable!("a prepare slot ends with a statement"),
                // Look in the cache again: the task that sent this prepare
                // tries another name (see `prepare`), or the error is about
                // the session as it was then, in a transaction that is over
                // or before the pool's reset. Passed on in a transaction, it
                // would not stop the commit: the server knows of no error.
                Err(_) if again && !same_tx => again = false,
                Err(e) => return Err(e),
            }
        }
    }

    async fn prepare(&self, sql: &str) -> Result<Rc<Statement>, Error> {
        match self.prepare_once(sql).await {
            // A statement of that name exists already: prepared by the
            // application with SQL-level PREPARE, or by another client behind
            // a connection pooler. The next name will do.
            Err(e) if e.server_code() == Some("42P05") => self.prepare_once(sql).await,
            result => result,
        }
    }

    async fn prepare_once(&self, sql: &str) -> Result<Rc<Statement>, Error> {
        let cached = self.config.statement_cache > 0;
        let (name, key) = {
            let mut st = self.state.borrow_mut();
            st.next_name += 1;
            (
                format!("{NAME_PREFIX}{}", st.next_name),
                Rc::<str>::from(sql),
            )
        };
        let slot = self.enqueue(
            Kind::Prepare {
                sql: key.clone(),
                name: name.as_str().into(),
                cached,
            },
            |out| {
                protocol::parse(out, &name, sql)?;
                protocol::describe_statement(out, &name)?;
                protocol::sync(out);
                Ok(())
            },
        )?;
        if cached {
            self.state
                .borrow_mut()
                .cache
                .insert(key, Entry::Preparing(slot.clone()));
        }
        match (Wait { slot }).await? {
            Response::Statement(stmt) => Ok(stmt),
            _ => unreachable!("a prepare slot ends with a statement"),
        }
    }

    /// Stops the connection: every request waiting gets `err` (or the
    /// server's own error for it), and both tasks finish.
    fn fail(&self, err: Error) {
        let slots = {
            let mut st = self.state.borrow_mut();
            if st.broken.is_none() {
                st.broken = Some(err.clone());
            }
            st.cache.clear();
            st.out.clear();
            self.head_since.set(None);
            if let Some(w) = st.writer.take() {
                crate::wake(w);
            }
            st.extra = 0;
            st.firsts = 0;
            st.begin = None;
            st.flush_at = None;
            st.read_only_prepared = false;
            st.batch_failed = false;
            let mut slots = std::mem::take(&mut st.held);
            slots.extend(std::mem::take(&mut st.queue));
            slots
        };
        for slot in slots {
            let mut inner = slot.inner.borrow_mut();
            let e = inner.error.take().unwrap_or_else(|| err.clone());
            inner.outcome = Some(Err(e));
            inner.wakers.wake_all();
        }
        self.wake_idle();
        #[cfg(feature = "listen")]
        self.wake_inbox();
        #[cfg(feature = "copy")]
        self.wake_copy();
        #[cfg(any(feature = "copy", feature = "stream"))]
        if let Some(w) = self.paused_reader.take() {
            crate::wake(w);
        }
        self.stream.shutdown(Shutdown::Both);
    }

    /// [`fail`](Self::fail) for a connection that cannot be read or written
    /// any more: with the server's reason instead of `err`, if it gave one.
    fn gone(&self, err: Error) {
        self.fail(self.ended.take().unwrap_or(err));
    }

    /// Ends a connection that takes no more, for the reason `err`: most
    /// often the server ended the session, and what it said last waits to be
    /// read. So the reader ends it, when it has read all, unless that takes
    /// longer than [`LAST_WORDS`].
    async fn unwritable(&self, err: Error) {
        self.unwritten.set(Some(err));
        self.stream.shutdown(Shutdown::Write);
        let over = poll_fn(|cx| {
            let mut st = self.state.borrow_mut();
            if st.broken.is_some() {
                return Poll::Ready(());
            }
            st.writer = Some(giong::companion::kept_waker(cx.waker()));
            Poll::Pending
        });
        if giong::time::timeout(LAST_WORDS, over).await.is_err() {
            if let Some(err) = self.unwritten.take() {
                self.gone(err);
            }
        }
    }

    /// Looks whether `sql`, sent as a simple query, calls `set_config`: only
    /// for a pool, which asks when the connection comes back to it.
    fn look_for_set_config(&self, sql: &str) {
        if self.lease.borrow().is_some() && crate::pool::calls_set_config(sql) {
            self.has_set.set(true);
        }
    }

    fn wake_idle(&self) {
        let wakers = std::mem::take(&mut *self.idle_wakers.borrow_mut());
        for w in wakers {
            crate::wake(w);
        }
    }

    /// Takes apart and handles every whole message in `buf`.
    fn process(&self, buf: &mut ReadBuf) -> Result<(), Error> {
        let limit = self.config.max_result_size.max(1 << 20);
        while let Some((tag, len)) = buf.peek()? {
            #[cfg(any(feature = "copy", feature = "stream"))]
            if self.paused.get() {
                return Ok(());
            }
            if len > limit {
                match tag {
                    // One row larger than the limit: skip it as it arrives,
                    // and fail the statement once it completes.
                    b'D' => {
                        let slot = self.front()?;
                        let mut inner = slot.inner.borrow_mut();
                        #[cfg(feature = "stream")]
                        if inner.streaming {
                            // The rows before it are still read.
                            stream::row_too_large(&mut inner, len, self.config.max_result_size);
                            buf.skip(len);
                            continue;
                        }
                        inner.rows.set_overflow();
                    }
                    // A notice or a notification (nobody reads them), or
                    // COPY TO STDOUT output (thrown away, and the statement
                    // fails anyway).
                    b'N' | b'A' | b'd' => {
                        #[cfg(feature = "listen")]
                        if tag == b'A' {
                            self.lost_notification();
                        }
                        #[cfg(feature = "copy")]
                        if tag == b'd' {
                            self.copy_too_large(len)?;
                        }
                    }
                    // The statement's error: it fails with this one instead,
                    // and the connection stays usable.
                    b'E' => {
                        let slot = self.front()?;
                        let mut inner = slot.inner.borrow_mut();
                        if inner.error.is_none() {
                            inner.error = Some(Error::new(
                                ErrorKind::TooLarge,
                                format!(
                                    "the server's error for this statement was a {len}-byte \
                                     message, more than max_result_size allows, so it was \
                                     thrown away; raise Config::max_result_size to read it"
                                ),
                            ));
                        }
                    }
                    _ => {
                        return Err(Error::new(
                            ErrorKind::Protocol,
                            format!(
                                "the server sent a {:?} message of {len} bytes, more than \
                                 max_result_size allows, so the connection was closed; raise \
                                 Config::max_result_size if the server's messages are this large",
                                tag as char
                            ),
                        ))
                    }
                }
                buf.skip(len);
                continue;
            }
            let Some(body) = buf.body(len) else {
                return Ok(());
            };
            self.handle(tag, buf.bytes(body))?;
            buf.consume(len);
        }
        Ok(())
    }

    /// Requests sent (or queued to be) that the server has not answered,
    /// not counting those in [`State::extra`].
    #[inline]
    fn owed(&self) -> usize {
        let st = self.state.borrow();
        st.queue.len() - st.extra
    }

    fn front(&self) -> Result<Rc<Slot>, Error> {
        self.state.borrow().queue.front().cloned().ok_or_else(|| {
            Error::protocol("the server sent a reply to a request that was never made")
        })
    }

    fn handle(&self, tag: u8, body: &[u8]) -> Result<(), Error> {
        let msg = parse_backend(tag, body)?;
        match msg {
            Backend::NoticeResponse => return Ok(()),
            #[cfg(not(feature = "listen"))]
            Backend::NotificationResponse => return Ok(()),
            #[cfg(feature = "listen")]
            Backend::NotificationResponse => return self.notification(body),
            Backend::ParameterStatus { name, value } => {
                if name == "client_encoding" && !value.eq_ignore_ascii_case("UTF8") {
                    return Err(Error::closed(format!(
                        "the session's client_encoding was changed to {value}; giong-postgres \
                         reads and writes UTF-8 only, so the connection was closed"
                    )));
                }
                let mut st = self.state.borrow_mut();
                match st.server_params.iter_mut().find(|(n, _)| n == name) {
                    Some(entry) => entry.1 = value.to_owned(),
                    None => st.server_params.push((name.to_owned(), value.to_owned())),
                }
                return Ok(());
            }
            Backend::ErrorResponse(fields) if self.state.borrow().queue.is_empty() => {
                // A FATAL error outside any request: the server is closing
                // the connection (an administrator's command, a shutdown).
                let db = DbError::parse(fields)?;
                return Err(server_closed(db));
            }
            _ => {}
        }
        let slot = loop {
            let slot = self.front()?;
            let role = slot.batch.get();
            if role != Role::Alone
                && (matches!(
                    msg,
                    Backend::CommandComplete(_)
                        | Backend::ErrorResponse(_)
                        | Backend::ReadyForQuery(_)
                ) || role == Role::First && matches!(msg, Backend::EmptyQueryResponse))
            {
                if self.handle_batched(slot, &msg)? {
                    // A skipped statement's slot is done; the message is
                    // the next slot's.
                    continue;
                }
                return Ok(());
            }
            break slot;
        };
        let mut inner = slot.inner.borrow_mut();
        match msg {
            Backend::BindComplete => inner.bound = true,
            Backend::ParseComplete
            | Backend::CloseComplete
            | Backend::NoData
            | Backend::PortalSuspended
            | Backend::EmptyQueryResponse => {}
            Backend::ParameterDescription(types) => inner.params = Some(types),
            Backend::RowDescription(fields) => {
                if matches!(slot.kind, Kind::Prepare { .. }) {
                    inner.columns = Some(
                        fields
                            .iter()
                            .map(|f| Column::new(f.name, Type::from_oid(f.type_oid)))
                            .collect(),
                    );
                }
            }
            Backend::DataRow(body) => match &slot.kind {
                Kind::Execute { stmt } if !inner.abandoned && inner.error.is_none() => {
                    let limit = self.config.max_result_size;
                    #[cfg(feature = "stream")]
                    if inner.streaming {
                        return self.stream_row(&mut inner, body, stmt.columns.len());
                    }
                    inner.rows.push(body, stmt.columns.len(), limit)?;
                }
                _ => {}
            },
            Backend::CommandComplete(tag) => self.command_complete(&mut inner, tag, slot.purpose),
            Backend::ErrorResponse(fields) => {
                if inner.error.is_none() {
                    inner.error = Some(self.db_error(fields, true)?);
                }
                if let Some(e) = inner.error.as_ref().filter(|e| match slot.purpose {
                    Purpose::Task => false,
                    // The reset follows, unless the session ended.
                    Purpose::Guard => e.db().is_some_and(|db| db.severity() != "ERROR"),
                    Purpose::Reset => true,
                }) {
                    // The session ended with it: no `ReadyForQuery` comes.
                    return Err(reset_failed(e));
                }
            }
            #[cfg(not(feature = "copy"))]
            Backend::CopyOutResponse(_) | Backend::CopyData(_) | Backend::CopyDone => {
                if inner.error.is_none() {
                    inner.error = Some(Error::conversion(
                        "COPY ... TO STDOUT is not supported by giong-postgres yet; the output \
                         was thrown away",
                    ));
                }
            }
            #[cfg(not(feature = "copy"))]
            Backend::CopyInResponse(_) | Backend::CopyBothResponse => {
                return Err(Error::closed(
                    "the statement started COPY FROM STDIN or replication, which giong-postgres \
                     does not support yet; the connection was closed",
                ));
            }
            #[cfg(feature = "copy")]
            msg @ (Backend::CopyInResponse(_)
            | Backend::CopyOutResponse(_)
            | Backend::CopyData(_)
            | Backend::CopyDone
            | Backend::CopyBothResponse) => return self.copy_message(&slot, &mut inner, msg),
            Backend::ReadyForQuery(status) => {
                // A statement sent on a shared connection opened a
                // transaction (or left a failed one): the statements other
                // tasks send next would run inside it, and be lost with it.
                let left_open = slot.shared && status != b'I';
                if left_open {
                    inner.error = Some(Error::closed(LEFT_OPEN));
                }
                // An error too large to read, which was skipped.
                let failed = inner
                    .error
                    .as_ref()
                    .filter(|_| slot.purpose == Purpose::Reset);
                let failed = failed.map(reset_failed);
                inner.status = status;
                drop(inner);
                let idle = {
                    let mut st = self.state.borrow_mut();
                    st.status = status;
                    st.queue.pop_front();
                    self.answered.set(self.answered.get().wrapping_add(1));
                    self.head_since
                        .set((!st.queue.is_empty()).then(giong::time::Instant::now));
                    st.queue.is_empty()
                };
                self.complete(&slot);
                if left_open {
                    // Closing the connection makes the server roll back.
                    return Err(Error::closed(LEFT_OPEN));
                }
                if let Some(e) = failed {
                    return Err(e);
                }
                if idle {
                    self.wake_idle();
                }
            }
            other => {
                return Err(Error::protocol(format!(
                    "the server sent an unexpected {:?} message ({other:?})",
                    tag as char
                )))
            }
        }
        Ok(())
    }

    fn command_complete(&self, inner: &mut SlotInner, tag: &str, purpose: Purpose) {
        match tag {
            "PREPARE" => self.user_prepared.set(true),
            // Not the pool's own. The code of a block or a procedure may have
            // a `SET` in it, which the server does not tell.
            "SET" | "DO" | "CALL" if purpose == Purpose::Task => self.has_set.set(true),
            _ => {}
        }
        inner.tag = Some(Tag::of(tag));
    }

    /// The request's error from an `ErrorResponse`.
    fn db_error(&self, fields: &[u8], may_retire: bool) -> Result<Error, Error> {
        let db = DbError::parse(fields)?;
        if may_retire && db.code() == "25006" && self.on_standby() {
            self.retire.set(true);
        }
        if matches!(db.severity(), "FATAL" | "PANIC") {
            self.ended.set(Some(server_closed(db.clone())));
        }
        // Only a note: the message is translated on servers whose
        // lc_messages is not English, and then there is none.
        let note = (db.code() == "57014" && db.message().contains("statement timeout")).then(
            || match self.config.statement_timeout {
                Some(limit) => format!(
                    "the statement ran longer than the statement timeout ({limit:?}; \
                     Config::statement_timeout)"
                ),
                None => "the statement ran longer than the server's statement_timeout".to_owned(),
            },
        );
        Ok(Error::from_db(db, note))
    }

    /// The `CommandComplete`, `ErrorResponse` or `ReadyForQuery` of a slot
    /// of a batch ([`Config::batch_reads`]). Apart from [`handle`](Self::handle),
    /// which every request goes through, so that it stays as small as it was.
    #[cold]
    #[inline(never)]
    ///
    /// Returns whether the message is still to be handled, by the next slot.
    fn handle_batched(&self, slot: Rc<Slot>, msg: &Backend<'_>) -> Result<bool, Error> {
        match slot.batch.get() {
            Role::Begin => return self.handle_begin(&slot, msg),
            Role::First => return self.handle_first(&slot, msg),
            _ => {}
        }
        let mut inner = slot.inner.borrow_mut();
        match *msg {
            Backend::CommandComplete(command) => {
                inner.tag = Some(Tag::of(command));
            }
            Backend::ErrorResponse(fields) => {
                // Not a sign of a standby: the batch is read-only on purpose.
                let error = self.db_error(fields, false)?;
                self.state.borrow_mut().batch_failed = true;
                match slot.batch.get() {
                    // At the `Sync`: the commit failed (a deferred
                    // constraint, say). The `ReadyForQuery` follows.
                    Role::End => return Ok(false),
                    // The guard's statement is gone (a `DEALLOCATE`): it is
                    // prepared again with the next batch. Its other errors
                    // (a cancel, a timeout) leave it prepared.
                    Role::Guard if error.server_code() == Some("26000") => {
                        self.state.borrow_mut().read_only_prepared = false;
                    }
                    _ => {}
                }
                if matches!(error.server_code(), Some("55P03" | "40P01" | "40001"))
                    && slot.batch.get() == Role::Member
                {
                    // A lock waited for, a deadlock or a serialization
                    // failure the batch may have caused by holding its
                    // locks: run again alone, where it is as without
                    // batches.
                    if let Kind::Execute { .. } = &slot.kind {
                        inner.alone = true;
                    }
                }
                if error.server_code() == Some("25006") {
                    // It would have run alone: send it alone.
                    if let Kind::Execute { stmt } = &slot.kind {
                        stmt.writes.set(true);
                        inner.alone = true;
                    }
                }
                inner.error = Some(error);
            }
            Backend::ReadyForQuery(status) if slot.batch.get() == Role::End => {
                // The batch's transaction ended, committed or rolled back:
                // the outcome is as outside a transaction.
                inner.status = status;
                drop(inner);
                let (idle, held, failed) = {
                    let mut st = self.state.borrow_mut();
                    st.status = status;
                    st.queue.pop_front();
                    self.answered.set(self.answered.get().wrapping_add(1));
                    st.extra -= 1;
                    self.head_since
                        .set((!st.queue.is_empty()).then(giong::time::Instant::now));
                    let failed = std::mem::take(&mut st.batch_failed);
                    (st.queue.is_empty(), std::mem::take(&mut st.held), failed)
                };
                for member in &held {
                    if failed {
                        let mut inner = member.inner.borrow_mut();
                        if inner.error.is_none() {
                            // It ran, but what it did was rolled back with
                            // the batch: it runs again, alone.
                            inner.error = Some(Error::new(
                                ErrorKind::Closed,
                                "another statement of this one's batch failed, so the batch \
                                 was rolled back",
                            ));
                            inner.alone = matches!(member.kind, Kind::Execute { .. });
                        }
                    }
                    self.complete(member);
                }
                self.complete(&slot);
                if idle {
                    self.wake_idle();
                }
                return Ok(false);
            }
            Backend::ReadyForQuery(_) => {
                // The batch ended before this statement ran: a statement
                // before it failed, and the server skipped the rest.
                inner.error = Some(Error::new(
                    ErrorKind::Closed,
                    "a statement before this one in its batch failed, so the server skipped it",
                ));
                inner.alone = matches!(slot.kind, Kind::Execute { .. });
                drop(inner);
                self.finish_member(&slot);
                return Ok(true);
            }
            _ => unreachable!("only these three come here"),
        }
        drop(inner);
        self.finish_member(&slot);
        Ok(false)
    }

    /// The answer to the `BEGIN` of a [`Transaction`], from the same three
    /// messages. Returns whether the message is still to be handled, by the
    /// next slot.
    fn handle_begin(&self, slot: &Rc<Slot>, msg: &Backend<'_>) -> Result<bool, Error> {
        let (error, handled) = match *msg {
            Backend::CommandComplete(_) => (None, true),
            Backend::ErrorResponse(fields) => (Some(self.db_error(fields, true)?), true),
            _ => match slot.inner.borrow_mut().error.take() {
                // Its error was too large to read, and skipped.
                Some(e) if !self.state.borrow().begin_is_last() => (Some(e), false),
                _ => return Err(Error::protocol("the server did not answer BEGIN")),
            },
        };
        let error = error.map(|e| {
            e.context("BEGIN failed, so the transaction did not start and nothing sent in it ran")
        });
        let mut st = self.state.borrow_mut();
        if st.queue.len() == 1 {
            // No statement came yet: the server is told that this is all for
            // now, so that it counts the session as idle in a transaction
            // (idle_in_transaction_session_timeout) or, after an error,
            // stops skipping what comes.
            self.sync_begin(&mut st);
        }
        st.queue.pop_front();
        st.extra -= 1;
        self.head_since.set(Some(giong::time::Instant::now()));
        if let (Some(e), Some(next)) = (&error, st.queue.front()) {
            // It ends with the same `Sync`: the server skips it.
            next.inner.borrow_mut().error = Some(e.clone());
        }
        // Unless its transaction ended, and maybe another began, meanwhile.
        if matches!(&st.begin, Some(begin) if Rc::ptr_eq(begin, slot)) {
            st.begin = None;
            if self.tx.get() == Tx::Opening {
                self.tx.set(match error {
                    None => Tx::Open,
                    Some(_) => Tx::Refused,
                });
                st.refused = error;
            }
        }
        drop(st);
        slot.inner.borrow_mut().wakers.wake_all();
        Ok(!handled)
    }

    /// The end of a statement that went out with its transaction's `BEGIN`
    /// and has others behind it. Returns whether the message is still to be
    /// handled, by the next slot.
    fn handle_first(&self, slot: &Rc<Slot>, msg: &Backend<'_>) -> Result<bool, Error> {
        let mut inner = slot.inner.borrow_mut();
        // What the next one fails with: the server skips it if this failed.
        let mut next_error = None;
        match *msg {
            Backend::CommandComplete(tag) => self.command_complete(&mut inner, tag, slot.purpose),
            Backend::ErrorResponse(fields) => {
                let e = self.db_error(fields, true)?;
                let ends = e.db().is_some_and(|db| db.severity() != "ERROR");
                inner.error.get_or_insert(e);
                if ends {
                    // The connection closes, which ends them all.
                    return Ok(false);
                }
                next_error = Some(skipped());
            }
            // It was skipped itself, and has the error (or its own was too
            // large to read).
            Backend::ReadyForQuery(_) => match &inner.error {
                Some(e) => next_error = Some(e.clone()),
                None => return Err(Error::protocol("the server did not answer a statement")),
            },
            // There was no statement to run.
            _ => {}
        }
        // In an open transaction, or in one that has failed.
        inner.status = if next_error.is_some() { b'E' } else { b'T' };
        drop(inner);
        let mut st = self.state.borrow_mut();
        st.queue.pop_front();
        st.extra -= 1;
        st.firsts -= 1;
        self.head_since.set(Some(giong::time::Instant::now()));
        if let (Some(e), Some(next)) = (next_error, st.queue.front()) {
            next.inner.borrow_mut().error = Some(e);
        }
        drop(st);
        self.complete(slot);
        Ok(matches!(msg, Backend::ReadyForQuery(_)))
    }

    /// Works out a finished request's outcome and wakes whoever waits.
    fn complete(&self, slot: &Rc<Slot>) {
        if matches!(&slot.kind, Kind::Execute { stmt } if stmt.sets) {
            self.has_set.set(true);
        }
        let mut inner = slot.inner.borrow_mut();
        let error = inner.error.take();
        let outcome = match &slot.kind {
            Kind::Prepare { sql, name, cached } => {
                let result = match error {
                    Some(e) => Err(e),
                    None => match inner.params.take() {
                        Some(params) => Ok(Rc::new(Statement {
                            sql: sql.clone(),
                            name: name.clone(),
                            params,
                            columns: inner.columns.take().unwrap_or_default().into(),
                            conn: (!*cached).then(|| self.weak.clone()),
                            closed: Cell::new(false),
                            writes: Cell::new(false),
                            sets: crate::pool::calls_set_config(sql),
                        })),
                        None => Err(Error::protocol("the server did not describe the statement")),
                    },
                };
                if *cached {
                    self.settle_cache(sql, slot, &result);
                }
                result.map(Response::Statement)
            }
            Kind::Execute { stmt } => match error {
                Some(e) => {
                    let stale = self.forget_if_stale(stmt, &e);
                    // Failed in Bind (nothing ran) and outside a transaction
                    // (none was aborted): safe to run again.
                    inner.retry = stale && !inner.bound && inner.status == b'I';
                    Err(e)
                }
                None if inner.rows.overflow => Err(Error::new(
                    ErrorKind::TooLarge,
                    format!(
                        "the result is larger than max_result_size ({} bytes); add a LIMIT or \
                         select fewer columns, or raise Config::max_result_size",
                        self.config.max_result_size
                    ),
                )),
                None => {
                    let rows = std::mem::take(&mut inner.rows);
                    Ok(Response::Rows(
                        rows.finish(stmt.columns.clone()),
                        inner.tag.take(),
                    ))
                }
            },
            Kind::Simple => match error {
                Some(e) => Err(e),
                None => Ok(Response::Done(inner.tag.take())),
            },
            #[cfg(feature = "copy")]
            Kind::Copy(_) => match error {
                Some(e) => Err(e),
                None => Ok(Response::Done(inner.tag.take())),
            },
        };
        inner.outcome = Some(outcome);
        inner.wakers.wake_all();
    }

    /// Takes a cached statement out of the cache when the server says it no
    /// longer fits: the schema changed under it, or something deallocated it.
    /// The next run prepares it afresh. Returns whether the error was one of
    /// those.
    fn forget_if_stale(&self, stmt: &Statement, e: &Error) -> bool {
        if !e.db().is_some_and(is_stale) {
            return false;
        }
        let mut st = self.state.borrow_mut();
        if matches!(st.cache.get(&stmt.sql), Some(Entry::Ready { stmt: s, .. }) if s.name == stmt.name)
        {
            st.cache.remove(&stmt.sql);
        }
        true
    }

    /// Whether the server says it is a standby, or does not say (servers
    /// before PostgreSQL 14 do not report `in_hot_standby`).
    fn on_standby(&self) -> bool {
        let st = self.state.borrow();
        st.server_params
            .iter()
            .find(|(n, _)| n == "in_hot_standby")
            .map_or(true, |(_, v)| v != "off")
    }

    /// Puts a prepared statement in the cache (or takes out a failed one),
    /// closing the least recently used statements when it is full.
    fn settle_cache(&self, sql: &Rc<str>, slot: &Rc<Slot>, result: &Result<Rc<Statement>, Error>) {
        let mut st = self.state.borrow_mut();
        let ours = matches!(st.cache.get(sql), Some(Entry::Preparing(s)) if Rc::ptr_eq(s, slot));
        if !ours {
            return;
        }
        let Ok(stmt) = result else {
            st.cache.remove(sql);
            return;
        };
        st.clock += 1;
        let used = st.clock;
        st.cache.insert(
            sql.clone(),
            Entry::Ready {
                stmt: stmt.clone(),
                used,
            },
        );
        while st.cache.len() > self.config.statement_cache {
            // Only statements nobody is about to use can go.
            let victim = st
                .cache
                .iter()
                .filter_map(|(k, e)| match e {
                    Entry::Ready { stmt, used } if Rc::strong_count(stmt) == 1 => {
                        Some((*used, k.clone()))
                    }
                    _ => None,
                })
                .min();
            let Some((_, key)) = victim else { break };
            if let Some(Entry::Ready { stmt, .. }) = st.cache.remove(&key) {
                // No Sync: the close travels with the next request, whose
                // reply includes the CloseComplete.
                let _ = protocol::close_statement(&mut st.out, &stmt.name);
                // A batch must end `out` to take more statements.
                st.batch = None;
            }
        }
    }
}

#[cfg(any(feature = "copy", feature = "stream"))]
impl Conn {
    /// Wakes the reader if it stopped for a `CopyOut` or `RowStream` whose
    /// owner took data or dropped it.
    fn resume_reader(&self) {
        if self.paused.get() {
            if let Some(w) = self.paused_reader.take() {
                crate::wake(w);
            }
        }
    }

    /// Waits, in the reader, until the request at the front has room for
    /// more data (its owner took some, or dropped it), or the connection
    /// broke.
    async fn wait_for_room(&self) {
        poll_fn(|cx| {
            if self.has_room() {
                self.paused.set(false);
                return Poll::Ready(());
            }
            self.paused_reader
                .set(Some(giong::companion::kept_waker(cx.waker())));
            Poll::Pending
        })
        .await;
    }

    fn has_room(&self) -> bool {
        let st = self.state.borrow();
        if st.broken.is_some() {
            return true;
        }
        let Some(slot) = st.queue.front() else {
            return true;
        };
        match &slot.kind {
            #[cfg(feature = "copy")]
            Kind::Copy(state) => state.has_room(),
            #[cfg(feature = "stream")]
            Kind::Execute { .. } => stream::has_room(&slot.inner.borrow()),
            _ => true,
        }
    }
}

/// What a [`Listener`](crate::Listener) finds on its connection.
#[cfg(feature = "listen")]
pub(crate) enum Next {
    Notification(crate::listen::Notification),
    /// Notifications were thrown away: more waited than the limit allows.
    Missed,
    /// The connection is closed, for this reason.
    Closed(Error),
}

#[cfg(feature = "listen")]
impl Client {
    /// Keeps the notifications the connection receives from now on, up to
    /// `limit` bytes of them, for [`poll_notification`](Self::poll_notification).
    pub(crate) fn keep_notifications(&self, limit: usize) {
        *self.conn.inbox.borrow_mut() = Some(crate::listen::Inbox::new(limit));
    }

    /// The next notification, in the order received; then, once they are
    /// all taken, why the connection closed.
    pub(crate) fn poll_notification(&self, cx: &mut Context<'_>) -> Poll<Next> {
        let mut inbox = self.conn.inbox.borrow_mut();
        let Some(inbox) = inbox.as_mut() else {
            unreachable!("a listener's connection keeps its notifications")
        };
        if let Some(next) = inbox.take() {
            return Poll::Ready(next);
        }
        if let Some(e) = &self.conn.state.borrow().broken {
            return Poll::Ready(Next::Closed(e.clone()));
        }
        inbox.waker = Some(giong::companion::kept_waker(cx.waker()));
        Poll::Pending
    }
}

#[cfg(feature = "listen")]
impl Conn {
    #[cold]
    #[inline(never)]
    fn notification(&self, body: &[u8]) -> Result<(), Error> {
        let (process_id, channel, payload) = protocol::notification(body)?;
        if let Some(inbox) = self.inbox.borrow_mut().as_mut() {
            inbox.push(process_id, channel, payload);
        }
        Ok(())
    }

    /// A notification too large to read was skipped.
    #[cold]
    #[inline(never)]
    fn lost_notification(&self) {
        if let Some(inbox) = self.inbox.borrow_mut().as_mut() {
            inbox.lose();
        }
    }

    fn wake_inbox(&self) {
        let waker = self
            .inbox
            .borrow_mut()
            .as_mut()
            .and_then(|inbox| inbox.waker.take());
        if let Some(w) = waker {
            crate::wake(w);
        }
    }
}

/// How long the reader lets answers gather before it reads again, while
/// the server still owes it answers (see [`Gather`]).
const GATHER_FOR: std::time::Duration = std::time::Duration::from_micros(20);
/// Gathers in a row that brought fewer than two answers before the reader
/// stops gathering for a while.
const GATHER_MISSES: u8 = 4;
/// Reads without gathering after the first run of misses; it doubles with
/// each run after it, up to `GATHER_SKIP << GATHER_MAX_BACKOFF`.
const GATHER_SKIP: u32 = 16;
const GATHER_MAX_BACKOFF: u8 = 6;

/// When the reader waits a moment before reading again.
///
/// The server answers each `Sync` with a write of its own. A reader that
/// reads as soon as it has taken apart what came is usually asleep when the
/// next answer comes, so every answer wakes it: on one shared connection
/// with many statements in flight, the server spends a large part of its
/// time in that wake-up (`sock_def_readable`, a cross-CPU interrupt on a
/// virtual machine) instead of running statements, and each read brings one
/// answer, each write one statement.
///
/// So, with [`Config::gather_answers`] on, while the server owes two
/// answers or more, the reader yields for
/// [`GATHER_FOR`] before it reads: other tasks run (the ones its last answers
/// woke send their next statements, which go out in one write), answers that
/// arrive meanwhile wake nobody, and one read takes them all. A gather that
/// brings fewer than two answers was wasted (statements slower than the
/// wait, or few in flight); after [`GATHER_MISSES`] of those in a row the
/// reader reads at once for a while, and tries again later.
#[derive(Default)]
struct Gather {
    /// Answers received before the gather in progress, if one is.
    since: Option<u64>,
    misses: u8,
    backoff: u8,
    /// Reads left before the reader gathers again.
    skip: u32,
}

impl Gather {
    /// Whether to gather before the next read, with `owed` answers owed.
    #[inline]
    fn wanted(&mut self, owed: usize) -> bool {
        if owed < 2 {
            return false;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        true
    }

    /// Judges the gather before the read just taken apart, if there was one.
    #[inline]
    fn judge(&mut self, answered: u64) {
        let Some(since) = self.since.take() else {
            return;
        };
        if answered.wrapping_sub(since) >= 2 {
            self.misses = 0;
            self.backoff = 0;
        } else {
            self.misses += 1;
            if self.misses >= GATHER_MISSES {
                self.misses = 0;
                self.skip = GATHER_SKIP << self.backoff;
                self.backoff = (self.backoff + 1).min(GATHER_MAX_BACKOFF);
            }
        }
    }
}

/// Yields until [`GATHER_FOR`] has passed, letting other tasks run.
async fn gather() {
    let until = std::time::Instant::now() + GATHER_FOR;
    poll_fn(|cx| {
        if std::time::Instant::now() >= until {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

async fn read_loop(conn: Rc<Conn>, mut buf: ReadBuf) {
    let mut gathering = Gather::default();
    let gather_answers = conn.config.gather_answers;
    let err = loop {
        if let Err(e) = conn.process(&mut buf) {
            return conn.fail(e);
        }
        if gather_answers {
            gathering.judge(conn.answered.get());
        }
        #[cfg(any(feature = "copy", feature = "stream"))]
        if conn.paused.get() {
            conn.wait_for_room().await;
            continue;
        }
        // Only with `Config::gather_answers`. `head_since` is set while
        // requests wait for answers: a client that runs one statement at a
        // time skips the rest.
        if gather_answers && conn.head_since.get().is_some() && gathering.wanted(conn.owed()) {
            gathering.since = Some(conn.answered.get());
            gather().await;
        }
        match conn.stream.read_into(&mut buf).await {
            Ok(0) => {
                let closing = conn.state.borrow().closing;
                break Error::closed(if closing {
                    "the connection was closed"
                } else {
                    "the server closed the connection"
                });
            }
            Ok(_) => {}
            Err(e) => break Error::io(ErrorKind::Closed, "reading from the server failed", e),
        }
    };
    // What the writer met came first.
    conn.gone(conn.unwritten.take().unwrap_or(err));
}

async fn write_loop(conn: Rc<Conn>) {
    let mut spare = Vec::new();
    loop {
        let next = poll_fn(|cx| {
            let mut st = conn.state.borrow_mut();
            if st.broken.is_some() {
                return Poll::Ready(None);
            }
            if !st.out.is_empty() {
                // What is written cannot grow: a batch ends here, and the
                // `Flush` after a BEGIN stays.
                st.batch = None;
                st.flush_at = None;
                #[cfg(feature = "copy")]
                if let Some(w) = conn.copy_room.take() {
                    // `out` is empty again: a `CopyIn` fills it while this
                    // is written.
                    crate::wake(w);
                }
                return Poll::Ready(Some(std::mem::replace(
                    &mut st.out,
                    std::mem::take(&mut spare),
                )));
            }
            if st.closing {
                return Poll::Ready(None);
            }
            st.writer = Some(giong::companion::kept_waker(cx.waker()));
            Poll::Pending
        })
        .await;
        let Some(data) = next else { break };
        let (written, mut data) = conn.stream.write_all(data).await;
        if let Err(e) = written {
            let e = Error::io(ErrorKind::Closed, "writing to the server failed", e);
            return Box::pin(conn.unwritable(e)).await;
        }
        data.clear();
        spare = data;
    }
    if conn.state.borrow().closing {
        conn.stream.shutdown(Shutdown::Write);
    }
}

/// An open transaction. Statements run through it with the same methods as
/// on [`Client`] (it dereferences to the client).
///
/// Commit it with [`commit`](Self::commit). Dropping it otherwise rolls it
/// back: the `ROLLBACK` is queued at once, ahead of anything the connection
/// runs afterwards.
///
/// A statement given up before its answer came (its future dropped, by a
/// timeout or a `select` say) may still run on the server, so the
/// transaction can no longer be committed: from then on every statement
/// sent through it, [`commit`](Self::commit) included, fails with an
/// [`ErrorKind::Db`] error that says so, and nothing more is sent. Drop the
/// transaction or [`rollback`](Self::rollback) it, and run it again from the
/// start. That holds for one that still waited to be sent too (for the answer
/// to `BEGIN`, or to be prepared). A statement whose answer had arrived before
/// its future was dropped does not count: its outcome is known.
///
/// Statements awaited at once (with `futures::join!`, say) travel together,
/// in one round trip once the connection has prepared them, and run in the
/// order their futures were first polled, which for `join!` is the order
/// written: a `SELECT ... FOR UPDATE` listed first has its lock before the
/// next one reads. Only one whose future is not polled any more while a later
/// one is awaited can be overtaken, if it still waited to be sent.
pub struct Transaction<'a> {
    client: &'a mut Client,
    done: bool,
}

impl Transaction<'_> {
    /// Commits the transaction.
    ///
    /// When a statement in the transaction failed earlier, PostgreSQL rolls
    /// the transaction back instead; this is reported as an error, never as
    /// a successful commit. When a statement in it was given up before its
    /// answer came, `COMMIT` is not sent: the transaction is rolled back and
    /// the error says why (see [`Transaction`]).
    ///
    /// Not cancel safe: if the future is dropped, the transaction may have been
    /// committed or rolled back, and the caller does not learn which.
    pub async fn commit(mut self) -> Result<(), Error> {
        let conn = &self.client.conn;
        conn.begun().await;
        // Dropping `self` rolls it back.
        conn.in_tx(&conn.state.borrow())?;
        self.end();
        let slot = self
            .client
            .conn
            .enqueue(Kind::Simple, |out| protocol::query(out, "COMMIT"))?;
        committed((Wait { slot }).await?)
    }

    /// Runs one last statement and commits, sending the statement and the
    /// `COMMIT` together: one round trip for both. Returns the number of
    /// rows the statement inserted, updated or deleted. With no statement
    /// before it, the whole transaction takes one round trip.
    ///
    /// If the statement fails, the transaction is rolled back and its error
    /// is returned. Use it to write a record that must commit with the rest
    /// of the transaction, such as an outbox row or a journal entry. For
    /// several statements, or the rows of one, use
    /// [`commit_with`](Self::commit_with).
    ///
    /// Not cancel safe: if the future is dropped, the transaction may have
    /// been committed or rolled back, and the caller does not learn which.
    pub async fn commit_after(mut self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, Error> {
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        let stmt = self.client.send(sql, params, false).await?;
        self.end();
        let commit = self
            .client
            .conn
            .enqueue(Kind::Simple, |out| protocol::query(out, "COMMIT"))?;
        let rows = Wait { slot: stmt }.await;
        let done = Wait { slot: commit }.await;
        let rows = match rows? {
            Response::Rows(_, tag) => tag.map_or(0, |t| t.rows),
            _ => unreachable!("an execute slot ends with rows"),
        };
        committed(done?)?;
        Ok(rows)
    }

    /// Runs `statements` in the order written and commits, sending them and
    /// the `COMMIT` together: one round trip for all. With no statement
    /// before it, the whole transaction takes one round trip. The locks the
    /// statements take are held that much shorter, which is what lets more
    /// transactions through a busy row.
    ///
    /// ```no_run
    /// # async fn f(client: &mut giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// # let (id, status) = (1i64, "done");
    /// let tx = client.transaction().await?;
    /// let before = tx
    ///     .query_one("SELECT status FROM issues WHERE id = $1 FOR UPDATE", &[&id])
    ///     .await?;
    /// let old: &str = before.get("status")?;
    /// let [updated, entry] = tx
    ///     .commit_with([
    ///         ("UPDATE issues SET status = $2 WHERE id = $1", &[&id, &status]),
    ///         (
    ///             "INSERT INTO activity (issue, was, is_now) VALUES ($1, $2, $3) RETURNING id",
    ///             &[&id, &old, &status],
    ///         ),
    ///     ])
    ///     .await?;
    /// assert_eq!(updated.rows_affected(), 1);
    /// let entry: i64 = entry.rows()[0].get("id")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// If one fails, the transaction is rolled back and the error of the
    /// first that failed is returned. By the time the answers are here it is
    /// committed: run a statement whose answer decides whether to commit (an
    /// `UPDATE` that may find no row, say) before this call.
    ///
    /// A statement the connection runs for the first time is prepared when
    /// those before it have been sent, which takes a round trip for each such
    /// statement (every time if the statement cache is off). To send several
    /// statements together without committing, use `futures::join!`.
    ///
    /// Not cancel safe: if the future is dropped, the transaction may have
    /// been committed or rolled back, and the caller does not learn which.
    pub async fn commit_with<const N: usize>(
        mut self,
        statements: [(&str, &[&dyn ToSql]); N],
    ) -> Result<[Answer; N], Error> {
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        let mut slots = Vec::with_capacity(N);
        let mut failed = None;
        for (sql, params) in statements {
            match self.client.send(sql, params, false).await {
                Ok(slot) => slots.push(slot),
                // Dropping `self` rolls back what was sent.
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        let commit = if failed.is_some() {
            None
        } else if N == 0 {
            self.commit().await?;
            return Ok(std::array::from_fn(|_| unreachable!("no statements")));
        } else {
            // The last statement was sent just now, which fails in a
            // transaction that cannot be committed.
            self.end();
            let conn = &self.client.conn;
            Some(conn.enqueue(Kind::Simple, |out| protocol::query(out, "COMMIT"))?)
        };
        // One sent before the one that could not be may have failed too, and
        // then comes first.
        let mut answers = Vec::with_capacity(N);
        let mut first = None;
        for slot in slots {
            match (Wait { slot }).await {
                Ok(Response::Rows(set, tag)) => answers.push(Answer {
                    rows: set.into_rows(),
                    affected: tag.map_or(0, |t| t.rows),
                }),
                Ok(_) => unreachable!("an execute slot ends with rows"),
                Err(e) => first = first.or(Some(e)),
            }
        }
        let done = match commit {
            Some(slot) => Some((Wait { slot }).await),
            None => None,
        };
        if let Some(e) = first.or(failed) {
            return Err(e);
        }
        if let Some(done) = done {
            committed(done?)?;
        }
        let answers = <[Answer; N]>::try_from(answers);
        Ok(answers.unwrap_or_else(|_| unreachable!("an answer for each statement")))
    }

    /// Rolls the transaction back and waits for the server to confirm.
    ///
    /// Cancel safe: if the future is dropped, the transaction is rolled back
    /// all the same.
    pub async fn rollback(mut self) -> Result<(), Error> {
        self.end();
        self.client.batch_execute("ROLLBACK").await
    }

    /// The transaction ends here: what is sent next is outside it.
    fn end(&mut self) {
        self.done = true;
        self.client.conn.tx.set(Tx::None);
    }
}

/// Whether the answer to a `COMMIT` says that it committed: in a transaction
/// where a statement failed, the server rolls back and reports no error.
fn committed(answer: Response) -> Result<(), Error> {
    match answer {
        Response::Done(Some(tag)) if tag.rollback => Err(Error::with_sqlstate(
            "25P02",
            "the transaction was rolled back instead of committed, because a statement in it \
             failed earlier",
        )),
        _ => Ok(()),
    }
}

/// What a statement of [`Transaction::commit_with`] answered.
#[derive(Debug)]
pub struct Answer {
    rows: Vec<Row>,
    affected: u64,
}

impl Answer {
    /// The rows it returned: those of a `SELECT` or a `RETURNING`.
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The number of rows it inserted, updated or deleted (or returned, for a
    /// `SELECT`).
    pub fn rows_affected(&self) -> u64 {
        self.affected
    }
}

impl Deref for Transaction<'_> {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.client
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.client.roll_back();
        }
    }
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("client", &self.client)
            .finish()
    }
}

/// Asks the server to cancel what a connection is running.
///
/// It can be sent to another thread. The request goes over a new connection,
/// as the protocol requires; the statement being cancelled fails with SQLSTATE
/// `57014`. With several tasks sharing the connection, the statement running
/// when the request arrives is the one cancelled.
#[derive(Clone)]
pub struct CancelToken {
    /// Where to send the request; without the password, which it does not
    /// need.
    config: Config,
    key: Option<(i32, i32)>,
    /// Those the connection was opened under.
    grants: MadeUnder,
    /// Set for a token taken from a pooled connection: ended when the
    /// connection goes back to the pool.
    lease: Option<Arc<Lease>>,
}

/// A pooled connection's time with one task, shared with the cancel tokens
/// taken during it: whether it has ended, and how many cancel requests are
/// on their way.
#[derive(Default)]
pub(crate) struct Lease(AtomicU32);

impl Lease {
    /// Set once the connection has gone back to its pool.
    const ENDED: u32 = 1 << 31;

    /// Counts a cancel request on its way, unless the lease has ended.
    fn start_cancel(&self) -> bool {
        let mut v = self.0.load(Ordering::Acquire);
        while v & Self::ENDED == 0 {
            match self
                .0
                .compare_exchange_weak(v, v + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(now) => v = now,
            }
        }
        false
    }

    /// A cancel request that `start_cancel` counted got its answer.
    fn finish_cancel(&self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }

    fn is_ended(&self) -> bool {
        self.0.load(Ordering::Acquire) & Self::ENDED != 0
    }

    /// Ends the lease; returns whether a cancel request is still on its way
    /// (or was given up on the way, which counts the same).
    fn end(&self) -> bool {
        self.0.fetch_or(Self::ENDED, Ordering::AcqRel) & !Self::ENDED != 0
    }
}

impl CancelToken {
    /// Sends the cancel request. Success means the server received it, not
    /// that something was cancelled: the statement may have finished first.
    ///
    /// Fails with [`ErrorKind::Closed`], sending nothing, when the token was
    /// taken from a [`PooledClient`](crate::PooledClient) that has gone back
    /// to its pool since.
    ///
    /// Not cancel safe: if the future is dropped, the request may still reach
    /// the server and stop whatever the connection runs then.
    pub async fn cancel(&self) -> Result<(), Error> {
        let gone = || {
            Error::closed(
                "the connection this cancel token was taken from has gone back to its pool, \
                 where other tasks use it, so nothing was sent; take a new token from the next \
                 connection",
            )
        };
        if self.lease.as_ref().is_some_and(|lease| lease.is_ended()) {
            return Err(gone());
        }
        let key = self.key.ok_or_else(|| {
            Error::new(
                ErrorKind::Connect,
                "the server gave this connection no cancel key (a connection pooler may be in \
                 between), so it cannot be cancelled",
            )
        })?;
        let cancel = self.grants.run(connect::cancel(&self.config, key));
        let Some(lease) = &self.lease else {
            return cancel.await;
        };
        // Counted until the answer comes: a connection that goes back to the
        // pool meanwhile is closed rather than lent to a task whose
        // statement the request would stop. A request given up on the way
        // stays counted, for the same reason.
        if !lease.start_cancel() {
            return Err(gone());
        }
        let sent = cancel.await;
        lease.finish_cancel();
        sent
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("server", &self.config.target())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{is_stale, Gather, Tag, GATHER_MAX_BACKOFF, GATHER_MISSES, GATHER_SKIP};
    use crate::error::DbError;

    /// Runs one gather that brought `answers` answers.
    fn gather_once(g: &mut Gather, answered: &mut u64, answers: u64) {
        g.since = Some(*answered);
        *answered += answers;
        g.judge(*answered);
    }

    #[test]
    fn the_reader_gathers_only_while_two_answers_are_owed() {
        let mut g = Gather::default();
        assert!(!g.wanted(0));
        assert!(!g.wanted(1));
        assert!(g.wanted(2));
        assert!(g.wanted(64));
    }

    #[test]
    fn gathers_that_bring_one_answer_stop_gathering_for_longer_each_time() {
        let mut g = Gather::default();
        let mut answered = 0;
        for run in 0..=u32::from(GATHER_MAX_BACKOFF) + 1 {
            for _ in 0..GATHER_MISSES {
                assert!(g.wanted(8));
                gather_once(&mut g, &mut answered, 1);
            }
            let skip = GATHER_SKIP << run.min(u32::from(GATHER_MAX_BACKOFF));
            for _ in 0..skip {
                assert!(!g.wanted(8));
            }
            assert!(g.wanted(8), "gathers again after {skip} reads");
        }
        // A gather that pays ends the back-off: the next misses skip the
        // shortest stretch again.
        gather_once(&mut g, &mut answered, 3);
        for _ in 0..GATHER_MISSES {
            assert!(g.wanted(8));
            gather_once(&mut g, &mut answered, 0);
        }
        for _ in 0..GATHER_SKIP {
            assert!(!g.wanted(8));
        }
        assert!(g.wanted(8));
    }

    #[test]
    fn a_read_without_a_gather_is_not_judged() {
        let mut g = Gather::default();
        for answered in 0..100 {
            g.judge(answered);
        }
        assert_eq!((g.misses, g.skip), (0, 0));
    }

    fn db_error(fields: &[(u8, &str)]) -> DbError {
        let mut body = Vec::new();
        for (field, value) in fields {
            body.push(*field);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        DbError::parse(&body).unwrap()
    }

    #[test]
    fn a_stale_plan_is_recognised_in_any_language() {
        let german = db_error(&[
            (b'S', "FEHLER"),
            (b'V', "ERROR"),
            (b'C', "0A000"),
            (b'M', "gecachter Plan darf den Ergebnistyp nicht ändern"),
            (b'R', "RevalidateCachedQuery"),
        ]);
        assert!(is_stale(&german));
        assert_eq!(german.severity(), "ERROR");
        // A server that sends no routine, in English.
        let english = db_error(&[
            (b'C', "0A000"),
            (b'M', "cached plan must not change result type"),
        ]);
        assert!(is_stale(&english));
        // Another "feature not supported" error.
        let other = db_error(&[
            (b'C', "0A000"),
            (b'M', "nicht unterstützt"),
            (b'R', "transformSelectStmt"),
        ]);
        assert!(!is_stale(&other));
        assert!(is_stale(&db_error(&[(b'C', "26000"), (b'M', "x")])));
    }

    #[test]
    fn command_tags_give_row_counts() {
        assert_eq!(Tag::of("INSERT 0 5").rows, 5);
        assert_eq!(Tag::of("UPDATE 3").rows, 3);
        assert_eq!(Tag::of("SELECT 12").rows, 12);
        assert_eq!(Tag::of("CREATE TABLE").rows, 0);
        assert!(Tag::of("ROLLBACK").rollback && !Tag::of("COMMIT").rollback);
    }
}
