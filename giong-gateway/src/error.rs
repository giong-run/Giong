//! The errors this crate raises, each with a `GIONG-E44xx` code.

use std::fmt;

use giong::companion::KeptRefusal;

/// What went wrong, in the gateway's configuration or with a request.
///
/// Every kind has a code (`GIONG-E4400` and up) and a page under
/// `docs/errors/` that says what causes it and how to fix it. Match on the
/// kind, never on the message text. A client of the gateway sees the code in
/// the `code` (OpenAI) or `message` (Anthropic) of the error it gets, and in
/// the `giong-error` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// `GIONG-E4400`: the configuration is not valid: a model without a
    /// backend, two models with one name, a URL that is not `http` or
    /// `https`, an unknown field in the configuration file, or an address
    /// the gateway cannot listen on.
    Config,
    /// `GIONG-E4401`: the request names a model the gateway does not serve.
    UnknownModel,
    /// `GIONG-E4402`: every engine of the model failed its last request
    /// (could not be reached, answered `502`, `503` or `504`, or broke a
    /// stream off) and is set aside for a while.
    NoHealthyEngine,
    /// `GIONG-E4403`: every slot of the model's engines is busy and its
    /// queue is full.
    QueueFull,
    /// `GIONG-E4404`: the request waited in the queue for longer than the
    /// gateway allows.
    QueueTimeout,
    /// `GIONG-E4405`: the API key (or, without keys, every caller) has
    /// sent the model all the requests its rate limit allows this minute.
    RateLimited,
    /// `GIONG-E4406`: the API key (or, without keys, every caller) has
    /// used the tokens the model's rate limit allows this minute.
    TokenRateLimited,
    /// `GIONG-E4407`: the request has no API key, or one that is not the
    /// gateway's; or the gateway was asked to listen on an address other
    /// machines can reach, without API keys.
    Unauthorized,
    /// `GIONG-E4408`: the request body is not a JSON object, or names no
    /// model, or its `stream` is not `true` or `false`.
    BadRequest,
    /// `GIONG-E4409`: the request is in an API the engine does not speak,
    /// and has something the engine's API cannot express.
    Untranslatable,
    /// `GIONG-E4410`: the engine could not be reached, broke the connection
    /// before its answer began, or gave an answer the gateway cannot
    /// translate.
    EngineFailed,
    /// `GIONG-E4411`: the engine sent no answer within the gateway's
    /// timeout.
    EngineTimeout,
    /// `GIONG-E4412`: an engine the gateway starts itself
    /// ([`Launch`](crate::Launch)) could not be started, or exited while
    /// starting or running.
    EngineLaunchFailed,
    /// `GIONG-E4413`: an engine the gateway started did not answer its
    /// health URL within its start timeout, and was stopped.
    EngineNotReady,
    /// `GIONG-E4414`: the command of an engine the gateway starts was not
    /// found.
    EngineNotFound,
    /// `GIONG-E4415`: the engine's streamed answer broke off in the middle.
    StreamBroken,
    /// `GIONG-E4416`: signed receipts
    /// ([`Builder::receipts`](crate::Builder::receipts)) cannot start: the
    /// signing key cannot be read or is not an ML-DSA-65 key, or the log
    /// folder cannot be written, or its `numbers.json` cannot be read.
    ReceiptsUnavailable,
    /// `GIONG-E4417`: `GET /v1/receipts/{n}` asked for a receipt the
    /// gateway does not have: not signed yet, older than those it keeps in
    /// memory, or never given out.
    NoReceipt,
    /// `GIONG-E4418`: the gateway was to seal its process
    /// ([`Builder::seal`](crate::Builder::seal)) and could not.
    SealFailed,
    /// `GIONG-E4420`: `giong-gateway epp` cannot read its `InferencePool`:
    /// there is none by that name, the pod's service account may not read
    /// it, it selects no pods or names no port, or its pods were not read
    /// yet.
    PoolUnreadable,
    /// `GIONG-E4421`: `giong-gateway epp` cannot use the Kubernetes API: it
    /// does not run in a pod (no service account token), the API server
    /// cannot be reached, or its answer is not what the API gives.
    KubernetesApiFailed,
    /// `GIONG-E4422`: the proxy sent `giong-gateway epp` an external
    /// processing message that is not valid, or out of order.
    InvalidProxyMessage,
    // A kind added after a release goes here, at the end, whatever its
    // code: the kinds before it keep their place.
    /// `GIONG-E4419`: a provider's own API ([`Engine::OpenAi`](crate::Engine::OpenAi),
    /// [`Engine::Anthropic`](crate::Engine::Anthropic)) answered `401` to
    /// the backend's API key, or the backend has none.
    UpstreamKeyRefused,
    /// `GIONG-E4423`: the folder of a run of jobs (`Jobs`, cargo feature
    /// `jobs`) cannot be read or written, is open already, or holds a log
    /// this version does not read.
    JobLogUnavailable,
    /// `GIONG-E4424`: a job was added to a run that has one with the same
    /// ID and another model, API or body.
    JobChanged,
    /// `GIONG-E4425`: a provider refused a whole batch of a run's jobs.
    BatchRefused,
}

impl ErrorKind {
    /// Every kind, in the order of their codes.
    pub const ALL: &'static [ErrorKind] = &[
        ErrorKind::Config,
        ErrorKind::UnknownModel,
        ErrorKind::NoHealthyEngine,
        ErrorKind::QueueFull,
        ErrorKind::QueueTimeout,
        ErrorKind::RateLimited,
        ErrorKind::TokenRateLimited,
        ErrorKind::Unauthorized,
        ErrorKind::BadRequest,
        ErrorKind::Untranslatable,
        ErrorKind::EngineFailed,
        ErrorKind::EngineTimeout,
        ErrorKind::EngineLaunchFailed,
        ErrorKind::EngineNotReady,
        ErrorKind::EngineNotFound,
        ErrorKind::StreamBroken,
        ErrorKind::ReceiptsUnavailable,
        ErrorKind::NoReceipt,
        ErrorKind::SealFailed,
        ErrorKind::UpstreamKeyRefused,
        ErrorKind::PoolUnreadable,
        ErrorKind::KubernetesApiFailed,
        ErrorKind::InvalidProxyMessage,
        ErrorKind::JobLogUnavailable,
        ErrorKind::JobChanged,
        ErrorKind::BatchRefused,
    ];

    /// The number in the kind's code: 4401 for `GIONG-E4401`.
    pub fn number(self) -> u16 {
        match self {
            ErrorKind::Config => 4400,
            ErrorKind::UnknownModel => 4401,
            ErrorKind::NoHealthyEngine => 4402,
            ErrorKind::QueueFull => 4403,
            ErrorKind::QueueTimeout => 4404,
            ErrorKind::RateLimited => 4405,
            ErrorKind::TokenRateLimited => 4406,
            ErrorKind::Unauthorized => 4407,
            ErrorKind::BadRequest => 4408,
            ErrorKind::Untranslatable => 4409,
            ErrorKind::EngineFailed => 4410,
            ErrorKind::EngineTimeout => 4411,
            ErrorKind::EngineLaunchFailed => 4412,
            ErrorKind::EngineNotReady => 4413,
            ErrorKind::EngineNotFound => 4414,
            ErrorKind::StreamBroken => 4415,
            ErrorKind::ReceiptsUnavailable => 4416,
            ErrorKind::NoReceipt => 4417,
            ErrorKind::SealFailed => 4418,
            ErrorKind::UpstreamKeyRefused => 4419,
            ErrorKind::PoolUnreadable => 4420,
            ErrorKind::KubernetesApiFailed => 4421,
            ErrorKind::InvalidProxyMessage => 4422,
            ErrorKind::JobLogUnavailable => 4423,
            ErrorKind::JobChanged => 4424,
            ErrorKind::BatchRefused => 4425,
        }
    }

    /// What went wrong, in a few words: the title of the kind's page.
    pub fn summary(self) -> &'static str {
        match self {
            ErrorKind::Config => "the gateway's configuration is not valid",
            ErrorKind::UnknownModel => "the gateway serves no model by this name",
            ErrorKind::NoHealthyEngine => "every engine of the model is failing",
            ErrorKind::QueueFull => "every engine is busy and the queue is full",
            ErrorKind::QueueTimeout => "the request waited too long for an engine",
            ErrorKind::RateLimited => "too many requests this minute",
            ErrorKind::TokenRateLimited => "too many tokens this minute",
            ErrorKind::Unauthorized => "no valid API key",
            ErrorKind::BadRequest => "the request is not one the gateway can route",
            ErrorKind::Untranslatable => {
                "the request has something the engine's API cannot express"
            }
            ErrorKind::EngineFailed => "the engine could not be reached or gave an unusable answer",
            ErrorKind::EngineTimeout => "the engine did not answer in time",
            ErrorKind::EngineLaunchFailed => "the engine could not be started, or exited",
            ErrorKind::EngineNotReady => "the engine started did not become ready in time",
            ErrorKind::EngineNotFound => "the engine's command was not found",
            ErrorKind::StreamBroken => "the engine's streamed answer broke off",
            ErrorKind::ReceiptsUnavailable => "signed receipts cannot start",
            ErrorKind::NoReceipt => "the gateway has no such receipt",
            ErrorKind::SealFailed => "the gateway's process could not be sealed",
            ErrorKind::UpstreamKeyRefused => "the provider refused the backend's API key",
            ErrorKind::PoolUnreadable => "the endpoint picker cannot read its inference pool",
            ErrorKind::KubernetesApiFailed => "the endpoint picker cannot use the Kubernetes API",
            ErrorKind::InvalidProxyMessage => {
                "the proxy sent the endpoint picker an invalid message"
            }
            ErrorKind::JobLogUnavailable => "the folder of a run of jobs cannot be used",
            ErrorKind::JobChanged => "a job with this ID is in the run with other content",
            ErrorKind::BatchRefused => "the provider refused a whole batch of jobs",
        }
    }

    fn fix(self) -> &'static str {
        match self {
            ErrorKind::Config => "correct the field the detail names",
            ErrorKind::UnknownModel => {
                "use a name from GET /v1/models, or add the model (or an alias) to the gateway"
            }
            ErrorKind::NoHealthyEngine => {
                "check the engines' logs and that they listen on the URLs the message names; the \
                 gateway tries each again by itself after the time it names"
            }
            ErrorKind::QueueFull => {
                "retry after a short wait; for more room, add slots or engines, or raise the \
                 queue's max_waiting"
            }
            ErrorKind::QueueTimeout => {
                "retry later; for shorter waits, add slots or engines, or raise the queue's \
                 max_wait"
            }
            ErrorKind::RateLimited | ErrorKind::TokenRateLimited => {
                "retry after the time the retry-after header gives; for more, raise the model's \
                 rate_limit or give the caller its own API key"
            }
            ErrorKind::Unauthorized => {
                "send one of the gateway's keys as `Authorization: Bearer KEY` or `x-api-key: \
                 KEY`; to serve other machines, give the gateway keys (api_keys_sha256) or \
                 listen on 127.0.0.1"
            }
            ErrorKind::BadRequest => {
                "send a JSON object with a \"model\" string, as the OpenAI and Anthropic APIs do"
            }
            ErrorKind::Untranslatable => {
                "leave out what the message names, send the request in the API the engine \
                 speaks (OpenAI for MLX and plain OpenAI-compatible servers), or serve the \
                 model with an engine that speaks both"
            }
            ErrorKind::EngineFailed => {
                "check that the engine runs and listens on the backend's URL (its log says why \
                 it stopped)"
            }
            ErrorKind::EngineTimeout => {
                "check the engine's log; a long answer without streaming may need \"stream\": true"
            }
            ErrorKind::StreamBroken => {
                "check the engine's log (it may have run out of memory or crashed); retry the \
                 request"
            }
            ErrorKind::EngineLaunchFailed => {
                "read the engine's output (the gateway's own stderr): a wrong argument, a model \
                 file that is not there, a port in use or too little memory; the gateway starts \
                 it again on the next request after a pause"
            }
            ErrorKind::EngineNotReady => {
                "read the engine's output; a large model may need a longer start timeout \
                 (Launch::start_timeout, launch.start_timeout_s), and the backend's engine must \
                 be right for its health URL"
            }
            ErrorKind::EngineNotFound => {
                "install the engine, or give the full path of its command (launch.command)"
            }
            ErrorKind::ReceiptsUnavailable => {
                "make an ML-DSA-65 key with `openssl genpkey -algorithm ML-DSA-65 -out \
                 receipt-key.pem` (OpenSSL 3.5 or newer), and give the gateway a log folder it \
                 can write to"
            }
            ErrorKind::NoReceipt => {
                "ask again after the retry-after header's second when it is not signed yet; \
                 an older receipt is in the batch lines of the log folder's receipts.jsonl"
            }
            ErrorKind::SealFailed => {
                "build the runtime with a sandbox (giong::Builder::sandbox, FileAccess::None, \
                 Network::Connect), or run the giong-gateway command, which does; on a kernel \
                 without seccomp filters, or in a container that forbids installing them, leave \
                 seal off"
            }
            ErrorKind::UpstreamKeyRefused => {
                "give the backend a key the provider accepts (api_key_file, or api_key): one \
                 that is not revoked or expired, of the organization and project the model is \
                 in. A key file written anew in place is read again after a refusal; a key \
                 in the configuration needs a restart"
            }
            ErrorKind::PoolUnreadable => {
                "name an InferencePool (inference.networking.k8s.io/v1) of the picker's own \
                 namespace that has a selector and a target port, and give the picker's \
                 service account a Role that may get and watch inferencepools and list and \
                 watch pods there; a request that comes before the pods were first read is \
                 answered 503 and may be tried again"
            }
            ErrorKind::KubernetesApiFailed => {
                "run the picker in a pod whose service account token is mounted \
                 (automountServiceAccountToken), and let it reach the API server \
                 (KUBERNETES_SERVICE_HOST, a NetworkPolicy that allows it); the picker keeps \
                 the pods it read last and tries again by itself"
            }
            ErrorKind::InvalidProxyMessage => {
                "configure the proxy's external processing filter as the Endpoint Picker \
                 Protocol asks: request headers sent, request and response bodies in \
                 FULL_DUPLEX_STREAMED mode, trailers sent; the proxy's own failure mode \
                 (the pool's endpointPickerRef.failureMode) decides what the request gets"
            }
            ErrorKind::JobLogUnavailable => {
                "give the run a folder of its own that this user can write, on a disk with \
                 room, and open it once at a time; after a failed write, open it again: what \
                 was recorded is kept"
            }
            ErrorKind::JobChanged => {
                "give changed work a new ID, or begin a new run in another folder"
            }
            ErrorKind::BatchRefused => {
                "look at what the provider said: credit, a limit of the account, or a key \
                 that may not use the batch API; then run again, or turn the backend's batch \
                 off to send the jobs one by one"
            }
        }
    }

    /// The HTTP status a client gets for this kind.
    pub(crate) fn status(self) -> u16 {
        match self {
            ErrorKind::Config
            | ErrorKind::ReceiptsUnavailable
            | ErrorKind::SealFailed
            | ErrorKind::JobLogUnavailable
            | ErrorKind::JobChanged => 500,
            ErrorKind::UnknownModel | ErrorKind::NoReceipt => 404,
            ErrorKind::NoHealthyEngine | ErrorKind::QueueFull | ErrorKind::QueueTimeout => 503,
            ErrorKind::RateLimited | ErrorKind::TokenRateLimited => 429,
            ErrorKind::Unauthorized => 401,
            ErrorKind::BadRequest | ErrorKind::Untranslatable => 400,
            ErrorKind::EngineFailed
            | ErrorKind::StreamBroken
            | ErrorKind::UpstreamKeyRefused
            | ErrorKind::BatchRefused => 502,
            ErrorKind::EngineTimeout => 504,
            ErrorKind::EngineLaunchFailed
            | ErrorKind::EngineNotReady
            | ErrorKind::EngineNotFound
            | ErrorKind::PoolUnreadable
            | ErrorKind::KubernetesApiFailed => 503,
            ErrorKind::InvalidProxyMessage => 500,
        }
    }

    /// The `error.type` of the OpenAI API for this kind.
    pub(crate) fn openai_type(self) -> &'static str {
        match self {
            ErrorKind::UnknownModel
            | ErrorKind::BadRequest
            | ErrorKind::Untranslatable
            | ErrorKind::NoReceipt => "invalid_request_error",
            ErrorKind::Unauthorized => "authentication_error",
            // OpenAI's own: the limit that was hit.
            ErrorKind::RateLimited => "requests",
            ErrorKind::TokenRateLimited => "tokens",
            ErrorKind::QueueFull | ErrorKind::QueueTimeout => "server_overloaded",
            _ => "server_error",
        }
    }

    /// The `error.type` of the Anthropic API for this kind, and the status
    /// it comes with there (Anthropic answers overload with 529).
    pub(crate) fn anthropic_type(self) -> (&'static str, u16) {
        match self {
            ErrorKind::UnknownModel | ErrorKind::NoReceipt => ("not_found_error", 404),
            ErrorKind::BadRequest | ErrorKind::Untranslatable => ("invalid_request_error", 400),
            ErrorKind::Unauthorized => ("authentication_error", 401),
            ErrorKind::RateLimited | ErrorKind::TokenRateLimited => ("rate_limit_error", 429),
            ErrorKind::QueueFull | ErrorKind::QueueTimeout => ("overloaded_error", 529),
            kind => ("api_error", kind.status()),
        }
    }
}

/// An error of the gateway: its kind and what exactly.
#[derive(Clone)]
pub struct Error {
    kind: ErrorKind,
    detail: String,
    /// Seconds a client should wait before it tries again.
    retry_after: Option<u32>,
    /// The refusal of a capability grant that it comes from, if it does: for
    /// [`giong::grant::is_refusal`]. It names rules of the grant, so it is in
    /// the text for the program, and in none for a client.
    refusal: KeptRefusal,
}

// By hand, and of all but the refusal: that there is one is in the detail.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.kind)
            .field("detail", &self.detail)
            .field("retry_after", &self.retry_after)
            .finish()
    }
}

impl PartialEq for Error {
    fn eq(&self, other: &Error) -> bool {
        (self.kind, &self.detail, self.retry_after)
            == (other.kind, &other.detail, other.retry_after)
    }
}

impl Eq for Error {}

impl Error {
    #[cold]
    pub(crate) fn new(kind: ErrorKind, detail: impl Into<String>) -> Error {
        Error {
            kind,
            detail: detail.into(),
            retry_after: None,
            refusal: KeptRefusal::NONE,
        }
    }

    /// An error of `what`, because of `e`.
    #[cold]
    pub(crate) fn because(
        kind: ErrorKind,
        what: impl fmt::Display,
        e: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Error {
        let e = e.into();
        let detail = match giong::companion::refusal_code(&*e) {
            Some(code) => format!("{what}: refused by a capability grant ({code})"),
            None => format!("{what}: {e}"),
        };
        let mut error = Error::new(kind, detail);
        error.refusal = KeptRefusal::of(e);
        error
    }

    /// Its text for a client of the gateway: without the refusal that it comes
    /// from, which says what else the grant allows.
    pub(crate) fn for_client(&self) -> impl fmt::Display + '_ {
        struct ForClient<'a>(&'a Error);
        impl fmt::Display for ForClient<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write(f, None)
            }
        }
        ForClient(self)
    }

    fn write(
        &self,
        f: &mut fmt::Formatter<'_>,
        refusal: Option<&dyn std::error::Error>,
    ) -> fmt::Result {
        let n = self.kind.number();
        let (summary, detail) = (self.kind.summary(), &self.detail);
        write!(f, "GIONG-E{n:04}: {summary}: {detail}")?;
        if let Some(refusal) = refusal {
            write!(f, ": {refusal}")?;
        }
        write!(
            f,
            ". Fix: {}. See \
             https://github.com/giong-run/Giong/blob/main/docs/errors/E{n:04}.md",
            self.kind.fix()
        )
    }

    /// The same error, telling the client to wait `secs` (rounded up to a
    /// whole second) before it tries again.
    pub(crate) fn retry_after(mut self, secs: f64) -> Error {
        self.retry_after = Some(secs.ceil().clamp(1.0, f64::from(u32::MAX)) as u32);
        self
    }

    /// The seconds a client should wait before trying again, when the
    /// error says (a rate limit's does).
    pub(crate) fn retry_after_secs(&self) -> Option<u32> {
        self.retry_after
    }

    /// What went wrong.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The code, such as `"GIONG-E4401"`.
    pub fn code(&self) -> String {
        format!("GIONG-E{:04}", self.kind.number())
    }

    /// What exactly, such as `no model "gpt-5" (served: qwen3-8b)`.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let refusal = self.refusal.source();
        self.write(f, refusal.map(|e| e as &dyn std::error::Error))
    }
}

impl std::error::Error for Error {
    /// The refusal of a capability grant that it comes from; no other cause
    /// is kept.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.refusal.source()
    }
}

impl From<Error> for std::io::Error {
    fn from(err: Error) -> std::io::Error {
        std::io::Error::other(err)
    }
}
