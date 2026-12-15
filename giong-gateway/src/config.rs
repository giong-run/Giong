//! What the gateway serves: models, their backends, the queue and limits,
//! built in code ([`Builder`]) or read from a JSON file
//! ([`Gateway::from_config`](crate::Gateway::from_config)).

use std::time::Duration;

use giong_json::Value;

use crate::error::{Error, ErrorKind};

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
}

impl Engine {
    /// Whether the engine answers `/v1/messages` itself.
    pub(crate) fn speaks_anthropic(self) -> bool {
        !matches!(self, Engine::Mlx | Engine::OpenAiCompatible)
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
}

impl Default for Builder {
    fn default() -> Builder {
        Builder {
            models: Vec::new(),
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

    /// Checks the configuration and builds the gateway.
    ///
    /// # Errors
    ///
    /// `GIONG-E4400` naming what is wrong: no model, a model without a
    /// backend, a name or alias used twice, an empty name, a URL that is
    /// not `http://` or `https://` with a host, a backend with 0 slots.
    pub fn build(self) -> Result<crate::Gateway, Error> {
        self.check()?;
        Ok(crate::Gateway::from_builder(self))
    }

    fn check(&self) -> Result<(), Error> {
        let bad = |detail: String| Err(Error::new(ErrorKind::Config, detail));
        if self.models.is_empty() {
            return bad("the gateway has no model".into());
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
            for b in &m.backends {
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
            }
        }
        Ok(())
    }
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
                        "one of auto, llama_cpp, ollama, mlx, vllm, sglang, openai_compatible",
                    )
                })?;
            }
            "engine_model" => b.engine_model = Some(string(v, &here)?.to_owned()),
            "slots" => {
                b.slots = u32::try_from(number(v, &here)?)
                    .map_err(|_| wrong(&here, "a number of slots below 2^32"))?
            }
            "api_key" => b.api_key = Some(string(v, &here)?.to_owned()),
            other => return unknown(&format!("{at}.{other}")),
        }
    }
    Ok(b)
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

    #[test]
    fn reads_a_full_file() {
        let b = from_json(
            br#"{
              "max_body_bytes": 1000,
              "queue": { "max_waiting": 3, "max_wait_ms": 1500 },
              "models": [
                { "name": "qwen3-8b", "aliases": ["gpt-4o-mini"], "policy": "round_robin",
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
        ] {
            let e = b.build().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config);
            assert!(e.detail().contains(says), "{}", e.detail());
        }
    }
}
