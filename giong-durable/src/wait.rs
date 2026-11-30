//! Waiting inside a workflow: durable timers ([`Run::sleep`]), messages
//! ([`Durable::send`], [`Run::send`], [`Run::recv`]) and child workflows
//! ([`Run::start_child`], [`Run::join`]), and the count of workflows on each
//! version of a change ([`Durable::versions`]).
//!
//! A deadline is recorded as a step, in milliseconds of the wall clock, the
//! first time a workflow reaches it: a workflow recovered after a crash
//! waits only for what is left, not for the whole duration again.
//!
//! A message is stored in the journal by the sender and marked consumed by
//! the receiver after the receiver has recorded it as a step. A message
//! recorded but not marked (a crash between the two) is marked when the
//! step replays, and skipped by later receives if that fails too, so each
//! message is received once.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{name_hash, Durable, Error, Journal, Run, Value, WorkflowId};

/// A message for a workflow, as a journal stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The workflow it is for.
    pub workflow: WorkflowId,
    /// What it is about: [`Run::recv`] waits for one topic.
    pub topic: String,
    /// With a key, a second message with the same key is not stored again.
    pub key: Option<String>,
    /// The value.
    pub data: Vec<u8>,
}

/// How many unfinished workflows follow each version of one change: see
/// [`Durable::versions`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Versions {
    /// `(version, workflows)` for each version recorded, lowest first.
    pub recorded: Vec<(u32, u64)>,
    /// Unfinished workflows with no record of the change: those older code
    /// took past the change point (version 0), and those that have not
    /// reached it yet.
    pub unrecorded: u64,
}

/// Milliseconds since the Unix epoch, by the wall clock.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Bumped after every message stored and every workflow finished in this
/// process.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The tasks of this process waiting for a message or a child, by
/// registration.
static WAITERS: Mutex<Vec<Waiter>> = Mutex::new(Vec::new());

/// A task waiting for news of one workflow: a message for it, or its
/// finish.
struct Waiter {
    id: u64,
    workflow: WorkflowId,
    waker: Waker,
}
/// How many entries `WAITERS` holds, read without the lock: a finish with
/// nobody waiting costs one atomic increment and one load.
static WAITING: AtomicUsize = AtomicUsize::new(0);
static NEXT_WAITER: AtomicU64 = AtomicU64::new(0);

/// Wakes the tasks of this process, on any worker, waiting in [`Run::recv`]
/// or [`Run::join`] for news of `workflow` (every one of them for `None`):
/// each looks in its journal again.
pub(crate) fn wake_waiters(workflow: Option<WorkflowId>) {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    // A waiter counts itself before it reads the generation, and this reads
    // the count after bumping the generation: either it sees the waiter, or
    // the waiter sees the new generation.
    if WAITING.load(Ordering::SeqCst) == 0 {
        return;
    }
    let wakers: Vec<Waker> = WAITERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|w| workflow.map_or(true, |id| id == w.workflow))
        .map(|w| w.waker.clone())
        .collect();
    for w in wakers {
        w.wake();
    }
}

/// Ready once a message has been stored or a workflow finished in this
/// process since `seen` was read from [`GENERATION`].
struct Stored {
    seen: u64,
    workflow: WorkflowId,
    id: Option<u64>,
}

impl Future for Stored {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut waiters = WAITERS.lock().unwrap_or_else(|p| p.into_inner());
        match self.id {
            Some(id) => {
                if let Some(w) = waiters.iter_mut().find(|w| w.id == id) {
                    w.waker.clone_from(cx.waker());
                }
            }
            None => {
                let id = NEXT_WAITER.fetch_add(1, Ordering::Relaxed);
                waiters.push(Waiter {
                    id,
                    workflow: self.workflow,
                    waker: cx.waker().clone(),
                });
                WAITING.fetch_add(1, Ordering::SeqCst);
                self.id = Some(id);
            }
        }
        // Read after registering (see `wake_waiters`).
        if GENERATION.load(Ordering::SeqCst) != self.seen {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl Drop for Stored {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let mut waiters = WAITERS.lock().unwrap_or_else(|p| p.into_inner());
            waiters.retain(|w| w.id != id);
            WAITING.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Waits until `until` (wall-clock milliseconds) for `look` to find
/// something about `workflow`, looking again whenever a message for it is
/// stored or it finishes (in this process, or reported by a journal's
/// listener), and every `poll`.
async fn wait_for<T, F, Fut>(
    workflow: WorkflowId,
    until: u64,
    poll: Duration,
    mut look: F,
) -> Result<Option<T>, Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<T>, Error>>,
{
    loop {
        let seen = GENERATION.load(Ordering::SeqCst);
        if let Some(found) = look().await? {
            return Ok(Some(found));
        }
        let now = now_ms();
        if now >= until {
            return Ok(None);
        }
        let wait = Duration::from_millis(until - now).min(poll);
        let stored = Stored {
            seen,
            workflow,
            id: None,
        };
        let _ = giong::time::timeout(wait, stored).await;
    }
}

/// Stores `message`, then wakes this process's receivers.
async fn deliver<J: Journal>(journal: &J, message: Message) -> Result<(), Error> {
    let to = message.workflow;
    journal.send(message).await?;
    wake_waiters(Some(to));
    Ok(())
}

/// What a join step records: the child's output, or nothing when the time
/// ran out.
struct Joined(Option<Vec<u8>>);

impl Value for Joined {
    fn encode(&self, out: &mut Vec<u8>) {
        match &self.0 {
            None => out.push(0),
            Some(data) => {
                out.push(1);
                out.extend_from_slice(data);
            }
        }
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        match b {
            [0] => Ok(Joined(None)),
            [1, data @ ..] => Ok(Joined(Some(data.to_vec()))),
            _ => Err(Error::new(
                crate::Code::DurableDecode,
                format!("a recorded join of {} bytes is malformed", b.len()),
                "the journal was written by another program or damaged; recover the \
                 workflow's journal from a backup, or forget the workflow.",
            )),
        }
    }
}

/// What a receive step records: the message's number and value, or nothing
/// when the time ran out.
struct Received(Option<(u64, Vec<u8>)>);

impl Value for Received {
    fn encode(&self, out: &mut Vec<u8>) {
        match &self.0 {
            None => out.push(0),
            Some((id, data)) => {
                out.push(1);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(data);
            }
        }
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        match b {
            [0] => Ok(Received(None)),
            [1, rest @ ..] if rest.len() >= 8 => {
                let (id, data) = rest.split_at(8);
                let id = u64::from_le_bytes(id.try_into().expect("8 bytes"));
                Ok(Received(Some((id, data.to_vec()))))
            }
            _ => Err(Error::new(
                crate::Code::DurableDecode,
                format!("a recorded receive of {} bytes is malformed", b.len()),
                "the journal was written by another program or damaged; recover the \
                 workflow's journal from a backup, or forget the workflow.",
            )),
        }
    }
}

impl<J: Journal> Durable<J> {
    /// Sends `value` to workflow `to` on `topic`: it is stored in the journal
    /// (durable when this returns), and [`Run::recv`] of that workflow and
    /// topic takes it, in the order of sending.
    ///
    /// With a `key`, a second send with the same key stores nothing: a
    /// webhook delivered twice, say, is received once. Inside a workflow use
    /// [`Run::send`], which keys the message with its step.
    ///
    /// Send through the journal the receiving workflow is journaled in:
    /// with PostgreSQL, any worker's; with SQLite, the file of the worker
    /// that runs the workflow. Receivers in this process wake at once;
    /// receivers in other processes find the message at their next poll
    /// ([`with_poll`](Self::with_poll)).
    ///
    /// Not cancel safe: if the future is dropped, the message may still be
    /// stored. Send again with the same key to be sure it is, once.
    pub async fn send<T: Value>(
        &self,
        to: WorkflowId,
        topic: &str,
        value: &T,
        key: Option<&str>,
    ) -> Result<(), Error> {
        let mut data = Vec::new();
        value.encode(&mut data);
        deliver(
            &*self.journal,
            Message {
                workflow: to,
                topic: topic.to_owned(),
                key: key.map(str::to_owned),
                data,
            },
        )
        .await
    }

    /// How many unfinished workflows recorded each version of `change` (see
    /// [`Run::version`]), and how many recorded none.
    ///
    /// A branch for version `v` above 0 can be removed once no unfinished
    /// workflow recorded `v`. The branch for version 0 (the code from before
    /// the change) can be removed once `unrecorded` is 0, or once every
    /// workflow it counts was started by code that has the change: those
    /// record the latest version when they reach it.
    ///
    /// It reads every record of every unfinished workflow: an operator's
    /// query, not one for each request.
    ///
    /// Cancel safe: it only reads the journal.
    pub async fn versions(&self, change: &str) -> Result<Versions, Error> {
        let h = name_hash(&format!("version {change}"));
        let mut counts: Vec<(u32, u64)> = Vec::new();
        let mut unrecorded = 0;
        for entries in self.journal.unfinished().await? {
            let recorded = entries
                .iter()
                .find(|e| e.kind == crate::Kind::Step && e.name == h);
            match recorded {
                Some(e) => {
                    let v = u32::decode(&e.data)?;
                    match counts.iter_mut().find(|(c, _)| *c == v) {
                        Some((_, n)) => *n += 1,
                        None => counts.push((v, 1)),
                    }
                }
                None => unrecorded += 1,
            }
        }
        counts.sort_unstable();
        Ok(Versions {
            recorded: counts,
            unrecorded,
        })
    }
}

impl<J: Journal> Run<J> {
    /// Records the wall-clock deadline `after` from now the first time the
    /// workflow gets here; returns it, now and on every replay.
    async fn deadline(&mut self, name: &str, after: Duration) -> Result<u64, Error> {
        self.step(
            name,
            || async move { now_ms().saturating_add(millis(after)) },
        )
        .await
    }

    /// Waits until `duration` after the first time the workflow got here: a
    /// workflow recovered after a crash waits only for what is left, and one
    /// recovered after the deadline does not wait.
    ///
    /// The deadline is recorded as a step named `"sleep {name}"`, by the
    /// wall clock: if the clock is set back, the wait is longer by as much.
    ///
    /// Not cancel safe: if the future is dropped before the deadline is
    /// durable, the deadline may still be recorded, as a step's value may
    /// (see [`step`](Self::step)). Once it is, waiting is cancel safe.
    pub async fn sleep(&mut self, name: &str, duration: Duration) -> Result<(), Error> {
        let until = self.deadline(&format!("sleep {name}"), duration).await?;
        let left = until.saturating_sub(now_ms());
        if left > 0 {
            giong::time::sleep(Duration::from_millis(left)).await;
        }
        Ok(())
    }

    /// Waits for the next message sent to this workflow on `topic`, for at
    /// most `timeout` after the first time the workflow got here; `None` if
    /// none came by then. Messages come in the order they were stored.
    ///
    /// Two steps record it: the deadline (`"recv-deadline {topic}"`) and the
    /// message, or its absence (`"recv {topic}"`). On replay both come from
    /// the journal. Messages sent in this process wake the wait at once;
    /// messages from other processes are found at the next poll
    /// ([`Durable::with_poll`]).
    ///
    /// Not cancel safe: if the future is dropped, the message may have been
    /// recorded for this workflow. Drop the `Run` too, and continue from
    /// [`Durable::recover`], which knows.
    pub async fn recv<T: Value>(
        &mut self,
        topic: &str,
        timeout: Duration,
    ) -> Result<Option<T>, Error> {
        let until = self
            .deadline(&format!("recv-deadline {topic}"), timeout)
            .await?;
        let name = format!("recv {topic}");
        let seq = self.next;
        let h = name_hash(&name);
        if let Some(e) = self.take_recorded(seq, h, &name)? {
            self.next += 1;
            let Received(got) = Received::decode(&e.data)?;
            return match got {
                Some((id, data)) => {
                    // Maybe not marked consumed before the crash: mark it
                    // now, or else skip it.
                    if self.journal.consumed(id).await.is_err() {
                        self.skip.push((topic.to_owned(), id));
                    }
                    T::decode(&data).map(Some)
                }
                None => Ok(None),
            };
        }
        let skip: Vec<u64> = self
            .skip
            .iter()
            .filter(|(t, _)| t == topic)
            .map(|(_, id)| *id)
            .collect();
        let (journal, id) = (&*self.journal, self.id);
        let got = wait_for(id, until, self.poll, || journal.receive(id, topic, &skip)).await?;
        let value = got.as_ref().map(|(_, data)| T::decode(data)).transpose()?;
        let mut data = Vec::new();
        let id = got.as_ref().map(|(id, _)| *id);
        Received(got).encode(&mut data);
        self.journal
            .append(crate::Entry {
                workflow: self.id,
                seq,
                kind: crate::Kind::Step,
                name: h,
                data,
            })
            .await?;
        self.next += 1;
        if let Some(id) = id {
            // Recorded: no other execution takes it. If marking it fails or
            // never happens, a replay skips it.
            if self.journal.consumed(id).await.is_err() {
                self.skip.push((topic.to_owned(), id));
            }
        }
        Ok(value)
    }

    /// Starts the child workflow `id` with `input`, as a step named
    /// `"child {id}"`, and returns its `Run` for the caller to run (spawn it,
    /// say), or `None` when it was started before: by an earlier execution
    /// of this workflow, which recorded the step, or by one that crashed
    /// between starting the child and recording the step. Such a child is
    /// finished already, or [`Durable::recover`] hands it back with the
    /// other unfinished workflows.
    ///
    /// Wait for its output with [`join`](Self::join).
    ///
    /// Not cancel safe, like [`step`](Self::step): the child may be started
    /// although the future was dropped.
    pub async fn start_child<T: Value>(
        &mut self,
        id: WorkflowId,
        input: &T,
    ) -> Result<Option<Run<J>>, Error> {
        let durable = Durable {
            journal: self.journal.clone(),
            poll: self.poll,
        };
        let mut fresh = None;
        let slot = &mut fresh;
        self.try_step(&format!("child {id}"), || async move {
            match durable.start(id, input).await {
                Ok(run) => {
                    *slot = Some(run);
                    Ok(())
                }
                Err(e) if e.code() == crate::Code::DurableAlreadyStarted => Ok(()),
                Err(e) => Err(e),
            }
        })
        .await??;
        Ok(fresh)
    }

    /// Waits for workflow `child` to finish, for at most `timeout` after the
    /// first time this workflow got here, and returns its output; `None` if
    /// it had not finished by then.
    ///
    /// Two steps record it: the deadline (`"join-deadline {child}"`) and the
    /// output, or its absence (`"join {child}"`). Workflows finishing in
    /// this process wake the wait at once; others are found at the next
    /// poll ([`Durable::with_poll`]). The child is any workflow in the same
    /// journal, usually one [`start_child`](Self::start_child) started.
    ///
    /// Not cancel safe, like [`recv`](Self::recv).
    pub async fn join<T: Value>(
        &mut self,
        child: WorkflowId,
        timeout: Duration,
    ) -> Result<Option<T>, Error> {
        let until = self
            .deadline(&format!("join-deadline {child}"), timeout)
            .await?;
        let (journal, poll) = (self.journal.clone(), self.poll);
        let Joined(output) = self
            .try_step(&format!("join {child}"), || async move {
                let output = wait_for(child, until, poll, || journal.output(child)).await?;
                Ok::<_, Error>(Joined(output))
            })
            .await??;
        output.map(|data| T::decode(&data)).transpose()
    }

    /// Sends `value` to workflow `to` on `topic`, as a step named
    /// `"send {to} {topic}"`: the message is keyed with this step, so a
    /// workflow that runs the step again after a crash does not send it
    /// twice.
    ///
    /// Not cancel safe, like [`step`](Self::step).
    pub async fn send<T: Value>(
        &mut self,
        to: WorkflowId,
        topic: &str,
        value: &T,
    ) -> Result<(), Error> {
        let mut data = Vec::new();
        value.encode(&mut data);
        let message = Message {
            workflow: to,
            topic: topic.to_owned(),
            key: Some(format!("step {}", self.key())),
            data,
        };
        let journal = self.journal.clone();
        self.try_step(&format!("send {to} {topic}"), || async move {
            deliver(&*journal, message).await
        })
        .await?
    }
}
