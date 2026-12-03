//! Durable workflows on giong. **Unstable**: not published yet, and the API
//! may still change.
//!
//! A workflow is an ordinary async function that takes a [`Run`] and does its
//! work in named steps. Each step's result is written to a journal before
//! the workflow goes on. After a crash, [`Durable::recover`] hands back a
//! `Run` for every unfinished workflow, primed with what it recorded: run
//! the same function again and the recorded steps return their recorded
//! values without running, and the workflow carries on from the first step
//! it had not finished.
//!
//! ```ignore
//! async fn checkout(run: &mut Run<impl Journal>, order: u64) -> Result<u64, Error> {
//!     let charge = run.step("charge", || payments.charge(order)).await?;
//!     let ship = run.step("ship", || warehouse.ship(order)).await?;
//!     run.step("email", || mail.send(order, ship)).await?;
//!     Ok(charge)
//! }
//! ```
//!
//! Journals:
//! - [`file::FileJournal`]: giong's own, one append-only log file per
//!   worker, written through giong's file I/O (io_uring on Linux) with no
//!   database and no blocking threads; the appends of one worker turn share
//!   one write and one `fdatasync`.
//! - [`sqlite::SqliteJournal`] (feature `sqlite`): one SQLite file in WAL mode
//!   per worker; the appends of one worker turn share one commit (one fsync).
//! - [`postgres::PgJournal`] (feature `postgres`): the same group commit into
//!   a PostgreSQL table, plus [`Run::tx_step`], whose record commits in the
//!   step's own transaction, so the step's writes and its record are atomic.
//!
//! A workflow can also wait: [`Run::sleep`] until a deadline recorded the
//! first time it got there, and [`Run::recv`] for a message that
//! [`Durable::send`] (or another workflow's [`Run::send`]) stored for it.
//! Both keep their deadline across crashes.
//!
//! What a step does outside its own transaction may happen again after a
//! crash (between the effect and its record): give such effects an
//! idempotency key, for example [`Run::key`].
//!
//! Nothing here touches giong's runtime: an application that does not use
//! this crate does not link it.

#![warn(missing_docs)]

pub mod error;
pub mod file;
mod group;
mod value;
mod wait;

#[cfg(feature = "http")]
pub mod http;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub use error::{Code, Error};
pub use group::GroupStats;
pub use value::Value;
pub use wait::{Message, Versions};

/// A workflow's id, chosen by the application (an order number, say).
pub type WorkflowId = u64;

/// What an entry records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The workflow started; the data is its input.
    Start = 0,
    /// A step finished; the data is its value.
    Step = 1,
    /// The workflow finished; the data is its output.
    Finish = 2,
}

impl Kind {
    /// The kind stored as `n`.
    pub fn from_i64(n: i64) -> Option<Kind> {
        match n {
            0 => Some(Kind::Start),
            1 => Some(Kind::Step),
            2 => Some(Kind::Finish),
            _ => None,
        }
    }
}

/// One journal record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The workflow.
    pub workflow: WorkflowId,
    /// Its position in the workflow: 0 for the start, then one per step.
    pub seq: u32,
    /// What it records.
    pub kind: Kind,
    /// A hash of the step's name, to notice a workflow that took another path
    /// on replay.
    pub name: u32,
    /// The input, value or output.
    pub data: Vec<u8>,
}

/// Where entries are made durable.
pub trait Journal: 'static {
    /// Waits until `entry` is durable.
    fn append(&self, entry: Entry) -> impl Future<Output = Result<(), Error>>;

    /// Every entry of every workflow that has no `Finish` entry, grouped by
    /// workflow and in order of `seq`.
    fn unfinished(&self) -> impl Future<Output = Result<Vec<Vec<Entry>>, Error>>;

    /// The output a finished workflow recorded, or `None` if it has not
    /// finished (or is not in the journal).
    fn output(&self, workflow: WorkflowId) -> impl Future<Output = Result<Option<Vec<u8>>, Error>>;

    /// Deletes the step records of workflows that finished more than
    /// `older_than` ago, keeping their start and finish: a second start of
    /// their id is still refused, and [`output`](Self::output) still answers.
    /// Returns the number of records deleted.
    fn compact(&self, older_than: Duration) -> impl Future<Output = Result<u64, Error>>;

    /// Deletes every record of workflows that finished more than
    /// `older_than` ago: their ids can be started again. Returns the number
    /// of records deleted.
    fn forget(&self, older_than: Duration) -> impl Future<Output = Result<u64, Error>>;

    /// Stores `message` durably. A message whose key the journal already
    /// holds is not stored again.
    fn send(&self, message: Message) -> impl Future<Output = Result<(), Error>>;

    /// The oldest message for `workflow` on `topic` that is not marked
    /// [`consumed`](Self::consumed) and whose number is not in `skip`, as its
    /// number and value. Numbers grow in the order messages are stored.
    fn receive(
        &self,
        workflow: WorkflowId,
        topic: &str,
        skip: &[u64],
    ) -> impl Future<Output = Result<Option<(u64, Vec<u8>)>, Error>>;

    /// Marks message `id` as received, so [`receive`](Self::receive) passes
    /// over it.
    fn consumed(&self, id: u64) -> impl Future<Output = Result<(), Error>>;
}

/// FNV-1a: stable across builds and platforms, unlike `std`'s hasher.
fn name_hash(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The entry point: one per worker, over that worker's journal.
pub struct Durable<J> {
    journal: Rc<J>,
    poll: Duration,
}

/// How often [`Run::recv`] looks in the journal for messages from other
/// processes, unless [`Durable::with_poll`] says otherwise.
pub const DEFAULT_POLL: Duration = Duration::from_secs(1);

impl<J> Clone for Durable<J> {
    fn clone(&self) -> Self {
        Durable {
            journal: self.journal.clone(),
            poll: self.poll,
        }
    }
}

impl<J: Journal> Durable<J> {
    /// Workflows journaled in `journal`.
    pub fn new(journal: J) -> Self {
        Durable {
            journal: Rc::new(journal),
            poll: DEFAULT_POLL,
        }
    }

    /// Makes [`Run::recv`] look in the journal every `every` for messages
    /// stored by other processes ([`DEFAULT_POLL`], one second, by default).
    /// Messages sent in this process wake receivers at once, whatever this
    /// says. Each look is one query per waiting workflow.
    pub fn with_poll(mut self, every: Duration) -> Self {
        self.poll = every.max(Duration::from_millis(1));
        self
    }

    fn run(
        &self,
        id: WorkflowId,
        input: Vec<u8>,
        replay: VecDeque<Entry>,
        unstarted: bool,
    ) -> Run<J> {
        Run {
            journal: self.journal.clone(),
            id,
            next: 1,
            input,
            replay,
            unstarted,
            poll: self.poll,
            skip: Vec::new(),
        }
    }

    /// The journal.
    pub fn journal(&self) -> &J {
        &self.journal
    }

    /// Starts workflow `id` with `input`, once the start is durable.
    ///
    /// A second start of an id the journal already holds fails with
    /// `GIONG-E0705` ([`Code::DurableAlreadyStarted`]).
    ///
    /// Not cancel safe: if the future is dropped, the start may still become
    /// durable (its batch commits anyway); the workflow then shows up in
    /// [`recover`](Self::recover).
    pub async fn start<T: Value>(&self, id: WorkflowId, input: &T) -> Result<Run<J>, Error> {
        let mut data = Vec::new();
        input.encode(&mut data);
        self.journal
            .append(Entry {
                workflow: id,
                seq: 0,
                kind: Kind::Start,
                name: 0,
                data: data.clone(),
            })
            .await?;
        Ok(self.run(id, data, VecDeque::new(), false))
    }

    /// Starts workflow `id` with `input`, writing its start record together
    /// with its first step's record instead of on its own: one durable write
    /// less per workflow.
    ///
    /// Until then the workflow is not durable: if the process stops first,
    /// it is not recovered. That is safe for what giong-durable records
    /// itself (a plain step still makes the start durable before it runs, and
    /// a [`tx_step`](Run::tx_step) commits it with the step's own writes), but
    /// a caller that must know the workflow will finish before it answers
    /// (an HTTP 202, say) uses [`start`](Self::start).
    pub fn start_deferred<T: Value>(&self, id: WorkflowId, input: &T) -> Run<J> {
        let mut data = Vec::new();
        input.encode(&mut data);
        self.run(id, data, VecDeque::new(), true)
    }

    /// The output of workflow `id`, if it finished.
    ///
    /// Cancel safe: it only reads the journal.
    pub async fn output<T: Value>(&self, id: WorkflowId) -> Result<Option<T>, Error> {
        match self.journal.output(id).await? {
            Some(data) => T::decode(&data).map(Some),
            None => Ok(None),
        }
    }

    /// A `Run` for every unfinished workflow, to run again: its recorded
    /// steps replay from the journal.
    ///
    /// Cancel safe: it only reads the journal.
    pub async fn recover(&self) -> Result<Vec<Run<J>>, Error> {
        let mut runs = Vec::new();
        for entries in self.journal.unfinished().await? {
            let mut entries: VecDeque<Entry> = entries.into();
            let Some(start) = entries.pop_front() else {
                continue;
            };
            if start.kind != Kind::Start {
                return Err(Error::journal(format!(
                    "workflow {} has no start entry",
                    start.workflow
                )));
            }
            runs.push(self.run(start.workflow, start.data, entries, false));
        }
        Ok(runs)
    }
}

/// One execution of a workflow: fresh from [`Durable::start`], or resumed
/// from [`Durable::recover`].
pub struct Run<J> {
    journal: Rc<J>,
    id: WorkflowId,
    next: u32,
    input: Vec<u8>,
    replay: VecDeque<Entry>,
    /// Started with [`Durable::start_deferred`], and the start record is not
    /// written yet.
    unstarted: bool,
    /// How often `recv` polls the journal.
    poll: Duration,
    /// Messages this execution received but may not have marked consumed,
    /// by topic: `recv` passes over them.
    skip: Vec<(String, u64)>,
}

impl<J: Journal> Run<J> {
    /// The workflow's id.
    pub fn id(&self) -> WorkflowId {
        self.id
    }

    /// The workflow's input.
    pub fn input<T: Value>(&self) -> Result<T, Error> {
        T::decode(&self.input)
    }

    /// Whether the next step will replay from the journal rather than run.
    pub fn replaying(&self) -> bool {
        !self.replay.is_empty()
    }

    /// A key that names the next step of this workflow in every execution:
    /// pass it to other services as an idempotency key.
    pub fn key(&self) -> String {
        format!("{}-{}", self.id, self.next)
    }

    /// The start record, for a deferred start.
    fn start_entry(&self) -> Entry {
        Entry {
            workflow: self.id,
            seq: 0,
            kind: Kind::Start,
            name: 0,
            data: self.input.clone(),
        }
    }

    /// Makes a deferred start durable, if it is not yet.
    async fn ensure_started(&mut self) -> Result<(), Error> {
        if self.unstarted {
            self.journal.append(self.start_entry()).await?;
            self.unstarted = false;
        }
        Ok(())
    }

    /// The recorded entry for the next step, checked against `name`.
    fn take_recorded(&mut self, seq: u32, name: u32, label: &str) -> Result<Option<Entry>, Error> {
        let Some(e) = self.replay.pop_front() else {
            return Ok(None);
        };
        if e.seq != seq || e.kind != Kind::Step || e.name != name {
            return Err(Error::new(
                Code::DurableDivergence,
                format!(
                    "workflow {} asked for step {seq} {label:?}, but its journal recorded \
                     another step there ({:?}, seq {}, name hash {:#x})",
                    self.id, e.kind, e.seq, e.name
                ),
                "the workflow's code took a different path than when it was recorded: make \
                 the choice of steps depend only on the input and on step values, or finish \
                 in-flight workflows on the old code before deploying the new one.",
            ));
        }
        Ok(Some(e))
    }

    /// Runs the step `name`, or on replay returns the value it recorded.
    ///
    /// The value is durable when this returns. If the process stops after
    /// `f`'s effects but before the record is durable, `f` runs again on
    /// recovery.
    ///
    /// Not cancel safe: if the future is dropped, `f` may have run and its
    /// record may still become durable. Drop the `Run` too, and continue the
    /// workflow from [`Durable::recover`], which knows whether it did.
    pub async fn step<T, F, Fut>(&mut self, name: &str, f: F) -> Result<T, Error>
    where
        T: Value,
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        match self
            .try_step(name, || async move {
                Ok::<T, std::convert::Infallible>(f().await)
            })
            .await?
        {
            Ok(value) => Ok(value),
            Err(never) => match never {},
        }
    }

    /// Runs the step `name` like [`step`](Self::step), except that `f` may
    /// fail: an `Err` is returned to the caller without being recorded, so
    /// calling again for the same step (or recovering the workflow) runs `f`
    /// again, with the same [`key`](Self::key).
    pub(crate) async fn try_step<T, E, F, Fut>(
        &mut self,
        name: &str,
        f: F,
    ) -> Result<Result<T, E>, Error>
    where
        T: Value,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let seq = self.next;
        let h = name_hash(name);
        if let Some(e) = self.take_recorded(seq, h, name)? {
            self.next += 1;
            return T::decode(&e.data).map(Ok);
        }
        // The start is durable before the step's effects happen, so that a
        // crash after them is recovered.
        self.ensure_started().await?;
        let value = match f().await {
            Ok(value) => value,
            // Not recorded: the step may be tried again.
            Err(e) => return Ok(Err(e)),
        };
        let mut data = Vec::new();
        value.encode(&mut data);
        self.journal
            .append(Entry {
                workflow: self.id,
                seq,
                kind: Kind::Step,
                name: h,
                data,
            })
            .await?;
        self.next += 1;
        Ok(Ok(value))
    }

    /// Which version of the change `change` this workflow follows: lets
    /// new code keep running the workflows that older code started.
    ///
    /// Put the call where the code changed, and branch on its result:
    ///
    /// ```ignore
    /// if run.version("charge-with-tax", 1).await? >= 1 {
    ///     run.step("tax", || tax(order)).await?;
    /// }
    /// ```
    ///
    /// A workflow that reaches the call for the first time records `latest`
    /// as a step and gets it back, now and on every replay. A workflow that
    /// older code recorded past this point, without the call, gets 0 and
    /// records nothing, so it keeps to the path its journal holds. Raise
    /// `latest` with each further change at the same place, and drop a
    /// branch once no workflow in flight can take it.
    ///
    /// The first call in a workflow started with
    /// [`Durable::start_deferred`] makes the start durable on its own, as a
    /// plain step does.
    ///
    /// Not cancel safe, like [`step`](Self::step).
    pub async fn version(&mut self, change: &str, latest: u32) -> Result<u32, Error> {
        let name = format!("version {change}");
        let h = name_hash(&name);
        if let Some(e) = self.replay.front() {
            if !(e.seq == self.next && e.kind == Kind::Step && e.name == h) {
                // Recorded by code without this change: the original path.
                return Ok(0);
            }
        }
        self.step(&name, || async move { latest }).await
    }

    /// Records the workflow's output; after this it is not recovered again.
    ///
    /// Not cancel safe: if the future is dropped, the output may or may not
    /// become durable; if it does not, the workflow is recovered again and
    /// its steps replay.
    pub async fn finish<T: Value>(mut self, output: T) -> Result<T, Error> {
        self.ensure_started().await?;
        let mut data = Vec::new();
        output.encode(&mut data);
        self.journal
            .append(Entry {
                workflow: self.id,
                seq: self.next,
                kind: Kind::Finish,
                name: 0,
                data,
            })
            .await?;
        wait::wake_waiters(Some(self.id));
        Ok(output)
    }
}

/// A journal in memory, for tests: nothing survives the process.
#[derive(Default)]
pub struct MemoryJournal {
    entries: RefCell<Vec<(Entry, Instant)>>,
    /// Messages, by number, with whether they were consumed.
    messages: RefCell<Vec<(u64, Message, bool)>>,
}

impl MemoryJournal {
    /// Every entry appended so far.
    pub fn entries(&self) -> Vec<Entry> {
        self.entries
            .borrow()
            .iter()
            .map(|(e, _)| e.clone())
            .collect()
    }

    /// A journal holding `entries`, as if they had been appended now.
    pub fn with_entries(entries: Vec<Entry>) -> Self {
        let now = Instant::now();
        MemoryJournal {
            entries: RefCell::new(entries.into_iter().map(|e| (e, now)).collect()),
            messages: RefCell::default(),
        }
    }

    /// Every message stored so far, with whether it was consumed.
    pub fn messages(&self) -> Vec<(Message, bool)> {
        self.messages
            .borrow()
            .iter()
            .map(|(_, m, c)| (m.clone(), *c))
            .collect()
    }

    /// The same journal with `messages` stored in it, consumed or not, as
    /// [`messages`](Self::messages) returns them.
    pub fn with_messages(self, messages: Vec<(Message, bool)>) -> Self {
        *self.messages.borrow_mut() = messages
            .into_iter()
            .enumerate()
            .map(|(i, (m, c))| (i as u64 + 1, m, c))
            .collect();
        self
    }

    /// The workflows that finished more than `older_than` ago.
    fn finished_before(&self, older_than: Duration) -> Vec<WorkflowId> {
        let now = Instant::now();
        self.entries
            .borrow()
            .iter()
            .filter(|(e, at)| e.kind == Kind::Finish && now.duration_since(*at) > older_than)
            .map(|(e, _)| e.workflow)
            .collect()
    }

    fn delete(&self, older_than: Duration, keep: impl Fn(&Entry) -> bool) -> u64 {
        let ids = self.finished_before(older_than);
        let mut messages = self.messages.borrow_mut();
        let before = messages.len();
        messages.retain(|(_, m, _)| !ids.contains(&m.workflow));
        let mut deleted = before - messages.len();
        let mut entries = self.entries.borrow_mut();
        let before = entries.len();
        entries.retain(|(e, _)| !ids.contains(&e.workflow) || keep(e));
        deleted += before - entries.len();
        deleted as u64
    }
}

impl Journal for MemoryJournal {
    async fn append(&self, entry: Entry) -> Result<(), Error> {
        let mut entries = self.entries.borrow_mut();
        if entries
            .iter()
            .any(|(e, _)| e.workflow == entry.workflow && e.seq == entry.seq)
        {
            return Err(Error::duplicate(&entry));
        }
        entries.push((entry, Instant::now()));
        Ok(())
    }

    async fn output(&self, workflow: WorkflowId) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .entries
            .borrow()
            .iter()
            .find(|(e, _)| e.workflow == workflow && e.kind == Kind::Finish)
            .map(|(e, _)| e.data.clone()))
    }

    async fn compact(&self, older_than: Duration) -> Result<u64, Error> {
        Ok(self.delete(older_than, |e| e.kind != Kind::Step))
    }

    async fn forget(&self, older_than: Duration) -> Result<u64, Error> {
        Ok(self.delete(older_than, |_| false))
    }

    async fn unfinished(&self) -> Result<Vec<Vec<Entry>>, Error> {
        Ok(group_unfinished(self.entries()))
    }

    async fn send(&self, message: Message) -> Result<(), Error> {
        let mut messages = self.messages.borrow_mut();
        if message.key.is_some() && messages.iter().any(|(_, m, _)| m.key == message.key) {
            return Ok(());
        }
        let id = messages.last().map_or(1, |(id, _, _)| id + 1);
        messages.push((id, message, false));
        Ok(())
    }

    async fn receive(
        &self,
        workflow: WorkflowId,
        topic: &str,
        skip: &[u64],
    ) -> Result<Option<(u64, Vec<u8>)>, Error> {
        Ok(self
            .messages
            .borrow()
            .iter()
            .find(|(id, m, consumed)| {
                !consumed && m.workflow == workflow && m.topic == topic && !skip.contains(id)
            })
            .map(|(id, m, _)| (*id, m.data.clone())))
    }

    async fn consumed(&self, id: u64) -> Result<(), Error> {
        if let Some(m) = self.messages.borrow_mut().iter_mut().find(|m| m.0 == id) {
            m.2 = true;
        }
        Ok(())
    }
}

/// Groups `entries` by workflow, in order of `seq`, without the finished ones.
pub(crate) fn group_unfinished(mut entries: Vec<Entry>) -> Vec<Vec<Entry>> {
    entries.sort_by_key(|e| (e.workflow, e.seq));
    let mut out: Vec<Vec<Entry>> = Vec::new();
    for e in entries {
        match out.last_mut() {
            Some(g) if g[0].workflow == e.workflow => g.push(e),
            _ => out.push(vec![e]),
        }
    }
    out.retain(|g| !g.iter().any(|e| e.kind == Kind::Finish));
    out
}
