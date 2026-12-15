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
//!   long wait is refused with a coded error ([`Builder::queue`]).
//! * Keeps a conversation on the engine that holds its prompt in its cache
//!   ([`Policy::PrefixAffinity`], the default), unless that engine is
//!   busier than the others ([`Model::policy`]).
//! * Sets aside an engine that fails (cannot be reached, answers `502`,
//!   `503` or `504`, or breaks a stream off) for a while, and sends a
//!   request it failed before anything reached the client to another
//!   engine; when every engine is set aside, requests are refused at once
//!   with `GIONG-E4402`.
//! * Stops the engine's work when the client goes away: the connection to
//!   the engine is closed, and the engine frees its slot.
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
//! (no local engine does), API keys of its own (so it listens on loopback
//! only), rate limits, health checks that ask an engine before a request
//! does, metrics, and starting engines itself.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod error;
mod front;
#[cfg(any(test, fuzzing))]
pub mod fuzzing;
mod pool;
mod route;
mod scan;
mod translate;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub use config::{
    Backend, Builder, Engine, Model, Policy, DEFAULT_MAX_BODY, DEFAULT_MAX_WAIT,
    DEFAULT_MAX_WAITING,
};
pub use error::{Error, ErrorKind};

use pool::Pool;

/// The gateway: its models and their engines. Cheap to clone; clones share
/// the queues and slots, so one gateway serves every worker.
#[derive(Clone)]
pub struct Gateway {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    models: Vec<ModelState>,
    max_waiting: usize,
    max_wait: Duration,
    max_body: usize,
}

pub(crate) struct ModelState {
    name: String,
    aliases: Vec<String>,
    backends: Vec<Backend>,
    pool: Arc<Pool>,
}

impl Inner {
    /// The model served under `name` (its name or an alias).
    fn model(&self, name: &str) -> Option<&ModelState> {
        self.models
            .iter()
            .find(|m| m.name == name || m.aliases.iter().any(|a| a == name))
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
    ///   "models": [
    ///     { "name": "qwen3-8b", "aliases": ["gpt-4o-mini"], "policy": "prefix_affinity",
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
    /// ([`Policy`]); `engine` is one of `auto`, `llama_cpp`, `ollama`,
    /// `mlx`, `vllm`, `sglang` and `openai_compatible`.
    ///
    /// # Errors
    ///
    /// `GIONG-E4400` when the file cannot be read, is not JSON, has a field
    /// the gateway does not know (a misspelt one would otherwise be
    /// ignored) or a value of the wrong type, or fails
    /// [`Builder::build`]'s checks.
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

    pub(crate) fn from_builder(b: Builder) -> Gateway {
        let models = b
            .models
            .into_iter()
            .map(|m| ModelState {
                pool: Arc::new(Pool::new(
                    m.name.clone(),
                    m.backends.iter().map(|b| b.url.clone()).collect(),
                    m.backends.iter().map(|b| b.slots).collect(),
                    m.policy,
                )),
                name: m.name,
                aliases: m.aliases,
                backends: m.backends,
            })
            .collect();
        Gateway {
            inner: Arc::new(Inner {
                models,
                max_waiting: b.max_waiting,
                max_wait: b.max_wait,
                max_body: b.max_body,
            }),
        }
    }

    /// Serves the gateway on `addr` from this worker, until the runtime
    /// shuts down. Call it from every worker with the same address: the
    /// workers share the port (see `giong::net::TcpListener::bind`).
    ///
    /// Not cancel safe in a useful way: dropped, it stops serving.
    ///
    /// # Errors
    ///
    /// `GIONG-E4407` when `addr` is not a loopback address: the gateway
    /// has no API keys of its own yet, and a model on a public address
    /// serves anyone who finds it. `GIONG-E4400` when the address cannot be
    /// bound.
    pub async fn serve(self, addr: SocketAddr) -> Result<(), Error> {
        if !addr.ip().is_loopback() {
            return Err(Error::new(
                ErrorKind::Unauthorized,
                format!(
                    "{addr} is reachable from other machines, and this gateway has no API keys"
                ),
            ));
        }
        let listener = giong::net::TcpListener::bind(addr)
            .map_err(|e| Error::new(ErrorKind::Config, format!("cannot listen on {addr}: {e}")))?;
        giong_http::Server::new()
            .max_body_size(self.inner.max_body)
            .serve(listener, self)
            .await;
        Ok(())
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
    /// `503` or `504`, or broke a stream off).
    pub fn healthy(&self) -> bool {
        self.healthy
    }

    /// The requests it failed since it last answered one.
    pub fn failures(&self) -> u32 {
        self.failures
    }
}
