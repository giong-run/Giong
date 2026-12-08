### Added

- **giong**: `giong::metrics`, metrics in the OpenMetrics 1.0 text format with no new
  dependency. A `Registry` holds the program's own counters, gauges and histograms (one set
  of cells per CPU, so workers never write to the same cache line) and, with
  `Registry::with_runtime`, each worker's counters (`giong_worker_*`, read from
  `Handle::pulse`, so a stuck worker still reports) and, on Linux, the `process_*` families
  Prometheus' client libraries export. `Registry::encode` writes OpenMetrics text;
  `encode_as(Format::Prometheus)` the older text format. A bad name, labels or buckets panic
  with the new code `GIONG-E0300`. Opt-in: nothing runs until a program makes a registry.
- **giong-web**: `middleware::Metrics`, OpenTelemetry's stable HTTP server metric
  `http_server_request_duration_seconds` (by method, route pattern and status) counted into
  a registry, and `metrics::route`, a `/metrics` handler that answers OpenMetrics or the older
  text format as the scraper asks. The middleware adds about 430 instructions to a request
  (`bench/instr` web case: 10,249 with it, 9,822 with a middleware that does nothing).
