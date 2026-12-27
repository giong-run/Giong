//! What the gateway serves: models, their backends, the queue and limits,
//! built in code ([`Builder`]) or read from a JSON file
//! ([`Gateway::from_config`](crate::Gateway::from_config)).

use std::time::Duration;

use giong_json::Value;

use crate::error::{Error, ErrorKind};
use crate::launch::Launch;

/// The model engine behind a backend: which APIs it speaks.
///
/// llama.cpp's `llama-server`, Ollama, vLLM and SGLang speak both the
/// OpenAI API and the Anthropic Messages API, so the gateway passes either
/// through. MLX (`mlx_lm.server`) and other OpenAI-compatible servers speak
/// only the OpenAI API: the gateway translates an Anthropic request for
/// them into a Chat Completions request, and the answer back, refusing
/// with `GIONG-E4409` what the OpenAI API has no form for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Engine {
    /// Not said: the gateway takes it to speak both APIs, and passes the
    /// engine's own answer on if it does not.
    Auto,
    /// llama.cpp's `llama-server`.
    LlamaCpp,
    /// Ollama.
    Ollama,
    /// MLX (`mlx_lm.server`): OpenAI API only.
    Mlx,
    /// vLLM.
    Vllm,
    /// SGLang.
    Sglang,
    /// Any other server of the OpenAI API: OpenAI API only.
    OpenAiCompatible,
    /// OpenAI's own API (`https://api.openai.com`), or a service that is
    /// used as it is: OpenAI API only. The backend's key goes as
    /// `Authorization: Bearer` alone; a `401` to it is `GIONG-E4419`.
    OpenAi,
    /// Anthropic's own API (`https://api.anthropic.com`): the Messages API,
    /// with the backend's key as `x-api-key` and an `anthropic-version`
    /// when the client sent none; a request in the OpenAI API goes to
    /// Anthropic's OpenAI compatibility endpoint as it is, with the key as
    /// `Authorization: Bearer`. A `401` to the key is `GIONG-E4419`.
    Anthropic,
}

impl Engine {
    /// Whether the engine answers `/v1/messages` itself.
    pub(crate) fn speaks_anthropic(self) -> bool {
        !matches!(
            self,
            Engine::Mlx | Engine::OpenAiCompatible | Engine::OpenAi
        )
    }

    /// Whether it is a provider's own API ([`Engine::OpenAi`],
    /// [`Engine::Anthropic`]) and not an engine someone runs.
    pub(crate) fn is_cloud(self) -> bool {
        matches!(self, Engine::OpenAi | Engine::Anthropic)
    }

    fn from_name(name: &str) -> Option<Engine> {
        Some(match name {
            "auto" => Engine::Auto,
            "llama_cpp" => Engine::LlamaCpp,
            "ollama" => Engine::Ollama,
            "mlx" => Engine::Mlx,
            "vllm" => Engine::Vllm,
            "sglang" => Engine::Sglang,
            "openai_compatible" => Engine::OpenAiCompatible,
            "openai" => Engine::OpenAi,
            "anthropic" => Engine::Anthropic,
            _ => return None,
        })
    }

    /// The name the configuration file uses, such as `"llama_cpp"`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Engine::Auto => "auto",
            Engine::LlamaCpp => "llama_cpp",
            Engine::Ollama => "ollama",
            Engine::Mlx => "mlx",
            Engine::Vllm => "vllm",
            Engine::Sglang => "sglang",
            Engine::OpenAiCompatible => "openai_compatible",
            Engine::OpenAi => "openai",
            Engine::Anthropic => "anthropic",
        }
    }
}

/// One running engine a model is served by: where it listens and how many
/// requests it works on at once.
///
/// ```
/// use giong_gateway::{Backend, Engine};
///
/// let local = Backend::url("http://127.0.0.1:8080")
///     .engine(Engine::LlamaCpp)
///     .slots(4);
/// # let _ = local;
/// ```
#[derive(Debug, Clone)]
pub struct Backend {
    pub(crate) url: String,
    pub(crate) engine: Engine,
    pub(crate) engine_model: Option<String>,
    pub(crate) slots: u32,
    pub(crate) api_key: Option<String>,
    pub(crate) api_key_file: Option<std::path::PathBuf>,
    /// `api_key` or `api_key_file`'s key, set when the gateway is built.
    pub(crate) upstream_key: Option<crate::secret::UpstreamKey>,
    pub(crate) launch: Option<Launch>,
    pub(crate) cache_hints: bool,
    #[cfg(feature = "jobs")]
    pub(crate) batch: bool,
}

impl Backend {
    /// The engine's base URL, `http://` or `https://`, without `/v1`:
    /// `http://127.0.0.1:8080` for a `llama-server` on port 8080. Checked by
    /// [`Builder::build`].
    pub fn url(url: &str) -> Backend {
        Backend {
            url: url.trim_end_matches('/').to_owned(),
            engine: Engine::Auto,
            engine_model: None,
            slots: 1,
            api_key: None,
            api_key_file: None,
            upstream_key: None,
            launch: None,
            cache_hints: false,
            #[cfg(feature = "jobs")]
            batch: false,
        }
    }

    /// Which engine it is (default [`Engine::Auto`]).
    pub fn engine(mut self, engine: Engine) -> Backend {
        self.engine = engine;
        self
    }

    /// The name the engine knows the model by, when it is not the name
    /// clients use: the request's `model` is rewritten to it. By default
    /// the request goes on with the name the client sent.
    pub fn engine_model(mut self, name: &str) -> Backend {
        self.engine_model = Some(name.to_owned());
        self
    }

    /// How many requests the engine works on at once (default 1): its
    /// `--parallel` for llama.cpp, `OLLAMA_NUM_PARALLEL` for Ollama. The
    /// gateway never sends it more; the rest wait in the gateway's queue
    /// (see [`Builder::queue`]).
    pub fn slots(mut self, n: u32) -> Backend {
        self.slots = n;
        self
    }

    /// A key the engine asks for, sent as `Authorization: Bearer` and
    /// `x-api-key`. The client's own `Authorization` is never passed on.
    pub fn api_key(mut self, key: &str) -> Backend {
        self.api_key = Some(key.to_owned());
        self
    }

    /// The key the engine asks for, read from `path` (white space around
    /// it left out), sent as [`api_key`](Self::api_key) is. The
    /// configuration then holds no key, and neither does the gateway's
    /// heap: [`Builder::build`] opens the file and keeps it open, and each
    /// worker reads the key from it once, by position, into its thread's
    /// key vault (giong-tls's: pages out of the kernel's direct map where
    /// `memfd_secret` is allowed, behind a memory protection key where the
    /// CPU has PKU), so the copy the gateway keeps is not on its heap. A
    /// sealed gateway ([`Builder::seal`]) can still read it, from the file
    /// it has open.
    ///
    /// The limits: each request to the engine carries the key in its
    /// headers, so a copy is in the request's buffers while it is sent,
    /// and stays in that memory until something else is written there (a
    /// freed buffer is not wiped). On a worker whose vault has no memory
    /// the key is kept on the heap. Code that runs in the gateway can read
    /// the key as the gateway does.
    pub fn api_key_file(mut self, path: impl AsRef<std::path::Path>) -> Backend {
        self.api_key_file = Some(path.as_ref().to_owned());
        self
    }

    /// Has the gateway start the engine itself, when a request for its
    /// model comes, and stop it (see [`Launch`]). Its URL may then have
    /// `{port}` for a port the gateway picks.
    pub fn launch(mut self, launch: Launch) -> Backend {
        self.launch = Some(launch);
        self
    }

    /// Whether the gateway marks a request for the provider's prompt cache
    /// when the client did not (default `false`): the one case where the
    /// gateway changes a request's body beyond its `model`. Only for
    /// [`Engine::Anthropic`] and [`Engine::OpenAi`]; [`Builder::build`]
    /// refuses it on another engine.
    ///
    /// For Anthropic's Messages API, a request with no `cache_control`
    /// anywhere is marked where the gateway has seen its prompt repeat.
    /// From the second request with the same tools and `system`, the last
    /// block of the `system` (or, without a `system`, the last tool) gets
    /// a `cache_control`, so that requests that share them read them from
    /// the cache. A request whose messages go on from those of a request
    /// sent before gets a top-level `cache_control` (Anthropic's automatic
    /// caching), so that each turn of a conversation reads the turns
    /// before it. A request that sets any `cache_control` itself goes on
    /// as it is. The gateway remembers what it sent since it started, as
    /// 16,384 digests in 128 KiB.
    ///
    /// For OpenAI's Chat Completions, a request without a
    /// `prompt_cache_key` gets one made from its tools and its leading
    /// system and developer messages, so that requests with that prefix
    /// are routed to the same cache.
    ///
    /// The cost: Anthropic charges a prompt written to the cache more than
    /// one it only reads (1.25 times the input price at the time of
    /// writing). A prompt sent only once is never marked, so it costs the
    /// same; a prompt sent exactly twice costs more with hints than
    /// without (the second request writes it and none reads it), and so
    /// does the new part of a conversation's last turn.
    pub fn cache_hints(mut self, on: bool) -> Backend {
        self.cache_hints = on;
        self
    }

    /// Whether a run of jobs ([`Jobs`](crate::Jobs)) may use the provider's
    /// batch API here (default `false`), for the jobs that allow it
    /// ([`Job::provider_may_store`](crate::Job::provider_may_store),
    /// [`Job::finish_within`](crate::Job::finish_within)): half the price at
    /// the time of writing, and an answer within a day. The requests of the
    /// gateway's clients are not affected. Only for [`Engine::Anthropic`]
    /// (its Message Batches API, for jobs in [`Api::Messages`](crate::Api))
    /// and [`Engine::OpenAi`] (its Batch API, for the other two);
    /// [`Builder::build`] refuses it on another engine.
    ///
    /// The provider keeps a batch's requests and answers until the run has
    /// recorded them and deleted the batch (Anthropic for 29 days when nobody
    /// does, OpenAI for 30), so it is not for data under a zero data retention agreement.
    #[cfg(feature = "jobs")]
    pub fn batch(mut self, on: bool) -> Backend {
        self.batch = on;
        self
    }
}

/// A model the gateway serves, under its name and its aliases, by one or
/// more backends.
///
/// ```
/// use giong_gateway::{Backend, Model};
///
/// let model = Model::new("qwen3-8b")
///     .alias("gpt-4o-mini")
///     .backend(Backend::url("http://127.0.0.1:8080").slots(4))
///     .backend(Backend::url("http://10.0.0.12:8080").slots(8));
/// # let _ = model;
/// ```
#[derive(Debug, Clone)]
pub struct Model {
    pub(crate) name: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) backends: Vec<Backend>,
    pub(crate) policy: Policy,
    pub(crate) requests_per_min: u32,
    pub(crate) tokens_per_min: u32,
    pub(crate) queue_order: QueueOrder,
    #[cfg(feature = "jobs")]
    pub(crate) price: Option<crate::Price>,
}

/// In what order a model's waiting requests get the slots that come free
/// ([`Model::queue_order`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum QueueOrder {
    /// The default: first come, first served.
    #[default]
    Fifo,
    /// Fair between API keys, by tokens: the next slot goes to the waiting
    /// request of the key that has had the fewest tokens served so far,
    /// prompt tokens counting 1 and answer tokens 2 (the Virtual Token
    /// Counter of Sheng et al., "Fairness in Serving Large Language
    /// Models", OSDI 2024). A key that comes back after a quiet spell
    /// starts level with the keys waiting then, not with the credit of
    /// its quiet time. Within a key, first come, first served. Needs API
    /// keys ([`Builder::api_key_sha256`]).
    ///
    /// A request is charged its prompt once, by an estimate (a token per 4
    /// bytes of its body), when it gets its slot; when its answer ends,
    /// the engine's `usage` takes the estimate's place, whichever is
    /// larger, and adds the answer's tokens. A request that comes to no
    /// answer (an engine's error) is charged nothing, and an answer with no
    /// `usage` keeps the estimate.
    ///
    /// The queue's room ([`Builder::queue`]'s `max_waiting`) is shared
    /// too: when it is full and the key that arrives would still have
    /// fewer requests waiting than the key with the most, the newest
    /// waiting request of that key is refused in its place
    /// (`GIONG-E4403`). One key's backlog can fill the queue, but not keep
    /// the other keys out of it.
    FairByKey,
}

impl QueueOrder {
    /// The order's name in a configuration file: `fifo` or `fair_by_key`.
    pub fn name(self) -> &'static str {
        match self {
            QueueOrder::Fifo => "fifo",
            QueueOrder::FairByKey => "fair_by_key",
        }
    }

    fn from_name(name: &str) -> Option<QueueOrder> {
        Some(match name {
            "fifo" => QueueOrder::Fifo,
            "fair_by_key" => QueueOrder::FairByKey,
            _ => return None,
        })
    }
}

/// How a model's requests are spread over its engines
/// ([`Model::policy`]). Whatever the policy, an engine gets no more
/// requests than it has slots, an engine that fails is set aside for a
/// while, and a request that had to wait goes to the first engine that
/// frees a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Policy {
    /// The default: a conversation goes back to the engine that read its
    /// last turn, which still holds that prompt in its cache and so starts
    /// answering sooner; a new one goes by consistent hashing of its first
    /// 512 bytes (most often a system prompt it shares with others), so
    /// conversations that start alike meet on one engine. Either way, an
    /// engine that would have more than 1.25 times its share (by slots) of
    /// the requests in flight (rounded up) is passed over (consistent
    /// hashing with bounded loads). For each model, the gateway remembers
    /// where the last 32 to 64 thousand blocks of 512 bytes of prompt went
    /// (16 to 32 MiB of prompts) in about 2 MiB of memory, and spends about
    /// 1.9 µs per 34 KB request cutting and looking up its prompt.
    #[default]
    PrefixAffinity,
    /// The engine with the smallest share of its slots taken.
    LeastLoaded,
    /// Each engine in turn, skipping those with no slot free.
    RoundRobin,
}

impl Policy {
    /// The policy's name in a configuration file: `prefix_affinity`,
    /// `least_loaded` or `round_robin`.
    pub fn name(self) -> &'static str {
        match self {
            Policy::PrefixAffinity => "prefix_affinity",
            Policy::LeastLoaded => "least_loaded",
            Policy::RoundRobin => "round_robin",
        }
    }

    fn from_name(name: &str) -> Option<Policy> {
        Some(match name {
            "prefix_affinity" => Policy::PrefixAffinity,
            "least_loaded" => Policy::LeastLoaded,
            "round_robin" => Policy::RoundRobin,
            _ => return None,
        })
    }
}

impl Model {
    /// A model clients ask for by `name`.
    pub fn new(name: &str) -> Model {
        Model {
            name: name.to_owned(),
            aliases: Vec::new(),
            backends: Vec::new(),
            policy: Policy::default(),
            requests_per_min: 0,
            tokens_per_min: 0,
            queue_order: QueueOrder::Fifo,
            #[cfg(feature = "jobs")]
            price: None,
        }
    }

    /// Another name clients may ask for it by, such as the name an agent
    /// sends by default.
    pub fn alias(mut self, name: &str) -> Model {
        self.aliases.push(name.to_owned());
        self
    }

    /// An engine that serves it.
    pub fn backend(mut self, backend: Backend) -> Model {
        self.backends.push(backend);
        self
    }

    /// How its requests are spread over its engines; default
    /// [`Policy::PrefixAffinity`].
    pub fn policy(mut self, policy: Policy) -> Model {
        self.policy = policy;
        self
    }

    /// At most `requests_per_min` requests and `tokens_per_min` tokens a
    /// minute for each API key ([`Builder::api_key_sha256`]), or for all
    /// callers together when the gateway has no keys; 0 leaves that one
    /// unlimited, and so does the default. The gateway's own jobs (`Jobs`,
    /// feature `jobs`) have the same limits, counted apart from its callers'.
    ///
    /// A request over the request limit is refused with `GIONG-E4405`, one
    /// over the token limit with `GIONG-E4406`, both with status `429` and
    /// a `retry-after` header. Each limit is a bucket that fills evenly
    /// over the minute and holds at most a minute's worth, so a burst of a
    /// minute's worth passes at once.
    ///
    /// Tokens are those the engine works on: the prompt's, less those it
    /// read from its prompt cache, and the answer's. A request is let in
    /// when the bucket holds its prompt's estimate (a token per 4 bytes of
    /// body, at most a minute's worth) and is charged it; when the answer
    /// ends, the charge is set right from the `usage` the engine reported.
    /// An answer with no `usage` keeps the estimate (an OpenAI stream has
    /// one only when the request asks for it with
    /// `"stream_options": {"include_usage": true}`).
    pub fn rate_limit(mut self, requests_per_min: u32, tokens_per_min: u32) -> Model {
        self.requests_per_min = requests_per_min;
        self.tokens_per_min = tokens_per_min;
        self
    }

    /// In what order its waiting requests get slots; default
    /// [`QueueOrder::Fifo`]. With [`QueueOrder::FairByKey`], a key that
    /// sends many long requests no longer makes the others wait behind
    /// them: each key gets its share of the engines' tokens while it has
    /// requests waiting. It changes only which waiting request goes next,
    /// never how many requests an engine gets.
    ///
    /// [`Builder::build`] refuses [`QueueOrder::FairByKey`] on a gateway
    /// without API keys with `GIONG-E4400`: every caller would be one key.
    pub fn queue_order(mut self, order: QueueOrder) -> Model {
        self.queue_order = order;
        self
    }

    /// What its tokens cost, for the cost a run of jobs reports
    /// ([`Report::cost`](crate::Report::cost)); without it a run reports
    /// tokens only. It changes nothing else.
    ///
    /// ```
    /// use giong_gateway::{Backend, Engine, Model, Price};
    ///
    /// let model = Model::new("extractor")
    ///     .backend(Backend::url("https://api.anthropic.com").engine(Engine::Anthropic))
    ///     .price(Price::per_mtok(4.0, 20.0).cache(5.0, 0.2));
    /// # let _ = model;
    /// ```
    #[cfg(feature = "jobs")]
    pub fn price(mut self, price: crate::Price) -> Model {
        self.price = Some(price);
        self
    }
}

/// The default of [`Builder::queue`]'s `max_waiting`.
pub const DEFAULT_MAX_WAITING: usize = 256;
/// The default of [`Builder::queue`]'s `max_wait`: 30 seconds.
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(30);
/// The default of [`Builder::max_body`]: 16 MiB, room for images.
pub const DEFAULT_MAX_BODY: usize = 16 << 20;

/// Builds a [`Gateway`](crate::Gateway).
///
/// ```
/// use std::time::Duration;
/// use giong_gateway::{Backend, Gateway, Model};
///
/// let gateway = Gateway::builder()
///     .model(Model::new("qwen3-8b").backend(Backend::url("http://127.0.0.1:8080").slots(4)))
///     .queue(512, Duration::from_secs(60))
///     .build()?;
/// # let _ = gateway;
/// # Ok::<(), giong_gateway::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Builder {
    pub(crate) models: Vec<Model>,
    pub(crate) max_waiting: usize,
    pub(crate) max_wait: Duration,
    pub(crate) max_body: usize,
    pub(crate) api_keys: Vec<String>,
    pub(crate) receipts: Option<crate::Receipts>,
    pub(crate) seal: bool,
}

impl Default for Builder {
    fn default() -> Builder {
        Builder {
            models: Vec::new(),
            api_keys: Vec::new(),
            receipts: None,
            seal: false,
            max_waiting: DEFAULT_MAX_WAITING,
            max_wait: DEFAULT_MAX_WAIT,
            max_body: DEFAULT_MAX_BODY,
        }
    }
}

impl Builder {
    /// Serves `model`.
    pub fn model(mut self, model: Model) -> Builder {
        self.models.push(model);
        self
    }

    /// The queue of each model: at most `max_waiting` requests wait for a
    /// slot (more are refused with `GIONG-E4403`), each at most `max_wait`
    /// (then refused with `GIONG-E4404`). Default 256 and 30 seconds.
    pub fn queue(mut self, max_waiting: usize, max_wait: Duration) -> Builder {
        self.max_waiting = max_waiting;
        self.max_wait = max_wait;
        self
    }

    /// The largest request body accepted, in bytes (default 16 MiB);
    /// larger ones get `413`.
    pub fn max_body(mut self, bytes: usize) -> Builder {
        self.max_body = bytes;
        self
    }

    /// An API key clients may call with, given as the SHA-256 of the key in
    /// 64 hex digits (`printf %s "$KEY" | sha256sum`), so the
    /// configuration holds no key itself. Call it once for each key.
    ///
    /// With keys, every route but `GET /health` needs one, sent as
    /// `Authorization: Bearer KEY` (OpenAI's clients) or `x-api-key: KEY`
    /// (Anthropic's); a request without one, or with another, is refused
    /// with `GIONG-E4407` and status `401`. Keys are compared by their
    /// digests, in constant time. Without keys, the gateway serves only on
    /// loopback addresses ([`Gateway::serve`](crate::Gateway::serve)).
    pub fn api_key_sha256(mut self, hex: &str) -> Builder {
        self.api_keys.push(hex.to_owned());
        self
    }

    /// Signs a receipt for every answer an engine gives, off by default.
    ///
    /// Each answer gets a number in its `giong-receipt` header. When it
    /// ends, its leaf (the SHA-256 of the request and of the answer the
    /// client got, the model, the engine's URL, the status, the tokens in
    /// and out from the answer's `usage`, the time) waits for the next
    /// batch: once a second the gateway puts the leaves of that second in a
    /// Merkle tree (RFC 6962) and signs the root once with ML-DSA-65
    /// (post-quantum, Gióng's own implementation in giong-tls). `GET
    /// /v1/receipts/{n}` answers receipt `n` as JSON, with its path to the
    /// root and the signature, for the last 100,000 receipts;
    /// `giong-gateway verify-receipt --public-key public-key.pem
    /// receipt.json` checks one offline. Every signed batch, with all its
    /// leaves, is appended as a JSON line to `receipts.jsonl` in the log
    /// folder, and the public key is written there as `public-key.pem`.
    ///
    /// Costs: two SHA-256 runs per answer (request and answer) and the
    /// signature of one batch a second, on a blocking thread. Leaves of the
    /// last second before the gateway stops are not signed.
    ///
    /// A number names one answer for good: the log folder's `numbers.json`
    /// holds the next receipt and batch numbers, and a gateway started
    /// again on the folder goes on from there (it sets a million
    /// or two receipt numbers aside, so a restart skips up to that many). The
    /// receipts of an earlier run are in the log only. One gateway writes
    /// a log folder at a time: two running on the same folder would give
    /// the same numbers.
    ///
    /// Any caller the gateway lets in can read any receipt by its number:
    /// the model, the engine's URL, the status, the tokens, the time and
    /// the hashes of another caller's request and answer (never their
    /// text). Numbers go up one by one.
    ///
    /// [`build`](Builder::build) reads the key and makes the folder:
    /// `GIONG-E4416` when it cannot.
    pub fn receipts(mut self, receipts: crate::Receipts) -> Builder {
        self.receipts = Some(receipts);
        self
    }

    /// Seals the gateway's process once it serves (off by default): the
    /// first [`Gateway::serve`](crate::Gateway::serve) to have bound its
    /// address calls `giong::sandbox::seal()`, and from then on the process
    /// cannot run a program, read another process, or open a file by its
    /// path (`~/.ssh`, a `.env`, a cloud token): Landlock and seccomp on
    /// every thread, checked by giong's self-proof. It keeps connecting to
    /// its engines, writing to the files it has open (signed receipts) and
    /// reading the key files it has open ([`Backend::api_key_file`]). It
    /// can also still open connections, as it must to reach its engines:
    /// the seal does not keep what the process holds from leaving over the
    /// network.
    ///
    /// The runtime must have a sandbox (`giong::Builder::sandbox`, with
    /// `FileAccess::None` and `Network::Connect`); the `giong-gateway`
    /// command sets one up when the configuration says `"seal": true`.
    /// Engines the gateway starts ([`Backend::launch`]) are started by a
    /// small process of its own, made when the gateway is built, before the
    /// seal: it starts and stops only the engines of the configuration,
    /// with their own command, arguments and environment, and nothing else
    /// the gateway asks.
    ///
    /// Linux only. Engine URLs must name their host by address
    /// (`127.0.0.1`, not `localhost`: a sealed process reads no
    /// `/etc/hosts`) and use `http://`. Serving fails with `GIONG-E4418`
    /// when the process cannot be sealed.
    pub fn seal(mut self, on: bool) -> Builder {
        self.seal = on;
        self
    }

    /// Checks the configuration and builds the gateway.
    ///
    /// # Errors
    ///
    /// `GIONG-E4400` naming what is wrong: no model, a model without a
    /// backend, a name or alias used twice, an empty name, a URL that is
    /// not `http://` or `https://` with a host, a backend with 0 slots, a
    /// price (feature `jobs`) that is not a number of 0 or more, an API key
    /// digest that is not 64 hex digits, [`QueueOrder::FairByKey`] without
    /// API keys, a backend with both an
    /// [`api_key`](Backend::api_key) and an
    /// [`api_key_file`](Backend::api_key_file), a key file that cannot be
    /// read or holds no key, a [`seal`](Self::seal) off Linux or with an
    /// engine URL that names its host or uses `https://`. `GIONG-E4416`
    /// when [`receipts`](Builder::receipts) cannot start.
    pub fn build(self) -> Result<crate::Gateway, Error> {
        self.check()?;
        crate::Gateway::from_builder(self)
    }

    fn check(&self) -> Result<(), Error> {
        let bad = |detail: String| Err(Error::new(ErrorKind::Config, detail));
        if self.models.is_empty() {
            return bad("the gateway has no model".into());
        }
        if self.seal && !cfg!(target_os = "linux") {
            return bad(
                "seal needs Linux (Landlock and seccomp): leave it off on this system".into(),
            );
        }
        for (i, hex) in self.api_keys.iter().enumerate() {
            if crate::auth::digest_from_hex(hex).is_none() {
                return bad(format!(
                    "API key digest {i} is not a SHA-256 in 64 hex digits (it has {} characters)",
                    hex.len()
                ));
            }
        }
        let mut names: Vec<&str> = Vec::new();
        for m in &self.models {
            for name in std::iter::once(&m.name).chain(&m.aliases) {
                if name.is_empty() {
                    return bad(format!("model \"{}\" has an empty name or alias", m.name));
                }
                if names.contains(&name.as_str()) {
                    return bad(format!("the name \"{name}\" is used twice"));
                }
                names.push(name);
            }
            if m.backends.is_empty() {
                return bad(format!("model \"{}\" has no backend", m.name));
            }
            #[cfg(feature = "jobs")]
            if m.price.is_some_and(|p| !p.is_valid()) {
                return bad(format!(
                    "model \"{}\" has a price that is not a number of 0 or more",
                    m.name
                ));
            }
            if m.queue_order == QueueOrder::FairByKey && self.api_keys.is_empty() {
                return bad(format!(
                    "model \"{}\": queue_order fair_by_key needs API keys (api_keys_sha256): \
                     without them every caller is one key",
                    m.name
                ));
            }
            for b in &m.backends {
                if b.api_key.is_some() && b.api_key_file.is_some() {
                    return bad(format!(
                        "model \"{}\": backend {} has both api_key and api_key_file: give one",
                        m.name, b.url
                    ));
                }
                if self.seal {
                    if let Some(why) = unsealable(&b.url) {
                        return bad(format!(
                            "model \"{}\": backend URL \"{}\" {why}",
                            m.name, b.url
                        ));
                    }
                }
                check_url(&b.url).map_err(|why| {
                    Error::new(
                        ErrorKind::Config,
                        format!("model \"{}\": backend URL \"{}\" {why}", m.name, b.url),
                    )
                })?;
                if b.slots == 0 {
                    return bad(format!(
                        "model \"{}\": backend {} has 0 slots",
                        m.name, b.url
                    ));
                }
                if b.cache_hints && !b.engine.is_cloud() {
                    return bad(format!(
                        "model \"{}\": backend {} has cache_hints, which mark requests for \
                         the prompt cache of the engines openai and anthropic: its engine is {}",
                        m.name,
                        b.url,
                        b.engine.name()
                    ));
                }
                #[cfg(feature = "jobs")]
                if b.batch && !b.engine.is_cloud() {
                    return bad(format!(
                        "model \"{}\": backend {} has batch, which is for the engines \
                         openai and anthropic: its engine is {}",
                        m.name,
                        b.url,
                        b.engine.name()
                    ));
                }
                match &b.launch {
                    None if b.url.contains("{port}") => {
                        return bad(format!(
                            "model \"{}\": backend {} has {{port}} in its URL but no launch: \
                             only an engine the gateway starts gets a port picked for it",
                            m.name, b.url
                        ));
                    }
                    None => {}
                    Some(l) => l.check().map_err(|why| {
                        Error::new(
                            ErrorKind::Config,
                            format!(
                                "model \"{}\": the launch of backend {} {why}",
                                m.name, b.url
                            ),
                        )
                    })?,
                }
            }
        }
        Ok(())
    }
}

/// Why a sealed gateway does not take `url`, if it does not: a host name
/// needs `/etc/hosts` or `/etc/resolv.conf`, and `https://` the system's
/// root certificates, files the seal closes. (A process that seals itself
/// can have both: `giong::sandbox::seal` reads them first.)
fn unsealable(url: &str) -> Option<&'static str> {
    let Some(rest) = url.strip_prefix("http://") else {
        return url.starts_with("https://").then_some(
            "uses https://, and a sealed gateway takes engines over http:// only: \
             reach the engine over http:// on a private address, or leave seal off",
        );
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    if host.parse::<std::net::IpAddr>().is_err() {
        return Some(
            "names its host, and a sealed gateway reads no /etc/hosts or /etc/resolv.conf: \
             give its address (127.0.0.1 for localhost)",
        );
    }
    None
}

/// Whether `url` is `http(s)://host[:port][/path]`, with no query, no
/// fragment and no user name.
fn check_url(url: &str) -> Result<(), &'static str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or("does not start with http:// or https://")?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err("has no host");
    }
    if host.contains('@') {
        return Err("has a user name; give the key with api_key");
    }
    if url.contains('?') || url.contains('#') {
        return Err("has a query or a fragment");
    }
    if url.bytes().any(|c| c <= b' ' || c == 0x7f) {
        return Err("has a space or a control character");
    }
    Ok(())
}

/// Reads the gateway's JSON configuration. Unknown fields are refused, so
/// a misspelt one is not silently ignored.
pub(crate) fn from_json(text: &[u8]) -> Result<Builder, Error> {
    let doc = giong_json::parse_bytes(text).map_err(|e| {
        Error::new(
            ErrorKind::Config,
            format!("the file is not valid JSON: {e}"),
        )
    })?;
    let mut b = Builder::default();
    let top = object(&doc, "the configuration")?;
    for (key, v) in top.iter() {
        match key.as_str() {
            "max_body_bytes" => b.max_body = number(v, "max_body_bytes")? as usize,
            "seal" => b.seal = v.as_bool().ok_or_else(|| wrong("seal", "true or false"))?,
            "queue" => {
                for (k, v) in object(v, "queue")?.iter() {
                    match k.as_str() {
                        "max_waiting" => b.max_waiting = number(v, "queue.max_waiting")? as usize,
                        "max_wait_ms" => {
                            b.max_wait = Duration::from_millis(number(v, "queue.max_wait_ms")?)
                        }
                        other => return unknown(&format!("queue.{other}")),
                    }
                }
            }
            "api_keys_sha256" => {
                let list = v
                    .as_array()
                    .ok_or_else(|| wrong("api_keys_sha256", "an array of strings"))?;
                for (j, k) in list.iter().enumerate() {
                    b.api_keys
                        .push(string(k, &format!("api_keys_sha256[{j}]"))?.to_owned());
                }
            }
            "receipts" => {
                let (mut key, mut log) = (None, None);
                for (k, v) in object(v, "receipts")?.iter() {
                    match k.as_str() {
                        "key" => key = Some(string(v, "receipts.key")?),
                        "log" => log = Some(string(v, "receipts.log")?),
                        other => return unknown(&format!("receipts.{other}")),
                    }
                }
                let (Some(key), Some(log)) = (key, log) else {
                    return Err(wrong("receipts", "an object with \"key\" and \"log\""));
                };
                b.receipts = Some(crate::Receipts::new(key, log));
            }
            "models" => {
                let list = v.as_array().ok_or_else(|| wrong("models", "an array"))?;
                for (i, m) in list.iter().enumerate() {
                    b.models.push(model(m, i)?);
                }
            }
            other => return unknown(other),
        }
    }
    Ok(b)
}

fn model(v: &Value, i: usize) -> Result<Model, Error> {
    let at = format!("models[{i}]");
    let mut m = Model::new("");
    let mut named = false;
    for (k, v) in object(v, &at)?.iter() {
        match k.as_str() {
            "name" => {
                m.name = string(v, &format!("{at}.name"))?.to_owned();
                named = true;
            }
            "aliases" => {
                let list = v
                    .as_array()
                    .ok_or_else(|| wrong(&format!("{at}.aliases"), "an array of strings"))?;
                for (j, a) in list.iter().enumerate() {
                    m.aliases
                        .push(string(a, &format!("{at}.aliases[{j}]"))?.to_owned());
                }
            }
            "policy" => {
                let here = format!("{at}.policy");
                m.policy = Policy::from_name(string(v, &here)?).ok_or_else(|| {
                    wrong(&here, "one of prefix_affinity, least_loaded, round_robin")
                })?;
            }
            "queue_order" => {
                let here = format!("{at}.queue_order");
                m.queue_order = QueueOrder::from_name(string(v, &here)?)
                    .ok_or_else(|| wrong(&here, "one of fifo, fair_by_key"))?;
            }
            "rate_limit" => {
                for (k, v) in object(v, &format!("{at}.rate_limit"))?.iter() {
                    let here = format!("{at}.rate_limit.{k}");
                    let n = u32::try_from(number(v, &here)?)
                        .map_err(|_| wrong(&here, "a number below 2^32"))?;
                    match k.as_str() {
                        "requests_per_min" => m.requests_per_min = n,
                        "tokens_per_min" => m.tokens_per_min = n,
                        _ => return unknown(&here),
                    }
                }
            }
            #[cfg(feature = "jobs")]
            "price" => m.price = Some(price(v, &format!("{at}.price"))?),
            "backends" => {
                let list = v
                    .as_array()
                    .ok_or_else(|| wrong(&format!("{at}.backends"), "an array"))?;
                for (j, b) in list.iter().enumerate() {
                    m.backends.push(backend(b, &format!("{at}.backends[{j}]"))?);
                }
            }
            other => return unknown(&format!("{at}.{other}")),
        }
    }
    if !named {
        return Err(Error::new(
            ErrorKind::Config,
            format!("{at} has no \"name\""),
        ));
    }
    Ok(m)
}

#[cfg(feature = "jobs")]
fn price(v: &Value, at: &str) -> Result<crate::Price, Error> {
    let (mut input, mut output, mut write, mut read) = (None, None, None, None);
    let mut batch = None;
    for (k, v) in object(v, at)?.iter() {
        let here = format!("{at}.{k}");
        let into = match k.as_str() {
            "input" => &mut input,
            "output" => &mut output,
            "cache_write" => &mut write,
            "cache_read" => &mut read,
            "batch_factor" => &mut batch,
            _ => return unknown(&here),
        };
        *into = Some(v.as_f64().ok_or_else(|| wrong(&here, "a number"))?);
    }
    let price = match (input, output) {
        (Some(input), Some(output)) => match batch {
            Some(f) => crate::Price::per_mtok(input, output).batch_factor(f),
            None => crate::Price::per_mtok(input, output),
        },
        _ => return Err(wrong(at, "an object with \"input\" and \"output\"")),
    };
    match (write, read) {
        (Some(write), Some(read)) => Ok(price.cache(write, read)),
        (None, None) => Ok(price),
        _ => Err(wrong(
            at,
            "an object with both \"cache_write\" and \"cache_read\", or neither",
        )),
    }
}

fn backend(v: &Value, at: &str) -> Result<Backend, Error> {
    let fields = object(v, at)?;
    let url = fields
        .get("url")
        .ok_or_else(|| Error::new(ErrorKind::Config, format!("{at} has no \"url\"")))?;
    let mut b = Backend::url(string(url, &format!("{at}.url"))?);
    for (k, v) in fields.iter() {
        let here = format!("{at}.{k}");
        match k.as_str() {
            "url" => {}
            "engine" => {
                let name = string(v, &here)?;
                b.engine = Engine::from_name(name).ok_or_else(|| {
                    wrong(
                        &here,
                        "one of auto, llama_cpp, ollama, mlx, vllm, sglang, openai_compatible, \
                         openai, anthropic",
                    )
                })?;
            }
            "engine_model" => b.engine_model = Some(string(v, &here)?.to_owned()),
            "slots" => {
                b.slots = u32::try_from(number(v, &here)?)
                    .map_err(|_| wrong(&here, "a number of slots below 2^32"))?
            }
            "api_key" => b.api_key = Some(string(v, &here)?.to_owned()),
            "api_key_file" => b.api_key_file = Some(string(v, &here)?.into()),
            "launch" => b.launch = Some(launch(v, &here)?),
            "cache_hints" => {
                b.cache_hints = v.as_bool().ok_or_else(|| wrong(&here, "true or false"))?
            }
            #[cfg(feature = "jobs")]
            "batch" => b.batch = v.as_bool().ok_or_else(|| wrong(&here, "true or false"))?,
            other => return unknown(&format!("{at}.{other}")),
        }
    }
    Ok(b)
}

fn launch(v: &Value, at: &str) -> Result<Launch, Error> {
    let fields = object(v, at)?;
    let command = fields
        .get("command")
        .ok_or_else(|| Error::new(ErrorKind::Config, format!("{at} has no \"command\"")))?;
    let mut l = Launch::command(string(command, &format!("{at}.command"))?);
    for (k, v) in fields.iter() {
        let here = format!("{at}.{k}");
        match k.as_str() {
            "command" => {}
            "args" => {
                let items = v
                    .as_array()
                    .ok_or_else(|| wrong(&here, "an array of strings"))?;
                for (i, a) in items.iter().enumerate() {
                    l.args.push(string(a, &format!("{here}[{i}]"))?.to_owned());
                }
            }
            "env" => {
                for (name, value) in object(v, &here)?.iter() {
                    l = l.env(name, string(value, &format!("{here}.{name}"))?);
                }
            }
            "start_timeout_s" => {
                l.start_timeout = Duration::from_secs(number(v, &here)?);
            }
            "idle_ttl_s" => l.idle_ttl = Some(Duration::from_secs(number(v, &here)?)),
            "exclusive_group" => l.group = Some(string(v, &here)?.to_owned()),
            other => return unknown(&format!("{at}.{other}")),
        }
    }
    Ok(l)
}

fn object<'a>(v: &'a Value, at: &str) -> Result<&'a giong_json::Map, Error> {
    v.as_object().ok_or_else(|| wrong(at, "an object"))
}

fn string<'a>(v: &'a Value, at: &str) -> Result<&'a str, Error> {
    v.as_str().ok_or_else(|| wrong(at, "a string"))
}

fn number(v: &Value, at: &str) -> Result<u64, Error> {
    v.as_u64()
        .ok_or_else(|| wrong(at, "a whole number of 0 or more"))
}

fn wrong(at: &str, what: &str) -> Error {
    Error::new(ErrorKind::Config, format!("{at} must be {what}"))
}

fn unknown<T>(at: &str) -> Result<T, Error> {
    Err(Error::new(
        ErrorKind::Config,
        format!("unknown field \"{at}\""),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "jobs")]
    #[test]
    fn a_price_is_read_and_checked() {
        use crate::Price;
        let read = |price: &str| {
            from_json(
                format!(
                    r#"{{"models": [{{"name": "m", "price": {price},
                         "backends": [{{"url": "http://127.0.0.1:8080"}}]}}]}}"#
                )
                .as_bytes(),
            )
        };
        let b = read(r#"{"input": 4, "output": 20.5}"#).unwrap();
        assert_eq!(b.models[0].price, Some(Price::per_mtok(4.0, 20.5)));
        let all = r#"{"input": 4, "output": 20, "cache_write": 5, "cache_read": 0.2}"#;
        let want = Price::per_mtok(4.0, 20.0).cache(5.0, 0.2);
        assert_eq!(read(all).unwrap().models[0].price, Some(want));
        for (price, why) in [
            (r#"{"input": 4}"#, "\"input\" and \"output\""),
            (r#"{"input": "4", "output": 20}"#, "must be a number"),
            (
                r#"{"input": 4, "output": 20, "cache_read": 1}"#,
                "or neither",
            ),
            (r#"{"input": 4, "output": 20, "batch": 1}"#, "unknown field"),
        ] {
            let e = read(price).err().unwrap();
            assert!(e.detail().contains(why), "{e}");
        }
        for price in [Price::per_mtok(-1.0, 2.0), Price::per_mtok(1.0, f64::NAN)] {
            let model = Model::new("m").backend(Backend::url("http://127.0.0.1:8080"));
            let e = Builder::default().model(model.price(price)).build();
            assert_eq!(e.err().unwrap().kind(), ErrorKind::Config);
        }
    }

    #[test]
    fn a_fair_queue_is_read_and_needs_api_keys() {
        let model = r#"{"name": "q", "queue_order": "fair_by_key",
                         "backends": [{"url": "http://127.0.0.1:8080"}]}"#;
        let b = from_json(format!(r#"{{"models": [{model}]}}"#).as_bytes()).unwrap();
        assert_eq!(b.models[0].queue_order, QueueOrder::FairByKey);
        let e = b.build().err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Config);
        assert!(e.detail().contains("needs API keys"), "{e}");
        let keyed = format!(
            r#"{{"api_keys_sha256": ["{}"], "models": [{model}]}}"#,
            "ab".repeat(32)
        );
        assert!(from_json(keyed.as_bytes()).unwrap().build().is_ok());
        let bad = r#"{"models": [{"name": "q", "queue_order": "lifo", "backends": []}]}"#;
        let e = from_json(bad.as_bytes()).err().unwrap();
        assert!(e.detail().contains("fifo, fair_by_key"), "{e}");
        assert_eq!(QueueOrder::default().name(), "fifo");
    }

    #[cfg(feature = "jobs")]
    #[test]
    fn batch_is_read_and_checked() {
        let read = |engine: &str, batch: &str| {
            from_json(
                format!(
                    r#"{{"models": [{{"name": "m", "price": {{"input": 4, "output": 20,
                        "batch_factor": 0.4}}, "backends": [{{"url": "https://x.test",
                        "engine": "{engine}", "batch": {batch}}}]}}]}}"#
                )
                .as_bytes(),
            )
        };
        let b = read("anthropic", "true").unwrap();
        assert!(b.models[0].backends[0].batch);
        let want = crate::Price::per_mtok(4.0, 20.0).batch_factor(0.4);
        assert_eq!(b.models[0].price, Some(want));
        assert!(b.build().is_ok());
        assert!(
            !Backend::url("https://x.test").batch,
            "off unless asked for"
        );
        let e = read("vllm", "true").unwrap().build().err().unwrap();
        assert!(e.detail().contains("has batch"), "{e}");
        let e = read("anthropic", "1").err().unwrap();
        assert!(e.detail().contains("true or false"), "{e}");
    }

    #[test]
    fn cloud_engines_and_cache_hints_are_read() {
        let b = from_json(
            br#"{"models": [{"name": "m", "backends": [
              {"url": "https://api.anthropic.com", "engine": "anthropic", "cache_hints": true},
              {"url": "https://api.openai.com", "engine": "openai"}]}]}"#,
        )
        .unwrap();
        let backends = &b.models[0].backends;
        assert_eq!(backends[0].engine, Engine::Anthropic);
        assert!(backends[0].cache_hints);
        assert_eq!(backends[1].engine, Engine::OpenAi);
        assert!(!backends[1].cache_hints, "off unless asked for");
        assert!(b.build().is_ok());
        for engine in [Engine::OpenAi, Engine::Anthropic] {
            assert_eq!(Engine::from_name(engine.name()), Some(engine));
            assert!(engine.is_cloud());
        }
        assert!(!Engine::OpenAi.speaks_anthropic());
        assert!(Engine::Anthropic.speaks_anthropic());
        assert!(!Engine::LlamaCpp.is_cloud());

        // Hints are the two providers' own: a local engine has no such cache.
        let local = Builder::default().model(
            Model::new("m").backend(
                Backend::url("http://127.0.0.1:8080")
                    .engine(Engine::Vllm)
                    .cache_hints(true),
            ),
        );
        let e = local.build().err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Config);
        assert!(e.detail().contains("has cache_hints"), "{e}");
        assert!(e.detail().contains("its engine is vllm"), "{e}");
        let e = from_json(
            br#"{"models": [{"name": "m", "backends": [
              {"url": "https://api.openai.com", "engine": "openai", "cache_hints": 1}]}]}"#,
        )
        .err()
        .unwrap();
        assert!(e.detail().contains("true or false"), "{e}");
    }

    #[test]
    fn a_seal_and_a_key_file_are_read() {
        let b = from_json(
            br#"{"seal": true, "models": [{"name": "q", "backends": [
              {"url": "http://127.0.0.1:8080", "api_key_file": "/run/secrets/engine"}]}]}"#,
        )
        .unwrap();
        assert!(b.seal);
        let file = b.models[0].backends[0].api_key_file.as_deref();
        assert_eq!(file, Some(std::path::Path::new("/run/secrets/engine")));
        // The file is opened when the gateway is built.
        let e = b.build().err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Config);
        let opened = e.detail().contains("/run/secrets/engine cannot be opened");
        assert!(opened || !cfg!(target_os = "linux"), "{e}");
        let e = from_json(br#"{"seal": "yes", "models": []}"#)
            .err()
            .unwrap();
        assert!(e.detail().contains("true or false"), "{e}");
        let both = Builder::default().model(
            Model::new("q").backend(
                Backend::url("http://127.0.0.1:8080")
                    .api_key("k")
                    .api_key_file("/nonexistent"),
            ),
        );
        let e = both.build().err().unwrap();
        assert!(e.detail().contains("both api_key and api_key_file"), "{e}");
    }

    #[test]
    fn reads_a_launch() {
        let b = from_json(
            br#"{"models": [{ "name": "q", "backends": [
              { "url": "http://127.0.0.1:{port}", "engine": "llama_cpp", "slots": 4,
                "launch": { "command": "llama-server",
                            "args": ["-m", "/m/q.gguf", "--port", "{port}"],
                            "env": { "LLAMA_ARG_CTX_SIZE": "8192" },
                            "start_timeout_s": 120, "idle_ttl_s": 600,
                            "exclusive_group": "gpu" } } ] }]}"#,
        )
        .unwrap();
        let l = b.models[0].backends[0].launch.as_ref().unwrap();
        assert_eq!(l.program, "llama-server");
        assert_eq!(l.args, ["-m", "/m/q.gguf", "--port", "{port}"]);
        assert_eq!(
            l.env,
            [("LLAMA_ARG_CTX_SIZE".to_owned(), "8192".to_owned())]
        );
        assert_eq!(l.start_timeout, Duration::from_secs(120));
        assert_eq!(l.idle_ttl, Some(Duration::from_secs(600)));
        assert_eq!(l.group.as_deref(), Some("gpu"));
        for (json, error) in [
            (r#"{"launch": {}}"#, "has no \"command\""),
            (
                r#"{"launch": {"command": "x", "arg": []}}"#,
                "unknown field",
            ),
            (
                r#"{"launch": {"command": "x", "args": "-m"}}"#,
                "an array of strings",
            ),
            (
                r#"{"launch": {"command": "x", "idle_ttl_s": 0}}"#,
                "idle time",
            ),
        ] {
            let text = format!(
                r#"{{"models": [{{"name": "q", "backends": [{{"url": "http://h:1", "launch": {}}}]}}]}}"#,
                &json[11..json.len() - 1]
            );
            let e = from_json(text.as_bytes())
                .and_then(|b| b.build().map(drop))
                .unwrap_err();
            assert!(e.to_string().contains(error), "{json}: {e}");
        }
    }

    #[test]
    fn reads_a_full_file() {
        let b = from_json(
            br#"{
              "max_body_bytes": 1000,
              "queue": { "max_waiting": 3, "max_wait_ms": 1500 },
              "api_keys_sha256": ["9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"],
              "models": [
                { "name": "qwen3-8b", "aliases": ["gpt-4o-mini"], "policy": "round_robin",
                  "rate_limit": { "requests_per_min": 60, "tokens_per_min": 100000 },
                  "backends": [
                    { "url": "http://127.0.0.1:8080/", "engine": "llama_cpp", "slots": 4 },
                    { "url": "https://gpu.lan", "engine": "vllm", "engine_model": "Qwen/Qwen3-8B",
                      "api_key": "k" } ] } ]
            }"#,
        )
        .unwrap();
        assert_eq!((b.max_body, b.max_waiting), (1000, 3));
        assert_eq!(b.max_wait, Duration::from_millis(1500));
        let m = &b.models[0];
        assert_eq!(m.aliases, ["gpt-4o-mini"]);
        assert_eq!(m.policy, Policy::RoundRobin);
        assert_eq!((m.requests_per_min, m.tokens_per_min), (60, 100_000));
        assert_eq!(b.api_keys.len(), 1);
        assert_eq!(Model::new("m").policy, Policy::PrefixAffinity);
        assert_eq!(m.backends[0].url, "http://127.0.0.1:8080");
        assert_eq!(m.backends[0].slots, 4);
        assert_eq!(m.backends[1].engine, Engine::Vllm);
        assert_eq!(m.backends[1].engine_model.as_deref(), Some("Qwen/Qwen3-8B"));
        b.build().unwrap();
    }

    #[test]
    fn refuses_unknown_fields_and_bad_values() {
        for (text, says) in [
            (r#"{"modles": []}"#, "unknown field \"modles\""),
            (
                r#"{"models": [{"name": "m", "backend": []}]}"#,
                "\"models[0].backend\"",
            ),
            (r#"{"models": [{"backends": []}]}"#, "has no \"name\""),
            (
                r#"{"models": [{"name": "m", "backends": [{"url": "x", "engine": "gpt"}]}]}"#,
                "engine must be one of",
            ),
            (r#"{"queue": {"max_wait_ms": -1}}"#, "max_wait_ms must be"),
            (
                r#"{"models": [{"name": "m", "policy": "random"}]}"#,
                "models[0].policy must be one of prefix_affinity",
            ),
            (
                r#"{"models": [{"name": "m", "backends": [{}]}]}"#,
                "has no \"url\"",
            ),
            (
                r#"{"models": [{"name": "m", "rate_limit": {"requests": 1}}]}"#,
                "unknown field \"models[0].rate_limit.requests\"",
            ),
            (
                r#"{"models": [{"name": "m", "rate_limit": {"tokens_per_min": 4294967296}}]}"#,
                "tokens_per_min must be a number below 2^32",
            ),
            (
                r#"{"api_keys_sha256": "abc"}"#,
                "api_keys_sha256 must be an array",
            ),
        ] {
            let e = from_json(text.as_bytes()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config);
            assert!(e.detail().contains(says), "{text}: {}", e.detail());
        }
    }

    #[test]
    fn build_checks_names_backends_and_urls() {
        let ok = || Backend::url("http://127.0.0.1:8080");
        for (b, says) in [
            (Builder::default(), "no model"),
            (Builder::default().model(Model::new("m")), "no backend"),
            (
                Builder::default()
                    .model(Model::new("m").backend(ok()))
                    .model(Model::new("n").alias("m").backend(ok())),
                "used twice",
            ),
            (
                Builder::default().model(Model::new("m").backend(Backend::url("ftp://x"))),
                "does not start with http",
            ),
            (
                Builder::default().model(Model::new("m").backend(Backend::url("http://u:p@x"))),
                "user name",
            ),
            (
                Builder::default().model(Model::new("m").backend(ok().slots(0))),
                "0 slots",
            ),
            (
                Builder::default()
                    .model(Model::new("m").backend(ok()))
                    .api_key_sha256("secret"),
                "API key digest 0 is not a SHA-256",
            ),
            (
                Builder::default()
                    .model(Model::new("m").backend(ok()))
                    .api_key_sha256(&"g".repeat(64)),
                "API key digest 0 is not a SHA-256",
            ),
        ] {
            let e = b.build().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config);
            assert!(e.detail().contains(says), "{}", e.detail());
        }
    }
}
