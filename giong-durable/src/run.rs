//! A workflow's view of its own execution: steps, waits, messages and other
//! workflows.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::rc::Rc;
use std::time::Duration;

use crate::engine::{left_until, time_after, Busy, Engine, Live};
use crate::store::{
    name_hash, split, step_name, Journal, Kind, Loaded, Message, Outcome, Record, Start, Wait,
    BY_A_STEP, NO_MESSAGE,
};
use crate::value::encoded;
use crate::{Code, Error, Failure, Retry, Value};

/// One execution of a workflow, which the engine hands to the workflow's
/// code.
///
/// Everything a workflow learns from outside or does to the outside goes
/// through a step, whose result is in the journal before the workflow goes
/// on. After a crash the code runs again from its beginning: each step it
/// recorded returns the recorded result at once, without running, and the
/// workflow goes on from the first step it had not finished. So between
/// steps the code must be deterministic: it may use its input and what the
/// steps returned, not the clock, a random number or a global.
///
/// Await each step where it is made. A step dropped before it ended (in a
/// `select` or a timeout around it) leaves the workflow stuck with
/// `GIONG-E0701`, because nobody can say whether it happened;
/// [`recv`](Self::recv) and [`join`](Self::join) take a timeout of their
/// own.
///
/// The errors that a workflow's code gets are recorded, or follow from what
/// is, and are the same on every replay: it may act on them. What keeps this
/// execution from going on (the journal is away, the code took another path)
/// is not told to it. The code stops at the await where that happened, and
/// the engine runs the workflow again from the journal, or lists it in
/// [`Durable::stuck`](crate::Durable::stuck).
pub struct Run<J: Journal> {
    pub(crate) engine: Rc<Engine<J>>,
    pub(crate) live: Rc<Live>,
    pub(crate) start: Start,
    /// The place of the next step.
    pub(crate) next: u32,
    replay: VecDeque<Record>,
    /// The start is not in the journal yet.
    pub(crate) unstarted: bool,
    /// The message that the open step received: consumed with its record.
    pub(crate) takes: Option<u64>,
    /// The step that began and has not ended, by the name it is recorded
    /// under.
    open: Option<Rc<str>>,
    /// How often each name (by its hash) was used by the steps that have a
    /// key.
    used: BTreeMap<u32, u32>,
    /// What [`version`](Self::version) said of each change.
    versions: BTreeMap<String, u32>,
}

impl<J: Journal> fmt::Debug for Run<J> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Run")
            .field("workflow", &self.name())
            .field("id", &self.id())
            .field("next_step", &self.next)
            .field("is_replaying", &self.is_replaying())
            .finish_non_exhaustive()
    }
}

/// The name of the step that records a version.
pub(crate) fn version_step(change: &str) -> String {
    format!("version {change}")
}

/// `{run:032x}-{hash:08x}-{n}`. Each step that runs makes one, and as a format
/// string it was a fifth of what a plain step costs the client.
fn step_key(run: u128, hash: u32, n: u32) -> String {
    let mut digits = [b'-'; 42];
    let (of_run, of_hash) = digits.split_at_mut(33);
    hex(&run.to_be_bytes(), of_run);
    hex(&hash.to_be_bytes(), of_hash);
    let mut key = String::with_capacity(digits.len() + 10);
    key.push_str(std::str::from_utf8(&digits).expect("hex digits are ASCII"));
    match n {
        0..10 => key.push(char::from(b'0' + n as u8)),
        _ => key.push_str(&n.to_string()),
    }
    key
}

/// Writes `bytes` to the beginning of `digits`.
fn hex(bytes: &[u8], digits: &mut [u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (byte, two) in bytes.iter().zip(digits.chunks_exact_mut(2)) {
        two[0] = HEX[usize::from(byte >> 4)];
        two[1] = HEX[usize::from(byte & 15)];
    }
}

impl<J: Journal> Run<J> {
    pub(crate) fn new(
        engine: Rc<Engine<J>>,
        live: Rc<Live>,
        loaded: Loaded,
        unstarted: bool,
    ) -> Self {
        Run {
            engine,
            live,
            start: loaded.start,
            next: 1,
            replay: loaded.records.into(),
            unstarted,
            takes: None,
            open: None,
            used: BTreeMap::new(),
            versions: BTreeMap::new(),
        }
    }

    /// The name the workflow is registered under.
    pub fn name(&self) -> &str {
        split(&self.start.key).0
    }

    /// The workflow's id.
    pub fn id(&self) -> &str {
        split(&self.start.key).1
    }

    /// Whether the next step returns what it recorded rather than run.
    pub fn is_replaying(&self) -> bool {
        !self.replay.is_empty()
    }

    /// The key of the next step named `name`: the same in every execution of
    /// this workflow, and of no other step of any workflow.
    ///
    /// Made of the run, the name, and how many steps had that name before,
    /// not of the step's place: a step that was under way when new code was
    /// deployed keeps its key, whatever steps that code has before it.
    pub(crate) fn key(&mut self, name: &str) -> String {
        let hash = name_hash(name);
        let n = self.used.entry(hash).or_default();
        *n += 1;
        step_key(self.start.run, hash, *n)
    }

    /// Ends this execution with `e`: the engine drops the workflow's code
    /// where it is.
    pub(crate) async fn broke<T>(&mut self, e: Error) -> T {
        self.live.broken.borrow_mut().get_or_insert(e);
        // Code that waits for something else at the same time may go on until
        // it waits again: it begins no other step.
        self.open.get_or_insert_default();
        std::future::pending().await
    }

    /// The value of `result`, unless its error ends this execution.
    pub(crate) async fn unbroken<T>(&mut self, result: Result<T, Error>) -> T {
        match result {
            Ok(value) => value,
            Err(e) => self.broke(e).await,
        }
    }

    /// Fails if a step was dropped before it ended.
    fn check(&mut self) -> Result<(), Error> {
        match self.open.take() {
            Some(step) => Err(Error::dropped(&self.start.key, self.next, &step)),
            None => Ok(()),
        }
    }

    /// Whose value a step's is, for an [`Error::of`].
    fn whose(&self, seq: u32, name: &str) -> String {
        format!(
            "step {seq} {name:?} of workflow {} recorded",
            self.start.key
        )
    }

    /// What the next step recorded, if it did, checked against its name.
    pub(crate) async fn recorded(&mut self, name: &str) -> Option<Outcome> {
        let checked = self.check();
        self.unbroken(checked).await;
        let r = self.replay.pop_front()?;
        if r.seq != self.next || r.kind != Kind::Step || *r.name != *step_name(name) {
            let e = Error::diverged(
                &self.start.key,
                format_args!(
                    "asked for step {} {name:?}, but its journal has step {} {:?} there",
                    self.next, r.seq, r.name
                ),
            );
            return self.broke(e).await;
        }
        self.next += 1;
        let outcome = Outcome::decode(&r.data).map_err(|e| e.of(self.whose(r.seq, name)));
        Some(self.unbroken(outcome).await)
    }

    /// Makes the start durable, if it is not.
    pub(crate) async fn ensure_started(&mut self) {
        if self.unstarted {
            let started = self.engine.journal.start(self.start.clone()).await;
            self.unbroken(started).await;
            self.now_started();
        }
    }

    pub(crate) fn now_started(&mut self) {
        if self.unstarted {
            self.unstarted = false;
            self.live.started();
        }
    }

    /// Opens the next step, for real: from here to [`ended`](Self::ended),
    /// dropping the future leaves the step open.
    pub(crate) async fn begin(&mut self, name: &str) {
        self.engine.may_begin().await;
        self.open = Some(step_name(name).into());
    }

    /// The step's record is in the journal.
    pub(crate) fn ended(&mut self) {
        self.open = None;
        self.next += 1;
    }

    /// Records how the open step ended.
    async fn record(&mut self, outcome: &Outcome) {
        self.ensure_started().await;
        let name = self.open.clone().expect("only an open step is recorded");
        let takes = self.takes.take();
        // What the step did is done: it does not happen again because its
        // record cannot be written now (the disk is full, say). The record
        // may be there although the write failed. Then its place is taken,
        // and the journal is read again.
        let mut tries = 0;
        loop {
            let record = Record {
                seq: self.next,
                kind: Kind::Step,
                name: name.clone(),
                data: outcome.encode(),
                takes,
            };
            let error = match self.engine.journal.append(&self.start, record).await {
                Ok(()) => return self.ended(),
                Err(e) => e,
            };
            if error.code() != Code::DurableJournal {
                return self.broke(error).await;
            }
            tries += 1;
            // Apart: a workflow that waits is not to pay for it.
            Box::pin(self.engine.rest_and_go_on(tries, error)).await;
        }
    }

    /// The value of the step `name` if it recorded one, and otherwise the
    /// value `make` returns, recorded. A step of the engine's own: an error
    /// in it ends the execution.
    async fn fact<T: Value>(
        &mut self,
        name: &str,
        make: impl AsyncFnOnce(&mut Self) -> Result<T, Error>,
    ) -> T {
        if let Some(outcome) = self.recorded(name).await {
            let value = match outcome {
                Outcome::Done(data) => {
                    T::decode(&data).map_err(|e| e.of(self.whose(self.next - 1, name)))
                }
                Outcome::Failed(_) => Err(Error::diverged(
                    &self.start.key,
                    "recorded a failure for a step that cannot fail",
                )),
            };
            return self.unbroken(value).await;
        }
        self.begin(name).await;
        let made = make(self).await;
        let value = self.unbroken(made).await;
        let engine = self.engine.clone();
        let _busy = engine.busy();
        let data = self.unbroken(encoded(&value)).await;
        self.record(&Outcome::Done(data)).await;
        value
    }

    /// Runs the step `name`, or returns what it recorded.
    ///
    /// The result is durable when this returns. If `body` fails, it is tried
    /// again, up to 5 times over 15 seconds (see [`Retry`]), unless its
    /// failure is [`permanent`](Failure::permanent). When the attempts run
    /// out the failure is recorded, and returned here (`GIONG-E0703`) now and
    /// on every replay: the workflow handles it, or passes it on with `?`
    /// and finishes as failed.
    ///
    /// A crash after what `body` does and before its result is recorded
    /// runs it again. So `body` gets the step's key: it is the same each
    /// time this step runs, and no other step has it. Pass it to the service
    /// that the step calls as an idempotency key, and the effect happens
    /// once:
    ///
    /// ```ignore
    /// let paid = run
    ///     .step("charge", async |key| Ok(payments.charge(&order, key).await?))
    ///     .await?;
    /// ```
    ///
    /// The key is made of a number drawn when the workflow started, the
    /// step's name and how many steps had that name before it: letters,
    /// digits and dashes. Steps that new code puts before this one do not
    /// change it; another name does.
    ///
    /// To try for longer, give the step more attempts with
    /// [`step_with`](Self::step_with), not the workflow a loop around it:
    /// each turn of a loop is another step with another key, and a service
    /// that had acted, and whose answer was lost, acts again.
    ///
    /// A step that has failed three times and is tried again is reported on
    /// standard error, once a minute for each workflow and step name.
    ///
    /// Effects on the journal's own database belong in a `tx_step`, which
    /// happens once without a key.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn step<T: Value>(
        &mut self,
        name: &str,
        body: impl AsyncFnMut(&str) -> Result<T, Failure>,
    ) -> Result<T, Error> {
        self.step_with(name, Retry::new(), body).await
    }

    /// [`step`](Self::step), tried as `retry` says.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn step_with<T: Value>(
        &mut self,
        name: &str,
        retry: Retry,
        mut body: impl AsyncFnMut(&str) -> Result<T, Failure>,
    ) -> Result<T, Error> {
        self.tried(name, retry, async |key, _| body(key).await)
            .await
    }

    /// Runs the step `name`, whose `body` gets its key and whether this is
    /// the last attempt.
    pub(crate) async fn tried<T: Value>(
        &mut self,
        name: &str,
        retry: Retry,
        mut body: impl AsyncFnMut(&str, bool) -> Result<T, Failure>,
    ) -> Result<T, Error> {
        let key = self.key(name);
        if let Some(outcome) = self.recorded(name).await {
            return self.replayed(name, outcome).await;
        }
        self.begin(name).await;
        let engine = self.engine.clone();
        // The start is durable before the step's effects happen, so that a
        // crash after them is recovered.
        let mut busy = engine.busy();
        self.ensure_started().await;
        let mut attempt = 1;
        loop {
            let last = retry.after(attempt).is_none();
            let failure = match body(&key, last).await {
                Ok(value) => {
                    let data = self.unbroken(encoded(&value)).await;
                    self.record(&Outcome::Done(data)).await;
                    return Ok(value);
                }
                Err(failure) => failure,
            };
            match self.again(name, retry, &mut attempt, &failure, busy).await {
                Some(b) => busy = b,
                None => return Err(self.fail(name, attempt, failure).await),
            }
        }
    }

    /// Waits for the next attempt at a step, unless there is none.
    pub(crate) async fn again<'e>(
        &self,
        name: &str,
        retry: Retry,
        attempt: &mut u32,
        failure: &Failure,
        busy: Busy<'e>,
    ) -> Option<Busy<'e>> {
        if failure.is_permanent() {
            return None;
        }
        let wait = retry.after(*attempt)?;
        if *attempt > 2 {
            self.engine
                .say_failing(&self.start.key, self.next, name, *attempt, failure);
        }
        // A shutdown does not wait for a step that waits.
        let rested = busy.pause();
        giong::time::sleep(wait).await;
        self.engine.may_begin().await;
        *attempt += 1;
        Some(rested.resume())
    }

    /// Records the open step's failure, and returns it as the step's error.
    pub(crate) async fn fail(&mut self, name: &str, attempts: u32, failure: Failure) -> Error {
        let mut message = failure.text();
        if attempts > 1 {
            message = format!("{message} (after {attempts} attempts)");
        }
        let seq = self.next;
        let outcome = Outcome::Failed(message);
        self.record(&outcome).await;
        let Outcome::Failed(message) = outcome else {
            unreachable!("made above")
        };
        Error::step_failed(&self.start.key, seq, name, &message)
    }

    /// What a replayed step returns.
    pub(crate) async fn replayed<T: Value>(
        &mut self,
        name: &str,
        outcome: Outcome,
    ) -> Result<T, Error> {
        match outcome {
            Outcome::Done(data) => {
                let value = T::decode(&data).map_err(|e| e.of(self.whose(self.next - 1, name)));
                Ok(self.unbroken(value).await)
            }
            Outcome::Failed(message) => Err(Error::step_failed(
                &self.start.key,
                self.next - 1,
                name,
                &message,
            )),
        }
    }

    /// Which version of the change `change` this workflow follows: lets
    /// new code go on with the workflows that older code started.
    ///
    /// Put the call where the code changed, and branch on its result:
    ///
    /// ```ignore
    /// if run.version("charge-with-tax", 1).await? >= 1 {
    ///     run.step("tax", async |_| Ok(tax(&order).await?)).await?;
    /// }
    /// ```
    ///
    /// A workflow that reaches the call for the first time records `latest`
    /// as a step and gets it back, now and on every replay. A workflow that
    /// older code recorded past this point, without the call, gets 0 and
    /// records nothing, so it keeps to the path its journal holds.
    ///
    /// The first answer for a change holds for the whole workflow: in a
    /// later turn of a loop, and at another place that asks for the same
    /// change, it is the same. For turns that may differ, put the turn into
    /// the change's name.
    ///
    /// Raise `latest` with each further change at the same place, and drop a
    /// branch once no unfinished workflow can take it
    /// ([`Durable::versions`](crate::Durable::versions)). Code that was
    /// rolled back and knows a lower `latest` than the workflow recorded
    /// does not go on with it (`GIONG-E0701`): the newer code does, once it
    /// is back.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn version(&mut self, change: &str, latest: u32) -> Result<u32, Error> {
        let checked = self.check();
        self.unbroken(checked).await;
        if let Some(&version) = self.versions.get(change) {
            return Ok(version);
        }
        let name = version_step(change);
        if let Some(r) = self.replay.front() {
            if *r.name != *step_name(&name) || r.kind != Kind::Step {
                // Recorded by code without this change: the original path.
                self.versions.insert(change.to_owned(), 0);
                return Ok(0);
            }
        }
        let version = self.fact(&name, async |_| Ok(latest)).await;
        if version > latest {
            let e = Error::diverged(
                &self.start.key,
                format_args!(
                    "follows version {version} of {change:?}, and this code knows {latest} at most"
                ),
            );
            return self.broke(e).await;
        }
        self.versions.insert(change.to_owned(), version);
        Ok(version)
    }

    /// Records the wall-clock time `after` from now the first time the
    /// workflow gets here; returns it, now and on every replay.
    async fn deadline(&mut self, name: &str, after: Duration) -> u64 {
        self.fact(name, async |_| Ok(time_after(after))).await
    }

    /// Waits until `duration` after the first time the workflow got here: a
    /// workflow that goes on after a crash waits only for what is left.
    ///
    /// The time is recorded as a step, by the wall clock: if the clock is
    /// set back, the wait is longer by as much.
    ///
    /// Cancel safe once the time is recorded; before that, see [`Run`].
    pub async fn sleep(&mut self, name: &str, duration: Duration) -> Result<(), Error> {
        let until = self.deadline(&format!("sleep {name}"), duration).await;
        // Nothing to wait for if the workflow went on from here already.
        while !self.is_replaying() {
            let Some(left) = left_until(until) else {
                break;
            };
            giong::time::sleep(left).await;
        }
        Ok(())
    }

    /// Waits for the next message sent to this workflow on `topic`, for at
    /// most `timeout` after the first time the workflow got here; `None` if
    /// none came by then. Messages come in the order they were stored, each
    /// once.
    ///
    /// A message that was sent as another type is `GIONG-E0702`: it is
    /// received all the same, and the workflow decides what comes next.
    ///
    /// Two steps record it: the time it waits until, and the message or its
    /// absence.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn recv<T: Value>(
        &mut self,
        topic: &str,
        timeout: Duration,
    ) -> Result<Option<T>, Error> {
        crate::store::check_topic(topic)?;
        let until = self.deadline(&format!("recv-until {topic}"), timeout).await;
        let name = format!("recv {topic}");
        let got: Option<Vec<u8>> = self
            .fact(&name, async |run| {
                let (engine, key) = (&run.engine, &run.start.key);
                let wait = Wait::Message(key.clone(), topic.into());
                let look = async || engine.journal.receive(key, topic).await;
                let got = engine.wait(wait, Some(until), look).await?;
                Ok(got.map(|(id, data)| {
                    run.takes = Some(id);
                    data
                }))
            })
            .await;
        let whose = |e: Error| {
            let key = &self.start.key;
            e.of(format_args!(
                "the message that workflow {key} received on {topic:?} is"
            ))
        };
        got.map(|data| T::decode(&data).map_err(whose)).transpose()
    }

    /// Sends `value` to the workflow `name` with id `id` on `topic`, once,
    /// whatever crashes: a step, keyed with its place in this workflow.
    /// `GIONG-E0709` if that workflow never started or has finished.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn send<T: Value>(
        &mut self,
        name: &str,
        id: impl fmt::Display,
        topic: &str,
        value: &T,
    ) -> Result<(), Error> {
        let to = crate::store::key(name, &id)?;
        crate::store::check_topic(topic)?;
        let data = self.unbroken(encoded(value)).await;
        let step = format!("send {to} {topic}");
        let once = format!("{BY_A_STEP}{}", self.key(&step));
        let there = self
            .fact(&step, async |run| {
                // Sent by a start that is durable: another execution of this
                // workflow would send it under another key.
                run.ensure_started().await;
                let message = Message {
                    to: to.clone(),
                    topic: topic.to_owned(),
                    key: Some(once),
                    data,
                    from: Some((run.start.key.clone(), run.next)),
                };
                let there = run.engine.deliver(message).await?;
                if !there {
                    // For another worker that took this workflow over, it may
                    // have been there by now, and got the message.
                    run.takes = Some(NO_MESSAGE);
                }
                Ok(there)
            })
            .await;
        if there {
            Ok(())
        } else {
            Err(Error::not_running(&to))
        }
    }

    /// Starts the workflow `name` with id `id`, as a step: this workflow
    /// goes on at once, and the other runs by itself, whatever becomes of
    /// this one. Wait for its output with [`join`](Self::join).
    ///
    /// An id that was started before with the same input is left as it is;
    /// with another input it is `GIONG-E0705`.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn start<I: Value>(
        &mut self,
        name: &str,
        id: impl fmt::Display,
        input: &I,
    ) -> Result<(), Error> {
        // An unregistered name is this deploy's mistake, not the
        // workflow's: it is stuck, and tried again by the next one.
        let key = self.engine.key(name, &id);
        let key = self.unbroken(key).await;
        let input = self.engine.input(&key, input);
        let input = self.unbroken(input).await;
        let step = format!("start {key}");
        let same = self
            .fact(&step, async |run| {
                run.ensure_started().await;
                match run.engine.start(key.clone(), input).await {
                    Ok(_) => Ok(true),
                    Err(e) if e.code() == Code::DurableAlreadyStarted => Ok(false),
                    Err(e) => Err(e),
                }
            })
            .await;
        if same {
            Ok(())
        } else {
            Err(Error::already_started(&key))
        }
    }

    /// Waits for the workflow `name` with id `id` to finish, for at most
    /// `timeout` after the first time this workflow got here, and returns
    /// its output; `None` if it had not finished by then, and `GIONG-E0708`
    /// if it finished with a failure.
    ///
    /// Two steps record it: the time it waits until, and the end or its
    /// absence. It waits for a workflow nobody started, too.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn join<O: Value>(
        &mut self,
        name: &str,
        id: impl fmt::Display,
        timeout: Duration,
    ) -> Result<Option<O>, Error> {
        let key = crate::store::key(name, &id)?;
        let until = self.deadline(&format!("join-until {key}"), timeout).await;
        let ended: Option<Vec<u8>> = self
            .fact(&format!("join {key}"), async |run| {
                let engine = &run.engine;
                let look = async || engine.journal.outcome(&key).await;
                engine.wait(Wait::End(key.clone()), Some(until), look).await
            })
            .await;
        let Some(data) = ended else {
            return Ok(None);
        };
        let whose = |e: Error| e.of(format_args!("the output of workflow {key} is"));
        match self.unbroken(Outcome::decode(&data).map_err(whose)).await {
            Outcome::Done(value) => {
                let value = O::decode(&value).map_err(whose);
                Ok(Some(self.unbroken(value).await))
            }
            Outcome::Failed(message) => Err(Error::workflow_failed(&key, &message)),
        }
    }

    /// Records how the workflow ended, from what its code returned.
    pub(crate) async fn conclude(&mut self, outcome: Outcome) -> Result<Outcome, Error> {
        self.check()?;
        if let Some(r) = self.replay.front() {
            let what = format!(
                "returned before step {} {:?}, which it recorded",
                r.seq, r.name
            );
            return Err(Error::diverged(&self.start.key, what));
        }
        self.engine.may_begin().await;
        let engine = self.engine.clone();
        let _busy = engine.busy();
        let finish = Record {
            seq: self.next,
            kind: Kind::Finish,
            name: Rc::from(""),
            data: outcome.encode(),
            takes: None,
        };
        if self.unstarted {
            // Nobody was told that it started, and it did nothing yet.
            let start = self.start.clone();
            engine.journal.start_and_finish(start, finish).await?;
            self.now_started();
        } else {
            engine.journal.append(&self.start, finish).await?;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A step that was under way when new code was deployed asks its service
    /// under the same key: this form is for good.
    #[test]
    fn a_steps_key_has_one_form() {
        let mut rng = crate::tests::random(7);
        for i in 0..2000u32 {
            let run = u128::from(rng(u64::MAX)) << 64 | u128::from(rng(u64::MAX));
            let (run, hash) = (run >> rng(128), rng(u64::MAX) as u32 >> rng(32));
            let n = if i < 200 { i } else { rng(u64::MAX) as u32 };
            let key = step_key(run, hash, n);
            assert_eq!(key, format!("{run:032x}-{hash:08x}-{n}"));
        }
        let longest = step_key(u128::MAX, u32::MAX, u32::MAX);
        assert_eq!(longest.len(), longest.capacity());
    }
}
