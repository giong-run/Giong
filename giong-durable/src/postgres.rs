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
use crate::{name_hash, Code, Entry, Error, Journal, Kind, Run, Value};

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
                 PRIMARY KEY (workflow, seq)
             )"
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

fn push_row(sql: &mut String, e: &Entry) {
    // Only integers and hex digits go into the text: nothing to escape.
    let _ = write!(
        sql,
        "({},{},{},{},'\\x",
        e.workflow as i64, e.seq as i32, e.kind as i16, e.name as i32
    );
    for b in &e.data {
        let _ = write!(sql, "{b:02x}");
    }
    sql.push_str("'::bytea)");
}

impl Backend for Writer {
    async fn commit(&self, batch: Vec<Entry>) -> Result<(), Error> {
        let mut sql = format!("INSERT INTO {TABLE} (workflow, seq, kind, name, data) VALUES ");
        for (i, e) in batch.iter().enumerate() {
            if i > 0 {
                sql.push(',');
            }
            push_row(&mut sql, e);
        }
        self.pool.batch_execute(&sql).await.map_err(Error::journal)
    }
}

impl Journal for PgJournal {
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

/// `INSERT INTO <TABLE> ... VALUES ($1, ..., $5), ...` for 1 to 3 rows, made
/// once each, so the prepared statements are reused.
fn insert_sql(rows: usize) -> &'static str {
    use std::sync::OnceLock;
    static SQL: [OnceLock<String>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    SQL[rows - 1].get_or_init(|| {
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
        sql
    })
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
                Code::Step,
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
        let cols: Vec<(i64, i32, i16, i32)> = rows
            .iter()
            .map(|e| {
                (
                    e.workflow as i64,
                    e.seq as i32,
                    e.kind as i16,
                    e.name as i32,
                )
            })
            .collect();
        let mut params: Vec<&dyn giong_postgres::ToSql> = Vec::with_capacity(rows.len() * 5);
        for (c, e) in cols.iter().zip(&rows) {
            params.extend([
                &c.0 as &dyn giong_postgres::ToSql,
                &c.1,
                &c.2,
                &c.3,
                &e.data,
            ]);
        }
        tx.commit_after(insert_sql(rows.len()), &params)
            .await
            .map_err(Error::journal)?;
        self.unstarted = false;
        self.next += 1;
        Ok(value)
    }
}
