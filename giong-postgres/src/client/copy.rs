//! `COPY ... FROM STDIN` and `COPY ... TO STDOUT` (the `copy` feature): bulk
//! data streamed to and from the server, without a statement per row.
//!
//! A copy is sent as a simple query. For `FROM STDIN`, the server then reads
//! `CopyData` messages until `CopyDone` (or `CopyFail`), and any other
//! message in between would end the copy with an error: so [`CopyIn`] holds
//! the client mutably, and waits for whatever was in flight before it to be
//! answered, so that nothing but its data is written until it ends. For
//! `TO STDOUT`, the server sends `CopyData` messages, which the reader puts
//! in a buffer for [`CopyOut::chunk`]; when the buffer is full, the reader
//! stops reading until some is taken, so a slow consumer holds the server
//! back instead of filling memory.

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Context, Poll};

use super::{abandon_tx, Client, Conn, Kind, Response, Slot, SlotInner, Transaction, Wait};
use crate::error::{Error, ErrorKind};
use crate::protocol::{self, Backend};

/// How many bytes of data a copy keeps in memory, each way: what
/// [`CopyIn::send`] puts in front of the writer before it waits for the
/// socket (the writer may be writing as much again), and what the reader
/// keeps for [`CopyOut::chunk`] before it stops reading.
pub(crate) const BUFFER: usize = 256 * 1024;

/// What `CopyFail` tells the server when a [`CopyIn`] is dropped unfinished.
const GIVEN_UP: &str =
    "the client gave the COPY up before finishing it (giong-postgres: the CopyIn was dropped)";

/// The two directions of a copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    /// `COPY ... FROM STDIN`: the client sends the data.
    In,
    /// `COPY ... TO STDOUT`: the server sends it.
    Out,
}

/// What a copy's request and its reader share.
pub(crate) struct CopyState {
    direction: Direction,
    /// The server's `CopyInResponse` or `CopyOutResponse` came: the data is
    /// binary, and has this many columns.
    started: Cell<Option<(bool, u16)>>,
    /// `COPY ... TO STDOUT` data received and not taken yet.
    data: RefCell<Vec<u8>>,
    /// The [`CopyOut`] was dropped: the rest of the data is thrown away.
    gone: Cell<bool>,
}

impl CopyState {
    fn new(direction: Direction) -> Rc<Self> {
        Rc::new(Self {
            direction,
            started: Cell::new(None),
            data: RefCell::new(Vec::new()),
            gone: Cell::new(false),
        })
    }
}

/// Refuses, before anything is sent, SQL that is not one copy in the
/// direction asked for.
fn check(sql: &str, direction: Direction) -> Result<(), Error> {
    if crate::pool::copy_kind(sql) == Some(direction == Direction::In) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Statement,
        match direction {
            Direction::In => {
                "copy_in runs one COPY ... FROM STDIN statement and nothing else, and this SQL \
                 is not that; nothing was sent. Write it as COPY table [(columns)] FROM STDIN \
                 [WITH (...)]; to read data out, use copy_out with COPY ... TO STDOUT"
            }
            Direction::Out => {
                "copy_out runs one COPY ... TO STDOUT statement and nothing else, and this SQL \
                 is not that; nothing was sent. Write it as COPY table [(columns)] TO STDOUT or \
                 COPY (query) TO STDOUT [WITH (...)]; to load data, use copy_in with COPY ... \
                 FROM STDIN"
            }
        },
    ))
}

/// The error for a copy whose statement finished without starting it.
#[cold]
fn not_started(direction: Direction) -> Error {
    Error::new(
        ErrorKind::Protocol,
        match direction {
            Direction::In => "the server ran the statement without starting COPY FROM STDIN",
            Direction::Out => "the server ran the statement without starting COPY TO STDOUT",
        },
    )
}

/// Waits for the server to start the copy of `slot`: `Ok` once it did, the
/// statement's error if it failed first.
fn poll_started(slot: &Slot, state: &CopyState, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    if state.started.get().is_some() {
        return Poll::Ready(Ok(()));
    }
    let mut inner = slot.inner.borrow_mut();
    match inner.outcome.take() {
        Some(Err(e)) => Poll::Ready(Err(e)),
        Some(Ok(_)) => Poll::Ready(Err(not_started(state.direction))),
        None => {
            inner.wakers.register(cx.waker());
            Poll::Pending
        }
    }
}

/// The error that ended the copy of `inner`, if the server ended it.
fn ended(inner: &SlotInner) -> Option<Error> {
    match (&inner.error, &inner.outcome) {
        (Some(e), _) | (None, Some(Err(e))) => Some(e.clone()),
        (None, Some(Ok(_))) => Some(Error::new(
            ErrorKind::Protocol,
            "the server ended COPY FROM STDIN before the client finished sending its data",
        )),
        (None, None) => None,
    }
}

impl Client {
    /// Starts `COPY ... FROM STDIN`: the data, sent with [`CopyIn::send`],
    /// goes into a table without a statement per row, the fastest way to
    /// load many rows. [`CopyIn::finish`] ends it and says how many rows
    /// were copied. Built with the `copy` feature.
    ///
    /// ```no_run
    /// # async fn f(client: &mut giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// let mut copy = client
    ///     .copy_in("COPY users (id, email) FROM STDIN WITH (FORMAT csv)")
    ///     .await?;
    /// copy.send(b"1,ada@example.com\n2,alan@example.com\n").await?;
    /// let rows = copy.finish().await?;
    /// assert_eq!(rows, 2);
    /// # Ok(()) }
    /// ```
    ///
    /// The data is in the format the statement names (text by default, CSV,
    /// or binary, see PostgreSQL's `COPY` page), as bytes: rows may be split
    /// across calls to `send` anywhere. The server checks it, and a bad row
    /// fails the copy with [`ErrorKind::Db`], which names the line; nothing
    /// is copied then. Dropping the [`CopyIn`] without `finish` fails the
    /// copy too, and the connection stays usable. Inside a
    /// [`Transaction`], use [`Transaction::copy_in`].
    ///
    /// It holds the connection mutably while the data streams, since any
    /// other statement sent meanwhile would end the copy; it first waits for
    /// the statements already in flight to be answered. From a
    /// [`Pool`](crate::Pool), take a connection of the task's own:
    /// `pool.get().await?.copy_in(sql)`. The
    /// [statement timeout](crate::Config::statement_timeout) covers the
    /// whole copy, so a long one needs a longer timeout (`SET
    /// statement_timeout` on a connection from `get`, or `SET LOCAL` in a
    /// transaction).
    ///
    /// Fails with [`ErrorKind::Statement`], sending nothing, when `sql` is
    /// not one `COPY ... FROM STDIN` statement, and with [`ErrorKind::Db`]
    /// when the server refuses it (no such table, say).
    ///
    /// Cancel safe: if the future is dropped, the copy is failed before any
    /// data is copied, and the connection stays usable.
    pub async fn copy_in(&mut self, sql: &str) -> Result<CopyIn<'_>, Error> {
        check(sql, Direction::In)?;
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        // A statement in flight could still make the reader write (a
        // statement cache eviction's Close), which would end the copy.
        poll_fn(|cx| self.conn.poll_idle(cx)).await;
        let state = CopyState::new(Direction::In);
        let slot = self
            .conn
            .enqueue(Kind::Copy(state.clone()), |out| protocol::query(out, sql))?;
        // It exists before the wait: dropped there, it fails the copy.
        let mut copy = CopyIn {
            client: self,
            slot,
            state,
            open: None,
            done: false,
        };
        let started = poll_fn(|cx| poll_started(&copy.slot, &copy.state, cx)).await;
        if let Err(e) = started {
            // The server answered the statement: there is no copy to fail.
            copy.done = true;
            return Err(e);
        }
        Ok(copy)
    }

    /// Starts `COPY ... TO STDOUT`: the rows of a table or of a query come
    /// back as one stream of bytes, in the format the statement names (text
    /// by default, CSV, or binary), read with [`CopyOut::chunk`]. Built with
    /// the `copy` feature.
    ///
    /// ```no_run
    /// # async fn f(client: &giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// let mut copy = client
    ///     .copy_out("COPY (SELECT id, email FROM users) TO STDOUT WITH (FORMAT csv)")
    ///     .await?;
    /// let mut csv = Vec::new();
    /// while let Some(chunk) = copy.chunk().await? {
    ///     csv.extend_from_slice(&chunk);
    /// }
    /// println!("{} rows", copy.rows().unwrap_or(0));
    /// # Ok(()) }
    /// ```
    ///
    /// Unlike [`query`](Self::query), the result is not held in memory
    /// whole, nor limited by
    /// [`Config::max_result_size`](crate::Config::max_result_size), which
    /// limits each row instead: the client keeps at most 256 KiB of it, and
    /// stops reading from the server until `chunk` takes some. Statements
    /// other tasks send on the connection meanwhile are answered after the
    /// copy, so they wait for it, and for a slow reader of it. The
    /// [statement timeout](crate::Config::statement_timeout) covers the
    /// whole copy, slow reading included.
    ///
    /// Fails with [`ErrorKind::Statement`], sending nothing, when `sql` is
    /// not one `COPY ... TO STDOUT` statement, and with [`ErrorKind::Db`]
    /// when the server refuses it.
    ///
    /// Not cancel safe: if the future is dropped, the statement still runs;
    /// its output is read and thrown away, and the connection stays usable.
    pub async fn copy_out(&self, sql: &str) -> Result<CopyOut, Error> {
        check(sql, Direction::Out)?;
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        let state = CopyState::new(Direction::Out);
        let slot = self
            .conn
            .enqueue(Kind::Copy(state.clone()), |out| protocol::query(out, sql))?;
        let mut copy = CopyOut {
            conn: self.conn.clone(),
            slot,
            state,
            rows: None,
            ended: false,
        };
        let started = poll_fn(|cx| poll_started(&copy.slot, &copy.state, cx)).await;
        if let Err(e) = started {
            copy.ended = true;
            return Err(e);
        }
        Ok(copy)
    }
}

impl Transaction<'_> {
    /// Starts `COPY ... FROM STDIN` inside the transaction; see
    /// [`Client::copy_in`]. The rows are committed with the transaction. A
    /// copy that fails, or is dropped unfinished, fails the transaction:
    /// [`commit`](Self::commit) then reports the rollback. Built with the
    /// `copy` feature.
    ///
    /// Cancel safe, like [`Client::copy_in`].
    pub async fn copy_in(&mut self, sql: &str) -> Result<CopyIn<'_>, Error> {
        self.client.copy_in(sql).await
    }
}

/// A `COPY ... FROM STDIN` in progress, started by [`Client::copy_in`]:
/// [`send`](Self::send) the data, then [`finish`](Self::finish).
///
/// Dropping it without `finish` fails the copy (the server copies nothing,
/// and inside a transaction, the transaction fails); the connection stays
/// usable.
pub struct CopyIn<'a> {
    client: &'a mut Client,
    slot: Rc<Slot>,
    state: Rc<CopyState>,
    /// The last `CopyData` message written to `out`: where it starts and
    /// ends, so that data sent next joins it while the writer has not taken
    /// it yet.
    open: Option<(usize, usize)>,
    /// Nothing is left to end: finished, or the server ended it.
    done: bool,
}

impl CopyIn<'_> {
    /// Sends `data`, the next bytes of the copy's data stream, all of them.
    ///
    /// The bytes are buffered and written in large pieces; when 256 KiB
    /// wait to be written, it waits for the socket, so memory stays bounded
    /// however much is sent and however fast. Rows may be split across
    /// calls anywhere.
    ///
    /// Fails with the server's error when the server ended the copy (a row
    /// it could not read, a cancel, the statement timeout): stop sending and
    /// drop this. Fails with [`ErrorKind::Closed`] when the connection broke.
    ///
    /// Cancel safe: what was taken before the future was dropped is sent;
    /// the copy can go on, or be dropped.
    pub async fn send(&mut self, mut data: &[u8]) -> Result<(), Error> {
        while !data.is_empty() {
            poll_fn(|cx| self.poll_room(cx)).await?;
            let mut st = self.client.conn.state.borrow_mut();
            let room = BUFFER - st.out.len();
            let (piece, rest) = data.split_at(data.len().min(room));
            // `out` holds less than BUFFER bytes, so a message's length fits
            // its field.
            let start = match self.open {
                // The writer has not taken it yet: it grows.
                Some((start, end)) if end == st.out.len() => {
                    st.out.extend_from_slice(piece);
                    let len = (st.out.len() - start - 1) as i32;
                    st.out[start + 1..start + 5].copy_from_slice(&len.to_be_bytes());
                    start
                }
                _ => {
                    let start = st.out.len();
                    st.out.push(b'd');
                    st.out
                        .extend_from_slice(&((piece.len() + 4) as i32).to_be_bytes());
                    st.out.extend_from_slice(piece);
                    start
                }
            };
            self.open = Some((start, st.out.len()));
            if let Some(w) = st.writer.take() {
                w.wake();
            }
            data = rest;
        }
        Ok(())
    }

    /// Ready once `out` has room for more data, or with the error that
    /// ended the copy.
    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        if let Some(e) = ended(&self.slot.inner.borrow()) {
            self.done = true;
            return Poll::Ready(Err(e));
        }
        let conn = &self.client.conn;
        let st = conn.state.borrow();
        if let Some(e) = &st.broken {
            self.done = true;
            return Poll::Ready(Err(e.clone()));
        }
        if st.out.len() < BUFFER {
            return Poll::Ready(Ok(()));
        }
        // Woken when the writer takes `out`, or when the server ends the
        // copy.
        conn.copy_room.set(Some(cx.waker().clone()));
        self.slot.inner.borrow_mut().wakers.register(cx.waker());
        Poll::Pending
    }

    /// Whether the data is in PostgreSQL's binary copy format (`FORMAT
    /// binary`), as the server announced; text or CSV otherwise.
    pub fn is_binary(&self) -> bool {
        self.state.started.get().is_some_and(|(binary, _)| binary)
    }

    /// How many columns each row of the data has, as the server announced.
    pub fn columns(&self) -> usize {
        self.state
            .started
            .get()
            .map_or(0, |(_, columns)| usize::from(columns))
    }

    /// Ends the data, and waits for the server to copy it. Returns how many
    /// rows were copied.
    ///
    /// Fails with the server's error when it could not copy the data (a bad
    /// row, a constraint): then nothing was copied.
    ///
    /// Not cancel safe: if the future is dropped, the rows may have been
    /// copied, and the caller does not learn whether; inside a
    /// [`Transaction`], the transaction can no longer be committed (see
    /// there).
    pub async fn finish(mut self) -> Result<u64, Error> {
        self.done = true;
        if ended(&self.slot.inner.borrow()).is_none() {
            let mut st = self.client.conn.state.borrow_mut();
            if st.broken.is_none() {
                protocol::copy_done(&mut st.out);
                if let Some(w) = st.writer.take() {
                    w.wake();
                }
            }
        }
        let slot = self.slot.clone();
        match (Wait { slot }).await? {
            Response::Done(tag) => Ok(tag.map_or(0, |t| t.rows)),
            _ => unreachable!("a copy ends with its command tag"),
        }
    }
}

impl Drop for CopyIn<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let ended = ended(&self.slot.inner.borrow()).is_some();
        self.slot.inner.borrow_mut().abandoned = true;
        if ended {
            return;
        }
        // Written before anything else can be: the server leaves copy mode
        // with an error, and copies nothing.
        let mut st = self.client.conn.state.borrow_mut();
        if st.broken.is_none() {
            let failed = protocol::copy_fail(&mut st.out, GIVEN_UP);
            debug_assert!(failed.is_ok(), "a constant reason encodes");
            if let Some(w) = st.writer.take() {
                w.wake();
            }
        }
    }
}

impl std::fmt::Debug for CopyIn<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopyIn")
            .field("binary", &self.is_binary())
            .field("columns", &self.columns())
            .finish_non_exhaustive()
    }
}

/// A `COPY ... TO STDOUT` in progress, started by [`Client::copy_out`]: read
/// its data with [`chunk`](Self::chunk) until it returns `None`.
///
/// Dropping it before the end lets the statement run on: the rest of its
/// output is read and thrown away, and the connection stays usable. To stop
/// the server sooner, cancel the statement first
/// ([`Client::cancel_token`]).
pub struct CopyOut {
    conn: Rc<Conn>,
    slot: Rc<Slot>,
    state: Rc<CopyState>,
    rows: Option<u64>,
    /// `chunk` returned the end, or an error.
    ended: bool,
}

impl CopyOut {
    /// The next bytes of the copy's data stream, as many as have arrived
    /// (at most about 256 KiB); `None` at the end, once the server has
    /// confirmed the copy. Pieces do not follow row boundaries; joined, they
    /// are the whole stream.
    ///
    /// Fails with the server's error when the copy failed (a cancel, the
    /// statement timeout), with [`ErrorKind::TooLarge`] when one row is
    /// larger than [`Config::max_result_size`](crate::Config::max_result_size),
    /// and with [`ErrorKind::Closed`] when the connection broke; the bytes
    /// returned before then are only part of the data. After the end or an
    /// error, it returns `None`.
    ///
    /// Cancel safe: no data is lost if the future is dropped.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if self.ended {
            return Ok(None);
        }
        poll_fn(|cx| self.poll_chunk(cx)).await
    }

    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Vec<u8>>, Error>> {
        {
            let mut data = self.state.data.borrow_mut();
            if !data.is_empty() {
                let next = Vec::with_capacity(data.len().min(BUFFER));
                let chunk = std::mem::replace(&mut *data, next);
                drop(data);
                self.conn.copy_resume();
                return Poll::Ready(Ok(Some(chunk)));
            }
        }
        let mut inner = self.slot.inner.borrow_mut();
        if let Some(e) = inner.error.clone() {
            self.ended = true;
            return Poll::Ready(Err(e));
        }
        match inner.outcome.take() {
            Some(Ok(Response::Done(tag))) => {
                self.ended = true;
                self.rows = Some(tag.map_or(0, |t| t.rows));
                Poll::Ready(Ok(None))
            }
            Some(Ok(_)) => unreachable!("a copy ends with its command tag"),
            Some(Err(e)) => {
                self.ended = true;
                Poll::Ready(Err(e))
            }
            None => {
                inner.wakers.register(cx.waker());
                Poll::Pending
            }
        }
    }

    /// How many rows were copied, once [`chunk`](Self::chunk) has returned
    /// `None`.
    pub fn rows(&self) -> Option<u64> {
        self.rows
    }

    /// Whether the data is in PostgreSQL's binary copy format (`FORMAT
    /// binary`), as the server announced; text or CSV otherwise.
    pub fn is_binary(&self) -> bool {
        self.state.started.get().is_some_and(|(binary, _)| binary)
    }

    /// How many columns each row of the data has, as the server announced.
    pub fn columns(&self) -> usize {
        self.state
            .started
            .get()
            .map_or(0, |(_, columns)| usize::from(columns))
    }
}

impl Drop for CopyOut {
    fn drop(&mut self) {
        self.state.gone.set(true);
        *self.state.data.borrow_mut() = Vec::new();
        let known = {
            let mut inner = self.slot.inner.borrow_mut();
            inner.abandoned = true;
            self.ended || inner.outcome.is_some()
        };
        // `COPY (DELETE ... RETURNING ...) TO STDOUT` writes: given up inside
        // a transaction, it must not be committed unseen.
        if !known && self.slot.in_tx.is_some() {
            abandon_tx(&self.slot);
        }
        self.conn.copy_resume();
    }
}

impl std::fmt::Debug for CopyOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopyOut")
            .field("binary", &self.is_binary())
            .field("columns", &self.columns())
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

impl Conn {
    /// Ready once nothing is in flight on the connection, or it broke.
    fn poll_idle(&self, cx: &mut Context<'_>) -> Poll<()> {
        {
            let st = self.state.borrow();
            if st.broken.is_some() || (st.queue.is_empty() && st.held.is_empty()) {
                return Poll::Ready(());
            }
        }
        let mut wakers = self.idle_wakers.borrow_mut();
        if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
            wakers.push(cx.waker().clone());
        }
        Poll::Pending
    }

    /// A message of a copy (`CopyInResponse`, `CopyOutResponse`, `CopyData`,
    /// `CopyDone`, `CopyBothResponse`) for `slot`, the request at the front.
    #[cold]
    #[inline(never)]
    pub(super) fn copy_message(
        &self,
        slot: &Slot,
        inner: &mut SlotInner,
        msg: Backend<'_>,
    ) -> Result<(), Error> {
        let state = match &slot.kind {
            Kind::Copy(state) => Some(state),
            _ => None,
        };
        let copying = |direction| state.filter(|s| s.direction == direction);
        match msg {
            Backend::CopyInResponse(body) => match copying(Direction::In) {
                Some(state) => {
                    state.started.set(Some(protocol::copy_response(body)?));
                    inner.wakers.wake_all();
                    Ok(())
                }
                // The server waits for data nobody will send.
                None => Err(Error::closed(
                    "the statement started COPY FROM STDIN, whose data only Client::copy_in can \
                     send; the connection was closed",
                )),
            },
            Backend::CopyBothResponse => Err(Error::closed(
                "the statement started replication, which giong-postgres does not support; the \
                 connection was closed",
            )),
            Backend::CopyOutResponse(body) => {
                let format = protocol::copy_response(body)?;
                match copying(Direction::Out) {
                    Some(state) => {
                        state.started.set(Some(format));
                        inner.wakers.wake_all();
                    }
                    None => not_read_here(inner),
                }
                Ok(())
            }
            Backend::CopyData(body) => {
                match copying(Direction::Out) {
                    Some(state) if state.started.get().is_some() => {
                        if !state.gone.get() && inner.error.is_none() {
                            let mut data = state.data.borrow_mut();
                            let first = data.is_empty();
                            data.extend_from_slice(body);
                            if data.len() >= BUFFER {
                                self.copy_paused.set(true);
                            }
                            drop(data);
                            if first {
                                inner.wakers.wake_all();
                            }
                        }
                    }
                    _ => not_read_here(inner),
                }
                Ok(())
            }
            Backend::CopyDone => Ok(()),
            _ => unreachable!("only the messages of a copy come here"),
        }
    }

    /// A `CopyData` message larger than the limit was skipped: the copy at
    /// the front fails with [`ErrorKind::TooLarge`].
    #[cold]
    #[inline(never)]
    pub(super) fn copy_too_large(&self, len: usize) -> Result<(), Error> {
        let slot = self.front()?;
        if !matches!(slot.kind, Kind::Copy(_)) {
            return Ok(());
        }
        let mut inner = slot.inner.borrow_mut();
        if inner.error.is_none() {
            inner.error = Some(Error::new(
                ErrorKind::TooLarge,
                format!(
                    "a row of the COPY output was a {len}-byte message, more than \
                     max_result_size allows, so the output was thrown away; raise \
                     Config::max_result_size, or leave the large columns out"
                ),
            ));
            inner.wakers.wake_all();
        }
        Ok(())
    }

    /// Wakes the reader if it stopped for a [`CopyOut`] whose owner took
    /// data or dropped it.
    fn copy_resume(&self) {
        if self.copy_paused.get() {
            if let Some(w) = self.copy_reader.take() {
                w.wake();
            }
        }
    }

    /// Wakes whoever waits on a copy when the connection fails.
    pub(super) fn wake_copy(&self) {
        if let Some(w) = self.copy_room.take() {
            w.wake();
        }
        if let Some(w) = self.copy_reader.take() {
            w.wake();
        }
    }

    /// Waits, in the reader, until the [`CopyOut`] at the front has room for
    /// more data (its owner took some, or dropped it), or the connection
    /// broke.
    pub(super) async fn copy_wait_for_room(&self) {
        poll_fn(|cx| {
            if self.copy_has_room() {
                self.copy_paused.set(false);
                return Poll::Ready(());
            }
            self.copy_reader.set(Some(cx.waker().clone()));
            Poll::Pending
        })
        .await;
    }

    fn copy_has_room(&self) -> bool {
        let st = self.state.borrow();
        if st.broken.is_some() {
            return true;
        }
        match st.queue.front().map(|slot| &slot.kind) {
            Some(Kind::Copy(state)) => state.gone.get() || state.data.borrow().len() < BUFFER,
            _ => true,
        }
    }
}

/// `COPY ... TO STDOUT` output for a statement not run by
/// [`Client::copy_out`]: it is thrown away, and the statement fails.
fn not_read_here(inner: &mut SlotInner) {
    if inner.error.is_none() {
        inner.error = Some(Error::new(
            ErrorKind::Statement,
            "the statement ran COPY ... TO STDOUT, whose output only Client::copy_out reads; it \
             was thrown away",
        ));
    }
}
