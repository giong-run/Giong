//! The SQLite journal: one database file in WAL mode per worker, with
//! `synchronous = FULL` so a commit is on disk when it returns. The appends
//! of one worker turn share one transaction (see the group commit in
//! `group.rs`), run on giong's blocking lane so the worker never waits on
//! the disk.

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection};

use crate::group::{Backend, GroupCommit, GroupStats};
use std::time::Duration;

use crate::{group_unfinished, Entry, Error, Journal, Kind, Message, WorkflowId};

/// A journal in one SQLite file. Open one per worker, each on its own file:
/// SQLite has one writer per file.
pub struct SqliteJournal {
    gc: Rc<GroupCommit<Writer>>,
}

struct Writer {
    conn: Arc<Mutex<Connection>>,
}

/// How long a write waits for another connection's write lock.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl SqliteJournal {
    /// Opens (or creates) the journal at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let conn = Connection::open(path.as_ref()).map_err(Error::journal)?;
        // Another connection to the file (another journal, a sender in
        // another process, or the last writer of a journal just dropped,
        // still committing on the blocking lane) may hold the write lock:
        // wait for it instead of failing at once with SQLITE_BUSY.
        conn.busy_timeout(BUSY_TIMEOUT).map_err(Error::journal)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS journal (
                 workflow INTEGER NOT NULL,
                 seq INTEGER NOT NULL,
                 kind INTEGER NOT NULL,
                 name INTEGER NOT NULL,
                 data BLOB NOT NULL,
                 at INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
                 PRIMARY KEY (workflow, seq)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS journal_finished ON journal (at) WHERE kind = 2;
             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 workflow INTEGER NOT NULL,
                 topic TEXT NOT NULL,
                 key TEXT UNIQUE,
                 data BLOB NOT NULL,
                 consumed INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS messages_waiting ON messages (workflow, topic, id)
                 WHERE consumed = 0;",
        )
        .map_err(Error::journal)?;
        Ok(SqliteJournal {
            gc: GroupCommit::new(Writer {
                conn: Arc::new(Mutex::new(conn)),
            }),
        })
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
        let conn = self.conn.clone();
        let batch = batch.to_vec();
        giong::spawn_blocking(move || -> rusqlite::Result<Vec<bool>> {
            let mut conn = conn.lock().unwrap_or_else(|p| p.into_inner());
            let tx = conn.transaction()?;
            let mut written = Vec::with_capacity(batch.len());
            {
                let mut insert = tx.prepare_cached(
                    "INSERT OR IGNORE INTO journal (workflow, seq, kind, name, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for e in &batch {
                    let n = insert.execute(params![
                        e.workflow as i64,
                        e.seq,
                        e.kind as i64,
                        e.name,
                        e.data
                    ])?;
                    written.push(n == 1);
                }
            }
            tx.commit()?;
            Ok(written)
        })
        .await
        .map_err(|_| Error::journal("the journal's writer panicked"))?
        .map_err(Error::journal)
    }
}

impl SqliteJournal {
    /// Deletes the messages and the records matching `which` of workflows
    /// finished more than `older_than` ago, in one transaction.
    async fn delete(&self, older_than: Duration, which: &'static str) -> Result<u64, Error> {
        let ms = older_than.as_millis() as i64;
        self.with_conn(move |c| {
            let tx = c.unchecked_transaction()?;
            let mut n = tx.execute(
                &format!("DELETE FROM messages WHERE workflow IN ({FINISHED_BEFORE})"),
                [ms],
            )?;
            n += tx.execute(
                &format!("DELETE FROM journal WHERE {which} AND workflow IN ({FINISHED_BEFORE})"),
                [ms],
            )?;
            tx.commit()?;
            Ok(n as u64)
        })
        .await
    }

    /// Runs `f` on the connection, on the blocking lane.
    async fn with_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, Error> {
        let conn = self.gc.backend().conn.clone();
        giong::spawn_blocking(move || {
            let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
            f(&conn)
        })
        .await
        .map_err(|_| Error::journal("the journal's reader panicked"))?
        .map_err(Error::journal)
    }
}

/// The workflows finished before `?1` milliseconds ago.
const FINISHED_BEFORE: &str = "SELECT workflow FROM journal WHERE kind = 2 \
     AND at < CAST(unixepoch('subsec') * 1000 AS INTEGER) - ?1";

impl Journal for SqliteJournal {
    async fn output(&self, workflow: WorkflowId) -> Result<Option<Vec<u8>>, Error> {
        self.with_conn(move |c| {
            use rusqlite::OptionalExtension;
            c.query_row(
                "SELECT data FROM journal WHERE workflow = ?1 AND kind = 2",
                [workflow as i64],
                |r| r.get(0),
            )
            .optional()
        })
        .await
    }

    async fn compact(&self, older_than: Duration) -> Result<u64, Error> {
        self.delete(older_than, "kind = 1").await
    }

    async fn forget(&self, older_than: Duration) -> Result<u64, Error> {
        self.delete(older_than, "true").await
    }

    async fn send(&self, m: Message) -> Result<(), Error> {
        self.with_conn(move |c| {
            c.prepare_cached(
                "INSERT OR IGNORE INTO messages (workflow, topic, key, data) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![m.workflow as i64, m.topic, m.key, m.data])
            .map(|_| ())
        })
        .await
    }

    async fn receive(
        &self,
        workflow: WorkflowId,
        topic: &str,
        skip: &[u64],
    ) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let (topic, skip) = (topic.to_owned(), skip.to_vec());
        self.with_conn(move |c| {
            // Among the first skip.len() + 1 waiting messages, at least one
            // is not skipped, if any is.
            let mut q = c.prepare_cached(
                "SELECT id, data FROM messages WHERE workflow = ?1 AND topic = ?2 AND consumed = 0 \
                 ORDER BY id LIMIT ?3",
            )?;
            let rows = q.query_map(
                params![workflow as i64, topic, skip.len() as i64 + 1],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, Vec<u8>>(1)?)),
            )?;
            for row in rows {
                let (id, data) = row?;
                if !skip.contains(&id) {
                    return Ok(Some((id, data)));
                }
            }
            Ok(None)
        })
        .await
    }

    async fn consumed(&self, id: u64) -> Result<(), Error> {
        self.with_conn(move |c| {
            c.prepare_cached("UPDATE messages SET consumed = 1 WHERE id = ?1")?
                .execute([id as i64])
                .map(|_| ())
        })
        .await
    }

    async fn append(&self, entry: Entry) -> Result<(), Error> {
        self.gc.append(entry).await
    }

    async fn unfinished(&self) -> Result<Vec<Vec<Entry>>, Error> {
        let conn = self.gc.backend().conn.clone();
        let rows = giong::spawn_blocking(move || -> rusqlite::Result<Vec<Entry>> {
            let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
            let mut q = conn.prepare(
                "SELECT workflow, seq, kind, name, data FROM journal j
                 WHERE NOT EXISTS (SELECT 1 FROM journal f WHERE f.workflow = j.workflow AND f.kind = 2)
                 ORDER BY workflow, seq",
            )?;
            let rows = q.query_map([], |r| {
                Ok(Entry {
                    workflow: r.get::<_, i64>(0)? as u64,
                    seq: r.get(1)?,
                    kind: Kind::from_i64(r.get(2)?).unwrap_or(Kind::Step),
                    name: r.get(3)?,
                    data: r.get(4)?,
                })
            })?;
            rows.collect()
        })
        .await
        .map_err(|_| Error::journal("the journal's reader panicked"))?
        .map_err(Error::journal)?;
        Ok(group_unfinished(rows))
    }
}
