//! A queue of AI jobs that survives a crash and says what each accepted
//! answer cost: [`Jobs`], with the cargo feature `jobs` (Rust 1.89 or newer).

mod batch;
mod log;

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, PoisonError, Weak};
use std::time::{Duration, Instant};

use giong::sync::{Mutex, Notify, OwnedMutexGuard};
use giong::task::{Cancelled, Scope};
use giong_http::Request;
use giong_json::Value;

use crate::error::{Error, ErrorKind};
use crate::{front, limit, scan, Backend, Gateway, Inner, ModelState};
use log::{unix_now, Log, OpenBatch};

/// The most jobs of one model in flight at once, however many slots its
/// engines have: the connections the gateway opens to one engine.
const MAX_IN_FLIGHT: usize = 4096;
/// How long a run goes on asking a model that gives no answer.
const OUTAGE: Duration = Duration::from_secs(600);
/// The longest pause between two such tries, but for a `retry-after`.
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// After this many failures in a row the fault is taken to be the model's,
/// not the jobs'.
const STREAK: u32 = 8;
/// A job that must be done sooner than this, in seconds, is not batched.
const BATCH_NEEDS: u64 = 2 * 3600;
/// A provider that has no room for a batch of this many bytes has none.
const MIN_BATCH: usize = 64 << 10;

/// The API a [`Job`]'s body is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Api {
    /// OpenAI's Chat Completions, `POST /v1/chat/completions`.
    ChatCompletions,
    /// OpenAI's Responses, `POST /v1/responses`.
    Responses,
    /// Anthropic's Messages, `POST /v1/messages`.
    Messages,
}

impl Api {
    fn name(self) -> &'static str {
        match self {
            Api::ChatCompletions => "chat_completions",
            Api::Responses => "responses",
            Api::Messages => "messages",
        }
    }

    fn from_name(name: &str) -> Option<Api> {
        [Api::ChatCompletions, Api::Responses, Api::Messages]
            .into_iter()
            .find(|a| a.name() == name)
    }

    fn path(self) -> &'static str {
        match self {
            Api::ChatCompletions => "/v1/chat/completions",
            Api::Responses => "/v1/responses",
            Api::Messages => "/v1/messages",
        }
    }

    fn front(self) -> front::Api {
        match self {
            Api::Messages => front::Api::Anthropic,
            Api::ChatCompletions | Api::Responses => front::Api::OpenAi,
        }
    }
}

/// How a job's request reaches its model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Lane {
    /// Through the gateway, as a client's request: the model's queue, its
    /// slots, its engines.
    Realtime,
    /// In a batch, through the provider's own batch API
    /// ([`Backend::batch`](crate::Backend::batch)).
    Batch,
}

impl Lane {
    fn name(self) -> &'static str {
        match self {
            Lane::Realtime => "realtime",
            Lane::Batch => "batch",
        }
    }

    fn from_name(name: &str) -> Option<Lane> {
        [Lane::Realtime, Lane::Batch]
            .into_iter()
            .find(|l| l.name() == name)
    }
}

/// One piece of work for a model, under an ID of its own: a record to
/// classify, a document to extract from, an answer to grade.
///
/// ```
/// use giong_gateway::{Api, Job};
///
/// let job = Job::new(
///     "record-042",
///     "extractor",
///     Api::Messages,
///     r#"{"max_tokens":200,"messages":[{"role":"user","content":"..."}]}"#,
/// )
/// .max_attempts(5);
/// # let _ = job;
/// ```
#[derive(Debug, Clone)]
pub struct Job {
    id: String,
    model: String,
    api: Api,
    body: String,
    max_attempts: u32,
    finish_within: Duration,
    may_store: bool,
}

impl Job {
    /// The job `id`, which `model` (a name or alias of the gateway's) does.
    /// `body` is the request's JSON in `api`, without `"stream": true`; its
    /// `"model"` may be left out.
    ///
    /// The ID stays in the run's folder: no engine is sent it.
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        api: Api,
        body: impl Into<String>,
    ) -> Job {
        Job {
            id: id.into(),
            model: model.into(),
            api,
            body: body.into(),
            max_attempts: 3,
            finish_within: Duration::ZERO,
            may_store: false,
        }
    }

    /// How many times the job is sent at most (default 3; 0 counts as 1):
    /// again after an answer that was not accepted, or a request the engine
    /// failed.
    pub fn max_attempts(mut self, n: u32) -> Job {
        self.max_attempts = n.max(1);
        self
    }

    /// How long the job may take, in whole seconds from when it was first
    /// added with such a time (default zero: it is sent at once, in the
    /// realtime lane). With 2 hours or more left, and
    /// [`provider_may_store`](Self::provider_may_store), it may go in a
    /// batch ([`Lane::Batch`]) for the provider's lower price.
    ///
    /// 30 minutes before the time is up the run cancels a batch that is not
    /// done, takes the answers it has, and sends the rest realtime. It is
    /// an aim, not a promise: a run nobody is running, or a model that is
    /// down, misses it.
    pub fn finish_within(mut self, time: Duration) -> Job {
        self.finish_within = time;
        self
    }

    /// Whether the provider may keep the request and its answer until the
    /// run has the answer and deletes them (default `false`: the job is
    /// never batched). A batch cannot be had without: zero data retention
    /// does not cover it at OpenAI or Anthropic.
    ///
    /// Given again as `false` it holds from then on; a batch already with
    /// the provider is not taken back.
    pub fn provider_may_store(mut self, yes: bool) -> Job {
        self.may_store = yes;
        self
    }

    /// The job as it is kept and sent, with its model's name in the body.
    fn checked(mut self, inner: &Inner) -> Result<Job, Error> {
        let bad = |id: &str, why: String| {
            Err(Error::new(
                ErrorKind::BadRequest,
                format!("job \"{id}\": {why}"),
            ))
        };
        if self.id.is_empty() {
            return bad("", "the ID is empty".into());
        }
        find_model(inner, &self.model)?;
        let scanned = match scan::scan(self.body.as_bytes()) {
            Ok(s) => s,
            Err(e) => return bad(&self.id, format!("{} (at byte {})", e.detail, e.at)),
        };
        if scanned.stream {
            return bad(
                &self.id,
                "\"stream\" is true, and a job's answer is taken whole".into(),
            );
        }
        match scanned.model {
            Some(m) if m == self.model => {}
            Some(m) => {
                return bad(
                    &self.id,
                    format!("its body names the model \"{m}\", not \"{}\"", self.model),
                )
            }
            None => {
                // The scan found an object: its brace comes first.
                let open = self.body.find('{').map_or(0, |i| i + 1);
                let mut name = String::from("\"model\":");
                giong_json::write_str(&mut name, &self.model);
                if !self.body[open..].trim_start().starts_with('}') {
                    name.push(',');
                }
                self.body.insert_str(open, &name);
            }
        }
        if self.body.len() > inner.max_body {
            return bad(
                &self.id,
                format!(
                    "its body has {} bytes, and the gateway takes {} (max_body)",
                    self.body.len(),
                    inner.max_body
                ),
            );
        }
        Ok(self)
    }
}

/// A model's answer to a job, for the closure of [`Jobs::run`] to accept
/// or not.
#[derive(Debug, Clone)]
pub struct Answer {
    id: Arc<str>,
    body: String,
    lane: Lane,
    attempt: u32,
}

impl Answer {
    /// The job's ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The whole answer, as the job's API writes it: JSON with the model's
    /// text inside.
    pub fn body(&self) -> &str {
        &self.body
    }

    /// How the request went.
    pub fn lane(&self) -> Lane {
        self.lane
    }

    /// Which attempt this is, from 1.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }
}

/// Tokens as they are charged: each is in one of the four counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Tokens {
    /// Prompt tokens that touched no cache.
    pub input: u64,
    /// Prompt tokens written to the provider's prompt cache.
    pub cache_write: u64,
    /// Prompt tokens read from it.
    pub cache_read: u64,
    /// The answer's tokens.
    pub output: u64,
}

impl Tokens {
    fn add(&mut self, t: Tokens) {
        self.input += t.input;
        self.cache_write += t.cache_write;
        self.cache_read += t.cache_read;
        self.output += t.output;
    }

    /// The same tokens, had there been no cache.
    fn uncached(&self) -> Tokens {
        Tokens {
            input: self.input + self.cache_write + self.cache_read,
            output: self.output,
            ..Tokens::default()
        }
    }

    /// From the `usage` of an answer in either API. OpenAI's prompt count
    /// includes what the cache was read and written for; Anthropic's does
    /// not.
    fn of(answer: &str) -> Option<Tokens> {
        let answer = giong_json::parse(answer).ok()?;
        let u = answer.get("usage")?;
        let n = |path: &str| u.pointer(path).and_then(Value::as_u64);
        let openai = |prompt: u64, details: &str| {
            let read = n(&format!("{details}/cached_tokens")).unwrap_or(0);
            let write = n(&format!("{details}/cache_write_tokens")).unwrap_or(0);
            (
                prompt.saturating_sub(read).saturating_sub(write),
                write,
                read,
            )
        };
        let (input, cache_write, cache_read) = if let Some(p) = n("/prompt_tokens") {
            openai(p, "/prompt_tokens_details")
        } else if u.get("input_tokens_details").is_some() {
            openai(n("/input_tokens")?, "/input_tokens_details")
        } else {
            (
                n("/input_tokens")?,
                n("/cache_creation_input_tokens").unwrap_or(0),
                n("/cache_read_input_tokens").unwrap_or(0),
            )
        };
        Some(Tokens {
            input,
            cache_write,
            cache_read,
            output: n("/completion_tokens").or_else(|| n("/output_tokens"))?,
        })
    }
}

/// What a model's tokens cost, for [`Report::cost`]: given by you, since
/// prices change ([`Model::price`](crate::Model::price)). In US dollars, or
/// any one currency.
///
/// ```
/// use giong_gateway::Price;
///
/// // 4 dollars a million prompt tokens and 20 a million of the answers;
/// // 5 to write a million to the prompt cache, 0.20 to read them.
/// let price = Price::per_mtok(4.0, 20.0).cache(5.0, 0.2);
/// # let _ = price;
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    input: f64,
    cache_write: f64,
    cache_read: f64,
    output: f64,
    batch_factor: f64,
}

impl Price {
    /// The price of a million prompt tokens and of a million tokens of the
    /// answers.
    pub fn per_mtok(input: f64, output: f64) -> Price {
        Price {
            input,
            cache_write: input,
            cache_read: input,
            output,
            batch_factor: 0.5,
        }
    }

    /// The price of a million prompt tokens written to the provider's
    /// prompt cache, and of a million read from it. Without it both cost
    /// what other prompt tokens do.
    pub fn cache(mut self, write: f64, read: f64) -> Price {
        self.cache_write = write;
        self.cache_read = read;
        self
    }

    /// What tokens cost in a batch, as a part of what they cost otherwise
    /// (default 0.5: half, at OpenAI and Anthropic).
    pub fn batch_factor(mut self, factor: f64) -> Price {
        self.batch_factor = factor;
        self
    }

    /// Whether every price is one: finite, and 0 or more.
    pub(crate) fn is_valid(&self) -> bool {
        [
            self.input,
            self.cache_write,
            self.cache_read,
            self.output,
            self.batch_factor,
        ]
        .iter()
        .all(|p| p.is_finite() && *p >= 0.0)
    }

    fn of(&self, lane: Lane, t: &Tokens) -> f64 {
        let factor = match lane {
            Lane::Realtime => 1.0,
            Lane::Batch => self.batch_factor,
        };
        factor
            * (t.input as f64 * self.input
                + t.cache_write as f64 * self.cache_write
                + t.cache_read as f64 * self.cache_read
                + t.output as f64 * self.output)
            / 1e6
    }

    /// Whether a prompt read from the cache costs less than one in a batch
    /// that is not.
    fn cache_can_win(&self) -> bool {
        self.cache_read < self.batch_factor * self.input
    }

    /// Whether requests that cost `t` realtime, some of it read from the
    /// prompt cache, cost less than they would in a batch that reads
    /// nothing from it.
    fn realtime_is_cheaper(&self, t: &Tokens) -> bool {
        self.of(Lane::Realtime, t) < self.of(Lane::Batch, &t.uncached())
    }

    /// What `t` cost in `lane`, as a part of what they cost realtime and
    /// without a cache: this compares lanes that had different jobs.
    fn part(&self, lane: Lane, t: &Tokens) -> f64 {
        self.of(lane, t) / self.of(Lane::Realtime, &t.uncached())
    }
}

/// How far a run is and what it cost, from [`Jobs::run`] and
/// [`Jobs::report`]. It covers the whole run, also what was done before
/// the folder was last opened.
#[derive(Debug, Clone)]
pub struct Report {
    accepted: usize,
    waiting: usize,
    gave_up: Vec<(String, String)>,
    tokens: Vec<(Lane, Tokens)>,
    cost: Option<f64>,
}

impl Report {
    /// Jobs with an accepted answer.
    pub fn accepted(&self) -> usize {
        self.accepted
    }

    /// Jobs still to be done.
    pub fn waiting(&self) -> usize {
        self.waiting
    }

    /// The jobs that will not be sent again, each ID with the reason of its
    /// last attempt: their attempts are used up, or the engine refused the
    /// request as wrong.
    pub fn gave_up(&self) -> &[(String, String)] {
        &self.gave_up
    }

    /// The tokens of every answer that came by `lane`, accepted or not, as
    /// the engines counted them.
    pub fn tokens(&self, lane: Lane) -> Tokens {
        self.tokens
            .iter()
            .find(|(l, _)| *l == lane)
            .map_or_else(Tokens::default, |(_, t)| *t)
    }

    /// What those tokens cost at the models' prices
    /// ([`Model::price`](crate::Model::price)), those of a batch times the
    /// [`batch_factor`](Price::batch_factor). `None` when it is not
    /// known: a model that answered has no price, or an answer had no
    /// `usage`.
    ///
    /// A request cut off before its answer was recorded is not in it, though
    /// the provider may charge for it: at most one for each slot of the
    /// model's engines whenever the process dies or [`Jobs::run`] is
    /// dropped, any that ran into the gateway's timeout, and any answer the
    /// gateway could not translate.
    /// A batch loses none: its answers wait at the provider.
    pub fn cost(&self) -> Option<f64> {
        self.cost
    }

    /// [`cost`](Self::cost) over [`accepted`](Self::accepted): what one
    /// usable answer cost, with the attempts that came to nothing. `None`
    /// when the cost is not known or nothing was accepted.
    pub fn cost_per_accepted(&self) -> Option<f64> {
        (self.accepted > 0)
            .then(|| self.cost.map(|c| c / self.accepted as f64))
            .flatten()
    }
}

/// A run of AI jobs in a folder: add them, [`run`](Self::run) them, and
/// open the folder again after a crash to do only what is left.
///
/// ```no_run
/// # async fn example(gateway: giong_gateway::Gateway, records: Vec<(String, String)>)
/// # -> Result<(), giong_gateway::Error> {
/// use giong_gateway::{Api, Job, Jobs};
///
/// let jobs = Jobs::open(gateway, "runs/2026-12-23")?;
/// for (id, body) in records {
///     jobs.add(Job::new(id, "extractor", Api::Messages, body)).await?;
/// }
/// let report = jobs
///     .run(|answer| match giong_json::parse(answer.body()) {
///         // Whatever makes an answer usable: checked here, once.
///         Ok(v) if v["stop_reason"] == "end_turn" => Ok(()),
///         Ok(v) => Err(format!("stopped for {}", v["stop_reason"])),
///         Err(e) => Err(e.to_string()),
///     })
///     .await?;
/// println!("{} done, {:?} dollars each", report.accepted(), report.cost_per_accepted());
/// # Ok(())
/// # }
/// ```
///
/// ## The folder
///
/// `jobs.jsonl` in it has one JSON object a line, each with an `event` and
/// the job's `id`: the job (`added`), every answer with its tokens
/// (`answered`), what your closure said of it (`accepted`, `rejected` with
/// the `why`), and attempts without an answer (`failed`, and `refused` for
/// a request the engine calls wrong). A batch has lines under a random `tag`
/// of its own (`submitting`, `submitted`, `ended`, `deleted`). Requests and answers are in it as
/// they were sent and received; on Unix the files are made for their user
/// only. An answer is on the disk before your closure sees it, and what
/// the closure said before the next step. One `Jobs` has a folder open at
/// a time.
///
/// ## What is sent again
///
/// An accepted job never is. An answer that was not accepted, or a request
/// the engine failed, uses up one of the job's
/// [attempts](Job::max_attempts). A full queue, a rate limit, an overloaded
/// or unreachable model does not: the run waits, up to a minute between
/// tries (or as long as a `retry-after` says), and ends with that error
/// when the model gave no answer for 10 minutes; the jobs left are still
/// waiting. When the process dies, the requests in flight are sent again by
/// the next run: at most as many as the model's engines have slots.
///
/// ## Batches
///
/// A job goes in a batch when all of these hold, else in the realtime lane:
/// it [may be stored](Job::provider_may_store) by the provider; it has 2
/// hours or more [left](Job::finish_within); a backend of its model has
/// [`Backend::batch`](crate::Backend::batch) and the job is in that
/// provider's own API; and the realtime lane is not cheaper. It can be when
/// jobs share a long start and the provider's prompt cache is in use (at
/// OpenAI always; at Anthropic when the jobs have a `cache_control`, or the
/// backend has [`cache_hints`](crate::Backend::cache_hints)). Of 40 such jobs or more
/// of a model with a [`price`](crate::Model::price), the first four are
/// sent realtime, one after the other. When the last two cost less than in
/// a batch that reads nothing from the cache, a quarter of the others (16 to
/// 1,000) goes in a first batch, to see what a batch does read, and the rest
/// waits for it and takes the lane that cost less. A job that comes to have
/// less than 2 hours left meanwhile goes realtime.
///
/// `run` then waits for the batches, asking after them every minute at
/// most. Dropped or killed meanwhile, the batches go on at the provider and
/// the next run takes their answers up; none is submitted twice, also when
/// the process dies while it submits one: the next run looks for that batch
/// among those of the account. OpenAI shows the tag there; Anthropic tells
/// whose a batch is only in its results, so that run waits for each batch that could be the lost one to
/// end (when a job is due before, it goes realtime, and may be paid for
/// twice). The provider is sent the tag and a number for each job, never its
/// ID. Once every answer of a batch is recorded it is deleted there (at
/// OpenAI its files: the batch's own entry, with the tag and the counts,
/// cannot be). A
/// batch does not pass the gateway's queue, limits, metrics and receipts.
///
/// ## The realtime lane
///
/// These jobs go through the gateway like its clients' requests: the
/// model's queue, limits, metrics and receipts apply. In a
/// [rate limit](crate::Model::rate_limit) and in a queue
/// [fair between keys](crate::QueueOrder::FairByKey) they count as a client
/// of their own, so they use up no key's share.
pub struct Jobs {
    gateway: Gateway,
    log: Arc<Log>,
    /// One run at a time. A run that is dropped goes on until its last
    /// write to the log is done.
    running: Arc<Mutex<()>>,
    /// The run under way: each of its writes holds it.
    run: std::sync::Mutex<Weak<OwnedMutexGuard<()>>>,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jobs")
            .field("gateway", &self.gateway)
            .field("report", &self.report())
            .finish()
    }
}

impl Jobs {
    /// Opens the run in the folder `dir`, or begins one there (the folder
    /// is made when it is missing). Reads the whole log, and blocks while it
    /// does.
    ///
    /// # Errors
    ///
    /// `GIONG-E4423` when the folder cannot be made, read or written, is
    /// open already, or its `jobs.jsonl` is not one this version reads.
    pub fn open(gateway: Gateway, dir: impl AsRef<Path>) -> Result<Jobs, Error> {
        Ok(Jobs {
            gateway,
            log: Arc::new(Log::open(dir.as_ref())?),
            running: Arc::default(),
            run: std::sync::Mutex::default(),
        })
    }

    /// Adds `job` to the run; [`run`](Self::run) sends it. A job already in
    /// the run with the same model, API and body stays as it is, so a
    /// program started again can add all its jobs again; only a new
    /// [`max_attempts`](Job::max_attempts),
    /// [`finish_within`](Job::finish_within) or
    /// [`provider_may_store`](Job::provider_may_store) takes the old one's
    /// place.
    ///
    /// Cancel safe: dropped, the job is in the run or it is not, and it can
    /// be added again.
    ///
    /// # Errors
    ///
    /// `GIONG-E4424` when the run has a job with this ID and another model,
    /// API or body. `GIONG-E4408` when the body is not a JSON object, names
    /// another model, asks for a stream, or is larger than the gateway
    /// takes, or the ID is empty; `GIONG-E4401` when the gateway does not
    /// serve the model; `GIONG-E4423` when the log cannot be written.
    pub async fn add(&self, job: Job) -> Result<(), Error> {
        let job = job.checked(&self.gateway.inner)?;
        self.on_disk(move |log| log.add(&job)).await
    }

    /// Sends every waiting job, in batches or as many at once as its model's
    /// engines have slots ([which](Self#batches)), and gives each answer to `accept`: `Ok` ends the job, `Err`
    /// says why the answer will not do, and the job is sent again while it
    /// has attempts left. Returns when no job is waiting.
    ///
    /// `accept` runs on this task, between requests: keep it short. It sees
    /// an answer a second time only when the process died before what it
    /// said was recorded.
    ///
    /// Cancel safe: dropped, the requests in flight are cut off, and the
    /// next `run` sends those jobs again; batches go on at the provider,
    /// and the next `run` takes them up.
    ///
    /// # Errors
    ///
    /// The jobs not done are still waiting after each of these.
    /// `GIONG-E4419` when an engine refuses the backend's key; `GIONG-E4410`
    /// when it answers with another status that is not about one job (`402`,
    /// `403`, `404`); `GIONG-E4425` when a provider refuses a whole batch;
    /// `GIONG-E4400` when a batch is at a URL that no backend of its model
    /// has any more; `GIONG-E4401` when the gateway does not serve the
    /// model of a waiting job; the last error of a model that gave no answer
    /// for 10 minutes; `GIONG-E4423` when the log cannot be written; and
    /// `GIONG-E4410` when a capability grant around the run keeps it from the
    /// engine (`giong::grant::is_refusal`).
    ///
    /// When a provider answers for some batches of a model and not for
    /// another, or no longer has that one (`404`: deleted there, or sent
    /// with the key of another workspace), the run does the rest of the
    /// batches first and ends with the error then. The jobs in it wait for it
    /// until 30 minutes before their time is up; added again with a shorter
    /// [`finish_within`](Job::finish_within), they are sent again.
    pub async fn run<F>(&self, accept: F) -> Result<Report, Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let one = Arc::new(self.running.clone().lock_owned().await);
        *self.run.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&one);
        self.on_disk(|log| log.sync()).await?;
        // Answers a process that died had paid for and not judged.
        let unjudged = self.log.state().unjudged();
        for u in unjudged {
            let at = u.at;
            let answer = Answer {
                body: self.on_disk(move |log| log.body(at)).await?,
                id: u.id,
                lane: u.lane,
                attempt: u.attempt,
            };
            self.judge(&[answer], &accept).await?;
        }
        let inner = &*self.gateway.inner;
        let halt = Halt::default();
        let lines = self.lines(inner)?;
        let scope: Scope<'_, Stop> = Scope::typed(None);
        for line in &lines {
            if line.batching.get() {
                drop(scope.spawn(async {
                    if let Err(e) = self.batches(inner, line, &halt, &accept).await {
                        halt.stop(e);
                    }
                    line.batching.set(false);
                    halt.changed.notify_waiters();
                    Ok(())
                }));
            }
            for _ in 0..line.width() {
                drop(scope.spawn(async {
                    if let Err(e) = self.work(inner, line, &halt, &accept).await {
                        halt.stop(e);
                    }
                    Ok(())
                }));
            }
        }
        let done = scope.run(async { Ok(()) }).await;
        drop(scope);
        match (halt.error.into_inner(), done) {
            (Some(e), _) | (None, Err(Stop(e))) => Err(e),
            (None, Ok(())) => Ok(self.report()),
        }
    }

    /// How far the run is, and what it cost.
    pub fn report(&self) -> Report {
        let state = self.log.state();
        let (accepted, waiting, gave_up) = state.tally();
        let mut tokens: Vec<(Lane, Tokens)> = Vec::new();
        let mut cost = (state.unmetered() == 0).then_some(0.0);
        for (model, lane, t) in state.spent() {
            match tokens.iter_mut().find(|(l, _)| l == lane) {
                Some((_, sum)) => sum.add(*t),
                None => tokens.push((*lane, *t)),
            }
            let price = self.gateway.inner.model(model).and_then(|m| m.price);
            cost = cost.zip(price).map(|(c, p)| c + p.of(*lane, t));
        }
        Report {
            accepted,
            waiting,
            gave_up,
            tokens,
            cost,
        }
    }

    /// Runs `f` on the log on a thread that may block.
    async fn on_disk<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Log) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let log = self.log.clone();
        let run = {
            let run = self.run.lock().unwrap_or_else(PoisonError::into_inner);
            run.upgrade()
        };
        let work = move || {
            let _until_done = run;
            f(&log)
        };
        match giong::spawn_blocking(work).await {
            Ok(done) => done,
            Err(giong::JoinError::Panic(p)) => std::panic::resume_unwind(p),
            Err(_) => Err(Error::new(
                ErrorKind::JobLogUnavailable,
                "the runtime shut down before the log was written",
            )),
        }
    }

    /// The jobs to send, by model.
    fn lines<'a>(&self, inner: &'a Inner) -> Result<Vec<Line<'a>>, Error> {
        let now = Instant::now();
        let mut lines: Vec<Line<'a>> = Vec::new();
        // Jobs of one model most often come one after the other.
        let mut last: Option<(&str, usize)> = None;
        let state = self.log.state();
        for (job, name) in state.to_send() {
            let at = match last {
                Some((n, at)) if n == name => at,
                _ => {
                    let model = find_model(inner, name)?;
                    match lines.iter().position(|l| std::ptr::eq(l.model, model)) {
                        Some(at) => at,
                        None => {
                            lines.push(Line::new(model));
                            lines.len() - 1
                        }
                    }
                }
            };
            last = Some((name, at));
            let line = &mut lines[at];
            match line.lane(&state, job) {
                Lane::Realtime => line.queue.get_mut().push_back((job, now)),
                Lane::Batch => line.to_batch.get_mut().push(job),
            }
        }
        for open in state.open_batches() {
            let model = match find_model(inner, &open.model) {
                Ok(model) => model,
                // Only its deletion is left, and no one to ask for it.
                Err(_) if open.ended => continue,
                Err(e) => return Err(e),
            };
            let at = match lines.iter().position(|l| std::ptr::eq(l.model, model)) {
                Some(at) => at,
                None => {
                    lines.push(Line::new(model));
                    lines.len() - 1
                }
            };
            lines[at].open.get_mut().push(open);
        }
        for line in &mut lines {
            let idle = line.to_batch.get_mut().is_empty() && line.open.get_mut().is_empty();
            line.batching.set(!idle);
        }
        Ok(lines)
    }

    /// Takes jobs of `line` one after the other, until none is waiting or
    /// the run stops.
    async fn work<F>(
        &self,
        inner: &Inner,
        line: &Line<'_>,
        halt: &Halt,
        accept: &F,
    ) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        while let Some(job) = line.next(halt).await {
            self.one(inner, line, job, accept).await?;
        }
        Ok(())
    }

    /// Sends `job` realtime, and sees to its answer; if it is to be sent
    /// again, it is back in `line`'s queue then.
    async fn one<F>(
        &self,
        inner: &Inner,
        line: &Line<'_>,
        job: usize,
        accept: &F,
    ) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let order = self.log.state().order(job);
        let at = order.added;
        let body = self.on_disk(move |log| log.body(at)).await?;
        let started = Instant::now();
        let sent = send(inner, order.api, &body).await;
        let (id, attempt) = (order.id, order.attempt);
        match sent {
            Sent::Answered(body) => {
                line.pause.borrow_mut().answered();
                let answer = Answer {
                    id,
                    body,
                    lane: Lane::Realtime,
                    attempt,
                };
                self.settle(vec![answer], accept).await?;
                self.again(line, job, Instant::now());
            }
            Sent::Refused(why) => {
                self.on_disk(move |log| {
                    log.failed(&id, attempt, why, true)?;
                    log.sync()
                })
                .await?;
            }
            Sent::Failed(e) if line.is_job_s_fault(job) => {
                let why = e.to_string();
                self.on_disk(move |log| {
                    log.failed(&id, attempt, why, false)?;
                    log.sync()
                })
                .await?;
                self.again(line, job, Instant::now() + backoff(attempt));
            }
            Sent::Failed(e) => line.later(job, started, None, e)?,
            Sent::Later(e, after) => line.later(job, started, after, e)?,
            Sent::Stop(e) => return Err(e),
        }
        Ok(())
    }

    /// Records `answers`, asks `accept` about each, and records what it
    /// says.
    async fn settle<F>(&self, answers: Vec<Answer>, accept: &F) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let answers = self
            .on_disk(move |log| {
                for a in &answers {
                    log.answered(&a.id, a.attempt, a.lane, Tokens::of(&a.body), &a.body)?;
                }
                log.sync()?;
                Ok(answers)
            })
            .await?;
        self.judge(&answers, accept).await
    }

    /// Puts `job` back in `line`, not to be sent before `at`, if it has
    /// attempts left and no accepted answer.
    fn again(&self, line: &Line<'_>, job: usize, at: Instant) {
        if self.log.state().is_to_send(job) {
            line.queue.borrow_mut().push_back((job, at));
        }
    }

    /// Asks `accept` about answers that are on the disk, and records what
    /// it says.
    async fn judge<F>(&self, answers: &[Answer], accept: &F) -> Result<(), Error>
    where
        F: Fn(&Answer) -> Result<(), String>,
    {
        let said: Vec<_> = answers.iter().map(|a| (a.id.clone(), accept(a))).collect();
        self.on_disk(move |log| {
            for (id, said) in said {
                log.judged(&id, said)?;
            }
            log.sync()
        })
        .await
    }
}

fn find_model<'a>(inner: &'a Inner, name: &str) -> Result<&'a ModelState, Error> {
    inner.model(name).ok_or_else(|| {
        Error::new(
            ErrorKind::UnknownModel,
            format!("no model \"{name}\" (served: {})", inner.names().join(", ")),
        )
    })
}

/// The wait before a job is sent again after its attempt `n` failed: 1 s,
/// then twice as long each time, up to a minute.
fn backoff(n: u32) -> Duration {
    Duration::from_secs(1 << (n.clamp(1, 7) - 1)).min(MAX_PAUSE)
}

/// What ends the scope of a run. Its children never fail, and it has no
/// deadline, so nothing makes one.
struct Stop(Error);

impl From<Cancelled> for Stop {
    fn from(c: Cancelled) -> Stop {
        Stop(Error::new(ErrorKind::EngineFailed, c.to_string()))
    }
}

/// Why a run ends early: requests in flight are paid for, so they are
/// waited for, and no other is sent.
#[derive(Default)]
struct Halt {
    error: RefCell<Option<Error>>,
    changed: Notify,
}

impl Halt {
    fn stop(&self, e: Error) {
        self.error.borrow_mut().get_or_insert(e);
        self.changed.notify_waiters();
    }

    fn stopped(&self) -> bool {
        self.error.borrow().is_some()
    }
}

/// One model's jobs in a run.
struct Line<'a> {
    model: &'a ModelState,
    /// Jobs for the next batch.
    to_batch: RefCell<Vec<usize>>,
    /// The most bytes of jobs in one, and how many the last one had.
    batch_bytes: Cell<usize>,
    last_batch: Cell<usize>,
    /// Batches of an earlier run that this one takes up.
    open: RefCell<Vec<OpenBatch>>,
    /// Whether the batches are still at work: they may give the queue more.
    batching: Cell<bool>,
    /// Whether the realtime lane was found the cheaper one.
    realtime_is_cheaper: Cell<bool>,
    /// The batch that shows it.
    sample: Cell<batch::Sample>,
    /// No job in `to_batch` is due before this, in seconds since 1970.
    nearest: Cell<u64>,
    /// Jobs to send, each not before its time.
    queue: RefCell<VecDeque<(usize, Instant)>>,
    pause: RefCell<Pause>,
    /// Jobs whose request failed in this run.
    failed: RefCell<HashSet<usize>>,
}

impl<'a> Line<'a> {
    fn new(model: &'a ModelState) -> Line<'a> {
        Line {
            model,
            to_batch: RefCell::default(),
            batch_bytes: Cell::new(batch::MAX_BYTES),
            last_batch: Cell::new(0),
            open: RefCell::default(),
            batching: Cell::new(false),
            realtime_is_cheaper: Cell::new(false),
            sample: Cell::default(),
            nearest: Cell::new(0),
            queue: RefCell::default(),
            pause: RefCell::default(),
            failed: RefCell::default(),
        }
    }

    /// The backend whose provider takes batches of jobs in `api`, if one
    /// does that the run's own capability grants let it ask.
    fn batch_backend(&self, api: Api) -> Option<&'a Backend> {
        let backends = self.model.backends.iter();
        backends
            .filter(|b| b.batch && batch::takes(b.engine, api))
            .find(|b| crate::launch::may_ask(&b.url))
    }

    /// Makes the batches half as large as the last one; `false` when that is
    /// of no more use.
    fn halve_batches(&self) -> bool {
        let half = self.batch_bytes.get().min(self.last_batch.get()) / 2;
        self.batch_bytes.set(half);
        half >= MIN_BATCH
    }

    /// The lane `job` takes now.
    fn lane(&self, state: &log::State, job: usize) -> Lane {
        let terms = state.terms(job);
        let soon = unix_now() + BATCH_NEEDS;
        let batched = terms.may_store
            && terms.deadline().is_some_and(|d| d >= soon)
            && self.batch_backend(state.order(job).api).is_some()
            && !self.realtime_is_cheaper.get();
        if batched {
            Lane::Batch
        } else {
            Lane::Realtime
        }
    }

    /// How many jobs are in flight at once.
    fn width(&self) -> usize {
        let open = self.open.borrow();
        let jobs = self.queue.borrow().len()
            + self.to_batch.borrow().len()
            + open.iter().map(|b| b.jobs.len()).sum::<usize>();
        // Of the engines that the run's own capability grants let it ask. If
        // that is none, one job finds out.
        let backends = self.model.backends.iter();
        let slots = backends
            .filter(|b| crate::launch::may_ask(&b.url))
            .map(|b| b.slots as usize);
        slots
            .fold(0, usize::saturating_add)
            .max(1)
            .min(jobs)
            .min(MAX_IN_FLIGHT)
    }

    /// The next job to send, once its time and the model's pause are over;
    /// `None` when none is left or the run stops.
    async fn next(&self, halt: &Halt) -> Option<usize> {
        loop {
            if halt.stopped() {
                return None;
            }
            let now = Instant::now();
            let until = {
                let mut queue = self.queue.borrow_mut();
                let pause = self.pause.borrow().until.filter(|&t| t > now);
                match (pause, queue.iter().position(|&(_, at)| at <= now)) {
                    (None, Some(i)) => return queue.remove(i).map(|(job, _)| job),
                    (Some(t), _) if !queue.is_empty() => t,
                    _ => match queue.iter().map(|&(_, at)| at).min() {
                        Some(at) => at,
                        None if self.batching.get() => now + MAX_PAUSE,
                        None => return None,
                    },
                }
            };
            let wait = until.saturating_duration_since(now);
            let _ = giong::time::timeout(wait, halt.changed.notified()).await;
        }
    }

    /// Whether the failure of `job`'s request counts as one of its
    /// attempts. It does, unless the model fails everything: after
    /// [`STREAK`] failures in a row, a job that has not failed yet is tried
    /// first.
    fn is_job_s_fault(&self, job: usize) -> bool {
        let mut pause = self.pause.borrow_mut();
        pause.streak += 1;
        let mut failed = self.failed.borrow_mut();
        failed.insert(job);
        pause.streak <= STREAK
            || self
                .queue
                .borrow()
                .iter()
                .all(|(other, _)| failed.contains(other))
    }

    /// The model cannot take `job` now: it waits, and so do the others.
    /// The error, when the model has been so for too long.
    fn later(
        &self,
        job: usize,
        started: Instant,
        after: Option<Duration>,
        e: Error,
    ) -> Result<(), Error> {
        let now = Instant::now();
        self.queue.borrow_mut().push_back((job, now));
        if self.pause.borrow_mut().hit(started, now, after) {
            Ok(())
        } else {
            Err(e)
        }
    }
}

/// How long a model that gives no answers is left alone.
#[derive(Debug, Default)]
struct Pause {
    /// No request before this.
    until: Option<Instant>,
    /// When `until` was last put off.
    set: Option<Instant>,
    /// How often in a row.
    step: u32,
    /// When the model first gave no answer.
    since: Option<Instant>,
    /// Failed requests in a row.
    streak: u32,
}

impl Pause {
    fn answered(&mut self) {
        *self = Pause::default();
    }

    fn is_over(&self) -> bool {
        self.until.map_or(true, |t| t <= Instant::now())
    }

    /// A request sent at `started` came back at `now` with word that the
    /// model cannot take it, `after` the time to wait if it said one.
    /// `false` when the run should stop asking.
    fn hit(&mut self, started: Instant, now: Instant, after: Option<Duration>) -> bool {
        let since = *self.since.get_or_insert(now);
        let after = after.unwrap_or_default();
        if now.saturating_duration_since(since) >= OUTAGE || after > OUTAGE {
            return false;
        }
        // Requests that were in flight together are one sign, not many.
        let mut wait = after;
        if self.set.map_or(true, |set| started >= set) {
            self.step += 1;
            self.set = Some(now);
            wait = wait.max(backoff(self.step));
        }
        self.until = self.until.max(Some(now + wait));
        true
    }
}

/// What came of a job's request.
#[derive(Debug)]
enum Sent {
    /// The whole answer.
    Answered(String),
    /// The engine will not take it however often it is sent.
    Refused(String),
    /// The engine failed it; another try may do.
    Failed(Error),
    /// No engine can take it now; how long to wait, if that was said.
    Later(Error, Option<Duration>),
    /// No request of the run can do better.
    Stop(Error),
}

/// Sends a job's request through the gateway and waits for its answer.
fn send<'a>(inner: &'a Inner, api: Api, body: &'a str) -> impl Future<Output = Sent> + 'a {
    // Boxed: a run holds one for each slot, and it is large.
    Box::pin(async move {
        let mut raw = format!(
            "POST {} HTTP/1.1\r\nhost: jobs\r\ncontent-type: application/json\r\n\
             content-length: {}\r\n\r\n",
            api.path(),
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body.as_bytes());
        let req = match Request::from_bytes(&raw) {
            Ok(req) => req,
            Err(status) => return Sent::Refused(format!("not a request ({status})")),
        };
        drop(raw);
        let started = Instant::now();
        let place = limit::jobs_place(inner.keys.len());
        match front::forward(inner, api.front(), api.path(), &req, place, started, true).await {
            Ok(mut resp) => {
                let after = resp.get_header("retry-after").and_then(|v| v.parse().ok());
                let status = resp.status();
                sort_answer(status, after, resp.take_body())
            }
            Err(e) => {
                inner.metrics.error(&e);
                sort_error(e)
            }
        }
    })
}

/// An engine's answer: the job's, or a status that says who is at fault.
fn sort_answer(status: u16, after: Option<u64>, body: giong_http::Body) -> Sent {
    let failed = |what: &str| {
        Error::new(
            ErrorKind::EngineFailed,
            format!("the engine answered {status}{what}"),
        )
    };
    if body.is_stream() {
        return Sent::Failed(failed(" with a stream"));
    }
    let bytes = match body {
        giong_http::Body::Owned(bytes) => bytes,
        other => other.as_bytes().to_vec(),
    };
    if (200..300).contains(&status) {
        return match String::from_utf8(bytes) {
            Ok(body) => Sent::Answered(body),
            Err(_) => Sent::Failed(failed(" with bytes that are not UTF-8")),
        };
    }
    if status == 401 {
        // Its text can have a part of the key in it.
        return Sent::Stop(Error::new(
            ErrorKind::UpstreamKeyRefused,
            "the engine answered 401 to the backend's key",
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let short: String = text.trim().chars().take(400).collect();
    let e = failed(&format!(": {short}"));
    match status {
        400 | 413 | 422 => Sent::Refused(format!("the engine answered {status}: {short}")),
        429 | 503 | 529 => Sent::Later(e, after.map(Duration::from_secs)),
        408 | 409 | 500..=599 => Sent::Failed(e),
        _ => Sent::Stop(e),
    }
}

/// The gateway's own word on a request that got no answer.
fn sort_error(e: Error) -> Sent {
    let after = e
        .retry_after_secs()
        .map(|s| Duration::from_secs(u64::from(s)));
    match e.kind() {
        // Capability grants keep the run from every engine of the model, or
        // the gateway from starting any, and refuse the next try as well.
        _ if giong::grant::is_refusal(&e) => Sent::Stop(e),
        ErrorKind::BadRequest | ErrorKind::Untranslatable => Sent::Refused(e.to_string()),
        ErrorKind::EngineFailed | ErrorKind::EngineTimeout | ErrorKind::StreamBroken => {
            Sent::Failed(e)
        }
        ErrorKind::NoHealthyEngine
        | ErrorKind::QueueFull
        | ErrorKind::QueueTimeout
        | ErrorKind::RateLimited
        | ErrorKind::TokenRateLimited
        | ErrorKind::EngineLaunchFailed
        | ErrorKind::EngineNotReady => Sent::Later(e, after),
        _ => Sent::Stop(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_split_the_same_from_every_api() {
        let t = |input, cache_write, cache_read, output| Tokens {
            input,
            cache_write,
            cache_read,
            output,
        };
        for (answer, want) in [
            (
                r#"{"usage":{"input_tokens":5,"cache_creation_input_tokens":7,"cache_read_input_tokens":11,"output_tokens":13}}"#,
                Some(t(5, 7, 11, 13)),
            ),
            (
                r#"{"usage":{"input_tokens":5,"output_tokens":13}}"#,
                Some(t(5, 0, 0, 13)),
            ),
            (
                r#"{"usage":{"prompt_tokens":23,"prompt_tokens_details":{"cached_tokens":11,"cache_write_tokens":7},"completion_tokens":13}}"#,
                Some(t(5, 7, 11, 13)),
            ),
            (
                r#"{"usage":{"prompt_tokens":5,"completion_tokens":13}}"#,
                Some(t(5, 0, 0, 13)),
            ),
            (
                r#"{"usage":{"input_tokens":23,"input_tokens_details":{"cached_tokens":11,"cache_write_tokens":7},"output_tokens":13}}"#,
                Some(t(5, 7, 11, 13)),
            ),
            (r#"{"usage":{"input_tokens":5}}"#, None),
            (r#"{"usage":null}"#, None),
            ("not JSON", None),
        ] {
            assert_eq!(Tokens::of(answer), want, "{answer}");
        }
        let price = Price::per_mtok(4.0, 20.0).cache(5.0, 0.2);
        let mtok = t(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        assert!((price.of(Lane::Realtime, &mtok) - 29.2).abs() < 1e-9);
        assert!((Price::per_mtok(4.0, 20.0).of(Lane::Realtime, &mtok) - 32.0).abs() < 1e-9);
    }

    #[test]
    fn a_pause_doubles_and_ends_after_ten_minutes() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut p = Pause::default();
        // Three requests that were in flight together: one sign.
        for _ in 0..3 {
            assert!(p.hit(t0, t0 + s(1), None));
        }
        assert_eq!(p.until, Some(t0 + s(2)));
        assert!(p.hit(t0 + s(2), t0 + s(3), None));
        assert_eq!(p.until, Some(t0 + s(5)));
        // The engine's own word is kept to when it is longer.
        assert!(p.hit(t0 + s(5), t0 + s(5), Some(s(90))));
        assert_eq!(p.until, Some(t0 + s(95)));
        assert!(p.hit(t0 + s(95), t0 + s(600), None), "599 s without");
        assert!(!p.hit(t0 + s(95), t0 + s(601), None), "600 s without");
        // An answer in between, and it begins anew.
        p.answered();
        assert!(p.hit(t0 + s(700), t0 + s(700), None));
        assert_eq!(p.until, Some(t0 + s(701)));
        assert!(!p.hit(t0 + s(701), t0 + s(701), Some(s(601))), "too long");
        assert_eq!(backoff(1), s(1));
        assert_eq!(backoff(6), s(32));
        assert_eq!(backoff(u32::MAX), s(60));
    }

    #[test]
    fn a_failing_model_does_not_use_up_the_attempts_of_every_job() {
        let gateway = Gateway::builder()
            .model(crate::Model::new("m").backend(crate::Backend::url("http://127.0.0.1:9")))
            .build()
            .unwrap();
        let line = Line::new(&gateway.inner.models[0]);
        let now = Instant::now();
        for job in 0..100 {
            line.queue.borrow_mut().push_back((job, now));
        }
        let held = (0..100)
            .filter(|_| {
                let (job, _) = line.queue.borrow_mut().pop_front().unwrap();
                let held = line.is_job_s_fault(job);
                line.queue.borrow_mut().push_back((job, now));
                held
            })
            .count();
        // The first ones, and the last: by then no job is left to try.
        assert_eq!(held, STREAK as usize + 1);
        line.pause.borrow_mut().answered();
        assert!(line.is_job_s_fault(3), "the model answers others");
    }

    /// A provider that answers every request.
    fn provider() -> String {
        let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        giong::spawn(async move {
            let answer = r#"{"usage":{"input_tokens":70,"output_tokens":10}}"#;
            giong_http::Server::new()
                .serve(listener, move |_: Request| async move {
                    giong_http::Response::json(answer)
                })
                .await;
        });
        url
    }

    fn run_of_one(gateway: crate::Builder, name: &str) -> (Jobs, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("giong-jobs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Jobs::open(gateway.build().unwrap(), &dir).unwrap(), dir)
    }

    #[test]
    fn jobs_have_a_place_of_their_own_in_a_fair_queue() {
        giong::block_on(async {
            let model = crate::Model::new("m")
                .backend(crate::Backend::url(&provider()))
                .queue_order(crate::QueueOrder::FairByKey);
            let gateway = crate::Gateway::builder()
                .model(model)
                .api_key_sha256(&"a".repeat(64))
                .api_key_sha256(&"b".repeat(64));
            let (jobs, dir) = run_of_one(gateway, "fair");
            let job = Job::new("1", "m", Api::ChatCompletions, "{}");
            jobs.add(job).await.unwrap();
            jobs.run(|_| Ok(())).await.unwrap();
            // The answer counts twice.
            assert_eq!(jobs.gateway.inner.models[0].pool.served(), [0, 0, 90]);
            drop(jobs);
            std::fs::remove_dir_all(dir).unwrap();
        });
    }

    #[test]
    fn a_run_waits_for_the_last_write_of_one_cut_off() {
        giong::block_on(async {
            let model = crate::Model::new("m").backend(crate::Backend::url(&provider()));
            let (jobs, dir) = run_of_one(crate::Gateway::builder().model(model), "cut");
            let jobs = std::rc::Rc::new(jobs);
            let job = Job::new("1", "m", Api::ChatCompletions, "{}");
            jobs.add(job).await.unwrap();
            // The verdict cannot be written while another thread has the log.
            let (has, had) = std::sync::mpsc::channel();
            let (let_go, wait) = std::sync::mpsc::channel::<()>();
            let judging = std::rc::Rc::new(std::cell::Cell::new(false));
            let first = {
                let (jobs, judging) = (jobs.clone(), judging.clone());
                let log = jobs.log.clone();
                let hold = RefCell::new(Some(move || {
                    let _held = log.hold();
                    has.send(()).unwrap();
                    let _ = wait.recv();
                }));
                giong::spawn(async move {
                    let accept = |_: &Answer| {
                        std::thread::spawn(hold.take().unwrap());
                        had.recv().unwrap();
                        judging.set(true);
                        Ok(())
                    };
                    jobs.run(accept).await
                })
            };
            while !judging.get() {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            assert!(jobs.running.try_lock().is_err(), "a write is under way");
            drop(let_go);
            let asked = std::cell::Cell::new(false);
            let accept = |_: &Answer| Err(format!("asked again: {}", asked.replace(true)));
            assert_eq!(jobs.run(accept).await.unwrap().accepted(), 1);
            assert!(!asked.get());
            std::fs::remove_dir_all(dir).unwrap();
        });
    }

    #[test]
    fn a_status_says_who_is_at_fault() {
        let sort = |status| sort_answer(status, None, "{}".into());
        assert!(matches!(sort(200), Sent::Answered(b) if b == "{}"));
        for status in [400, 413, 422] {
            assert!(matches!(sort(status), Sent::Refused(_)), "{status}");
        }
        for status in [408, 409, 500, 502, 504] {
            assert!(matches!(sort(status), Sent::Failed(_)), "{status}");
        }
        for status in [401, 402, 403, 404, 302] {
            assert!(matches!(sort(status), Sent::Stop(_)), "{status}");
        }
        assert!(matches!(
            sort_answer(429, Some(7), "{}".into()),
            Sent::Later(_, Some(d)) if d == Duration::from_secs(7)
        ));
        assert!(matches!(sort(529), Sent::Later(_, None)));
        let Sent::Stop(e) = sort_answer(401, None, "key sk-abc".into()) else {
            panic!("401 does not stop the run");
        };
        assert_eq!(e.kind(), ErrorKind::UpstreamKeyRefused);
        assert!(!e.detail().contains("sk-abc"), "{e}");
    }
}
