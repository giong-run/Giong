//! Rows streamed as they arrive (the `stream` feature): [`RowStream`].
//!
//! The statement is executed as for [`Client::query`], but its slot is
//! marked streaming: the reader hands its rows over in batches instead of
//! keeping them all for the outcome. Once the rows waiting for the stream's
//! owner take [`BUFFER`] bytes, the reader stops taking packets apart until
//! the owner takes them (or drops the stream), so a slow consumer holds the
//! server back instead of filling memory.

use std::future::poll_fn;
use std::marker::PhantomData;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll};

use super::{Client, Conn, Kind, Response, Slot, SlotInner, Transaction, Tx};
use crate::error::{Error, ErrorKind};
use crate::row::{binary_row, Column, Row, RowIter, RowsBuilder};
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
    /// # async fn f(client: &mut giong_mysql::Client) -> Result<(), giong_mysql::Error> {
    /// let mut rows = client
    ///     .query_stream("SELECT id, email FROM users WHERE created_at > ?", &[&"2026-01-01"])
    ///     .await?;
    /// while let Some(row) = rows.next().await? {
    ///     let id: u64 = row.get("id")?;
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
    /// row instead of the whole result. The server keeps the statement open
    /// while the client reads slowly: its
    /// [statement timeout](crate::Config::statement_timeout) covers the whole
    /// stream, and the server's `net_write_timeout` (60 seconds by default)
    /// ends the connection when no row is taken for that long.
    ///
    /// It holds the client mutably until the stream is dropped, since the
    /// connection answers nothing else while the stream's rows come: another
    /// statement on it would wait for the stream, which would wait for the
    /// task. From a [`Pool`](crate::Pool), take a connection of the task's
    /// own: `pool.get().await?.query_stream(sql, params)`. Inside a
    /// [`Transaction`], use [`Transaction::query_stream`]. A stored procedure
    /// streams its first result set; the others are read and thrown away.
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
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "mysql");
        let stmt = self.ready(sql, params).await?;
        let slot = self.conn.enqueue(
            Kind::Execute {
                stmt: stmt.clone(),
                keep_rows: true,
                every_set: false,
            },
            |out| super::encode_execute(out, stmt.id, params),
        )?;
        drop(stmt);
        // Before the reader can see it: it runs only once this task waits.
        slot.inner.borrow_mut().streaming = true;
        let mut stream = RowStream {
            _client: PhantomData,
            conn: self.conn.clone(),
            slot,
            columns: Rc::from(Vec::new()),
            rows: RowIter::default(),
            count: None,
            ended: false,
        };
        poll_fn(|cx| stream.poll_started(cx)).await?;
        Ok(stream)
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
    columns: Rc<[Column]>,
    /// The rows taken from the reader and not handed out yet.
    rows: RowIter,
    /// The rows returned, or changed, at the end.
    count: Option<u64>,
    /// The outcome was taken: the end, or an error.
    ended: bool,
}

impl RowStream<'_> {
    /// The next row; `None` at the end, once the server has confirmed that
    /// the statement finished.
    ///
    /// Fails with the server's error when the statement failed while it ran
    /// (`KILL QUERY`, the statement timeout, a division by zero in row
    /// 10 000 under a strict `sql_mode`), with [`ErrorKind::TooLarge`] when
    /// one row is larger than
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
        if !inner.rows.is_empty() {
            let rows = std::mem::take(&mut inner.rows);
            drop(inner);
            self.rows = rows.finish(self.columns.clone()).into_iter();
            self.conn.resume_reader();
            return Poll::Ready(Ok(self.rows.next()));
        }
        match inner.outcome.take() {
            Some(Ok(Response::Rows(set, ok, rows))) => {
                self.ended = true;
                self.count = Some(if rows > 0 { rows } else { ok.affected_rows });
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

    /// Ready once the statement's columns are known, it has rows, or it
    /// ended; with its error if it failed before giving any row.
    fn poll_started(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let mut inner = self.slot.inner.borrow_mut();
        if let Some(columns) = &inner.result_columns {
            self.columns = columns.clone();
            return Poll::Ready(Ok(()));
        }
        match &inner.outcome {
            // Ended at once, rows and all: `next` hands them out.
            Some(Ok(Response::Rows(set, ..))) => {
                self.columns = set.columns().clone();
                Poll::Ready(Ok(()))
            }
            Some(Ok(_)) => unreachable!("an execute slot ends with rows"),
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

    /// The columns of the rows; none for a statement that returns no rows.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// How many rows the statement returned, or for one that returns none,
    /// inserted, updated or deleted, once [`next`](Self::next) has returned
    /// `None`.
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
        // A statement given up inside a transaction may still run: the
        // transaction must not commit it unseen.
        if !known {
            if let Some(conn) = self.slot.in_tx.as_ref().and_then(Weak::upgrade) {
                if matches!(conn.tx.get(), Tx::Open | Tx::Uncertain) {
                    conn.tx.set(Tx::Abandoned);
                }
            }
        }
        self.conn.resume_reader();
    }
}

impl std::fmt::Debug for RowStream<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowStream")
            .field("columns", &self.columns.len())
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
        payload: &[u8],
        columns: &[Column],
    ) -> Result<(), Error> {
        let limit = self.config.max_result_size;
        if payload.len() + columns.len() * 8 > limit {
            row_too_large(inner, limit);
            return binary_row(payload, columns, |_| {});
        }
        let first = inner.rows.is_empty();
        // The limit is of one row: the rows already kept do not count.
        let room = inner.rows.bytes() + limit;
        inner.rows.push(payload, columns, room)?;
        if inner.rows.bytes() >= BUFFER {
            self.paused.set(true);
        }
        if first {
            inner.wakers.wake_all();
        }
        Ok(())
    }

    /// Wakes the reader if it stopped for a `RowStream` whose owner took
    /// rows or dropped it.
    pub(super) fn resume_reader(&self) {
        if self.paused.get() {
            if let Some(w) = self.paused_reader.take() {
                crate::wake(w);
            }
        }
    }

    /// Waits, in the reader, until the request at the front has room for
    /// more rows (its owner took some, or dropped it), or the connection
    /// broke.
    pub(super) async fn wait_for_room(&self) {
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
        let inner = slot.inner.borrow();
        !inner.streaming || inner.abandoned || inner.rows.bytes() < BUFFER
    }
}

/// A row of a streaming statement larger than the limit: the statement
/// fails with [`ErrorKind::TooLarge`] once the rows before it are taken.
#[cold]
pub(super) fn row_too_large(inner: &mut SlotInner, limit: usize) {
    if inner.error.is_none() {
        inner.error = Some(Error::new(
            ErrorKind::TooLarge,
            format!(
                "a row of the result was larger than max_result_size ({limit} bytes) allows for \
                 one row, so the rest of the result was thrown away; leave the large columns \
                 out, or raise Config::max_result_size"
            ),
        ));
    }
}
