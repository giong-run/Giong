//! The PostgreSQL journal, in the application's own database.
//!
//! Plain entries (starts, plain steps, finishes) are group-committed: the
//! appends of one worker turn become one multi-row `INSERT`, one round trip
//! and one WAL flush. A [`Run::tx_step`] writes its record inside the step's
//! own transaction instead, so the step's writes and its record commit or
//! roll back together and the step never runs twice.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use giong_postgres::{Pool, Transaction};

use crate::group::{Backend, GroupCommit, GroupStats};
use std::time::Duration;

use crate::{name_hash, Code, Entry, Error, Journal, Kind, Run, Value, WorkflowId};

/// The table the journal lives in.
pub const TABLE: &str = "giong_durable_journal";

/// A journal in a PostgreSQL table, written through one worker's pool.
pub struct PgJournal {
    gc: Rc<GroupCommit<Writer>>,
}

struct Writer {
    pool: Pool,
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
             CREATE INDEX IF NOT EXISTS {TABLE}_finished ON {TABLE} (at) WHERE kind = 2"
        ))
        .await
        .map_err(Error::journal)
    }

    /// A journal written through `pool` (this worker's pool).
    pub fn new(pool: Pool) -> Self {
        PgJournal {
            gc: GroupCommit::new(Writer { pool }),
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
        Ok(batch
            .iter()
            .map(|e| {
                written_keys
                    .binary_search(&(e.workflow as i64, e.seq as i32))
                    .is_ok()
            })
            .collect())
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
        let ms = older_than.as_millis() as i64;
        self.pool()
            .execute(
                &format!(
                    "DELETE FROM {TABLE} WHERE kind = 1 AND workflow IN ({})",
                    finished_before()
                ),
                &[&ms],
            )
            .await
            .map_err(Error::journal)
    }

    async fn forget(&self, older_than: Duration) -> Result<u64, Error> {
        let ms = older_than.as_millis() as i64;
        self.pool()
            .execute(
                &format!(
                    "DELETE FROM {TABLE} WHERE workflow IN ({})",
                    finished_before()
                ),
                &[&ms],
            )
            .await
            .map_err(Error::journal)
    }

    async fn append(&self, entry: Entry) -> Result<(), Error> {
        self.gc.append(entry).await
    }

    async fn unfinished(&self) -> Result<Vec<Vec<Entry>>, Error> {
        let rows = self
            .pool()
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
        Ok(value)
    }
}
