//! The gateway's metrics, served at `GET /metrics` in the OpenMetrics or
//! Prometheus text format (giong's [`Registry`]).
//!
//! Counters and histograms are written on the request path (one atomic
//! add each, on cells of the CPU's own); the gauges of each engine's state
//! are read from the pools when a scraper asks.

use std::time::Duration;

use giong::metrics::{Counter, Format, Gauge, Histogram, Registry};

use crate::error::Error;
use crate::limit::Usage;
use crate::Inner;

/// Bounds, in seconds, of waits that a model's prompt can stretch: 5 ms to
/// 2 minutes.
const WAIT_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

/// Bounds, in seconds, of the gaps between the pieces of a stream: 1 ms to
/// 1 second.
const GAP_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.02, 0.035, 0.05, 0.075, 0.1, 0.25, 0.5, 1.0,
];

/// The registry and the metrics every request writes, made when the
/// gateway is built.
pub(crate) struct Metrics {
    pub(crate) registry: Registry,
}

/// One model's metrics.
pub(crate) struct ModelMetrics {
    /// By the status's hundreds: 2xx, 3xx, 4xx, 5xx.
    requests: [Counter; 4],
    pub(crate) queue_wait: Histogram,
    duration: Histogram,
    pub(crate) gap: Histogram,
    tokens_input: Counter,
    tokens_cached: Counter,
    tokens_output: Counter,
    waiting: Gauge,
    broken: Counter,
    /// Per engine, in the model's order.
    pub(crate) engines: Vec<EngineMetrics>,
}

/// One engine's metrics.
pub(crate) struct EngineMetrics {
    pub(crate) first_byte: Histogram,
    in_flight: Gauge,
    slots: Gauge,
    healthy: Gauge,
    failures: Gauge,
}

impl Metrics {
    pub(crate) fn new() -> Metrics {
        Metrics {
            registry: Registry::new(),
        }
    }

    /// The metrics of model `name`, served by engines at `urls`.
    pub(crate) fn model(&self, name: &str, urls: &[&str]) -> ModelMetrics {
        let r = &self.registry;
        let m = [("model", name)];
        let class = |c: &str| {
            r.counter(
                "giong_gateway_requests_total",
                "Requests the gateway answered, by model and status class.",
                &[("model", name), ("status", c)],
            )
        };
        let tokens = |kind: &str| {
            r.counter(
                "giong_gateway_tokens_total",
                "Tokens the engines reported in their answers' usage: input (computed), \
                 cached (read from the prompt cache) and output.",
                &[("model", name), ("kind", kind)],
            )
        };
        ModelMetrics {
            requests: [class("2xx"), class("3xx"), class("4xx"), class("5xx")],
            queue_wait: r.histogram(
                "giong_gateway_queue_wait_seconds",
                "Time requests waited for an engine's slot.",
                &m,
                WAIT_BUCKETS,
            ),
            duration: r.histogram(
                "giong_gateway_request_duration_seconds",
                "Time from a request's arrival to the end of its answer.",
                &m,
                WAIT_BUCKETS,
            ),
            gap: r.histogram(
                "giong_gateway_stream_gap_seconds",
                "Time between pieces of a streamed answer (about a token each).",
                &m,
                GAP_BUCKETS,
            ),
            tokens_input: tokens("input"),
            tokens_cached: tokens("cached"),
            tokens_output: tokens("output"),
            waiting: r.gauge(
                "giong_gateway_waiting",
                "Requests waiting in the model's queue for a slot.",
                &m,
            ),
            broken: r.counter(
                "giong_gateway_broken_streams_total",
                "Streamed answers an engine broke off in the middle (GIONG-E4415).",
                &m,
            ),
            engines: urls
                .iter()
                .map(|url| {
                    let l = [("model", name), ("engine", *url)];
                    EngineMetrics {
                        first_byte: r.histogram(
                            "giong_gateway_time_to_first_byte_seconds",
                            "Time from a request's arrival to the first byte of its answer \
                             sent to the client: the first token of a stream, the whole \
                             answer otherwise.",
                            &l,
                            WAIT_BUCKETS,
                        ),
                        in_flight: r.gauge(
                            "giong_gateway_engine_in_flight",
                            "Requests sent to the engine whose answer has not ended.",
                            &l,
                        ),
                        slots: r.gauge(
                            "giong_gateway_engine_slots",
                            "Requests the engine is sent at most at once.",
                            &l,
                        ),
                        healthy: r.gauge(
                            "giong_gateway_engine_healthy",
                            "1 while the engine may be sent requests, 0 while it is set aside \
                             after a failure.",
                            &l,
                        ),
                        failures: r.gauge(
                            "giong_gateway_engine_failures",
                            "Requests the engine failed since it last answered one.",
                            &l,
                        ),
                    }
                })
                .collect(),
        }
    }

    /// Counts an error the gateway raised, by its code.
    pub(crate) fn error(&self, e: &Error) {
        self.registry
            .counter(
                "giong_gateway_errors_total",
                "Errors the gateway raised, by code (GIONG-E44xx).",
                &[("code", &e.code())],
            )
            .inc();
    }
}

impl ModelMetrics {
    /// Counts an answer with this status.
    pub(crate) fn answered(&self, status: u16) {
        let class = usize::from(status / 100).clamp(2, 5) - 2;
        self.requests[class].inc();
    }

    /// Counts what an answer's usage said, and when it ended.
    pub(crate) fn ended(&self, duration: Duration, usage: &Usage) {
        self.duration.observe_duration(duration);
        let (input, cached, output) = usage.parts();
        self.tokens_input.add(input);
        self.tokens_cached.add(cached);
        self.tokens_output.add(output);
    }
}

/// The metrics as text, the gauges read now: `GET /metrics`.
pub(crate) fn encode(inner: &Inner, accept: Option<&str>) -> (String, &'static str) {
    for m in &inner.models {
        let mm = &m.metrics;
        mm.waiting.set(m.pool.waiting() as i64);
        let broken = m.pool.broken();
        let counted = mm.broken.value();
        if broken > counted {
            mm.broken.add(broken - counted);
        }
        for ((used, out, failures), (e, b)) in m
            .pool
            .backends()
            .into_iter()
            .zip(mm.engines.iter().zip(&m.backends))
        {
            e.in_flight.set(i64::from(used));
            e.slots.set(i64::from(b.slots));
            e.healthy.set(i64::from(!out));
            e.failures.set(i64::from(failures));
        }
    }
    let format = Format::from_accept(accept);
    (
        inner.metrics.registry.encode_as(format),
        format.content_type(),
    )
}

#[cfg(test)]
mod timing {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    /// What the metrics add: per request (queue wait, first byte, status,
    /// duration and tokens) and per streamed piece (the gap, and the usage
    /// scan). `cargo test --release -p giong-gateway --lib time_ -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn time_metrics() {
        let n = 1_000_000u32;
        let m = Metrics::new();
        let mm = m.model("qwen3-8b", &["http://127.0.0.1:8080"]);
        let usage = Usage::default();
        let t = Instant::now();
        for _ in 0..n {
            let started = Instant::now();
            mm.queue_wait.observe_duration(started.elapsed());
            mm.engines[0].first_byte.observe_duration(started.elapsed());
            mm.answered(black_box(200));
            mm.ended(started.elapsed(), black_box(&usage));
        }
        println!("per request: {:?}", t.elapsed() / n);
        let event = b"data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" the\"}}]}\n\n";
        let mut scan = crate::limit::UsageScan::default();
        let mut last = Instant::now();
        let t = Instant::now();
        for _ in 0..n {
            scan.feed(black_box(event));
            let now = Instant::now();
            mm.gap.observe_duration(now.saturating_duration_since(last));
            last = now;
        }
        println!("per {}-byte piece: {:?}", event.len(), t.elapsed() / n);
    }
}
