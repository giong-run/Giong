//! What the engine asks of a journal.
//!
//! [`Journal`] is public only so that applications can name it in a bound;
//! its methods are [`Store`]'s, in this private module, so that the format
//! and the calls can change without breaking anyone.

use std::borrow::Cow;
use std::fmt;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use crate::{Code, Error};

/// A workflow's full name in a journal: `<workflow>/<id>`.
pub(crate) type Key = Rc<str>;

/// What a record says happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The workflow started: its input.
    Start = 0,
    /// A step ended: an [`Outcome`].
    Step = 1,
    /// The workflow ended: an [`Outcome`].
    Finish = 2,
}

/// One record of a workflow after its start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Its place in the workflow: 1 for the first step.
    pub seq: u32,
    /// `Step` or `Finish`.
    pub kind: Kind,
    /// The step's name ([`step_name`]), to notice a workflow that took
    /// another path on replay, and to say where it stands; empty for a
    /// finish.
    pub name: Rc<str>,
    /// The encoded [`Outcome`].
    pub data: Vec<u8>,
    /// The number of the message that it received: consumed if, and only
    /// if, this is recorded. Not among what is read back.
    pub takes: Option<u64>,
}

/// The first record of a workflow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    /// The workflow.
    pub key: Key,
    /// Drawn for each start: names this run of the id among all others,
    /// before and after, in the journal and in idempotency keys.
    pub run: u128,
    /// The encoded input.
    pub input: Rc<[u8]>,
}

/// A workflow as the journal holds it.
#[derive(Clone, Debug)]
pub struct Loaded {
    /// How it started.
    pub start: Start,
    /// What it recorded since, in order.
    pub records: Vec<Record>,
}

/// How a step or a workflow ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// With a value, encoded.
    Done(Vec<u8>),
    /// With a failure, as text.
    Failed(String),
}

impl Outcome {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let (tag, bytes): (u8, &[u8]) = match self {
            Outcome::Done(v) => (0, v),
            Outcome::Failed(m) => (1, m.as_bytes()),
        };
        let mut out = Vec::with_capacity(bytes.len() + 1);
        out.push(tag);
        out.extend_from_slice(bytes);
        out
    }

    pub(crate) fn decode(data: &[u8]) -> Result<Outcome, Error> {
        match data {
            [0, value @ ..] => Ok(Outcome::Done(value.to_vec())),
            [1, message @ ..] => Ok(Outcome::Failed(
                String::from_utf8_lossy(message).into_owned(),
            )),
            _ => Err(Error::new(
                Code::DurableDecode,
                format_args!(
                    "{} bytes that are neither a value nor a failure",
                    data.len()
                ),
                "a newer version of giong-durable wrote it: run that version in every process \
                 that shares the journal.",
            )),
        }
    }
}

/// A message for a workflow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The workflow it is for.
    pub to: Key,
    /// What it is about.
    pub topic: String,
    /// With a key, a second message with the same key to the same workflow
    /// is not stored.
    pub key: Option<String>,
    /// The encoded value.
    pub data: Vec<u8>,
    /// The workflow that sends it, and the place of the step that does;
    /// `None` if no workflow does. The key begins with [`BY_A_STEP`] then,
    /// and only then.
    pub from: Option<(Key, u32)>,
}

/// What the key of a message that a workflow sends begins with. After it
/// comes the key of the step.
pub(crate) const BY_A_STEP: &str = "step ";

/// A message that no workflow has, for a record that takes none, and is
/// written all the same by the worker that has the workflow only. The first
/// has the number 1, and those that PostgreSQL's tables are filled up with
/// have negative ones.
pub(crate) const NO_MESSAGE: u64 = 0;

/// What a task waits for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Wait {
    /// The workflow finishes.
    End(Key),
    /// The workflow finishes, or is stuck, or is not there any more.
    Answer(Key),
    /// A message for the workflow comes, on the topic.
    Message(Key, Rc<str>),
}

impl Wait {
    pub(crate) fn key(&self) -> &Key {
        match self {
            Wait::End(key) | Wait::Answer(key) | Wait::Message(key, _) => key,
        }
    }
}

/// What a call for a workflow learns from the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// It has not finished.
    Running,
    /// Its code cannot go on: the error, as text.
    Stuck(String),
    /// It ended with this, an encoded [`Outcome`].
    Ended(Vec<u8>),
}

/// Where a workflow stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// Started and not finished: it runs, or waits, or no worker has taken
    /// it over yet.
    Running,
    /// Its code cannot go on, and a worker that lives holds it: a bug to
    /// fix. [`Durable::call`](crate::Durable::call) returns why, and
    /// [`Durable::stuck`](crate::Durable::stuck) lists them.
    Stuck,
    /// Finished with an output.
    Done,
    /// Finished with a failure.
    Failed,
}

/// What came of asking the journal to keep this worker's lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lease {
    /// Its workflows are still its own.
    Held,
    /// Another worker took them over.
    Lost,
}

/// The journal's side of the engine.
pub trait Store: 'static {
    /// Whether other processes can share the journal, so that a worker must
    /// hold a lease on the workflows it runs.
    const SHARED: bool;

    /// Takes a lease of `length`: workflows started from now on belong to
    /// this worker. Called once before anything else, and again after a
    /// lease was [`Lost`](Lease::Lost).
    fn register(&self, length: Duration) -> impl Future<Output = Result<(), Error>>;

    /// Extends the lease to `length` from now.
    fn renew(&self, length: Duration) -> impl Future<Output = Result<Lease, Error>>;

    /// Ends the lease at once: other workers may take the workflows over.
    fn release(&self) -> impl Future<Output = Result<(), Error>>;

    /// Takes over up to `max` unfinished workflows that no worker holds and
    /// that have one of `names`, and returns them. None means that none can
    /// be had now: one whose record is just being written is left for the
    /// next time.
    fn claim(
        &self,
        names: &[String],
        max: usize,
    ) -> impl Future<Output = Result<Vec<Loaded>, Error>>;

    /// The keys of the unfinished workflows that are this worker's: a claim
    /// or a start may have taken effect although its answer was lost. A
    /// journal whose answers cannot be lost says none.
    fn held(&self) -> impl Future<Output = Result<Vec<Key>, Error>> {
        async { Ok(Vec::new()) }
    }

    /// Workflow `key` as recorded, if it is unfinished and this worker's.
    fn load(&self, key: &Key) -> impl Future<Output = Result<Option<Loaded>, Error>>;

    /// Records a start. Fails with `GIONG-E0705` if the journal holds one
    /// for the key.
    fn start(&self, start: Start) -> impl Future<Output = Result<(), Error>>;

    /// Records a step or the finish of a started workflow. Fails with
    /// `GIONG-E0706` if the journal holds a record at that place; and if the
    /// record is the finish or takes a message, and the workflow is not this
    /// worker's any more.
    fn append(&self, start: &Start, record: Record) -> impl Future<Output = Result<(), Error>>;

    /// Records the start and the finish of a workflow that recorded nothing
    /// between them, in one commit: both are there afterwards, or neither.
    /// Fails with `GIONG-E0705` if the journal holds a start for the key.
    fn start_and_finish(
        &self,
        start: Start,
        finish: Record,
    ) -> impl Future<Output = Result<(), Error>>;

    /// Listens for what other processes store, and tells the waiting
    /// workflows of this one at once. Ends when it cannot, or has nothing
    /// to listen to: then they are told when the engine looks.
    fn listen(&self) -> impl Future<Output = ()> {
        async {}
    }

    /// The input `key` was started with, if it was.
    fn input(&self, key: &Key) -> impl Future<Output = Result<Option<Vec<u8>>, Error>>;

    /// How `key` ended (the encoded [`Outcome`]), if it did.
    fn outcome(&self, key: &Key) -> impl Future<Output = Result<Option<Vec<u8>>, Error>>;

    /// Tells other workers that this one's workflow cannot go on, and why:
    /// for as long as this worker holds it.
    fn stuck(
        &self,
        _key: &Key,
        _run: u128,
        _error: &str,
    ) -> impl Future<Output = Result<(), Error>> {
        async { Ok(()) }
    }

    /// What became of `key`, `None` if it is not there.
    fn answer(&self, key: &Key) -> impl Future<Output = Result<Option<Answer>, Error>> {
        async {
            if let Some(data) = self.outcome(key).await? {
                return Ok(Some(Answer::Ended(data)));
            }
            Ok(self.input(key).await?.map(|_| Answer::Running))
        }
    }

    /// Stores a message for a running workflow. False if the workflow never
    /// started or has finished. A message whose key the workflow already has
    /// one for is not stored again, and that is true.
    ///
    /// Fails with `GIONG-E0706`, and stores nothing, if a workflow sends it
    /// and another worker took workflows of this one over: the one that has
    /// this workflow now may have recorded that nobody was there to get it.
    fn send(&self, message: Message) -> impl Future<Output = Result<bool, Error>>;

    /// The oldest message for `key` on `topic` that is not consumed, with
    /// its number.
    fn receive(
        &self,
        key: &Key,
        topic: &str,
    ) -> impl Future<Output = Result<Option<(u64, Vec<u8>)>, Error>>;

    /// The workflows for which one of `waits` is over.
    fn news(&self, waits: &[Wait]) -> impl Future<Output = Result<Vec<Key>, Error>>;

    /// Deletes everything about up to `max` workflows that finished more
    /// than `older_than` ago; returns how many.
    fn forget(&self, older_than: Duration, max: usize) -> impl Future<Output = Result<u64, Error>>;

    /// For the unfinished workflows named `workflow`: how many recorded a
    /// step `name`, by the value it recorded, and how many recorded none.
    fn tally(&self, workflow: &str, name: &str) -> impl Future<Output = Result<Tally, Error>>;
}

/// How many workflows recorded each value (encoded [`Outcome`]) of one step,
/// and how many recorded none.
#[derive(Clone, Debug, Default)]
pub struct Tally {
    pub(crate) values: Vec<(Vec<u8>, u64)>,
    pub(crate) none: u64,
}

impl Tally {
    /// Counts one workflow, by what it recorded for the step.
    pub(crate) fn count(&mut self, recorded: Option<&[u8]>) {
        let Some(data) = recorded else {
            self.none += 1;
            return;
        };
        match self.values.iter_mut().find(|(v, _)| v == data) {
            Some((_, n)) => *n += 1,
            None => self.values.push((data.to_vec(), 1)),
        }
    }
}

/// A place workflows are journaled: [`FileJournal`](crate::file::FileJournal),
/// [`PgJournal`](crate::postgres::PgJournal) or
/// [`MemoryJournal`](crate::MemoryJournal). Sealed: other crates cannot
/// implement it.
pub trait Journal: Store {}

impl<S: Store> Journal for S {}

/// The most bytes of a workflow's key, its name and id with a `/` between
/// them, and of a topic: they are database keys.
pub(crate) const MAX_KEY: usize = 512;

/// The key of workflow `name` with id `id`.
pub(crate) fn key(name: &str, id: &dyn fmt::Display) -> Result<Key, Error> {
    let key = format!("{name}/{id}");
    if key.len() == name.len() + 1 {
        return Err(Error::config("a workflow's id is empty"));
    }
    if key.len() > MAX_KEY {
        return Err(Error::config(format_args!(
            "the name and id of a workflow have {} bytes together, more than {}",
            key.len() - 1,
            MAX_KEY - 1
        )));
    }
    if key.contains('\0') {
        return Err(Error::config("a workflow's id contains a NUL byte"));
    }
    Ok(key.into())
}

/// Refuses what cannot be a message's topic or its sender's key, which are
/// part of a database index.
pub(crate) fn check_topic(topic: &str) -> Result<(), Error> {
    if topic.len() > MAX_KEY || topic.contains('\0') {
        return Err(Error::config(format_args!(
            "the topic or key of a message has {} bytes, more than {MAX_KEY}, or a NUL byte",
            topic.len()
        )));
    }
    Ok(())
}

/// Whether `name` can name a workflow.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\0'])
}

/// The two parts of a key.
pub(crate) fn split(key: &str) -> (&str, &str) {
    key.split_once('/').unwrap_or((key, ""))
}

/// A step's name as journals hold it: PostgreSQL's texts have no NUL.
pub(crate) fn step_name(name: &str) -> Cow<'_, str> {
    if name.contains('\0') {
        return name.replace('\0', "\u{fffd}").into();
    }
    name.into()
}

/// FNV-1a: stable across builds and platforms, unlike `std`'s hasher.
pub(crate) fn name_hash(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Names one run of an id: a version 7 UUID, the time in milliseconds and
/// then 74 random bits, so that runs that start together lie together in a
/// database's index. `std`'s hasher keys come from the operating system's
/// random source and SipHash spreads them.
pub(crate) fn new_run() -> u128 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let half = || u128::from(RandomState::new().build_hasher().finish());
    let random = half() << 64 | half();
    let time = u128::from(crate::engine::now_ms()) << 80;
    time | 7 << 76 | (random & (0xfff << 64)) | 0b10 << 62 | (random & ((1 << 62) - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_are_uuids_that_differ_and_grow() {
        let runs: Vec<u128> = (0..1000).map(|_| new_run()).collect();
        let distinct: std::collections::HashSet<u128> = runs.iter().copied().collect();
        assert_eq!(distinct.len(), runs.len());
        for r in &runs {
            assert_eq!((r >> 76) & 0xf, 7, "version");
            assert_eq!((r >> 62) & 0b11, 0b10, "variant");
        }
        std::thread::sleep(Duration::from_millis(2));
        assert!(new_run() > runs[999]);
        // Every random bit is used: over a thousand draws, each is seen
        // both set and clear.
        let (or, and) = runs.iter().fold((0, u128::MAX), |(o, a), r| (o | r, a & r));
        let random = 0xfff << 64 | ((1 << 62) - 1);
        assert_eq!(or & random, random);
        assert_eq!(and & random, 0);
    }

    #[test]
    fn keys_hold_a_name_and_any_id() {
        assert_eq!(&*key("pay", &7).unwrap(), "pay/7");
        assert_eq!(split("pay/a/b"), ("pay", "a/b"));
        assert!(key("pay", &"").is_err());
        assert!(key("pay", &"a\0").is_err());
        assert!(key("pay", &"x".repeat(508)).is_ok());
        assert!(key("pay", &"x".repeat(509)).is_err());
        assert!(valid_name("pay") && !valid_name("") && !valid_name("a/b"));
        assert!(!valid_name("a\0b"));
    }
}
