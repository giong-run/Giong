//! [`Metrics`]: request durations for Prometheus.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;
use std::time::Instant;

use giong::metrics::{Histogram, Registry, HTTP_BUCKETS};

use crate::req::RouteInfo;
use crate::{Error, Middleware, Next, Req, Response};

/// The family [`Metrics`] counts into.
const FAMILY: &str = "http_server_request_duration_seconds";

/// The methods counted by name; any other is counted as `_OTHER`, as
/// OpenTelemetry asks, so that a client cannot make up label values.
const METHODS: [&str; 10] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH", "QUERY",
];

/// Times every request and counts it in the histogram
/// `http_server_request_duration_seconds` of a
/// [`Registry`](giong::metrics::Registry), with the labels of
/// OpenTelemetry's stable HTTP server metric: `http_request_method` (one of
/// the standard methods, or `_OTHER`), `http_route` (the pattern of the
/// route that matched, such as `/users/{id}`; empty when none did, which
/// Prometheus reads as no label) and `http_response_status_code`. Serve the
/// registry with [`metrics::route`](crate::metrics::route).
///
/// The time runs from this middleware to the response, so put it outermost
/// (first after [`RequestId`](super::RequestId)) to count what the other
/// middleware add, and the answers they make themselves. A body written
/// after the handler returned ([`Body::channel`](crate::Body::channel), a
/// streamed file) is not in the time.
///
/// Every worker counts into cells of its own (see
/// [`giong::metrics`]): no lock and no shared cache line on the way of a
/// request. Each worker keeps its handles to the series it has seen, one
/// per method, route and status.
///
/// ```no_run
/// use giong_web::middleware::Metrics;
/// use giong_web::{metrics, Router};
///
/// # async fn handler(_: giong_web::Req) -> Result<giong_web::Response, giong_web::Error> { todo!() }
/// let rt = giong::Builder::new().build()?;
/// // One registry for every worker, made before they start.
/// let registry = giong::metrics::Registry::new().with_runtime(&rt.handle());
/// rt.run(move |_worker| {
///     let registry = registry.clone();
///     async move {
///         let app = Router::new()
///             .get("/metrics", metrics::route(&registry))
///             .get("/users/{id}", handler)
///             .layer(Metrics::new(&registry))
///             .build(());
///         # let _ = app;
///     }
/// })?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Clone)]
pub struct Metrics {
    registry: Registry,
    buckets: Rc<[f64]>,
    /// The series this worker has counted into.
    seen: Rc<Seen>,
}

/// A worker's handles to the series it has seen, found by the address of
/// the matched route (kept alive by the entry, so it is never reused), the
/// method and the status. The last one found is tried first: most
/// requests in a row hit the same route.
#[derive(Default)]
struct Seen {
    last: Cell<usize>,
    entries: RefCell<Vec<Entry>>,
    index: RefCell<HashMap<Key, usize, BuildHasherDefault<AddrHasher>>>,
}

/// The address of the matched route (0 for none), the method and the status.
type Key = (usize, u8, u16);

struct Entry {
    route: Option<Rc<RouteInfo>>,
    method: u8,
    status: u16,
    histogram: Histogram,
}

fn addr(route: &Option<Rc<RouteInfo>>) -> usize {
    route.as_ref().map_or(0, |r| Rc::as_ptr(r) as usize)
}

/// A hasher for keys made of an address and two small numbers: a
/// multiply and a rotate per word (the keys come from this process, not
/// from clients, so they need no protection from chosen collisions).
#[derive(Default)]
struct AddrHasher(u64);

impl Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }

    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }

    fn write_u16(&mut self, n: u16) {
        self.write_u64(u64::from(n));
    }
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics")
            .field("buckets", &self.buckets)
            .finish_non_exhaustive()
    }
}

impl Metrics {
    /// Counts into `registry`, with the bucket bounds OpenTelemetry advises
    /// ([`HTTP_BUCKETS`], 5 ms to 10 s).
    pub fn new(registry: &Registry) -> Self {
        Self {
            registry: registry.clone(),
            buckets: Rc::from(HTTP_BUCKETS),
            seen: Rc::default(),
        }
    }

    /// Other bucket bounds, in seconds: finite, increasing, at most 64.
    /// Every worker's `Metrics` must use the same ones.
    ///
    /// # Panics
    ///
    /// With `GIONG-E0300`, here, for bounds that break the rules. Bounds
    /// other than the ones the family was made with (by another worker's
    /// `Metrics`, or by the program) are found at the first request, which
    /// is then answered `500` with that code in the log.
    #[track_caller]
    pub fn buckets(mut self, buckets: &[f64]) -> Self {
        // Checked now, on a registry of its own, rather than at the first
        // request.
        Registry::new().histogram(FAMILY, "", &[], buckets);
        self.buckets = Rc::from(buckets);
        self
    }

    /// Counts `took` in the series of this route, method and status.
    fn observe(&self, route: Option<Rc<RouteInfo>>, method: u8, status: u16, took: f64) {
        let seen = &*self.seen;
        let key = (addr(&route), method, status);
        {
            let entries = seen.entries.borrow();
            let hit = |i: usize| {
                entries
                    .get(i)
                    .filter(|e| (addr(&e.route), e.method, e.status) == key)
            };
            let found = hit(seen.last.get()).map(|_| seen.last.get()).or_else(|| {
                let i = *seen.index.borrow().get(&key)?;
                seen.last.set(i);
                Some(i)
            });
            if let Some(i) = found {
                entries[i].histogram.observe(took);
                return;
            }
        }
        let method_name = METHODS
            .get(usize::from(method))
            .copied()
            .unwrap_or("_OTHER");
        let code = itoa_status(status);
        let pattern = route.as_deref().map_or("", |r| &*r.pattern);
        let histogram = self.registry.histogram(
            FAMILY,
            "Duration of HTTP server requests.",
            &[
                ("http_request_method", method_name),
                ("http_route", pattern),
                ("http_response_status_code", code.as_str()),
            ],
            &self.buckets,
        );
        histogram.observe(took);
        let mut entries = seen.entries.borrow_mut();
        seen.index.borrow_mut().insert(key, entries.len());
        seen.last.set(entries.len());
        entries.push(Entry {
            route,
            method,
            status,
            histogram,
        });
    }
}

/// The index of `method` in [`METHODS`], or `u8::MAX` for any other.
/// A `match` rather than a search: it compiles to a switch on the length.
fn method_index(method: &str) -> u8 {
    match method {
        "GET" => 0,
        "HEAD" => 1,
        "POST" => 2,
        "PUT" => 3,
        "DELETE" => 4,
        "CONNECT" => 5,
        "OPTIONS" => 6,
        "TRACE" => 7,
        "PATCH" => 8,
        "QUERY" => 9,
        _ => u8::MAX,
    }
}

/// A status code as text, without a heap allocation per call.
fn itoa_status(status: u16) -> StatusText {
    let mut text = StatusText([0; 5], 0);
    let mut n = status;
    let mut digits = [0u8; 5];
    let mut len = 0;
    loop {
        digits[len] = b'0' + (n % 10) as u8;
        len += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for i in 0..len {
        text.0[i] = digits[len - 1 - i];
    }
    text.1 = len;
    text
}

struct StatusText([u8; 5], usize);

impl StatusText {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0[..self.1]).unwrap_or("0")
    }
}

impl<S: 'static> Middleware<S> for Metrics {
    async fn call(&self, req: Req<S>, next: Next<'_, S>) -> Result<Response, Error> {
        let start = Instant::now();
        let method = method_index(req.method());
        // Shared, not copied: the pattern outlives the request this way.
        let route = req.route_info();
        let resp = next.run(req).await;
        self.observe(route, method, resp.status(), start.elapsed().as_secs_f64());
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn methods_are_found_by_name() {
        for (i, m) in METHODS.iter().enumerate() {
            assert_eq!(usize::from(method_index(m)), i);
        }
        assert_eq!(method_index("get"), u8::MAX);
        assert_eq!(method_index("BREW"), u8::MAX);
    }

    #[test]
    fn status_codes_are_written_as_text() {
        for (status, text) in [
            (200, "200"),
            (404, "404"),
            (0, "0"),
            (9, "9"),
            (65535, "65535"),
        ] {
            assert_eq!(itoa_status(status).as_str(), text);
        }
    }
}
