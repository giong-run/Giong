//! A journal in memory, for tests.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::store::{
    split, Answer, Key, Kind, Lease, Loaded, Message, Record, Start, Store, Tally, Wait,
};
use crate::Error;

/// A journal in memory, for an application's tests: nothing survives the
/// process.
///
/// A clone is the journal as another worker sees it, with a lease of its
/// own: engines over clones of one journal behave like processes that share
/// a database. Dropping an engine's runtime, or never calling
/// [`Durable::shutdown`](crate::Durable::shutdown), is a crash.
///
/// A workflow that is to run on it and on another journal is written for any:
/// `async fn checkout<J: Journal>(run: &mut Run<J>, ..)`. `tx_step` is not
/// there for one, since it is a transaction of PostgreSQL: a workflow that
/// uses it is tested on a PostgreSQL database.
#[derive(Default)]
pub struct MemoryJournal {
    world: Rc<RefCell<World>>,
    /// This worker's number, once registered.
    owner: Cell<Option<u64>>,
}

impl fmt::Debug for MemoryJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryJournal")
            .field("workflows", &self.world.borrow().workflows.len())
            .finish_non_exhaustive()
    }
}

impl Clone for MemoryJournal {
    fn clone(&self) -> Self {
        MemoryJournal {
            world: self.world.clone(),
            owner: Cell::new(None),
        }
    }
}

#[derive(Default)]
struct World {
    workflows: BTreeMap<Key, Workflow>,
    /// When each owner's lease ends.
    leases: HashMap<u64, Instant>,
    owners: u64,
    messages: u64,
}

struct Workflow {
    start: Start,
    owner: u64,
    records: Vec<Record>,
    finished: Option<Instant>,
    /// Its owner says it cannot go on.
    stuck: Option<String>,
    messages: Vec<(u64, Message, bool)>,
}

impl World {
    fn holds(&self, owner: u64) -> bool {
        self.leases
            .get(&owner)
            .is_some_and(|&end| end > Instant::now())
    }

    /// Why `w` cannot go on, if its worker says so and is there.
    fn stuck<'w>(&self, w: &'w Workflow) -> Option<&'w String> {
        w.stuck.as_ref().filter(|_| self.holds(w.owner))
    }
}

impl MemoryJournal {
    /// An empty journal.
    pub fn new() -> Self {
        MemoryJournal::default()
    }

    /// How many steps the workflow `name` with id `id` recorded.
    pub fn steps(&self, name: &str, id: &str) -> usize {
        let world = self.world.borrow();
        world
            .workflows
            .get(format!("{name}/{id}").as_str())
            .map_or(0, |w| {
                w.records.iter().filter(|r| r.kind == Kind::Step).count()
            })
    }

    /// The number of the worker that has the workflow `key`.
    #[cfg(test)]
    pub(crate) fn owner_of(&self, key: &str) -> Option<u64> {
        self.world.borrow().workflows.get(key).map(|w| w.owner)
    }

    /// How many times a worker registered.
    #[cfg(test)]
    pub(crate) fn owners(&self) -> u64 {
        self.world.borrow().owners
    }

    /// How many leases nobody gave up or acted on the end of.
    #[cfg(test)]
    pub(crate) fn leases(&self) -> usize {
        self.world.borrow().leases.len()
    }

    fn owner(&self) -> u64 {
        self.owner.get().unwrap_or(0)
    }
}

impl Store for MemoryJournal {
    const SHARED: bool = true;

    async fn register(&self, length: Duration) -> Result<(), Error> {
        let mut world = self.world.borrow_mut();
        world.owners += 1;
        let owner = world.owners;
        world.leases.insert(owner, Instant::now() + length);
        self.owner.set(Some(owner));
        Ok(())
    }

    async fn renew(&self, length: Duration) -> Result<Lease, Error> {
        match self.world.borrow_mut().leases.get_mut(&self.owner()) {
            Some(end) => {
                *end = Instant::now() + length;
                Ok(Lease::Held)
            }
            None => Ok(Lease::Lost),
        }
    }

    async fn release(&self) -> Result<(), Error> {
        self.world.borrow_mut().leases.remove(&self.owner());
        Ok(())
    }

    async fn claim(&self, names: &[String], max: usize) -> Result<Vec<Loaded>, Error> {
        let mut world = self.world.borrow_mut();
        let me = self.owner();
        // One moment for all of them: this worker's own lease must not end
        // between two looks, and be taken for that of another.
        let now = Instant::now();
        if !world.holds(me) {
            return Ok(Vec::new());
        }
        // An owner whose lease ended is gone for good from the first claim.
        world.leases.retain(|_, end| *end > now);
        let World {
            workflows, leases, ..
        } = &mut *world;
        let mut out = Vec::new();
        for w in workflows.values_mut() {
            if out.len() == max {
                break;
            }
            let name = split(&w.start.key).0;
            if w.finished.is_none()
                && !leases.contains_key(&w.owner)
                && names.iter().any(|n| n == name)
            {
                w.owner = me;
                w.stuck = None;
                out.push(Loaded {
                    start: w.start.clone(),
                    records: w.records.clone(),
                });
            }
        }
        Ok(out)
    }

    async fn held(&self) -> Result<Vec<Key>, Error> {
        let world = self.world.borrow();
        let mine = |w: &&Workflow| w.finished.is_none() && w.owner == self.owner();
        let mine = world.workflows.values().filter(mine);
        Ok(mine.map(|w| w.start.key.clone()).collect())
    }

    async fn load(&self, key: &Key) -> Result<Option<Loaded>, Error> {
        let world = self.world.borrow();
        Ok(world
            .workflows
            .get(key)
            .filter(|w| w.finished.is_none() && w.owner == self.owner())
            .map(|w| Loaded {
                start: w.start.clone(),
                records: w.records.clone(),
            }))
    }

    async fn start(&self, start: Start) -> Result<(), Error> {
        let mut world = self.world.borrow_mut();
        if world.workflows.contains_key(&start.key) {
            return Err(Error::already_started(&start.key));
        }
        let owner = self.owner();
        world.workflows.insert(
            start.key.clone(),
            Workflow {
                start,
                owner,
                records: Vec::new(),
                finished: None,
                stuck: None,
                messages: Vec::new(),
            },
        );
        Ok(())
    }

    async fn append(&self, start: &Start, record: Record) -> Result<(), Error> {
        let key = &start.key;
        let mut world = self.world.borrow_mut();
        let w = match world.workflows.get_mut(key) {
            Some(w) if w.start.run == start.run => w,
            // Forgotten, and perhaps started again since.
            _ => return Err(Error::conflict(key, record.seq)),
        };
        let finish = record.kind == Kind::Finish;
        // A worker that was replaced does not end the workflow, nor does it
        // take a message that its successor waits for.
        let mine = w.finished.is_none() && w.owner == self.owner();
        let refused = !mine && (finish || record.takes.is_some());
        if refused || w.records.iter().any(|r| r.seq == record.seq) {
            return Err(Error::conflict(key, record.seq));
        }
        if finish {
            w.finished = Some(Instant::now());
        }
        for m in w.messages.iter_mut().filter(|m| Some(m.0) == record.takes) {
            m.2 = true;
        }
        w.records.push(Record {
            takes: None,
            ..record
        });
        Ok(())
    }

    async fn start_and_finish(&self, start: Start, finish: Record) -> Result<(), Error> {
        // In one poll: nobody sees it between the two.
        self.start(start.clone()).await?;
        self.append(&start, finish).await
    }

    async fn input(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        let world = self.world.borrow();
        Ok(world.workflows.get(key).map(|w| w.start.input.to_vec()))
    }

    async fn outcome(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        let world = self.world.borrow();
        Ok(world.workflows.get(key).and_then(|w| {
            let finish = w.records.iter().find(|r| r.kind == Kind::Finish);
            finish.map(|r| r.data.clone())
        }))
    }

    async fn stuck(&self, key: &Key, run: u128, error: &str) -> Result<(), Error> {
        if let Some(w) = self.world.borrow_mut().workflows.get_mut(key) {
            if w.start.run == run && w.owner == self.owner() {
                w.stuck = Some(error.to_owned());
            }
        }
        Ok(())
    }

    async fn answer(&self, key: &Key) -> Result<Option<Answer>, Error> {
        let outcome = self.outcome(key).await?;
        let world = self.world.borrow();
        Ok(world.workflows.get(key).map(|w| match outcome {
            Some(data) => Answer::Ended(data),
            None => match world.stuck(w) {
                Some(error) => Answer::Stuck(error.clone()),
                None => Answer::Running,
            },
        }))
    }

    async fn send(&self, message: Message) -> Result<bool, Error> {
        let mut world = self.world.borrow_mut();
        if let Some((key, seq)) = &message.from {
            if !world.leases.contains_key(&self.owner()) {
                return Err(Error::conflict(key, *seq));
            }
        }
        world.messages += 1;
        let id = world.messages;
        let Some(w) = world.workflows.get_mut(&message.to) else {
            return Ok(false);
        };
        let key = &message.key;
        if key.is_some() && w.messages.iter().any(|(_, m, _)| m.key == *key) {
            return Ok(true);
        }
        if w.finished.is_some() {
            return Ok(false);
        }
        w.messages.push((id, message, false));
        Ok(true)
    }

    async fn receive(&self, key: &Key, topic: &str) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let world = self.world.borrow();
        let messages = world.workflows.get(key).map(|w| &w.messages[..]);
        Ok(messages
            .unwrap_or_default()
            .iter()
            .find(|(_, m, consumed)| !consumed && m.topic == topic)
            .map(|(id, m, _)| (*id, m.data.clone())))
    }

    async fn news(&self, waits: &[Wait]) -> Result<Vec<Key>, Error> {
        let world = self.world.borrow();
        let over = |wait: &&Wait| {
            let Some(w) = world.workflows.get(wait.key()) else {
                return matches!(wait, Wait::Answer(_));
            };
            match wait {
                Wait::End(_) => w.finished.is_some(),
                Wait::Answer(_) => w.finished.is_some() || world.stuck(w).is_some(),
                Wait::Message(_, topic) => w
                    .messages
                    .iter()
                    .any(|(_, m, consumed)| !consumed && *m.topic == **topic),
            }
        };
        let over = waits.iter().filter(over);
        Ok(over.map(|wait| wait.key().clone()).collect())
    }

    async fn forget(&self, older_than: Duration, max: usize) -> Result<u64, Error> {
        let mut world = self.world.borrow_mut();
        let old: Vec<Key> = world
            .workflows
            .iter()
            .filter(|(_, w)| w.finished.is_some_and(|at| at.elapsed() >= older_than))
            .map(|(key, _)| key.clone())
            .take(max)
            .collect();
        for key in &old {
            world.workflows.remove(key);
        }
        Ok(old.len() as u64)
    }

    async fn tally(&self, workflow: &str, name: &str) -> Result<Tally, Error> {
        let world = self.world.borrow();
        let mut tally = Tally::default();
        for w in world.workflows.values() {
            if w.finished.is_some() || split(&w.start.key).0 != workflow {
                continue;
            }
            // All of them steps: it has not finished.
            let found = w.records.iter().find(|r| *r.name == *name);
            tally.count(found.map(|r| r.data.as_slice()));
        }
        Ok(tally)
    }
}
