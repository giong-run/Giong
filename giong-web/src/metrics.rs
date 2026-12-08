//! A `/metrics` route for Prometheus and other scrapers.
//!
//! [`route`] answers with everything a
//! [`giong::metrics::Registry`] holds: the program's own metrics, the
//! runtime's and the process's (with
//! [`Registry::with_runtime`](giong::metrics::Registry::with_runtime)), and
//! the request durations the [`Metrics`](crate::middleware::Metrics)
//! middleware counts.

use std::future::{ready, Ready};

use giong::metrics::{Format, Registry};

use crate::{Error, Req, Response};

/// A handler that answers with `registry`'s metrics: OpenMetrics 1.0 text
/// when the scraper asks for it in `Accept` (Prometheus does by default),
/// Prometheus' older text format otherwise.
///
/// Metrics tell anyone who can read them how busy the service is and which
/// routes it has. Serve them where only the scraper reaches: a listener on a
/// private address or a port the firewall keeps in, or a router of its own.
///
/// ```no_run
/// use giong_web::{metrics, Router};
///
/// let registry = giong::metrics::Registry::new();
/// let app = Router::new()
///     .get("/metrics", metrics::route(&registry))
///     .build(());
/// # let _ = app;
/// ```
pub fn route<S: 'static>(
    registry: &Registry,
) -> impl Fn(Req<S>) -> Ready<Result<Response, Error>> + Clone + 'static {
    let registry = registry.clone();
    move |req: Req<S>| {
        let format = Format::from_accept(req.header_str("accept"));
        let body = registry.encode_as(format);
        ready(Ok(Response::new(200)
            .header("content-type", format.content_type())
            .header("cache-control", "no-store")
            .body(body)))
    }
}
