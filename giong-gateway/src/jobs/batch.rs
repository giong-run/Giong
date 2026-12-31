//! The batch lane of a run: jobs sent through a provider's own batch API,
//! watched until they are done, and taken up again after a crash. What the
//! providers do differently is in [`anthropic`] and [`openai`].
//!
//! One task for each model does it all ([`Jobs::batches`]): it fills
//! batches from the jobs that may wait, asks after each, cancels one whose
//! time is nearly up, records the answers, and deletes what it is done
//! with. What it did is in the log before the next step, and a batch is
//! announced there before it is sent. So a batch whose sending came to an
//! unknown end is looked for at the provider, by its tag, before its jobs
//! go anywhere else ([`Jobs::find`]).

mod anthropic;
mod openai;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use giong_http::client::StreamingResponse;
use giong_json::Value;

use super::log::{unix_now, OpenBatch};
use super::{Answer, Api, Halt, Jobs, Lane, Line, Pause, BATCH_NEEDS, MAX_PAUSE, OUTAGE};
use crate::error::{Error, ErrorKind};
use crate::front::{self, client, engine_error, read_whole};
use crate::{cloud, route, scan, Backend, Engine, Inner};

/// The most jobs in one batch, and the most bytes of them: within the
/// providers' own limits (Anthropic: 100,000 and 256 MB, OpenAI: 50,000 and
/// 200 MB), and few enough bytes to hold in memory while they are sent.
const MAX_JOBS: usize = 50_000;
pub(super) const MAX_BYTES: usize = 32 << 20;
/// A batch has jobs whose deadlines are at most this far apart, in seconds:
/// it is canceled for the first of them.
const SPREAD: u64 = 3600;
/// How long before its first deadline a batch is canceled, in seconds.
const CANCEL_AHEAD: u64 = 30 * 60;
/// How long after a batch was sent to an unknown end the provider may still
/// come to list it: from the failure, and from the log's line when it was
/// another process that sent it.
const SETTLES: Duration = Duration::from_secs(60);
const SETTLES_AFTER_CRASH: u64 = 120;
/// How far the provider's clock may be behind this one's, in seconds.
const CLOCK_SKEW: u64 = 600;
/// How often in a row the sending of batches may come to an unknown end.
const MAX_LOST: u32 = 5;
/// How often the deletion of a batch is tried in one run.
const DELETE_TRIES: u32 = 3;
/// The longest line of a batch's results.
const MAX_LINE: usize = 64 << 20;
/// Answers recorded together: this many, or this many bytes.
const GROUP: usize = 64;
const GROUP_BYTES: usize = 4 << 20;
/// The jobs sent realtime to see what the prompt cache makes of the price,
/// and how many there must be for that.
const PROBE: u32 = 4;
const PROBE_FROM: usize = 40;
/// The jobs of the batch that shows what the cache makes of the price there:
/// a quarter of those that wait, within these.
const SAMPLE_MIN: usize = 16;
const SAMPLE_MAX: usize = 1000;

/// How far a line is with the batch that shows whether a batch, too, reads
/// from the prompt cache.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Sample {
    /// None is needed.
    #[default]
    No,
    /// It is the next batch.
    Next,
    /// It is at the provider, and the other jobs wait for what it costs.
    Out,
}

/// Whether the batches of `engine` take jobs in `api`.
pub(super) fn takes(engine: Engine, api: Api) -> bool {
    match api {
        Api::Messages => engine == Engine::Anthropic,
        Api::ChatCompletions | Api::Responses => engine == Engine::OpenAi,
    }
}

/// How far a batch is.
enum Progress {
    /// Not done; whether it was canceled.
    Running { ending: bool },
    /// Done: where its results are, and what became of an item without one.
    Ended { results: Vec<String>, rest: Rest },
    /// The provider looked at it and will do none of it.
    Rejected(Fault),
}

/// Why an item of an ended batch has no result.
#[derive(Clone, Copy, PartialEq)]
enum Rest {
    /// Each has one, so the results were cut off on their way.
    CutOff,
    NotWorkedOn,
    Canceled,
}

/// What a provider's list of batches says of one that was sent.
enum Found {
    /// It is there, under this ID.
    Here(String),
    /// Batches that may be it still run.
    Perhaps,
    Nowhere,
}

/// Why a step with the provider came to nothing.
enum Fault {
    /// It may work later. `maybe`: what was asked for may have been done.
    Later {
        e: Error,
        after: Option<Duration>,
        maybe: bool,
    },
    /// The provider has no such batch.
    Gone(Error),
    /// The provider will not do it.
    Refused(Error),
    /// The provider holds as much of the account's work as it may, or would
    /// with this batch.
    Full(Error),
    /// The run cannot go on.
    Stop(Error),
}

impl Fault {
    fn into_error(self) -> Error {
        match self {
            Fault::Later { e, .. }
            | Fault::Gone(e)
            | Fault::Refused(e)
            | Fault::Full(e)
            | Fault::Stop(e) => e,
        }
    }
}

impl From<Error> for Fault {
    fn from(e: Error) -> Fault {
        Fault::Stop(e)
    }
}

/// A batch the run waits for.
struct Watch<'a> {
    backend: &'a Backend,
    open: OpenBatch,
    /// The jobs that wait for it. Others of its jobs may have come back
    /// before a crash: those are in the queues already.
    waiting: Vec<usize>,
    /// When it is canceled if it is not done, in seconds since 1970.
    cutoff: u64,
    /// When to look at it next, and how long after that.
    due: Instant,
    wait: Duration,
    /// Since when the provider gives no answer about it, and the error once
    /// that is too long: the run goes on only for its other batches then.
    pause: Pause,
    given_up: Option<Error>,
    /// Whether this run asked for its end.
    canceled: bool,
    /// For a batch without an ID: not to be given up as never sent before
    /// this, and batches of the account that are not it.
    settled: Instant,
    others: Vec<String>,
    /// Failed deletions.
    tries: u32,
}

impl Watch<'_> {
    fn past_cutoff(&self) -> bool {
        unix_now() >= self.cutoff
    }

    /// Whether answers are still to come from it, as far as one can tell.
    fn works(&self) -> bool {
        self.given_up.is_none() && !self.open.ended
    }

    /// Looks again later: after a second, then twice as long each time, up
    /// to a minute.
    fn wait(&mut self) {
        self.due = Instant::now() + self.wait;
        self.wait = (self.wait * 2).min(MAX_PAUSE);
    }

    fn soon(&mut self) {
        self.wait = Duration::from_secs(1);
        self.due = Instant::now();
    }

    /// The look begun at `started` came to `e`: the next is after a pause.
    fn failed(&mut self, started: Instant, after: Option<Duration>, e: Error) {
        let now = Instant::now();
        if self.pause.hit(started, now, after) {
            self.due = self.pause.until.unwrap_or(now);
        } else {
            self.give_up(after, e);
        }
    }

    /// It is still looked at, in case that helps, for as long as the run has
    /// other batches.
    fn give_up(&mut self, after: Option<Duration>, e: Error) {
        let wait = after.unwrap_or_default().clamp(MAX_PAUSE, OUTAGE);
        self.due = Instant::now() + wait;
        self.given_up = Some(e);
    }
}

/// What came of one item of a batch.
#[derive(Debug, PartialEq)]
enum Item {
    Answered(String),
    /// The provider calls the request wrong.
    Refused(String),
    /// The provider failed it.
    Failed(String),
    /// Every request like it would come to this: the key, the model, the
    /// account.
    Stop(String),
    /// Not worked on before the batch's end.
    Expired,
    Canceled,
}

impl Jobs {
    /// Does the batches of `line`, until none is left.
    pub(super) async fn batches<F>(
        &self,
        inner: &Inner,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
    ) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let mut watches = self.take_up(line)?;
        // One of an earlier run shows what batches read from the cache too.
        let out = watches
            .iter()
            .any(|w| w.works() && w.open.jobs.len() >= SAMPLE_MIN);
        self.compare_lanes(inner, line, halt, accept, out).await?;
        let mut submits = Pause::default();
        let mut lost = 0;
        while !halt.stopped() {
            // First, since what it finds may go in the next batch.
            self.look_at_all(line, halt, accept, &mut watches, &mut submits)
                .await?;
            if line.sample.get() == Sample::Out && !watches.iter().any(Watch::works) {
                if self.log.state().last_batch_was_lost(&line.model.name) {
                    line.sample.set(Sample::Next);
                } else {
                    self.choose_lane(line, halt);
                }
            }
            if submits.is_over() {
                let started = Instant::now();
                match self.fill(line, halt, &mut watches, &mut lost).await {
                    Ok(()) => submits.answered(),
                    Err(Fault::Later { e, after, .. }) => {
                        let mut go_on = submits.hit(started, Instant::now(), after);
                        if !go_on && watches.iter().any(|w| w.given_up.is_none()) {
                            // The account may take no more until one of
                            // these is done.
                            submits = Pause::default();
                            go_on = submits.hit(started, Instant::now(), Some(MAX_PAUSE));
                        }
                        if !go_on {
                            return Err(e);
                        }
                    }
                    Err(fault) => return Err(fault.into_error()),
                }
            }
            let waiting = !line.to_batch.borrow().is_empty();
            if !waiting && watches.iter().all(|w| w.given_up.is_some()) {
                let e = watches.into_iter().find_map(|w| w.given_up);
                return e.map_or(Ok(()), Err);
            }
            let submit = (waiting && line.sample.get() != Sample::Out)
                .then(|| submits.until.unwrap_or_else(Instant::now));
            let look = watches.iter().map(|w| w.due).min();
            let Some(until) = submit.into_iter().chain(look).min() else {
                return Ok(());
            };
            let wait = until.saturating_duration_since(Instant::now());
            let _ = giong::time::timeout(wait, halt.changed.notified()).await;
        }
        Ok(())
    }

    /// Submits what waits for a batch.
    async fn fill<'a>(
        &self,
        line: &Line<'a>,
        halt: &Halt,
        watches: &mut Vec<Watch<'a>>,
        lost: &mut u32,
    ) -> Result<(), Fault> {
        while !halt.stopped() {
            if line.sample.get() == Sample::Out {
                // Jobs whose time gets short wait no longer.
                if line.nearest.get() < unix_now() + BATCH_NEEDS {
                    self.sort_again(line, halt);
                }
                break;
            }
            let jobs = self.next_batch(line, halt);
            let Some(&first) = jobs.first() else {
                break;
            };
            let api = self.log.state().order(first).api;
            let Some(backend) = line.batch_backend(api) else {
                break;
            };
            watches.push(self.submit(line, backend, api, jobs, lost).await?);
            if line.sample.get() == Sample::Next {
                line.sample.set(Sample::Out);
            }
        }
        Ok(())
    }

    /// Looks at each batch that is due. What goes wrong with one leaves the
    /// others as they are.
    async fn look_at_all<F>(
        &self,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
        watches: &mut Vec<Watch<'_>>,
        submits: &mut Pause,
    ) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let mut i = 0;
        while i < watches.len() && !halt.stopped() {
            let w = &mut watches[i];
            let started = Instant::now();
            if w.due > started {
                i += 1;
                continue;
            }
            match self.look(line, halt, accept, w).await {
                Ok(true) => (w.pause, w.given_up) = (Pause::default(), None),
                Ok(false) => {
                    watches.swap_remove(i);
                    continue;
                }
                Err(Fault::Later { e, after, .. }) => w.failed(started, after, e),
                Err(Fault::Full(e)) => {
                    if watches.iter().any(Watch::works) {
                        // Room comes when one of these is done.
                        submits.hit(started, Instant::now(), Some(MAX_PAUSE));
                    } else if line.sample.get() != Sample::Out && !line.halve_batches() {
                        return Err(e);
                    }
                }
                Err(Fault::Gone(e)) if w.open.id.is_some() => w.give_up(None, gone(line, &e)),
                Err(fault) => return Err(fault.into_error()),
            }
            i += 1;
        }
        // While the provider answers for others, jobs that are due wait no
        // longer for a batch that it says nothing of.
        if watches.iter().any(Watch::works) {
            for w in watches.iter_mut() {
                if w.given_up.is_some() && w.past_cutoff() {
                    w.given_up = None;
                    self.end(w).await?;
                    self.send_again(line, halt, w);
                }
            }
        }
        Ok(())
    }

    /// The batches an earlier run left.
    fn take_up<'a>(&self, line: &Line<'a>) -> Result<Vec<Watch<'a>>, Error> {
        let mut watches = Vec::new();
        for open in line.open.take() {
            let backend = line
                .model
                .backends
                .iter()
                .find(|b| b.url == *open.url && b.engine.is_cloud());
            match backend {
                Some(backend) => watches.push(self.watch(backend, open)),
                None if open.ended => {}
                None => {
                    return Err(Error::new(
                        ErrorKind::Config,
                        format!(
                            "model \"{}\": the run has a batch at {} (tag {}), and no backend of \
                             the model with the provider's engine is there now: give it back, so \
                             that the answers can be had",
                            line.model.name, open.url, open.tag
                        ),
                    ))
                }
            }
        }
        Ok(watches)
    }

    fn watch<'a>(&self, backend: &'a Backend, open: OpenBatch) -> Watch<'a> {
        let now = Instant::now();
        let state = self.log.state();
        let jobs = open.jobs.iter().copied();
        let waiting: Vec<usize> = jobs.filter(|&i| state.is_in_batch(i, open.index)).collect();
        let deadlines = waiting.iter().map(|&i| state.terms(i).deadline());
        let deadline = deadlines.map(|d| d.unwrap_or(0)).min();
        drop(state);
        let settles = (open.at + SETTLES_AFTER_CRASH).saturating_sub(unix_now());
        Watch {
            backend,
            cutoff: deadline.map_or(u64::MAX, |d| d.saturating_sub(CANCEL_AHEAD)),
            due: now,
            wait: Duration::from_secs(1),
            pause: Pause::default(),
            given_up: None,
            canceled: false,
            settled: now + Duration::from_secs(settles.min(SETTLES_AFTER_CRASH)),
            others: Vec::new(),
            tries: 0,
            waiting,
            open,
        }
    }

    /// Finds out whether the realtime lane is the cheaper one, when it can
    /// be: with the prompt cache in use, by sending a few jobs that way. When
    /// they cost less than in a batch that reads nothing from the cache, a
    /// small batch shows what it does read, unless earlier ones have, or
    /// one that is `out` will.
    async fn compare_lanes<F>(
        &self,
        inner: &Inner,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
        out: bool,
    ) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let (first, jobs) = {
            let waiting = line.to_batch.borrow();
            (waiting.first().copied(), waiting.len())
        };
        let (Some(price), Some(first)) = (line.model.price, first) else {
            return Ok(());
        };
        let (order, seen, shown) = {
            let state = self.log.state();
            let order = state.order(first);
            let (seen, _) = state.realtime_answers(|name| line.model.is_named(name));
            (order, seen, state.had_batch(&line.model.name, SAMPLE_MIN))
        };
        // Few jobs are not worth it, unless it was begun with more.
        let few = jobs < PROBE_FROM && !(seen >= PROBE && (shown || out));
        if few || !price.cache_can_win() {
            return Ok(());
        }
        // OpenAI's prompt cache needs no one to ask for it.
        let backends = &line.model.backends;
        let on = |b: &Backend| b.cache_hints || b.engine == Engine::OpenAi;
        let cached = backends.iter().any(on) || {
            let at = order.added;
            let body = self.on_disk(move |log| log.body(at)).await?;
            body.contains("\"cache_control\"")
        };
        if !cached {
            return Ok(());
        }
        for _ in seen..PROBE {
            if halt.stopped() {
                return Ok(());
            }
            // One after the other: a request reads what the one before
            // it wrote.
            let job = line.to_batch.borrow_mut().remove(0);
            self.one(inner, line, job, accept).await?;
            halt.changed.notify_waiters();
        }
        let named = |name: &str| line.model.is_named(name);
        let (seen, last) = self.log.state().realtime_answers(named);
        if seen >= 2 && price.realtime_is_cheaper(&last) {
            match (shown, out) {
                (true, _) => self.choose_lane(line, halt),
                (_, true) => line.sample.set(Sample::Out),
                _ => line.sample.set(Sample::Next),
            }
        }
        Ok(())
    }

    /// Takes the realtime lane for the jobs that wait, unless the batches so
    /// far cost less, each lane against its own tokens' price without a cache.
    fn choose_lane(&self, line: &Line<'_>, halt: &Halt) {
        line.sample.set(Sample::No);
        let Some(price) = line.model.price else {
            return;
        };
        let named = |name: &str| line.model.is_named(name);
        let (_, realtime) = self.log.state().realtime_answers(named);
        let (batched, batch) = self.log.state().batch_answers(named);
        if batched == 0 || price.part(Lane::Realtime, &realtime) < price.part(Lane::Batch, &batch) {
            line.realtime_is_cheaper.set(true);
            self.sort_again(line, halt);
        }
    }

    /// Puts the jobs that wait for a batch in the queue of the lane each
    /// takes now.
    fn sort_again(&self, line: &Line<'_>, halt: &Halt) {
        let waiting = line.to_batch.take();
        line.nearest.set(u64::MAX);
        self.sort_into_lanes(line, halt, waiting);
    }

    /// Puts jobs in the queue of the lane each takes now.
    fn sort_into_lanes(&self, line: &Line<'_>, halt: &Halt, jobs: impl IntoIterator<Item = usize>) {
        let now = Instant::now();
        let state = self.log.state();
        let mut realtime = false;
        for job in jobs {
            match line.lane(&state, job) {
                Lane::Realtime => {
                    line.queue.borrow_mut().push_back((job, now));
                    realtime = true;
                }
                Lane::Batch => {
                    line.to_batch.borrow_mut().push(job);
                    let due = state.terms(job).deadline().unwrap_or(0);
                    line.nearest.set(line.nearest.get().min(due));
                }
            }
        }
        // Not for the batches: the lines of two models that both wait would
        // wake each other without end.
        if realtime {
            halt.changed.notify_waiters();
        }
    }

    /// The jobs of the next batch, with deadlines near each other; none when
    /// no job waits for one.
    fn next_batch(&self, line: &Line<'_>, halt: &Halt) -> Vec<usize> {
        if line.to_batch.borrow().is_empty() {
            return Vec::new();
        }
        // Time went by since they were put there.
        self.sort_again(line, halt);
        let state = self.log.state();
        let mut waiting = line.to_batch.borrow_mut();
        let deadline = |job: usize| state.terms(job).deadline().unwrap_or(0);
        // A batch has jobs of one API and one name of the model.
        let kind = |job: usize| {
            let order = state.order(job);
            (order.api, order.model)
        };
        waiting.sort_by_cached_key(|&job| {
            let (api, model) = kind(job);
            (api.name(), model, deadline(job))
        });
        let Some(&first) = waiting.first() else {
            return Vec::new();
        };
        let last = deadline(first).saturating_add(SPREAD);
        let first_kind = kind(first);
        let most = match line.sample.get() {
            Sample::No => MAX_JOBS,
            _ => (waiting.len() / 4).clamp(SAMPLE_MIN, SAMPLE_MAX),
        };
        let (mut n, mut bytes) = (0, 0);
        for &job in waiting.iter().take(most) {
            let more = bytes + state.order(job).added.len;
            let fits = more <= line.batch_bytes.get() && deadline(job) <= last;
            if job != first && !(fits && kind(job) == first_kind) {
                break;
            }
            (n, bytes) = (n + 1, more);
        }
        line.last_batch.set(bytes);
        let rest = waiting.split_off(n);
        std::mem::replace(&mut *waiting, rest)
    }

    /// Sends `jobs` to the provider as one batch.
    async fn submit<'a>(
        &self,
        line: &Line<'a>,
        backend: &'a Backend,
        api: Api,
        jobs: Vec<usize>,
        lost: &mut u32,
    ) -> Result<Watch<'a>, Fault> {
        let tag = format!("{:016x}", route::random_key());
        let mut body = String::new();
        for (n, &job) in jobs.iter().enumerate() {
            let order = self.log.state().order(job);
            let at = order.added;
            let request = self.on_disk(move |log| log.body(at)).await?;
            let request = as_sent(backend, &order.model, api, &request)?;
            match backend.engine {
                Engine::OpenAi => openai::add_item(&mut body, &tag, n, api, &request),
                _ => anthropic::add_item(&mut body, &tag, n, &request),
            }
        }
        let index = {
            let (tag, model, url) = (tag.clone(), line.model.name.clone(), backend.url.clone());
            let jobs = jobs.clone();
            self.on_disk(move |log| {
                let index = log.submitting(&tag, &model, &url, &jobs)?;
                log.sync()?;
                Ok(index)
            })
            .await?
        };
        let open = OpenBatch {
            index,
            tag: tag.as_str().into(),
            model: line.model.name.as_str().into(),
            url: backend.url.as_str().into(),
            at: unix_now(),
            jobs: jobs.as_slice().into(),
            id: None,
            ended: false,
        };
        let mut watch = self.watch(backend, open);
        let id = match backend.engine {
            Engine::OpenAi => openai::submit(backend, &tag, api, body).await,
            _ => anthropic::submit(backend, body).await,
        };
        match id {
            Ok(id) => {
                *lost = 0;
                self.known(&mut watch, id).await?;
                watch.wait();
                Ok(watch)
            }
            Err(Fault::Later { e, maybe: true, .. }) => {
                *lost += 1;
                if *lost >= MAX_LOST {
                    return Err(Fault::Stop(e));
                }
                watch.settled = Instant::now() + SETTLES;
                watch.wait();
                Ok(watch)
            }
            Err(fault) => {
                // The provider said that it did not take the batch.
                self.end(&mut watch).await?;
                line.to_batch.borrow_mut().extend(jobs);
                Err(match fault {
                    Fault::Gone(e) | Fault::Refused(e) => refused(line, &watch, &e),
                    other => other,
                })
            }
        }
    }

    /// Looks at a batch and does what is next with it; `false` when the run
    /// is done with it.
    async fn look<F>(
        &self,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
        w: &mut Watch<'_>,
    ) -> Result<bool, Fault>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        if w.open.ended {
            return self.delete(w).await;
        }
        let Some(id) = w.open.id.clone() else {
            if self.find(w).await? {
                return Ok(true);
            }
            self.end(w).await?;
            self.send_again(line, halt, w);
            return Ok(false);
        };
        let progress = match w.backend.engine {
            Engine::OpenAi => openai::progress(w.backend, &id).await,
            _ => anthropic::progress(w.backend, &id).await,
        };
        let mut stop = None;
        match progress {
            Ok(Progress::Running { ending }) => {
                if w.past_cutoff() && !w.canceled && !ending {
                    let canceled = match w.backend.engine {
                        Engine::OpenAi => openai::cancel(w.backend, &id).await,
                        _ => anthropic::cancel(w.backend, &id).await,
                    };
                    match canceled {
                        // Refused: it ended just now, as the next look says.
                        Ok(()) | Err(Fault::Gone(_) | Fault::Refused(_)) => w.canceled = true,
                        Err(e) => return Err(e),
                    }
                    w.soon();
                }
                w.wait();
                return Ok(true);
            }
            Ok(Progress::Ended { results, rest }) => {
                stop = self.collect(line, halt, accept, w, results, rest).await?;
            }
            Ok(Progress::Rejected(fault)) => {
                self.end(w).await?;
                self.send_again(line, halt, w);
                return Err(match fault {
                    Fault::Refused(e) => refused(line, w, &e),
                    other => other,
                });
            }
            // Its answers cannot be had any more, and its jobs are due.
            Err(Fault::Gone(_)) if w.past_cutoff() => {}
            Err(e) => return Err(e),
        }
        self.end(w).await?;
        self.send_again(line, halt, w);
        match stop {
            Some(e) => Err(Fault::Stop(e)),
            None => Ok(true),
        }
    }

    /// The batch has the ID `id` at the provider.
    async fn known(&self, w: &mut Watch<'_>, id: String) -> Result<(), Error> {
        w.open.id = Some(id.as_str().into());
        let tag = w.open.tag.clone();
        self.on_disk(move |log| {
            log.submitted(&tag, &id)?;
            log.sync()
        })
        .await
    }

    /// Nothing more comes from the batch: its jobs are free, and it is to be
    /// deleted.
    async fn end(&self, w: &mut Watch<'_>) -> Result<(), Error> {
        let tag = w.open.tag.clone();
        self.on_disk(move |log| {
            log.ended(&tag)?;
            log.sync()
        })
        .await?;
        w.open.ended = true;
        w.soon();
        Ok(())
    }

    /// Puts the jobs of an ended batch that have no answer, or one that was
    /// not accepted, in the queues.
    fn send_again(&self, line: &Line<'_>, halt: &Halt, w: &Watch<'_>) {
        let again: Vec<usize> = {
            let state = self.log.state();
            let jobs = w.waiting.iter().copied();
            jobs.filter(|&i| state.is_to_send(i)).collect()
        };
        self.sort_into_lanes(line, halt, again);
    }

    /// Looks for a batch whose sending came to an unknown end. `false` when
    /// the provider never got it, or it can be waited for no longer.
    async fn find(&self, w: &mut Watch<'_>) -> Result<bool, Fault> {
        let settled = Instant::now() >= w.settled;
        let since = w.open.at.saturating_sub(CLOCK_SKEW);
        let found = match w.backend.engine {
            Engine::OpenAi => openai::find(w.backend, &w.open.tag, since).await?,
            _ => {
                let known = |id: &str| self.log.state().knows_batch(id);
                let n = w.open.jobs.len() as u64;
                anthropic::find(w.backend, &w.open.tag, since, n, &known, &mut w.others).await?
            }
        };
        let perhaps = match found {
            Found::Here(id) => {
                self.known(w, id).await?;
                w.soon();
                return Ok(true);
            }
            Found::Perhaps => true,
            Found::Nowhere => false,
        };
        if w.past_cutoff() || (settled && !perhaps) {
            return Ok(false);
        }
        w.wait();
        if !perhaps {
            w.due = w.settled;
        }
        Ok(true)
    }

    /// Records the results of an ended batch, but for those recorded before a
    /// crash. An error that is every job's, if one was among them.
    async fn collect<F>(
        &self,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
        w: &Watch<'_>,
        results: Vec<String>,
        rest: Rest,
    ) -> Result<Option<Error>, Fault>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let mut results = Lines::new(w.backend, results);
        let mut stop = None;
        let mut group = Vec::new();
        let mut bytes = 0;
        let mut had = 0;
        loop {
            let result = match results.next().await {
                // What there is no more is not waited for by jobs that are due.
                Err(Fault::Gone(_)) if w.past_cutoff() => None,
                other => other?,
            };
            if let Some(result) = &result {
                let read = match w.backend.engine {
                    Engine::OpenAi => openai::item(result, &w.open.tag)?,
                    _ => anthropic::item(result, &w.open.tag)?,
                };
                let Some((n, item)) = read else {
                    continue;
                };
                let Some(&job) = w.open.jobs.get(n) else {
                    continue;
                };
                had += 1;
                if self.log.state().is_in_batch(job, w.open.index)
                    && !group.iter().any(|&(other, _)| other == job)
                {
                    bytes += result.len();
                    group.push((job, item));
                }
            }
            if result.is_none() || group.len() >= GROUP || bytes >= GROUP_BYTES {
                let group = std::mem::take(&mut group);
                bytes = 0;
                self.take_results(line, accept, w, group, &mut stop).await?;
            }
            if result.is_none() || halt.stopped() {
                break;
            }
        }
        if halt.stopped() && !results.at_end() {
            // The rest is for the next run.
            return Err(Fault::Stop(Error::new(
                ErrorKind::EngineFailed,
                "the run stopped while a batch's results came in",
            )));
        }
        if rest == Rest::CutOff && had < w.open.jobs.len() && !w.past_cutoff() {
            // The rest was cut off, and may well be charged.
            return Err(no_sense(
                w.backend,
                "fewer results than the batch has items",
            ));
        }
        if rest == Rest::Canceled && stop.is_none() {
            let left: Vec<_> = {
                let state = self.log.state();
                let jobs = w.waiting.iter().copied();
                let left = jobs.filter(|&job| state.is_in_batch(job, w.open.index));
                left.map(|job| (job, Item::Canceled)).collect()
            };
            self.take_results(line, accept, w, left, &mut stop).await?;
        }
        Ok(stop)
    }

    async fn take_results<F>(
        &self,
        line: &Line<'_>,
        accept: &F,
        w: &Watch<'_>,
        group: Vec<(usize, Item)>,
        stop: &mut Option<Error>,
    ) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let mut answers = Vec::new();
        let mut failed = Vec::new();
        for (job, item) in group {
            let order = self.log.state().order(job);
            let (id, attempt) = (order.id, order.attempt);
            match item {
                Item::Answered(body) => answers.push(Answer {
                    id,
                    body,
                    lane: Lane::Batch,
                    attempt,
                }),
                Item::Refused(why) => failed.push((id, attempt, why, true)),
                Item::Failed(why) => failed.push((id, attempt, why, false)),
                Item::Stop(why) => {
                    stop.get_or_insert_with(|| {
                        Error::new(
                            ErrorKind::EngineFailed,
                            format!("model \"{}\": in a batch: {why}", line.model.name),
                        )
                    });
                }
                // Someone else's doing, which must not go on for ever.
                Item::Canceled if !w.past_cutoff() => {
                    failed.push((id, attempt, "its batch was canceled".into(), false));
                }
                // Not worked on and not charged: no attempt.
                Item::Canceled | Item::Expired => {}
            }
        }
        if !failed.is_empty() {
            self.on_disk(move |log| {
                for (id, attempt, why, forever) in failed {
                    log.failed(&id, attempt, why, forever)?;
                }
                log.sync()
            })
            .await?;
        }
        if !answers.is_empty() {
            self.settle(answers, accept).await?;
        }
        Ok(())
    }

    /// Deletes an ended batch at the provider; `false` when that is over,
    /// one way or the other. The next run tries again what failed.
    async fn delete(&self, w: &mut Watch<'_>) -> Result<bool, Fault> {
        let Some(id) = &w.open.id else {
            return Ok(false);
        };
        let deleted = match w.backend.engine {
            Engine::OpenAi => openai::delete(w.backend, id).await,
            _ => anthropic::delete(w.backend, id).await,
        };
        match deleted {
            Ok(()) | Err(Fault::Gone(_)) => {
                let tag = w.open.tag.clone();
                self.on_disk(move |log| {
                    log.deleted(&tag)?;
                    log.sync()
                })
                .await?;
                Ok(false)
            }
            Err(_) => {
                w.tries += 1;
                w.wait();
                Ok(w.tries < DELETE_TRIES)
            }
        }
    }
}

/// The provider answered `e`, a 404, for a batch whose jobs are not due.
fn gone(line: &Line<'_>, e: &Error) -> Error {
    Error::new(
        ErrorKind::EngineFailed,
        format!(
            "model \"{}\": {}: the key may be of another workspace or project than the one the batch \
             was sent with, or the batch was deleted there; its jobs wait for it until 30 minutes before \
             their time is up, so to send them again now, add them with a shorter finish_within",
            line.model.name,
            e.detail()
        ),
    )
}

/// `GIONG-E4425`, with what the provider said.
fn refused(line: &Line<'_>, w: &Watch<'_>, e: &Error) -> Fault {
    Fault::Stop(Error::new(
        ErrorKind::BatchRefused,
        format!(
            "model \"{}\": a batch of {} jobs: {}",
            line.model.name,
            w.open.jobs.len(),
            e.detail()
        ),
    ))
}

/// A job's body as an item of a batch: what the realtime lane would send.
fn as_sent(backend: &Backend, name: &str, api: Api, body: &str) -> Result<String, Error> {
    let bad = |why: String| Error::new(ErrorKind::JobLogUnavailable, why);
    let scanned = scan::scan(body.as_bytes()).map_err(|e| bad(e.detail.to_owned()))?;
    let sent = front::for_engine(backend, name, api.path(), body.as_bytes(), &scanned);
    String::from_utf8(sent).map_err(|e| bad(e.to_string()))
}

/// Asks the provider at `backend`; its answer when that has a status of
/// success.
async fn ask(
    backend: &Backend,
    method: &str,
    path: &str,
    body: Option<(&str, Vec<u8>)>,
) -> Result<StreamingResponse, Fault> {
    let url = format!("{}{path}", backend.url);
    let mut req = client().request(method, &url);
    if cloud::needs_version(backend.engine, path) {
        req = req.header("anthropic-version", cloud::ANTHROPIC_VERSION);
    }
    if let Some(key) = &backend.upstream_key {
        let form = cloud::KeyForm::of(backend.engine, path);
        req = key.with(|key| form.put(req, key));
    }
    if let Some((kind, body)) = body {
        req = req.header("content-type", kind).body(body);
    }
    let answer = req.send_streaming().await.map_err(|e| {
        let e = engine_error(&url, e);
        // Another try under the same capability grant is refused again.
        if giong::grant::is_refusal(&e) {
            return Fault::Stop(e);
        }
        Fault::Later {
            e,
            after: None,
            maybe: true,
        }
    })?;
    let status = answer.status();
    if answer.is_success() {
        return Ok(answer);
    }
    if status == 401 {
        // Its text may have a part of the key in it.
        if let Some(key) = &backend.upstream_key {
            key.forget();
        }
        return Err(Fault::Stop(Error::new(
            ErrorKind::UpstreamKeyRefused,
            format!("{method} {url} was answered 401"),
        )));
    }
    let after = answer.header("retry-after").and_then(|v| v.parse().ok());
    let text = read_whole(answer, &url).await.unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let short: String = text.trim().chars().take(400).collect();
    let e = Error::new(
        ErrorKind::EngineFailed,
        format!("{method} {url} was answered {status}: {short}"),
    );
    Err(match status {
        404 | 410 => Fault::Gone(e),
        // What the provider answers before it takes a request up.
        429 | 529 => Fault::Later {
            e,
            after: after.map(Duration::from_secs),
            maybe: false,
        },
        408 | 409 | 500..=599 => Fault::Later {
            e,
            after: after.map(Duration::from_secs),
            maybe: true,
        },
        _ => Fault::Refused(e),
    })
}

fn no_sense(backend: &Backend, what: &str) -> Fault {
    Fault::Later {
        e: Error::new(
            ErrorKind::EngineFailed,
            format!("{} answered with {what}", backend.url),
        ),
        after: None,
        maybe: true,
    }
}

/// The JSON of a short answer.
async fn read_json(answer: StreamingResponse, backend: &Backend) -> Result<Value, Fault> {
    let bytes = read_whole(answer, &backend.url)
        .await
        .map_err(|e| Fault::Later {
            e,
            after: None,
            maybe: true,
        })?;
    giong_json::parse_bytes(&bytes).map_err(|_| no_sense(backend, "what is not JSON"))
}

/// Whether `id` can stand in a path as it is.
fn is_id(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    !id.is_empty() && id.len() <= 256 && id.bytes().all(plain)
}

/// The ID of a batch or a file, as an answer has it.
fn batch_id(v: &Value) -> Result<String, Fault> {
    match v.get("id").and_then(Value::as_str) {
        Some(id) if is_id(id) => Ok(id.to_owned()),
        _ => Err(Fault::Later {
            e: Error::new(
                ErrorKind::EngineFailed,
                "the provider answered without an \"id\"",
            ),
            after: None,
            maybe: true,
        }),
    }
}

/// The lines of the files at `paths`, one after the other, as they come.
struct Lines<'a> {
    backend: &'a Backend,
    paths: VecDeque<String>,
    answer: Option<StreamingResponse>,
    buf: Vec<u8>,
    /// Where the next line starts, and how far there is no newline.
    at: usize,
    seen: usize,
}

impl<'a> Lines<'a> {
    fn new(backend: &'a Backend, paths: Vec<String>) -> Lines<'a> {
        Lines {
            backend,
            paths: paths.into(),
            answer: None,
            buf: Vec::new(),
            at: 0,
            seen: 0,
        }
    }

    /// Whether the last line was given out.
    fn at_end(&self) -> bool {
        self.answer.is_none() && self.paths.is_empty() && self.at >= self.buf.len()
    }

    /// The next line that is not empty, without its newline.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, Fault> {
        while !self.at_end() {
            let newline = self.buf[self.seen..].iter().position(|&b| b == b'\n');
            let end = match newline {
                Some(i) => self.seen + i,
                // The file's last line may have none.
                None if self.answer.is_none() && self.at < self.buf.len() => self.buf.len(),
                None => {
                    self.seen = self.buf.len();
                    self.fill().await?;
                    continue;
                }
            };
            let line = self.buf[self.at..end].trim_ascii().to_vec();
            self.at = (end + 1).min(self.buf.len());
            self.seen = self.at;
            if !line.is_empty() {
                return Ok(Some(line));
            }
        }
        Ok(None)
    }

    async fn fill(&mut self) -> Result<(), Fault> {
        self.buf.drain(..self.at);
        self.seen -= self.at;
        self.at = 0;
        if self.buf.len() > MAX_LINE {
            return Err(Fault::Stop(Error::new(
                ErrorKind::EngineFailed,
                format!("a line of a batch's results has more than {MAX_LINE} bytes"),
            )));
        }
        let Some(answer) = &mut self.answer else {
            if let Some(path) = self.paths.pop_front() {
                self.answer = Some(ask(self.backend, "GET", &path, None).await?);
            }
            return Ok(());
        };
        let piece = answer.chunk().await.map_err(|e| Fault::Later {
            e: engine_error(&self.backend.url, e),
            after: None,
            maybe: true,
        })?;
        match piece {
            Some(piece) => self.buf.extend_from_slice(&piece),
            None => self.answer = None,
        }
        Ok(())
    }
}

/// The number of the item `custom_id` of the batch `tag`; `None` for
/// another batch's.
fn number(result: &Value, tag: &str) -> Option<usize> {
    let id = result.get("custom_id")?.as_str()?;
    id.strip_prefix(tag)?.strip_prefix('-')?.parse().ok()
}

fn wrong_line(what: &str) -> Error {
    Error::new(
        ErrorKind::EngineFailed,
        format!("a line of a batch's results {what}"),
    )
}
