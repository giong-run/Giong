//! The batch lane of a run: jobs sent through a provider's own batch API
//! (Anthropic's Message Batches), watched until they are done, and taken
//! up again after a crash.
//!
//! One task for each model does it all ([`Jobs::batches`]): it fills
//! batches from the jobs that may wait, asks after each, cancels one whose
//! time is nearly up, records the answers, and deletes what it is done
//! with. What it did is in the log before the next step, and a batch is
//! announced there before it is sent. So a batch whose sending came to an
//! unknown end is looked for at the provider, by its tag, before its jobs
//! go anywhere else ([`Jobs::find`]).

use std::time::{Duration, Instant};

use giong_http::client::StreamingResponse;
use giong_json::Value;

use super::log::{unix_now, OpenBatch};
use super::{Answer, Api, Halt, Jobs, Lane, Line, Pause, MAX_PAUSE, OUTAGE};
use crate::error::{Error, ErrorKind};
use crate::front::{self, client, engine_error, read_whole};
use crate::{cloud, route, scan, Backend, Engine, Inner};

/// The most jobs in one batch, and the most bytes of them: under the
/// provider's own limits (100,000 and 256 MB), so that a batch is held in
/// memory while it is sent.
const MAX_JOBS: usize = 50_000;
const MAX_BYTES: usize = 32 << 20;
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

const PATH: &str = "/v1/messages/batches";

/// Whether a provider's batches take jobs in `api`.
pub(super) fn takes(api: Api) -> bool {
    api == Api::Messages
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
    /// The run cannot go on.
    Stop(Error),
}

impl Fault {
    fn into_error(self) -> Error {
        match self {
            Fault::Later { e, .. } | Fault::Gone(e) | Fault::Refused(e) | Fault::Stop(e) => e,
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
        self.compare_lanes(inner, line, halt, accept).await?;
        let mut submits = Pause::default();
        let mut lost = 0;
        while !halt.stopped() {
            // First, since what it finds may go in the next batch.
            self.look_at_all(line, halt, accept, &mut watches).await?;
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
            let submit = waiting.then(|| submits.until.unwrap_or_else(Instant::now));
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
            let jobs = self.next_batch(line, halt);
            let (Some(backend), false) = (line.batch, jobs.is_empty()) else {
                break;
            };
            watches.push(self.submit(line, backend, jobs, lost).await?);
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
                Err(Fault::Gone(e)) if w.open.id.is_some() => w.give_up(None, gone(line, &e)),
                Err(fault) => return Err(fault.into_error()),
            }
            i += 1;
        }
        // While the provider answers for others, jobs that are due wait no
        // longer for a batch that it says nothing of.
        let works = |w: &Watch<'_>| w.given_up.is_none() && !w.open.ended;
        if watches.iter().any(works) {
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
                .find(|b| b.url == *open.url && b.engine == Engine::Anthropic);
            match backend {
                Some(backend) => watches.push(self.watch(backend, open)),
                None if open.ended => {}
                None => {
                    return Err(Error::new(
                        ErrorKind::Config,
                        format!(
                            "model \"{}\": the run has a batch at {} (tag {}), and no backend of \
                             the model is there now, of the engine anthropic: give it back, so \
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
    /// be: with the prompt cache in use, by sending a few jobs that way.
    /// They then all go there.
    async fn compare_lanes<F>(
        &self,
        inner: &Inner,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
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
        if jobs < PROBE_FROM || !price.cache_can_win() {
            return Ok(());
        }
        let order = self.log.state().order(first);
        let cached = line.model.backends.iter().any(|b| b.cache_hints) || {
            let at = order.added;
            let body = self.on_disk(move |log| log.body(at)).await?;
            body.contains("\"cache_control\"")
        };
        if !cached {
            return Ok(());
        }
        let (seen, _) = self.log.state().realtime_answers(&order.model);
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
        let (seen, last) = self.log.state().realtime_answers(&order.model);
        if seen >= 2 && price.realtime_is_cheaper(&last) {
            line.realtime_is_cheaper.set(true);
            let jobs = line.to_batch.take();
            self.sort_into_lanes(line, halt, jobs);
        }
        Ok(())
    }

    /// Puts jobs in the queue of the lane each takes now.
    fn sort_into_lanes(&self, line: &Line<'_>, halt: &Halt, jobs: impl IntoIterator<Item = usize>) {
        let now = Instant::now();
        let state = self.log.state();
        for job in jobs {
            match line.lane(&state, job) {
                Lane::Realtime => line.queue.borrow_mut().push_back((job, now)),
                Lane::Batch => line.to_batch.borrow_mut().push(job),
            }
        }
        halt.changed.notify_waiters();
    }

    /// The jobs of the next batch, those with the nearest deadline first;
    /// none when no job waits for one.
    fn next_batch(&self, line: &Line<'_>, halt: &Halt) -> Vec<usize> {
        if line.to_batch.borrow().is_empty() {
            return Vec::new();
        }
        // Time went by since they were put there.
        let waiting = line.to_batch.take();
        self.sort_into_lanes(line, halt, waiting);
        let state = self.log.state();
        let mut waiting = line.to_batch.borrow_mut();
        let deadline = |job: usize| state.terms(job).deadline().unwrap_or(0);
        waiting.sort_by_key(|&job| deadline(job));
        let Some(&first) = waiting.first() else {
            return Vec::new();
        };
        let last = deadline(first).saturating_add(SPREAD);
        let mut bytes = 0;
        let fits = waiting.iter().take(MAX_JOBS).take_while(|&&job| {
            bytes += state.order(job).added.len;
            job == first || (bytes <= MAX_BYTES && deadline(job) <= last)
        });
        let n = fits.count();
        let rest = waiting.split_off(n);
        std::mem::replace(&mut *waiting, rest)
    }

    /// Sends `jobs` to the provider as one batch.
    async fn submit<'a>(
        &self,
        line: &Line<'a>,
        backend: &'a Backend,
        jobs: Vec<usize>,
        lost: &mut u32,
    ) -> Result<Watch<'a>, Fault> {
        let tag = format!("{:016x}", route::random_key());
        let mut body = String::from("{\"requests\":[");
        for (n, &job) in jobs.iter().enumerate() {
            let order = self.log.state().order(job);
            let at = order.added;
            let request = self.on_disk(move |log| log.body(at)).await?;
            let request = as_sent(backend, &order.model, &request)?;
            if n > 0 {
                body.push(',');
            }
            body.push_str(&format!("{{\"custom_id\":\"{tag}-{n}\",\"params\":"));
            body.push_str(&request);
            body.push('}');
        }
        body.push_str("]}");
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
        let sent = match ask(backend, "POST", PATH, Some(body)).await {
            Ok(answer) => read_json(answer, backend).await,
            Err(e) => Err(e),
        };
        let id = match sent {
            Ok(v) => batch_id(&v).map_err(|e| Fault::Later {
                e,
                after: None,
                maybe: true,
            }),
            Err(e) => Err(e),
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
                    Fault::Gone(e) | Fault::Refused(e) => Fault::Stop(Error::new(
                        ErrorKind::BatchRefused,
                        format!(
                            "model \"{}\": a batch of {} jobs: {}",
                            line.model.name,
                            watch.open.jobs.len(),
                            e.detail()
                        ),
                    )),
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
        let path = format!("{PATH}/{id}");
        let state = match ask(w.backend, "GET", &path, None).await {
            Ok(answer) => read_json(answer, w.backend).await?,
            // Its answers cannot be had any more, and its jobs are due.
            Err(Fault::Gone(_)) if w.past_cutoff() => Value::Null,
            Err(e) => return Err(e),
        };
        let status = state.get("processing_status").and_then(Value::as_str);
        let mut stop = None;
        match status {
            Some("ended") => {
                stop = self.collect(line, halt, accept, w, &id).await?;
            }
            None if state == Value::Null => {}
            _ => {
                let ending = state.get("cancel_initiated_at").and_then(Value::as_str);
                if w.past_cutoff() && !w.canceled && ending.is_none() {
                    match ask(w.backend, "POST", &format!("{path}/cancel"), None).await {
                        // Refused: it ended just now, as the next look says.
                        Ok(_) | Err(Fault::Gone(_) | Fault::Refused(_)) => w.canceled = true,
                        Err(e) => return Err(e),
                    }
                    w.soon();
                }
                w.wait();
                return Ok(true);
            }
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
    ///
    /// The provider's list tells of a batch when it was made and how many
    /// requests it has, but not its tag: that is in the results alone. So
    /// each batch that may be this one is waited for.
    async fn find(&self, w: &mut Watch<'_>) -> Result<bool, Fault> {
        let settled = Instant::now() >= w.settled;
        let since = w.open.at.saturating_sub(CLOCK_SKEW);
        let mut running = false;
        let mut path = format!("{PATH}?limit=100");
        loop {
            let page = read_json(ask(w.backend, "GET", &path, None).await?, w.backend).await?;
            let batches = page.get("data").and_then(Value::as_array);
            // The newest come first.
            let mut older = false;
            for b in batches.into_iter().flatten() {
                let made = b.get("created_at").and_then(Value::as_str);
                if made.and_then(seconds).is_some_and(|t| t < since) {
                    older = true;
                    break;
                }
                let id = batch_id(b)?;
                if requests(b) != w.open.jobs.len() as u64
                    || w.others.contains(&id)
                    || self.log.state().knows_batch(&id)
                {
                    continue;
                }
                if b.get("processing_status").and_then(Value::as_str) != Some("ended") {
                    running = true;
                    continue;
                }
                if has_tag(w.backend, &id, &w.open.tag).await? {
                    self.known(w, id).await?;
                    w.soon();
                    return Ok(true);
                }
                w.others.push(id);
            }
            let more = page.get("has_more").and_then(Value::as_bool) == Some(true);
            match page.get("last_id").and_then(Value::as_str) {
                Some(last) if more && !older && is_id(last) => {
                    path = format!("{PATH}?limit=100&after_id={last}");
                }
                _ => break,
            }
        }
        if w.past_cutoff() || (settled && !running) {
            return Ok(false);
        }
        w.wait();
        if !running {
            w.due = w.settled;
        }
        Ok(true)
    }

    /// Records the results of the ended batch `id`, but for those recorded
    /// before a crash. An error that is every job's, if one was among them.
    async fn collect<F>(
        &self,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
        w: &Watch<'_>,
        id: &str,
    ) -> Result<Option<Error>, Fault>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let path = format!("{PATH}/{id}/results");
        let mut results = match ask(w.backend, "GET", &path, None).await {
            Ok(answer) => Lines::new(answer, w.backend),
            Err(Fault::Gone(_)) if w.past_cutoff() => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut stop = None;
        let mut group = Vec::new();
        let mut bytes = 0;
        let mut had = 0;
        loop {
            let result = results.next().await?;
            if let Some(result) = &result {
                let Some((n, item)) = item(result, &w.open.tag)? else {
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
        if halt.stopped() && results.at_end().is_none() {
            // The rest is for the next run.
            return Err(Fault::Stop(Error::new(
                ErrorKind::EngineFailed,
                "the run stopped while a batch's results came in",
            )));
        }
        if had < w.open.jobs.len() && !w.past_cutoff() {
            // Every item has a result, if only that it expired: the rest was
            // cut off, and may well be charged.
            return Err(no_sense(
                w.backend,
                "fewer results than the batch has items",
            ));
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
        match ask(w.backend, "DELETE", &format!("{PATH}/{id}"), None).await {
            Ok(_) | Err(Fault::Gone(_)) => {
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
            "model \"{}\": {}: the key may be of another workspace than the one the batch was sent \
             with, or the batch was deleted there; its jobs wait for it until 30 minutes before \
             their time is up, so to send them again now, add them with a shorter finish_within",
            line.model.name,
            e.detail()
        ),
    )
}

/// A job's body as an item of a batch: what the realtime lane would send.
fn as_sent(backend: &Backend, name: &str, body: &str) -> Result<String, Error> {
    let bad = |why: String| Error::new(ErrorKind::JobLogUnavailable, why);
    let scanned = scan::scan(body.as_bytes()).map_err(|e| bad(e.detail.to_owned()))?;
    let sent = front::for_engine(backend, name, "/v1/messages", body.as_bytes(), &scanned);
    String::from_utf8(sent).map_err(|e| bad(e.to_string()))
}

/// Asks the provider at `backend`; its answer when that has a status of
/// success.
async fn ask(
    backend: &Backend,
    method: &str,
    path: &str,
    body: Option<String>,
) -> Result<StreamingResponse, Fault> {
    let url = format!("{}{path}", backend.url);
    let mut req = client()
        .request(method, &url)
        .header("anthropic-version", cloud::ANTHROPIC_VERSION);
    if let Some(key) = &backend.upstream_key {
        let form = cloud::KeyForm::of(backend.engine, PATH);
        req = key.with(|key| form.put(req, key));
    }
    if let Some(body) = body {
        req = req.json(body);
    }
    let answer = req.send_streaming().await.map_err(|e| Fault::Later {
        e: engine_error(&url, &e),
        after: None,
        maybe: true,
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

fn batch_id(batch: &Value) -> Result<String, Error> {
    match batch.get("id").and_then(Value::as_str) {
        Some(id) if is_id(id) => Ok(id.to_owned()),
        _ => Err(Error::new(
            ErrorKind::EngineFailed,
            "the provider told of a batch without an ID",
        )),
    }
}

/// How many requests a batch has.
fn requests(batch: &Value) -> u64 {
    let counts = batch.get("request_counts").and_then(Value::as_object);
    let each = counts.into_iter().flat_map(|c| c.values());
    each.filter_map(Value::as_u64).sum()
}

/// Whether the results of the ended batch `id` have the tag `tag`.
async fn has_tag(backend: &Backend, id: &str, tag: &str) -> Result<bool, Fault> {
    let path = format!("{PATH}/{id}/results");
    let mut results = match ask(backend, "GET", &path, None).await {
        Ok(answer) => Lines::new(answer, backend),
        Err(Fault::Gone(_) | Fault::Refused(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    // Every item of a batch of this run has it.
    match results.next().await? {
        Some(line) => Ok(item(&line, tag)?.is_some()),
        None => Ok(false),
    }
}

/// One line of a batch's results: the item's number and what came of it;
/// `None` for an item without the tag.
fn item(line: &[u8], tag: &str) -> Result<Option<(usize, Item)>, Error> {
    let wrong = |what: &str| {
        Error::new(
            ErrorKind::EngineFailed,
            format!("a line of a batch's results {what}"),
        )
    };
    let v = giong_json::parse_bytes(line).map_err(|_| wrong("is not JSON"))?;
    let n = v
        .get("custom_id")
        .and_then(Value::as_str)
        .and_then(|id| id.strip_prefix(tag)?.strip_prefix('-')?.parse().ok());
    let Some(n) = n else {
        return Ok(None);
    };
    let kind = v.pointer("/result/type").and_then(Value::as_str);
    let item = match kind {
        Some("succeeded") => match v.pointer("/result/message") {
            Some(message) => Item::Answered(giong_json::to_string(message)),
            None => return Err(wrong("has no message")),
        },
        Some("errored") => {
            let text = |path: &str| v.pointer(path).and_then(Value::as_str);
            let kind = text("/result/error/error/type").unwrap_or("error");
            let message = text("/result/error/error/message").unwrap_or_default();
            let short: String = message.chars().take(400).collect();
            let why = format!("the provider answered {kind}: {short}");
            match kind {
                "invalid_request_error" | "request_too_large" => Item::Refused(why),
                "authentication_error"
                | "permission_error"
                | "billing_error"
                | "not_found_error" => Item::Stop(why),
                _ => Item::Failed(why),
            }
        }
        Some("canceled") => Item::Canceled,
        Some("expired") => Item::Expired,
        _ => return Err(wrong("has a type of result this version does not know")),
    };
    Ok(Some((n, item)))
}

/// The lines of an answer, as they come.
struct Lines<'a> {
    answer: StreamingResponse,
    backend: &'a Backend,
    buf: Vec<u8>,
    /// Where the next line starts, and how far there is no newline.
    at: usize,
    seen: usize,
    ended: bool,
}

impl<'a> Lines<'a> {
    fn new(answer: StreamingResponse, backend: &'a Backend) -> Lines<'a> {
        Lines {
            answer,
            backend,
            buf: Vec::new(),
            at: 0,
            seen: 0,
            ended: false,
        }
    }

    /// `Some` once the last line was given out.
    fn at_end(&self) -> Option<()> {
        (self.ended && self.at >= self.buf.len()).then_some(())
    }

    /// The next line that is not empty, without its newline.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, Fault> {
        loop {
            let newline = self.buf[self.seen..].iter().position(|&b| b == b'\n');
            let end = match newline {
                Some(i) => self.seen + i,
                None if self.ended => self.buf.len(),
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
            if self.at_end().is_some() {
                return Ok(None);
            }
        }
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
        let piece = self.answer.chunk().await.map_err(|e| Fault::Later {
            e: engine_error(&self.backend.url, &e),
            after: None,
            maybe: true,
        })?;
        match piece {
            Some(piece) => self.buf.extend_from_slice(&piece),
            None => self.ended = true,
        }
        Ok(())
    }
}

/// An RFC 3339 time as seconds since 1970.
fn seconds(time: &str) -> Option<u64> {
    let b = time.as_bytes();
    let n = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    // Days since 1970 in the Gregorian calendar, with years from March on.
    let y = if m <= 2 { y - 1 } else { y };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * ((m + 9) % 12) + 2) / 5 + d - 719_469;
    let mut t = days * 86_400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?;
    let zone = &time[19..];
    let zone = &zone[zone.find(['Z', 'z', '+', '-'])?..];
    if let Some(sign) = zone.strip_prefix(['+', '-']) {
        let (h, m) = sign.split_once(':')?;
        let off = h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60;
        t += if zone.starts_with('+') { -off } else { off };
    }
    u64::try_from(t).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read() {
        for (time, want) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2024-09-24T18:37:24.100435Z", Some(1_727_203_044)),
            ("2024-02-29T23:59:59Z", Some(1_709_251_199)),
            ("2024-03-01T00:00:00Z", Some(1_709_251_200)),
            ("2026-12-23T08:00:00+07:00", Some(1_797_987_600)),
            ("2026-12-22T20:00:00.5-05:00", Some(1_797_987_600)),
            ("2024-09-24", None),
            ("2024-09-24T18:37:24", None),
            ("not a time, but long enough", None),
        ] {
            assert_eq!(seconds(time), want, "{time}");
        }
    }

    #[test]
    fn a_result_says_what_becomes_of_the_job() {
        let read = |result: &str| {
            let line = format!(r#"{{"custom_id":"ab12-7","result":{result}}}"#);
            item(line.as_bytes(), "ab12")
        };
        let errored = |kind: &str| {
            read(&format!(
                r#"{{"type":"errored","error":{{"type":"error","error":{{"type":"{kind}","message":"why"}}}}}}"#
            ))
            .unwrap()
            .unwrap()
            .1
        };
        assert_eq!(
            read(r#"{"type":"succeeded","message":{"id":"m","n":1.50}}"#).unwrap(),
            Some((7, Item::Answered(r#"{"id":"m","n":1.50}"#.into())))
        );
        assert_eq!(
            read(r#"{"type":"expired"}"#).unwrap(),
            Some((7, Item::Expired))
        );
        assert_eq!(
            read(r#"{"type":"canceled"}"#).unwrap(),
            Some((7, Item::Canceled))
        );
        assert!(matches!(errored("invalid_request_error"), Item::Refused(w) if w.contains("why")));
        assert!(matches!(errored("api_error"), Item::Failed(_)));
        assert!(matches!(errored("overloaded_error"), Item::Failed(_)));
        assert!(matches!(errored("not_found_error"), Item::Stop(_)));
        assert!(read(r#"{"type":"new"}"#).is_err());
        for other in ["ab1-7", "ab123-7", "ab12-x", "ab12"] {
            let line = format!(r#"{{"custom_id":"{other}","result":{{"type":"expired"}}}}"#);
            assert_eq!(item(line.as_bytes(), "ab12").unwrap(), None, "{other}");
        }
    }
}
