//! [`Otlp`]: one OpenTelemetry span per request, sent to a collector.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong::companion::MadeUnder;
use giong::error::Code;
use giong::metrics::Registry;
use giong_http::Version;

use crate::error::Rendered;
use crate::otlp::{self, Attr, Config, Counters, Finished, Opening, Sampler, TraceContext};
use crate::{Error, Middleware, Next, Req, Response};

/// Makes one OpenTelemetry span per request and sends it to a collector as
/// OTLP over HTTP (protobuf, `POST /v1/traces`), with giong-http's client
/// (feature `otlp`).
///
/// ```no_run
/// use giong_web::middleware::Otlp;
/// use giong_web::Router;
///
/// # async fn handler(_: giong_web::Req) -> Result<giong_web::Response, giong_web::Error> { todo!() }
/// let mut router = Router::new().get("/users/{id}", handler);
/// // OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318 OTEL_SERVICE_NAME=users
/// if let Some(otlp) = Otlp::from_env() {
///     router = router.layer(otlp);
/// }
/// let app = router.build(());
/// ```
///
/// # The span
///
/// A `SERVER` span named `"<method> <route>"` (`GET /users/{id}`), or the
/// method alone for a request no route matched, with OpenTelemetry's HTTP
/// attributes: `http.request.method` (`_OTHER` and
/// `http.request.method_original` for a method outside the standard ones),
/// `http.route`, `url.path` (never the query string), `http.response.status_code`,
/// `network.protocol.version` and `client.address`; with a `5xx`, status
/// ERROR and `error.type` the giong code (`GIONG-E1210`) or the status. A
/// request dropped before it was answered gets `error.type` `cancelled`.
///
/// # Context
///
/// An incoming W3C `traceparent` (and `tracestate`) makes the span its
/// child, in the same trace; otherwise the span starts a new one. The
/// handler reads the context with [`Req::trace`] and passes `traceparent`
/// on to the services it calls.
///
/// # Sampling
///
/// By default every span is recorded. [`sample_ratio`](Self::sample_ratio)
/// records a share of new traces, chosen by trace id, and follows the
/// caller's choice for requests that bring a `traceparent`
/// (`parentbased_traceidratio`).
///
/// # Export
///
/// Spans are encoded when the request ends and queued on its worker; one
/// task per worker sends them every 5 seconds, or as soon as 512 are
/// waiting. A request never waits for the collector: past 2,048 spans
/// waiting on a worker, new ones are dropped. A batch the collector refuses
/// or cannot be sent is dropped, not retried, and logged on standard error
/// with `GIONG-E1219`, at most once a minute. Spans still queued when the
/// worker stops are lost, and so is that of a request dropped after it.
/// With [`metrics`](Self::metrics), the counts go to a [`Registry`]:
/// `giong_otlp_spans_exported_total`, `giong_otlp_spans_dropped_total`,
/// `giong_otlp_export_failures_total`.
#[derive(Clone, Debug)]
pub struct Otlp {
    config: Arc<Config>,
}

/// Has `giong::sandbox::seal` read the machine's certificate authorities, as
/// for any HTTP client there before it: each worker makes its own for an
/// `https` collector with the first span, when files may be closed to it.
fn keep_system_roots(endpoint: &str) {
    if endpoint.starts_with("https:") {
        drop(giong_http::client::Client::new());
    }
}

impl Otlp {
    /// Sends spans to `endpoint`, as the service `service_name`.
    /// `endpoint` is the collector's base URL, such as
    /// `http://localhost:4318`, to which `/v1/traces` is added unless it
    /// already ends with it.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `endpoint` is not an `http` or `https`
    /// URL, or `service_name` is empty.
    #[track_caller]
    pub fn new(endpoint: &str, service_name: &str) -> Self {
        if service_name.is_empty() {
            super::invalid_config(
                "Otlp::new: the service name is empty".into(),
                "give the name the service has in your traces, such as \"users\".",
            );
        }
        let endpoint = traces_url(endpoint, true).unwrap_or_else(|| {
            super::invalid_config(
                format!("Otlp::new: {endpoint:?} is not an http or https URL"),
                "give the collector's address, such as \"http://localhost:4318\".",
            )
        });
        keep_system_roots(&endpoint);
        Self {
            config: Arc::new(Config {
                endpoint,
                headers: Vec::new(),
                service_name: service_name.into(),
                resource: Vec::new(),
                sampler: Sampler::AlwaysOn,
                counters: None,
                max_queue: 2048,
                batch: 512,
                delay: Duration::from_secs(5),
                timeout: Duration::from_secs(10),
                grants: MadeUnder::new(),
            }),
        }
    }

    /// From OpenTelemetry's standard environment variables, or `None` when
    /// no endpoint is set (then add no layer):
    ///
    /// * `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` (used as it is) or
    ///   `OTEL_EXPORTER_OTLP_ENDPOINT` (`/v1/traces` added);
    /// * `OTEL_EXPORTER_OTLP_TRACES_HEADERS` or `OTEL_EXPORTER_OTLP_HEADERS`:
    ///   `name=value` pairs separated by commas, values percent-encoded;
    /// * `OTEL_SERVICE_NAME`, else `service.name` in
    ///   `OTEL_RESOURCE_ATTRIBUTES`, else `unknown_service`;
    ///   `OTEL_RESOURCE_ATTRIBUTES`' other pairs go on the resource;
    /// * `OTEL_TRACES_SAMPLER` (`always_on`, `always_off`, `traceidratio`,
    ///   `parentbased_always_on`, the default, `parentbased_always_off`,
    ///   `parentbased_traceidratio`) and `OTEL_TRACES_SAMPLER_ARG`;
    /// * `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` or `OTEL_EXPORTER_OTLP_TIMEOUT`
    ///   (milliseconds), `OTEL_BSP_SCHEDULE_DELAY`,
    ///   `OTEL_BSP_MAX_QUEUE_SIZE` and `OTEL_BSP_MAX_EXPORT_BATCH_SIZE`.
    ///
    /// `None` too with `OTEL_SDK_DISABLED=true`, with
    /// `OTEL_TRACES_EXPORTER` set to something other than `otlp`, and with
    /// a protocol other than `http/protobuf` (`OTEL_EXPORTER_OTLP_PROTOCOL`),
    /// which is logged. A value that does not parse is logged with
    /// `GIONG-E1221` and its default used.
    pub fn from_env() -> Option<Self> {
        Self::from_vars(&|name| std::env::var(name).ok())
    }

    pub(crate) fn from_vars(var: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        if var("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
            return None;
        }
        if var("OTEL_TRACES_EXPORTER").is_some_and(|v| !v.split(',').any(|e| e.trim() == "otlp")) {
            return None;
        }
        let endpoint = match (
            var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            var("OTEL_EXPORTER_OTLP_ENDPOINT"),
        ) {
            (Some(e), _) => traces_url(e.trim(), false),
            (None, Some(e)) => traces_url(e.trim(), true),
            (None, None) => return None,
        };
        let Some(endpoint) = endpoint else {
            bad_env("the OTLP endpoint is not an http or https URL; no traces are exported");
            return None;
        };
        let protocol = var("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL")
            .or_else(|| var("OTEL_EXPORTER_OTLP_PROTOCOL"));
        if protocol
            .as_deref()
            .is_some_and(|p| p.trim() != "http/protobuf")
        {
            bad_env("giong-web exports OTLP over HTTP with protobuf only (http/protobuf); no traces are exported");
            return None;
        }
        let resource = var("OTEL_RESOURCE_ATTRIBUTES")
            .map(|v| pairs(&v, "OTEL_RESOURCE_ATTRIBUTES"))
            .unwrap_or_default();
        let service_name: Box<str> = var("OTEL_SERVICE_NAME")
            .map(|s| s.trim().into())
            .or_else(|| {
                resource
                    .iter()
                    .find(|(k, _)| &**k == "service.name")
                    .map(|(_, v)| v.clone())
            })
            .unwrap_or_else(|| "unknown_service".into());
        let headers = var("OTEL_EXPORTER_OTLP_TRACES_HEADERS")
            .or_else(|| var("OTEL_EXPORTER_OTLP_HEADERS"))
            .map(|v| pairs(&v, "OTEL_EXPORTER_OTLP_HEADERS"))
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, v)| {
                let ok = crate::header::is_token(k) && crate::header::is_value(v);
                if !ok {
                    bad_env("a header in OTEL_EXPORTER_OTLP_HEADERS is not a valid header; it is left out");
                }
                ok
            })
            .collect();
        let ratio = || match var("OTEL_TRACES_SAMPLER_ARG") {
            None => 1.0,
            Some(a) => match a.trim().parse::<f64>() {
                Ok(r) if (0.0..=1.0).contains(&r) => r,
                _ => {
                    bad_env("OTEL_TRACES_SAMPLER_ARG is not a ratio from 0 to 1; 1.0 is used");
                    1.0
                }
            },
        };
        let sampler = match var("OTEL_TRACES_SAMPLER").as_deref().map(str::trim) {
            None | Some("parentbased_always_on") => {
                Sampler::ParentBased(Box::new(Sampler::AlwaysOn))
            }
            Some("always_on") => Sampler::AlwaysOn,
            Some("always_off") => Sampler::AlwaysOff,
            Some("traceidratio") => Sampler::Ratio(ratio()),
            Some("parentbased_always_off") => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
            Some("parentbased_traceidratio") => {
                Sampler::ParentBased(Box::new(Sampler::Ratio(ratio())))
            }
            Some(_) => {
                bad_env("OTEL_TRACES_SAMPLER is not a sampler giong-web knows; parentbased_always_on is used");
                Sampler::ParentBased(Box::new(Sampler::AlwaysOn))
            }
        };
        let number = |name: &str, default: u64| match var(name) {
            None => default,
            Some(v) => match v.trim().parse::<u64>() {
                Ok(n) if n > 0 => n,
                _ => {
                    bad_env("an OTEL_* number does not parse; its default is used");
                    default
                }
            },
        };
        let timeout = var("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT")
            .map(|_| number("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", 10_000))
            .unwrap_or_else(|| number("OTEL_EXPORTER_OTLP_TIMEOUT", 10_000));
        let max_queue = number("OTEL_BSP_MAX_QUEUE_SIZE", 2048) as usize;
        let batch = (number("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", 512) as usize).min(max_queue);
        keep_system_roots(&endpoint);
        Some(Self {
            config: Arc::new(Config {
                endpoint,
                headers,
                service_name,
                resource,
                sampler,
                counters: None,
                max_queue,
                batch,
                delay: Duration::from_millis(number("OTEL_BSP_SCHEDULE_DELAY", 5000)),
                timeout: Duration::from_millis(timeout),
                grants: MadeUnder::new(),
            }),
        })
    }

    /// Records `ratio` (0 to 1) of new traces, chosen by trace id, and
    /// follows the caller's sampled flag for requests with a `traceparent`.
    /// Default: every span.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `ratio` is not between 0 and 1.
    #[track_caller]
    pub fn sample_ratio(mut self, ratio: f64) -> Self {
        if !(0.0..=1.0).contains(&ratio) {
            super::invalid_config(
                format!("Otlp::sample_ratio: {ratio} is not a ratio from 0 to 1"),
                "give a share such as 0.1 for one trace in ten.",
            );
        }
        Arc::make_mut(&mut self.config).sampler =
            Sampler::ParentBased(Box::new(Sampler::Ratio(ratio)));
        self
    }

    /// Sends a header with every export, such as the collector's
    /// `Authorization`.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `name` is not a header name or `value`
    /// has control characters.
    #[track_caller]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        if !crate::header::is_token(name) || !crate::header::is_value(value) {
            super::invalid_config(
                format!("Otlp::header: {name:?} is not a valid header"),
                "give a header name such as \"authorization\" and a value without control characters.",
            );
        }
        Arc::make_mut(&mut self.config)
            .headers
            .push((name.into(), value.into()));
        self
    }

    /// Counts exported, dropped and failed spans in `registry`.
    pub fn metrics(mut self, registry: &Registry) -> Self {
        Arc::make_mut(&mut self.config).counters = Some(Counters::new(registry));
        self
    }
}

impl<S: 'static> Middleware<S> for Otlp {
    async fn call(&self, mut req: Req<S>, next: Next<'_, S>) -> Result<Response, Error> {
        // `tracestate` counts only beside a `traceparent`: one lookup, not
        // two, for a request that starts its trace here.
        let parent = req.header("traceparent");
        let state = parent.and_then(|_| req.header("tracestate"));
        let trace = TraceContext::start(parent, state, &self.config.sampler);
        if !trace.sampled() {
            req.set_extension(trace);
            return Ok(next.run(req).await);
        }
        req.set_extension(trace.clone());
        let method = req.method();
        let known = KNOWN.contains(&method);
        let shown = if known { method } else { "_OTHER" };
        let mut opening = match req.route() {
            Some(route) => Opening::new(&[shown, route]),
            None => Opening::new(&[shown]),
        };
        opening.attr("http.request.method", Attr::Str(shown));
        if !known {
            opening.attr("http.request.method_original", Attr::Str(method));
        }
        if let Some(route) = req.route() {
            opening.attr("http.route", Attr::Str(route));
        }
        opening.attr("url.path", Attr::Str(&crate::log::clip(req.path())));
        let version = match req.http().version() {
            Version::Http10 => "1.0",
            Version::Http2 => "2",
            Version::Http3 => "3",
            _ => "1.1",
        };
        opening.attr("network.protocol.version", Attr::Str(version));
        if let Some(peer) = req.peer_addr() {
            let mut ip = IpText::new();
            let _ = write!(ip, "{}", peer.ip());
            opening.attr("client.address", Attr::Str(ip.as_str()));
        }
        let mut span = Pending {
            config: &self.config,
            trace,
            opening,
            start_ns: otlp::now_ns(),
            start: Instant::now(),
            done: false,
        };
        let resp = next.run(req).await;
        span.done = true;
        let status = resp.status();
        let code = resp.extension::<Rendered>().map(|r| r.error.code());
        span.finish(Some(status), code);
        Ok(resp)
    }
}

/// An IP address written on the stack: an IPv6 address takes at most 45
/// characters.
struct IpText {
    buf: [u8; 48],
    len: usize,
}

impl IpText {
    fn new() -> Self {
        Self {
            buf: [0; 48],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl std::fmt::Write for IpText {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        if end > self.buf.len() {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// A span not finished yet: finished as cancelled if dropped.
struct Pending<'a> {
    config: &'a Arc<Config>,
    trace: TraceContext,
    opening: Opening,
    start_ns: u64,
    start: Instant,
    done: bool,
}

/// The methods OpenTelemetry names; others are `_OTHER`.
const KNOWN: [&str; 10] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH", "QUERY",
];

impl Pending<'_> {
    fn finish(&self, status: Option<u16>, code: Option<&str>) {
        let mut digits = IpText::new();
        let mut attrs: [(&str, Attr<'_>); 2] = [("", Attr::Int(0)), ("", Attr::Int(0))];
        let mut n;
        let error = match status {
            Some(s) => {
                attrs[0] = ("http.response.status_code", Attr::Int(i64::from(s)));
                n = 1;
                if s >= 500 {
                    let _ = write!(digits, "{s}");
                    let kind = code.unwrap_or(digits.as_str());
                    attrs[1] = ("error.type", Attr::Str(kind));
                    n = 2;
                    Some(kind)
                } else {
                    None
                }
            }
            None => {
                attrs[0] = ("error.type", Attr::Str("cancelled"));
                n = 1;
                Some("the request was dropped before it was answered")
            }
        };
        let elapsed = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        otlp::record(
            self.config,
            &Finished {
                trace: &self.trace,
                opening: &self.opening,
                start_ns: self.start_ns,
                end_ns: self.start_ns.saturating_add(elapsed),
                attributes: &attrs[..n],
                error,
            },
        );
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.done && !std::thread::panicking() {
            self.finish(None, None);
        }
    }
}

/// The traces URL for `endpoint`: `/v1/traces` added to a base URL when
/// `add` is set and it has no path of its own. `None` if it is not an
/// `http` or `https` URL.
fn traces_url(endpoint: &str, add: bool) -> Option<Box<str>> {
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))?;
    let host_end = rest.find('/').unwrap_or(rest.len());
    if host_end == 0 || !crate::header::is_value(endpoint) || endpoint.contains(' ') {
        return None;
    }
    let path = &rest[host_end..];
    // A base URL, with or without a path of its own: the signal's path goes
    // after it, as OTEL_EXPORTER_OTLP_ENDPOINT asks.
    Some(if add && !path.ends_with("/v1/traces") {
        format!("{}/v1/traces", endpoint.trim_end_matches('/')).into()
    } else {
        endpoint.into()
    })
}

/// `k=v,k2=v2`, values percent-decoded; pairs that do not parse are logged
/// and left out.
fn pairs(text: &str, var: &str) -> Vec<(Box<str>, Box<str>)> {
    let mut out = Vec::new();
    for item in text.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        let parsed = item.split_once('=').and_then(|(k, v)| {
            let k = k.trim();
            let v = crate::percent::decode(v.trim()).ok()?;
            (!k.is_empty()).then(|| (k.into(), v.trim().into()))
        });
        match parsed {
            Some(pair) => out.push(pair),
            None => bad_env(match var {
                "OTEL_RESOURCE_ATTRIBUTES" => {
                    "a pair in OTEL_RESOURCE_ATTRIBUTES does not parse; it is left out"
                }
                _ => "a pair in OTEL_EXPORTER_OTLP_HEADERS does not parse; it is left out",
            }),
        }
    }
    out
}

fn bad_env(message: &str) {
    otlp::warn(
        Code::WebOtlpConfig,
        message.to_owned(),
        "fix the OTEL_* environment variable; see https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_get_the_traces_path() {
        let url = |e, add| traces_url(e, add).map(|u| u.to_string());
        assert_eq!(
            url("http://c:4318", true).as_deref(),
            Some("http://c:4318/v1/traces")
        );
        assert_eq!(
            url("http://c:4318/", true).as_deref(),
            Some("http://c:4318/v1/traces")
        );
        assert_eq!(
            url("https://c/otlp", true).as_deref(),
            Some("https://c/otlp/v1/traces")
        );
        assert_eq!(
            url("https://c/v1/traces", true).as_deref(),
            Some("https://c/v1/traces")
        );
        assert_eq!(
            url("http://c:4318/custom", false).as_deref(),
            Some("http://c:4318/custom")
        );
        assert_eq!(url("c:4318", true), None);
        assert_eq!(url("ftp://c", true), None);
        assert_eq!(url("http:///x", true), None);
    }

    #[test]
    fn the_environment_configures_it() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(Otlp::from_vars(&env(&[])).is_none());
        let otlp = Otlp::from_vars(&env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            (
                "OTEL_EXPORTER_OTLP_HEADERS",
                "authorization=Bearer%20abc, x-team = core",
            ),
            (
                "OTEL_RESOURCE_ATTRIBUTES",
                "service.name=from-attrs,deployment.environment=prod",
            ),
            ("OTEL_TRACES_SAMPLER", "parentbased_traceidratio"),
            ("OTEL_TRACES_SAMPLER_ARG", "0.25"),
            ("OTEL_BSP_SCHEDULE_DELAY", "200"),
        ]))
        .unwrap();
        let c = &otlp.config;
        assert_eq!(&*c.endpoint, "http://collector:4318/v1/traces");
        assert_eq!(c.headers[0], ("authorization".into(), "Bearer abc".into()));
        assert_eq!(c.headers[1], ("x-team".into(), "core".into()));
        assert_eq!(&*c.service_name, "from-attrs");
        assert_eq!(
            c.sampler,
            Sampler::ParentBased(Box::new(Sampler::Ratio(0.25)))
        );
        assert_eq!(c.delay, Duration::from_millis(200));
        let otlp = Otlp::from_vars(&env(&[
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://c:4318/custom"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://ignored:4318"),
            ("OTEL_SERVICE_NAME", "users"),
        ]))
        .unwrap();
        assert_eq!(&*otlp.config.endpoint, "http://c:4318/custom");
        assert_eq!(&*otlp.config.service_name, "users");
        assert_eq!(
            otlp.config.sampler,
            Sampler::ParentBased(Box::new(Sampler::AlwaysOn))
        );
        for off in [
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c"),
                ("OTEL_SDK_DISABLED", "true"),
            ][..],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c"),
                ("OTEL_TRACES_EXPORTER", "none"),
            ],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c"),
                ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
            ],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "collector:4317")],
        ] {
            let pairs: Vec<(String, String)> = off
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let var = move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.clone())
            };
            assert!(Otlp::from_vars(&var).is_none(), "{off:?}");
        }
    }

    #[test]
    fn settings_that_cannot_work_panic() {
        for f in [
            (|| drop(Otlp::new("collector:4318", "s"))) as fn(),
            || drop(Otlp::new("http://c:4318", "")),
            || drop(Otlp::new("http://c:4318", "s").sample_ratio(1.5)),
            || drop(Otlp::new("http://c:4318", "s").header("bad name", "v")),
        ] {
            let err = std::panic::catch_unwind(f).unwrap_err();
            let msg = err.downcast_ref::<String>().cloned().unwrap_or_default();
            assert!(msg.contains("GIONG-E1213"), "{msg}");
        }
    }
}
