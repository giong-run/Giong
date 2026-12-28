//! With the `otlp` feature: the trace context of a request that the
//! [`Otlp`](crate::middleware::Otlp) middleware traced, and the exporter
//! that sends its spans to an OpenTelemetry collector.
//!
//! Spans are encoded as OTLP protobuf when the request ends, queued on the
//! worker that served it, and sent in batches by one task per worker with
//! giong-http's client (`POST /v1/traces`, `application/x-protobuf`). A
//! request never waits for the exporter: a full queue drops new spans.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::RandomState;
use std::fmt;
use std::future::{poll_fn, Future};
use std::hash::{BuildHasher, Hasher};
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use giong::companion::MadeUnder;
use giong::error::Code;
use giong::metrics::{Counter, Registry};
use giong_proto::wire::{
    len_delimited, put_bytes, put_fixed32, put_fixed64, put_tag, put_varint, varint_len, WireType,
};

use crate::json::JsonWriter;
use crate::log::Sink;

/// The trace context of a request: which trace it belongs to, the id of
/// the span the [`Otlp`](crate::middleware::Otlp) middleware made for it,
/// and whether that span is recorded. Read it with
/// [`Req::trace`](crate::Req::trace), and send
/// [`traceparent`](Self::traceparent) (and
/// [`tracestate`](Self::tracestate)) on calls to other services so that
/// their spans join the same trace.
///
/// ```
/// use giong_web::{Error, Req, Response};
///
/// async fn handler(req: Req) -> Result<Response, Error> {
///     let client = giong_http::client::Client::new();
///     let mut call = client.get("http://billing.internal/invoices");
///     if let Some(trace) = req.trace() {
///         call = call.header("traceparent", trace.traceparent());
///         if let Some(state) = trace.tracestate() {
///             call = call.header("tracestate", state);
///         }
///     }
///     # let _ = call;
///     Ok(Response::text("ok"))
/// }
/// ```
#[derive(Clone)]
pub struct TraceContext {
    /// `00-<trace id>-<span id>-<flags>`, W3C Trace Context: ASCII.
    traceparent: [u8; 55],
    tracestate: Option<Box<str>>,
    trace_id: [u8; 16],
    span_id: [u8; 8],
    parent: Option<[u8; 8]>,
    sampled: bool,
}

impl fmt::Debug for TraceContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceContext")
            .field("traceparent", &self.traceparent())
            .field("tracestate", &self.tracestate)
            .finish()
    }
}

impl TraceContext {
    /// The trace id: 32 lowercase hexadecimal digits.
    pub fn trace_id(&self) -> &str {
        &self.traceparent()[3..35]
    }

    /// The id of this request's span: 16 lowercase hexadecimal digits.
    pub fn span_id(&self) -> &str {
        &self.traceparent()[36..52]
    }

    /// Whether this request's span is recorded and exported.
    pub fn sampled(&self) -> bool {
        self.sampled
    }

    /// The `traceparent` header value to send on calls this request makes,
    /// naming this request's span as their parent.
    pub fn traceparent(&self) -> &str {
        // Written from hexadecimal digits and dashes only.
        std::str::from_utf8(&self.traceparent).unwrap_or("")
    }

    /// The `tracestate` header the request came with, to pass on, if it
    /// had a valid one.
    pub fn tracestate(&self) -> Option<&str> {
        self.tracestate.as_deref()
    }

    /// The context of a new span: a child of the incoming `traceparent`
    /// when it is valid, the root of a new trace otherwise.
    pub(crate) fn start(
        traceparent: Option<&[u8]>,
        tracestate: Option<&[u8]>,
        sampler: &Sampler,
    ) -> TraceContext {
        let parent = traceparent.and_then(parse_traceparent);
        let span_id = random_id8();
        let (trace_id, parent_id, sampled, tracestate) = match parent {
            Some((trace_id, parent_id, flags)) => (
                trace_id,
                Some(parent_id),
                sampler.decide(&trace_id, Some(flags & 1 == 1)),
                tracestate.and_then(valid_tracestate).map(Into::into),
            ),
            None => {
                let trace_id = random_id16();
                (trace_id, None, sampler.decide(&trace_id, None), None)
            }
        };
        let mut traceparent = *b"00-00000000000000000000000000000000-0000000000000000-00";
        hex_into(&mut traceparent[3..35], &trace_id);
        hex_into(&mut traceparent[36..52], &span_id);
        if sampled {
            traceparent[54] = b'1';
        }
        TraceContext {
            traceparent,
            tracestate,
            trace_id,
            span_id,
            parent: parent_id,
            sampled,
        }
    }
}

/// `(trace id, parent id, flags)` of a valid `traceparent` (W3C Trace
/// Context level 2): version `00` exactly as long as it should be, a later
/// version possibly with more fields after a `-`; ids not all zero.
fn parse_traceparent(value: &[u8]) -> Option<([u8; 16], [u8; 8], u8)> {
    let value = trim(value);
    if value.len() < 55 || value[2] != b'-' || value[35] != b'-' || value[52] != b'-' {
        return None;
    }
    let version = unhex::<1>(&value[0..2])?[0];
    if version == 0xff
        || (version == 0 && value.len() != 55)
        || (value.len() > 55 && value[55] != b'-')
    {
        return None;
    }
    let trace_id = unhex::<16>(&value[3..35])?;
    let parent_id = unhex::<8>(&value[36..52])?;
    let flags = unhex::<1>(&value[53..55])?[0];
    if trace_id == [0; 16] || parent_id == [0; 8] {
        return None;
    }
    Some((trace_id, parent_id, flags))
}

/// A `tracestate` worth passing on: at most 512 bytes of printable ASCII
/// (W3C Trace Context's limit on what must be propagated).
fn valid_tracestate(value: &[u8]) -> Option<&str> {
    let value = trim(value);
    if value.is_empty() || value.len() > 512 || !value.iter().all(|&b| (0x20..0x7f).contains(&b)) {
        return None;
    }
    std::str::from_utf8(value).ok()
}

fn trim(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |e| e + 1);
    &value[start..end]
}

/// Lowercase hexadecimal only, as W3C Trace Context asks.
fn unhex<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    if text.len() != 2 * N {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (i, pair) in text.chunks_exact(2).enumerate() {
        out[i] = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(out)
}

fn hex_into(out: &mut [u8], bytes: &[u8]) {
    for (pair, &b) in out.chunks_exact_mut(2).zip(bytes) {
        pair[0] = b"0123456789abcdef"[usize::from(b >> 4)];
        pair[1] = b"0123456789abcdef"[usize::from(b & 15)];
    }
}

thread_local! {
    /// This thread's generator state, seeded from a key the standard
    /// library draws from the operating system.
    static IDS: Cell<u64> = Cell::new({
        let mut h = RandomState::new().build_hasher();
        h.write_u64(0);
        h.finish()
    });
}

/// 64 random bits, never zero: wyrand over a per-thread state seeded from
/// the operating system. Trace and span ids must be unique and random
/// (W3C Trace Context), not secret; SipHash per id cost 150 instructions,
/// this one a handful.
fn random_u64() -> u64 {
    IDS.with(|state| {
        let s = state.get().wrapping_add(0xa076_1d64_78bd_642f);
        state.set(s);
        let t = u128::from(s) * u128::from(s ^ 0xe703_7ed1_a0b4_28db);
        ((t >> 64) as u64) ^ (t as u64)
    })
    .max(1)
}

fn random_id8() -> [u8; 8] {
    random_u64().to_be_bytes()
}

fn random_id16() -> [u8; 16] {
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&random_u64().to_be_bytes());
    id[8..].copy_from_slice(&random_u64().to_be_bytes());
    id
}

/// Which requests are recorded.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Sampler {
    AlwaysOn,
    AlwaysOff,
    /// A share of traces, chosen by their id, so that every service that
    /// sees a trace makes the same choice.
    Ratio(f64),
    /// Follows the incoming `traceparent`'s sampled flag, and `root` for a
    /// request without one.
    ParentBased(Box<Sampler>),
}

impl Sampler {
    fn decide(&self, trace_id: &[u8; 16], parent_sampled: Option<bool>) -> bool {
        match self {
            Sampler::AlwaysOn => true,
            Sampler::AlwaysOff => false,
            Sampler::Ratio(r) if *r >= 1.0 => true,
            Sampler::Ratio(r) => {
                // OpenTelemetry's TraceIdRatioBased: the last 8 bytes of the
                // id under the ratio of 2^64.
                let mut tail = [0u8; 8];
                tail.copy_from_slice(&trace_id[8..]);
                (u64::from_be_bytes(tail) as f64) < r * 18_446_744_073_709_551_616.0
            }
            Sampler::ParentBased(root) => match parent_sampled {
                Some(sampled) => sampled,
                None => root.decide(trace_id, None),
            },
        }
    }
}

/// What an [`Otlp`](crate::middleware::Otlp) sends where, shared by the
/// copies of one middleware on every worker.
#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) endpoint: Box<str>,
    pub(crate) headers: Vec<(Box<str>, Box<str>)>,
    pub(crate) service_name: Box<str>,
    pub(crate) resource: Vec<(Box<str>, Box<str>)>,
    pub(crate) sampler: Sampler,
    pub(crate) counters: Option<Counters>,
    /// Spans a worker holds at most before it drops new ones.
    pub(crate) max_queue: usize,
    /// Spans from which the exporter sends without waiting for `delay`.
    pub(crate) batch: usize,
    pub(crate) delay: Duration,
    pub(crate) timeout: Duration,
    /// Those the middleware was made under: the collector is for it to reach,
    /// and not for each handler.
    pub(crate) grants: MadeUnder,
}

#[derive(Clone, Debug)]
pub(crate) struct Counters {
    exported: Counter,
    dropped: Counter,
    failed: Counter,
}

impl Counters {
    pub(crate) fn new(registry: &Registry) -> Counters {
        Counters {
            exported: registry.counter(
                "giong_otlp_spans_exported",
                "Spans the collector accepted.",
                &[],
            ),
            dropped: registry.counter(
                "giong_otlp_spans_dropped",
                "Spans not exported: the worker's queue was full, the collector failed, \
                 or the request ended outside a runtime.",
                &[],
            ),
            failed: registry.counter(
                "giong_otlp_export_failures",
                "Batches the collector could not be sent or refused.",
                &[],
            ),
        }
    }
}

/// What a span knows when its request starts: its name, then its first
/// attributes, already encoded as `Span` field 9 entries.
pub(crate) struct Opening {
    buf: Vec<u8>,
    name_len: usize,
}

impl Opening {
    /// A span named `name_parts`, joined by spaces.
    pub(crate) fn new(name_parts: &[&str]) -> Opening {
        let mut buf = Vec::with_capacity(256);
        for (i, part) in name_parts.iter().enumerate() {
            if i > 0 {
                buf.push(b' ');
            }
            buf.extend_from_slice(part.as_bytes());
        }
        let name_len = buf.len();
        Opening { buf, name_len }
    }

    pub(crate) fn attr(&mut self, key: &str, value: Attr<'_>) {
        put_attr(&mut self.buf, key, &value);
    }
}

/// A finished span, to encode.
pub(crate) struct Finished<'a> {
    pub(crate) trace: &'a TraceContext,
    pub(crate) opening: &'a Opening,
    pub(crate) start_ns: u64,
    pub(crate) end_ns: u64,
    /// Attributes known at the end.
    pub(crate) attributes: &'a [(&'a str, Attr<'a>)],
    /// `Some(message)` for a span that failed (status ERROR).
    pub(crate) error: Option<&'a str>,
}

pub(crate) enum Attr<'a> {
    Str(&'a str),
    Int(i64),
}

/// The bytes of a length-delimited field `field` (below 16) of `len`.
fn len_field(len: usize) -> usize {
    1 + len_delimited(len)
}

/// The bytes of a `KeyValue` message.
fn kv_len(key: &str, value: &Attr<'_>) -> usize {
    let any = match value {
        Attr::Str(s) => len_field(s.len()),
        Attr::Int(n) => 1 + varint_len(*n as u64),
    };
    len_field(key.len()) + len_field(any)
}

/// A `KeyValue` as field 9 of a `Span` (or 1 of a `Resource`, which has
/// the same tag size): tag, length, `key = 1`, `AnyValue value = 2`.
fn put_attr_field(out: &mut Vec<u8>, field: u32, key: &str, value: &Attr<'_>) {
    put_tag(out, field, WireType::Len);
    put_varint(out, kv_len(key, value) as u64);
    put_bytes(out, 1, key.as_bytes());
    match value {
        Attr::Str(s) => {
            put_tag(out, 2, WireType::Len);
            put_varint(out, len_field(s.len()) as u64);
            put_bytes(out, 1, s.as_bytes());
        }
        Attr::Int(n) => {
            put_tag(out, 2, WireType::Len);
            put_varint(out, (1 + varint_len(*n as u64)) as u64);
            put_tag(out, 3, WireType::Varint);
            put_varint(out, *n as u64);
        }
    }
}

fn put_attr(out: &mut Vec<u8>, key: &str, value: &Attr<'_>) {
    put_attr_field(out, 9, key, value);
}

/// `Span` (opentelemetry/proto/trace/v1/trace.proto), as field 2 of a
/// `ScopeSpans`, written straight into `out`: lengths are worked out
/// first, so that nothing is encoded twice.
fn encode_span(out: &mut Vec<u8>, span: &Finished<'_>) {
    let name = &span.opening.buf[..span.opening.name_len];
    let opening_attrs = &span.opening.buf[span.opening.name_len..];
    let state = span.trace.tracestate.as_deref();
    let status_len = span.error.map(|m| len_field(m.len()) + 2);
    let mut len = len_field(16) + len_field(8) + len_field(name.len());
    len += state.map_or(0, |s| len_field(s.len()));
    len += span.trace.parent.map_or(0, |_| len_field(8));
    len += 2 + 9 + 9; // kind, start, end
    len += opening_attrs.len();
    len += span
        .attributes
        .iter()
        .map(|(k, v)| len_field(kv_len(k, v)))
        .sum::<usize>();
    len += status_len.map_or(0, len_field);
    len += 2 + 4; // flags: a two-byte tag
    out.reserve(len + 4);
    put_tag(out, 2, WireType::Len);
    put_varint(out, len as u64);
    let before = out.len();
    put_bytes(out, 1, &span.trace.trace_id);
    put_bytes(out, 2, &span.trace.span_id);
    if let Some(state) = state {
        put_bytes(out, 3, state.as_bytes());
    }
    if let Some(parent) = &span.trace.parent {
        put_bytes(out, 4, parent);
    }
    put_bytes(out, 5, name);
    put_tag(out, 6, WireType::Varint);
    put_varint(out, 2); // SPAN_KIND_SERVER
    put_tag(out, 7, WireType::I64);
    put_fixed64(out, span.start_ns);
    put_tag(out, 8, WireType::I64);
    put_fixed64(out, span.end_ns);
    out.extend_from_slice(opening_attrs);
    for (key, value) in span.attributes {
        put_attr(out, key, value);
    }
    if let (Some(message), Some(status_len)) = (span.error, status_len) {
        put_tag(out, 15, WireType::Len);
        put_varint(out, status_len as u64);
        put_bytes(out, 2, message.as_bytes());
        put_tag(out, 3, WireType::Varint);
        put_varint(out, 2); // STATUS_CODE_ERROR
    }
    // Flags: the W3C flags, and that whether the parent is remote is known
    // (bit 8) and whether it is (bit 9).
    let mut flags = u32::from(span.trace.sampled) | 0x100;
    if span.trace.parent.is_some() {
        flags |= 0x200;
    }
    put_tag(out, 16, WireType::I32);
    put_fixed32(out, flags);
    debug_assert_eq!(out.len() - before, len);
}

/// `ExportTraceServiceRequest` around `spans` (fields 2 of a `ScopeSpans`).
fn encode_request(config: &Config, spans: &[u8]) -> Vec<u8> {
    let mut resource = Vec::with_capacity(128);
    let attr = |out: &mut Vec<u8>, key: &str, value: &str| {
        put_attr_field(out, 1, key, &Attr::Str(value));
    };
    attr(&mut resource, "service.name", &config.service_name);
    for (key, value) in &config.resource {
        if &**key != "service.name" {
            attr(&mut resource, key, value);
        }
    }
    attr(&mut resource, "telemetry.sdk.name", "giong-web");
    attr(&mut resource, "telemetry.sdk.language", "rust");
    attr(
        &mut resource,
        "telemetry.sdk.version",
        env!("CARGO_PKG_VERSION"),
    );
    let mut scope = Vec::new();
    put_bytes(&mut scope, 1, b"giong-web");
    put_bytes(&mut scope, 2, env!("CARGO_PKG_VERSION").as_bytes());
    let mut scope_spans = Vec::with_capacity(spans.len() + scope.len() + 8);
    put_bytes(&mut scope_spans, 1, &scope);
    scope_spans.extend_from_slice(spans);
    let mut resource_spans = Vec::with_capacity(scope_spans.len() + resource.len() + 16);
    put_bytes(&mut resource_spans, 1, &resource);
    put_bytes(&mut resource_spans, 2, &scope_spans);
    let mut request = Vec::with_capacity(resource_spans.len() + 8);
    put_bytes(&mut request, 1, &resource_spans);
    request
}

/// One worker's spans waiting for the exporter.
struct Queue {
    /// Whose spans these are: weak, but enough to keep the address, which is
    /// what the queue is found by, from the next one made.
    config: Weak<Config>,
    spans: RefCell<Vec<u8>>,
    count: Cell<usize>,
    /// The exporter task, waiting for a full batch or its timer.
    waker: Cell<Option<Waker>>,
}

thread_local! {
    /// The queues of this worker's exporters.
    static QUEUES: RefCell<Vec<Rc<Queue>>> = const { RefCell::new(Vec::new()) };
}

/// The queue as its exporter's task holds it. It is in `QUEUES` until the
/// task ends, also when that is because the runtime drops it.
struct Exporter(Rc<Queue>);

impl Drop for Exporter {
    fn drop(&mut self) {
        // Fails only while the thread is being torn down, its queues with it.
        let _ = QUEUES.try_with(|qs| qs.borrow_mut().retain(|q| !Rc::ptr_eq(q, &self.0)));
    }
}

/// This worker's queue for `config`, with its exporter started on the first
/// span. `None` outside a runtime, where no exporter can run: a request can be
/// dropped after the runtime it ran on.
fn queue_of(config: &Arc<Config>) -> Option<Rc<Queue>> {
    let found = QUEUES.try_with(|qs| {
        let own = |q: &&Rc<Queue>| q.config.as_ptr() == Arc::as_ptr(config);
        qs.borrow().iter().find(own).cloned()
    });
    if let Ok(Some(queue)) = found {
        return Some(queue);
    }
    if giong::try_worker_id().is_none() {
        let why = "cannot send the span of a request that ended outside a giong runtime";
        warn(Code::WebOtlpExport, why.into(), "call App::handle inside the runtime (giong::block_on, Runtime::run), and drop a request that is not finished there too, not after it; the worker sends the spans.");
        return None;
    }
    let queue = Rc::new(Queue {
        config: Arc::downgrade(config),
        spans: RefCell::new(Vec::new()),
        count: Cell::new(0),
        waker: Cell::new(None),
    });
    QUEUES.with_borrow_mut(|qs| qs.push(queue.clone()));
    let export = export_loop(Exporter(queue.clone()));
    // Outside the budget and the capability grants of the request whose span
    // comes first: it exports those of all.
    let start = || giong::budget::outside(|| giong::spawn(export));
    config.grants.call(start);
    Some(queue)
}

/// Encodes `span` into this worker's queue for `config`, starting the
/// worker's exporter on its first span. Drops the span (and counts it) when
/// the queue is full, or there is no worker.
pub(crate) fn record(config: &Arc<Config>, span: &Finished<'_>) {
    let queue = queue_of(config).filter(|q| q.count.get() < config.max_queue);
    let Some(queue) = queue else {
        if let Some(c) = &config.counters {
            c.dropped.inc();
        }
        return;
    };
    encode_span(&mut queue.spans.borrow_mut(), span);
    queue.count.set(queue.count.get() + 1);
    if queue.count.get() >= config.batch {
        if let Some(w) = queue.waker.take() {
            w.wake();
        }
    }
}

/// One worker's exporter: sends its queue every `delay`, or as soon as a
/// batch is full, until every copy of the middleware is gone.
async fn export_loop(exporter: Exporter) {
    let queue = &exporter.0;
    let client = giong_http::client::Client::new();
    loop {
        let delay = match queue.config.upgrade() {
            Some(c) => c.delay,
            None => break,
        };
        let mut timer = pin!(giong::time::sleep(delay));
        let batch = queue.config.upgrade().map_or(1, |c| c.batch);
        poll_fn(|cx| {
            if queue.count.get() >= batch {
                return Poll::Ready(());
            }
            queue
                .waker
                .set(Some(giong::companion::kept_waker(cx.waker())));
            timer.as_mut().poll(cx)
        })
        .await;
        let n = queue.count.replace(0);
        if n == 0 {
            continue;
        }
        let spans = std::mem::take(&mut *queue.spans.borrow_mut());
        let Some(config) = queue.config.upgrade() else {
            break;
        };
        let body = encode_request(&config, &spans);
        drop(spans);
        let mut call = client
            .post(&config.endpoint)
            .header("content-type", "application/x-protobuf")
            .timeout(config.timeout)
            .body(body);
        for (name, value) in &config.headers {
            call = call.header(name, &**value);
        }
        let failure = match call.send().await {
            Ok(resp) if (200..300).contains(&resp.status()) => None,
            Ok(resp) => Some(format!(
                "the collector at {} answered {} to {n} span(s)",
                config.endpoint,
                resp.status()
            )),
            Err(e) => Some(format!(
                "cannot send {n} span(s) to the collector at {}: {e}",
                config.endpoint
            )),
        };
        match (failure, &config.counters) {
            (None, Some(c)) => c.exported.add(n as u64),
            (None, None) => {}
            (Some(why), counters) => {
                if let Some(c) = counters {
                    c.failed.inc();
                    c.dropped.add(n as u64);
                }
                warn(Code::WebOtlpExport, why, "check that the collector runs and listens for OTLP over HTTP at that address (port 4318 by default), and that the headers it needs are set; spans are dropped, never retried, and requests are not slowed.");
            }
        }
    }
}

/// When the last warning line was written, in seconds since the epoch.
static WARNED_AT: AtomicU64 = AtomicU64::new(0);

/// Writes a warning line to standard error, at most once a minute for the
/// whole process.
pub(crate) fn warn(code: Code, message: String, fix: &'static str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let last = WARNED_AT.load(Ordering::Relaxed);
    // Less than a minute either way: a clock set back must not end the warnings.
    if last != 0 && now.abs_diff(last) < 60 {
        return;
    }
    if WARNED_AT
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let err = giong::error::Error::new(code, message, fix);
    let mut line = JsonWriter::with_capacity(320);
    line.str("ts", &crate::log::timestamp(SystemTime::now()));
    line.str("level", "warn");
    line.str("event", "otlp");
    line.str("code", &err.code().to_string());
    line.str("error", &err.to_string());
    Sink::Stderr.write(&line.finish_line());
}

/// Nanoseconds since the Unix epoch.
pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// The fuzz check (`fuzzing::check_trace_context`): `data` as a
/// `traceparent`, a `tracestate` and a span's strings. The context follows
/// the caller exactly when its `traceparent` is valid, starts a new trace
/// otherwise, writes a `traceparent` that reads back, keeps only a valid
/// `tracestate`; the span it encodes decodes to what went in, at the length
/// worked out beforehand.
#[cfg(any(test, fuzzing))]
pub(crate) fn check(data: &[u8]) {
    use giong_proto::wire::{Reader, WireType};

    let mut parts = data.split(|&b| b == 0);
    let traceparent = parts.next().unwrap_or_default();
    let tracestate = parts.next();
    let texts: Vec<String> = parts
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    let sampler = match traceparent.first().map_or(0, |b| b % 4) {
        0 => Sampler::AlwaysOn,
        1 => Sampler::AlwaysOff,
        2 => Sampler::Ratio(0.5),
        _ => Sampler::ParentBased(Box::new(Sampler::Ratio(0.25))),
    };
    let ctx = TraceContext::start(Some(traceparent), tracestate, &sampler);

    // What was written reads back as this context.
    let (trace_id, span_id, flags) =
        parse_traceparent(ctx.traceparent().as_bytes()).expect("its own traceparent reads back");
    assert_eq!(trace_id, ctx.trace_id);
    assert_eq!(span_id, ctx.span_id);
    assert_eq!(flags, u8::from(ctx.sampled));
    assert_eq!(ctx.trace_id(), &ctx.traceparent()[3..35]);
    assert_eq!(ctx.span_id(), &ctx.traceparent()[36..52]);
    assert_eq!(
        ctx.sampled,
        sampler.decide(&ctx.trace_id, ctx.parent.map(|_| flags & 1 == 1))
    );
    match parse_traceparent(traceparent) {
        Some((t, p, f)) => {
            assert_eq!(ctx.trace_id, t, "the caller's trace is kept");
            assert_eq!(ctx.parent, Some(p));
            assert_ne!(ctx.span_id, p, "a new span id");
            if let Sampler::ParentBased(_) = sampler {
                assert_eq!(ctx.sampled, f & 1 == 1, "the caller's choice is followed");
            }
            let kept = tracestate.and_then(valid_tracestate);
            assert_eq!(ctx.tracestate(), kept);
        }
        None => {
            assert_eq!(ctx.parent, None);
            assert_eq!(
                ctx.tracestate(),
                None,
                "no tracestate without a traceparent"
            );
        }
    }
    if let Some(state) = ctx.tracestate() {
        assert!(state.len() <= 512 && state.bytes().all(|b| (0x20..0x7f).contains(&b)));
    }

    // The span decodes to what went in.
    let text = |i: usize| texts.get(i).map_or("", String::as_str);
    let mut opening = Opening::new(&[text(0), text(1)]);
    opening.attr(text(2), Attr::Str(text(3)));
    let number = i64::from_le_bytes(
        data.iter()
            .rev()
            .chain([0u8; 8].iter())
            .take(8)
            .copied()
            .collect::<Vec<u8>>()
            .try_into()
            .unwrap(),
    );
    let attributes = [(text(4), Attr::Int(number)), (text(5), Attr::Str(text(6)))];
    let error = (!text(7).is_empty()).then(|| text(7));
    let mut out = Vec::new();
    encode_span(
        &mut out,
        &Finished {
            trace: &ctx,
            opening: &opening,
            start_ns: number as u64,
            end_ns: !(number as u64),
            attributes: &attributes,
            error,
        },
    );
    let mut r = Reader::new(&out);
    assert_eq!(r.tag().unwrap(), Some((2, WireType::Len)));
    let span = r.bytes().unwrap();
    assert_eq!(r.tag().unwrap(), None, "one span, its length right");
    let mut r = Reader::new(span);
    let mut attrs = Vec::new();
    let mut name = None;
    let mut status = None;
    while let Some((field, wire)) = r.tag().unwrap() {
        match (field, wire) {
            (1, WireType::Len) => assert_eq!(r.bytes().unwrap(), ctx.trace_id),
            (2, WireType::Len) => assert_eq!(r.bytes().unwrap(), ctx.span_id),
            (3, WireType::Len) => {
                assert_eq!(
                    Some(r.bytes().unwrap()),
                    ctx.tracestate().map(str::as_bytes)
                );
            }
            (4, WireType::Len) => assert_eq!(
                Some(r.bytes().unwrap()),
                ctx.parent.as_ref().map(|p| &p[..])
            ),
            (5, WireType::Len) => name = Some(r.bytes().unwrap().to_vec()),
            (6, WireType::Varint) => assert_eq!(r.varint().unwrap(), 2),
            (7, WireType::I64) => assert_eq!(r.fixed64().unwrap(), number as u64),
            (8, WireType::I64) => assert_eq!(r.fixed64().unwrap(), !(number as u64)),
            (9, WireType::Len) => {
                let mut kv = Reader::new(r.bytes().unwrap());
                assert_eq!(kv.tag().unwrap(), Some((1, WireType::Len)));
                let key = String::from_utf8(kv.bytes().unwrap().to_vec()).unwrap();
                assert_eq!(kv.tag().unwrap(), Some((2, WireType::Len)));
                let mut any = Reader::new(kv.bytes().unwrap());
                let value = match any.tag().unwrap() {
                    Some((1, WireType::Len)) => {
                        String::from_utf8(any.bytes().unwrap().to_vec()).unwrap()
                    }
                    Some((3, WireType::Varint)) => (any.varint().unwrap() as i64).to_string(),
                    other => panic!("an attribute value {other:?}"),
                };
                assert_eq!(any.tag().unwrap(), None);
                assert_eq!(kv.tag().unwrap(), None);
                attrs.push((key, value));
            }
            (15, WireType::Len) => status = Some(r.bytes().unwrap().to_vec()),
            (16, WireType::I32) => {
                let f = r.fixed32().unwrap();
                assert_eq!(f & 0xff, u32::from(ctx.sampled));
                assert_eq!(f & 0x200 != 0, ctx.parent.is_some());
            }
            other => panic!("an unexpected field {other:?}"),
        }
    }
    let joined = format!("{} {}", text(0), text(1));
    assert_eq!(name.as_deref(), Some(joined.as_bytes()));
    let want = [
        (text(2).to_owned(), text(3).to_owned()),
        (text(4).to_owned(), number.to_string()),
        (text(5).to_owned(), text(6).to_owned()),
    ];
    assert_eq!(attrs, want);
    assert_eq!(status.is_some(), error.is_some());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_set_back_does_not_end_the_warnings() {
        let ahead = now_ns() / 1_000_000_000 + 1_000_000;
        WARNED_AT.store(ahead, Ordering::Relaxed);
        warn(Code::WebOtlpExport, "a test's".into(), "nothing to fix.");
        assert!(WARNED_AT.load(Ordering::Relaxed) < ahead);
    }

    #[test]
    fn traceparent_is_read_strictly() {
        let good = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let (t, p, f) = parse_traceparent(good).unwrap();
        assert_eq!(t[0], 0x4b);
        assert_eq!(p[7], 0xb7);
        assert_eq!(f, 1);
        let bad: &[&[u8]] = &[
            b"00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            b"00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            b"00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            b"ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-x",
            b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            b"00_4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ];
        for b in bad {
            assert_eq!(parse_traceparent(b), None, "{}", String::from_utf8_lossy(b));
        }
        // A later version may add fields.
        assert!(
            parse_traceparent(b"01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-abc")
                .is_some()
        );
    }

    #[test]
    fn a_child_keeps_the_trace_and_the_parents_choice() {
        let parent = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let sampler = Sampler::ParentBased(Box::new(Sampler::AlwaysOff));
        let ctx = TraceContext::start(Some(parent), Some(b"congo=t61rcWkgMzE"), &sampler);
        assert_eq!(ctx.trace_id(), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_ne!(ctx.span_id(), "00f067aa0ba902b7");
        assert!(ctx.sampled());
        assert!(ctx.traceparent().ends_with("-01"));
        assert_eq!(ctx.tracestate(), Some("congo=t61rcWkgMzE"));
        assert_eq!(
            ctx.parent,
            Some([0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7])
        );
        let unsampled = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
        let on = Sampler::ParentBased(Box::new(Sampler::AlwaysOn));
        assert!(!TraceContext::start(Some(unsampled), None, &on).sampled());
        // No parent: a new trace, as the root sampler says.
        let root = TraceContext::start(None, Some(b"x=y"), &on);
        assert!(root.sampled() && root.parent.is_none() && root.tracestate().is_none());
        assert_eq!(root.traceparent().len(), 55);
    }

    #[test]
    fn ratio_sampling_keeps_about_its_share() {
        let sampler = Sampler::Ratio(0.25);
        let kept = (0..20_000)
            .filter(|_| sampler.decide(&random_id16(), None))
            .count();
        assert!((4_400..5_600).contains(&kept), "{kept}");
        assert!(!Sampler::Ratio(0.0).decide(&random_id16(), None));
        assert!(Sampler::Ratio(1.0).decide(&[0xff; 16], None));
    }

    #[test]
    fn ids_differ() {
        let mut seen: Vec<[u8; 8]> = (0..1000).map(|_| random_id8()).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 1000);
    }
}
