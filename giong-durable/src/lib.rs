//! Durable workflows on giong. **Prototype**: not published, API not settled.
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
//! - [`sqlite::SqliteJournal`] (feature `sqlite`): one SQLite file in WAL mode
//!   per worker; the appends of one worker turn share one commit (one fsync).
//! - [`postgres::PgJournal`] (feature `postgres`): the same group commit into
//!   a PostgreSQL table, plus [`Run::tx_step`], whose record commits in the
//!   step's own transaction, so the step's writes and its record are atomic.
//!
//! What a step does outside its own transaction may happen again after a
//! crash (between the effect and its record): give such effects an
//! idempotency key, for example [`Run::key`].
//!
//! Nothing here touches giong's runtime: an application that does not use
//! this crate does not link it.

#![warn(missing_docs)]

pub mod error;
mod group;
mod value;

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::rc::Rc;

pub use error::{Code, Error};
pub use group::GroupStats;
pub use value::Value;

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
}

impl<J> Clone for Durable<J> {
    fn clone(&self) -> Self {
        Durable {
            journal: self.journal.clone(),
        }
    }
}

impl<J: Journal> Durable<J> {
    /// Workflows journaled in `journal`.
    pub fn new(journal: J) -> Self {
        Durable {
            journal: Rc::new(journal),
        }
    }

    /// The journal.
    pub fn journal(&self) -> &J {
        &self.journal
    }

    /// Starts workflow `id` with `input`, once the start is durable.
    ///
    /// Prototype: a second start of the same id is not detected.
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
        Ok(Run {
            journal: self.journal.clone(),
            id,
            next: 1,
            input: data,
            replay: VecDeque::new(),
            unstarted: false,
        })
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
        Run {
            journal: self.journal.clone(),
            id,
            next: 1,
            input: data,
            replay: VecDeque::new(),
            unstarted: true,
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
            runs.push(Run {
                journal: self.journal.clone(),
                id: start.workflow,
                next: 1,
                input: start.data,
                replay: entries,
                unstarted: false,
            });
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
                Code::Divergence,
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
        let seq = self.next;
        let h = name_hash(name);
        if let Some(e) = self.take_recorded(seq, h, name)? {
            self.next += 1;
            return T::decode(&e.data);
        }
        // The start is durable before the step's effects happen, so that a
        // crash after them is recovered.
        self.ensure_started().await?;
        let value = f().await;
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
        Ok(value)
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
        Ok(output)
    }
}

/// A journal in memory, for tests: nothing survives the process.
#[derive(Default)]
pub struct MemoryJournal {
    entries: RefCell<Vec<Entry>>,
}

impl MemoryJournal {
    /// Every entry appended so far.
    pub fn entries(&self) -> Vec<Entry> {
        self.entries.borrow().clone()
    }

    /// A journal holding `entries`, as if they had been appended.
    pub fn with_entries(entries: Vec<Entry>) -> Self {
        MemoryJournal {
            entries: RefCell::new(entries),
        }
    }
}

impl Journal for MemoryJournal {
    async fn append(&self, entry: Entry) -> Result<(), Error> {
        let mut entries = self.entries.borrow_mut();
        if entries
            .iter()
            .any(|e| e.workflow == entry.workflow && e.seq == entry.seq)
        {
            return Err(Error::duplicate(&entry));
        }
        entries.push(entry);
        Ok(())
    }

    async fn unfinished(&self) -> Result<Vec<Vec<Entry>>, Error> {
        Ok(group_unfinished(self.entries.borrow().clone()))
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
