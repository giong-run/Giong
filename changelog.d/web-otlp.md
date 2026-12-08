### Added

- **giong-web**: feature `otlp`, `middleware::Otlp`: one OpenTelemetry span per request
  (OpenTelemetry's HTTP server attributes, `5xx` and dropped requests marked as errors with
  their giong code), sent to a collector as OTLP over HTTP with protobuf through giong-http's
  own client. W3C `traceparent` and `tracestate` are read strictly and continued, and
  `Req::trace` gives the handler the ids and the `traceparent` to pass on. `Otlp::from_env`
  reads the standard `OTEL_*` variables (endpoint, headers, timeout, service name, resource
  attributes, sampler, batch settings). Spans queue per worker and are sent every 5 s or 512
  at a time; a request never waits for the collector, and spans past the queue or in a batch
  the collector refuses are dropped, counted with `.metrics(&registry)` and logged with the
  new code `GIONG-E1219` at most once a minute. A setting that cannot work is
  `GIONG-E1221`. Off by default. Cost in the `bench/instr` web case: 10,946 instructions
  per unsampled request and 15,514 per sampled one, against 9,822 with a middleware that
  does nothing.
