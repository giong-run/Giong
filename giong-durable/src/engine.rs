//! The engine: it starts workflows, runs them, and goes on with those that
//! another process, or an earlier run of this one, left unfinished.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::{pending, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use giong::sync::{mpsc, oneshot, Notify};
use giong::JoinHandle;

use crate::news::{tell, News};
use crate::retry::doubling;
use crate::store::{
    self, Answer, Journal, Key, Lease, Loaded, Message, Outcome, Start, Status, Wait,
};
use crate::value::encoded;
use crate::value::sealed::Value as _;
use crate::{Code, Error, Failure, Run, Value};

/// A workflow's code with its types erased: it reads its input from the run
/// and returns its output encoded, or the text of its failure.
type Body<J> = Rc<dyn for<'a> Fn(&'a mut Run<J>) -> Pin<Box<dyn Future<Output = Outcome> + 'a>>>;

/// A workflow as it was registered.
struct Registered<J: Journal> {
    body: Body<J>,
    /// Whether these bytes are an input it can read.
    takes: fn(&[u8]) -> Result<(), Error>,
}

/// How long a start waits for a lease that ran out to be renewed. Not long:
/// while the journal does not answer, whoever asks should learn of it.
const DOUBT: Duration = Duration::from_secs(1);

/// How many workflows one claim takes over.
const CLAIM: usize = 64;
/// How many finished workflows one statement deletes.
const FORGET: usize = 1000;
/// How many waiting workflows one look for news covers.
const NEWS: usize = 1000;
/// The first and the longest wait before the journal is asked again after
/// an error.
const BACKOFF: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(10));

/// Settings for a [`Durable`] engine, from [`Durable::builder`].
pub struct Builder<J: Journal> {
    journal: J,
    workflows: Vec<(String, Registered<J>)>,
    lease: Duration,
    poll: Duration,
    forget_after: Duration,
}

impl<J: Journal> fmt::Debug for Builder<J> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.workflows.iter().map(|(name, _)| &**name).collect();
        f.debug_struct("Builder")
            .field("workflows", &names)
            .field("lease", &self.lease)
            .field("poll", &self.poll)
            .field("forget_after", &self.forget_after)
            .finish_non_exhaustive()
    }
}

impl<J: Journal> Builder<J> {
    /// Registers the workflow `name`, run by `body`: an async function that
    /// takes a [`Run`] and the workflow's input, and returns its output.
    ///
    /// What else the function needs, a client or settings, is captured by an
    /// `async move` closure around it:
    ///
    /// ```
    /// # use giong_durable::{Durable, Failure, MemoryJournal, Run};
    /// # use std::rc::Rc;
    /// struct Shop {
    ///     payments: String,
    /// }
    ///
    /// async fn checkout(
    ///     run: &mut Run<MemoryJournal>,
    ///     shop: &Shop,
    ///     order: i64,
    /// ) -> Result<(), Failure> {
    ///     // ...
    /// #   let _ = (run, &shop.payments, order);
    ///     Ok(())
    /// }
    ///
    /// let shop = Rc::new(Shop { payments: "https://payments.internal".into() });
    /// let builder = Durable::builder(MemoryJournal::new())
    ///     .workflow("checkout", async move |run, order| checkout(run, &shop, order).await);
    /// # let _ = builder;
    /// ```
    ///
    /// A closure that is not `async`, `|run, order| checkout(run, ..)`, does
    /// not compile here ("implementation of `AsyncFn` is not general
    /// enough").
    ///
    /// The name is part of every id in the journal: once workflows were
    /// started under it, renaming it strands them.
    pub fn workflow<I, O, F>(mut self, name: &str, body: F) -> Self
    where
        I: Value + 'static,
        O: Value + 'static,
        F: AsyncFn(&mut Run<J>, I) -> Result<O, Failure> + 'static,
    {
        let body = Rc::new(body);
        let erased: Body<J> = Rc::new(move |run| {
            let body = body.clone();
            Box::pin(async move {
                let input = I::decode(&run.start.input).map_err(|e| {
                    let key = &run.start.key;
                    e.of(format_args!(
                        "the input that workflow {key} started with is"
                    ))
                });
                let input = run.unbroken(input).await;
                match body(run, input).await {
                    Ok(output) => Outcome::Done(run.unbroken(encoded(&output)).await),
                    Err(failure) => Outcome::Failed(failure.text()),
                }
            })
        });
        let registered = Registered {
            body: erased,
            takes: |input| I::decode(input).map(drop),
        };
        self.workflows.push((name.to_owned(), registered));
        self
    }

    /// How long this worker's workflows stay its own when it stops
    /// answering: 30 seconds unless changed.
    ///
    /// Workers that share a journal each hold a lease on the workflows they
    /// run, and renew it three times in this time. When a process dies, the
    /// others take its workflows over once the lease ran out, so a shorter
    /// lease means a shorter pause after a crash; too short a lease takes
    /// workflows away from a worker that was only slow. A process that ends
    /// with [`Durable::shutdown`] gives its workflows up, and the others
    /// have them within a [`poll`](Self::poll).
    ///
    /// A journal that one process has for itself has no lease.
    pub fn lease(mut self, length: Duration) -> Self {
        self.lease = length.clamp(
            Duration::from_millis(100),
            Duration::from_secs(365 * 86_400),
        );
        self
    }

    /// How often this worker asks the journal for what other processes did:
    /// every second unless changed. One query asks whether a worker is gone
    /// that left workflows to take over; another, for each 1,000 workflows
    /// that wait for a message or a finish, whether it came. What happens in
    /// this process wakes them at once.
    pub fn poll(mut self, every: Duration) -> Self {
        self.poll = every.max(Duration::from_millis(1));
        self
    }

    /// How long a finished workflow stays in the journal: 30 days unless
    /// changed; `Duration::MAX` keeps them all.
    ///
    /// Until then its output can be read, and starting its id again with the
    /// same input is answered by it. After that the id is free.
    ///
    /// Keep it well above the time for which a process may be suspended, or
    /// a message be on its way: with PostgreSQL, what such a one writes for a
    /// workflow that was forgotten meanwhile is never read, and stays in the
    /// tables.
    pub fn forget_after(mut self, time: Duration) -> Self {
        self.forget_after = time;
        self
    }

    /// Opens the journal and starts the engine on this worker: it goes on
    /// with the unfinished workflows no other worker holds, and runs those
    /// started from now on.
    ///
    /// Cancel safe: if the future is dropped, no engine runs. With a journal
    /// that workers share, the workflows it had just claimed wait until its
    /// lease has run out, and then for another worker.
    pub async fn open(self) -> Result<Durable<J>, Error> {
        let mut bodies = HashMap::new();
        for (name, workflow) in self.workflows {
            if !store::valid_name(&name) {
                return Err(Error::config(format_args!(
                    "{name:?} cannot name a workflow"
                )));
            }
            if bodies.insert(name.clone(), workflow).is_some() {
                return Err(Error::config(format_args!(
                    "two workflows are registered as {name:?}"
                )));
            }
        }
        let (jobs, queue) = mpsc::unbounded();
        let engine = Rc::new(Engine {
            journal: self.journal,
            names: bodies.keys().cloned().collect(),
            bodies,
            lease: self.lease,
            poll: self.poll,
            forget_after: self.forget_after,
            live: RefCell::default(),
            stuck: RefCell::default(),
            closing: Cell::new(false),
            shut: Shut::default(),
            ends: RefCell::default(),
            losses: Cell::new(0),
            complained: Cell::new(None),
            failing: RefCell::default(),
            held_until: Cell::new(None),
            held: Notify::new(),
            in_doubt: Cell::new(None),
            claims_from: Cell::new(None),
            busy: Cell::new(0),
            rest: Notify::new(),
            waiting: RefCell::default(),
            jobs,
            tasks: RefCell::default(),
        });
        engine.register().await?;
        // The first claim is made here, so that a journal that cannot be
        // read fails the opening rather than some later moment.
        let first = engine.journal.claim(&engine.names, CLAIM).await?;
        let more = !first.is_empty();
        engine.adopt(first);
        let mut tasks = vec![
            giong::spawn(run_jobs(Closes(engine.clone()), queue)),
            giong::spawn(claim_abandoned(engine.clone(), more)),
        ];
        if J::SHARED {
            tasks.push(giong::spawn(keep_lease(engine.clone())));
            tasks.push(giong::spawn(look_for_news(engine.clone())));
            let e = engine.clone();
            tasks.push(giong::spawn(async move { e.journal.listen().await }));
        }
        if self.forget_after != Duration::MAX {
            tasks.push(giong::spawn(forget_finished(engine.clone())));
        }
        *engine.tasks.borrow_mut() = tasks;
        Ok(Durable(engine))
    }
}

/// Whether [`Durable::start`] started the workflow, or an earlier call had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Started {
    /// This call started it.
    Now,
    /// It was started before with the same input, and may have finished.
    Before,
}

/// A workflow this worker gave up on: see [`Durable::stuck`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Stuck {
    /// The name the workflow is registered under.
    pub workflow: String,
    /// Its id.
    pub id: String,
    /// Why it cannot go on.
    pub error: Error,
}

/// The engine of one worker: it runs the workflows registered with its
/// [`Builder`]. Clones are handles to the same engine, which goes on until
/// [`shutdown`](Self::shutdown) or the runtime's end, whether or not a
/// handle is left.
pub struct Durable<J: Journal>(Rc<Engine<J>>);

impl<J: Journal> Clone for Durable<J> {
    fn clone(&self) -> Self {
        Durable(self.0.clone())
    }
}

impl<J: Journal> fmt::Debug for Durable<J> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Durable")
            .field("workflows", &self.0.names)
            .field("running", &self.running())
            .field("stuck", &self.0.stuck.borrow().len())
            .finish_non_exhaustive()
    }
}

impl<J: Journal> Durable<J> {
    /// An engine over `journal`, to register workflows with.
    pub fn builder(journal: J) -> Builder<J> {
        Builder {
            journal,
            workflows: Vec::new(),
            lease: Duration::from_secs(30),
            poll: Duration::from_secs(1),
            forget_after: Duration::from_secs(30 * 24 * 3600),
        }
    }

    /// Starts the workflow `name` with id `id`. When this returns, the start
    /// is durable: the workflow will run to its end, whatever happens to
    /// this process.
    ///
    /// The input has the type that the workflow's function takes, or is
    /// refused with `GIONG-E0702`: for an `i64` that is `&1042i64`, since a
    /// plain `&1042` is an `i32`.
    ///
    /// Starting an id again with the same input starts nothing and is
    /// [`Started::Before`], so a request that arrives twice does its work
    /// once; with another input it is `GIONG-E0705`. Inputs are compared as
    /// they are recorded, byte for byte: a map in a `Json<T>` has to be one
    /// with an order, a `BTreeMap`.
    ///
    /// Every worker that shares the journal knows the id. With a
    /// [`FileJournal`](crate::file::FileJournal) that is this worker alone.
    ///
    /// Cancel safe: if the future is dropped, the workflow may still be
    /// started, and then runs. Start it again with the same id and input to
    /// be sure.
    pub async fn start<I: Value>(
        &self,
        name: &str,
        id: impl fmt::Display,
        input: &I,
    ) -> Result<Started, Error> {
        let key = self.0.key(name, &id)?;
        let input = self.0.input(&key, input)?;
        self.0.start(key, input).await
    }

    /// Runs the workflow `name` with id `id` and returns its output, or the
    /// failure it finished with (`GIONG-E0708`). The output is durable when
    /// this returns.
    ///
    /// Calling an id again with the same input runs nothing again: it waits
    /// for the workflow, or returns what it finished with. With another
    /// input it is `GIONG-E0705`. If the workflow is [`stuck`](Self::stuck),
    /// on this worker or another, it returns why.
    ///
    /// The start is recorded together with the workflow's first
    /// transactional step, or before its first other step, or together with
    /// the end of a workflow that had none: with a transactional step or
    /// none, one write less than [`start`](Self::start).
    ///
    /// A workflow waits while the journal does not answer, and so does a
    /// call for it: put a timeout around this to stop waiting. Only a call
    /// for a workflow that another worker runs returns `GIONG-E0700` then;
    /// make it again.
    ///
    /// Cancel safe: if the future is dropped, the workflow goes on, and
    /// calling again waits for it.
    pub async fn call<I: Value, O: Value>(
        &self,
        name: &str,
        id: impl fmt::Display,
        input: &I,
    ) -> Result<O, Error> {
        let key = self.0.key(name, &id)?;
        let input = self.0.input(&key, input)?;
        match self.0.call(&key, input).await? {
            Outcome::Done(data) => O::decode(&data).map_err(|e| of_output(&key, e)),
            Outcome::Failed(message) => Err(Error::workflow_failed(&key, &message)),
        }
    }

    /// The output of a workflow, `None` while it runs or if it was never
    /// started, and `GIONG-E0708` if it finished with a failure. It is `None`
    /// for one that is stuck, too: see [`status`](Self::status).
    ///
    /// Cancel safe: it only reads the journal.
    pub async fn output<O: Value>(
        &self,
        name: &str,
        id: impl fmt::Display,
    ) -> Result<Option<O>, Error> {
        let key = store::key(name, &id)?;
        match self.0.outcome(&key).await? {
            None => Ok(None),
            Some(Outcome::Done(data)) => {
                let output = O::decode(&data).map_err(|e| of_output(&key, e))?;
                Ok(Some(output))
            }
            Some(Outcome::Failed(message)) => Err(Error::workflow_failed(&key, &message)),
        }
    }

    /// Where a workflow stands, or `None` if it was never started (or was
    /// forgotten since). Any worker that shares the journal can tell, also
    /// that it is [`Stuck`](Status::Stuck) on another one.
    ///
    /// Cancel safe: it only reads the journal.
    pub async fn status(&self, name: &str, id: impl fmt::Display) -> Result<Option<Status>, Error> {
        let key = store::key(name, &id)?;
        let stuck = self.0.stuck.borrow().contains_key(&key);
        Ok(match self.0.journal.answer(&key).await? {
            None => None,
            Some(Answer::Ended(data)) => Some(match self.0.ended(&key, &data)? {
                Outcome::Done(_) => Status::Done,
                Outcome::Failed(_) => Status::Failed,
            }),
            Some(Answer::Stuck(_)) => Some(Status::Stuck),
            Some(Answer::Running) if stuck => Some(Status::Stuck),
            Some(Answer::Running) => Some(Status::Running),
        })
    }

    /// Sends `value` to a running workflow on `topic`: it is durable when
    /// this returns, and [`Run::recv`] of that workflow and topic takes it,
    /// in the order of sending. `GIONG-E0709` if the workflow never started
    /// or has finished.
    ///
    /// Not cancel safe: if the future is dropped, the message may still be
    /// stored. Use [`send_once`](Self::send_once) to send it again safely.
    pub async fn send<T: Value>(
        &self,
        name: &str,
        id: impl fmt::Display,
        topic: &str,
        value: &T,
    ) -> Result<(), Error> {
        let key = store::key(name, &id)?;
        store::check_topic(topic)?;
        self.0.send(key, topic, None, encoded(value)?).await
    }

    /// [`send`](Self::send), once for each `once`: a second message with the
    /// same `once` to the same workflow is not stored. A webhook delivered
    /// twice, say, passes its own id here.
    ///
    /// Cancel safe: send it again to be sure it is stored.
    pub async fn send_once<T: Value>(
        &self,
        name: &str,
        id: impl fmt::Display,
        topic: &str,
        once: &str,
        value: &T,
    ) -> Result<(), Error> {
        let key = store::key(name, &id)?;
        store::check_topic(topic)?;
        store::check_topic(once)?;
        // Workflows key the messages they send with their step
        // (`Run::send`): another prefix keeps the two apart.
        let once = format!("once {once}");
        self.0.send(key, topic, Some(once), encoded(value)?).await
    }

    /// How many unfinished workflows named `name` recorded each version of
    /// `change` (see [`Run::version`]), and how many recorded none.
    ///
    /// A branch for version `v` above 0 can be removed once no unfinished
    /// workflow recorded `v`. The branch for version 0 (the code from before
    /// the change) can be removed once `unrecorded` is 0, or once every
    /// workflow it counts was started by code that has the change: those
    /// record the latest version when they reach it.
    ///
    /// It reads every unfinished workflow of that name: an operator's
    /// query, not one for each request.
    ///
    /// Cancel safe: it only reads the journal.
    pub async fn versions(&self, name: &str, change: &str) -> Result<Versions, Error> {
        let step = crate::run::version_step(change);
        let tally = self.0.journal.tally(name, &store::step_name(&step)).await?;
        let mut recorded = Vec::with_capacity(tally.values.len());
        let whose = |e: Error| {
            e.of(format_args!(
                "step {step:?} of a workflow {name:?} recorded"
            ))
        };
        for (data, workflows) in tally.values {
            if let Outcome::Done(v) = Outcome::decode(&data).map_err(whose)? {
                recorded.push((u32::decode(&v).map_err(whose)?, workflows));
            }
        }
        recorded.sort_unstable();
        Ok(Versions {
            recorded,
            unrecorded: tally.none,
        })
    }

    /// Deletes what the journal holds of the workflows that finished more
    /// than `older_than` ago, now rather than when
    /// [`Builder::forget_after`] says; returns how many workflows that was.
    /// Their ids can be started again, and nothing tells a repeated start
    /// from a new one any more.
    ///
    /// Cancel safe: it deletes up to 1,000 workflows at a time, each batch
    /// whole or not at all.
    pub async fn forget(&self, older_than: Duration) -> Result<u64, Error> {
        self.0.open()?;
        let mut all = 0;
        loop {
            let n = self.0.journal.forget(older_than, FORGET).await?;
            all += n;
            if n < FORGET as u64 {
                return Ok(all);
            }
        }
    }

    /// The workflows this worker holds and cannot go on with: their code
    /// took another path than the journal has, a recorded value no longer
    /// decodes, it starts a workflow that is not registered, or it panicked.
    /// Each is a bug in the workflow's code, is printed to standard error
    /// when it happens, and is tried again when the process starts next.
    ///
    /// Those of all workers are in PostgreSQL: `SELECT key, stuck FROM
    /// giong_durable_workflows WHERE stuck IS NOT NULL`.
    pub fn stuck(&self) -> Vec<Stuck> {
        self.0
            .stuck
            .borrow()
            .iter()
            .map(|(key, error)| {
                let (workflow, id) = store::split(key);
                Stuck {
                    workflow: workflow.to_owned(),
                    id: id.to_owned(),
                    error: error.clone(),
                }
            })
            .collect()
    }

    /// How many workflows this worker runs now, waiting ones included. One that
    /// has ended counts until the worker hears that its end is recorded, which
    /// may be a moment after a call for it returned.
    pub fn running(&self) -> usize {
        self.0.live.borrow().len()
    }

    /// The journal.
    pub fn journal(&self) -> &J {
        &self.0.journal
    }

    /// Stops the engine: no step begins from now on, those running have
    /// `grace` to end, and then this worker gives its workflows up, for
    /// other processes to take over within a [`poll`](Builder::poll) instead
    /// of when the lease runs out. Calls that wait for a workflow get `GIONG-E0712`, and so does
    /// whoever starts one or sends a message after this.
    ///
    /// Call it when the process is about to end, once the requests that use
    /// the engine are answered, and not from a workflow, which it ends. Without it nothing is lost, but the others
    /// wait for the lease to run out, and a runtime with a
    /// [`shutdown_grace`](giong::Builder::shutdown_grace) waits for all of
    /// it, since the engine's own tasks do not end by themselves.
    ///
    /// A second call waits for the first. If the lease could not be given up
    /// (`GIONG-E0700`), it can be called again.
    ///
    /// Not cancel safe: dropped, it leaves an engine that begins no step
    /// and keeps its lease, until it is called again.
    pub async fn shutdown(&self, grace: Duration) -> Result<(), Error> {
        self.0.shutdown(grace).await
    }
}

/// How many unfinished workflows follow each version of one change: see
/// [`Durable::versions`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Versions {
    /// `(version, workflows)` for each version recorded, lowest first.
    pub recorded: Vec<(u32, u64)>,
    /// Unfinished workflows with no record of the change: those older code
    /// took past the change point (version 0), and those that have not
    /// reached it yet.
    pub unrecorded: u64,
}

/// A workflow this worker runs.
pub(crate) struct Live {
    key: Key,
    input: Rc<[u8]>,
    task: RefCell<Option<JoinHandle<()>>>,
    /// The start is in the journal.
    durable: Cell<bool>,
    end: RefCell<Option<End>>,
    /// `durable` or `end` changed.
    changed: Notify,
    /// `end` changed: apart, so that who waits for that is not woken by the
    /// start.
    over: Notify,
    /// Why the workflow's code cannot go on from where it is: set by the
    /// [`Run`] it was given, and taken by the engine.
    pub(crate) broken: RefCell<Option<Error>>,
    /// The last step whose database seemed to go away under it, how often in a
    /// row it did, and how often in a row though the journal took writes.
    #[cfg(feature = "postgres")]
    lost: Cell<(u32, u32, u32)>,
}

/// How this worker's part in a workflow ended.
#[derive(Clone)]
enum End {
    Finished(Outcome),
    /// Another worker has it: the journal will tell.
    Elsewhere,
    /// Its start failed, and is not in the journal.
    NeverStarted,
    Failed(Error),
}

impl Live {
    pub(crate) fn started(&self) {
        self.durable.set(true);
        self.changed.notify_waiters();
    }

    /// Counts that the database seemed to go away under the step `seq`: how
    /// often in a row it did, and how often though it `takes_writes`.
    #[cfg(feature = "postgres")]
    pub(crate) fn lost_again(&self, seq: u32, takes_writes: bool) -> (u32, u32) {
        let (all, there) = match self.lost.get() {
            (last, all, there) if last == seq => (all + 1, there + 1),
            _ => (1, 1),
        };
        let there = if takes_writes { there } else { 0 };
        self.lost.set((seq, all, there));
        (all, there)
    }

    async fn ended(&self) -> End {
        loop {
            let over = self.over.notified();
            if let Some(end) = &*self.end.borrow() {
                return end.clone();
            }
            over.await;
        }
    }

    /// Waits until the start is in the journal, or this worker's part is
    /// over, and returns how it ended if it did.
    async fn durable_or_ended(&self) -> Option<End> {
        loop {
            let changed = self.changed.notified();
            let end = self.end.borrow().clone();
            if self.durable.get() || end.is_some() {
                return end;
            }
            changed.await;
        }
    }
}

/// What a new task has to begin with.
enum Begin {
    /// Record the start, and say when that is done.
    Start(Start, oneshot::Sender<Result<(), Error>>),
    /// Run at once; the first step records the start.
    Call(Start),
    /// Go on.
    Resume(Loaded),
}

type Job = (Rc<Live>, Begin);

pub(crate) struct Engine<J: Journal> {
    pub(crate) journal: J,
    names: Vec<String>,
    bodies: HashMap<String, Registered<J>>,
    lease: Duration,
    poll: Duration,
    forget_after: Duration,
    live: RefCell<HashMap<Key, Rc<Live>>>,
    stuck: RefCell<BTreeMap<Key, Error>>,
    closing: Cell<bool>,
    shut: Shut,
    ends: RefCell<Ends>,
    /// Counts the leases this worker lost.
    losses: Cell<u32>,
    /// When it last said on standard error that the journal fails.
    complained: Cell<Option<Instant>>,
    failing: RefCell<Failing>,
    /// The lease is certain until then (a shared journal only); `None` when
    /// it is known to be lost.
    held_until: Cell<Option<Instant>>,
    /// The lease was confirmed, or the engine closes.
    held: Notify,
    /// When the answer to a claim or a start was lost last: the journal may
    /// hold workflows for this worker that it does not know of.
    in_doubt: Cell<Option<Instant>>,
    /// Until then this worker takes nobody's workflows over: the journal was
    /// away, and the leases that ran out meanwhile are those of workers that
    /// live and are about to renew them.
    claims_from: Cell<Option<Instant>>,
    /// Step bodies and journal writes in progress.
    busy: Cell<usize>,
    /// `busy` fell to 0.
    rest: Notify,
    /// The workflows somebody here waits for news of, with how many do.
    waiting: RefCell<HashMap<Wait, usize>>,
    /// New workflows go through a task of the engine's own, so that they do
    /// not inherit the caller's budget, grants or deadline.
    jobs: mpsc::UnboundedSender<Job>,
    tasks: RefCell<Vec<JoinHandle<()>>>,
}

/// Held while a step's body runs or a record is being written.
pub(crate) struct Busy<'e> {
    count: &'e Cell<usize>,
    rest: &'e Notify,
}

/// Where a [`Busy`] was given back for a while.
pub(crate) struct Paused<'e> {
    count: &'e Cell<usize>,
    rest: &'e Notify,
}

impl<'e> Busy<'e> {
    pub(crate) fn pause(self) -> Paused<'e> {
        Paused {
            count: self.count,
            rest: self.rest,
        }
    }
}

impl<'e> Paused<'e> {
    pub(crate) fn resume(self) -> Busy<'e> {
        self.count.set(self.count.get() + 1);
        Busy {
            count: self.count,
            rest: self.rest,
        }
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.count.set(self.count.get() - 1);
        if self.count.get() == 0 {
            self.rest.notify_waiters();
        }
    }
}

/// Which workflows ended here while others were read from the journal. A
/// workflow that is claimed may be asked for at the same moment, and run to
/// its end before all that was claimed with it is read: what was read of it
/// is then not where it stands, and running it from there would run its last
/// steps again.
#[derive(Default)]
struct Ends {
    /// The reads that are on their way.
    reads: usize,
    count: u64,
    /// The last end of each workflow, counted, while there are reads.
    of: HashMap<Key, u64>,
}

impl Ends {
    fn add(&mut self, key: &Key) {
        if self.reads > 0 {
            self.count += 1;
            self.of.insert(key.clone(), self.count);
        }
    }
}

/// A read of workflows this worker will run.
struct Taking<'e> {
    ends: &'e RefCell<Ends>,
    from: u64,
}

impl Taking<'_> {
    /// Whether `key` ended here since the read began.
    fn is_stale(&self, key: &Key) -> bool {
        self.ends
            .borrow()
            .of
            .get(key)
            .is_some_and(|&n| n > self.from)
    }
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        let mut ends = self.ends.borrow_mut();
        ends.reads -= 1;
        if ends.reads == 0 {
            ends.of = HashMap::new();
        }
    }
}

/// Lists a workflow among those waited for, until dropped.
struct Listed<'e> {
    waiting: &'e RefCell<HashMap<Wait, usize>>,
    wait: Wait,
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        let mut waiting = self.waiting.borrow_mut();
        if let Some(n) = waiting.get_mut(&self.wait) {
            *n -= 1;
            if *n == 0 {
                waiting.remove(&self.wait);
            }
        }
    }
}

/// `e`, met reading the output of workflow `key`.
fn of_output(key: &str, e: Error) -> Error {
    e.of(format_args!("the output of workflow {key} is"))
}

/// The time since the Unix epoch, by the wall clock.
fn wall_clock() -> Duration {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    #[cfg(test)]
    let now = {
        let by = CLOCK_SET_BY.get();
        let far = Duration::from_millis(by.unsigned_abs());
        if by < 0 {
            now - far
        } else {
            now + far
        }
    };
    now
}

#[cfg(test)]
thread_local! {
    /// How far a test set this thread's wall clock, in milliseconds.
    pub(crate) static CLOCK_SET_BY: Cell<i64> = const { Cell::new(0) };
    /// How often it is read by what waits on this thread.
    pub(crate) static CLOCK_READ_EVERY: Cell<Duration> =
        const { Cell::new(Duration::from_secs(60)) };
    /// What was said on this thread.
    pub(crate) static SAID: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Milliseconds since the Unix epoch, by the wall clock.
pub(crate) fn now_ms() -> u64 {
    wall_clock().as_millis() as u64
}

/// The first whole millisecond that is `after` from now or later; now for no
/// time at all.
pub(crate) fn time_after(after: Duration) -> u64 {
    if after.is_zero() {
        return now_ms();
    }
    let until = wall_clock().saturating_add(after).as_nanos();
    u64::try_from(until.div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

/// How long to wait before looking at the wall clock again, for something
/// that waits until `until` by it; `None` once it is that late. Timers do not
/// follow that clock, which may be set: it is read once a minute.
pub(crate) fn left_until(until: u64) -> Option<Duration> {
    let until = Duration::from_millis(until);
    let left = until.checked_sub(wall_clock())?;
    #[cfg(not(test))]
    let at_most = Duration::from_secs(60);
    #[cfg(test)]
    let at_most = CLOCK_READ_EVERY.get();
    (!left.is_zero()).then_some(left.min(at_most))
}

/// Tells whoever reads this process's standard error.
fn say(what: fmt::Arguments<'_>) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "giong-durable: {what}");
    #[cfg(test)]
    SAID.with_borrow_mut(|said| said.push(what.to_string()));
}

/// What the tasks waiting for `key` are registered under. Two workflows that
/// share one wake each other for nothing, and look again.
pub(crate) fn news_id(key: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The steps it was said of in the last minute that they keep failing: the
/// names of the workflow and the step, by a hash, with when.
#[derive(Default)]
struct Failing(Vec<(u64, Instant)>);

impl Failing {
    /// Whether to say it now of this step, which then counts as said.
    fn is_due(&mut self, workflow: &str, name: &str, now: Instant) -> bool {
        /// Names may be made of numbers: no more lines a minute than these.
        const LINES: usize = 20;
        let id = news_id(&format!("{workflow}/{name}"));
        self.0.retain(|(_, at)| now - *at < Duration::from_secs(60));
        let due = self.0.len() < LINES && self.0.iter().all(|(other, _)| *other != id);
        if due {
            self.0.push((id, now));
        }
        due
    }
}

impl<J: Journal> Engine<J> {
    /// The key of a workflow this engine can run.
    pub(crate) fn key(&self, name: &str, id: &dyn fmt::Display) -> Result<Key, Error> {
        if !self.bodies.contains_key(name) {
            return Err(Error::unknown(name));
        }
        store::key(name, id)
    }

    /// `input` as it is recorded, if the workflow `key` can read it.
    pub(crate) fn input<I: Value>(&self, key: &Key, input: &I) -> Result<Rc<[u8]>, Error> {
        let input = encoded(input)?;
        (self.bodies[store::split(key).0].takes)(&input)
            .map_err(|e| Error::wrong_input(key, &e))?;
        Ok(input.into())
    }

    pub(crate) fn busy(&self) -> Busy<'_> {
        self.busy.set(self.busy.get() + 1);
        Busy {
            count: &self.busy,
            rest: &self.rest,
        }
    }

    /// Whether no other worker can have taken this one's workflows over.
    fn holds(&self) -> bool {
        let until = self.held_until.get();
        !J::SHARED || until.is_some_and(|until| giong::time::turn_clock() < until)
    }

    /// Returns when a step may begin: not once the engine is shutting down,
    /// and not while the lease is in doubt.
    pub(crate) async fn may_begin(&self) {
        if !self.goes_on().await {
            // The workflow's task is dropped when the shutdown is done.
            pending::<()>().await;
        }
    }

    /// Whether the engine goes on, once the lease is not in doubt: false as
    /// soon as it closes.
    async fn goes_on(&self) -> bool {
        loop {
            let held = self.held.notified();
            if self.closing.get() {
                return false;
            }
            if self.holds() {
                return true;
            }
            held.await;
        }
    }

    async fn register(&self) -> Result<(), Error> {
        let asked = Instant::now();
        self.journal.register(self.lease).await?;
        self.confirmed(asked);
        Ok(())
    }

    fn confirmed(&self, asked: Instant) {
        self.held_until.set(Some(asked + self.lease));
        self.held.notify_waiters();
    }

    fn launch(&self, key: Key, input: Rc<[u8]>, begin: Begin) -> Rc<Live> {
        let live = Rc::new(Live {
            key: key.clone(),
            input,
            task: RefCell::default(),
            durable: Cell::new(matches!(begin, Begin::Resume(_))),
            end: RefCell::default(),
            changed: Notify::new(),
            over: Notify::new(),
            broken: RefCell::default(),
            #[cfg(feature = "postgres")]
            lost: Cell::default(),
        });
        self.live.borrow_mut().insert(key, live.clone());
        if self.jobs.send((live.clone(), begin)).is_err() {
            self.end(&live, End::Failed(Error::closed()));
        }
        live
    }

    /// Begins to read workflows from the journal that this worker will run.
    fn taking(&self) -> Taking<'_> {
        let mut ends = self.ends.borrow_mut();
        ends.reads += 1;
        Taking {
            ends: &self.ends,
            from: ends.count,
        }
    }

    /// Runs workflows this worker took over.
    fn adopt(&self, claimed: Vec<Loaded>) {
        for loaded in claimed {
            let key = loaded.start.key.clone();
            if self.live.borrow().contains_key(&key) {
                continue;
            }
            self.stuck.borrow_mut().remove(&key);
            self.launch(key, loaded.start.input.clone(), Begin::Resume(loaded));
        }
    }

    /// This worker's part in `live` is over.
    fn end(&self, live: &Rc<Live>, end: End) {
        self.ends.borrow_mut().add(&live.key);
        // Also when this worker learned late that its finish was recorded, and
        // when a start is there that it does not know for its own: that may be
        // the one it wrote together with the finish, without hearing so.
        let finished = matches!(end, End::Finished(_) | End::Elsewhere);
        {
            let mut all = self.live.borrow_mut();
            if all.get(&live.key).is_some_and(|l| Rc::ptr_eq(l, live)) {
                all.remove(&live.key);
            }
        }
        *live.end.borrow_mut() = Some(end);
        live.changed.notify_waiters();
        live.over.notify_waiters();
        if finished {
            tell(Some(news_id(&live.key)));
        }
    }

    fn open(&self) -> Result<(), Error> {
        if self.closing.get() {
            return Err(Error::closed());
        }
        Ok(())
    }

    pub(crate) async fn start(&self, key: Key, input: Rc<[u8]>) -> Result<Started, Error> {
        loop {
            self.open()?;
            let live = self.live.borrow().get(&key).cloned();
            if let Some(live) = live {
                // Another call is starting it: this one's answer is as good
                // once that one's is. If it is durable it goes on, whatever
                // becomes of it here; if not, its input is only what somebody
                // asked for.
                let ended = live.durable_or_ended().await;
                if live.durable.get() {
                    if live.input != input {
                        return Err(Error::already_started(&key));
                    }
                    return Ok(Started::Before);
                }
                match ended {
                    Some(End::Failed(e)) if live.input == input => return Err(e),
                    Some(End::Failed(_) | End::NeverStarted) | None => continue,
                    Some(End::Elsewhere | End::Finished(_)) => {}
                }
            } else if !self.holds() {
                // The process was paused, say: the renewal is on its way.
                let _ = giong::time::timeout(DOUBT, self.may_begin()).await;
                if !self.holds() {
                    return Err(Error::journal(
                        "this worker's lease ran out and the journal has not renewed it",
                    ));
                }
                // It may have been started meanwhile.
                continue;
            } else {
                let (told, answer) = oneshot::channel();
                let start = Start {
                    key: key.clone(),
                    run: store::new_run(),
                    input: input.clone(),
                };
                self.launch(key.clone(), input.clone(), Begin::Start(start, told));
                match answer.await {
                    Ok(Ok(())) => return Ok(Started::Now),
                    Ok(Err(e)) if e.code() == Code::DurableAlreadyStarted => {}
                    Ok(Err(e)) => return Err(e),
                    // Dropped with the lease, or by a shutdown.
                    Err(_) => self.open()?,
                }
            }
            // The journal has it.
            match self.journal.input(&key).await? {
                Some(recorded) if recorded[..] == input[..] => return Ok(Started::Before),
                Some(_) => return Err(Error::already_started(&key)),
                // Forgotten since: start it after all.
                None => {}
            }
        }
    }

    async fn call(&self, key: &Key, input: Rc<[u8]>) -> Result<Outcome, Error> {
        loop {
            self.open()?;
            let stuck = self.stuck.borrow().get(key).cloned();
            if let Some(e) = stuck {
                // Whoever asks for something else hears that first.
                return Err(match self.journal.input(key).await? {
                    Some(recorded) if recorded[..] != input[..] => Error::already_started(key),
                    _ => e,
                });
            }
            let live = self.live.borrow().get(key).cloned();
            let live = match live {
                Some(live) if live.input != input => {
                    live.durable_or_ended().await;
                    if live.durable.get() {
                        return Err(Error::already_started(key));
                    }
                    // Only somebody's question, refused or withdrawn.
                    giong::yield_now().await;
                    continue;
                }
                Some(live) => live,
                None => {
                    let start = Start {
                        key: key.clone(),
                        run: store::new_run(),
                        input: input.clone(),
                    };
                    self.launch(key.clone(), input.clone(), Begin::Call(start))
                }
            };
            match live.ended().await {
                End::Finished(outcome) => return Ok(outcome),
                End::Failed(e) => return Err(e),
                End::NeverStarted => continue,
                End::Elsewhere => {}
            }
            match self.journal.input(key).await? {
                Some(recorded) if recorded[..] == input[..] => {}
                Some(_) => return Err(Error::already_started(key)),
                None => continue,
            }
            // Another worker has it, and this one may take it over.
            let look = async || {
                self.open()?;
                if let Some(e) = self.stuck.borrow().get(key) {
                    return Err(e.clone());
                }
                match self.journal.answer(key).await? {
                    Some(Answer::Ended(data)) => self.ended(key, &data).map(Some),
                    Some(Answer::Stuck(text)) => Err(Error::stuck_elsewhere(&text)),
                    Some(Answer::Running) => Ok(None),
                    None => Err(Error::forgotten(key)),
                }
            };
            let ended = self.wait(Wait::Answer(key.clone()), None, look);
            return ended.await?.ok_or_else(Error::closed);
        }
    }

    pub(crate) async fn outcome(&self, key: &Key) -> Result<Option<Outcome>, Error> {
        let data = self.journal.outcome(key).await?;
        data.map(|d| self.ended(key, &d)).transpose()
    }

    /// How `key` ended, from what the journal has.
    fn ended(&self, key: &Key, data: &[u8]) -> Result<Outcome, Error> {
        Outcome::decode(data).map_err(|e| of_output(key, e))
    }

    /// Stores a message and wakes the workflow, if it runs in this process.
    pub(crate) async fn send(
        &self,
        to: Key,
        topic: &str,
        once: Option<String>,
        data: Vec<u8>,
    ) -> Result<(), Error> {
        self.open()?;
        if self.deliver(to.clone(), topic, once, data).await? {
            Ok(())
        } else {
            Err(Error::not_running(&to))
        }
    }

    pub(crate) async fn deliver(
        &self,
        to: Key,
        topic: &str,
        once: Option<String>,
        data: Vec<u8>,
    ) -> Result<bool, Error> {
        let stored = self
            .journal
            .send(Message {
                to: to.clone(),
                topic: topic.to_owned(),
                key: once,
                data,
            })
            .await;
        // It may be there although the answer was lost.
        if !matches!(stored, Ok(false)) {
            tell(Some(news_id(&to)));
        }
        stored
    }

    /// Waits for what `wait` says until `look` finds it, looking when there
    /// is news of its workflow, but not longer than `until` (milliseconds of
    /// the wall clock), when it looks for the last time.
    pub(crate) async fn wait<T>(
        &self,
        wait: Wait,
        until: Option<u64>,
        mut look: impl AsyncFnMut() -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        let news = News::of(news_id(wait.key()));
        *self.waiting.borrow_mut().entry(wait.clone()).or_default() += 1;
        let _listed = Listed {
            waiting: &self.waiting,
            wait,
        };
        loop {
            news.clear();
            let over = until.is_some_and(|until| left_until(until).is_none());
            let found = look().await?;
            if over || found.is_some() {
                return Ok(found);
            }
            loop {
                let Some(until) = until else {
                    news.next().await;
                    break;
                };
                // What came since the last look came in time.
                let Some(left) = left_until(until) else {
                    break;
                };
                // Without news only the clock is looked at again.
                if giong::time::timeout(left, news.next()).await.is_ok() {
                    break;
                }
            }
        }
    }

    /// The workflow as the journal has it now, however long the journal
    /// takes to answer.
    async fn reload(&self, key: &Key) -> Reloaded {
        let mut tries = 0;
        loop {
            if !self.goes_on().await {
                return Reloaded::Closing;
            }
            let error = match self.journal.load(key).await {
                Ok(Some(loaded)) => return Reloaded::Mine(loaded),
                Ok(None) => match self.outcome(key).await {
                    Ok(Some(outcome)) => return Reloaded::Finished(outcome),
                    Ok(None) => return Reloaded::NotMine,
                    Err(e) => e,
                },
                Err(e) => e,
            };
            tries += 1;
            self.rest_after(tries, &error).await;
        }
    }

    /// Waits before the journal is asked again, the longer the more often it
    /// failed, and says so when it fails for long.
    async fn rest_after(&self, tries: u32, error: &Error) {
        if tries > 2 {
            self.complain(error);
        }
        giong::time::sleep(doubling(BACKOFF.0, BACKOFF.1, tries)).await;
    }

    /// [`rest_after`](Self::rest_after) for a record that is written while a
    /// shutdown waits for the steps too, but not while the lease is in doubt.
    pub(crate) async fn rest_and_go_on(&self, tries: u32, error: Error) {
        self.rest_after(tries, &error).await;
        self.goes_on().await;
    }

    /// Runs `key` if it is this worker's and nobody runs it: a start found
    /// it in the journal, and while that start was on its way, a claim may
    /// have left the workflow to it.
    async fn revive(&self, key: &Key) {
        loop {
            if self.stuck.borrow().contains_key(key) || self.live.borrow().contains_key(key) {
                return;
            }
            let losses = self.losses.get();
            let taking = self.taking();
            match Box::pin(self.reload(key)).await {
                // Read before it ended here, or under a lease that is lost.
                Reloaded::Mine(_) if taking.is_stale(key) || losses != self.losses.get() => {}
                Reloaded::Mine(loaded) => return self.adopt(vec![loaded]),
                Reloaded::Finished(_) | Reloaded::NotMine | Reloaded::Closing => return,
            }
        }
    }

    /// Runs what the journal holds for this worker and nobody runs: what a
    /// claim took whose answer was lost.
    async fn find_forgotten(&self) -> Result<(), Error> {
        for key in self.journal.held().await? {
            self.revive(&key).await;
        }
        Ok(())
    }

    /// Another worker took this one's workflows over: stop them all, and
    /// come back as a new worker.
    async fn lost(&self) {
        // A step may begin again when `register` is done, for workflows
        // claimed or started after it.
        self.held_until.set(None);
        self.losses.set(self.losses.get() + 1);
        self.drop_all(End::Elsewhere);
        self.stuck.borrow_mut().clear();
        let mut tries = 0;
        while let Err(e) = self.register().await {
            tries += 1;
            self.rest_after(tries, &e).await;
        }
    }

    fn drop_all(&self, end: End) {
        let all: Vec<Rc<Live>> = self.live.borrow_mut().drain().map(|(_, l)| l).collect();
        for live in all {
            let task = live.task.take();
            if let Some(task) = task {
                task.abort();
            }
            self.end(&live, end.clone());
        }
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), Error> {
        loop {
            let ended = self.shut.ended.notified();
            if self.shut.done.get() {
                return Ok(());
            }
            if !self.shut.under_way.replace(true) {
                break;
            }
            ended.await;
        }
        let _under_way = UnderWay(&self.shut);
        self.closing.set(true);
        self.held.notify_waiters();
        let resting = async {
            loop {
                let rest = self.rest.notified();
                if self.busy.get() == 0 {
                    return;
                }
                rest.await;
            }
        };
        let _ = giong::time::timeout(grace, resting).await;
        self.close();
        for task in self.tasks.take() {
            task.abort();
        }
        self.journal.release().await?;
        self.shut.done.set(true);
        Ok(())
    }

    /// Ends all that runs here, and every call that waits.
    fn close(&self) {
        self.closing.set(true);
        self.held.notify_waiters();
        self.drop_all(End::Failed(Error::closed()));
        // For the calls that wait for other workers' workflows.
        tell(None);
    }

    /// Says that the journal fails, once a minute while it does: nobody else
    /// would tell why workflows wait, or are not forgotten.
    fn complain(&self, error: &Error) {
        let now = Instant::now();
        let last = self.complained.get();
        if last.is_some_and(|t| now - t < Duration::from_secs(60)) {
            return;
        }
        self.complained.set(Some(now));
        say(format_args!(
            "the journal fails ({} workflows run here): {error}",
            self.live.borrow().len()
        ));
    }

    /// Says that a step keeps failing, once a minute for each name of a
    /// workflow and a step: until its last attempt nobody else would.
    pub(crate) fn say_failing(
        &self,
        key: &str,
        seq: u32,
        name: &str,
        attempts: u32,
        failure: &Failure,
    ) {
        let mut failing = self.failing.borrow_mut();
        if failing.is_due(store::split(key).0, name, Instant::now()) {
            say(format_args!(
                "step {seq} {name:?} of workflow {key} failed {attempts} times and is tried \
                 again: {}",
                failure.text()
            ));
        }
    }

    /// Stops a workflow whose code cannot go on, until its process starts
    /// next.
    async fn give_up(&self, live: &Rc<Live>, run: u128, error: Error) {
        say(format_args!("{error}"));
        let key = &live.key;
        if !live.durable.get() {
            // Of a call that recorded nothing, nothing is left to go on with.
            return self.end(live, End::Failed(error));
        }
        self.stuck.borrow_mut().insert(key.clone(), error.clone());
        self.end(live, End::Failed(error.clone()));
        // Calls that were made on other workers wait for it.
        let mut tries = 0;
        while self.stuck.borrow().contains_key(key) {
            match self.journal.stuck(key, run, &error.stored()).await {
                Ok(()) => return tell(Some(news_id(key))),
                Err(e) => {
                    tries += 1;
                    self.rest_after(tries, &e).await;
                }
            }
        }
    }
}

enum Reloaded {
    Mine(Loaded),
    Finished(Outcome),
    /// Another worker's, or nobody ever started it.
    NotMine,
    Closing,
}

/// How far the engine's shutdown is.
#[derive(Default)]
struct Shut {
    under_way: Cell<bool>,
    /// Nothing is left to do.
    done: Cell<bool>,
    /// The one under way is done, or failed, or was dropped.
    ended: Notify,
}

/// Held by the shutdown under way.
struct UnderWay<'e>(&'e Shut);

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.0.under_way.set(false);
        self.0.ended.notify_waiters();
    }
}

/// Closes the engine when its runtime ends without a shutdown: a handle may
/// outlive the runtime, and nothing would answer it.
struct Closes<J: Journal>(Rc<Engine<J>>);

impl<J: Journal> Drop for Closes<J> {
    fn drop(&mut self) {
        if !self.0.closing.get() {
            // The lease runs out: nobody is left to give it up.
            self.0.shut.done.set(true);
        }
        self.0.close();
    }
}

/// Spawns the tasks of new workflows.
async fn run_jobs<J: Journal>(closes: Closes<J>, mut queue: mpsc::UnboundedReceiver<Job>) {
    let e = &closes.0;
    while let Some((live, begin)) = queue.recv().await {
        if live.end.borrow().is_none() {
            let task = giong::spawn(drive(e.clone(), live.clone(), begin));
            *live.task.borrow_mut() = Some(task);
        }
    }
}

/// Runs one workflow to its end, from the journal again whenever the journal
/// failed or another execution wrote to it.
async fn drive<J: Journal>(e: Rc<Engine<J>>, live: Rc<Live>, begin: Begin) {
    if let Some(end) = run_to_end(&e, &live, begin).await {
        let elsewhere = matches!(end, End::Elsewhere | End::NeverStarted);
        e.end(&live, end);
        if elsewhere {
            // Or it is this worker's by now: a claim leaves alone what is
            // on its way here.
            e.revive(&live.key).await;
        }
    }
}

/// How this worker's part in the workflow ends; `None` if it is stuck.
async fn run_to_end<J: Journal>(e: &Rc<Engine<J>>, live: &Rc<Live>, begin: Begin) -> Option<End> {
    let key = &live.key;
    let body = e.bodies[store::split(key).0].body.clone();
    // The start, for a workflow the journal does not have yet.
    let mut unstarted = None;
    let new = |start| Loaded {
        start,
        records: Vec::new(),
    };
    let mut loaded = match begin {
        Begin::Resume(loaded) => loaded,
        Begin::Call(start) => {
            unstarted = Some(start.clone());
            new(start)
        }
        Begin::Start(start, told) => {
            let busy = e.busy();
            let recorded = e.journal.start(start.clone()).await;
            drop(busy);
            let failed = recorded.as_ref().err().map(Error::code);
            let _ = told.send(recorded);
            match failed {
                None => new(start),
                Some(Code::DurableAlreadyStarted) => return Some(End::Elsewhere),
                // The journal may have it all the same: then it runs.
                Some(_) => match Box::pin(e.reload(key)).await {
                    Reloaded::Mine(loaded) if loaded.start.run == start.run => loaded,
                    Reloaded::NotMine => {
                        // Or it is on its way there still.
                        e.in_doubt.set(Some(Instant::now()));
                        return Some(End::NeverStarted);
                    }
                    Reloaded::Closing => return Some(End::Failed(Error::closed())),
                    // Another start of the id.
                    Reloaded::Mine(_) | Reloaded::Finished(_) => return Some(End::Elsewhere),
                },
            }
        }
    };
    if unstarted.is_none() {
        live.started();
    }
    let run_id = loaded.start.run;
    let mut had = loaded.records.len();
    let mut tries = 0;
    loop {
        let mut run = Run::new(e.clone(), live.clone(), loaded, unstarted.is_some());
        let returned = Execution {
            code: Some(body(&mut run)),
            live,
        };
        let concluded = match returned.await {
            Ok(outcome) => run.conclude(outcome).await,
            Err(error) => Err(error),
        };
        drop(run);
        let error = match concluded {
            Ok(outcome) => return Some(End::Finished(outcome)),
            Err(error) => error,
        };
        match error.code() {
            Code::DurableJournal | Code::DurableConflict => {}
            Code::DurableClosed => return Some(End::Failed(error)),
            Code::DurableAlreadyStarted => return Some(End::Elsewhere),
            _ => {
                // Apart: every workflow that runs would hold the room for
                // the statement in it, 5 KB, and copy it as it starts.
                Box::pin(e.give_up(live, run_id, error)).await;
                return None;
            }
        }
        if tries > 0 {
            e.rest_after(tries, &error).await;
        }
        tries += 1;
        // Its start may be there although the answer was lost.
        if live.durable.get() {
            unstarted = None;
        }
        loaded = match (Box::pin(e.reload(key)).await, &unstarted) {
            (Reloaded::Mine(loaded), _) if loaded.start.run == run_id => {
                unstarted = None;
                live.started();
                loaded
            }
            (Reloaded::Finished(outcome), None) => return Some(End::Finished(outcome)),
            // Its start never got there: begin again.
            (Reloaded::NotMine, Some(start)) => new(start.clone()),
            (Reloaded::Closing, _) => return Some(End::Failed(Error::closed())),
            // Another worker's, or another start of the id, whose input may
            // be another.
            _ => return Some(End::Elsewhere),
        };
        if loaded.records.len() > had {
            tries = 0;
        }
        had = loaded.records.len();
    }
}

/// Renews the lease, and starts over when it was lost.
async fn keep_lease<J: Journal>(e: Rc<Engine<J>>) {
    let every = e.lease / 3;
    let mut wait = every;
    let soon = every.min(Duration::from_secs(1));
    let mut late = false;
    loop {
        giong::time::sleep(wait).await;
        let asked = Instant::now();
        wait = every;
        match giong::time::timeout(every, e.journal.renew(e.lease)).await {
            Ok(Ok(Lease::Held)) => {
                if late || asked.elapsed() > soon {
                    // The others could not renew theirs either.
                    e.claims_from.set(Some(Instant::now() + every + soon * 2));
                }
                late = false;
                e.confirmed(asked);
            }
            Ok(Ok(Lease::Lost)) => e.lost().await,
            // Asked again soon: until the lease is confirmed, steps that
            // have not begun wait.
            answer => {
                if !e.holds() {
                    let slow = || Error::journal("it does not answer in time");
                    e.complain(&answer.map_or_else(|_| slow(), |r| r.err().unwrap_or_else(slow)));
                }
                late = true;
                wait = soon;
            }
        }
    }
}

/// Takes over the workflows nobody holds: at once those there are, then
/// those of workers that die.
async fn claim_abandoned<J: Journal>(e: Rc<Engine<J>>, mut more: bool) {
    let mut tries = 0;
    let mut looked = None;
    loop {
        while more {
            e.may_begin().await;
            if let Some(from) = e.claims_from.get() {
                giong::time::sleep(from.saturating_duration_since(Instant::now())).await;
                if e.claims_from.get() == Some(from) {
                    e.claims_from.set(None);
                }
                continue;
            }
            match claim(&e).await {
                Ok(any) => (more, tries) = (any, 0),
                Err(error) => {
                    tries += 1;
                    e.rest_after(tries, &error).await;
                }
            }
            giong::yield_now().await;
        }
        if let Some(since) = e.in_doubt.get() {
            // At once, and once more when nothing that was sent before the
            // answer was lost can still be on its way.
            let settled = since.elapsed() > e.lease;
            if settled || looked != Some(since) {
                match e.find_forgotten().await {
                    Ok(()) if settled => e.in_doubt.set(None),
                    Ok(()) => looked = Some(since),
                    Err(error) => {
                        tries += 1;
                        e.rest_after(tries, &error).await;
                        continue;
                    }
                }
            }
        }
        if !J::SHARED {
            return;
        }
        giong::time::sleep(e.poll.min(e.lease / 3)).await;
        more = true;
    }
}

/// Takes over some of the workflows nobody holds; false if none can be had now.
async fn claim<J: Journal>(e: &Engine<J>) -> Result<bool, Error> {
    let losses = e.losses.get();
    let taking = e.taking();
    let claimed = match e.journal.claim(&e.names, CLAIM).await {
        Ok(claimed) => claimed,
        Err(error) => {
            // They may be this worker's all the same.
            e.in_doubt.set(Some(Instant::now()));
            return Err(error);
        }
    };
    let any = !claimed.is_empty();
    if losses != e.losses.get() {
        // Claimed under a lease that is lost by now: they are free again,
        // or another worker's, or taken for the lease that came after it.
        e.in_doubt.set(Some(Instant::now()));
        return Ok(any);
    }
    let (stale, fresh): (Vec<_>, Vec<_>) = claimed
        .into_iter()
        .partition(|l| taking.is_stale(&l.start.key));
    e.adopt(fresh);
    drop(taking);
    for loaded in stale {
        e.revive(&loaded.start.key).await;
    }
    Ok(any)
}

/// Finds what other processes stored for the workflows waited for here.
async fn look_for_news<J: Journal>(e: Rc<Engine<J>>) {
    loop {
        giong::time::sleep(e.poll).await;
        let waits: Vec<Wait> = e.waiting.borrow().keys().cloned().collect();
        for waits in waits.chunks(NEWS) {
            match e.journal.news(waits).await {
                Ok(news) => {
                    for key in news {
                        tell(Some(news_id(&key)));
                    }
                }
                // The next look comes. But if none works, nobody else says
                // why workflows wait.
                Err(error) => e.complain(&error),
            }
        }
    }
}

/// Deletes the workflows that finished long ago.
async fn forget_finished<J: Journal>(e: Rc<Engine<J>>) {
    let every = (e.forget_after / 24).clamp(Duration::from_secs(1), Duration::from_secs(3600));
    loop {
        giong::time::sleep(every).await;
        loop {
            match e.journal.forget(e.forget_after, FORGET).await {
                Ok(n) if n < FORGET as u64 => break,
                Ok(_) => giong::yield_now().await,
                Err(error) => {
                    e.complain(&error);
                    break;
                }
            }
        }
    }
}

/// A workflow's code as it runs, until it returns, panics, or cannot go on.
struct Execution<'a> {
    code: Option<Pin<Box<dyn Future<Output = Outcome> + 'a>>>,
    live: &'a Live,
}

impl Future for Execution<'_> {
    type Output = Result<Outcome, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let live = self.live;
        let Some(code) = &mut self.code else {
            return Poll::Pending;
        };
        // The future is dropped after a panic and never polled again; what
        // it shared with the engine is the `Run`, which is dropped too.
        let polled = catch_unwind(AssertUnwindSafe(|| code.as_mut().poll(cx)));
        // The code waits for ever where it could not go on, unless it waits
        // for something else at the same time: what it makes of that does
        // not count.
        if let Some(error) = live.broken.take() {
            return Poll::Ready(Err(error));
        }
        match polled {
            Ok(polled) => polled.map(Ok),
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
                let message = message.unwrap_or("no message");
                let error = Error::panicked(&live.key, message);
                crate::drop_quietly(panic);
                Poll::Ready(Err(error))
            }
        }
    }
}

impl Drop for Execution<'_> {
    /// The code's own destructors run here, and a panic of theirs must not
    /// end the engine's task that drops it.
    fn drop(&mut self) {
        crate::drop_quietly(self.code.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryJournal;

    /// The engine keeps what ended while somebody reads the journal, and what
    /// is waited for while somebody waits; no longer, or it would grow with
    /// each workflow.
    #[test]
    fn nothing_is_kept_that_nobody_needs() {
        giong::block_on(async {
            let d = Durable::builder(MemoryJournal::new())
                .workflow("w", async |_: &mut Run<MemoryJournal>, _: ()| Ok(()))
                .open()
                .await
                .unwrap();
            let e = &d.0;
            let ended = || e.ends.borrow().of.len();
            d.call::<_, ()>("w", 0, &()).await.unwrap();
            assert_eq!(ended(), 0);
            let first = e.taking();
            d.call::<_, ()>("w", 1, &()).await.unwrap();
            let second = e.taking();
            let key = Key::from("w/1");
            assert!(first.is_stale(&key) && !second.is_stale(&key));
            drop(first);
            assert_eq!(ended(), 1);
            drop(second);
            assert_eq!(ended(), 0);

            let wait = Wait::End("w/2".into());
            let waits = || e.waiting.borrow().get(&wait).copied();
            let begin = || {
                let mut waiting = Box::pin(e.wait(wait.clone(), None, async || Ok(None::<()>)));
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(waiting.as_mut().poll(&mut cx).is_pending());
                waiting
            };
            let (one, two) = (begin(), begin());
            assert_eq!(waits(), Some(2));
            drop(one);
            assert_eq!(waits(), Some(1));
            drop(two);
            assert_eq!(waits(), None);
        });
    }

    /// News that comes while the journal is asked is of something the answer
    /// may not have: it is asked again.
    #[test]
    fn news_during_a_look_lead_to_another() {
        giong::block_on(async {
            let d = Durable::builder(MemoryJournal::new()).open().await.unwrap();
            let key = Key::from("w/1");
            let looks = Cell::new(0);
            let look = async || {
                looks.set(looks.get() + 1);
                if looks.get() == 1 {
                    tell(Some(news_id(&key)));
                    return Ok(None);
                }
                Ok(Some(()))
            };
            let mut found = Box::pin(d.0.wait(Wait::End(key.clone()), None, look));
            // Without waiting: other tests of this process wake everybody.
            let mut cx = Context::from_waker(std::task::Waker::noop());
            let found = found.as_mut().poll(&mut cx);
            assert!(matches!(found, Poll::Ready(Ok(Some(())))));
        });
    }

    /// What came in time is found when the time is over, although no news of
    /// it came: another process's is heard of only once in a while. And who
    /// does not wait looks once.
    #[test]
    fn a_wait_looks_when_its_time_is_over() {
        giong::block_on(async {
            let d = Durable::builder(MemoryJournal::new()).open().await.unwrap();
            let wait = async |time, comes| {
                let (until, looks) = (time_after(time), Cell::new(0));
                let look = async || {
                    looks.set(looks.get() + 1);
                    Ok((comes && left_until(until).is_none()).then_some(()))
                };
                let found = d.0.wait(Wait::End("w/1".into()), Some(until), look).await;
                (found.unwrap(), looks.get())
            };
            assert_eq!(wait(Duration::from_millis(50), true).await.0, Some(()));
            assert_eq!(wait(Duration::ZERO, false).await, (None, 1));
        });
    }

    #[test]
    fn a_failing_step_is_named_once_a_minute() {
        let mut failing = Failing::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        assert!(failing.is_due("w", "a", at(0)));
        assert!(!failing.is_due("w", "a", at(59)));
        assert!(failing.is_due("w", "b", at(59)));
        assert!(failing.is_due("v", "a", at(59)));
        assert!(failing.is_due("w", "a", at(60)));
        assert!(!failing.is_due("w", "a", at(61)));
        // Steps with a name each do not fill the log.
        let said = |failing: &mut Failing, secs| {
            let due = |n: &u32| failing.is_due("w", &format!("item {n}"), at(secs));
            (0..500).filter(due).count()
        };
        assert_eq!(said(&mut failing, 200), 20);
        assert_eq!(said(&mut failing, 259), 0);
        assert_eq!(said(&mut failing, 260), 20);
    }

    /// A workflow is a task for as long as it runs, or waits for a message:
    /// what is needed only when it goes wrong is not in there.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_workflow_that_waits_holds_little() {
        fn made_by<A, B, C, F>(_: fn(A, B, C) -> F) -> usize {
            std::mem::size_of::<F>()
        }
        let size = made_by(drive::<crate::postgres::PgJournal>);
        assert!(size < 2_000, "{size} bytes");
    }
}
