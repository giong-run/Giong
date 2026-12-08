//! The input as a W3C `traceparent`, a `tracestate` and a span's strings,
//! split at zero bytes: the trace context follows a valid caller exactly and
//! starts a new trace otherwise, keeps only a valid `tracestate`, and the
//! span encodes to OTLP protobuf that decodes to what went in (see
//! `giong-web/src/fuzzing.rs`).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_web::fuzzing::check_trace_context(data);
});
