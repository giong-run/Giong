//! What the journal keeps in memory: where each live record lies in the
//! file. Kept small, since every workflow that is not forgotten has its
//! place here: a step takes 16 bytes, and what is in the record (a step's
//! name, a value) is read from there.
//!
//! Ordered maps, so that a pass over all of it can stop, let other tasks
//! run and go on from the last run, and so that growing never moves
//! everything at once.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::rc::Rc;

use super::format::{entry_size, message_size, start_size, MAX_RECORD};
use crate::store::{Key, Kind};

/// Where a start or an entry lies: its record's offset, and what is asked
/// for without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Step {
    pub(super) off: u64,
    pub(super) seq: u32,
    /// The kind in the two highest bits, the data's length in the others.
    bits: u32,
}

const LEN_BITS: u32 = 30;
const _: () = assert!(MAX_RECORD <= 1 << LEN_BITS);

impl Step {
    /// The entry of `len` bytes of data at `off`; its name is counted in.
    pub(super) fn new(off: u64, seq: u32, kind: Kind, len: u32) -> Step {
        debug_assert!(len >> LEN_BITS == 0);
        Step {
            off,
            seq,
            bits: (kind as u32) << LEN_BITS | len,
        }
    }

    pub(super) fn kind(&self) -> Kind {
        match self.bits >> LEN_BITS {
            0 => Kind::Start,
            1 => Kind::Step,
            _ => Kind::Finish,
        }
    }

    /// The length of the data.
    pub(super) fn len(&self) -> u32 {
        self.bits & ((1 << LEN_BITS) - 1)
    }

    /// The bytes of its record, in the workflow `key`.
    fn size(&self, key: &str) -> u64 {
        match self.kind() {
            Kind::Start => start_size(key.len(), self.len() as usize),
            Kind::Step | Kind::Finish => entry_size(self.len() as usize),
        }
    }
}

/// One run of a workflow's id.
pub(super) struct Workflow {
    pub(super) key: Key,
    /// The start, and then the entries by `seq`; of a finished one the
    /// start and the finish.
    steps: Vec<Step>,
    /// When its `Finish` entry was written, in milliseconds since the epoch.
    finished_at: Option<NonZeroU64>,
}

impl Workflow {
    pub(super) fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub(super) fn finished_at(&self) -> Option<u64> {
        self.finished_at.map(NonZeroU64::get)
    }

    fn place(&self, seq: u32) -> Result<usize, usize> {
        match self.steps.last() {
            // The next step, nearly always.
            Some(last) if last.seq < seq => Err(self.steps.len()),
            _ => self.steps.binary_search_by_key(&seq, |s| s.seq),
        }
    }

    pub(super) fn step(&self, seq: u32) -> Option<&Step> {
        self.place(seq).ok().map(|i| &self.steps[i])
    }
}

/// A message, and where it lies.
#[derive(Clone)]
pub(super) struct Msg {
    pub(super) run: u128,
    pub(super) off: u64,
    pub(super) topic: Rc<str>,
    pub(super) key: Option<Rc<str>>,
    /// The length of the data.
    pub(super) len: u32,
}

impl Msg {
    fn size(&self) -> u64 {
        let key = self.key.as_deref().map_or(0, str::len);
        message_size(self.topic.len(), key, self.len as usize)
    }
}

/// A record's effect on the index.
pub(super) enum Applied {
    Start {
        run: u128,
        key: Key,
        step: Step,
    },
    Entry {
        run: u128,
        step: Step,
        at: u64,
    },
    Message(Box<(u64, Msg, bool)>),
    Consumed(u64),
    /// Everything of a run.
    Delete(u128),
}

/// The live records. A record is dead, and gone from here, once nothing asks
/// for it again: the steps of a workflow that finished, a message that was
/// received, and all of a workflow that was forgotten. A message with a key
/// stays with its workflow, for the key.
#[derive(Default)]
pub(super) struct Index {
    pub(super) workflows: BTreeMap<u128, Workflow>,
    /// The run of each workflow by its key.
    pub(super) runs: BTreeMap<Key, u128>,
    pub(super) messages: BTreeMap<u64, Msg>,
    /// Each run's messages in the order they were stored, those not consumed
    /// first: `(run, number)`, with [`CONSUMED`] set in the number of a
    /// consumed one.
    inbox: BTreeSet<(u128, u64)>,
    /// The keys of each run's messages.
    keys: BTreeMap<u128, BTreeSet<Rc<str>>>,
    /// The number of the next message.
    pub(super) next_message: u64,
    /// The bytes of the records it points at.
    pub(super) live: u64,
}

/// Set in an [`Index::inbox`] number once the message is consumed. Numbers
/// count up from 1 and never get near it.
const CONSUMED: u64 = 1 << 63;

impl Index {
    pub(super) fn new() -> Index {
        Index {
            next_message: 1,
            ..Index::default()
        }
    }

    /// The workflow `key`, and its run.
    pub(super) fn find(&self, key: &str) -> Option<(u128, &Workflow)> {
        let run = *self.runs.get(key)?;
        Some((run, self.workflows.get(&run)?))
    }

    /// The start (`seq` 0) or the entry of `run` at `seq`.
    pub(super) fn step(&self, run: u128, seq: u32) -> Option<&Step> {
        self.workflows.get(&run)?.step(seq)
    }

    /// Whether `run` has a message with this key.
    pub(super) fn has_key(&self, run: u128, key: &str) -> bool {
        self.keys.get(&run).is_some_and(|keys| keys.contains(key))
    }

    /// The numbers of the messages of `run` that were not consumed, in the
    /// order they were stored.
    pub(super) fn waiting(&self, run: u128) -> impl Iterator<Item = u64> + '_ {
        self.inbox
            .range((run, 0)..(run, CONSUMED))
            .map(|&(_, id)| id)
    }

    /// Whether message `id` is stored and was consumed.
    pub(super) fn is_consumed(&self, id: u64) -> bool {
        self.messages
            .get(&id)
            .is_some_and(|m| self.inbox.contains(&(m.run, id | CONSUMED)))
    }

    pub(super) fn apply(&mut self, a: Applied) {
        match a {
            Applied::Start { run, key, step } => {
                self.live += step.size(&key);
                self.runs.insert(key.clone(), run);
                let w = Workflow {
                    key,
                    steps: vec![step],
                    finished_at: None,
                };
                self.workflows.insert(run, w);
            }
            Applied::Entry { run, step, at } => {
                let Some(w) = self.workflows.get_mut(&run) else {
                    return;
                };
                let Err(place) = w.place(step.seq) else {
                    return;
                };
                self.live += step.size(&w.key);
                if step.kind() != Kind::Finish {
                    w.steps.insert(place, step);
                    return;
                }
                // Nothing is replayed from here on.
                let steps = w.steps.drain(1..).map(|s| s.size(&w.key));
                self.live -= steps.sum::<u64>();
                w.steps.reserve_exact(1);
                w.steps.push(step);
                w.steps.shrink_to_fit();
                // No time before 1970, and no `None` for a finished one.
                w.finished_at = Some(NonZeroU64::new(at).unwrap_or(NonZeroU64::MIN));
                self.drop_messages(run, |m| m.key.is_none());
            }
            Applied::Message(m) => {
                let (id, m, consumed) = *m;
                if let Some(k) = &m.key {
                    if !self.keys.entry(m.run).or_default().insert(k.clone()) {
                        return;
                    }
                }
                self.next_message = self.next_message.max(id.saturating_add(1));
                self.live += m.size();
                let mark = if consumed { CONSUMED } else { 0 };
                self.inbox.insert((m.run, id | mark));
                self.messages.insert(id, m);
            }
            Applied::Consumed(id) => {
                let Some(m) = self.messages.get(&id) else {
                    return;
                };
                if self.inbox.remove(&(m.run, id)) {
                    if m.key.is_some() {
                        self.inbox.insert((m.run, id | CONSUMED));
                    } else {
                        self.live -= m.size();
                        self.messages.remove(&id);
                    }
                }
            }
            Applied::Delete(run) => {
                self.drop_messages(run, |_| true);
                self.keys.remove(&run);
                if let Some(w) = self.workflows.remove(&run) {
                    let steps = w.steps.iter().map(|s| s.size(&w.key));
                    self.live -= steps.sum::<u64>();
                    if self.runs.get(&w.key) == Some(&run) {
                        self.runs.remove(&w.key);
                    }
                }
            }
        }
    }

    /// Drops the messages of `run` that are `dead`; their keys stay.
    fn drop_messages(&mut self, run: u128, dead: impl Fn(&Msg) -> bool) {
        let all: Vec<u64> = self
            .inbox
            .range((run, 0)..=(run, u64::MAX))
            .map(|&(_, id)| id)
            .collect();
        for place in all {
            let id = place & !CONSUMED;
            if let Some(m) = self.messages.get(&id).filter(|m| dead(m)) {
                self.live -= m.size();
                self.messages.remove(&id);
                self.inbox.remove(&(run, place));
            }
        }
    }

    /// Removes up to `n` workflows and messages; `false` once it is empty.
    /// Dropping an index of a million workflows at once would hold the
    /// worker for as long as that takes.
    pub(super) fn shed(&mut self, n: usize) -> bool {
        for _ in 0..n {
            let some = self.workflows.pop_first().is_some()
                | self.runs.pop_first().is_some()
                | self.messages.pop_first().is_some()
                | self.inbox.pop_first().is_some()
                | self.keys.pop_first().is_some();
            if !some {
                return false;
            }
        }
        true
    }
}
