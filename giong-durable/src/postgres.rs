//! The PostgreSQL journal, in the application's own database.
//!
//! Starts, plain steps and finishes are group-committed: those of one
//! worker turn go in one statement, one round trip and one WAL flush. A
//! [`Run::tx_step`] writes its record inside the step's own transaction
//! instead, so the step's writes and its record commit or roll back
//! together, and the step's writes happen once.
//!
//! Any number of processes can share the journal. Each worker holds a lease
//! on the workflows it runs (one row, renewed three times per lease), and
//! takes over those of workers whose lease ran out. The primary key of a
//! step's record is what decides when two executions meet all the same: the
//! first record stands, and the other execution stops. A message, the end of
//! a workflow and a transactional step are recorded only by the worker that
//! has the workflow.
//!
//! # Tables
//!
//! * [`WORKFLOWS`]: one row per workflow: its key, input, owner, and outcome
//!   once it finished; `stuck` is why its code cannot go on, if it cannot.
//! * [`STEPS`]: one row per recorded step: the workflow's run, the step's
//!   place and its name.
//! * [`INBOX`]: messages for running workflows.
//! * [`WORKERS`]: one row per worker with a lease.
//!
//! The first three have 400 rows named `filler` that are no workflow's (a
//! query of your own leaves them out with `key NOT LIKE 'filler %'`), and
//! `VACUUM` leaves them their size (`vacuum_truncate` is off): so PostgreSQL
//! finds a workflow, its steps and its messages by an index, also right after
//! the tables were created or emptied.
//!
//! Where a workflow stands:
//!
//! ```sql
//! SELECT w.key, w.stuck, s.seq, s.name FROM giong_durable_workflows w
//! LEFT JOIN LATERAL (
//!     SELECT seq, name FROM giong_durable_steps WHERE run = w.run ORDER BY seq DESC LIMIT 1
//! ) s ON true WHERE w.key = 'checkout/DH-1042';
//! ```

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, Instant};

use giong_postgres::types::{Encoded, Format};
use giong_postgres::{
    Client, ErrorKind, FromSql, Pool, PooledClient, Row, ToSql, Transaction, Type,
};

use crate::engine::news_id;
use crate::group::{Backend, GroupCommit};
use crate::store::{
    new_run, step_name, Answer, Key, Kind, Lease, Loaded, Message, Outcome, Record, Start, Store,
    Tally, Wait, BY_A_STEP, NO_MESSAGE,
};
use crate::value::encoded;
use crate::{Code, Error, Failure, Retry, Run, Value};

/// The table of workflows.
pub const WORKFLOWS: &str = "giong_durable_workflows";
/// The table of recorded steps.
pub const STEPS: &str = "giong_durable_steps";
/// The table messages for workflows wait in.
pub const INBOX: &str = "giong_durable_inbox";
/// The table of workers and their leases.
pub const WORKERS: &str = "giong_durable_workers";
/// The channel a journal [with notifications](PgJournal::with_notifications)
/// tells, when a message for a workflow is stored or a workflow finishes.
pub const CHANNEL: &str = "giong_durable";

/// Milliseconds since the Unix epoch by the database's clock, which is one
/// clock for all workers. The time the statement arrived: one value for the
/// whole statement, which an index can be asked for.
const NOW: &str = "(extract(epoch FROM statement_timestamp()) * 1000)::bigint";

/// The journal's tables, each by its name with its schema: a statement finds
/// them whatever `search_path` its connection has. And the statements that
/// are made of parts, so that each has one text and is prepared once.
struct Tables {
    workflows: String,
    steps: String,
    inbox: String,
    workers: String,
    write: [OnceCell<String>; 32],
    write_one: [OnceCell<String>; 4],
    send: [OnceCell<String>; 2],
    is_there: OnceCell<String>,
    step: OnceCell<String>,
    start_and_step: OnceCell<String>,
    gone: OnceCell<String>,
}

impl Tables {
    /// Those in `schema`, a name in quotes if it needs them.
    fn of(schema: &str) -> Tables {
        let of = |table: &str| format!("{schema}.{table}");
        Tables {
            workflows: of(WORKFLOWS),
            steps: of(STEPS),
            inbox: of(INBOX),
            workers: of(WORKERS),
            write: Default::default(),
            write_one: Default::default(),
            send: Default::default(),
            is_there: OnceCell::new(),
            step: OnceCell::new(),
            start_and_step: OnceCell::new(),
            gone: OnceCell::new(),
        }
    }
}

/// A journal in PostgreSQL tables, written through one worker's pool.
pub struct PgJournal {
    /// Known once the journal is registered.
    tables: Rc<OnceCell<Tables>>,
    gc: Rc<GroupCommit<Writer>>,
    /// Messages, those of one worker turn together. Apart from the records:
    /// neither waits for the other's commit.
    sends: Rc<GroupCommit<Sender>>,
    /// This worker's row in [`WORKERS`], once registered.
    owner: Cell<i64>,
    /// The length of its lease.
    lease: Cell<Duration>,
    /// When [`claim`](Store::claim) last looked for owners without a row.
    looked: Cell<Option<Instant>>,
}

impl fmt::Debug for PgJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgJournal")
            .field("worker", &self.owner.get())
            .field("notifications", &self.sends.backend().notify.get())
            .finish_non_exhaustive()
    }
}

struct Writer {
    pool: Pool,
    tables: Rc<OnceCell<Tables>>,
    /// Set by `with_notifications`.
    notifier: RefCell<Option<Rc<Notifier>>>,
}

/// A write that joins the worker turn's statement.
enum Item {
    /// A start; with an outcome, that of a workflow which ended at once.
    Start {
        start: Start,
        owner: i64,
        outcome: Option<Vec<u8>>,
    },
    Step {
        start: Start,
        record: Record,
        /// Whose the workflow must be if the record takes a message, or
        /// [`NO_MESSAGE`].
        owner: i64,
    },
    Finish {
        start: Start,
        record: Record,
        owner: i64,
    },
}

/// The run of a workflow, as PostgreSQL's `uuid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct RunId(u128);

impl ToSql for RunId {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, giong_postgres::Error> {
        if ty != Type::UUID {
            return Err(giong_postgres::Error::conversion(format!(
                "a run is a uuid, not {ty}"
            )));
        }
        out.extend_from_slice(&self.0.to_be_bytes());
        Ok(Encoded::Binary)
    }
}

impl<'a> FromSql<'a> for RunId {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, giong_postgres::Error> {
        let bad = || giong_postgres::Error::conversion(format!("expected a uuid, got {ty}"));
        if ty != Type::UUID {
            return Err(bad());
        }
        if format == Format::Binary {
            let raw = raw.try_into().map_err(|_| bad())?;
            return Ok(RunId(u128::from_be_bytes(raw)));
        }
        let mut run = 0u128;
        let mut digits = 0;
        for &b in raw.iter().filter(|&&b| b != b'-') {
            let d = (b as char).to_digit(16).ok_or_else(bad)?;
            run = run << 4 | u128::from(d);
            digits += 1;
        }
        (digits == 32).then_some(RunId(run)).ok_or_else(bad)
    }
}

/// Tells [`CHANNEL`] which workflows finished, a batch per worker turn,
/// outside any transaction, so that the transactions that finish workflows
/// do not queue on the lock PostgreSQL takes for notifying commits. Nothing
/// waits for it: a notification is a hint, and a lost one costs a waiting
/// workflow its poll interval.
struct Notifier {
    pool: Pool,
    pending: RefCell<Vec<u64>>,
    flushing: Cell<bool>,
}

impl Notifier {
    fn finished(self: &Rc<Self>, workflow: u64) {
        self.pending.borrow_mut().push(workflow);
        if !self.flushing.replace(true) {
            giong::spawn(notify_finishes(self.clone()));
        }
    }
}

/// The most bytes of numbers one notification carries (PostgreSQL's limit is
/// 8000).
const PAYLOAD: usize = 7900;

/// The numbers `ids` as the payloads of notifications.
fn payloads(ids: impl IntoIterator<Item = u64>) -> Vec<String> {
    let mut payloads = vec![String::new()];
    for id in ids {
        if payloads.last().is_some_and(|p| p.len() + 21 > PAYLOAD) {
            payloads.push(String::new());
        }
        let payload = payloads.last_mut().expect("never empty");
        if !payload.is_empty() {
            payload.push(',');
        }
        let _ = write!(payload, "{id}");
    }
    payloads
}

async fn notify_finishes(n: Rc<Notifier>) {
    loop {
        giong::yield_now().await;
        let ids = std::mem::take(&mut *n.pending.borrow_mut());
        if ids.is_empty() {
            n.flushing.set(false);
            return;
        }
        // One round trip, and no WAL flush to wait for: the transaction need
        // not be durable. The payloads are digits and commas, safe in a
        // literal.
        let mut sql = String::from("BEGIN; SET LOCAL synchronous_commit = off;");
        for p in payloads(ids) {
            let _ = write!(sql, " SELECT pg_notify('{CHANNEL}', '{p}');");
        }
        sql.push_str(" COMMIT");
        let _ = n.pool.batch_execute(&sql).await;
    }
}

/// The key of the advisory lock that [`PgJournal::migrate`] creates the
/// tables under: "giongdur" in ASCII.
const MIGRATING: i64 = 0x6769_6f6e_6764_7572;

/// The journal's tables and indexes, in the order they are created, each
/// with the statement that creates it in `schema`.
fn parts(schema: &str) -> Vec<(String, String)> {
    let index = |table: &str, what: &str, on: &str| {
        let name = format!("{table}_{what}");
        let unique = if what == "once" { "UNIQUE " } else { "" };
        let sql = format!("CREATE {unique}INDEX IF NOT EXISTS {name} ON {schema}.{table} {on}");
        (name, sql)
    };
    vec![
        (
            WORKERS.to_owned(),
            // until: when the lease ends; 0 once another worker began to
            // take the worker's workflows over.
            format!(
                "CREATE TABLE IF NOT EXISTS {schema}.{WORKERS} (
                     id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                     until BIGINT NOT NULL
                 )"
            ),
        ),
        (
            WORKFLOWS.to_owned(),
            format!(
                "CREATE TABLE IF NOT EXISTS {schema}.{WORKFLOWS} (
                     key TEXT COLLATE \"C\" NOT NULL,
                     run UUID NOT NULL,
                     owner BIGINT,
                     started BIGINT NOT NULL DEFAULT {NOW},
                     finished BIGINT,
                     input BYTEA NOT NULL,
                     outcome BYTEA,
                     stuck TEXT,
                     CONSTRAINT {WORKFLOWS}_pkey PRIMARY KEY (key)
                 ) WITH (vacuum_truncate = false);
                 COMMENT ON TABLE {schema}.{WORKFLOWS} IS '{FORMAT_IS}{FORMAT}'"
            ),
        ),
        index(
            WORKFLOWS,
            "unfinished",
            "(owner, key) WHERE finished IS NULL",
        ),
        index(
            WORKFLOWS,
            "finished",
            "(finished) WHERE finished IS NOT NULL",
        ),
        (
            STEPS.to_owned(),
            format!(
                "CREATE TABLE IF NOT EXISTS {schema}.{STEPS} (
                     run UUID NOT NULL,
                     seq INT NOT NULL,
                     name TEXT COLLATE \"C\" NOT NULL,
                     data BYTEA NOT NULL,
                     CONSTRAINT {STEPS}_pkey PRIMARY KEY (run, seq)
                 ) WITH (vacuum_truncate = false)"
            ),
        ),
        (
            INBOX.to_owned(),
            // A message goes when it is received. One with a `once` stays
            // until its workflow is forgotten, `consumed`, so that the same
            // message again is known.
            format!(
                "CREATE TABLE IF NOT EXISTS {schema}.{INBOX} (
                     id BIGINT GENERATED ALWAYS AS IDENTITY,
                     run UUID NOT NULL,
                     topic TEXT COLLATE \"C\" NOT NULL,
                     once TEXT COLLATE \"C\",
                     data BYTEA NOT NULL,
                     consumed BOOLEAN NOT NULL DEFAULT false,
                     CONSTRAINT {INBOX}_pkey PRIMARY KEY (id)
                 ) WITH (vacuum_truncate = false)"
            ),
        ),
        index(INBOX, "once", "(run, once) WHERE once IS NOT NULL"),
        index(INBOX, "waiting", "(run, topic, id) WHERE NOT consumed"),
    ]
}

/// The statements that put [`FILLERS`] rows that are no workflow's into the
/// tables, those that are not there.
///
/// The planner reads a table as a whole when it takes it for small, and a
/// connection keeps such a plan while the table fills. Small is a table of a
/// few pages, and also a large one that had next to no rows when autovacuum
/// last looked, as the inbox has most of the time: the planner then takes the
/// way through a large index for the longer one. With a thousand messages at
/// once, each of them had it read the thousand. `ANALYZE` helps until the
/// table is empty again.
///
/// To look a row up is estimated at four times the index's pages by the
/// table's rows, and to read the table at its pages. With 400 rows that are
/// always there, the index is the shorter way unless it has about a hundred
/// times as many pages as the table. It has not: the table does not get
/// smaller when its rows go, because of `vacuum_truncate = false`. (The rows
/// count once `ANALYZE` has seen them. A `VACUUM` alone passes over pages
/// that nothing changed and may take them for empty; autovacuum does both.)
///
/// Nothing asks for them: their key is no workflow's, which has a `/`, their
/// `run` is no workflow's either, their steps have a place that no step has,
/// and they are finished in the year 9999, too late to be forgotten.
fn fillers(schema: &str) -> [String; 3] {
    // Four to a page, the most that TOAST leaves alone: 1,900 bytes in a page
    // of 8 KB.
    let data = "decode(repeat('00', current_setting('block_size')::int / 4 - 148), 'hex')";
    let n = format!("generate_series(1, {FILLERS}) AS n ON CONFLICT DO NOTHING");
    let run = "('00000000-0000-0000-0000-' || lpad(n::text, 12, '0'))::uuid";
    [
        format!(
            "INSERT INTO {schema}.{WORKFLOWS} (key, run, started, finished, input)
             SELECT 'filler ' || n, {run}, 0, 253402300799000, {data} FROM {n}"
        ),
        format!(
            "INSERT INTO {schema}.{STEPS} (run, seq, name, data)
             SELECT {run}, 0, 'filler', {data} FROM {n}"
        ),
        // With a `once`, for the index of those that have one.
        format!(
            "INSERT INTO {schema}.{INBOX} (id, run, topic, once, data) OVERRIDING SYSTEM VALUE
             SELECT -n, {run}, 'filler', 'filler', {data} FROM {n}"
        ),
    ]
}

/// A hundred pages of them: a page of the table is taken for four times as
/// cheap as one that is looked up, and some statements look up ten rows, as far
/// as the planner can tell.
const FILLERS: usize = 400;

/// Whether the tables have them: a `TRUNCATE` takes them away.
async fn filled(client: &Client, schema: &str) -> Result<bool, Error> {
    let there = format!(
        "SELECT EXISTS (SELECT 1 FROM {schema}.{WORKFLOWS} WHERE key = 'filler 1')
         AND EXISTS (SELECT 1 FROM {schema}.{STEPS}
                     WHERE run = '00000000-0000-0000-0000-000000000001')
         AND EXISTS (SELECT 1 FROM {schema}.{INBOX} WHERE id = -1)"
    );
    let row = client
        .query_one(&there, &[])
        .await
        .map_err(Error::journal)?;
    get(&row, 0)
}

/// The format of what the tables hold. A change that this version could
/// misread takes the next number.
const FORMAT: u32 = 1;

/// What the comment on [`WORKFLOWS`] says before the number of the format.
const FORMAT_IS: &str = "giong-durable, format ";

/// The schema the journal's tables are in, and the one where they would be
/// created: each as SQL writes its name.
struct Place {
    there: Option<String>,
    new: Option<String>,
}

/// Where the journal's tables are. A connection looks through the schemas of
/// its `search_path` in order, and they need not be in the first.
///
/// Fails if they have a format this version does not know (a newer version
/// made them, and this one was rolled back to), or the database has an
/// encoding that has no room for some of the characters of a key.
async fn find(client: &Client) -> Result<Place, Error> {
    let row = client
        .query_one(
            "SELECT quote_ident(n.nspname), quote_ident(current_schema()),
                    obj_description(c.oid, 'pg_class'), current_setting('server_encoding')
             FROM (SELECT to_regclass($1) AS oid) t
             LEFT JOIN pg_class c ON c.oid = t.oid
             LEFT JOIN pg_namespace n ON n.oid = c.relnamespace",
            &[&WORKFLOWS],
        )
        .await
        .map_err(Error::journal)?;
    let encoding: String = get(&row, 3)?;
    // The second takes the bytes as they come.
    if !["UTF8", "SQL_ASCII"].contains(&&*encoding) {
        return Err(Error::new(
            Code::DurableJournal,
            format!("the database's encoding is {encoding}, and the journal needs UTF8"),
            "create the journal in a database with ENCODING 'UTF8': the keys, names and errors \
             of workflows may have any character.",
        ));
    }
    // A copy of a database may leave the comments out.
    let comment: Option<String> = get(&row, 2)?;
    let format = comment.and_then(|c| c.strip_prefix(FORMAT_IS)?.parse::<u32>().ok());
    if let Some(format) = format.filter(|&f| f > FORMAT) {
        return Err(Error::new(
            Code::DurableJournal,
            format!(
                "the journal's tables have format {format}, and this version of giong-durable \
                 knows {FORMAT}"
            ),
            "a newer version of giong-durable changed them: run that version in every process \
             that shares the journal.",
        ));
    }
    Ok(Place {
        there: get(&row, 0)?,
        new: get(&row, 1)?,
    })
}

/// The statements for the [`parts`] of the journal that are not in `schema`
/// yet. Reads the catalog only: no lock on the tables themselves.
async fn missing(client: &Client, schema: &str) -> Result<Vec<String>, Error> {
    let parts = parts(schema);
    let names: Vec<&str> = parts.iter().map(|(name, _)| name.as_str()).collect();
    let rows = client
        .query(
            "SELECT c.relname::text FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE quote_ident(n.nspname) = $1 AND c.relname = ANY($2::text[])",
            &[&schema, &names],
        )
        .await
        .map_err(Error::journal)?;
    let there: Vec<String> = rows.iter().map(|r| get(r, 0)).collect::<Result<_, _>>()?;
    Ok(parts
        .into_iter()
        .filter(|(name, _)| !there.contains(name))
        .map(|(_, create)| create)
        .collect())
}

impl PgJournal {
    /// Creates the journal's tables and indexes if they are missing. Run it
    /// before the journals are used: at every start of the service, say.
    ///
    /// Any number of processes and workers may run it at once: one creates
    /// what is missing, under an advisory lock of PostgreSQL, and the others
    /// wait for it. When nothing is missing it only reads.
    ///
    /// It also puts back the rows that the journal has of its own (see
    /// [`postgres`](self)) after a `TRUNCATE`, and into tables that were made
    /// from a dump.
    ///
    /// They are created where `CREATE TABLE` puts a table: in the first
    /// schema of the connection's `search_path`. Once they are there, they
    /// are found in any of its schemas.
    ///
    /// Cancel safe: it happens in one transaction, which commits whole or
    /// not at all; run it again to be sure.
    pub async fn migrate(pool: &Pool) -> Result<(), Error> {
        let mut c = pool.get().await.map_err(Error::journal)?;
        if let Some(schema) = &find(&c).await?.there {
            if missing(&c, schema).await?.is_empty() && filled(&c, schema).await? {
                return Ok(());
            }
        }
        let tx = c.transaction().await.map_err(Error::journal)?;
        // Whatever the database's default is: after the wait for the lock it
        // has to see what the migration before it did.
        let begin = format!(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; {}",
            brief(0)
        );
        tx.batch_execute(&begin).await.map_err(Error::journal)?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATING])
            .await
            .map_err(Error::journal)?;
        // Another migration may have created them before this one had the
        // lock.
        let place = find(&tx).await?;
        let schema = place.there.or(place.new).ok_or_else(|| {
            Error::journal("no schema of the connection's search_path is there to create tables in")
        })?;
        for sql in missing(&tx, &schema)
            .await?
            .into_iter()
            .chain(fillers(&schema))
        {
            tx.batch_execute(&sql).await.map_err(Error::journal)?;
        }
        tx.commit().await.map_err(Error::journal)
    }

    /// A journal written through `pool` (this worker's pool).
    pub fn new(pool: Pool) -> Self {
        let tables = Rc::<OnceCell<Tables>>::default();
        PgJournal {
            tables: tables.clone(),
            gc: GroupCommit::new(Writer {
                pool: pool.clone(),
                tables: tables.clone(),
                notifier: RefCell::new(None),
            }),
            sends: GroupCommit::new(Sender {
                pool,
                tables,
                notify: Cell::new(false),
            }),
            owner: Cell::new(0),
            lease: Cell::default(),
            looked: Cell::default(),
        }
    }

    /// Tells the other processes at once when a message for a workflow is
    /// stored or a workflow finishes, and listens for what they tell, on a
    /// connection of its own: their waiting workflows then go on without
    /// waiting for the next [`poll`](crate::Builder::poll). Turn it on in
    /// every process that shares the journal.
    ///
    /// Off, it costs nothing. On, each message is stored with its
    /// notification in one statement, and finishes are told once per worker
    /// turn, in a statement of its own that nothing waits for.
    #[cfg(feature = "listen")]
    pub fn with_notifications(self) -> Self {
        let pool = self.pool().clone();
        *self.gc.backend().notifier.borrow_mut() = Some(Rc::new(Notifier {
            pool,
            pending: RefCell::new(Vec::new()),
            flushing: Cell::new(false),
        }));
        self.sends.backend().notify.set(true);
        self
    }

    /// The pool it writes through.
    pub fn pool(&self) -> &Pool {
        &self.gc.backend().pool
    }

    fn tables(&self) -> &Tables {
        known(&self.tables)
    }

    /// The rows of `select`, from a server that takes writes.
    ///
    /// During a failover the database's name may lead to a standby for a
    /// while, and the pool keeps what it connected to then. What a standby
    /// says is no word on a workflow or a message: it may be behind. So
    /// each question has a write in it, for which the standby refuses it:
    /// not every server says by itself that it is one.
    async fn ask(
        &self,
        select: &str,
        params: &[&dyn ToSql],
    ) -> Result<Vec<Row>, giong_postgres::Error> {
        let sql = format!("WITH on_primary AS ({}) {select}", self.touch());
        apart(together(async || self.pool().query(&sql, params).await)).await
    }

    /// [`ask`](Self::ask), where whatever fails is the journal's error.
    async fn query(&self, select: &str, params: &[&dyn ToSql]) -> Result<Vec<Row>, Error> {
        self.ask(select, params).await.map_err(Error::journal)
    }

    /// Runs a write that may be made again; returns the number of its rows.
    async fn write(&self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, Error> {
        together(async || self.pool().execute(sql, params).await)
            .await
            .map_err(Error::journal)
    }

    /// A write that changes nothing. A standby refuses it, and the pool then
    /// closes the connection.
    fn touch(&self) -> String {
        let Tables { workers, .. } = self.tables();
        format!("UPDATE {workers} SET until = until WHERE false")
    }

    /// Whether the database answers now and takes writes.
    async fn takes_writes(&self) -> bool {
        let sql = self.touch();
        apart(self.pool().batch_execute(&sql)).await.is_ok()
    }

    /// A connection for a step, to a server that does not say that it is a
    /// standby (from PostgreSQL 14 on they do): one refuses the step's
    /// statements for reasons of its own, and may be behind.
    async fn primary(&self) -> Result<PooledClient, giong_postgres::Error> {
        let client = self.pool().get().await?;
        if client.parameter("in_hot_standby").as_deref() == Some("on") {
            // Unless it was promoted meanwhile.
            client.batch_execute(&self.touch()).await?;
        }
        Ok(client)
    }
}

impl Writer {
    fn finished(&self, key: &str) {
        if let Some(n) = &*self.notifier.borrow() {
            n.finished(news_id(key));
        }
    }
}

fn known(tables: &OnceCell<Tables>) -> &Tables {
    tables.get().expect("the engine registers a journal first")
}

/// Runs `f` in memory of its own: the future of a statement takes 5 KiB,
/// which every waiting workflow would keep for as long as it waits.
fn apart<F: Future>(f: F) -> Pin<Box<F>> {
    Box::pin(f)
}

fn get<'a, T: FromSql<'a>>(row: &'a Row, column: usize) -> Result<T, Error> {
    row.get(column).map_err(Error::journal)
}

/// The most items and bytes of data one statement writes, unless one item
/// alone has more: PostgreSQL refuses a message of 1 GiB, and closes the
/// connection over it.
const CHUNK: (usize, usize) = (1000, 16 << 20);

/// Splits `items`, of `len` bytes each, into what one statement writes.
fn chunks(items: Vec<usize>, len: impl Fn(usize) -> usize) -> Vec<Vec<usize>> {
    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut bytes = usize::MAX;
    for i in items {
        let len = len(i);
        match chunks.last_mut() {
            Some(c) if c.len() < CHUNK.0 && len <= CHUNK.1.saturating_sub(bytes) => {
                c.push(i);
                bytes += len;
            }
            _ => {
                chunks.push(vec![i]);
                bytes = len;
            }
        }
    }
    chunks
}

/// Stores messages.
struct Sender {
    pool: Pool,
    tables: Rc<OnceCell<Tables>>,
    /// Tell the other processes: set by `with_notifications`.
    notify: Cell<bool>,
}

/// A message on its way.
struct Sent {
    message: Message,
    /// This worker, when it was sent.
    owner: i64,
    /// Refused because it was sent by a workflow, and this worker's are
    /// others' by now.
    lost: Cell<bool>,
}

impl Backend for Sender {
    type Item = Sent;

    fn refused(sent: &Sent) -> Error {
        match &sent.message.from {
            Some((key, seq)) if sent.lost.get() => Error::conflict(key, *seq),
            _ => Error::not_running(&sent.message.to),
        }
    }

    async fn commit(&self, batch: &[Sent]) -> Result<Vec<bool>, Error> {
        // Sorted, so that two workers that store messages with the same keys
        // wait for each other in one order; those for one workflow stay in
        // the order they were sent in.
        let mut order: Vec<usize> = (0..batch.len()).collect();
        order.sort_by_key(|&i| &batch[i].message.to);
        let chunks = chunks(order, |i| batch[i].message.data.len());
        let stored = together(async || self.store(batch, &chunks).await).await;
        let stored = stored.map_err(Error::journal)?;
        Ok(stored)
    }
}

/// For a transaction of several statements that locks what other workers
/// want. If this process is suspended in the middle, or its machine is lost,
/// the server ends the transaction, which it would otherwise keep until the
/// connection is known to be gone: for hours.
///
/// A statement counts as idle time until the last byte of it is there. For
/// those of up to `bytes` each there is time enough at a megabit a second:
/// the same batch would be made again and be cut off again, without an end.
fn brief(bytes: usize) -> String {
    let seconds = 10 + bytes / 100_000;
    format!("SET LOCAL idle_in_transaction_session_timeout = '{seconds}s'")
}

/// The most bytes that one of `chunks` has, of items of `len` bytes each.
fn largest(chunks: &[Vec<usize>], len: impl Fn(usize) -> usize) -> usize {
    let bytes = |chunk: &Vec<usize>| chunk.iter().map(|&i| len(i)).sum();
    chunks.iter().map(bytes).max().unwrap_or(0)
}

/// The result of `batch`, a transaction that is made again when it lost
/// against another: nothing of it was stored then, and what it read does not
/// count. That is so in a deadlock (the keys of one workflow, in another
/// order on each side), and for a database whose transactions are repeatable
/// read or serializable unless they say otherwise, whenever PostgreSQL cannot
/// tell that two of them would have the same result one after the other.
async fn together<T>(
    mut batch: impl AsyncFnMut() -> Result<T, giong_postgres::Error>,
) -> Result<T, giong_postgres::Error> {
    let mut tries = 0;
    loop {
        match batch().await {
            Err(e) if matches!(e.server_code(), Some("40P01" | "40001")) && tries < 10 => {
                // Up to 1 ms, 2, 4 .. 64: not in step with who won.
                let most = 1000u64 << tries.min(6);
                giong::time::sleep(Duration::from_micros(new_run() as u64 % most)).await;
                tries += 1;
            }
            result => return result,
        }
    }
}

impl Sender {
    /// Stores the messages of `batch`; says for each whether its workflow
    /// runs, or had a message with its key. No as well, with
    /// [`lost`](Sent::lost) set, for those that are refused.
    async fn store(
        &self,
        batch: &[Sent],
        chunks: &[Vec<usize>],
    ) -> Result<Vec<bool>, giong_postgres::Error> {
        let mut stored = vec![false; batch.len()];
        if let [chunk] = chunks {
            self.store_chunk(&self.pool, batch, chunk, &mut stored)
                .await?;
        } else {
            let mut c = self.pool.get().await?;
            let tx = c.transaction().await?;
            let brief = brief(largest(chunks, |i| batch[i].message.data.len()));
            tx.batch_execute(&brief).await?;
            for chunk in chunks {
                self.store_chunk(&*tx, batch, chunk, &mut stored).await?;
            }
            tx.commit().await?;
        }
        Ok(stored)
    }

    async fn store_chunk(
        &self,
        on: &impl Queries,
        batch: &[Sent],
        chunk: &[usize],
        stored: &mut [bool],
    ) -> Result<(), giong_postgres::Error> {
        let all = || chunk.iter().map(|&i| &batch[i].message);
        let to: Vec<&str> = all().map(|m| &*m.to).collect();
        let topics: Vec<&str> = all().map(|m| &*m.topic).collect();
        let keys: Vec<Option<&str>> = all().map(|m| m.key.as_deref()).collect();
        let data: Vec<Bytes> = all().map(|m| Bytes(&m.data)).collect();
        // One for all: if this worker had to register again with some of
        // them on their way, all that workflows sent are refused, and those
        // that it has now send again.
        let sent = chunk.iter().map(|&i| &batch[i]);
        let owner = sent.map(|s| s.owner).min().unwrap_or(0);
        let mut params: Vec<&dyn ToSql> = vec![&to, &topics, &keys, &data, &owner];
        let told;
        if self.notify.get() {
            // Sorted by workflow, so each is there once.
            let mut ids: Vec<u64> = to.iter().map(|to| news_id(to)).collect();
            ids.dedup();
            told = payloads(ids);
            params.push(&told);
        }
        let rows = on
            .rows(known(&self.tables).send(self.notify.get()), &params)
            .await?;
        for r in &rows {
            let (n, lost): (i64, bool) = (r.get(0)?, r.get(1)?);
            let i = chunk[n as usize - 1];
            batch[i].lost.set(lost);
            stored[i] = !lost;
        }
        Ok(())
    }
}

impl Tables {
    /// The statement that stores messages, and returns the places in the
    /// batch of those whose workflow runs or had a message with the same key,
    /// and of those that it refused, each with whether it did.
    fn send(&self, notify: bool) -> &str {
        let Tables {
            workflows,
            inbox,
            workers,
            ..
        } = self;
        self.send[usize::from(notify)].get_or_init(|| {
            let (tell, told) = if notify {
                (
                    format!(
                        ", n AS (SELECT pg_notify('{CHANNEL}', p) FROM unnest($6::text[]) AS p
                         WHERE EXISTS (SELECT 1 FROM i))"
                    ),
                    ", (SELECT count(*) FROM n)",
                )
            } else {
                (String::new(), "")
            };
            // Every part of a WITH sees the tables as they were before it: `i`
            // says what was stored now, the last line what was there.
            //
            // So it takes no lock to tell whether the workflows that send are
            // still this worker's, which they are until another one takes the
            // first of them, and ends the lease for good with that. If one of
            // them has sent the same message elsewhere by now, and nobody was
            // there to get it, then a statement that sees somebody there sees
            // that this worker was replaced as well. (What it does not see is
            // a worker that sent the same again itself, because the answer
            // was lost with the connection, when the server only begins with
            // the first after that.)
            format!(
                "WITH m AS (
                 SELECT v.*, w.run, w.finished, (starts_with(v.once, '{BY_A_STEP}') AND (
                     SELECT until > 0 FROM {workers} WHERE id = $5
                 ) IS NOT TRUE) IS TRUE AS lost
                 FROM unnest({}, {}, {}, {}) WITH ORDINALITY
                      AS v (key, topic, once, data, n),
                 LATERAL (SELECT run, finished FROM {workflows} WHERE key = v.key LIMIT 1) w
             ), i AS (
                 INSERT INTO {inbox} (run, topic, once, data)
                 SELECT run, topic, once, data FROM m
                 WHERE finished IS NULL AND NOT lost ORDER BY n
                 ON CONFLICT DO NOTHING RETURNING run
             ){tell}
             SELECT n, lost{told} FROM m WHERE lost OR finished IS NULL OR once IS NOT NULL AND (
                 SELECT b.id FROM {inbox} b WHERE b.run = m.run AND b.once = m.once
             ) IS NOT NULL",
                unseen(1, "text"),
                unseen(2, "text"),
                unseen(3, "text"),
                unseen(4, "bytea")
            )
        })
    }
}

impl Backend for Writer {
    type Item = Item;

    fn refused(item: &Item) -> Error {
        match item {
            Item::Start { start, .. } => Error::already_started(&start.key),
            Item::Step { start, record, .. } | Item::Finish { start, record, .. } => {
                Error::conflict(&start.key, record.seq)
            }
        }
    }

    async fn commit(&self, batch: &[Item]) -> Result<Vec<bool>, Error> {
        // In the order of their places, so that two journals that write
        // some of the same places wait for each other's rows in one order.
        let mut order: Vec<usize> = (0..batch.len()).collect();
        order.sort_by_key(|&i| batch[i].place());
        // Of two items at one place only the first is sent: the row that
        // comes back is its row and nobody else's.
        order.dedup_by_key(|i| batch[*i].place());
        let chunks = chunks(order, |i| batch[i].len());
        let written = together(async || {
            // The places of records are free, unless two executions of a
            // workflow met or an answer was lost. Then the statement fails,
            // and is made again in the form that passes over what is there,
            // which costs nearly twice as much.
            match self.store(batch, &chunks, RECORDS_ARE_NEW).await {
                Err(e) if e.server_code() == Some("23505") => {
                    self.store(batch, &chunks, SOME_ARE_THERE).await
                }
                result => result,
            }
        });
        let written = written.await.map_err(Error::journal)?;
        for (item, written) in batch.iter().zip(&written) {
            let ended = match item {
                Item::Finish { start, .. } => Some(start),
                Item::Start { start, outcome, .. } => outcome.as_ref().map(|_| start),
                Item::Step { .. } => None,
            };
            if let (Some(start), true) = (ended, written) {
                self.finished(&start.key);
            }
        }
        Ok(written)
    }
}

impl Writer {
    /// Writes the items of `batch`; says for each whether it was written.
    /// `records` is [`RECORDS_ARE_NEW`] or [`SOME_ARE_THERE`].
    async fn store(
        &self,
        batch: &[Item],
        chunks: &[Vec<usize>],
        records: usize,
    ) -> Result<Vec<bool>, giong_postgres::Error> {
        let tables = known(&self.tables);
        let mut written = vec![false; batch.len()];
        if let [chunk] = chunks {
            // One statement in a transaction of its own: one round trip.
            write(&self.pool, tables, batch, chunk, records, &mut written).await?;
        } else {
            let mut c = self.pool.get().await?;
            let tx = c.transaction().await?;
            let brief = brief(largest(chunks, |i| batch[i].len()));
            tx.batch_execute(&brief).await?;
            for chunk in chunks {
                write(&*tx, tables, batch, chunk, records, &mut written).await?;
            }
            tx.commit().await?;
        }
        Ok(written)
    }
}

/// What an item writes to: no two items of one place are both written.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Target<'a> {
    Workflow(&'a str),
    Record(u128, u32),
}

impl Item {
    fn place(&self) -> Target<'_> {
        match self {
            Item::Start { start, .. } => Target::Workflow(&start.key),
            Item::Step { start, record, .. } | Item::Finish { start, record, .. } => {
                Target::Record(start.run, record.seq)
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            Item::Start { start, outcome, .. } => {
                start.input.len() + outcome.as_ref().map_or(0, Vec::len)
            }
            Item::Step { record, .. } | Item::Finish { record, .. } => {
                record.name.len() + record.data.len()
            }
        }
    }
}

/// Where a statement runs.
trait Queries {
    async fn rows(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<Vec<Row>, giong_postgres::Error>;

    /// The number of rows it wrote.
    async fn count(&self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, giong_postgres::Error>;
}

impl Queries for Pool {
    async fn rows(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<Vec<Row>, giong_postgres::Error> {
        self.query(sql, params).await
    }

    async fn count(&self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, giong_postgres::Error> {
        self.execute(sql, params).await
    }
}

impl Queries for Client {
    async fn rows(
        &self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<Vec<Row>, giong_postgres::Error> {
        self.query(sql, params).await
    }

    async fn count(&self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, giong_postgres::Error> {
        self.execute(sql, params).await
    }
}

const STARTS: usize = 1;
/// Records that take no message.
const RECORDS: usize = 2;
/// Records with the message that each takes.
const TAKES: usize = 4;
const FINISHES: usize = 8;
/// Beside the parts of a statement: it fails (23505) if a record's place is
/// taken,
const RECORDS_ARE_NEW: usize = 0;
/// or passes over the records whose place is taken.
const SOME_ARE_THERE: usize = 16;

impl Tables {
    /// The statement that writes the `parts` of a batch (a sum of [`STARTS`],
    /// [`RECORDS`], [`TAKES`] and [`FINISHES`]) and returns the part, run and
    /// place of each row it wrote; of the [`RECORDS`] only if the sum has
    /// [`SOME_ARE_THERE`], since otherwise it writes them all or fails. Made
    /// once each, so that the prepared statements are reused.
    fn write(&self, parts: usize) -> &str {
        let Tables {
            workflows,
            steps,
            inbox,
            ..
        } = self;
        self.write[parts].get_or_init(|| {
            let mut n = 0;
            let mut p = || {
                n += 1;
                n
            };
            let mut with = Vec::new();
            let mut select = Vec::new();
            let mut alone = None;
            let some_are_there = parts & SOME_ARE_THERE != 0;
            if parts & STARTS != 0 {
                with.push(format!(
                    "s AS (INSERT INTO {workflows} (key, run, owner, input, finished, outcome)
                     SELECT key, run, owner, input,
                            CASE WHEN outcome IS NOT NULL THEN {NOW} END, outcome
                     FROM unnest(${}::text[], ${}::uuid[], ${}::bigint[], ${}::bytea[], ${}::bytea[])
                          AS v (key, run, owner, input, outcome)
                     ON CONFLICT DO NOTHING RETURNING run)",
                    p(),
                    p(),
                    p(),
                    p(),
                    p()
                ));
                select.push(format!("SELECT {STARTS} AS part, run, 0 AS seq FROM s"));
            }
            if parts & RECORDS != 0 {
                // `ON CONFLICT` looks for each record before it writes it, and
                // writes each to the log twice; and `unnest` of them all in
                // `FROM` keeps the values of each array in a store of its own
                // before the first row comes.
                let on_conflict = match some_are_there {
                    true => "ON CONFLICT DO NOTHING RETURNING run, seq",
                    false => "",
                };
                let insert = format!(
                    "INSERT INTO {steps} (run, seq, name, data)
                     SELECT unnest({}), unnest({}), unnest({}), unnest({}) {on_conflict}",
                    unseen(p(), "uuid"),
                    unseen(p(), "int"),
                    unseen(p(), "text"),
                    unseen(p(), "bytea")
                );
                if some_are_there {
                    select.push(format!("SELECT {RECORDS} AS part, run, seq FROM r"));
                } else if parts & (STARTS | FINISHES | TAKES) == 0 {
                    // Nothing else has rows to return.
                    alone = Some(insert.clone());
                }
                if alone.is_none() {
                    with.push(format!("r AS ({insert})"));
                }
            }
            if parts & TAKES != 0 {
                // A message goes with the record that has it: another execution
                // may have recorded something else at that place, and the
                // message is still to be received then.
                //
                // And it goes to the worker that has the workflow: one that
                // was replaced and does not know yet would take what its
                // successor waits for, which would wait on. The lock keeps the
                // workflow this worker's until its records are there for a
                // successor to read.
                //
                // As one condition, `run` and `owner` fit no index, nor do
                // `run` and `once`, and that of `key` and that of `id` are
                // left: the one of the messages with a `once` has all that
                // the workflow got.
                let (keys, runs, seqs) =
                    (unseen(p(), "text"), unseen(p(), "uuid"), unseen(p(), "int"));
                let (names, data) = (unseen(p(), "text"), unseen(p(), "bytea"));
                let (owners, ids) = (unseen(p(), "bigint"), unseen(p(), "bigint"));
                let (there, recorded) = match some_are_there {
                    true => (
                        "ON CONFLICT DO NOTHING",
                        "WHERE EXISTS (SELECT 1 FROM k WHERE k.run = l.run AND k.seq = l.seq)",
                    ),
                    false => ("", ""),
                };
                with.push(format!(
                    "l AS MATERIALIZED (
                         SELECT v.*
                         FROM unnest({keys}, {runs}, {seqs}, {names}, {data}, {owners}, {ids})
                              AS v (key, run, seq, name, data, owner, id),
                         LATERAL (
                             SELECT 1 FROM {workflows} w WHERE w.key = v.key
                             AND (w.run = v.run AND w.owner = v.owner) IS TRUE FOR SHARE
                         ) w
                     ), k AS (
                         INSERT INTO {steps} (run, seq, name, data)
                         SELECT run, seq, name, data FROM l {there} RETURNING run, seq
                     ), v AS MATERIALIZED (
                         SELECT l.run, l.id FROM l {recorded}
                     ), d AS (
                         DELETE FROM {inbox} WHERE ctid = ANY(ARRAY(SELECT (
                             SELECT b.ctid FROM {inbox} b
                             WHERE b.id = v.id AND b.run = v.run AND b.once IS NULL
                         ) FROM v))
                     ), o AS (
                         UPDATE {inbox} SET consumed = true WHERE ctid = ANY(ARRAY(SELECT (
                             SELECT b.ctid FROM {inbox} b
                             WHERE b.id = v.id AND (b.run = v.run AND b.once IS NOT NULL) IS TRUE
                         ) FROM v))
                     )"
                ));
                select.push(format!("SELECT {TAKES} AS part, run, seq FROM k"));
            }
            if parts & FINISHES != 0 {
                // Each workflow is looked up by itself, and updated where it was
                // found: the planner could take the whole for a join, and read a
                // table or an index from end to end for it.
                //
                // The workflow's place must still be free, and the workflow this
                // worker's: one that was replaced and runs other code than its
                // successor would end the workflow under it.
                let (keys, runs, seqs) =
                    (unseen(p(), "text"), unseen(p(), "uuid"), unseen(p(), "int"));
                let (owners, outcomes) = (unseen(p(), "bigint"), unseen(p(), "bytea"));
                // The records of the same workflow first: once this statement
                // has written its row, `l` finds none to lock.
                let last = match parts & TAKES {
                    0 => "",
                    _ => "AND (SELECT count(*) FROM k) IS NOT NULL",
                };
                with.push(format!(
                    "e AS MATERIALIZED (
                         SELECT v.*, (SELECT w.ctid FROM {workflows} w WHERE w.key = v.key) AS at
                         FROM unnest({keys}, {runs}, {seqs}, {owners}, {outcomes})
                              AS v (key, run, seq, owner, outcome)
                         WHERE (
                             SELECT o.seq FROM {steps} o WHERE o.run = v.run AND o.seq = v.seq
                         ) IS NULL
                     ), f AS (
                         UPDATE {workflows} w
                         SET finished = {NOW}, outcome = e.outcome, owner = NULL
                         FROM e WHERE w.ctid = e.at AND w.run = e.run
                         AND (w.finished IS NULL AND w.owner = e.owner) IS TRUE {last}
                         RETURNING w.run, e.seq
                     )"
                ));
                select.push(format!("SELECT {FINISHES} AS part, run, seq FROM f"));
            }
            let main = alone.unwrap_or_else(|| select.join(" UNION ALL "));
            if with.is_empty() {
                return main;
            }
            format!("WITH {} {main}", with.join(", "))
        })
    }

    /// The statement that writes one item alone, one with `part` of
    /// [`STARTS`] to [`FINISHES`]: a row or none, or an error for a record whose
    /// place is taken. A batch of one is common, and costs the server half as
    /// much this way.
    fn write_one(&self, part: usize) -> &str {
        let Tables {
            workflows,
            steps,
            inbox,
            ..
        } = self;
        self.write_one[part.ilog2() as usize].get_or_init(|| match part {
            STARTS => format!(
                "INSERT INTO {workflows} (key, run, owner, input, finished, outcome)
                 VALUES ($1, $2, $3, $4, CASE WHEN $5::bytea IS NOT NULL THEN {NOW} END, $5)
                 ON CONFLICT DO NOTHING"
            ),
            RECORDS => {
                format!("INSERT INTO {steps} (run, seq, name, data) VALUES ($1, $2, $3, $4)")
            }
            TAKES => format!(
                "WITH w AS MATERIALIZED (
                     SELECT 1 FROM {workflows}
                     WHERE key = $6 AND (run = $1 AND owner = $7) IS TRUE FOR SHARE
                 ), d AS (
                     DELETE FROM {inbox} WHERE id = $5 AND run = $1 AND once IS NULL
                     AND EXISTS (SELECT 1 FROM w)
                 ), o AS (
                     UPDATE {inbox} SET consumed = true
                     WHERE id = $5 AND (run = $1 AND once IS NOT NULL) IS TRUE
                     AND EXISTS (SELECT 1 FROM w)
                 )
                 INSERT INTO {steps} (run, seq, name, data)
                 SELECT $1, $2::int, $3::text, $4::bytea FROM w"
            ),
            // What `write` asks for, of one key: any index finds one row.
            _ => format!(
                "UPDATE {workflows} SET finished = {NOW}, outcome = $5, owner = NULL
                 WHERE key = $1 AND run = $2 AND owner = $4 AND finished IS NULL
                 AND NOT EXISTS (SELECT 1 FROM {steps} o WHERE o.run = $2 AND o.seq = $3)"
            ),
        })
    }

    /// Whether there is a workflow of a key.
    fn is_there(&self) -> &str {
        let Tables { workflows, .. } = self;
        self.is_there
            .get_or_init(|| format!("SELECT 1 FROM {workflows} WHERE key = $1"))
    }

    /// The statement that a step's transaction ends with. It fails if the
    /// workflow is not this worker's any more: whoever took it over may have
    /// run the step, finished the workflow and forgotten it, and then
    /// nothing else tells that the step was done. The lock keeps the workflow
    /// this worker's until the transaction is over: one that took it over in
    /// between would not see the step, and do it again.
    fn step(&self) -> &str {
        let Tables {
            workflows, steps, ..
        } = self;
        self.step.get_or_init(|| {
            format!(
                "INSERT INTO {steps} (run, seq, name, data) VALUES ((
                     SELECT run FROM {workflows} WHERE key = $5 AND run = $1 AND owner = $6
                     FOR SHARE
                 ), $2, $3, $4)"
            )
        })
    }

    /// The same, for the first step of a workflow whose start is not in the
    /// journal yet.
    fn start_and_step(&self) -> &str {
        let Tables {
            workflows, steps, ..
        } = self;
        self.start_and_step.get_or_init(|| {
            format!(
                "WITH w AS (INSERT INTO {workflows} (key, run, owner, input)
                     VALUES ($5, $1, $6, $7))
                 INSERT INTO {steps} (run, seq, name, data) VALUES ($1, $2, $3, $4)"
            )
        })
    }

    /// The workers after `$2` whose lease ran out and who left a workflow
    /// that has a name of `$1`, or nothing at all: then their row can go.
    fn gone(&self) -> &str {
        let Tables {
            workflows, workers, ..
        } = self;
        self.gone.get_or_init(|| {
            // One entry of the index of unfinished workflows for each name,
            // the first from the name's `/` on: it is one of them, or there
            // is none. So neither what the worker left of other names is read,
            // nor what others have, and no other index fits, whatever the
            // planner takes the table to be like. And as values: it could take
            // an `EXISTS` for a join, and read them all for it.
            format!(
                "SELECT d.id FROM {workers} d WHERE d.until <= {NOW} AND d.id > $2 AND (
                     ({}) IS NULL OR (
                         SELECT true FROM unnest($1::text[]) AS name, LATERAL (
                             SELECT w.owner, w.key FROM {workflows} w
                             WHERE w.finished IS NULL AND (w.owner, w.key) >= (d.id, name || '/')
                             ORDER BY w.owner, w.key LIMIT 1
                         ) w WHERE w.owner = d.id AND split_part(w.key, '/', 1) = name LIMIT 1
                     )
                 )",
                first_of(workflows, "d.id")
            )
        })
    }
}

/// The query for an unfinished workflow of any name that has the owner
/// `owner`.
fn first_of(workflows: &str, owner: &str) -> String {
    format!(
        "SELECT w.key FROM {workflows} w
         WHERE w.finished IS NULL AND w.owner = ANY(ARRAY[{owner}])
         ORDER BY w.owner, w.key LIMIT 1"
    )
}

/// Parameter `n`, an array of `of`, for a statement that finds rows by it.
///
/// PostgreSQL plans a statement again for every execution as long as that
/// looks cheaper than one plan for all. With the few keys of a small batch it
/// does, and planning then takes longer than the rest of the statement; with
/// the many of a large one the planner may read the whole of a table for them
/// that it would otherwise go through by an index. Behind a `SELECT` it sees
/// neither the keys nor how many there are: it takes them for ten, both plans
/// cost the same, and it keeps the one.
fn unseen(n: usize, of: &str) -> String {
    format!("(SELECT ${n}::{of}[])::{of}[]")
}

/// Who has a workflow that starts: nobody one that has ended.
fn owner_of(owner: i64, outcome: &Option<Vec<u8>>) -> Option<i64> {
    outcome.is_none().then_some(owner)
}

/// Writes one item, and says whether it was written.
async fn write_one(
    on: &impl Queries,
    tables: &Tables,
    item: &Item,
) -> Result<bool, giong_postgres::Error> {
    let rows = match item {
        Item::Start {
            start,
            owner,
            outcome,
        } => {
            let (key, run, input) = (&*start.key, RunId(start.run), &*start.input);
            let owner = owner_of(*owner, outcome);
            let params: [&dyn ToSql; 5] = [&key, &run, &owner, &input, outcome];
            on.count(tables.write_one(STARTS), &params).await?
        }
        Item::Step {
            start,
            record,
            owner,
        } => {
            let (run, seq, name) = (RunId(start.run), record.seq as i32, &*record.name);
            match record.takes.map(|id| id as i64) {
                None => {
                    let params: [&dyn ToSql; 4] = [&run, &seq, &name, &record.data];
                    on.count(tables.write_one(RECORDS), &params).await?
                }
                Some(id) => {
                    let (key, data) = (&*start.key, &record.data);
                    let params: [&dyn ToSql; 7] = [&run, &seq, &name, data, &id, &key, owner];
                    on.count(tables.write_one(TAKES), &params).await?
                }
            }
        }
        Item::Finish {
            start,
            record,
            owner,
        } => {
            let (key, run, seq) = (&*start.key, RunId(start.run), record.seq as i32);
            let params: [&dyn ToSql; 5] = [&key, &run, &seq, owner, &record.data];
            on.count(tables.write_one(FINISHES), &params).await?
        }
    };
    Ok(rows == 1)
}

/// Writes the items `chunk` of `batch`, and marks those that were written.
/// `records` is [`RECORDS_ARE_NEW`] or [`SOME_ARE_THERE`].
async fn write(
    on: &impl Queries,
    tables: &Tables,
    batch: &[Item],
    chunk: &[usize],
    records: usize,
    written: &mut [bool],
) -> Result<(), giong_postgres::Error> {
    if let (&[i], RECORDS_ARE_NEW) = (chunk, records) {
        written[i] = write_one(on, tables, &batch[i]).await?;
        return Ok(());
    }
    let (mut keys, mut runs, mut owners, mut inputs) = (vec![], vec![], vec![], vec![]);
    let mut ended = vec![];
    // Most of what a batch holds is steps.
    let most = chunk.len();
    let (mut step_runs, mut seqs) = (Vec::with_capacity(most), Vec::with_capacity(most));
    let (mut names, mut values) = (Vec::with_capacity(most), Vec::with_capacity(most));
    let (mut done_keys, mut done_runs, mut done_seqs) = (vec![], vec![], vec![]);
    let (mut done_by, mut outcomes) = (vec![], vec![]);
    let (mut take_keys, mut take_runs, mut take_seqs) = (vec![], vec![], vec![]);
    let (mut take_names, mut take_values) = (vec![], vec![]);
    let (mut take_by, mut taken) = (vec![], vec![]);
    for &i in chunk {
        match &batch[i] {
            Item::Start {
                start,
                owner,
                outcome,
            } => {
                keys.push(&*start.key);
                runs.push(RunId(start.run));
                owners.push(owner_of(*owner, outcome));
                inputs.push(Bytes(&start.input));
                ended.push(outcome.as_deref().map(Bytes));
            }
            Item::Step {
                start,
                record,
                owner,
            } => match record.takes {
                None => {
                    step_runs.push(RunId(start.run));
                    seqs.push(record.seq as i32);
                    names.push(&*record.name);
                    values.push(Bytes(&record.data));
                }
                Some(id) => {
                    take_keys.push(&*start.key);
                    take_runs.push(RunId(start.run));
                    take_seqs.push(record.seq as i32);
                    take_names.push(&*record.name);
                    take_values.push(Bytes(&record.data));
                    take_by.push(*owner);
                    taken.push(id as i64);
                }
            },
            Item::Finish {
                start,
                record,
                owner,
            } => {
                done_keys.push(&*start.key);
                done_runs.push(RunId(start.run));
                done_seqs.push(record.seq as i32);
                done_by.push(*owner);
                outcomes.push(Bytes(&record.data));
            }
        }
    }
    let mut parts = records;
    let mut params: Vec<&dyn ToSql> = Vec::with_capacity(24);
    if !keys.is_empty() {
        parts |= STARTS;
        params.extend([&keys as &dyn ToSql, &runs, &owners, &inputs, &ended]);
    }
    if !step_runs.is_empty() {
        parts |= RECORDS;
        params.extend([&step_runs as &dyn ToSql, &seqs, &names, &values]);
    }
    if !taken.is_empty() {
        parts |= TAKES;
        params.extend([&take_keys as &dyn ToSql, &take_runs, &take_seqs]);
        params.extend([&take_names as &dyn ToSql, &take_values]);
        params.extend([&take_by as &dyn ToSql, &taken]);
    }
    if !done_keys.is_empty() {
        parts |= FINISHES;
        params.extend([&done_keys as &dyn ToSql, &done_runs, &done_seqs]);
        params.extend([&done_by as &dyn ToSql, &outcomes]);
    }
    let rows = on.rows(tables.write(parts), &params).await?;
    let not_told = match records {
        RECORDS_ARE_NEW => step_runs.len(),
        _ => 0,
    };
    if rows.len() + not_told == chunk.len() {
        for &i in chunk {
            written[i] = true;
        }
        return Ok(());
    }
    let mut there = HashSet::with_capacity(rows.len());
    for r in &rows {
        there.insert((
            r.get::<i32>(0)? as usize,
            r.get::<RunId>(1)?.0,
            r.get::<i32>(2)? as u32,
        ));
    }
    for &i in chunk {
        written[i] = there.contains(&match &batch[i] {
            Item::Start { start, .. } => (STARTS, start.run, 0),
            Item::Step { start, record, .. } if record.takes.is_some() => {
                (TAKES, start.run, record.seq)
            }
            Item::Step { .. } if records == RECORDS_ARE_NEW => {
                written[i] = true;
                continue;
            }
            Item::Step { start, record, .. } => (RECORDS, start.run, record.seq),
            Item::Finish { start, record, .. } => (FINISHES, start.run, record.seq),
        });
    }
    Ok(())
}

/// Bytes as an element of an array parameter: a slice of numbers would be an
/// array itself.
struct Bytes<'a>(&'a [u8]);

impl ToSql for Bytes<'_> {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, giong_postgres::Error> {
        self.0.to_sql(ty, out)
    }
}

/// The value of column `column` in the one row that `from` (a table and its
/// `WHERE`, with the parameters `keys`) names, read in slices that fit into
/// a result ([`Config::max_result_size`](giong_postgres::Config::max_result_size));
/// `None` if there is no such row, or no longer.
async fn large_value(
    j: &PgJournal,
    column: &str,
    from: &str,
    keys: &[&dyn ToSql],
) -> Result<Option<Vec<u8>>, Error> {
    let n = keys.len();
    let sql = format!(
        "SELECT substring({column} FROM ${} FOR ${}) FROM {from}",
        n + 1,
        n + 2
    );
    let mut data = Vec::new();
    let mut slice: i32 = 16 << 20;
    loop {
        let at = data.len() as i32 + 1;
        let mut params = keys.to_vec();
        params.extend([&at as &dyn ToSql, &slice]);
        match j.ask(&sql, &params).await {
            Ok(rows) => {
                let Some(row) = rows.first() else {
                    return Ok(None);
                };
                let Some(got) = get::<Option<Vec<u8>>>(row, 0)? else {
                    return Ok(None);
                };
                data.extend_from_slice(&got);
                if got.len() < slice as usize {
                    return Ok(Some(data));
                }
            }
            Err(e) if e.kind() == ErrorKind::TooLarge && slice > 1024 => slice /= 2,
            Err(e) => return Err(Error::journal(e)),
        }
    }
}

/// `column` of workflow `key`, `None` if there is no such row or no value.
async fn value(j: &PgJournal, column: &str, key: &Key) -> Result<Option<Vec<u8>>, Error> {
    let from = format!("{} WHERE key = $1", j.tables().workflows);
    let sql = format!("SELECT {column} FROM {from}");
    match j.ask(&sql, &[&&**key]).await {
        Ok(rows) => rows.first().map_or(Ok(None), |row| get(row, 0)),
        Err(e) if e.kind() == ErrorKind::TooLarge => {
            large_value(j, column, &from, &[&&**key]).await
        }
        Err(e) => Err(Error::journal(e)),
    }
}

impl PgJournal {
    /// The workflows `keys` with their records, those of them that are
    /// unfinished and this worker's.
    async fn read(&self, keys: &[Key]) -> Result<Vec<Loaded>, Error> {
        let mut out = Vec::with_capacity(keys.len());
        let mut todo = vec![keys.to_vec()];
        while let Some(mut keys) = todo.pop() {
            match self.read_together(&keys).await {
                Ok(loaded) => out.extend(loaded),
                Err(e) if e.kind() == ErrorKind::TooLarge => {
                    if keys.len() > 1 {
                        let second = keys.split_off(keys.len() / 2);
                        todo.extend([second, keys]);
                    } else {
                        out.extend(self.read_piecewise(&keys[0]).await?);
                    }
                }
                Err(e) => return Err(Error::journal(e)),
            }
        }
        Ok(out)
    }

    async fn read_together(&self, keys: &[Key]) -> Result<Vec<Loaded>, giong_postgres::Error> {
        let Tables {
            workflows, steps, ..
        } = self.tables();
        let keys: Vec<&str> = keys.iter().map(|k| &**k).collect();
        let me = self.owner.get();
        let rows = self
            .ask(
                &format!(
                    "SELECT key, run, input FROM {workflows}
                     WHERE key = ANY($1::text[]) AND (owner = $2 AND finished IS NULL) IS TRUE"
                ),
                &[&keys, &me],
            )
            .await?;
        let mut loaded = Vec::with_capacity(rows.len());
        let mut runs = Vec::with_capacity(rows.len());
        let mut at = HashMap::with_capacity(rows.len());
        for r in &rows {
            let run: RunId = r.get(1)?;
            at.insert(run, loaded.len());
            runs.push(run);
            loaded.push(Loaded {
                start: Start {
                    key: r.get::<&str>(0)?.into(),
                    run: run.0,
                    input: r.get::<&[u8]>(2)?.into(),
                },
                records: Vec::new(),
            });
        }
        let rows = self
            .ask(
                &format!(
                    "SELECT run, seq, name, data FROM {steps}
                     WHERE run = ANY($1::uuid[]) ORDER BY run, seq"
                ),
                &[&runs],
            )
            .await?;
        for r in &rows {
            if let Some(&i) = at.get(&r.get::<RunId>(0)?) {
                loaded[i].records.push(Record {
                    seq: r.get::<i32>(1)? as u32,
                    kind: Kind::Step,
                    name: r.get::<&str>(2)?.into(),
                    data: r.get(3)?,
                    takes: None,
                });
            }
        }
        Ok(loaded)
    }

    /// One workflow whose input and records together are more than a result
    /// may be, value by value.
    async fn read_piecewise(&self, key: &Key) -> Result<Option<Loaded>, Error> {
        let Tables {
            workflows, steps, ..
        } = self.tables();
        let me = self.owner.get();
        let rows = self
            .query(
                &format!(
                    "SELECT run FROM {workflows}
                     WHERE key = $1 AND owner = $2 AND finished IS NULL"
                ),
                &[&&**key, &me],
            )
            .await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let run: RunId = get(row, 0)?;
        let Some(input) = value(self, "input", key).await? else {
            return Ok(None);
        };
        // As many records at a time as fit, one by one where they are large.
        let page = format!(
            "SELECT seq, name, data FROM {steps} WHERE run = $1 AND seq > $2 ORDER BY seq LIMIT $3"
        );
        let one = format!(
            "SELECT seq, name FROM {steps} WHERE run = $1 AND seq > $2 ORDER BY seq LIMIT 1"
        );
        let mut records: Vec<Record> = Vec::new();
        let mut limit = 4096i64;
        loop {
            let last = records.last().map_or(-1, |r| r.seq as i32);
            let step = |r: &Row, data: Vec<u8>| -> Result<Record, Error> {
                Ok(Record {
                    seq: get::<i32>(r, 0)? as u32,
                    kind: Kind::Step,
                    name: get::<&str>(r, 1)?.into(),
                    data,
                    takes: None,
                })
            };
            match self.ask(&page, &[&run, &last, &limit]).await {
                Ok(rows) => {
                    for r in &rows {
                        records.push(step(r, get(r, 2)?)?);
                    }
                    if (rows.len() as i64) < limit {
                        break;
                    }
                    limit = (limit * 2).min(4096);
                }
                Err(e) if e.kind() == ErrorKind::TooLarge && limit > 1 => limit /= 2,
                Err(e) if e.kind() == ErrorKind::TooLarge => {
                    let rows = self.query(&one, &[&run, &last]).await?;
                    let Some(r) = rows.first() else { break };
                    let from = format!("{steps} WHERE run = $1 AND seq = $2");
                    let seq: i32 = get(r, 0)?;
                    let Some(data) = large_value(self, "data", &from, &[&run, &seq]).await? else {
                        return Ok(None);
                    };
                    records.push(step(r, data)?);
                    limit = 16;
                }
                Err(e) => return Err(Error::journal(e)),
            }
        }
        Ok(Some(Loaded {
            start: Start {
                key: key.clone(),
                run: run.0,
                input: input.into(),
            },
            records,
        }))
    }

    /// Runs `sql`, which deletes at most `most` workflows that finished `age`
    /// milliseconds ago or before, and returns how many it were.
    async fn forget_some(
        &self,
        sql: &str,
        age: i64,
        most: i64,
    ) -> Result<i64, giong_postgres::Error> {
        let mut c = self.pool().get().await?;
        let tx = c.transaction().await?;
        // Through the primary keys. Where a few workflows have most of the
        // records, the planner would take any thousand workflows to have
        // most of them too, and read the whole table for each batch.
        let begin = format!("SET LOCAL enable_seqscan = off; {}", brief(0));
        tx.batch_execute(&begin).await?;
        let n = tx.query_one(sql, &[&age, &most]).await?.get(0)?;
        tx.commit().await?;
        Ok(n)
    }

    /// This worker's lease is over, and others look for what it leaves: also
    /// if they have done so before, and deleted its row, since it may have
    /// started a workflow without knowing that.
    async fn give_up(&self) -> Result<(), Error> {
        let Tables { workers, .. } = self.tables();
        let me = self.owner.get();
        if me == 0 {
            return Ok(());
        }
        let sql = format!(
            "INSERT INTO {workers} (id, until) VALUES ($1, 0)
             ON CONFLICT (id) DO UPDATE SET until = 0"
        );
        self.write(&sql, &[&me]).await.map(|_| ())
    }

    /// Gives every owner of an unfinished workflow that has no row one, as of
    /// a worker that is gone: it started the workflow after its row was
    /// deleted, and then crashed.
    async fn find_lost(&self) -> Result<(), Error> {
        let Tables {
            workflows, workers, ..
        } = self.tables();
        // From owner to owner in the index, not through all that wait.
        let sql = format!(
            "INSERT INTO {workers} (id, until)
             WITH RECURSIVE o (owner) AS (
                 (SELECT owner FROM {workflows} WHERE finished IS NULL AND owner IS NOT NULL
                  ORDER BY owner, key LIMIT 1)
                 UNION ALL
                 SELECT (SELECT w.owner FROM {workflows} w
                         WHERE w.finished IS NULL AND w.owner > o.owner
                         ORDER BY w.owner, w.key LIMIT 1)
                 FROM o WHERE o.owner IS NOT NULL
             )
             SELECT owner, 0 FROM o WHERE owner IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM {workers} k WHERE k.id = o.owner)
             ON CONFLICT DO NOTHING"
        );
        self.write(&sql, &[]).await.map(|_| ())
    }

    /// Makes workflows of the next worker after `after` whose lease ran out
    /// this worker's; returns that worker and their keys.
    async fn take_over(
        &self,
        names: &[String],
        max: usize,
        after: i64,
    ) -> Result<Option<(i64, Vec<Key>)>, Error> {
        let Tables {
            workflows, workers, ..
        } = self.tables();
        let me = self.owner.get();
        let mut c = self.pool().get().await.map_err(Error::journal)?;
        let tx = c.transaction().await.map_err(Error::journal)?;
        // What follows locks a row and then reads what others did before that.
        // And it goes along an index: a planner that knows nothing of the
        // table yet may sort all that the dead worker had, for each part.
        tx.batch_execute(&format!(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; {};
             SET LOCAL enable_sort = off",
            brief(0)
        ))
        .await
        .map_err(Error::journal)?;
        // This worker's row first, shared: nobody can take this one over
        // while it takes over from another. Nor can this worker renew its
        // lease meanwhile, so that nothing after this may wait.
        let alive = tx
            .query(
                &format!("SELECT 1 FROM {workers} WHERE id = $1 AND until > {NOW} FOR SHARE"),
                &[&me],
            )
            .await
            .map_err(Error::journal)?;
        if alive.is_empty() {
            return Ok(None);
        }
        // The lock on the dead worker's row decides who takes its workflows,
        // and holds back a renewal, which then finds `until` at 0. The clock
        // goes on between two statements: this worker's own lease may be over
        // by this one.
        let dead = tx
            .query_opt(
                &format!(
                    "{} AND d.id <> $3 ORDER BY d.id LIMIT 1 FOR UPDATE SKIP LOCKED",
                    self.tables().gone()
                ),
                &[&names, &after, &me],
            )
            .await
            .map_err(Error::journal)?;
        let Some(dead) = dead else {
            return Ok(None);
        };
        let dead: i64 = get(&dead, 0)?;
        // Of each name, from its `/` to the character after that.
        //
        // The dead worker may write a record of a workflow just now, or was
        // suspended while it did: that one is left for the next look.
        let rows = tx
            .query(
                &format!(
                    "UPDATE {workflows} SET owner = $1, stuck = NULL WHERE key = ANY(ARRAY(
                         SELECT w.key FROM unnest($3::text[]) AS name, LATERAL (
                             SELECT w.key FROM {workflows} w
                             WHERE w.finished IS NULL AND w.owner = ANY(ARRAY[$2::bigint])
                             AND w.key >= name || '/' AND w.key < name || '0'
                             ORDER BY w.owner, w.key LIMIT $4 FOR NO KEY UPDATE SKIP LOCKED
                         ) w LIMIT $4
                     )) AND (owner = $2 AND finished IS NULL) IS TRUE RETURNING key"
                ),
                &[&me, &dead, &names, &(max as i64)],
            )
            .await
            .map_err(Error::journal)?;
        let mut keys: Vec<Key> = Vec::with_capacity(rows.len());
        for r in &rows {
            keys.push(get::<&str>(r, 0)?.into());
        }
        // Its lease is not to be renewed after that.
        let sql = match keys.len() {
            0 => None,
            _ => Some(format!("UPDATE {workers} SET until = 0 WHERE id = $1")),
        };
        // And its row goes with the last of what it had.
        let last = (keys.len() < max).then(|| {
            format!(
                "DELETE FROM {workers} WHERE id = $1 AND ({}) IS NULL",
                first_of(workflows, "$1::bigint")
            )
        });
        for sql in sql.iter().chain(&last) {
            tx.execute(sql, &[&dead]).await.map_err(Error::journal)?;
        }
        tx.commit().await.map_err(Error::journal)?;
        Ok(Some((dead, keys)))
    }
}

/// Whether the row `w` of the table of workflows is one whose worker cannot
/// go on with it. What a worker said that is gone does not count: another one
/// tries it again.
fn is_stuck(workers: &str) -> String {
    format!(
        "(w.stuck IS NOT NULL AND EXISTS (
             SELECT 1 FROM {workers} o WHERE o.id = w.owner AND o.until > {NOW}
         ))"
    )
}

fn millis(d: Duration) -> i64 {
    // Longer than the clock can count is longer than anything lasts; a
    // quarter of the range leaves room to add the clock to it.
    i64::try_from(d.as_millis())
        .unwrap_or(i64::MAX)
        .min(i64::MAX / 4)
}

impl Store for PgJournal {
    const SHARED: bool = true;

    async fn register(&self, length: Duration) -> Result<(), Error> {
        // Starts still on their way belong to the lease that was lost: they
        // are in the table, or failed, before this one says that it is over.
        self.gc.idle().await;
        if self.tables.get().is_none() {
            let place = find(&*self.pool().get().await.map_err(Error::journal)?).await?;
            let schema = place.there.ok_or_else(|| {
                Error::new(
                    Code::DurableJournal,
                    format!(
                        "there is no table {WORKFLOWS} in the schemas of the connection's \
                         search_path"
                    ),
                    "run PgJournal::migrate before Builder::open, with a pool that connects to \
                     the same database with the same search_path.",
                )
            })?;
            let _ = self.tables.set(Tables::of(&schema));
        }
        let Tables { workers, .. } = self.tables();
        self.give_up().await?;
        let sql = format!("INSERT INTO {workers} (until) VALUES ({NOW} + $1) RETURNING id");
        let me = together(async || self.pool().query_one(&sql, &[&millis(length)]).await).await;
        self.owner.set(get(&me.map_err(Error::journal)?, 0)?);
        self.lease.set(length);
        self.looked.set(None);
        Ok(())
    }

    async fn renew(&self, length: Duration) -> Result<Lease, Error> {
        let Tables { workers, .. } = self.tables();
        // Also once it ran out, as long as nobody acted on that.
        let sql = format!("UPDATE {workers} SET until = {NOW} + $2 WHERE id = $1 AND until > 0");
        let (me, length_ms) = (self.owner.get(), millis(length));
        let params: [&dyn ToSql; 2] = [&me, &length_ms];
        // The steps may hold every connection of the pool for longer than
        // the lease: it must not run out over that.
        let renewed =
            together(
                async || match giong::time::timeout(length / 12, self.pool().get()).await {
                    Ok(c) => c?.execute(&sql, &params).await,
                    Err(_) => {
                        let c = self.pool().connect_outside().await?;
                        c.execute(&sql, &params).await
                    }
                },
            );
        let renewed = renewed.await.map_err(Error::journal)?;
        Ok(if renewed == 1 {
            Lease::Held
        } else {
            Lease::Lost
        })
    }

    async fn release(&self) -> Result<(), Error> {
        self.gc.close().await;
        self.sends.close().await;
        self.give_up().await
    }

    async fn claim(&self, names: &[String], max: usize) -> Result<Vec<Loaded>, Error> {
        // Each time a lease could have run out: a worker that was replaced
        // and did not know it yet may have started a workflow since.
        let now = Instant::now();
        let looked = self.looked.get();
        if looked.is_none_or(|last| now - last > self.lease.get()) {
            self.find_lost().await?;
            self.looked.set(Some(now));
        }
        let mut after = i64::MIN;
        loop {
            // Looked for without a lock first: there is seldom anything.
            let sql = format!("{} LIMIT 1", self.tables().gone());
            if self.query(&sql, &[&names, &after]).await?.is_empty() {
                break;
            }
            match self.take_over(names, max, after).await? {
                None => break,
                // That worker left nothing: another may have.
                Some((dead, keys)) if keys.is_empty() => after = dead,
                Some((_, keys)) => return self.read(&keys).await,
            }
        }
        Ok(Vec::new())
    }

    async fn held(&self) -> Result<Vec<Key>, Error> {
        let Tables { workflows, .. } = self.tables();
        let sql = format!("SELECT key FROM {workflows} WHERE owner = $1 AND finished IS NULL");
        let rows = self.query(&sql, &[&self.owner.get()]).await?;
        rows.iter().map(|r| Ok(get::<&str>(r, 0)?.into())).collect()
    }

    async fn load(&self, key: &Key) -> Result<Option<Loaded>, Error> {
        Ok(apart(self.read(std::slice::from_ref(key))).await?.pop())
    }

    async fn start(&self, start: Start) -> Result<(), Error> {
        let item = Item::Start {
            start,
            owner: self.owner.get(),
            outcome: None,
        };
        self.gc.append(item).await
    }

    fn append(&self, start: &Start, record: Record) -> impl Future<Output = Result<(), Error>> {
        let (start, owner) = (start.clone(), self.owner.get());
        let item = match record.kind {
            Kind::Finish => Item::Finish {
                start,
                record,
                owner,
            },
            _ => Item::Step {
                start,
                record,
                owner,
            },
        };
        self.gc.append(item)
    }

    async fn start_and_finish(&self, start: Start, finish: Record) -> Result<(), Error> {
        let item = Item::Start {
            start,
            owner: self.owner.get(),
            outcome: Some(finish.data),
        };
        self.gc.append(item).await
    }

    async fn input(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        apart(value(self, "input", key)).await
    }

    async fn outcome(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        apart(value(self, "outcome", key)).await
    }

    async fn stuck(&self, key: &Key, run: u128, error: &str) -> Result<(), Error> {
        let Tables { workflows, .. } = self.tables();
        let sql = format!(
            "UPDATE {workflows} SET stuck = $4
             WHERE key = $1 AND run = $2 AND owner = $3 AND finished IS NULL"
        );
        // A panic's message may have the one character that a text here
        // cannot.
        let error = error.replace('\0', "");
        let params: [&dyn ToSql; 4] = [&&**key, &RunId(run), &self.owner.get(), &error];
        self.write(&sql, &params).await?;
        self.gc.backend().finished(key);
        Ok(())
    }

    async fn answer(&self, key: &Key) -> Result<Option<Answer>, Error> {
        let Tables { workflows, .. } = self.tables();
        if let Some(data) = self.outcome(key).await? {
            return Ok(Some(Answer::Ended(data)));
        }
        let sql = format!(
            "SELECT CASE WHEN {} THEN stuck END FROM {workflows} w WHERE key = $1",
            is_stuck(&self.tables().workers)
        );
        let rows = self.query(&sql, &[&&**key]).await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let stuck: Option<String> = get(row, 0)?;
        Ok(Some(stuck.map_or(Answer::Running, Answer::Stuck)))
    }

    async fn send(&self, message: Message) -> Result<bool, Error> {
        let by_a_step = |key: &String| key.starts_with(BY_A_STEP);
        debug_assert_eq!(
            message.from.is_some(),
            message.key.as_ref().is_some_and(by_a_step)
        );
        let sent = Sent {
            message,
            owner: self.owner.get(),
            lost: Cell::new(false),
        };
        match self.sends.append(sent).await {
            Ok(()) => Ok(true),
            Err(e) if e.code() == Code::DurableNotRunning => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn receive(&self, key: &Key, topic: &str) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let Tables {
            workflows, inbox, ..
        } = self.tables();
        // Asked for in this way, and in this order, the first message is
        // found through the index of the waiting ones (see [`fillers`]). For
        // `run = (SELECT ..)` and
        // `ORDER BY id` the planner would read all messages in the order they
        // came in, if few workflows have most of them.
        let first = |columns: &str| {
            format!(
                "SELECT {columns} FROM {inbox}
                 WHERE run = ANY(ARRAY(SELECT run FROM {workflows} WHERE key = $1))
                 AND topic = $2 AND NOT consumed ORDER BY run, topic, id LIMIT 1"
            )
        };
        let keys: [&dyn ToSql; 2] = [&&**key, &topic];
        apart(async {
            match self.ask(&first("id, data"), &keys).await {
                Ok(rows) => {
                    let message = |r| Ok((get::<i64>(r, 0)? as u64, get(r, 1)?));
                    rows.first().map(message).transpose()
                }
                Err(e) if e.kind() == ErrorKind::TooLarge => {
                    let rows = self.query(&first("run, id"), &keys).await?;
                    let Some(r) = rows.first() else {
                        return Ok(None);
                    };
                    let (run, id): (RunId, i64) = (get(r, 0)?, get(r, 1)?);
                    let from = format!("{inbox} WHERE run = $1 AND id = $2");
                    let data = large_value(self, "data", &from, &[&run, &id]).await?;
                    Ok(data.map(|data| (id as u64, data)))
                }
                Err(e) => Err(Error::journal(e)),
            }
        })
        .await
    }

    async fn news(&self, waits: &[Wait]) -> Result<Vec<Key>, Error> {
        let Tables {
            workflows, inbox, ..
        } = self.tables();
        let keys: Vec<&str> = waits.iter().map(|w| &**w.key()).collect();
        let topics: Vec<Option<&str>> = waits
            .iter()
            .map(|w| match w {
                Wait::End(_) | Wait::Answer(_) => None,
                Wait::Message(_, topic) => Some(&**topic),
            })
            .collect();
        let calls = waits.iter().map(|w| matches!(w, Wait::Answer(_)));
        let calls: Vec<bool> = calls.collect();
        // The first message rather than `EXISTS`, for which the planner may
        // read the whole inbox for each workflow that waits: see `receive`.
        let rows = self
            .query(
                &format!(
                    "SELECT v.key
                     FROM unnest($1::text[], $2::text[], $3::bool[]) AS v (key, topic, call)
                     LEFT JOIN LATERAL (
                         SELECT * FROM {workflows} WHERE key = v.key LIMIT 1
                     ) w ON true
                     WHERE CASE
                         WHEN w.key IS NULL THEN v.call
                         WHEN v.topic IS NULL
                         THEN w.finished IS NOT NULL OR (v.call AND {})
                         ELSE (
                             SELECT b.id FROM {inbox} b
                             WHERE b.run = ANY(ARRAY[w.run]) AND b.topic = v.topic
                             AND NOT b.consumed ORDER BY b.run, b.topic, b.id LIMIT 1
                         ) IS NOT NULL
                     END",
                    is_stuck(&self.tables().workers)
                ),
                &[&keys, &topics, &calls],
            )
            .await?;
        rows.iter().map(|r| Ok(get::<&str>(r, 0)?.into())).collect()
    }

    async fn forget(&self, older_than: Duration, max: usize) -> Result<u64, Error> {
        let Tables {
            workflows,
            steps,
            inbox,
            ..
        } = self.tables();
        let sql = format!(
            "WITH gone AS (
                 DELETE FROM {workflows} WHERE key = ANY(ARRAY(
                     SELECT key FROM {workflows} WHERE finished <= {NOW} - $1
                     ORDER BY finished LIMIT $2 FOR UPDATE SKIP LOCKED
                 )) AND finished IS NOT NULL RETURNING run
             ), s AS (
                 DELETE FROM {steps} WHERE run = ANY(ARRAY(SELECT run FROM gone))
             ), m AS (
                 DELETE FROM {inbox} WHERE run = ANY(ARRAY(SELECT run FROM gone)) AND NOT consumed
             ), o AS (
                 DELETE FROM {inbox} WHERE run = ANY(ARRAY(SELECT run FROM gone))
                 AND once IS NOT NULL AND consumed
             )
             SELECT count(*) FROM gone"
        );
        let (age, mut most, mut gone) = (millis(older_than), max as i64, 0);
        loop {
            match together(async || self.forget_some(&sql, age, most).await).await {
                Ok(n) => {
                    gone += n;
                    if n < most || gone >= max as i64 {
                        return Ok(gone as u64);
                    }
                }
                // Their records are too many for the time a statement has.
                Err(e) if e.server_code() == Some("57014") && most > 1 => most = (most / 8).max(1),
                Err(e) => return Err(Error::journal(e)),
            }
        }
    }

    async fn tally(&self, workflow: &str, name: &str) -> Result<Tally, Error> {
        let Tables {
            workflows, steps, ..
        } = self.tables();
        // With the "C" collation, '0' is the character after '/'.
        let (from, to) = (format!("{workflow}/"), format!("{workflow}0"));
        let rows = self
            .query(
                &format!(
                    "SELECT s.data, count(*) FROM {workflows} w LEFT JOIN LATERAL (
                         SELECT data FROM {steps} WHERE run = w.run AND name = $3
                         ORDER BY seq LIMIT 1
                     ) s ON true
                     WHERE w.finished IS NULL AND w.key >= $1 AND w.key < $2 GROUP BY s.data"
                ),
                &[&from, &to, &name],
            )
            .await?;
        let mut tally = Tally::default();
        for r in &rows {
            let n = get::<i64>(r, 1)? as u64;
            match get::<Option<Vec<u8>>>(r, 0)? {
                Some(data) => tally.values.push((data, n)),
                None => tally.none = n,
            }
        }
        Ok(tally)
    }

    #[cfg(feature = "listen")]
    async fn listen(&self) {
        use crate::news::tell;
        if self.gc.backend().notifier.borrow().is_none() {
            return;
        }
        loop {
            if let Ok(mut listener) = self.pool().listen(CHANNEL).await {
                // What was stored before it listened is looked for.
                tell(None);
                loop {
                    match listener.recv().await {
                        Ok(n) => {
                            for id in n.payload().split(',') {
                                if let Ok(id) = id.parse() {
                                    tell(Some(id));
                                }
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::NotificationsMissed => tell(None),
                        Err(e) if e.is_transient() => {}
                        Err(_) => break,
                    }
                }
            }
            giong::time::sleep(Duration::from_secs(10)).await;
        }
    }
}

/// How often in a row a step may seem to lose its database, though that takes
/// a write right after each, before it is taken for the step's own doing.
/// The workflow rests ever longer in between, more than 6 s in all: a proxy
/// that drops connections for a moment is not the step's fault.
const LOST: u32 = 8;

/// Whether the database could not be asked, went away under the statement,
/// is starting or stopping, or takes no writes: the pool's connection is to
/// a server that is a standby since a failover. Not that the server ended the
/// session for another reason: that the step was idle in its transaction for
/// too long (`25P03`), say, which it would be the next time too.
fn is_down(e: &giong_postgres::Error) -> bool {
    match e.server_code() {
        None => e.is_transient(),
        Some("53300" | "25006") => true,
        Some(code) => code.starts_with("57P") || code.starts_with("08"),
    }
}

impl Run<PgJournal> {
    /// Runs the step `name` in one transaction of the journal's database,
    /// and records its value in the same transaction: what the step writes
    /// there and its record commit together, or neither does, so a crash
    /// never makes it write twice. On replay it returns the recorded value
    /// without touching the database.
    ///
    /// ```ignore
    /// let left: i64 = run
    ///     .tx_step("reserve", async |tx| {
    ///         let row = tx
    ///             .query_one("UPDATE stock SET n = n - 1 WHERE sku = $1 RETURNING n", &[&sku])
    ///             .await?;
    ///         Ok(row.get("n")?)
    ///     })
    ///     .await?;
    /// ```
    ///
    /// When `body` fails the transaction is rolled back, and it is tried
    /// again as [`step`](Self::step) is. So it is when `body` gave up a
    /// statement before its answer came, with a timeout around it, say, since
    /// such a transaction cannot be committed. And so it is when the server
    /// ended the session for what `body` did with it: when it was idle in the
    /// transaction for longer than `idle_in_transaction_session_timeout`
    /// allows, say.
    ///
    /// While the database does not answer, the workflow waits for it, and no
    /// attempt is counted: `body` runs again when it does. Some of what `body`
    /// itself can bring about looks the same, such as a time limit of a
    /// connection pooler in front of the server (PgBouncer reports its own as
    /// a connection failure), or a transaction that `body` made read-only.
    /// When that happens to one step eight times in a row, and the database
    /// answers and takes writes right after each of them, it counts as a
    /// failed attempt from then on. A `body` that takes the whole server down
    /// (a statement for which the system runs out of memory, say) looks like a
    /// failover each time, and runs without an end: standard error names the
    /// step from the third time on.
    ///
    /// The record is written with the role that is in force when `body`
    /// returns: if that sets another one, it needs `SELECT`, `INSERT` and
    /// `UPDATE` on the journal's tables.
    ///
    /// When a workflow that ran before is [called](crate::Durable::call)
    /// again and a `tx_step` is its first step, `body` may begin once more: it
    /// is dropped and rolled back as soon as the database says that there is
    /// one, within `body`'s first round trip.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn tx_step<T: Value>(
        &mut self,
        name: &str,
        body: impl AsyncFnMut(&Transaction<'_>) -> Result<T, Failure>,
    ) -> Result<T, Error> {
        self.tx_step_with(name, Retry::new(), body).await
    }

    /// [`tx_step`](Self::tx_step), tried as `retry` says.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn tx_step_with<T: Value>(
        &mut self,
        name: &str,
        retry: Retry,
        mut body: impl AsyncFnMut(&Transaction<'_>) -> Result<T, Failure>,
    ) -> Result<T, Error> {
        if let Some(outcome) = self.recorded(name).await {
            return self.replayed(name, outcome).await;
        }
        self.begin(name).await;
        let engine = self.engine.clone();
        let mut busy = engine.busy();
        let mut attempt = 1;
        loop {
            let failure = match apart(self.transaction(name, &mut body)).await {
                Ok(value) => {
                    self.now_started();
                    self.ended();
                    return Ok(value);
                }
                Err(Broken::Step(failure)) => failure,
                Err(Broken::Early) => {
                    self.ensure_started().await;
                    continue;
                }
                Err(Broken::Lost(e, failure)) => {
                    // The workflow was read from the journal again after each
                    // of those before.
                    let takes_writes = engine.journal.takes_writes().await;
                    let (times, though_there) = self.live.lost_again(self.next, takes_writes);
                    if though_there < LOST {
                        if times > 2 {
                            let key = &self.start.key;
                            engine.say_failing(key, self.next, name, times, &failure);
                        }
                        return self.broke(Error::journal(e)).await;
                    }
                    failure
                }
                Err(Broken::Run(e)) => return self.broke(e).await,
            };
            // From here on it is tried again after a crash too. And if the
            // workflow ran before, and the step fails because it did its
            // work then, that is known now and not after the last attempt.
            self.ensure_started().await;
            match self.again(name, retry, &mut attempt, &failure, busy).await {
                Some(b) => busy = b,
                None => {
                    // As the step itself, for the worker that has the
                    // workflow only: one that was replaced may fail just
                    // because its successor is in the step too.
                    self.takes = Some(NO_MESSAGE);
                    return Err(self.fail(name, attempt, failure).await);
                }
            }
        }
    }

    async fn transaction<T: Value>(
        &self,
        name: &str,
        body: &mut impl AsyncFnMut(&Transaction<'_>) -> Result<T, Failure>,
    ) -> Result<T, Broken> {
        let journal = &self.engine.journal;
        let down = |e| Broken::Run(Error::journal(e));
        // From here on it may be the step's own doing.
        let lost = |e: giong_postgres::Error| Broken::Lost(e.clone(), e.into());
        let mut client = journal.primary().await.map_err(down)?;
        let tx = client.transaction().await.map_err(down)?;
        let result = {
            let mut body = pin!(body(&tx));
            // A workflow that ran before does not run again: whether there
            // is one is asked ahead of the step's own first statement, in
            // the same round trip, and the step stops at the answer.
            let (key, there) = (&*self.start.key, journal.tables().is_there());
            let mut there = pin!(async {
                if self.unstarted {
                    tx.query_opt(there, &[&key]).await
                } else {
                    Ok(None)
                }
            });
            let mut known = false;
            let mut done = None;
            poll_fn(|cx| {
                if !known {
                    match there.as_mut().poll(cx) {
                        Poll::Pending => {}
                        Poll::Ready(Ok(None)) => known = true,
                        Poll::Ready(Ok(Some(_))) => {
                            let e = Error::already_started(&self.start.key);
                            return Poll::Ready(Err(Broken::Run(e)));
                        }
                        // On a connection that has to prepare it first, a
                        // statement of the step's may come before it, and
                        // fail or be given up (which has no code): that is
                        // the step's to say, or the commit's.
                        Poll::Ready(Err(e))
                            if e.kind() == ErrorKind::Db
                                && matches!(e.server_code(), None | Some("25P02")) =>
                        {
                            known = true
                        }
                        // Or it may end the session.
                        Poll::Ready(Err(e)) if tx.is_closed() && !is_down(&e) => known = true,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(lost(e))),
                    }
                }
                if done.is_none() {
                    if let Poll::Ready(result) = body.as_mut().poll(cx) {
                        done = Some(result);
                    }
                }
                // A step that waited for no statement is done before the
                // answer, and a statement that is given up ends the
                // transaction.
                match done.take_if(|_| known) {
                    Some(result) => Poll::Ready(Ok(result)),
                    None => Poll::Pending,
                }
            })
            .await?
        };
        let value = match result {
            Ok(value) => value,
            Err(failure) => {
                // Wherever the step's own error types keep it. Without a code
                // of the server's it says nothing here: it may be of another
                // database, which could not be reached, and if it is of this
                // connection, that one is closed.
                let causes = std::iter::successors(failure.source(), |e| e.source());
                let cause = causes
                    .filter_map(|e| e.downcast_ref::<giong_postgres::Error>())
                    .next()
                    .filter(|e| e.server_code().is_some());
                // The step may have made something else of the error, of a
                // connection that died before its first statement, say, which
                // `BEGIN` goes out with. A closed one answers at once, with
                // the reason.
                let closed = match tx.is_closed() {
                    true => tx.batch_execute("").await.err(),
                    false => None,
                };
                let away = cause.into_iter().chain(&closed).find(|e| is_down(e));
                // `SET TRANSACTION` comes before all queries, and there was
                // one that the step does not know of.
                let early = cause.is_some_and(|e| e.server_code() == Some("25001"));
                if self.unstarted && early {
                    return Err(Broken::Early);
                }
                return Err(match away.cloned() {
                    // The database is away, not the step wrong.
                    Some(e) => Broken::Lost(e, failure),
                    None => Broken::Step(failure),
                });
            }
        };
        let data = Outcome::Done(encoded(&value).map_err(Broken::Run)?).encode();
        // Sent with the COMMIT, in one round trip.
        let (run, seq) = (RunId(self.start.run), self.next as i32);
        let (name, key, owner) = (&*step_name(name), &*self.start.key, journal.owner.get());
        let step: [&dyn ToSql; 6] = [&run, &seq, &name, &data, &key, &owner];
        let committed = if self.unstarted {
            let input = &*self.start.input;
            let mut params = step.to_vec();
            params.push(&input);
            tx.commit_after(journal.tables().start_and_step(), &params)
                .await
        } else {
            tx.commit_after(journal.tables().step(), &step).await
        };
        let Err(e) = committed else {
            return Ok(value);
        };
        // What the commit itself found wrong: a place that is taken, a
        // workflow that is not this worker's any more (it has no `run` then),
        // a constraint of the application's that was deferred to the commit,
        // a conflict of a serializable transaction, a statement that the step
        // gave up, or a session that the server ended because of what the step
        // did with it.
        let constraint = e.db().and_then(|e| e.constraint()).unwrap_or_default();
        let table = e.db().and_then(|e| e.table()).unwrap_or_default();
        let not_ours = e.server_code() == Some("23502") && table == STEPS;
        Err(
            if not_ours || constraint.strip_suffix("_pkey") == Some(STEPS) {
                Broken::Run(Error::conflict(&self.start.key, self.next))
            } else if constraint.strip_suffix("_pkey") == Some(WORKFLOWS) {
                Broken::Run(Error::already_started(&self.start.key))
            } else if is_down(&e) {
                lost(e)
            } else {
                Broken::Step(e.into())
            },
        )
    }
}

/// Why a transactional step's attempt recorded nothing.
enum Broken {
    /// The step failed, and may be tried again.
    Step(Failure),
    /// The step has to be the first to ask something in its transaction, and
    /// was not: whether the workflow ran before was asked ahead of it.
    Early,
    /// The database went away under the step, as it seems; or it is what the
    /// step did that fails, as this says.
    Lost(giong_postgres::Error, Failure),
    /// This execution cannot go on.
    Run(Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a plan would do with an array whose length it sees shows with
    /// large batches only, and then in one run of several (see [`unseen`]).
    #[test]
    fn the_planner_sees_no_array_it_finds_rows_by() {
        let tables = Tables::of("s");
        // The starts find no rows, they only insert.
        let all = STARTS + RECORDS + TAKES + FINISHES + SOME_ARE_THERE;
        let made = |parts: &usize| parts & (RECORDS + TAKES + FINISHES) != 0;
        for parts in (0..=all).filter(|parts| made(parts) && parts & STARTS == 0) {
            let sql = tables.write(parts);
            assert!(sql.contains("$1"), "{sql}");
            for (at, _) in sql.match_indices('$') {
                assert!(sql[..at].ends_with("(SELECT "), "at {at} of {sql}");
            }
        }
    }

    /// PostgreSQL refuses a statement of 1 GiB: no statement grows past what
    /// it may, and nothing is left out or out of order.
    #[test]
    fn a_batch_is_split_by_count_and_by_size() {
        let split = |sizes: &[usize]| -> Vec<Vec<usize>> {
            let split = chunks((0..sizes.len()).collect(), |i| sizes[i]);
            let whole: Vec<usize> = split.concat();
            assert_eq!(whole, (0..sizes.len()).collect::<Vec<_>>());
            split
        };
        const M: usize = 1 << 20;
        assert_eq!(split(&[8 * M, 8 * M, 1]).len(), 2);
        assert_eq!(split(&[1, 300 * M, 300 * M, 1]).len(), 4);
        assert_eq!(split(&[300 * M]).len(), 1);
        let by_count = split(&[0; 2500]);
        assert_eq!(
            by_count.iter().map(Vec::len).collect::<Vec<_>>(),
            [1000, 1000, 500]
        );
        assert!(split(&[]).is_empty());
    }

    /// PostgreSQL refuses a notification of 8000 bytes, and nobody would hear
    /// of what is in it before the next look.
    #[test]
    fn many_numbers_are_told_in_notifications_that_fit() {
        let ids: Vec<u64> = (0..1000).map(|n| u64::MAX - n).collect();
        let payloads = payloads(ids.iter().copied());
        assert!(payloads.iter().all(|p| p.len() < 8000));
        let told = payloads.iter().flat_map(|p| p.split(','));
        let told: Vec<u64> = told.map(|id| id.parse().unwrap()).collect();
        assert_eq!(told, ids);
    }

    /// A step that takes the server down with it, as one does that has the
    /// system run out of memory, runs again each time: that is what a
    /// failover looks like. But it is said which step it is.
    #[cfg(unix)]
    #[test]
    fn a_step_that_ends_the_server_is_named() {
        let Some(at) = crate::alike::pg::Pair::new() else {
            return;
        };
        giong::block_on(async {
            // What was committed is there after the crash.
            let config = giong_postgres::Config::from_url(&at.url("postgres")).unwrap();
            let pool = Pool::new(config.param("synchronous_commit", "on"), 2);
            PgJournal::migrate(&pool).await.unwrap();
            let runs = Rc::new(Cell::new(0));
            let d = crate::Durable::builder(PgJournal::new(pool))
                .workflow("w", async move |run: &mut Run<PgJournal>, _: ()| {
                    run.tx_step_with("eats", Retry::never(), async |tx| {
                        runs.set(runs.get() + 1);
                        if runs.get() < 4 {
                            // The server ends every session when one dies.
                            let kill = "COPY (SELECT 1) TO PROGRAM 'kill -9 $PPID'";
                            tx.batch_execute(kill).await?;
                        }
                        Ok(runs.get())
                    })
                    .await
                    .map_err(Failure::from)
                })
                .open()
                .await
                .unwrap();
            assert_eq!(d.call::<_, i32>("w", 1, &()).await.unwrap(), 4);
            let said = crate::engine::SAID.take();
            let named = "step 1 \"eats\" of workflow w/1 failed 3 times and is tried again: ";
            assert!(said.iter().any(|s| s.starts_with(named)), "{said:?}");
        });
    }
}
