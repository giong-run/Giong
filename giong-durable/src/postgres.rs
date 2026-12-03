//! The PostgreSQL journal, in the application's own database.
//!
//! Plain entries (starts, plain steps, finishes) are group-committed: the
//! appends of one worker turn become one multi-row `INSERT`, one round trip
//! and one WAL flush. A [`Run::tx_step`] writes its record inside the step's
//! own transaction instead, so the step's writes and its record commit or
//! roll back together and the step never runs twice.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use giong_postgres::{Pool, Transaction};

use crate::group::{Backend, GroupCommit, GroupStats};
use std::time::Duration;

use crate::{name_hash, Code, Entry, Error, Journal, Kind, Message, Run, Value, WorkflowId};

/// The table the journal lives in.
pub const TABLE: &str = "giong_durable_journal";

/// The table messages for workflows wait in.
pub const MESSAGES: &str = "giong_durable_messages";

/// The channel a journal [`with_notifications`](PgJournal::with_notifications)
/// notifies, with the workflow's id as the payload, when a message for a
/// workflow is stored or a workflow finishes.
pub const CHANNEL: &str = "giong_durable";

/// A journal in a PostgreSQL table, written through one worker's pool.
pub struct PgJournal {
    gc: Rc<GroupCommit<Writer>>,
}

struct Writer {
    pool: Pool,
    /// Set by `with_notifications`: tells [`CHANNEL`] of finishes.
    notifier: RefCell<Option<Rc<Notifier>>>,
}

/// Tells [`CHANNEL`] which workflows finished, a batch per worker turn, the
/// way the group commit writes records: one `pg_notify` statement for the
/// finishes of one turn, outside any transaction, so that the transactions
/// that finish workflows do not queue on the lock PostgreSQL takes for
/// notifying commits. Nothing waits for it: a notification is a hint, and a
/// lost one costs a waiting workflow its poll interval.
struct Notifier {
    pool: Pool,
    pending: RefCell<Vec<WorkflowId>>,
    flushing: Cell<bool>,
}

impl Notifier {
    fn finished(self: &Rc<Self>, workflow: WorkflowId) {
        self.pending.borrow_mut().push(workflow);
        if !self.flushing.replace(true) {
            giong::spawn(notify_finishes(self.clone()));
        }
    }
}

/// The most bytes of workflow ids one notification carries (PostgreSQL's
/// limit is 8000).
const PAYLOAD: usize = 7900;

async fn notify_finishes(n: Rc<Notifier>) {
    loop {
        giong::yield_now().await;
        let ids = std::mem::take(&mut *n.pending.borrow_mut());
        if ids.is_empty() {
            n.flushing.set(false);
            return;
        }
        let mut payload = String::new();
        let mut payloads = Vec::new();
        for id in ids {
            if payload.len() + 21 > PAYLOAD {
                payloads.push(std::mem::take(&mut payload));
            }
            if !payload.is_empty() {
                payload.push(',');
            }
            let _ = write!(payload, "{id}");
        }
        payloads.push(payload);
        // One round trip, and no WAL flush to wait for: a notification is a
        // hint, so its transaction need not be durable. The payloads are
        // digits and commas, safe in a literal.
        let mut sql = String::from("BEGIN; SET LOCAL synchronous_commit = off;");
        for p in &payloads {
            let _ = write!(sql, " SELECT pg_notify('{CHANNEL}', '{p}');");
        }
        sql.push_str(" COMMIT");
        // If it is lost, waiting workflows find the finishes at their next
        // poll.
        let _ = n.pool.batch_execute(&sql).await;
    }
}

impl PgJournal {
    /// Creates the journal's table if it is missing. Run once, from any
    /// worker, before the journals are used.
    ///
    /// Cancel safe: `CREATE TABLE IF NOT EXISTS` either ran or did not.
    pub async fn migrate(pool: &Pool) -> Result<(), Error> {
        pool.batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (
                 workflow BIGINT NOT NULL,
                 seq INT NOT NULL,
                 kind SMALLINT NOT NULL,
                 name INT NOT NULL,
                 data BYTEA NOT NULL,
                 at BIGINT NOT NULL DEFAULT (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
                 PRIMARY KEY (workflow, seq)
             );
             ALTER TABLE {TABLE} ADD COLUMN IF NOT EXISTS
                 at BIGINT NOT NULL DEFAULT (extract(epoch FROM clock_timestamp()) * 1000)::bigint;
             CREATE INDEX IF NOT EXISTS {TABLE}_finished ON {TABLE} (at) WHERE kind = 2;
             CREATE TABLE IF NOT EXISTS {MESSAGES} (
                 id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                 workflow BIGINT NOT NULL,
                 topic TEXT NOT NULL,
                 key TEXT UNIQUE,
                 data BYTEA NOT NULL,
                 consumed BOOLEAN NOT NULL DEFAULT false
             );
             CREATE INDEX IF NOT EXISTS {MESSAGES}_waiting ON {MESSAGES} (workflow, topic, id)
                 WHERE NOT consumed"
        ))
        .await
        .map_err(Error::journal)
    }

    /// A journal written through `pool` (this worker's pool).
    pub fn new(pool: Pool) -> Self {
        PgJournal {
            gc: GroupCommit::new(Writer {
                pool,
                notifier: RefCell::new(None),
            }),
        }
    }

    /// Makes this journal notify [`CHANNEL`] when it stores a message for a
    /// workflow or records a workflow's finish, with the workflow's id as
    /// the payload, so that [`listener`](Self::listener)s in other processes
    /// wake the workflows waiting on it in [`Run::recv`] and [`Run::join`]
    /// at once instead of at their next poll.
    ///
    /// Costs nothing when off (the default). When on, a message is stored
    /// with its notification in one statement, and finishes are notified a
    /// batch per worker turn: one more statement, outside any transaction,
    /// that nothing waits for (a comma-separated list of ids, up to 7,900
    /// bytes per notification). Measured on a 4-vCPU VM, that costs about
    /// 10% of throughput on transactional steps and 2-6% on plain steps
    /// (`bench/durable/README.md`); notifying inside each finishing
    /// transaction instead cost 45% at 64 concurrent workflows, because
    /// PostgreSQL serializes notifying commits on one lock.
    #[cfg(feature = "listen")]
    pub fn with_notifications(self) -> Self {
        let pool = self.pool().clone();
        *self.gc.backend().notifier.borrow_mut() = Some(Rc::new(Notifier {
            pool,
            pending: RefCell::new(Vec::new()),
            flushing: Cell::new(false),
        }));
        self
    }

    /// Listens to [`CHANNEL`] on a connection of its own and wakes the
    /// workflows of this process waiting for the workflow each notification
    /// names; when notifications may have been missed (the connection was
    /// opened again), wakes every waiting workflow, so each looks again.
    /// One per process is enough: it wakes waiting workflows on every
    /// worker.
    ///
    /// Spawn it, and keep it running; it ends only with an error that is
    /// not transient. Journals that store messages or finish workflows
    /// waited on in another process need
    /// [`with_notifications`](Self::with_notifications). With a listener
    /// running, [`Durable::with_poll`](crate::Durable::with_poll) can be
    /// set much longer: it only covers what a lost connection hides.
    ///
    /// Cancel safe: dropping it closes its connection.
    #[cfg(feature = "listen")]
    pub fn listener(&self) -> impl Future<Output = Error> + 'static {
        use giong_postgres::ErrorKind;
        let pool = self.pool().clone();
        async move {
            let mut listener = match pool.listen(CHANNEL).await {
                Ok(l) => l,
                Err(e) => return Error::journal(e),
            };
            // What was stored before the listener started is looked at again.
            crate::wait::wake_waiters(None);
            loop {
                match listener.recv().await {
                    Ok(n) => {
                        for id in n.payload().split(',') {
                            crate::wait::wake_waiters(id.parse().ok());
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::NotificationsMissed => {
                        crate::wait::wake_waiters(None)
                    }
                    Err(e) if e.is_transient() => {}
                    Err(e) => return Error::journal(e),
                }
            }
        }
    }

    /// The pool it writes through.
    pub fn pool(&self) -> &Pool {
        &self.gc.backend().pool
    }

    /// How the group commit batched so far.
    pub fn stats(&self) -> GroupStats {
        self.gc.stats()
    }
}

impl Backend for Writer {
    type Item = Entry;

    fn refused(e: &Entry) -> Error {
        Error::duplicate(e)
    }

    async fn commit(&self, batch: &[Entry]) -> Result<Vec<bool>, Error> {
        let mut written_keys = Vec::with_capacity(batch.len());
        if batch.len() <= MAX_ROWS {
            // One statement, in its own implicit transaction: one round trip.
            let cols = int_cols(batch);
            let rows = self
                .pool
                .query(insert_sql(batch.len(), true), &params(&cols, batch))
                .await
                .map_err(Error::journal)?;
            for r in &rows {
                written_keys.push(key(r)?);
            }
        } else {
            let mut c = self.pool.get().await.map_err(Error::journal)?;
            let tx = c.transaction().await.map_err(Error::journal)?;
            for chunk in batch.chunks(MAX_ROWS) {
                let cols = int_cols(chunk);
                let rows = tx
                    .query(insert_sql(chunk.len(), true), &params(&cols, chunk))
                    .await
                    .map_err(Error::journal)?;
                for r in &rows {
                    written_keys.push(key(r)?);
                }
            }
            tx.commit().await.map_err(Error::journal)?;
        }
        written_keys.sort_unstable();
        let written: Vec<bool> = batch
            .iter()
            .map(|e| {
                written_keys
                    .binary_search(&(e.workflow as i64, e.seq as i32))
                    .is_ok()
            })
            .collect();
        if let Some(n) = &*self.notifier.borrow() {
            for (e, w) in batch.iter().zip(&written) {
                if *w && e.kind == Kind::Finish {
                    n.finished(e.workflow);
                }
            }
        }
        Ok(written)
    }
}

fn key(r: &giong_postgres::Row) -> Result<(i64, i32), Error> {
    Ok((
        r.get::<i64>(0).map_err(Error::journal)?,
        r.get::<i32>(1).map_err(Error::journal)?,
    ))
}

/// The workflows finished before `$1` milliseconds ago.
fn finished_before() -> String {
    format!(
        "SELECT workflow FROM {TABLE} WHERE kind = 2 \
         AND at < (extract(epoch FROM clock_timestamp()) * 1000)::bigint - $1"
    )
}

impl PgJournal {
    /// Deletes the messages and the records matching `which` of workflows
    /// finished more than `older_than` ago, in one statement.
    async fn delete(&self, older_than: Duration, which: &str) -> Result<u64, Error> {
        let ms = older_than.as_millis() as i64;
        let row = self
            .pool()
            .query_one(
                &format!(
                    "WITH done AS ({}),
                     m AS (DELETE FROM {MESSAGES} WHERE workflow IN (SELECT workflow FROM done) RETURNING 1),
                     j AS (DELETE FROM {TABLE} WHERE {which} AND workflow IN (SELECT workflow FROM done) RETURNING 1)
                     SELECT (SELECT count(*) FROM m) + (SELECT count(*) FROM j)",
                    finished_before()
                ),
                &[&ms],
            )
            .await
            .map_err(Error::journal)?;
        row.get::<i64>(0).map(|n| n as u64).map_err(Error::journal)
    }
}

impl Journal for PgJournal {
    async fn output(&self, workflow: WorkflowId) -> Result<Option<Vec<u8>>, Error> {
        let row = self
            .pool()
            .query_opt(
                &format!("SELECT data FROM {TABLE} WHERE workflow = $1 AND kind = 2"),
                &[&(workflow as i64)],
            )
            .await
            .map_err(Error::journal)?;
        row.map(|r| r.get::<Vec<u8>>(0).map_err(Error::journal))
            .transpose()
    }

    async fn compact(&self, older_than: Duration) -> Result<u64, Error> {
        self.delete(older_than, "kind = 1").await
    }

    async fn forget(&self, older_than: Duration) -> Result<u64, Error> {
        self.delete(older_than, "true").await
    }

    async fn send(&self, m: Message) -> Result<(), Error> {
        let insert = format!(
            "INSERT INTO {MESSAGES} (workflow, topic, key, data) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (key) DO NOTHING"
        );
        let sql = if self.gc.backend().notifier.borrow().is_some() {
            format!(
                "WITH m AS ({insert} RETURNING workflow) \
                 SELECT pg_notify('{CHANNEL}', workflow::text) FROM m"
            )
        } else {
            insert
        };
        self.pool()
            .execute(&sql, &[&(m.workflow as i64), &m.topic, &m.key, &m.data])
            .await
            .map(|_| ())
            .map_err(Error::journal)
    }

    async fn receive(
        &self,
        workflow: WorkflowId,
        topic: &str,
        skip: &[u64],
    ) -> Result<Option<(u64, Vec<u8>)>, Error> {
        // Among the first skip.len() + 1 waiting messages, at least one is
        // not skipped, if any is.
        let rows = self
            .pool()
            .query(
                &format!(
                    "SELECT id, data FROM {MESSAGES} WHERE workflow = $1 AND topic = $2 \
                     AND NOT consumed ORDER BY id LIMIT $3"
                ),
                &[&(workflow as i64), &topic, &(skip.len() as i64 + 1)],
            )
            .await
            .map_err(Error::journal)?;
        for r in &rows {
            let id = r.get::<i64>(0).map_err(Error::journal)? as u64;
            if !skip.contains(&id) {
                return Ok(Some((id, r.get::<Vec<u8>>(1).map_err(Error::journal)?)));
            }
        }
        Ok(None)
    }

    async fn consumed(&self, id: u64) -> Result<(), Error> {
        self.pool()
            .execute(
                &format!("UPDATE {MESSAGES} SET consumed = true WHERE id = $1"),
                &[&(id as i64)],
            )
            .await
            .map(|_| ())
            .map_err(Error::journal)
    }

    async fn append(&self, entry: Entry) -> Result<(), Error> {
        self.gc.append(entry).await
    }

    async fn unfinished(&self) -> Result<Vec<Vec<Entry>>, Error> {
        // A process killed after sending its last write leaves the server to
        // run and commit it anyway, possibly after this read: the recovered
        // execution would then run those steps again and find their records
        // taken (E0706) with no other execution alive. SHARE mode waits for
        // every transaction that has written to the journal to end, and
        // holds new writes back until this read is done, so the read sees
        // such a write or it never happens. What it cannot wait for is a
        // statement the server has not started yet: one still unread in the
        // dead client's socket, which the server picks up within
        // microseconds, long before a new process starts and connects.
        let mut c = self.pool().get().await.map_err(Error::journal)?;
        let tx = c.transaction().await.map_err(Error::journal)?;
        tx.batch_execute(&format!("LOCK TABLE {TABLE} IN SHARE MODE"))
            .await
            .map_err(Error::journal)?;
        let rows = tx
            .query(
                &format!(
                    "SELECT workflow, seq, kind, name, data FROM {TABLE} j
                     WHERE NOT EXISTS (SELECT 1 FROM {TABLE} f WHERE f.workflow = j.workflow AND f.kind = 2)
                     ORDER BY workflow, seq"
                ),
                &[],
            )
            .await
            .map_err(Error::journal)?;
        tx.commit().await.map_err(Error::journal)?;
        let mut entries = Vec::with_capacity(rows.len());
        for r in &rows {
            let get = |e: giong_postgres::Error| Error::journal(e);
            entries.push(Entry {
                workflow: r.get::<i64>(0).map_err(get)? as u64,
                seq: r.get::<i32>(1).map_err(get)? as u32,
                kind: Kind::from_i64(r.get::<i16>(2).map_err(get)? as i64).unwrap_or(Kind::Step),
                name: r.get::<i32>(3).map_err(get)? as u32,
                data: r.get::<Vec<u8>>(4).map_err(get)?,
            });
        }
        Ok(crate::group_unfinished(entries))
    }
}

/// The most rows one prepared `INSERT` carries.
const MAX_ROWS: usize = 64;

/// `INSERT INTO <TABLE> ... VALUES ($1, ..., $5), ...` for 1 to [`MAX_ROWS`]
/// rows, made once each, so the prepared statements are reused. `ignore`
/// adds `ON CONFLICT DO NOTHING RETURNING workflow, seq`: rows the journal
/// already holds are left as they were, and the rows written come back.
fn insert_sql(rows: usize, ignore: bool) -> &'static str {
    use std::sync::OnceLock;
    static PLAIN: [OnceLock<String>; MAX_ROWS] = [const { OnceLock::new() }; MAX_ROWS];
    static IGNORE: [OnceLock<String>; MAX_ROWS] = [const { OnceLock::new() }; MAX_ROWS];
    let cell = if ignore { &IGNORE } else { &PLAIN };
    cell[rows - 1].get_or_init(|| {
        let mut sql = format!("INSERT INTO {TABLE} (workflow, seq, kind, name, data) VALUES ");
        for r in 0..rows {
            if r > 0 {
                sql.push_str(", ");
            }
            let b = r * 5;
            let _ = write!(
                sql,
                "(${}, ${}, ${}, ${}, ${})",
                b + 1,
                b + 2,
                b + 3,
                b + 4,
                b + 5
            );
        }
        if ignore {
            sql.push_str(" ON CONFLICT DO NOTHING RETURNING workflow, seq");
        }
        sql
    })
}

/// The integer columns of `rows`, which the parameters borrow.
fn int_cols(rows: &[Entry]) -> Vec<(i64, i32, i16, i32)> {
    rows.iter()
        .map(|e| {
            (
                e.workflow as i64,
                e.seq as i32,
                e.kind as i16,
                e.name as i32,
            )
        })
        .collect()
}

fn params<'a>(
    cols: &'a [(i64, i32, i16, i32)],
    rows: &'a [Entry],
) -> Vec<&'a dyn giong_postgres::ToSql> {
    let mut p: Vec<&dyn giong_postgres::ToSql> = Vec::with_capacity(rows.len() * 5);
    for (c, e) in cols.iter().zip(rows) {
        p.extend([
            &c.0 as &dyn giong_postgres::ToSql,
            &c.1,
            &c.2,
            &c.3,
            &e.data,
        ]);
    }
    p
}

/// The future a transactional step's body returns.
pub type TxFuture<'t, T> = Pin<Box<dyn Future<Output = Result<T, giong_postgres::Error>> + 't>>;

impl Run<PgJournal> {
    /// Runs the step `name` in one transaction of the journal's database,
    /// and records its value in the same transaction: the step's writes and
    /// its record commit together, or neither does. On replay, returns the
    /// recorded value without touching the database.
    ///
    /// ```ignore
    /// let id = run.tx_step("reserve", |tx| Box::pin(async move {
    ///     tx.execute("UPDATE stock SET n = n - 1 WHERE sku = $1", &[&sku]).await?;
    ///     Ok(sku)
    /// })).await?;
    /// ```
    ///
    /// Not cancel safe: if the future is dropped before the commit is sent,
    /// the transaction rolls back and nothing is recorded; once the commit is
    /// on its way, the step may have committed. Drop the `Run` too, and
    /// continue from [`Durable::recover`](crate::Durable::recover).
    pub async fn tx_step<T, F>(&mut self, name: &str, f: F) -> Result<T, Error>
    where
        T: Value,
        F: for<'t> FnOnce(&'t Transaction<'t>) -> TxFuture<'t, T>,
    {
        self.tx(name, f, false).await
    }

    /// The workflow's last step, as [`tx_step`](Self::tx_step), with the
    /// workflow's finish recorded in the same transaction: the step's
    /// writes, its record and the finish commit together. Returns the step's
    /// value, which is the workflow's output.
    ///
    /// Not cancel safe, like [`tx_step`](Self::tx_step).
    pub async fn tx_finish<T, F>(mut self, name: &str, f: F) -> Result<T, Error>
    where
        T: Value,
        F: for<'t> FnOnce(&'t Transaction<'t>) -> TxFuture<'t, T>,
    {
        let replayed = self.replaying();
        let value = self.tx(name, f, true).await?;
        if replayed {
            // The step was recorded before the crash, the finish was not.
            return self.finish(value).await;
        }
        Ok(value)
    }

    async fn tx<T, F>(&mut self, name: &str, f: F, finish: bool) -> Result<T, Error>
    where
        T: Value,
        F: for<'t> FnOnce(&'t Transaction<'t>) -> TxFuture<'t, T>,
    {
        let seq = self.next;
        let h = name_hash(name);
        if let Some(e) = self.take_recorded(seq, h, name)? {
            self.next += 1;
            return T::decode(&e.data);
        }
        let step_failed = |e: giong_postgres::Error| {
            Error::new(
                Code::DurableStep,
                format!("step {seq} {name:?} of workflow {} failed: {e}", self.id),
                "the step's transaction was rolled back and nothing was recorded; fix the \
                 cause and run the workflow again (recover), which runs this step again.",
            )
        };
        let mut client = self.journal.pool().get().await.map_err(Error::journal)?;
        let tx = client.transaction().await.map_err(Error::journal)?;
        let value = f(&tx).await.map_err(step_failed)?;
        let mut data = Vec::new();
        value.encode(&mut data);
        // Up to three records in one statement: a deferred start, the step,
        // the finish. Sent with the COMMIT, in one round trip.
        let mut rows: Vec<Entry> = Vec::with_capacity(3);
        if self.unstarted {
            rows.push(self.start_entry());
        }
        rows.push(Entry {
            workflow: self.id,
            seq,
            kind: Kind::Step,
            name: h,
            data: data.clone(),
        });
        if finish {
            rows.push(Entry {
                workflow: self.id,
                seq: seq + 1,
                kind: Kind::Finish,
                name: 0,
                data,
            });
        }
        let cols = int_cols(&rows);
        // A finish is notified after the commit, in the worker's batch, not
        // inside this transaction: notifying transactions queue on one lock
        // in PostgreSQL, which cost 45% of throughput at 64 concurrent
        // workflows when each finishing transaction notified.
        if let Err(e) = tx
            .commit_after(insert_sql(rows.len(), false), &params(&cols, &rows))
            .await
        {
            // The journal already holds one of these places: the step's
            // writes were rolled back with the insert.
            if e.server_code() == Some("23505") {
                return Err(Error::duplicate(&rows[0]));
            }
            return Err(Error::journal(e));
        }
        self.unstarted = false;
        self.next += 1;
        if finish {
            if let Some(n) = &*self.journal.gc.backend().notifier.borrow() {
                n.finished(self.id);
            }
            crate::wait::wake_waiters(Some(self.id));
        }
        Ok(value)
    }
}
