//! The gateway's front: the routes clients call, the forwarding of a
//! request to an engine, and errors written in the client's own API.

use std::cell::RefCell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use giong_http::client::{Client, ErrorKind as ClientErrorKind, StreamingResponse};
use giong_http::{Body, BodySender, Request, Response};

use crate::cloud;
use crate::error::{Error, ErrorKind};
use crate::health;
use crate::launch::{self, Phase};
use crate::limit::{self, Charge, Usage, UsageScan};
use crate::metrics::ModelMetrics;
use crate::pool::{Ask, Pool, Slot};
use crate::receipts;
use crate::scan;
use crate::translate;
use crate::{Backend, Engine, Gateway, Inner, ModelState};

/// How long an engine may take to begin its answer, and to send each later
/// piece of a streamed one. A long answer without streaming begins only
/// when it is complete, so this is generous: 10 minutes.
pub(crate) const ENGINE_TIMEOUT: Duration = Duration::from_secs(600);

/// The most of a non-streamed answer the gateway holds: 64 MiB (an answer
/// with embeddings of a long batch is the largest).
const MAX_WHOLE_ANSWER: usize = 64 << 20;

/// Which API a request is in, which decides how its errors are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Api {
    OpenAi,
    Anthropic,
}

/// Request headers passed on to the engine; any other is dropped
/// (`Authorization` above all: the engine gets the backend's key).
const PASS_REQUEST: &[&str] = &[
    "content-type",
    "accept",
    "anthropic-version",
    "anthropic-beta",
    "x-request-id",
];

/// Response headers passed back to the client.
const PASS_RESPONSE: &[&str] = &[
    "content-type",
    "cache-control",
    "content-encoding",
    "retry-after",
    "x-request-id",
    "request-id",
];

thread_local! {
    /// The client of this worker: connections to engines are kept alive
    /// per worker, as giong's tasks are.
    static CLIENT: RefCell<Option<Client>> = const { RefCell::new(None) };
}

pub(crate) fn client() -> Client {
    CLIENT.with(|c| {
        c.borrow_mut()
            .get_or_insert_with(|| {
                Client::builder()
                    .timeout(ENGINE_TIMEOUT)
                    .max_connections_per_host(4096)
                    .redirects(0)
                    .decompress(false)
                    .user_agent(concat!("giong-gateway/", env!("CARGO_PKG_VERSION")))
                    .build()
            })
            .clone()
    })
}

impl Gateway {
    /// Answers one request: what [`serve`](Self::serve) does for each, for
    /// a gateway mounted inside another giong-http or giong-web service.
    ///
    /// Routes: `POST /v1/chat/completions`, `/v1/completions`,
    /// `/v1/embeddings` and `/v1/responses` (OpenAI; also without `/v1`),
    /// `POST /v1/messages`
    /// and `/v1/messages/count_tokens` (Anthropic), `GET /v1/models` and
    /// `/v1/models/{name}` (in Anthropic's form when the request has an
    /// `anthropic-version` header), `GET /v1/gateway/status`, `GET /metrics`
    /// (Prometheus' text format, or OpenMetrics when the scraper asks for
    /// it; the families are listed in the crate's README) and
    /// `GET /health`.
    ///
    /// Cancel safe: dropped while it waits for a slot, the request leaves
    /// the queue; dropped while it waits for the engine, the connection to
    /// the engine is closed, which stops the engine's work on it.
    pub async fn handle(&self, req: Request) -> Response {
        let started = Instant::now();
        let inner = &*self.inner;
        let path = req.path();
        let anthropic_header = req.header("anthropic-version").is_some();
        // With keys, every route but the health check needs one.
        let key = if path == "/health" {
            0
        } else {
            match inner.keys.check(&req) {
                Ok(key) => key,
                Err(e) => {
                    inner.metrics.error(&e);
                    let api = if anthropic_header || path.starts_with("/v1/messages") {
                        Api::Anthropic
                    } else {
                        Api::OpenAi
                    };
                    return error_response(api, &e).header("www-authenticate", "Bearer");
                }
            }
        };
        let (upstream, api) = match path {
            "/v1/chat/completions" | "/chat/completions" => ("/v1/chat/completions", Api::OpenAi),
            "/v1/completions" | "/completions" => ("/v1/completions", Api::OpenAi),
            "/v1/embeddings" | "/embeddings" => ("/v1/embeddings", Api::OpenAi),
            "/v1/responses" | "/responses" => ("/v1/responses", Api::OpenAi),
            "/v1/messages" => ("/v1/messages", Api::Anthropic),
            "/v1/messages/count_tokens" => ("/v1/messages/count_tokens", Api::Anthropic),
            "/v1/models" | "/models" => {
                return match req.method() {
                    "GET" => models(inner, anthropic_header, None),
                    _ => method_not_allowed("GET"),
                };
            }
            "/health" => {
                return match req.method() {
                    "GET" | "HEAD" => Response::text("ok"),
                    _ => method_not_allowed("GET"),
                };
            }
            "/metrics" => {
                return match req.method() {
                    "GET" => {
                        let (text, content_type) =
                            crate::metrics::encode(inner, req.header_str("accept"));
                        Response::new(200)
                            .header("content-type", content_type)
                            .body(text)
                    }
                    _ => method_not_allowed("GET"),
                };
            }
            "/v1/gateway/status" => {
                return match req.method() {
                    "GET" => Response::json(self.status().to_json()),
                    _ => method_not_allowed("GET"),
                };
            }
            _ => {
                if let Some(n) = path.strip_prefix("/v1/receipts/") {
                    let api = if anthropic_header {
                        Api::Anthropic
                    } else {
                        Api::OpenAi
                    };
                    return match req.method() {
                        "GET" => receipt(inner, api, n),
                        _ => method_not_allowed("GET"),
                    };
                }
                if let Some(id) = path
                    .strip_prefix("/v1/models/")
                    .or_else(|| path.strip_prefix("/models/"))
                {
                    return match req.method() {
                        "GET" => models(inner, anthropic_header, Some(id)),
                        _ => method_not_allowed("GET"),
                    };
                }
                let api = if anthropic_header {
                    Api::Anthropic
                } else {
                    Api::OpenAi
                };
                return not_found(api, path);
            }
        };
        if req.method() != "POST" {
            return method_not_allowed("POST");
        }
        match forward(inner, api, upstream, &req, key, started, false).await {
            Ok(resp) => resp,
            Err(e) => {
                inner.metrics.error(&e);
                error_response(api, &e)
            }
        }
    }
}

/// Sends `req`, from the caller with API key `key` (or the
/// gateway's jobs, [`limit::jobs_place`]), to an engine of its
/// model and answers with the engine's answer; read `whole` before it is
/// given, also when the engine sent it in pieces.
pub(crate) async fn forward(
    inner: &Inner,
    api: Api,
    upstream: &str,
    req: &Request,
    key: usize,
    started: Instant,
    whole: bool,
) -> Result<Response, Error> {
    let body = req.body();
    let scanned = scan::scan(body).map_err(|e| {
        Error::new(
            ErrorKind::BadRequest,
            format!("{} (at byte {})", e.detail, e.at),
        )
    })?;
    let Some(name) = scanned.model.as_deref() else {
        return Err(Error::new(
            ErrorKind::BadRequest,
            "the request has no \"model\"",
        ));
    };
    let model = inner.model(name).ok_or_else(|| {
        Error::new(
            ErrorKind::UnknownModel,
            format!("no model \"{name}\" (served: {})", inner.names().join(", ")),
        )
    })?;
    let mut charge = match &model.limiter {
        Some(limiter) => {
            // Counting tokens is not answering: no tokens are charged.
            let estimate = if upstream == "/v1/messages/count_tokens" {
                0
            } else {
                limit::estimate(body.len())
            };
            Some(limiter.admit(key, estimate, &model.name)?)
        }
        None => None,
    };
    // A fair queue orders by key, charging each its prompt's estimate when
    // the request gets its slot.
    let ask = Ask {
        key,
        tokens: limit::estimate(body.len()),
    };
    let answered = answer(
        inner,
        model,
        api,
        upstream,
        req,
        &scanned,
        name,
        &mut charge,
        ask,
        started,
        whole,
    )
    .await;
    match &answered {
        Ok(resp) => model.metrics.answered(resp.status()),
        Err(e) => {
            model.metrics.answered(match api {
                Api::OpenAi => e.kind().status(),
                Api::Anthropic => e.kind().anthropic_type().1,
            });
            // The engine worked on nothing the client got: its tokens are
            // given back.
            if let Some(charge) = charge.take() {
                charge.settle(Some(0));
            }
        }
    }
    answered
}

/// A fair queue's charge for a request's prompt, made when the request got
/// its slot: given back when dropped, unless the request came to an answer
/// ([`Fare::keep`]).
struct Fare<'a> {
    pool: &'a Arc<Pool>,
    ask: Ask,
    kept: bool,
}

impl Fare<'_> {
    /// The request has an answer: the charge stays, for the answer's end
    /// to set right from the engine's usage.
    fn keep(mut self) -> (Arc<Pool>, Ask) {
        self.kept = true;
        (self.pool.clone(), self.ask)
    }
}

impl Drop for Fare<'_> {
    fn drop(&mut self) {
        if !self.kept {
            self.pool.refund(self.ask);
        }
    }
}

/// What the end of an answer settles: its rate limit charge, and its
/// model's metrics (time to first byte, duration, tokens).
pub(crate) struct Watch {
    started: Instant,
    metrics: Arc<ModelMetrics>,
    engine: usize,
    charge: Option<Charge>,
    /// The answer's signed receipt, when the gateway gives them, and the
    /// status it records.
    receipt: Option<(receipts::Pending, u16)>,
    /// A fair queue's pool, charged the answer's tokens for `ask`'s key.
    fair: Option<(Arc<Pool>, Ask)>,
}

impl Watch {
    /// The first byte of the answer is on its way to the client.
    fn first_byte(&self) {
        self.metrics.engines[self.engine]
            .first_byte
            .observe_duration(self.started.elapsed());
    }

    /// The answer ended, with this usage.
    fn end(self, usage: &Usage) {
        self.metrics.ended(self.started.elapsed(), usage);
        if let Some(charge) = self.charge {
            charge.settle(usage.worked());
        }
        let (computed, cached, output) = usage.parts();
        if let Some((pool, ask)) = self.fair {
            // Without a usage the estimate stands, and the answer counts
            // nothing.
            if usage.worked().is_some() {
                pool.settle(ask, computed + cached, output);
            }
        }
        if let Some((receipt, status)) = self.receipt {
            receipt.finish(status, computed + cached, output);
        }
    }

    /// `piece` of the answer is on its way to the client: the receipt's
    /// hash of the answer takes it in.
    fn sent(&self, piece: &[u8]) {
        if let Some((receipt, _)) = &self.receipt {
            receipt.sent(piece);
        }
    }

    /// The same, for an answer that ends in an error of the gateway:
    /// no receipt is made of it.
    fn without_receipt(mut self) -> Watch {
        self.receipt = None;
        self
    }

    /// The number of the answer's receipt, for its `giong-receipt` header.
    fn receipt_id(&self) -> Option<u64> {
        self.receipt.as_ref().map(|(r, _)| r.id)
    }

    /// A whole answer is ready: its first byte and its end at once. The
    /// receipt's hash has had what the client gets ([`Watch::sent`]).
    fn whole(self, answer: &[u8]) {
        self.first_byte();
        let mut usage = Usage::default();
        usage.note_in(answer);
        self.end(&usage);
    }
}

/// [`forward`] after the request was let in: waits for a slot, sends the
/// request (again to another engine if the first fails before answering)
/// and passes the answer on. `charge` is settled when the answer ends.
#[allow(clippy::too_many_arguments)]
async fn answer(
    inner: &Inner,
    model: &ModelState,
    api: Api,
    upstream: &str,
    req: &Request,
    scanned: &scan::Scanned,
    name: &str,
    charge: &mut Option<Charge>,
    ask: Ask,
    started: Instant,
    whole: bool,
) -> Result<Response, Error> {
    let body = req.body();
    let prompt = model.pool.prompt(body, &scanned.prompt);
    let mut barred = barred(model)?;
    if !model.launchers.is_empty() {
        start_engines(model, &barred).await?;
    }
    let mut waited = Instant::now();
    let take = |place, ask, barred: &[usize], max_wait| {
        let (prompt, barred) = (prompt.as_ref(), barred.to_vec());
        async move {
            let pool = &model.pool;
            pool.take_at(place, ask, prompt, &barred, inner.max_waiting, max_wait)
                .await
        }
    };
    // What is left of the request's queue time.
    let left = |waited: Instant| inner.max_wait.saturating_sub(waited.elapsed());
    let mut slot = take(None, ask, &barred, inner.max_wait).await?;
    let mut place = slot.place();
    model.metrics.queue_wait.observe_duration(waited.elapsed());
    // What a fair queue charged the key for that slot, given back unless
    // the request comes to an answer.
    let charged = || {
        let pool = &model.pool;
        let kept = false;
        pool.is_fair().then_some(Fare { pool, ask, kept })
    };
    let mut fare = charged();
    // The engines tried and failed, when the request is sent again.
    let mut tried = Vec::new();
    let (answer, backend, translate) = loop {
        let backend = &model.backends[slot.backend()];
        let translate = api == Api::Anthropic && !backend.engine.speaks_anthropic();
        let sent = send(
            req, body, scanned, name, model, backend, upstream, translate,
        )
        .await?;
        let mut refused = false;
        let failed = match sent {
            Ok(answer) if answer.status() == 401 && backend.engine.is_cloud() => {
                // The provider refused the backend's key, not the client's:
                // its answer is not the client's to read.
                refused_key(backend);
                refused = true;
                Failed::Error(cloud::key_refused(
                    &model.name,
                    backend.engine,
                    &backend.url,
                    backend.upstream_key.is_some(),
                ))
            }
            Ok(answer) if !matches!(answer.status(), 502..=504) => {
                if answer.status() == 401 {
                    // An engine someone runs: its 401 goes to the client.
                    refused_key(backend);
                }
                slot.succeeded();
                break (answer, backend, translate);
            }
            Ok(answer) if answer.status() == 503 => {
                // Loading its model, or failing? The answer is short: read it.
                let retry_after = answer.header("retry-after").map(str::to_owned);
                let content_type = answer.header("content-type").map(str::to_owned);
                match read_whole(answer, &backend.url).await {
                    Ok(whole) if health::is_loading(503, retry_after.as_deref(), &whole) => {
                        // Not a failure: the request waits for an engine
                        // again, within what is left of its queue time.
                        slot.loading(health::loading_wait(retry_after.as_deref()));
                        drop(slot);
                        slot = take(None, ask.again(), &barred, left(waited)).await?;
                        place = slot.place();
                        continue;
                    }
                    Ok(whole) => Failed::Read(content_type, whole),
                    Err(e) => Failed::Error(e),
                }
            }
            Ok(answer) => Failed::Answer(answer),
            Err(e) if giong::grant::is_refusal(&e) => {
                // The request's own capability grants let it ask for the
                // engine, and not go to any address of it. That says nothing of
                // the engine, which others may ask; the request goes to those
                // that are left, and waits for them as if there were no other:
                // at its place in line, with nothing charged to its key.
                barred.push(slot.backend());
                drop((fare.take(), slot));
                if barred.len() == model.backends.len() {
                    return Err(e);
                }
                if !model.launchers.is_empty() {
                    // The start of an engine is not time in the queue.
                    let since = Instant::now();
                    start_engines(model, &barred).await?;
                    waited += since.elapsed();
                }
                slot = take(place, ask, &barred, left(waited)).await?;
                fare = charged();
                continue;
            }
            Err(e) => Failed::Error(e),
        };
        // Nothing has reached the client yet: another engine may answer.
        if refused {
            slot.refused();
        } else {
            slot.failed();
        }
        tried.push(slot.backend());
        let skipped = [&tried[..], &barred].concat();
        let next = model.pool.try_take(prompt.as_ref(), &skipped);
        match (failed, next) {
            (_, Some(next)) => slot = next,
            // The last engine's answer is the client's.
            (Failed::Answer(answer), None) => break (answer, backend, translate),
            (Failed::Read(content_type, whole), None) => {
                // A 503 that was read whole to see whether it said loading.
                if let Some(charge) = charge.take() {
                    charge.settle(Some(0));
                }
                let watch = Watch {
                    started,
                    metrics: model.metrics.clone(),
                    engine: slot.backend(),
                    charge: None,
                    receipt: begin_receipt(inner, model, slot.backend(), body, 503),
                    fair: None,
                };
                drop(slot);
                let (resp, sent) = if translate {
                    let sent = translate::error(503, &whole);
                    (
                        Response::new(503).header("content-type", "application/json"),
                        sent,
                    )
                } else {
                    let resp = Response::new(503);
                    let resp = match content_type {
                        Some(t) => resp.header("content-type", t),
                        None => resp,
                    };
                    (resp, whole)
                };
                let resp = with_receipt(resp, &watch);
                watch.sent(&sent);
                watch.whole(b"");
                return Ok(resp.body(sent));
            }
            (Failed::Error(e), None) => return Err(e),
        }
    };
    if !(200..300).contains(&answer.status()) {
        // An engine's error worked on nothing.
        if let Some(charge) = charge.take() {
            charge.settle(Some(0));
        }
        fare = None;
    }
    let watch = Watch {
        started,
        metrics: model.metrics.clone(),
        engine: slot.backend(),
        charge: charge.take(),
        receipt: begin_receipt(inner, model, slot.backend(), body, answer.status()),
        fair: fare.take().map(Fare::keep),
    };
    if translate {
        return translated(
            answer,
            backend.url.as_str(),
            name,
            scanned.stream,
            slot,
            watch,
        )
        .await;
    }
    let mut resp = with_receipt(Response::new(answer.status()), &watch);
    for &name in PASS_RESPONSE {
        if let Some(v) = answer.header(name) {
            resp = resp.header(name, v);
        }
    }
    let event_stream = answer
        .header("content-type")
        .is_some_and(|t| t.starts_with("text/event-stream"));
    let pieces = scanned.stream || event_stream || answer.header("content-length").is_none();
    // Only a job asks for it whole: without them this is not in the way.
    if pieces && !(cfg!(feature = "jobs") && whole) {
        let (tx, body) = Body::channel();
        giong::spawn(pump(answer, tx, slot, None, watch));
        return Ok(resp.body(body));
    }
    let whole = read_whole(answer, &backend.url).await?;
    drop(slot);
    watch.sent(&whole);
    watch.whole(&whole);
    Ok(resp.body(whole))
}

/// `backend`'s engine answered `401` to its key: a key file is read again
/// for the next request, in case it holds a new key by then.
fn refused_key(backend: &Backend) {
    if let Some(key) = &backend.upstream_key {
        key.forget();
    }
}

/// A receipt for the answer of `model`'s engine `engine` to the request
/// `body`, when the gateway gives receipts.
fn begin_receipt(
    inner: &Inner,
    model: &ModelState,
    engine: usize,
    body: &[u8],
    status: u16,
) -> Option<(receipts::Pending, u16)> {
    let book = inner.receipts.as_ref()?;
    let (name, urls) = &model.receipt_names;
    Some((book.begin(body, name.clone(), urls[engine].clone()), status))
}

/// `resp` with the `giong-receipt` header of `watch`'s receipt, if any.
fn with_receipt(resp: Response, watch: &Watch) -> Response {
    match watch.receipt_id() {
        Some(id) => resp.header("giong-receipt", id.to_string()),
        None => resp,
    }
}

/// `GET /v1/receipts/{n}`: receipt `n` as JSON (`GIONG-E4417` when the
/// gateway does not have it, `404` when it gives no receipts).
fn receipt(inner: &Inner, api: Api, n: &str) -> Response {
    let Some(book) = &inner.receipts else {
        return not_found(api, &format!("/v1/receipts/{n}"));
    };
    let found = match n.parse::<u64>() {
        Ok(id) => book.receipt(id),
        Err(_) => Err(Error::new(
            ErrorKind::NoReceipt,
            format!("\"{n}\" is not a receipt number"),
        )),
    };
    match found {
        Ok(json) => Response::json(json),
        Err(e) => {
            inner.metrics.error(&e);
            error_response(api, &e)
        }
    }
}

/// The engines of `model` that the request may not ask: its own capability
/// grants keep it from their names. The refusal if that is all of them.
fn barred(model: &ModelState) -> Result<Vec<usize>, Error> {
    if !giong::companion::active() {
        return Ok(Vec::new());
    }
    let urls = || model.backends.iter().map(|b| &b.url);
    let all = urls().enumerate();
    let barred: Vec<usize> = all
        .filter(|(_, url)| !launch::may_ask(url))
        .map(|(b, _)| b)
        .collect();
    if barred.len() == model.backends.len() {
        for url in urls() {
            launch::check_url(url).map_err(|e| Error::because(ErrorKind::EngineFailed, url, e))?;
        }
    }
    Ok(barred)
}

/// Starts the engines of `model` that the gateway launches and that are
/// stopped, and, when none of the model's engines can answer yet, waits for
/// the first start to end. Its error when every start failed, or every
/// engine waits out its pause after failing (`GIONG-E4412` to `E4414`).
/// The engines in `barred` are not for the request, and none of them is started
/// for it: that would stop the others of an exclusive group for nothing.
async fn start_engines(model: &ModelState, barred: &[usize]) -> Result<(), Error> {
    let ours = || {
        model
            .launchers
            .iter()
            .filter(|l| !barred.contains(&l.backend()))
    };
    // An engine the gateway does not start may answer meanwhile.
    let mut usable = model.backends.len() - barred.len() > ours().count();
    // The first of those that may be over later. One that the gateway's own
    // capability grants do not let it start is not started later either.
    let mut error: Option<Error> = None;
    let mut keep = |e: Error| {
        let refused = giong::grant::is_refusal;
        if error
            .as_ref()
            .map_or(true, |old| refused(old) && !refused(&e))
        {
            error = Some(e);
        }
    };
    let mut starting = Vec::new();
    for l in ours() {
        l.touch();
        if matches!(l.phase(), Phase::Stopping) {
            // Stopping for being idle: start it again once it has stopped.
            l.after_stop().await;
        }
        if l.ensure_started() {
            if l.running() {
                usable = true;
            } else {
                starting.push(l);
            }
        } else if let Phase::Stopped { error: Some(e), .. } = l.phase() {
            keep(e);
        }
    }
    if usable {
        return Ok(());
    }
    for l in starting {
        match l.started().await {
            Ok(()) => return Ok(()),
            Err(e) => keep(e),
        }
    }
    Err(error.unwrap_or_else(|| {
        Error::new(
            ErrorKind::EngineLaunchFailed,
            format!(
                "model \"{}\": no engine of it is running or starting",
                model.name
            ),
        )
    }))
}

/// How an engine failed a request that may go to another engine. One
/// lives for a moment on the stack of a failed attempt: not worth a box.
#[allow(clippy::large_enum_variant)]
enum Failed {
    /// Its answer, `502` or `504`, not read yet.
    Answer(StreamingResponse),
    /// A `503` that did not say it was loading: its content type and body.
    Read(Option<String>, Vec<u8>),
    /// It could not be reached, or its answer could not be read.
    Error(Error),
}

/// `body`, a request to `path` for the model `name`, as `backend` gets it:
/// with its own name for the model, and marked for the provider's prompt
/// cache when the backend asks for that. Nothing else in it changes.
pub(crate) fn for_engine(
    backend: &Backend,
    name: &str,
    path: &str,
    body: &[u8],
    scanned: &scan::Scanned,
) -> Vec<u8> {
    let mut edits = Vec::new();
    if backend.cache_hints {
        cloud::hints(backend.engine, path, body, scanned, &mut edits);
    }
    let renamed = match (&backend.engine_model, &scanned.model_span) {
        (Some(engine_model), Some(span)) if engine_model != name => {
            Some((span.clone(), engine_model))
        }
        _ => None,
    };
    match renamed {
        Some((span, engine_model)) if edits.is_empty() => {
            scan::replace_model(body, span, engine_model)
        }
        Some((span, engine_model)) => {
            let mut quoted = String::with_capacity(engine_model.len() + 2);
            giong_json::write_str(&mut quoted, engine_model);
            edits.push(scan::Edit {
                at: span,
                with: quoted.into_bytes(),
            });
            scan::apply(body, edits)
        }
        None if edits.is_empty() => body.to_vec(),
        None => scan::apply(body, edits),
    }
}

/// Sends `req` to `backend`, translated when `translate`. The outer error
/// is the request's own fault, the same on any engine; the inner one is
/// the engine's, and another engine may do better.
#[allow(clippy::too_many_arguments)]
async fn send(
    req: &Request,
    body: &[u8],
    scanned: &scan::Scanned,
    name: &str,
    model: &ModelState,
    backend: &Backend,
    upstream: &str,
    translate: bool,
) -> Result<Result<StreamingResponse, Error>, Error> {
    // An Anthropic request for an engine that speaks only OpenAI's API is
    // translated, and so is its answer.
    if upstream == "/v1/responses" && backend.engine == Engine::Anthropic {
        return Err(Error::new(
            ErrorKind::Untranslatable,
            format!(
                "model \"{}\" is served by {} at {}, which has no Responses API",
                model.name,
                backend.engine.name(),
                backend.url
            ),
        ));
    }
    let (body, upstream) = if translate {
        if upstream == "/v1/messages/count_tokens" {
            return Err(Error::new(
                ErrorKind::Untranslatable,
                format!(
                    "model \"{}\" is served by {} at {}, which cannot count tokens without \
                     answering (OpenAI's API has no count_tokens)",
                    model.name,
                    backend.engine.name(),
                    backend.url
                ),
            ));
        }
        let body = translate::request(body, backend.engine_model.as_deref())?;
        let body = if backend.cache_hints {
            cloud::hint_translated(body)
        } else {
            body
        };
        (body, "/v1/chat/completions")
    } else {
        let body = for_engine(backend, name, upstream, body, scanned);
        (body, upstream)
    };
    let mut url = String::with_capacity(backend.url.len() + upstream.len());
    url.push_str(&backend.url);
    url.push_str(upstream);
    if let Some(q) = req.query() {
        url.push('?');
        url.push_str(q);
    }
    let mut out = client().post(&url);
    if translate {
        out = out.header("content-type", "application/json");
    } else {
        for &name in PASS_REQUEST {
            if let Some(v) = req.header_str(name) {
                out = out.header(name, v);
            }
        }
    }
    if cloud::needs_version(backend.engine, upstream) && req.header("anthropic-version").is_none() {
        out = out.header("anthropic-version", cloud::ANTHROPIC_VERSION);
    }
    if let Some(key) = &backend.upstream_key {
        let form = cloud::KeyForm::of(backend.engine, upstream);
        out = key.with(|key| form.put(out, key));
    }
    Ok(out
        .body(body)
        .send_streaming()
        .await
        .map_err(|e| engine_error(&backend.url, e)))
}

/// The answer to a translated request, in Anthropic's form: an engine's
/// error with its status, a whole message, or a stream of events.
async fn translated(
    answer: StreamingResponse,
    url: &str,
    model: &str,
    stream: bool,
    slot: Slot,
    watch: Watch,
) -> Result<Response, Error> {
    let status = answer.status();
    if !(200..300).contains(&status) {
        let whole = read_whole(answer, url).await?;
        drop(slot);
        let sent = translate::error(status, &whole);
        let resp = with_receipt(Response::new(status), &watch);
        watch.sent(&sent);
        watch.whole(b"");
        return Ok(resp.header("content-type", "application/json").body(sent));
    }
    let event_stream = answer
        .header("content-type")
        .is_some_and(|t| t.starts_with("text/event-stream"));
    if stream || event_stream {
        let resp = with_receipt(Response::new(200), &watch);
        let (tx, body) = Body::channel();
        giong::spawn(pump(
            answer,
            tx,
            slot,
            Some(translate::Stream::new(model)),
            watch,
        ));
        return Ok(resp
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .body(body));
    }
    let whole = read_whole(answer, url).await?;
    drop(slot);
    let sent = match translate::response(&whole, model) {
        Ok(sent) => sent,
        Err(e) => {
            // The engine worked on the answer: its tokens and its time
            // count. The client gets an error, which has no receipt.
            watch.without_receipt().whole(&whole);
            return Err(e);
        }
    };
    let resp = with_receipt(Response::new(200), &watch);
    watch.sent(&sent);
    watch.whole(&whole);
    Ok(resp.header("content-type", "application/json").body(sent))
}

/// Reads an answer with a length, up to [`MAX_WHOLE_ANSWER`].
pub(crate) async fn read_whole(mut answer: StreamingResponse, url: &str) -> Result<Vec<u8>, Error> {
    let mut whole = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(|e| engine_error(url, e))? {
        if whole.len() + piece.len() > MAX_WHOLE_ANSWER {
            return Err(Error::new(
                ErrorKind::EngineFailed,
                format!("{url} answered with more than {MAX_WHOLE_ANSWER} bytes"),
            ));
        }
        whole.extend_from_slice(&piece);
    }
    Ok(whole)
}

/// Copies a streamed answer to the client, piece by piece, translated by
/// `tr` if there is one, holding the engine's slot until it ends. When the
/// client goes away the answer is dropped, which closes the connection to
/// the engine: the engine stops generating and its slot comes free. The
/// `usage` in what the client gets settles `watch`.
async fn pump(
    mut answer: StreamingResponse,
    tx: BodySender,
    mut slot: Slot,
    mut tr: Option<translate::Stream>,
    watch: Watch,
) {
    let mut out = Vec::new();
    let mut sent = Sent {
        usage: UsageScan::default(),
        last: None,
        watch: &watch,
    };
    let broken = loop {
        // The next piece, or the client gone while waiting for it.
        let piece = {
            let mut next = pin!(answer.chunk());
            let mut gone = pin!(tx.closed());
            poll_fn(|cx| {
                if let Poll::Ready(p) = next.as_mut().poll(cx) {
                    return Poll::Ready(Some(p));
                }
                if gone.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            })
            .await
        };
        let piece = match piece {
            Some(Ok(Some(piece))) => piece,
            Some(Ok(None)) => {
                // The engine's answer ended: a translated one must have ended
                // properly too (GIONG-E4415 otherwise).
                let Some(tr) = tr.as_mut() else {
                    break false;
                };
                if tr.finish(&mut out).is_err() {
                    break true;
                }
                if !out.is_empty() {
                    sent.note(&out);
                    let _ = tx.send(std::mem::take(&mut out)).await;
                }
                break false;
            }
            // The engine broke off mid-answer (GIONG-E4415).
            Some(Err(_)) => break true,
            None => break false,
        };
        let delivered = match tr.as_mut() {
            None => {
                sent.note(&piece);
                tx.send(piece).await
            }
            Some(tr) => {
                if tr.feed(&piece, &mut out).is_err() {
                    break true;
                }
                if out.is_empty() {
                    Ok(())
                } else {
                    sent.note(&out);
                    tx.send(std::mem::take(&mut out)).await
                }
            }
        };
        if delivered.is_err() {
            break false;
        }
    };
    if broken {
        // The client cannot be told, since its answer has begun: its body
        // ends incomplete, and the status counts it.
        slot.note_broken();
        tx.abort();
    }
    drop(answer);
    drop(slot);
    let usage = sent.usage.usage();
    watch.end(&usage);
}

/// What [`pump`] has sent so far: the usage in it, and when the last piece
/// went (for the gaps between pieces).
struct Sent<'a> {
    usage: UsageScan,
    last: Option<Instant>,
    watch: &'a Watch,
}

impl Sent<'_> {
    /// `piece` is about to go to the client.
    fn note(&mut self, piece: &[u8]) {
        self.usage.feed(piece);
        self.watch.sent(piece);
        let now = Instant::now();
        match self.last {
            None => self.watch.first_byte(),
            Some(last) => self
                .watch
                .metrics
                .gap
                .observe_duration(now.saturating_duration_since(last)),
        }
        self.last = Some(now);
    }
}

pub(crate) fn engine_error(url: &str, e: giong_http::client::Error) -> Error {
    match e.kind() {
        ClientErrorKind::Timeout => {
            let what = format!("{url} sent nothing within {ENGINE_TIMEOUT:?}");
            Error::because(ErrorKind::EngineTimeout, what, e)
        }
        _ => Error::because(ErrorKind::EngineFailed, url, e),
    }
}

/// An error written as the client's API writes its own.
pub(crate) fn error_response(api: Api, e: &Error) -> Response {
    let message = e.for_client().to_string();
    let code = e.code();
    let mut body = String::with_capacity(message.len() + 128);
    let status = match api {
        Api::OpenAi => {
            body.push_str("{\"error\":{\"message\":");
            giong_json::write_str(&mut body, &message);
            body.push_str(",\"type\":\"");
            body.push_str(e.kind().openai_type());
            body.push_str("\",\"param\":null,\"code\":\"");
            body.push_str(&code);
            body.push_str("\"}}");
            e.kind().status()
        }
        Api::Anthropic => {
            let (kind, status) = e.kind().anthropic_type();
            body.push_str("{\"type\":\"error\",\"error\":{\"type\":\"");
            body.push_str(kind);
            body.push_str("\",\"message\":");
            giong_json::write_str(&mut body, &message);
            body.push_str("}}");
            status
        }
    };
    let mut resp = Response::new(status)
        .header("content-type", "application/json")
        .header("giong-error", &code);
    if let Some(secs) = e.retry_after_secs() {
        resp = resp.header("retry-after", secs.to_string());
    } else if matches!(
        e.kind(),
        ErrorKind::NoHealthyEngine | ErrorKind::QueueFull | ErrorKind::QueueTimeout
    ) {
        resp = resp.header("retry-after", "1");
    }
    resp.body(body)
}

fn not_found(api: Api, path: &str) -> Response {
    let message = format!("no route {path}");
    let mut body = String::new();
    match api {
        Api::OpenAi => {
            body.push_str("{\"error\":{\"message\":");
            giong_json::write_str(&mut body, &message);
            body.push_str(",\"type\":\"invalid_request_error\",\"param\":null,\"code\":null}}");
        }
        Api::Anthropic => {
            body.push_str(
                "{\"type\":\"error\",\"error\":{\"type\":\"not_found_error\",\"message\":",
            );
            giong_json::write_str(&mut body, &message);
            body.push_str("}}");
        }
    }
    Response::new(404)
        .header("content-type", "application/json")
        .body(body)
}

fn method_not_allowed(allow: &str) -> Response {
    Response::new(405).header("allow", allow)
}

/// `GET /v1/models` and `/v1/models/{id}`: every name and alias, in the
/// OpenAI form, or in the Anthropic one.
fn models(inner: &Inner, anthropic: bool, one: Option<&str>) -> Response {
    let entry = |out: &mut String, id: &str| {
        if anthropic {
            out.push_str("{\"type\":\"model\",\"id\":");
            giong_json::write_str(out, id);
            out.push_str(",\"display_name\":");
            giong_json::write_str(out, id);
            out.push_str(",\"created_at\":\"1970-01-01T00:00:00Z\"}");
        } else {
            out.push_str("{\"id\":");
            giong_json::write_str(out, id);
            out.push_str(",\"object\":\"model\",\"created\":0,\"owned_by\":\"giong-gateway\"}");
        }
    };
    let names = inner.names();
    if let Some(id) = one {
        if !names.contains(&id) {
            let api = if anthropic {
                Api::Anthropic
            } else {
                Api::OpenAi
            };
            let e = Error::new(
                ErrorKind::UnknownModel,
                format!("no model \"{id}\" (served: {})", names.join(", ")),
            );
            return error_response(api, &e);
        }
        let mut out = String::new();
        entry(&mut out, id);
        return Response::json(out);
    }
    let mut out = String::from(if anthropic {
        "{\"data\":["
    } else {
        "{\"object\":\"list\",\"data\":["
    });
    for (i, id) in names.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        entry(&mut out, id);
    }
    out.push(']');
    if anthropic {
        out.push_str(",\"has_more\":false,\"first_id\":");
        giong_json::write_str(&mut out, names.first().copied().unwrap_or(""));
        out.push_str(",\"last_id\":");
        giong_json::write_str(&mut out, names.last().copied().unwrap_or(""));
    }
    out.push('}');
    Response::json(out)
}
