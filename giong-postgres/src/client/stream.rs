//! Rows streamed as they arrive (the `stream` feature): [`RowStream`].
//!
//! The statement is sent as for [`Client::query`], but its slot is marked
//! streaming: the reader hands its rows over in batches instead of keeping
//! them all for the outcome. Once the rows waiting for the stream's owner
//! take [`BUFFER`] bytes, the reader stops taking messages apart until the
//! owner takes them (or drops the stream), so a slow consumer holds the
//! server back instead of filling memory, as for `COPY ... TO STDOUT`.

use std::future::poll_fn;
use std::marker::PhantomData;
use std::rc::Rc;
use std::task::{Context, Poll};

use super::{abandon_tx, Client, Conn, Kind, Response, Slot, SlotInner, Transaction, Unsent};
use crate::error::{Error, ErrorKind};
use crate::row::{Column, Row, RowIter, RowsBuilder};
use crate::types::ToSql;

/// How many bytes of rows a stream keeps before the reader stops reading;
/// less in the tests and when fuzzing, so that the fake server's answers
/// make it stop.
pub(crate) const BUFFER: usize = if cfg!(any(test, fuzzing)) {
    4096
} else {
    256 * 1024
};

impl Client {
    /// Runs a statement and returns its rows one at a time, as they arrive,
    /// instead of all of them at the end: for results too large to hold, or
    /// to start on the first rows before the last are read. Built with the
    /// `stream` feature.
    ///
    /// ```no_run
    /// # async fn f(client: &mut giong_postgres::Client) -> Result<(), giong_postgres::Error> {
    /// let mut rows = client
    ///     .query_stream("SELECT id, email FROM users WHERE created_at > $1", &[&"2026-01-01"])
    ///     .await?;
    /// while let Some(row) = rows.next().await? {
    ///     let id: i64 = row.get("id")?;
    ///     let email: &str = row.get("email")?;
    /// }
    /// println!("{} rows", rows.rows_affected().unwrap_or(0));
    /// # Ok(()) }
    /// ```
    ///
    /// The client keeps at most about 256 KiB of rows that
    /// [`RowStream::next`] has not taken, and stops reading from the server
    /// until it takes some, so memory stays bounded however large the result.
    /// [`Config::max_result_size`](crate::Config::max_result_size) limits each
    /// row instead of the whole result. The
    /// [statement timeout](crate::Config::statement_timeout) covers the whole
    /// stream, slow reading included: a long one needs a longer timeout.
    ///
    /// It holds the client mutably until the stream is dropped, since the
    /// connection answers nothing else while the stream's rows come: another
    /// statement on it would wait for the stream, which would wait for the
    /// task. From a [`Pool`](crate::Pool), take a connection of the task's
    /// own: `pool.get().await?.query_stream(sql, params)`. Inside a
    /// [`Transaction`], use [`Transaction::query_stream`].
    ///
    /// Fails, before any row, with the errors of [`query`](Self::query) that
    /// come before the statement runs (a parameter that does not convert, a
    /// statement the server refuses); errors while it runs come from
    /// [`RowStream::next`].
    ///
    /// Not cancel safe, like [`query`](Self::query): if the future is
    /// dropped, the statement may still run, and its rows are thrown away.
    pub async fn query_stream(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<RowStream<'_>, Error> {
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "postgres");
        if params.len() > crate::protocol::MAX_PARAMS {
            return Err(Error::conversion(format!(
                "{} parameters were given; a statement can have at most {}",
                params.len(),
                crate::protocol::MAX_PARAMS
            )));
        }
        // A cached statement the schema changed under fails before running:
        // it is prepared again and sent once more, as `query` does.
        let mut retried = false;
        loop {
            let unsent = Unsent(&self.conn);
            let slot = self.send(sql, params, false).await;
            unsent.over();
            let slot = slot?;
            // Before the reader can see it: it runs only once this task
            // waits.
            slot.inner.borrow_mut().streaming = true;
            let mut stream = RowStream {
                _client: PhantomData,
                conn: self.conn.clone(),
                slot,
                rows: RowIter::default(),
                count: None,
                ended: false,
            };
            match poll_fn(|cx| stream.poll_started(cx)).await {
                Ok(()) => return Ok(stream),
                Err(e) => {
                    let stale = stream.slot.inner.borrow().retry;
                    if stale && !retried {
                        retried = true;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }
}

impl Transaction<'_> {
    /// Runs a statement inside the transaction and returns its rows one at
    /// a time; see [`Client::query_stream`]. Built with the `stream`
    /// feature.
    ///
    /// A stream dropped before its end, while the statement may still run,
    /// makes the transaction impossible to commit, as a statement given up
    /// does (see [`Transaction`]).
    ///
    /// Not cancel safe, like [`Client::query_stream`].
    pub async fn query_stream(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<RowStream<'_>, Error> {
        self.client.query_stream(sql, params).await
    }
}

/// The rows of a statement, as they arrive: started by
/// [`Client::query_stream`]. Read them with [`next`](Self::next) until it
/// returns `None`.
///
/// Dropping it before the end lets the statement run on: the rest of its rows
/// are read and thrown away, and the connection stays usable. To stop the
/// server sooner, cancel the statement first ([`Client::cancel_token`]).
pub struct RowStream<'a> {
    /// The client is held mutably: nothing else may be sent on it.
    _client: PhantomData<&'a mut Client>,
    conn: Rc<Conn>,
    slot: Rc<Slot>,
    /// The rows taken from the reader and not handed out yet.
    rows: RowIter,
    /// The row count of the command tag, at the end.
    count: Option<u64>,
    /// The outcome was taken: the end, or an error.
    ended: bool,
}

impl RowStream<'_> {
    /// The next row; `None` at the end, once the server has confirmed that
    /// the statement finished.
    ///
    /// Fails with the server's error when the statement failed while it ran
    /// (a cancel, the statement timeout, a division by zero in row 10 000),
    /// with [`ErrorKind::TooLarge`] when one row is larger than
    /// [`Config::max_result_size`](crate::Config::max_result_size), and with
    /// [`ErrorKind::Closed`] when the connection broke; the rows returned
    /// before then are only part of the result. After the end or an error,
    /// it returns `None`.
    ///
    /// Cancel safe: no row is lost if the future is dropped.
    #[allow(clippy::should_implement_trait)]
    pub async fn next(&mut self) -> Result<Option<Row>, Error> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Row>, Error>> {
        if let Some(row) = self.rows.next() {
            return Poll::Ready(Ok(Some(row)));
        }
        if self.ended {
            return Poll::Ready(Ok(None));
        }
        let mut inner = self.slot.inner.borrow_mut();
        if inner.rows.rows() > 0 {
            let rows = std::mem::take(&mut inner.rows);
            drop(inner);
            self.rows = rows.finish(self.columns_rc()).into_iter();
            self.conn.resume_reader();
            return Poll::Ready(Ok(self.rows.next()));
        }
        match inner.outcome.take() {
            Some(Ok(Response::Rows(set, tag))) => {
                self.ended = true;
                self.count = Some(tag.map_or(0, |t| t.rows));
                self.rows = set.into_iter();
                Poll::Ready(Ok(self.rows.next()))
            }
            Some(Ok(_)) => unreachable!("an execute slot ends with rows"),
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

    /// Ready once the statement is running (the server confirmed its
    /// parameters), has rows, or ended; with its error if it failed before
    /// running.
    fn poll_started(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let mut inner = self.slot.inner.borrow_mut();
        if inner.bound || inner.rows.rows() > 0 {
            return Poll::Ready(Ok(()));
        }
        match &inner.outcome {
            // Ended at once, rows and all: `next` hands them out.
            Some(Ok(_)) => Poll::Ready(Ok(())),
            Some(Err(_)) => {
                self.ended = true;
                match inner.outcome.take() {
                    Some(Err(e)) => Poll::Ready(Err(e)),
                    _ => unreachable!("checked above"),
                }
            }
            None => {
                inner.wakers.register(cx.waker());
                Poll::Pending
            }
        }
    }

    fn columns_rc(&self) -> Rc<[Column]> {
        match &self.slot.kind {
            Kind::Execute { stmt } => stmt.columns.clone(),
            _ => unreachable!("a stream is an execute slot"),
        }
    }

    /// The columns of the rows.
    pub fn columns(&self) -> &[Column] {
        match &self.slot.kind {
            Kind::Execute { stmt } => &stmt.columns,
            _ => unreachable!("a stream is an execute slot"),
        }
    }

    /// How many rows the statement returned, or inserted, updated or
    /// deleted (`INSERT ... RETURNING`), as the server counted them, once
    /// [`next`](Self::next) has returned `None`.
    pub fn rows_affected(&self) -> Option<u64> {
        self.count
    }
}

impl Drop for RowStream<'_> {
    fn drop(&mut self) {
        let known = {
            let mut inner = self.slot.inner.borrow_mut();
            inner.abandoned = true;
            inner.rows = RowsBuilder::default();
            self.ended || inner.outcome.is_some()
        };
        // A statement that writes (`DELETE ... RETURNING`) given up inside a
        // transaction must not be committed unseen.
        if !known && self.slot.in_tx.is_some() {
            abandon_tx(&self.slot);
        }
        self.conn.resume_reader();
    }
}

impl std::fmt::Debug for RowStream<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowStream")
            .field("columns", &self.columns().len())
            .field("rows_affected", &self.count)
            .finish_non_exhaustive()
    }
}

impl Conn {
    /// A row of a streaming statement: kept for its [`RowStream`], and the
    /// reader stops once enough wait.
    #[cold]
    #[inline(never)]
    pub(super) fn stream_row(
        &self,
        inner: &mut SlotInner,
        body: &[u8],
        columns: usize,
    ) -> Result<(), Error> {
        let limit = self.config.max_result_size;
        if body.len() + columns * 8 > limit {
            row_too_large(inner, body.len(), limit);
            return crate::protocol::data_row(body, columns, |_| {});
        }
        let first = inner.rows.rows() == 0;
        // The limit is of one row: the rows already kept do not count.
        let room = inner.rows.bytes() + limit;
        inner.rows.push(body, columns, room)?;
        if inner.rows.bytes() >= BUFFER {
            self.paused.set(true);
        }
        if first {
            inner.wakers.wake_all();
        }
        Ok(())
    }
}

/// A row of a streaming statement larger than the limit: the statement
/// fails with [`ErrorKind::TooLarge`] once the rows before it are taken.
#[cold]
pub(super) fn row_too_large(inner: &mut SlotInner, len: usize, limit: usize) {
    if inner.error.is_none() {
        inner.error = Some(Error::new(
            ErrorKind::TooLarge,
            format!(
                "a row of the result was {len} bytes, more than max_result_size ({limit} \
                 bytes) allows for one row, so the rest of the result was thrown away; leave \
                 the large columns out, or raise Config::max_result_size"
            ),
        ));
    }
}

/// Whether the reader may take in more rows for the request whose state is
/// `inner`: it is not streaming, its stream took the rows or was dropped.
pub(super) fn has_room(inner: &SlotInner) -> bool {
    !inner.streaming || inner.abandoned || inner.rows.bytes() < BUFFER
}
