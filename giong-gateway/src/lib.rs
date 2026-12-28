//! # giong-gateway
//!
//! An OpenAI- and Anthropic-compatible gateway in front of local model
//! engines: llama.cpp's `llama-server`, Ollama, MLX (`mlx_lm.server`),
//! vLLM, SGLang, or any OpenAI-compatible server, on this machine or on
//! others. Agents and SDKs change only their base URL.
//!
//! ```no_run
//! use giong_gateway::{Backend, Engine, Gateway, Model};
//!
//! fn main() -> std::io::Result<()> {
//!     let gateway = Gateway::builder()
//!         .model(
//!             Model::new("qwen3-8b")
//!                 .alias("claude-haiku-4-5")
//!                 .backend(Backend::url("http://127.0.0.1:8080").engine(Engine::LlamaCpp).slots(4)),
//!         )
//!         .build()?;
//!     giong::Builder::new()
//!         .shutdown_on_signals(true)
//!         .build()?
//!         .run(move |_worker| {
//!             let gateway = gateway.clone();
//!             async move {
//!                 // Every worker listens on the same port.
//!                 if let Err(e) = gateway.serve("127.0.0.1:4000".parse().unwrap()).await {
//!                     eprintln!("{e}");
//!                 }
//!             }
//!         })
//! }
//! ```
//!
//! Then `ANTHROPIC_BASE_URL=http://127.0.0.1:4000` or
//! `OPENAI_BASE_URL=http://127.0.0.1:4000/v1` points an agent at it.
//!
//! ## What it does
//!
//! * Passes requests through as bytes: the body is checked strictly in one
//!   pass that builds no document, and only the `model` may be rewritten
//!   ([`Backend::engine_model`]). Streamed answers (SSE) go to the client
//!   piece by piece as the engine sends them.
//! * Sends an engine at most as many requests as it has slots
//!   ([`Backend::slots`]). The rest wait in one queue per model and go to
//!   the first engine that frees a slot, on any machine; a full queue or a
//!   long wait is refused with a coded error ([`Builder::queue`]). The
//!   queue is first come, first served, or fair between API keys by the
//!   tokens each has been served ([`Model::queue_order`],
//!   [`QueueOrder::FairByKey`]), so one key's backlog does not hold the
//!   others up.
//! * Keeps a conversation on the engine that holds its prompt in its cache
//!   ([`Policy::PrefixAffinity`], the default), unless that engine is
//!   busier than the others ([`Model::policy`]).
//! * Sets aside an engine that fails (cannot be reached, answers `502`,
//!   `503` or `504`, or breaks a stream off) for a while, and sends a
//!   request it failed before anything reached the client to another
//!   engine; when every engine is set aside, requests are refused at once
//!   with `GIONG-E4402`. Asks the health URL of an engine set aside once a
//!   second, and lets it back as soon as it answers.
//! * Waits for an engine that is loading its model (a `503` that says so)
//!   instead of counting it as failing: requests wait in the queue for it.
//! * Starts engines itself when a backend has a [`Launch`]: on the first
//!   request for its model, stopped again when idle, one member of an
//!   exclusive group at a time.
//! * Stops the engine's work when the client goes away: the connection to
//!   the engine is closed, and the engine frees its slot.
//! * Checks API keys of its own when given their SHA-256
//!   ([`Builder::api_key_sha256`]), and serves other machines only then;
//!   the engine never sees the client's key. Limits requests and tokens a
//!   minute per model and key ([`Model::rate_limit`]), the tokens set right
//!   from the `usage` the engine reports.
//! * Signs a receipt for every answer when asked to
//!   ([`Builder::receipts`]): the hashes of the request and the answer,
//!   the model, the engine and the tokens, in a Merkle tree signed once a
//!   second with ML-DSA-65, checked offline with `giong-gateway
//!   verify-receipt`.
//! * Keeps its own copy of an engine's key out of its configuration and
//!   heap when the key comes from a file ([`Backend::api_key_file`]), and seals its own
//!   process once it serves when asked to ([`Builder::seal`], Linux): it
//!   can then no longer run a program or open a file by its path.
//! * Takes OpenAI's and Anthropic's own APIs as engines
//!   ([`Engine::OpenAi`], [`Engine::Anthropic`]): each gets the backend's
//!   key in the header it reads, and a key it refuses is `GIONG-E4419`,
//!   not the provider's answer. [`Backend::cache_hints`], off by default,
//!   marks requests for the provider's prompt cache when the client did
//!   not.
//! * Serves its metrics at `GET /metrics` (requests, queue wait, time to
//!   first byte, gaps in streams, tokens, errors by code, each engine's
//!   slots and health), and shows its models and engines to giong-mcp's
//!   `sources` tool from the first worker that [`serve`](Gateway::serve)s.
//! * Runs jobs in bulk when built with the cargo feature `jobs` (off by
//!   default, Rust 1.89 or newer): `Jobs` keeps a log on disk, so a run that
//!   was cut off sends only what is left, and reports the cost of each
//!   accepted answer. Jobs that may wait and be stored there can go through
//!   Anthropic's or OpenAI's batch API, at half the price.
//! * Translates an Anthropic request for an engine that speaks only
//!   OpenAI's API ([`Engine::Mlx`], [`Engine::OpenAiCompatible`]) into a
//!   Chat Completions request, and the answer, streamed or whole, back
//!   into Anthropic's form. What OpenAI's API has no form for (server
//!   tools, citations) is refused by name with `GIONG-E4409`, never
//!   dropped. OpenAI requests are never translated.
//! * Writes its errors as the client's API writes its own (OpenAI's
//!   `error` object or Anthropic's), with the `GIONG-E44xx` code in them
//!   and in a `giong-error` header ([`ErrorKind`]).
//!
//! The gateway does not run models: an engine does.
//!
//! ## What it does not do (yet)
//!
//! Translate OpenAI requests for an engine that speaks only Anthropic's API
//! (no local engine does), and ask the health URL of an engine that has
//! not failed: a request finds out first.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

mod auth;
mod cloud;
mod config;
mod epp;
mod error;
mod front;
#[cfg(any(test, fuzzing))]
pub mod fuzzing;
mod health;
#[cfg(feature = "jobs")]
mod jobs;
mod launch;
mod limit;
mod metrics;
mod pool;
mod receipts;
mod route;
mod scan;
mod secret;
mod sha256;
mod translate;

use std::net::SocketAddr;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub use config::{
    Backend, Builder, Engine, Model, Policy, QueueOrder, DEFAULT_MAX_BODY, DEFAULT_MAX_WAIT,
    DEFAULT_MAX_WAITING,
};
#[doc(hidden)]
pub use epp::{Epp, EPP_USAGE};
pub use error::{Error, ErrorKind};
#[cfg(feature = "jobs")]
pub use jobs::{Answer, Api, Job, Jobs, Lane, Price, Report, Tokens};
pub use launch::Launch;
pub use receipts::Receipts;

use pool::Pool;

/// The gateway: its models and their engines. Cheap to clone; clones share
/// the queues and slots, so one gateway serves every worker.
#[derive(Clone)]
pub struct Gateway {
    inner: Arc<Inner>,
}

/// Whether the process was sealed: `None` until the first worker tried.
struct SealOnce(giong::sync::Mutex<Option<Result<(), Error>>>);

// The lock guards one value that is whole whenever it is written: a panic
// while it is held leaves "not tried" or the result, never half of one.
impl std::panic::UnwindSafe for SealOnce {}
impl std::panic::RefUnwindSafe for SealOnce {}

/// `Gateway` keeps the auto traits of its first release: a field that is
/// not one of them would take it from every program that holds a gateway.
const _: fn() = || {
    fn has<T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    has::<Gateway>();
};

pub(crate) struct Inner {
    models: Vec<ModelState>,
    max_waiting: usize,
    max_wait: Duration,
    max_body: usize,
    keys: auth::Keys,
    metrics: metrics::Metrics,
    /// Whether a worker serving the gateway registered its sources for
    /// giong-mcp (one worker does, so they are not counted once per worker).
    observed: AtomicBool,
    /// Signed receipts, when [`Builder::receipts`] turned them on.
    receipts: Option<Arc<receipts::Book>>,
    /// With [`Builder::seal`]: whether the process was sealed, once the
    /// first worker that served tried; every worker waits for it.
    seal: Option<SealOnce>,
}

pub(crate) struct ModelState {
    name: String,
    /// `name` and the backends' URLs, shared by the receipts of answers.
    receipt_names: (Arc<str>, Vec<Arc<str>>),
    aliases: Vec<String>,
    backends: Vec<Backend>,
    pool: Arc<Pool>,
    /// The engines of `backends` the gateway starts itself.
    launchers: Vec<Arc<launch::Launcher>>,
    limiter: Option<Arc<limit::Limiter>>,
    metrics: Arc<metrics::ModelMetrics>,
    #[cfg(feature = "jobs")]
    price: Option<Price>,
}

impl ModelState {
    /// Whether `name` is its name or an alias.
    fn is_named(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|a| a == name)
    }
}

impl Inner {
    /// The model served under `name` (its name or an alias).
    fn model(&self, name: &str) -> Option<&ModelState> {
        self.models.iter().find(|m| m.is_named(name))
    }

    /// Every name and alias, in the order they were given.
    fn names(&self) -> Vec<&str> {
        let mut out = Vec::new();
        for m in &self.models {
            out.push(m.name.as_str());
            out.extend(m.aliases.iter().map(String::as_str));
        }
        out
    }
}

/// Checks a signed receipt (`GET /v1/receipts/{n}`'s JSON) against the
/// gateway's public key (the `public-key.pem` of its log folder): what the
/// receipt says when it holds, else why not. For the `giong-gateway
/// verify-receipt` command; not part of the API, outside the semver
/// promise.
#[doc(hidden)]
pub fn verify_receipt(receipt: &[u8], public_key_pem: &[u8]) -> Result<String, String> {
    receipts::verify(receipt, public_key_pem)
}

impl Gateway {
    /// A [`Builder`] with the defaults.
    pub fn builder() -> Builder {
        Builder::default()
    }

    /// Reads a gateway from a JSON file:
    ///
    /// ```json
    /// {
    ///   "max_body_bytes": 16777216,
    ///   "queue": { "max_waiting": 256, "max_wait_ms": 30000 },
    ///   "api_keys_sha256": ["04d211dcaabd51753e2c2b59c7840488cf93fa815217d2251b7ae4d8735fbb9a"],
    ///   "receipts": { "key": "receipt-key.pem", "log": "receipts/" },
    ///   "models": [
    ///     { "name": "qwen3-8b", "aliases": ["gpt-4o-mini"], "policy": "prefix_affinity",
    ///       "rate_limit": { "requests_per_min": 600, "tokens_per_min": 2000000 },
    ///       "backends": [
    ///         { "url": "http://127.0.0.1:8080", "engine": "llama_cpp", "slots": 4 },
    ///         { "url": "http://10.0.0.12:8080", "engine": "llama_cpp", "slots": 8,
    ///           "engine_model": "qwen3", "api_key": "..." } ] } ]
    /// }
    /// ```
    ///
    /// Every field but `models`, a model's `name` and `backends`, and a
    /// backend's `url` may be left out. `policy` is one of
    /// `prefix_affinity` (the default), `least_loaded` and `round_robin`
    /// ([`Policy`]); `api_keys_sha256` lists [`Builder::api_key_sha256`]'s
    /// digests; `rate_limit` is [`Model::rate_limit`]; a model's
    /// `queue_order` (`fifo` or `fair_by_key`) is [`Model::queue_order`];
    /// `receipts` is [`Builder::receipts`]; a backend's `api_key_file` is
    /// [`Backend::api_key_file`]; a backend's `cache_hints` is
    /// [`Backend::cache_hints`]; `"seal": true` is [`Builder::seal`];
    /// a model's `price` (with the cargo feature `jobs`) is its price of a
    /// million tokens, `{"input": 4, "output": 20, "cache_write": 5,
    /// "cache_read": 0.2}`, the last two together or not at all, and
    /// `"batch_factor": 0.5` for a batch; a backend's `batch` (the same
    /// feature) is `Backend::batch`;
    /// `engine` is one of `auto`, `llama_cpp`, `ollama`, `mlx`, `vllm`,
    /// `sglang`, `openai_compatible`, `openai` and `anthropic`.
    ///
    /// # Errors
    ///
    /// `GIONG-E4400` when the file cannot be read, is not JSON, has a field
    /// the gateway does not know (a misspelt one would otherwise be
    /// ignored) or a value of the wrong type, or fails
    /// [`Builder::build`]'s checks; `GIONG-E4416` when receipts cannot
    /// start.
    pub fn from_config(path: impl AsRef<Path>) -> Result<Gateway, Error> {
        let path = path.as_ref();
        let text = std::fs::read(path).map_err(|e| {
            Error::new(
                ErrorKind::Config,
                format!("cannot read {}: {e}", path.display()),
            )
        })?;
        config::from_json(&text)
            .map_err(|e| {
                Error::new(
                    ErrorKind::Config,
                    format!("{}: {}", path.display(), e.detail()),
                )
            })?
            .build()
    }

    pub(crate) fn from_builder(mut b: Builder) -> Result<Gateway, Error> {
        if (b.models.iter().flat_map(|m| &m.backends)).any(|back| back.url.starts_with("https:")) {
            // In a service that seals its process: each worker's client is
            // made with its first request, after that.
            giong_tls::keep_system_roots();
        }
        let receipts = match &b.receipts {
            Some(r) => Some(Arc::new(receipts::Book::open(r)?)),
            None => None,
        };
        let keys = auth::Keys::new(&b.api_keys);
        let metrics = metrics::Metrics::new();
        // A port for each `{port}`, in the URL and the launch alike.
        let mut ports = Vec::new();
        for m in &mut b.models {
            for back in &mut m.backends {
                let port = if back.url.contains("{port}") {
                    let p = launch::free_port()?.to_string();
                    back.url = back.url.replace("{port}", &p);
                    p
                } else {
                    // The port the URL names, for a launch's `{port}`.
                    url_port(&back.url)
                };
                ports.push(port);
            }
        }
        // Each engine's key, its file opened and checked now.
        for m in &mut b.models {
            for back in &mut m.backends {
                back.upstream_key = match (&back.api_key, &back.api_key_file) {
                    (Some(k), _) => Some(secret::UpstreamKey::Inline(k.as_str().into())),
                    (None, Some(path)) => Some(secret::UpstreamKey::open(path).map_err(|e| {
                        Error::new(
                            ErrorKind::Config,
                            format!("model \"{}\": {}", m.name, e.detail()),
                        )
                    })?),
                    (None, None) => None,
                };
            }
        }
        let mut ports = ports.into_iter();
        let mut groups: Vec<Arc<launch::Launcher>> = Vec::new();
        let mut models = Vec::with_capacity(b.models.len());
        for m in b.models {
            let fair = m.queue_order == QueueOrder::FairByKey;
            let checks: Vec<health::Check> = m
                .backends
                .iter()
                .map(|b| health::Check::new(&b.url, b.engine, b.upstream_key.clone()))
                .collect();
            let mut pool = Pool::new(
                m.name.clone(),
                m.backends.iter().map(|b| b.url.clone()).collect(),
                m.backends.iter().map(|b| b.slots).collect(),
                m.policy,
            )
            .with_checks(checks.clone());
            if fair {
                pool = pool.with_fair_queue(limit::places(keys.len()));
            }
            let pool = Arc::new(pool);
            let mut launchers = Vec::new();
            for (i, back) in m.backends.iter().enumerate() {
                let port = ports.next().expect("one port per backend");
                let Some(l) = &back.launch else { continue };
                let name = back.engine_model.as_deref().unwrap_or(&m.name);
                let launcher = Arc::new(launch::Launcher::new(
                    l.clone(),
                    back.url.clone(),
                    &port,
                    name,
                    pool.clone(),
                    i,
                    checks[i].clone(),
                ));
                if launcher.group_name().is_some() {
                    groups.push(launcher.clone());
                }
                launchers.push(launcher);
            }
            models.push(ModelState {
                pool,
                launchers,
                limiter: limit::Limiter::new(m.requests_per_min, m.tokens_per_min, keys.len())
                    .map(Arc::new),
                metrics: Arc::new(
                    metrics.model(
                        &m.name,
                        &m.backends
                            .iter()
                            .map(|b| b.url.as_str())
                            .collect::<Vec<_>>(),
                    ),
                ),
                receipt_names: (
                    m.name.as_str().into(),
                    m.backends.iter().map(|b| b.url.as_str().into()).collect(),
                ),
                #[cfg(feature = "jobs")]
                price: m.price,
                name: m.name,
                aliases: m.aliases,
                backends: m.backends,
            });
        }
        // Each member of an exclusive group knows the others, and the
        // group's turn.
        let mut turns: Vec<(&str, Arc<giong::sync::Mutex<()>>)> = Vec::new();
        for l in &groups {
            let name = l.group_name().unwrap_or("");
            let turn = match turns.iter().find(|(n, _)| *n == name) {
                Some((_, t)) => t.clone(),
                None => {
                    let t = Arc::new(giong::sync::Mutex::new(()));
                    turns.push((name, t.clone()));
                    t
                }
            };
            let others: Vec<_> = groups
                .iter()
                .filter(|o| !Arc::ptr_eq(o, l) && o.group_name() == l.group_name())
                .cloned()
                .collect();
            l.set_group(&others, turn);
        }
        // Sealed, the gateway cannot start a program: its engines are
        // started by the launch helper, made now, before the seal.
        #[cfg(target_os = "linux")]
        if b.seal {
            let all: Vec<&Arc<launch::Launcher>> =
                models.iter().flat_map(|m| m.launchers.iter()).collect();
            if !all.is_empty() {
                let specs: Vec<_> = all.iter().map(|l| l.spec()).collect();
                let helper = {
                    // A start of a process, as an engine's: not beside a
                    // port probe of this process.
                    let _forks = launch::forks();
                    giong_tls::sibling::LaunchHelper::start(&specs)
                }
                .map_err(|e| match giong::grant::is_refusal(&e) {
                    true => Error::because(ErrorKind::SealFailed, "the start of an engine", e),
                    false => Error::new(ErrorKind::SealFailed, e.to_string()),
                })?;
                for (i, l) in all.iter().enumerate() {
                    l.set_helper(helper.clone(), i);
                }
            }
        }
        Ok(Gateway {
            inner: Arc::new(Inner {
                models,
                max_waiting: b.max_waiting,
                max_wait: b.max_wait,
                max_body: b.max_body,
                keys,
                metrics,
                observed: AtomicBool::new(false),
                receipts,
                seal: b.seal.then(|| SealOnce(giong::sync::Mutex::new(None))),
            }),
        })
    }

    /// Serves the gateway on `addr` from this worker, until the runtime
    /// shuts down. Call it from every worker with the same address: the
    /// workers share the port (see `giong::net::TcpListener::bind`).
    ///
    /// Not cancel safe in a useful way: dropped, it stops serving.
    ///
    /// # Errors
    ///
    /// `GIONG-E4407` when `addr` is not a loopback address and the gateway
    /// has no API keys ([`Builder::api_key_sha256`]): a model on a public
    /// address would serve anyone who finds it. `GIONG-E4400` when the
    /// address cannot be bound. `GIONG-E4418` when the gateway is to seal
    /// its process ([`Builder::seal`]) and cannot: the runtime has no
    /// sandbox, or the kernel refused giong's seccomp filter, or its
    /// self-proof found an operation that was not refused.
    pub async fn serve(self, addr: SocketAddr) -> Result<(), Error> {
        if !addr.ip().is_loopback() && !self.inner.keys.any() {
            return Err(Error::new(
                ErrorKind::Unauthorized,
                format!(
                    "{addr} is reachable from other machines, and this gateway has no API keys"
                ),
            ));
        }
        // `GET /metrics` also gives the runtime's workers and the process.
        let _ = self
            .inner
            .metrics
            .registry
            .clone()
            .with_runtime(&giong::handle());
        let listener = giong::net::TcpListener::bind(addr).map_err(|e| {
            Error::because(ErrorKind::Config, format!("cannot listen on {addr}"), e)
        })?;
        if let Some(sealed) = &self.inner.seal {
            let mut sealed = sealed.0.lock().await;
            if sealed.is_none() {
                *sealed = Some(seal_process().await);
            }
            if let Some(Err(e)) = &*sealed {
                return Err(e.clone());
            }
        }
        // giong-mcp's `sources` shows each model and engine, from the first
        // worker that serves: held while it serves.
        let _sources = (!self.inner.observed.swap(true, Ordering::Relaxed))
            .then(|| Observed::register(&self.inner));
        giong_http::Server::new()
            .max_body_size(self.inner.max_body)
            .serve(listener, self)
            .await;
        Ok(())
    }

    /// Whether the gateway seals its process ([`Builder::seal`]), so that
    /// its runtime needs a sandbox: for the `giong-gateway` command. Not
    /// part of the API.
    #[doc(hidden)]
    pub fn seals(&self) -> bool {
        self.inner.seal.is_some()
    }

    /// What every model's engines are doing now.
    pub fn status(&self) -> Status {
        Status {
            models: self
                .inner
                .models
                .iter()
                .map(|m| {
                    let state = m.pool.backends();
                    ModelStatus {
                        name: m.name.clone(),
                        waiting: m.pool.waiting(),
                        broken_streams: m.pool.broken(),
                        backends: m
                            .backends
                            .iter()
                            .zip(state)
                            .map(|(b, (used, out, failures))| BackendStatus {
                                url: b.url.clone(),
                                engine: b.engine,
                                slots: b.slots,
                                in_flight: used,
                                healthy: !out,
                                failures,
                            })
                            .collect(),
                    }
                })
                .collect(),
        }
    }
}

/// Seals the process ([`Builder::seal`]): `giong::sandbox::seal`, which
/// must at least have applied its seccomp filter (Landlock, where the
/// kernel lacks it, is said on stderr by giong) and proved it.
async fn seal_process() -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    {
        use giong::sandbox::{Layer, LayerState};
        let failed = |why: String| Err(Error::new(ErrorKind::SealFailed, why));
        let report = match giong::sandbox::seal().await {
            Ok(r) => r,
            Err(e) => return failed(format!("giong::sandbox::seal failed: {e}")),
        };
        for layer in [Layer::Seccomp, Layer::SelfProof] {
            match report.layer(layer) {
                Some(l) if l.state == LayerState::Applied => {}
                Some(l) => {
                    return failed(format!(
                        "the sandbox's {layer:?} layer is {:?}: {}",
                        l.state, l.detail
                    ))
                }
                None => return failed(format!("the sandbox has no {layer:?} layer")),
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(Error::new(
            ErrorKind::SealFailed,
            "sealing needs Linux (Landlock and seccomp)",
        ))
    }
}

/// The gateway's models and engines as giong-mcp sources: kind
/// `"gateway model"` (`waiting`, `broken_streams`) and `"gateway engine"`,
/// named `model url` (`in_flight`, `slots`, `healthy`, `failures`, `loading`,
/// and `running` for an engine the gateway starts).
enum Observed {
    Model(Arc<Inner>, usize),
    Engine(Arc<Inner>, usize, usize),
}

impl Observed {
    fn register(inner: &Arc<Inner>) -> Vec<Rc<Observed>> {
        let mut all = Vec::new();
        for (i, m) in inner.models.iter().enumerate() {
            all.push(Rc::new(Observed::Model(inner.clone(), i)));
            for b in 0..m.backends.len() {
                all.push(Rc::new(Observed::Engine(inner.clone(), i, b)));
            }
        }
        for source in &all {
            let weak: std::rc::Weak<dyn giong::observe::Source> =
                Rc::downgrade(source) as std::rc::Weak<Observed> as _;
            giong::observe::register(weak);
        }
        all
    }
}

impl giong::observe::Source for Observed {
    fn kind(&self) -> &'static str {
        match self {
            Observed::Model(..) => "gateway model",
            Observed::Engine(..) => "gateway engine",
        }
    }

    fn name(&self) -> String {
        match self {
            Observed::Model(inner, m) => inner.models[*m].name.clone(),
            Observed::Engine(inner, m, b) => {
                let m = &inner.models[*m];
                format!("{} {}", m.name, m.backends[*b].url)
            }
        }
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        match self {
            Observed::Model(inner, m) => {
                let m = &inner.models[*m];
                vec![
                    ("waiting", m.pool.waiting() as u64),
                    ("broken_streams", m.pool.broken()),
                ]
            }
            Observed::Engine(inner, m, b) => {
                let m = &inner.models[*m];
                let (in_flight, out, failures) = m.pool.backends()[*b];
                let mut stats = vec![
                    ("in_flight", u64::from(in_flight)),
                    ("slots", u64::from(m.backends[*b].slots)),
                    ("healthy", u64::from(!out)),
                    ("failures", u64::from(failures)),
                    ("loading", u64::from(m.pool.loading(*b))),
                ];
                // An engine the gateway starts: whether it runs now.
                if let Some(l) = m.launchers.iter().find(|l| l.backend() == *b) {
                    stats.push(("running", u64::from(l.running())));
                }
                stats
            }
        }
    }
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gateway")
            .field("models", &self.inner.names())
            .field("max_waiting", &self.inner.max_waiting)
            .field("max_wait", &self.inner.max_wait)
            .field("max_body", &self.inner.max_body)
            .finish()
    }
}

/// The gateway answers requests itself when served by a
/// `giong_http::Server` (see [`Gateway::handle`]).
impl giong_http::Handler for Gateway {
    fn call(
        &self,
        req: giong_http::Request,
    ) -> impl std::future::Future<Output = giong_http::Response> {
        self.handle(req)
    }
}

/// What the gateway's models and engines are doing, from
/// [`Gateway::status`] (and `GET /v1/gateway/status`, as JSON).
#[derive(Debug, Clone)]
pub struct Status {
    models: Vec<ModelStatus>,
}

impl Status {
    /// Each model, in the order they were given.
    pub fn models(&self) -> &[ModelStatus] {
        &self.models
    }

    /// The status as JSON:
    /// `{"models":[{"name":..,"waiting":..,"broken_streams":..,"backends":[{"url":..,"engine":..,"slots":..,"in_flight":..,"healthy":..,"failures":..}]}]}`.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"models\":[");
        for (i, m) in self.models.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            giong_json::write_str(&mut out, &m.name);
            out.push_str(&format!(
                ",\"waiting\":{},\"broken_streams\":{},\"backends\":[",
                m.waiting, m.broken_streams
            ));
            for (j, b) in m.backends.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str("{\"url\":");
                giong_json::write_str(&mut out, &b.url);
                out.push_str(&format!(
                    ",\"engine\":\"{}\",\"slots\":{},\"in_flight\":{},\"healthy\":{},\"failures\":{}}}",
                    b.engine.name(),
                    b.slots,
                    b.in_flight,
                    b.healthy,
                    b.failures
                ));
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        out
    }
}

/// One model in a [`Status`].
#[derive(Debug, Clone)]
pub struct ModelStatus {
    name: String,
    waiting: usize,
    broken_streams: u64,
    backends: Vec<BackendStatus>,
}

impl ModelStatus {
    /// The model's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Requests waiting in its queue for a slot.
    pub fn waiting(&self) -> usize {
        self.waiting
    }

    /// Streamed answers an engine broke off in the middle since the
    /// gateway started (`GIONG-E4415`).
    pub fn broken_streams(&self) -> u64 {
        self.broken_streams
    }

    /// Its backends, in the order they were given.
    pub fn backends(&self) -> &[BackendStatus] {
        &self.backends
    }
}

/// One backend in a [`Status`].
#[derive(Debug, Clone)]
pub struct BackendStatus {
    url: String,
    engine: Engine,
    slots: u32,
    in_flight: u32,
    healthy: bool,
    failures: u32,
}

impl BackendStatus {
    /// Its base URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Its engine.
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// Its slots.
    pub fn slots(&self) -> u32 {
        self.slots
    }

    /// Slots taken now: requests sent to it whose answer has not ended.
    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// Whether it may be sent requests: `false` while it is set aside
    /// after a failed request (it could not be reached, answered `502`,
    /// `503` or `504`, or broke a stream off), and while it is loading its
    /// model.
    pub fn healthy(&self) -> bool {
        self.healthy
    }

    /// The requests it failed since it last answered one.
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

/// The port of `http(s)://host[:port]/...`: the one given, else 80 or 443.
fn url_port(url: &str) -> String {
    let https = url.starts_with("https://");
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split('/').next().unwrap_or("");
    match host.rsplit_once(':') {
        Some((_, p)) if !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()) => p.to_owned(),
        _ if https => "443".into(),
        _ => "80".into(),
    }
}
